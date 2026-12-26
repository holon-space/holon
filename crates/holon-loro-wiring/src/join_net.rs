//! The join net. It copies the store of another device beside all other work
//! of the person, and then exchanges the two stores in one short step.
//!
//! ```text
//! NoJoinRuns --Join (manual)--> Copying + CopyToStart
//! CopyToStart --StartCopy--> a task, whose end is Copied | CopyFailed
//! Copying + Copied --BeginSwap--> Swapping --Exchange--> NoJoinRuns
//! Copying + CopyFailed --EndFailedCopy--> NoJoinRuns
//! Copying --Cancel (manual)--> Cancelling --StopCopy--> NoJoinRuns
//! Copied | CopyFailed without Copying --DropLate*--> nothing
//! ```

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use futures::FutureExt;
use holon_api::JoinEnd;
use holon_api::Secret;
use holon_api::Value;
use holon_net::exec::Body;
use holon_net::exec::Class;
use holon_net::exec::Content;
use holon_net::exec::EffectRequest;
use holon_net::exec::EffectResult;
use holon_net::exec::FireError;
use holon_net::exec::NetDef;
use holon_net::exec::OccurrenceId;
use holon_net::exec::Output;
use holon_net::exec::Place;
use holon_net::exec::Reader;
use holon_net::exec::Receiver;
use holon_net::exec::Subject;
use holon_net::exec::TransitionDef;
use holon_net::exec::Trigger;
use holon_net_shell::Shell;
use tokio::sync::oneshot;
use tokio::task::JoinSet;

pub const NO_JOIN_RUNS: &str = "NoJoinRuns";
pub const COPY_TO_START: &str = "CopyToStart";
pub const COPYING: &str = "Copying";
pub const COPIED: &str = "Copied";
pub const COPY_FAILED: &str = "CopyFailed";
pub const CANCELLING: &str = "Cancelling";
pub const SWAPPING: &str = "Swapping";

pub const JOIN: &str = "Join";
pub const START_COPY: &str = "StartCopy";
pub const CANCEL: &str = "Cancel";
pub const STOP_COPY: &str = "StopCopy";
pub const END_FAILED_COPY: &str = "EndFailedCopy";
pub const BEGIN_SWAP: &str = "BeginSwap";
pub const EXCHANGE: &str = "Exchange";
pub const DROP_LATE_COPY: &str = "DropLateCopy";
pub const DROP_LATE_FAILURE: &str = "DropLateFailure";

const SUBJECT: &str = "join";

/// A transition that is enabled when each place of `consumes` has its token.
fn takes(
    name: &str,
    trigger: Trigger,
    consumes: &'static [&'static str],
    body: Body,
) -> TransitionDef {
    let bind = move |r: &mut Reader<'_>, s: &Subject| {
        consumes
            .iter()
            .all(|p| r.present(p, s.as_str()))
            .then(Content::new)
    };
    consumes.iter().fold(
        TransitionDef::new(name, trigger, Arc::new(bind), body),
        |t, p| t.consumes(p),
    )
}

/// A pure [`takes`] that puts one token into each place of `produces`.
fn moves(
    name: &str,
    trigger: Trigger,
    consumes: &'static [&'static str],
    produces: &'static [&'static str],
) -> TransitionDef {
    let body = Body::pure(move |s, _| {
        Ok(produces
            .iter()
            .map(|p| Output::new(p, s, Content::new()))
            .collect())
    });
    produces
        .iter()
        .fold(takes(name, trigger, consumes, body), |t, p| t.produces(p))
}

/// An effect that is the end of a join.
fn ends(name: &str, consumes: &'static [&'static str]) -> TransitionDef {
    takes(
        name,
        Trigger::Auto,
        consumes,
        Body::Effectful(Receiver::None),
    )
    .fact(NO_JOIN_RUNS)
}

pub fn net() -> NetDef {
    [
        NO_JOIN_RUNS,
        COPY_TO_START,
        COPYING,
        COPIED,
        COPY_FAILED,
        CANCELLING,
        SWAPPING,
    ]
    .into_iter()
    .fold(holon_net::exec::new_net(), |net, place| {
        net.place(place, Class::Process)
    })
    .transition(moves(
        JOIN,
        Trigger::Manual,
        &[NO_JOIN_RUNS],
        &[COPYING, COPY_TO_START],
    ))
    .transition(takes(
        START_COPY,
        Trigger::Auto,
        &[COPY_TO_START],
        Body::Effectful(Receiver::None),
    ))
    .transition(moves(CANCEL, Trigger::Manual, &[COPYING], &[CANCELLING]))
    .transition(
        ends(STOP_COPY, &[CANCELLING])
            .inhibits(COPY_TO_START)
            .inhibits(Place::running(START_COPY).as_str()),
    )
    .transition(ends(END_FAILED_COPY, &[COPYING, COPY_FAILED]))
    .transition(moves(
        BEGIN_SWAP,
        Trigger::Auto,
        &[COPYING, COPIED],
        &[SWAPPING],
    ))
    .transition(ends(EXCHANGE, &[SWAPPING]))
    .transition(moves(DROP_LATE_COPY, Trigger::Auto, &[COPIED], &[]).inhibits(COPYING))
    .transition(moves(DROP_LATE_FAILURE, Trigger::Auto, &[COPY_FAILED], &[]).inhibits(COPYING))
}

