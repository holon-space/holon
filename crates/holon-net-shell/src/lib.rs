//! A tokio shell over the sans-IO [`holon_net::exec::Executor`]: a
//! monotonic clock, the effect loop, manual fires from other tasks and
//! waiting for an occurrence to settle.
//!
//! The executor sits behind a lock that is never held across an effect, so a
//! fire or a marking read from another task waits only for one step.
//!
//! [`effect`] is the one effect the shell runs itself: a net file's `shell`
//! descriptor, as a child process group. [`probe`] runs a probe's command
//! the same way and hands back its stdout.

#[cfg(unix)]
pub mod effect;
#[cfg(unix)]
pub mod probe;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::Duration;

use holon_api::Clock;
use holon_api::Mono;
use holon_api::SystemClock;
use holon_net::exec::Accepted;
use holon_net::exec::CallerId;
use holon_net::exec::Content;
use holon_net::exec::EffectRequest;
use holon_net::exec::EffectResult;
use holon_net::exec::ExecError;
use holon_net::exec::Executor;
use holon_net::exec::FireError;
use holon_net::exec::LoadError;
use holon_net::exec::NetDef;
use holon_net::exec::OccurrenceId;
use holon_net::exec::Settled;
use holon_net::exec::Stepped;
use holon_net::exec::UnknownOccurrence;

#[derive(Clone)]
pub struct Shell {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Shell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shell").finish_non_exhaustive()
    }
}

struct Inner {
    exec: Mutex<Executor>,
    /// The effects a `write`, `fire` or `complete` quiesced into, oldest
    /// first: the next [`Shell::step`] hands them to the owner.
    pending: Mutex<Vec<EffectRequest>>,
    clock: Arc<dyn Clock>,
    epoch: Mono,
    /// Woken by a manual fire: its effect runs on the next [`Shell::drive`].
    fired: tokio::sync::Notify,
    /// Woken by every call that may make an earlier time due or queue an
    /// effect: the waits of [`Shell::due`] read the net again.
    changed: tokio::sync::Notify,
    /// Bumped whenever an occurrence may have settled.
    progress: tokio::sync::watch::Sender<u64>,
}

/// Wakes the waits of a shell when a call ends, however it ends.
struct Wake<'a> {
    inner: &'a Inner,
    fired: bool,
}

impl Drop for Wake<'_> {
    fn drop(&mut self) {
        self.inner.changed.notify_waiters();
        self.inner.progress.send_modify(|n| *n += 1);
        if self.fired {
            self.inner.fired.notify_one();
        }
    }
}

impl Shell {
    pub fn new(net: NetDef) -> Result<Self, LoadError> {
        Self::with_clock(net, Arc::new(SystemClock))
    }

    pub fn with_clock(net: NetDef, clock: Arc<dyn Clock>) -> Result<Self, LoadError> {
        Ok(Self {
            inner: Arc::new(Inner {
                exec: Mutex::new(Executor::new(net)?),
                pending: Mutex::new(Vec::new()),
                epoch: clock.now(),
                clock,
                fired: tokio::sync::Notify::new(),
                changed: tokio::sync::Notify::new(),
                progress: tokio::sync::watch::Sender::new(0),
            }),
        })
    }

    /// The shell's clock: the time since it started.
    pub fn now(&self) -> Duration {
        self.inner.clock.now() - self.inner.epoch
    }

