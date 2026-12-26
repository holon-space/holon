//! The paired-sync net: when a sync round with a paired device runs.
//!
//! ```text
//! Enrolled[p], LocalCommit, Resume, Synced[p] --Round (auto, effectful)--> Synced[p]
//! Broken[p] --Pause (auto, effectful)--> Paused[p], which Round reads
//! ```
//!
//! `Round` is due for a peer while `Synced[p]` is absent or older than the
//! registers `LocalCommit` and `Resume`. A failed round marks its input: a new
//! input or a served round starts the next one at once, and after a broken
//! round so does the end of `Pause`, which grows with each broken round in a
//! row. A refused round waits for an input. Nothing starts a round while
//! `Swapping` or `Stopping` is marked, and no round is served then.
//!
//! `peer-unreachable` is derived from the failure mark of `Round`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use holon_api::Clock;
use holon_api::Value;
use holon_conditions::condition_bus::Condition;
use holon_conditions::condition_bus::ConditionBus;
use holon_conditions::condition_bus::ConditionKey;
use holon_conditions::condition_bus::ConditionKind;
use holon_loro::debounced_commit_worker;
use holon_loro::debounced_commit_worker::DebouncedCommitWorkerHandle;
use holon_net::exec::Body;
use holon_net::exec::CallerId;
use holon_net::exec::Cause;
use holon_net::exec::Class;
use holon_net::exec::Content;
use holon_net::exec::EffectRequest;
use holon_net::exec::EffectResult;
use holon_net::exec::ExecError;
use holon_net::exec::Executor;
use holon_net::exec::NetDef;
use holon_net::exec::Output;
use holon_net::exec::Payload;
use holon_net::exec::Place;
use holon_net::exec::Reader;
use holon_net::exec::Receiver;
use holon_net::exec::Stepped;
use holon_net::exec::Subject;
use holon_net::exec::TransitionDef;
use holon_net::exec::Trigger;
use holon_net_shell::Shell;
use iroh::EndpointId;
use loro::LoroDoc;
use tokio::task::JoinHandle;
use tokio::task::JoinSet;

pub const ENROLLED: &str = "Enrolled";
pub const LOCAL_COMMIT: &str = "LocalCommit";
pub const RESUME: &str = "Resume";
pub const SWAPPING: &str = "Swapping";
pub const STOPPING: &str = "Stopping";
pub const SYNCED: &str = "Synced";
/// The broken rounds with a peer: all of the session, and those in a row.
pub const BROKEN: &str = "Broken";
/// The last broken round whose pause has ended.
pub const PAUSED: &str = "Paused";

pub const ROUND: &str = "Round";
pub const PAUSE: &str = "Pause";
pub const SERVE: &str = "Serve";
pub const PEER_SERVED: &str = "PeerServed";

/// The subject of the rows that belong to this device and to no peer.
pub const GLOBAL: &str = "global";

const SEQ: &str = "seq";
const GENERATION: &str = "generation";
const AT: &str = "at";
const COUNT: &str = "count";
const IN_A_ROW: &str = "in_a_row";

/// The container that paired devices share.
const ROOT_CONTAINER: &str = "root";

/// How long local commits collect before they start a round.
pub const LOCAL_COMMIT_DEBOUNCE: Duration = Duration::from_millis(500);

const FIRST_PAUSE: Duration = Duration::from_secs(1);

/// Also the longest time that a device which woke up waits for its next try.
pub const LONGEST_PAUSE: Duration = Duration::from_secs(60);

/// The wait before the next try after `in_a_row` broken rounds.
fn pause_after(in_a_row: i64) -> Duration {
    assert!(in_a_row > 0, "a pause follows a broken round");
    let doublings = u32::try_from(in_a_row - 1).expect("the rounds of one session fit u32");
    FIRST_PAUSE
        .saturating_mul(2u32.saturating_pow(doublings))
        .min(LONGEST_PAUSE)
}

fn number(r: &mut Reader<'_>, place: &str, subject: &str, field: &str) -> i64 {
    match r.field(place, subject, field) {
        Some(Value::Integer(n)) => n,
        other => panic!("{place} of {subject} holds {field} = {other:?}, not a number"),
    }
}