/// What a join does outside the net. The person and the log read each error,
/// so none quotes the invite.
#[async_trait::async_trait]
pub trait JoinSteps: Send + Sync + 'static {
    /// What the copy leaves for the exchange.
    type Staged: Send + 'static;

    /// Copies the store of the other device into the staging folder. A drop
    /// of the future ends the copy, and nothing writes to the folder later.
    async fn copy(&self, invite: Secret<String>) -> anyhow::Result<Self::Staged>;

    /// Removes the staging folder of an ended copy, if there is one.
    async fn remove_staging(&self) -> anyhow::Result<()>;

    /// Exchanges the two stores and gives the answer for the person. The
    /// staging folder is its own: only it knows if a restart needs the folder.
    async fn exchange(&self, staged: Self::Staged) -> anyhow::Result<Value>;
}

/// The one place that hears the end of a join.
pub struct JoinWaiter(oneshot::Receiver<JoinEnd>);

impl JoinWaiter {
    /// The next join is accepted from here on.
    pub async fn end(self) -> JoinEnd {
        self.0.await.unwrap_or(JoinEnd::Stopped)
    }
}

struct Job<T> {
    /// Until `StartCopy` hands it to the copy.
    invite: Option<Secret<String>>,
    /// The copy's own task; a drop of the set stops it.
    copy: JoinSet<()>,
    copied: Option<anyhow::Result<T>>,
    waiter: oneshot::Sender<JoinEnd>,
}

struct Effects<S: JoinSteps> {
    steps: Arc<S>,
    /// The join that runs. The net lets one run at a time.
    job: Mutex<Option<Job<S::Staged>>>,
}

/// A panic of a step is its failure, so the join still has an end.
async fn caught<T>(step: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
    AssertUnwindSafe(step)
        .catch_unwind()
        .await
        .unwrap_or_else(|panic| {
            let text = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("no text");
            Err(anyhow::anyhow!("the join panicked: {text}"))
        })
}

fn put(shell: &Shell, place: &str) {
    shell
        .apply(|exec, now| {
            exec.write(place, SUBJECT, Content::new(), now)
                .map(|q| q.requests)
        })
        .unwrap_or_else(|e| panic!("the join net takes a {place} token: {e}"));
}

impl<S: JoinSteps> Effects<S> {
    fn with_job<R>(&self, f: impl FnOnce(&mut Job<S::Staged>) -> R) -> R {
        f(self
            .job
            .lock()
            .unwrap()
            .as_mut()
            .expect("an effect of the join net runs only for a join"))
    }

    fn start_copy(self: &Arc<Self>, shell: &Shell) {
        // Weak: the copy must not keep the effects, whose drop stops it.
        let (effects, steps, shell) = (Arc::downgrade(self), self.steps.clone(), shell.clone());
        self.with_job(|job| {
            let invite = job.invite.take().expect("a join starts one copy");
            job.copy.spawn(async move {
                let copied = caught(steps.copy(invite)).await;
                let Some(effects) = effects.upgrade() else {
                    return;
                };
                let place = if copied.is_ok() { COPIED } else { COPY_FAILED };
                effects.with_job(|job| job.copied = Some(copied));
                put(&shell, place);
            });
        });
    }

    fn copied(&self) -> anyhow::Result<S::Staged> {
        self.with_job(|job| job.copied.take())
            .expect("a copy leaves its result before its token")
    }

    async fn without_staging(&self, end: JoinEnd) -> JoinEnd {
        let Err(kept) = caught(self.steps.remove_staging()).await else {
            return end;
        };
        let why = match end {
            JoinEnd::Failed(why) => why,
            _ => "the join was cancelled".to_string(),
        };
        JoinEnd::Failed(format!("{why}; its copy is still on the disk: {kept:#}"))
    }