    fn exec(&self) -> MutexGuard<'_, Executor> {
        self.inner
            .exec
            .lock()
            .expect("the net executor lock is poisoned")
    }

    /// Runs `f` on the executor at the time read under its lock, so callers
    /// on other threads hand the executor their times in lock order.
    fn at_now<R>(&self, f: impl FnOnce(&mut Executor, Duration) -> R) -> R {
        let mut exec = self.exec();
        f(&mut exec, self.now())
    }

    fn pending(&self) -> MutexGuard<'_, Vec<EffectRequest>> {
        self.inner
            .pending
            .lock()
            .expect("the net pending-effect lock is poisoned")
    }

    /// Every call that changes the executor: queues its effects, traces what
    /// it settled (the executor does not keep the outcome of a minted
    /// occurrence) and wakes the waits. A call that fails or panics wakes them
    /// too, because it may have changed the net before. `fired` wakes
    /// [`Shell::fired`] as well.
    fn call<T, E>(
        &self,
        fired: bool,
        f: impl FnOnce(&mut Executor, Duration) -> Result<(T, Stepped), E>,
    ) -> Result<T, E> {
        let _wake = Wake {
            inner: &self.inner,
            fired,
        };
        let (value, output) = self.at_now(f)?;
        trace_settled(&output.settled);
        self.pending().extend(output.requests);
        Ok(value)
    }

    /// Reads the executor: the marking, marks, occurrences.
    pub fn read<R>(&self, f: impl FnOnce(&Executor) -> R) -> R {
        f(&self.exec())
    }

    /// An outside commit. The auto transitions it enables run at once; their
    /// effects wait for the next [`Shell::step`] / [`Shell::drive`].
    ///
    /// A net that does not quiesce after a write is a net-definition bug.
    pub fn write(&self, place: &str, subject: &str, content: Content) {
        self.call(false, |exec, now| {
            Ok::<_, ExecError>(((), exec.write(place, subject, content, now)?.into()))
        })
        .unwrap_or_else(|e| panic!("the net has no quiescence after a write to {place}: {e}"));
    }

    /// Runs `f` on the executor at [`Shell::now`]: a write, a retraction, a
    /// probe's facts. The effects it returns wait for the next
    /// [`Shell::drive`], and [`Shell::fired`] wakes the owner for them.
    pub fn apply<E>(
        &self,
        f: impl FnOnce(&mut Executor, Duration) -> Result<Stepped, E>,
    ) -> Result<(), E> {
        self.call(true, |exec, now| Ok(((), f(exec, now)?)))
    }

    /// A manual fire, answered at bind. The owner's next [`Shell::drive`]
    /// runs its effect; [`Shell::fired`] wakes the owner for it.
    pub fn fire(
        &self,
        transition: &str,
        subject: &str,
        occurrence: CallerId,
    ) -> Result<Accepted, FireError> {
        self.call(true, |exec, now| {
            let accepted = exec.fire(transition, subject, occurrence, Content::new(), now)?;
            Ok((accepted.value.clone(), accepted.into()))
        })
    }

    /// Completes when a manual fire or an [`Shell::apply`] left an effect for
    /// [`Shell::drive`].
    pub async fn fired(&self) {
        self.inner.fired.notified().await;
    }

    /// Completes when the owner has work: an effect waits for the next
    /// [`Shell::step`], or the earlier of the executor's next due time and
    /// `also` is reached on the shell's clock. `also` is a time of the owner
    /// on [`Shell::now`]'s scale. A time that has passed completes at once,
    /// so the owner hands in a later one after each step, or it loops. So does
    /// a call that ran out of rounds, until a [`Shell::step`] quiesces.
    ///
    /// A call that changes the net wakes the wait, also a failed one, on
    /// whatever thread; a
    /// dropped wait loses no wake, because each call reads the net again.
    pub async fn due(&self, also: Option<Duration>) {
        loop {
            let changed = self.inner.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let queued = !self.pending().is_empty();
            if queued {
                return;
            }
            let next = self.exec().next_due();
            match next.into_iter().chain(also).min() {
                None => changed.await,
                Some(at) if at <= self.now() => return,
                Some(at) => tokio::select! {
                    () = changed => {}
                    () = self.inner.clock.sleep_until(self.inner.epoch + at) => return,
                },
            }
        }
    }

    /// One step of the net: the effects it asks for. Each is handed back
    /// with [`Shell::complete`]; an empty step means the net is quiescent.
    /// [`Shell::drive`] is the loop for an owner whose effects are `Send` in
    /// every lifetime.
    pub fn step(&self) -> Result<Vec<EffectRequest>, ExecError> {
        self.call(false, |exec, now| {
            let mut new = exec.step(now)?;
            let mut requests = std::mem::take(&mut *self.pending());
            requests.append(&mut new.requests);
            Ok((requests, new))
        })
    }

    /// Hands the result of a [`Shell::step`] effect back.
    pub fn complete(&self, request: &EffectRequest, result: EffectResult) -> Result<(), ExecError> {
        self.call(false, |exec, now| {
            Ok(((), exec.complete(request.attempt, result, now)?.into()))
        })
    }

    /// Steps the net to quiescence, running each effect with `run` and
    /// handing its result back, until no step returns an effect.
    pub async fn drive(
        &self,
        mut run: impl AsyncFnMut(&EffectRequest) -> EffectResult,
    ) -> Result<(), ExecError> {
        loop {
            let requests = self.step()?;
            if requests.is_empty() {
                return Ok(());
            }
            for request in requests {
                let result = run(&request).await;
                self.complete(&request, result)?;
            }
        }
    }

    /// A counter bumped after every write, fire, step and completion: each
    /// change of the marking wakes
    /// [`changed`](tokio::sync::watch::Receiver::changed).
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.inner.progress.subscribe()
    }

    /// The settled outcome of `occurrence`, once it settles.
    pub async fn settled(&self, occurrence: &OccurrenceId) -> Result<Settled, UnknownOccurrence> {
        let mut progress = self.inner.progress.subscribe();
        loop {
            if let Some(settled) = self.exec().settled(occurrence)? {
                return Ok(settled);
            }
            progress
                .changed()
                .await
                .expect("the shell owns the progress sender");
        }
    }
}