fn open(r: &mut Reader<'_>) -> bool {
    let swapping = r.present(SWAPPING, GLOBAL);
    let stopping = r.present(STOPPING, GLOBAL);
    !swapping && !stopping
}

/// `Serve` has one subject per served round, so that its fire lifts no
/// failure mark of `Round`.
fn serve_subject(peer: EndpointId, n: u64) -> Subject {
    Subject::new(&format!("{peer}#{n}"))
}

pub fn net() -> NetDef {
    holon_net::exec::new_net()
        .place(ENROLLED, Class::Process)
        .register(LOCAL_COMMIT, Class::Process)
        .register(RESUME, Class::Process)
        .place(SWAPPING, Class::Process)
        .place(STOPPING, Class::Process)
        .register(SYNCED, Class::Process)
        .register(BROKEN, Class::Process)
        .register(PAUSED, Class::Process)
        .transition(
            TransitionDef::new(
                ROUND,
                Trigger::Auto,
                Arc::new(|r: &mut Reader<'_>, peer: &Subject| {
                    let open = open(r);
                    let seq = number(r, LOCAL_COMMIT, GLOBAL, SEQ);
                    let generation = number(r, RESUME, GLOBAL, GENERATION);
                    // Read only: the end of a pause makes the input a new one.
                    r.field(PAUSED, peer, COUNT);
                    let due = !r.present(SYNCED, peer)
                        || number(r, SYNCED, peer, SEQ) < seq
                        || number(r, SYNCED, peer, GENERATION) < generation;
                    (open && due).then(|| {
                        Content::from([
                            (SEQ.to_string(), Value::Integer(seq)),
                            (GENERATION.to_string(), Value::Integer(generation)),
                        ])
                    })
                }),
                Body::Effectful(Receiver::Keyed),
            )
            .reads(ENROLLED)
            .fact(SYNCED)
            // One attempt per input, so the backoff never runs; `Pause` makes
            // the next input.
            .retry(FIRST_PAUSE, 1),
        )
        .transition(
            TransitionDef::new(
                PAUSE,
                Trigger::Auto,
                Arc::new(|r: &mut Reader<'_>, peer: &Subject| {
                    let open = open(r);
                    let count = number(r, BROKEN, peer, COUNT);
                    let in_a_row = number(r, BROKEN, peer, IN_A_ROW);
                    let paused = r.present(PAUSED, peer) && number(r, PAUSED, peer, COUNT) == count;
                    (open && in_a_row > 0 && !paused).then(|| {
                        Content::from([
                            (COUNT.to_string(), Value::Integer(count)),
                            (IN_A_ROW.to_string(), Value::Integer(in_a_row)),
                        ])
                    })
                }),
                Body::Effectful(Receiver::Keyed),
            )
            .reads(BROKEN)
            // No fact: a round that ended during the pause withholds it.
            .inhibits(Place::running(ROUND).as_str())
            .produces(PAUSED)
            .retry(FIRST_PAUSE, 1),
        )
        .transition(TransitionDef::new(
            SERVE,
            Trigger::Manual,
            Arc::new(|r: &mut Reader<'_>, s: &Subject| {
                let (peer, _) = s
                    .as_str()
                    .split_once('#')
                    .expect("a Serve subject is {peer}#{n}");
                let open = open(r);
                (r.present(ENROLLED, peer) && open).then(Content::new)
            }),
            Body::Effectful(Receiver::None),
        ))
        // A manual fire lifts the failure marks of its subject: a round that
        // this device served shows that it reaches the peer. It puts no
        // `Synced`, because the answer may still get lost.
        .transition(TransitionDef::new(
            PEER_SERVED,
            Trigger::Manual,
            Arc::new(|_: &mut Reader<'_>, _: &Subject| Some(Content::new())),
            Body::pure(|_, _| Ok(Vec::new())),
        ))
}

/// Why a round did not bring both directions.
#[derive(Debug)]
pub enum RoundFailure {
    /// The peer, or its answer, did not arrive.
    Unreachable(anyhow::Error),
    /// A store refused the update.
    Refused(anyhow::Error),
}