    /// Runs one effect. `Some` is the end of the join.
    async fn run(self: &Arc<Self>, shell: &Shell, request: &EffectRequest) -> Option<JoinEnd> {
        match &*request.transition {
            START_COPY => {
                self.start_copy(shell);
                None
            }
            STOP_COPY => {
                let mut copy = self.with_job(|job| std::mem::take(&mut job.copy));
                copy.shutdown().await;
                Some(self.without_staging(JoinEnd::Cancelled).await)
            }
            END_FAILED_COPY => {
                let why = self.copied().err().expect("CopyFailed marks an error");
                let end = JoinEnd::Failed(format!("{why:#}"));
                Some(self.without_staging(end).await)
            }
            EXCHANGE => {
                let staged = self.copied().expect("Copied marks a complete copy");
                Some(match caught(self.steps.exchange(staged)).await {
                    Ok(answer) => JoinEnd::Joined(answer),
                    Err(why) => JoinEnd::Failed(format!("{why:#}")),
                })
            }
            other => panic!("the join net has no effect for '{other}'"),
        }
    }
}

async fn drive<S: JoinSteps>(shell: Shell, effects: Arc<Effects<S>>) {
    let complete = |request: &EffectRequest, outputs| {
        shell
            .complete(request, EffectResult::Done(outputs))
            .unwrap_or_else(|e| panic!("the join net stopped: {e}"));
    };
    loop {
        loop {
            let requests = shell
                .step()
                .unwrap_or_else(|e| panic!("the join net stopped: {e}"));
            if requests.is_empty() {
                break;
            }
            for request in requests {
                let Some(end) = effects.run(&shell, &request).await else {
                    complete(&request, vec![]);
                    continue;
                };
                // Out before the token is back: the next join leaves its job
                // there.
                let job = effects.job.lock().unwrap().take();
                let job = job.expect("a join has one end");
                complete(
                    &request,
                    vec![Output::new(NO_JOIN_RUNS, &request.subject, Content::new())],
                );
                // An error here says that nobody waits for this join any more.
                let _ = job.waiter.send(end);
            }
        }
        shell.fired().await;
    }
}

/// The running join net of one session. A drop ends the join that runs.
pub struct JoinNet<S: JoinSteps> {
    shell: Shell,
    effects: Arc<Effects<S>>,
    driver: tokio::task::JoinHandle<()>,
    issued: AtomicU64,
}

impl<S: JoinSteps> Drop for JoinNet<S> {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

impl<S: JoinSteps> JoinNet<S> {
    pub fn start(steps: S) -> Self {
        let shell = Shell::new(net()).expect("the join net is well formed");
        put(&shell, NO_JOIN_RUNS);
        let effects = Arc::new(Effects {
            steps: Arc::new(steps),
            job: Mutex::new(None),
        });
        Self {
            driver: tokio::spawn(drive(shell.clone(), effects.clone())),
            shell,
            effects,
            issued: AtomicU64::new(0),
        }
    }

    /// Whether a join runs, from its start to its end.
    pub fn joining(&self) -> bool {
        self.shell
            .read(|exec| exec.tokens().token(NO_JOIN_RUNS, SUBJECT).is_none())
    }

    fn fire(&self, transition: &str, refusal: &'static str) -> anyhow::Result<()> {
        let n = self.issued.fetch_add(1, Ordering::Relaxed);
        let occurrence = OccurrenceId::caller(&format!("{transition}:{n}"));
        match self.shell.fire(transition, SUBJECT, occurrence) {
            Ok(_) => Ok(()),
            Err(FireError::NotEnabled { .. }) => Err(anyhow::anyhow!(refusal)),
            Err(e) => panic!("the join net fires {transition}: {e}"),
        }
    }

    /// Starts a join and returns at once. Refused while another join runs.
    pub fn join(&self, invite: Secret<String>) -> anyhow::Result<JoinWaiter> {
        let (waiter, end) = oneshot::channel();
        // Held over the fire, so that `StartCopy` finds the job.
        let mut job = self.effects.job.lock().unwrap();
        self.fire(
            JOIN,
            "this device already joins another device; wait for the end or cancel it",
        )?;
        let previous = job.replace(Job {
            invite: Some(invite),
            copy: JoinSet::new(),
            copied: None,
            waiter,
        });
        assert!(previous.is_none(), "one join runs at a time");
        Ok(JoinWaiter(end))
    }

    /// Ends the copy; the waiter hears it when the staging folder is gone.
    /// Refused when no copy runs, so also from the start of the exchange on.
    pub fn cancel(&self) -> anyhow::Result<()> {
        self.fire(
            CANCEL,
            "there is no copy to cancel: no join runs, or its last step has begun",
        )
    }
}

#[cfg(test)]
#[path = "join_net_pbt.rs"]
mod join_net_pbt;