fn trace_settled(settled: &[(OccurrenceId, Settled)]) {
    for (occurrence, settled) in settled {
        if let OccurrenceId::Minted { .. } = occurrence {
            tracing::debug!(%occurrence, ?settled, "a firing settled");
        }
    }
}

#[cfg(test)]
mod tests {
    use holon_net::exec::Body;
    use holon_net::exec::Class;
    use holon_net::exec::Output;
    use holon_net::exec::Reader;
    use holon_net::exec::Receiver;
    use holon_net::exec::Subject;
    use holon_net::exec::TransitionDef;
    use holon_net::exec::Trigger;

    use super::*;

    fn bind(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
        r.present("In", s).then(Content::new)
    }

    fn net() -> NetDef {
        holon_net::exec::new_net()
            .place("In", Class::Process)
            .register("Out", Class::Process)
            .transition(
                TransitionDef::new(
                    "Go",
                    Trigger::Manual,
                    Arc::new(bind),
                    Body::Effectful(Receiver::None),
                )
                .consumes("In")
                .fact("Out"),
            )
    }

    #[tokio::test]
    async fn a_manual_fire_settles_after_the_owner_drives_its_effect() {
        let shell = Shell::new(net()).unwrap();
        shell.write("In", "a", Content::new());
        let accepted = shell.fire("Go", "a", CallerId::new("op-1")).unwrap();
        let waiter = {
            let shell = shell.clone();
            let occ = accepted.0.clone();
            tokio::spawn(async move { shell.settled(&occ).await })
        };
        shell.fired().await;
        let mut ran = Vec::new();
        shell
            .drive(async |r: &EffectRequest| {
                ran.push(r.subject.to_string());
                EffectResult::Done(vec![Output::new("Out", &r.subject, Content::new())])
            })
            .await
            .unwrap();
        assert_eq!(ran, vec!["a".to_string()]);
        assert_eq!(waiter.await.unwrap(), Ok(Settled::Done));
        assert!(shell.read(|e| e.tokens().token("Out", "a").is_some()));
    }

    /// Not a property test: the input is the scheduler's interleaving of the
    /// threads, which no generator draws.
    #[test]
    fn writes_from_many_threads_never_move_the_clock_back() {
        const THREADS: usize = 8;
        const WRITES: usize = 2000;
        let shell = Shell::new(net()).unwrap();
        let errors: Vec<String> = std::thread::scope(|s| {
            let workers: Vec<_> = (0..THREADS)
                .map(|t| {
                    let shell = &shell;
                    s.spawn(move || {
                        (0..WRITES)
                            .filter_map(|i| {
                                shell
                                    .apply(|exec, now| {
                                        exec.write("In", &format!("{t}-{i}"), Content::new(), now)
                                            .map(Stepped::from)
                                    })
                                    .err()
                                    .map(|e| e.to_string())
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            workers
                .into_iter()
                .flat_map(|w| w.join().expect("a writer thread panicked"))
                .collect()
        });
        let written = shell.read(|e| {
            (0..THREADS)
                .flat_map(|t| (0..WRITES).map(move |i| format!("{t}-{i}")))
                .filter(|subject| e.tokens().token("In", subject).is_some())
                .count()
        });
        assert_eq!(
            (errors.len(), errors.first(), written),
            (0, None, THREADS * WRITES),
            "every write from every thread lands, and none sees the clock go back"
        );
    }
}