/// What the net starts and admits: the exchange with a peer, and what this
/// device keeps on disk about it.
#[async_trait::async_trait]
pub trait PairedSyncEngine: Send + Sync + 'static {
    /// A round that a peer dialled, before its first frame is read.
    type Inbound: Send + 'static;

    /// Writes the list record of `peer` and its ledger row at version zero.
    async fn enroll(&self, peer: EndpointId) -> anyhow::Result<()>;

    /// Dials `peer` for one round in both directions.
    async fn round(&self, peer: EndpointId) -> Result<(), RoundFailure>;

    /// Imports what `peer` sent and answers it.
    async fn serve(&self, peer: EndpointId, inbound: Self::Inbound) -> Result<(), RoundFailure>;
}

/// The marking a process starts with.
pub struct Boot {
    /// The peers of the device list.
    pub enrolled: Vec<EndpointId>,
    /// The marker of an unfinished pairing swap is on disk.
    pub swapping: bool,
}

fn put(shell: &Shell, place: &str, subject: &str, content: Content) {
    shell
        .apply(|exec, now| exec.write(place, subject, content, now).map(Stepped::from))
        .unwrap_or_else(|e| panic!("the paired-sync net takes a {place} token: {e}"));
}

fn counter(field: &str, n: u64) -> Content {
    let n = i64::try_from(n).expect("a counter of one session fits i64");
    Content::from([(field.to_string(), Value::Integer(n))])
}

/// The `peer-unreachable` conditions, derived from the net.
struct Unreachable {
    shell: Shell,
    bus: Arc<ConditionBus>,
    shown: Mutex<BTreeMap<Subject, Option<i64>>>,
}

impl Unreachable {
    fn derive(&self) {
        // Held across the read, so two derivations never apply out of order.
        let mut shown = self.shown.lock().unwrap();
        let due = self.shell.read(|exec| {
            exec.marks()
                .filter(|(t, _, mark)| *t == ROUND && mark.cause.retryable)
                .map(|(_, peer, _)| {
                    let at =
                        exec.tokens()
                            .token(SYNCED, peer)
                            .map(|synced| match &synced.payload {
                                Payload::Record(row) => match row.get(AT) {
                                    Some(Value::Integer(at)) => *at,
                                    other => panic!("Synced of {peer} holds at = {other:?}"),
                                },
                                other => panic!("Synced of {peer} holds {other:?}"),
                            });
                    (peer.clone(), at)
                })
                .collect()
        });
        self.show(&mut shown, due);
    }

    fn show(
        &self,
        shown: &mut BTreeMap<Subject, Option<i64>>,
        due: BTreeMap<Subject, Option<i64>>,
    ) {
        for (peer, at) in due.iter().filter(|(p, at)| shown.get(*p) != Some(*at)) {
            self.bus.emit(Condition {
                subject: peer.to_string(),
                reason: ConditionKind::PeerUnreachable {
                    container: ROOT_CONTAINER.to_string(),
                    last_success_ms: *at,
                },
            });
        }
        for peer in shown.keys().filter(|p| !due.contains_key(*p)) {
            self.bus.clear(&ConditionKey {
                subject: peer.to_string(),
                kind: ConditionKind::PEER_UNREACHABLE,
            });
        }
        *shown = due;
    }
}

async fn observe(view: Arc<Unreachable>) {
    let mut progress = view.shell.subscribe();
    loop {
        view.derive();
        progress
            .changed()
            .await
            .expect("the shell owns the progress sender");
    }
}

/// Hands the end of an effect to the net. `Shell::apply` also wakes `drive`,
/// which `Shell::complete` does not.
fn complete(shell: &Shell, request: &EffectRequest, result: EffectResult) {
    shell
        .apply(|exec, now| {
            exec.complete(request.attempt, result, now)
                .map(Stepped::from)
        })
        .unwrap_or_else(|e| panic!("the paired-sync net stopped: {e}"));
}

/// The effect `Round`.
async fn round<E: PairedSyncEngine>(
    shell: Shell,
    engine: Arc<E>,
    clock: Arc<dyn Clock>,
    request: EffectRequest,
) {
    let peer: EndpointId = request
        .subject
        .as_str()
        .parse()
        .expect("the subject of a round is a device key");
    let result = match engine.round(peer).await {
        Ok(()) => {
            let mut synced = request.input.clone();
            synced.insert(AT.to_string(), Value::Integer(clock.now_millis()));
            EffectResult::Done(vec![Output::new(SYNCED, &request.subject, synced)])
        }
        Err(RoundFailure::Unreachable(e)) => {
            EffectResult::Failed(Cause::retryable(format!("peer {peer}: {e:#}")))
        }
        Err(RoundFailure::Refused(e)) => {
            EffectResult::Failed(Cause::definite(format!("peer {peer}: {e:#}")))
        }
    };
    let broken = matches!(&result, EffectResult::Failed(cause) if cause.retryable);
    shell
        .apply(|exec, now| {
            // Before the end of the round, which can start a pause.
            let counted = match broken_rounds(exec, &request.subject) {
                (_, 0) if !broken => None,
                (count, in_a_row) => {
                    let row = if broken {
                        (count + 1, in_a_row + 1)
                    } else {
                        (count, 0)
                    };
                    let row = Content::from([
                        (COUNT.to_string(), Value::Integer(row.0)),
                        (IN_A_ROW.to_string(), Value::Integer(row.1)),
                    ]);
                    Some(exec.write(BROKEN, request.subject.as_str(), row, now)?)
                }
            };
            let mut stepped = Stepped::from(exec.complete(request.attempt, result, now)?);
            if let Some(counted) = counted {
                stepped.requests.splice(0..0, counted.requests);
                stepped.settled.splice(0..0, counted.settled);
            }
            Ok::<_, ExecError>(stepped)
        })
        .unwrap_or_else(|e| panic!("the paired-sync net stopped: {e}"));
}

/// The row `Broken` of `peer`: the count, and those in a row.
fn broken_rounds(exec: &Executor, peer: &Subject) -> (i64, i64) {
    let Some(broken) = exec.tokens().token(BROKEN, peer) else {
        return (0, 0);
    };
    match &broken.payload {
        Payload::Record(row) => match (row.get(COUNT), row.get(IN_A_ROW)) {
            (Some(Value::Integer(count)), Some(Value::Integer(in_a_row))) => (*count, *in_a_row),
            _ => panic!("Broken of {peer} holds {row:?}"),
        },
        other => panic!("Broken of {peer} holds {other:?}"),
    }
}

/// The effect `Pause`.
async fn pause(shell: Shell, request: EffectRequest) {
    let Some(Value::Integer(in_a_row)) = request.input.get(IN_A_ROW) else {
        panic!("a pause of {:?}", request.input);
    };
    tokio::time::sleep(pause_after(*in_a_row)).await;
    let count = request.input[COUNT].clone();
    let paused = Content::from([(COUNT.to_string(), count)]);
    let ended = Output::new(PAUSED, &request.subject, paused);
    shell
        .apply(|exec, now| {
            // A round that a newer input started runs now. When it breaks too,
            // it has a pause of its own.
            let running = Place::running(ROUND);
            let round = exec.tokens().token(running.as_str(), &request.subject);
            let outputs = if round.is_none() {
                vec![ended]
            } else {
                Vec::new()
            };
            exec.complete(request.attempt, EffectResult::Done(outputs), now)
                .map(Stepped::from)
        })
        .unwrap_or_else(|e| panic!("the paired-sync net stopped: {e}"));
}

/// Runs the rounds and the pauses. Ends once `Stopping` is marked and no
/// round, dialled or served, is in flight; its end aborts what still runs.
async fn drive<E: PairedSyncEngine>(shell: Shell, engine: Arc<E>, clock: Arc<dyn Clock>) {
    let mut rounds = JoinSet::new();
    loop {
        let requests = shell
            .step()
            .unwrap_or_else(|e| panic!("the paired-sync net stopped: {e}"));
        for request in requests {
            match &*request.transition {
                ROUND => rounds.spawn(round(shell.clone(), engine.clone(), clock.clone(), request)),
                PAUSE => rounds.spawn(pause(shell.clone(), request)),
                other => panic!("serve() runs its own effect, not drive(): {other}"),
            };
        }
        let stopped = shell.read(|exec| {
            exec.tokens().token(STOPPING, GLOBAL).is_some()
                && exec.in_flight().all(|(_, t, _, _)| t == PAUSE)
        });
        if stopped {
            return;
        }
        tokio::select! {
            () = shell.fired() => {}
            Some(ended) = rounds.join_next() => ended.expect("a paired-sync round panicked"),
        }
    }
}

/// A served round in flight. A round whose connection goes away is dropped at
/// any await, and a stop waits for it until it is completed here.
struct Serving<'a> {
    shell: &'a Shell,
    request: Option<EffectRequest>,
}

impl Drop for Serving<'_> {
    fn drop(&mut self) {
        // The dialer shows the failure; a mark here would gate nothing.
        if let Some(request) = self.request.take() {
            complete(self.shell, &request, EffectResult::Done(Vec::new()));
        }
    }
}

struct Tasks {
    commits: DebouncedCommitWorkerHandle,
    driver: JoinHandle<()>,
    observer: JoinHandle<()>,
}

/// The running paired-sync net of one session. A drop ends its rounds without
/// waiting for them; [`Self::stop`] waits.
pub struct PairedSyncNet<E: PairedSyncEngine> {
    shell: Shell,
    engine: Arc<E>,
    view: Arc<Unreachable>,
    served: AtomicU64,
    resumes: AtomicU64,
    tasks: Mutex<Option<Tasks>>,
}

impl<E: PairedSyncEngine> Drop for PairedSyncNet<E> {
    fn drop(&mut self) {
        if let Some(tasks) = self.tasks.lock().unwrap().take() {
            tasks.driver.abort();
            tasks.observer.abort();
        }
    }
}

impl<E: PairedSyncEngine> PairedSyncNet<E> {
    /// Starts the net over the main document `doc`. Every enrolled peer gets
    /// one round, unless a swap is unfinished.
    pub fn start(
        engine: Arc<E>,
        doc: Arc<LoroDoc>,
        bus: Arc<ConditionBus>,
        clock: Arc<dyn Clock>,
        boot: Boot,
    ) -> Self {
        let shell = Shell::new(net()).expect("the paired-sync net is well formed");
        put(&shell, LOCAL_COMMIT, GLOBAL, counter(SEQ, 0));
        put(&shell, RESUME, GLOBAL, counter(GENERATION, 0));
        if boot.swapping {
            put(&shell, SWAPPING, GLOBAL, Content::new());
        }
        for peer in &boot.enrolled {
            put(&shell, ENROLLED, &peer.to_string(), Content::new());
        }
        let view = Arc::new(Unreachable {
            shell: shell.clone(),
            bus,
            shown: Mutex::new(BTreeMap::new()),
        });
        let tasks = Tasks {
            commits: follow_local_commits(doc, shell.clone()),
            driver: tokio::spawn(drive(shell.clone(), engine.clone(), clock)),
            observer: tokio::spawn(observe(view.clone())),
        };
        Self {
            shell,
            engine,
            view,
            served: AtomicU64::new(0),
            resumes: AtomicU64::new(0),
            tasks: Mutex::new(Some(tasks)),
        }
    }

    pub fn shell(&self) -> &Shell {
        &self.shell
    }

    /// Lists `peer` as a paired device and starts the rounds with it. The
    /// owner calls this before it hands out its store: from the ledger row on,
    /// no cut of the history passes what `peer` has.
    pub async fn enroll(&self, peer: EndpointId) -> anyhow::Result<()> {
        self.engine.enroll(peer).await?;
        put(&self.shell, ENROLLED, &peer.to_string(), Content::new());
        Ok(())
    }

    /// The app came to the front: one round with each peer.
    pub fn resumed(&self) {
        let generation = self.resumes.fetch_add(1, Ordering::Relaxed) + 1;
        put(&self.shell, RESUME, GLOBAL, counter(GENERATION, generation));
    }

    /// The marker of the pairing swap is on disk.
    pub fn swap_begun(&self) {
        self.shell.read(|exec| {
            assert!(
                exec.tokens().subjects(ENROLLED).is_empty(),
                "a device swaps its store before it has a peer"
            );
        });
        put(&self.shell, SWAPPING, GLOBAL, Content::new());
    }

    /// The new store is in place; the caller removes the marker after the
    /// owner is enrolled, so a restart never finds a store without its peer.
    pub fn swap_ended(&self) {
        self.shell
            .apply(|exec, now| {
                assert!(
                    !exec.tokens().subjects(ENROLLED).is_empty(),
                    "a swap ends after the owner is enrolled"
                );
                exec.retract(SWAPPING, GLOBAL, now).map(Stepped::from)
            })
            .unwrap_or_else(|e| panic!("a swap ends once: {e}"));
    }

    /// Serves one round that `peer` dialled. A device that is swapping its
    /// store, stopping, or not paired with `peer` serves none.
    pub async fn serve(&self, peer: EndpointId, inbound: E::Inbound) -> Result<(), RoundFailure> {
        let n = self.served.fetch_add(1, Ordering::Relaxed);
        let mut serving = Serving {
            shell: &self.shell,
            request: None,
        };
        self.shell
            .apply(|exec, now| {
                let subject = serve_subject(peer, n);
                let occurrence = CallerId::new(&format!("serve#{n}"));
                let accepted =
                    exec.fire(SERVE, subject.as_str(), occurrence, Content::new(), now)?;
                let (own, others): (Vec<_>, Vec<_>) = accepted
                    .requests
                    .into_iter()
                    .partition(|r| r.subject == subject);
                serving.request = own.into_iter().next();
                Ok::<_, holon_net::exec::FireError>(Stepped {
                    requests: others,
                    settled: accepted.settled,
                })
            })
            .map_err(|e| {
                RoundFailure::Unreachable(
                    anyhow::Error::new(e)
                        .context(format!("this device serves {peer} no round now")),
                )
            })?;
        self.engine.serve(peer, inbound).await?;
        let request = serving
            .request
            .take()
            .expect("an accepted Serve is one effect");
        self.shell
            .apply(|exec, now| {
                let mut stepped = Stepped::from(exec.complete(
                    request.attempt,
                    EffectResult::Done(Vec::new()),
                    now,
                )?);
                let occurrence = CallerId::new(&format!("served#{n}"));
                let peer = peer.to_string();
                let fired = exec.fire(PEER_SERVED, &peer, occurrence, Content::new(), now)?;
                stepped.requests.extend(fired.requests);
                stepped.settled.extend(fired.settled);
                anyhow::Ok(stepped)
            })
            .unwrap_or_else(|e| panic!("the paired-sync net stopped: {e}"));
        Ok(())
    }

    /// Ends the net: from here no round starts and none is served, and this
    /// returns once the rounds in flight have ended.
    pub async fn stop(&self) -> anyhow::Result<()> {
        put(&self.shell, STOPPING, GLOBAL, Content::new());
        let Tasks {
            commits,
            driver,
            observer,
        } = self
            .tasks
            .lock()
            .unwrap()
            .take()
            .expect("the paired-sync net stops once");
        observer.abort();
        // An abort does not end a derivation that runs on another thread.
        let observed = observer.await;
        assert!(
            observed.as_ref().is_err_and(|e| e.is_cancelled()),
            "the observer of the paired-sync net ended by itself: {observed:?}"
        );
        self.view
            .show(&mut self.view.shown.lock().unwrap(), BTreeMap::new());
        commits
            .cancel()
            .await
            .map_err(|e| anyhow::anyhow!("the paired-sync net: {e}"))?;
        driver
            .await
            .map_err(|e| anyhow::anyhow!("the paired-sync net: {e}"))
    }
}

/// The input `LocalCommit`: one step for the local commits of a debounce
/// window. An import is no local commit, so it starts no round.
fn follow_local_commits(doc: Arc<LoroDoc>, shell: Shell) -> DebouncedCommitWorkerHandle {
    let mut seq = 0;
    let commit = move || {
        seq += 1;
        put(&shell, LOCAL_COMMIT, GLOBAL, counter(SEQ, seq));
        std::future::ready(Ok(()))
    };
    debounced_commit_worker::spawn(
        doc,
        debounced_commit_worker::local_only(),
        LOCAL_COMMIT_DEBOUNCE,
        "paired.sync",
        commit,
    )
}
