//! The join net alone, and the join net with a double for the copy and the
//! exchange, over drawn orders of what the person and the other device do.

use std::io::Write;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use proptest::prelude::*;
use proptest::test_runner::TestRunner;
use tokio::sync::mpsc;

use super::*;

fn marked(shell: &Shell, place: &str) -> bool {
    shell.read(|exec| exec.tokens().token(place, SUBJECT).is_some())
}

/// Runs `check` on the fixed cases, then on `cases` drawn ones.
fn over<T: std::fmt::Debug + Clone>(
    fixed: &[&[T]],
    drawn: impl Strategy<Value = Vec<T>>,
    cases: u32,
    check: impl Fn(&[T]),
) {
    for case in fixed {
        check(case);
    }
    TestRunner::new(ProptestConfig {
        cases,
        max_shrink_iters: 30,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&drawn, |case| {
        check(&case);
        Ok(())
    })
    .unwrap_or_else(|e| panic!("{e}"));
}

#[derive(Debug, Clone, Copy)]
enum Event {
    Join,
    Cancel,
    /// The task of the copy ends by itself, well or not.
    CopyEnds(bool),
    /// The oldest effect that runs has ended.
    EffectEnds,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum At {
    Idle,
    Copying,
    Cancelling,
    Swapping,
    EndingFailed,
}

fn check_net(events: &[Event]) {
    let shell = Shell::new(net()).expect("well formed");
    put(&shell, NO_JOIN_RUNS);
    let mut at = At::Idle;
    let mut copy_runs = false;
    let mut effects: Vec<EffectRequest> = Vec::new();
    for (n, event) in events.iter().enumerate() {
        let context = format!("event {n} of {events:?}");
        let fire = |transition: &str| {
            let occurrence = OccurrenceId::caller(&n.to_string());
            shell.fire(transition, SUBJECT, occurrence).is_ok()
        };
        match event {
            Event::Join => {
                assert_eq!(fire(JOIN), at == At::Idle, "a join in {at:?}: {context}");
                if at == At::Idle {
                    at = At::Copying;
                }
            }
            Event::Cancel => {
                assert_eq!(
                    fire(CANCEL),
                    at == At::Copying,
                    "a cancel in {at:?}: {context}"
                );
                if at == At::Copying {
                    at = At::Cancelling;
                }
            }
            Event::CopyEnds(well) if copy_runs => {
                copy_runs = false;
                put(&shell, if *well { COPIED } else { COPY_FAILED });
                at = match (at, well) {
                    (At::Copying, true) => At::Swapping,
                    (At::Copying, false) => At::EndingFailed,
                    (at, _) => at,
                };
            }
            Event::EffectEnds if !effects.is_empty() => {
                let ended = effects.remove(0);
                let mut outputs = vec![];
                if &*ended.transition != START_COPY {
                    copy_runs = false;
                    at = At::Idle;
                    outputs.push(Output::new(NO_JOIN_RUNS, &ended.subject, Content::new()));
                }
                shell
                    .complete(&ended, EffectResult::Done(outputs))
                    .expect("completes");
            }
            Event::CopyEnds(_) | Event::EffectEnds => {}
        }
        for request in shell.step().expect("steps") {
            let fits = match &*request.transition {
                START_COPY => {
                    copy_runs = true;
                    at == At::Copying
                }
                STOP_COPY => at == At::Cancelling,
                END_FAILED_COPY => at == At::EndingFailed,
                EXCHANGE => at == At::Swapping,
                other => panic!("'{other}' has no effect"),
            };
            assert!(fits, "{} runs in {at:?}: {context}", request.transition);
            effects.push(request);
        }
        let stops = effects.iter().any(|e| &*e.transition == STOP_COPY);
        let starts = effects.iter().any(|e| &*e.transition == START_COPY);
        assert!(
            !(stops && starts),
            "a copy stops while it starts: {context}"
        );
        assert_eq!(marked(&shell, NO_JOIN_RUNS), at == At::Idle, "{context}");
        assert!(!marked(&shell, COPIED), "a late copy stays: {context}");
        assert!(
            !marked(&shell, COPY_FAILED),
            "a late failure stays: {context}"
        );
    }
}

/// Every order of the events, also those that a run of the driver meets only
/// in a rare moment, such as a copy that ends while it is stopped.
#[test]
fn one_join_runs_at_a_time_and_each_gives_the_token_back() {
    use Event::*;
    let fixed: [&[Event]; 3] = [
        // The end of a cancelled copy does not reach the next join.
        &[
            Join,
            EffectEnds,
            Cancel,
            CopyEnds(true),
            EffectEnds,
            Join,
            EffectEnds,
            Cancel,
            CopyEnds(false),
            EffectEnds,
            Join,
        ],
        &[Join, Cancel, EffectEnds, EffectEnds, Join],
        &[
            Join,
            EffectEnds,
            CopyEnds(true),
            Cancel,
            Join,
            EffectEnds,
            Join,
        ],
    ];
    let event = prop_oneof![
        2 => Just(Join),
        2 => Just(Cancel),
        3 => any::<bool>().prop_map(CopyEnds),
        4 => Just(EffectEnds),
    ];
    over(&fixed, prop::collection::vec(event, 1..40), 512, check_net);
}

/// How a step of the double ends.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Way {
    Well,
    Fails,
    Panics,
}

#[derive(Debug, Clone, Copy)]
enum Step {
    /// This many joins at once.
    Join(usize),
    Cancel,
    CopyEnds(Way),
    /// The copy ends well in the moment of the cancel.
    CopyEndsAndCancel,
    ExchangeEnds(Way),
    /// From here on the staging folder can, or cannot, be removed.
    Removable(bool),
}

/// The two stores of the double: a staging folder, and what runs on it.
struct World {
    dir: tempfile::TempDir,
    copies: AtomicUsize,
    exchanges: AtomicUsize,
    invites: Mutex<Vec<String>>,
    removable: AtomicBool,
    /// Tells the step that runs how it ends.
    orders: mpsc::UnboundedSender<Way>,
    ordered: tokio::sync::Mutex<mpsc::UnboundedReceiver<Way>>,
}

struct Running<'a>(&'a AtomicUsize);

impl<'a> Running<'a> {
    fn new(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl World {
    fn staging(&self) -> std::path::PathBuf {
        self.dir.path().join("staging")
    }

    async fn ordered(&self, what: &str) -> anyhow::Result<()> {
        match self.ordered.lock().await.recv().await.expect("an order") {
            Way::Well => Ok(()),
            Way::Fails => anyhow::bail!("{what} failed"),
            Way::Panics => panic!("{what} panicked"),
        }
    }
}

struct Double(Arc<World>);

#[async_trait::async_trait]
impl JoinSteps for Double {
    type Staged = &'static str;

    async fn copy(&self, invite: Secret<String>) -> anyhow::Result<&'static str> {
        // An order that a cancelled copy did not take.
        while self.0.ordered.lock().await.try_recv().is_ok() {}
        std::fs::create_dir_all(self.0.staging())?;
        self.0.invites.lock().unwrap().push(invite.expose().clone());
        let _running = Running::new(&self.0.copies);
        self.0.ordered("the copy").await?;
        Ok("staged")
    }

    async fn remove_staging(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.0.removable.load(Ordering::SeqCst),
            "the folder is held"
        );
        // A copy that was stopped before its first step made no folder.
        if self.0.staging().exists() {
            std::fs::remove_dir_all(self.0.staging())?;
        }
        Ok(())
    }

    async fn exchange(&self, staged: &'static str) -> anyhow::Result<Value> {
        assert_eq!(staged, "staged");
        let _running = Running::new(&self.0.exchanges);
        let ended = self.0.ordered("the exchange").await;
        std::fs::remove_dir_all(self.0.staging())?;
        ended.map(|()| Value::String("joined".to_string()))
    }
}

/// Every line that this process logs.
fn log() -> &'static Mutex<Vec<u8>> {
    static LOG: OnceLock<Mutex<Vec<u8>>> = OnceLock::new();
    struct Sink;
    impl Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            log().lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    static SUBSCRIBED: std::sync::Once = std::sync::Once::new();
    let log = LOG.get_or_init(Default::default);
    SUBSCRIBED.call_once(|| {
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(|| Sink)
            .init();
    });
    log
}

fn holds(text: &[u8], needle: &str) -> bool {
    text.windows(needle.len()).any(|w| w == needle.as_bytes())
}

const LIMIT: Duration = Duration::from_secs(5);

struct Rig {
    net: JoinNet<Double>,
    world: Arc<World>,
    at: At,
    waiter: Option<JoinWaiter>,
    accepted: Vec<String>,
    folder: bool,
    removable: bool,
}

impl Rig {
    async fn until(&self, what: &str, holds: impl Fn(&Self) -> bool) {
        let wait = async {
            while !holds(self) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::time::timeout(LIMIT, wait)
            .await
            .unwrap_or_else(|_| panic!("not within {LIMIT:?}: {what}"));
    }

    /// The join has ended: its waiter hears `end`, and the token is back.
    async fn ended(&mut self, end: JoinEnd) {
        let waiter = self.waiter.take().expect("a join runs");
        let told = tokio::time::timeout(LIMIT, waiter.end())
            .await
            .expect("the waiter hears the end");
        assert_eq!(told, end);
        assert!(
            marked(&self.net.shell, NO_JOIN_RUNS),
            "told before the token was back"
        );
        self.at = At::Idle;
    }

    /// The end `end` of a join whose copy was thrown away.
    async fn ended_without_exchange(&mut self, end: JoinEnd, why: &str) {
        self.folder = !self.removable;
        let end = if self.removable {
            end
        } else {
            JoinEnd::Failed(format!(
                "{why}; its copy is still on the disk: the folder is held"
            ))
        };
        self.ended(end).await;
    }

    async fn join(&mut self, at_once: usize) {
        static ISSUED: AtomicUsize = AtomicUsize::new(0);
        let invites: Vec<String> = (0..at_once)
            .map(|_| {
                format!(
                    "invite-{}-of-the-double",
                    ISSUED.fetch_add(1, Ordering::Relaxed)
                )
            })
            .collect();
        let start = std::sync::Barrier::new(at_once);
        let answers: Vec<_> = std::thread::scope(|scope| {
            let threads: Vec<_> = invites
                .iter()
                .map(|invite| {
                    scope.spawn(|| {
                        start.wait();
                        self.net.join(Secret::new(invite.clone()))
                    })
                })
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        let mut taken: Vec<_> = answers
            .into_iter()
            .zip(invites)
            .filter_map(|(answer, invite)| answer.ok().map(|waiter| (waiter, invite)))
            .collect();
        let expected = usize::from(self.at == At::Idle);
        assert_eq!(taken.len(), expected, "joins accepted in {:?}", self.at);
        if let Some((waiter, invite)) = taken.pop() {
            self.waiter = Some(waiter);
            self.accepted.push(invite);
            self.at = At::Copying;
            self.folder = true;
        }
    }

    async fn step(&mut self, step: Step) {
        match step {
            Step::Join(at_once) => self.join(at_once).await,
            Step::Cancel => {
                let accepted = self.net.cancel().is_ok();
                assert_eq!(
                    accepted,
                    self.at == At::Copying,
                    "a cancel in {:?}",
                    self.at
                );
                if accepted {
                    self.ended_without_exchange(JoinEnd::Cancelled, "the join was cancelled")
                        .await;
                }
            }
            Step::CopyEndsAndCancel if self.at == At::Copying => {
                self.world.orders.send(Way::Well).unwrap();
                if self.net.cancel().is_ok() {
                    self.ended_without_exchange(JoinEnd::Cancelled, "the join was cancelled")
                        .await;
                } else {
                    self.at = At::Swapping;
                }
            }
            Step::CopyEnds(way) if self.at == At::Copying => {
                self.world.orders.send(way).unwrap();
                let why = match way {
                    Way::Well => {
                        self.at = At::Swapping;
                        return;
                    }
                    Way::Fails => "the copy failed",
                    Way::Panics => "the join panicked: the copy panicked",
                };
                self.ended_without_exchange(JoinEnd::Failed(why.to_string()), why)
                    .await;
            }
            Step::ExchangeEnds(way) if self.at == At::Swapping => {
                self.world.orders.send(way).unwrap();
                // The net leaves the folder of a broken exchange alone: a
                // restart may need it.
                self.folder = way == Way::Panics;
                self.ended(match way {
                    Way::Well => JoinEnd::Joined(Value::String("joined".to_string())),
                    Way::Fails => JoinEnd::Failed("the exchange failed".to_string()),
                    Way::Panics => {
                        JoinEnd::Failed("the join panicked: the exchange panicked".to_string())
                    }
                })
                .await;
            }
            Step::Removable(removable) => {
                self.removable = removable;
                self.world.removable.store(removable, Ordering::SeqCst);
            }
            Step::CopyEndsAndCancel | Step::CopyEnds(_) | Step::ExchangeEnds(_) => {}
        }
    }

    async fn check(&self) {
        let count = |at| usize::from(self.at == at);
        self.until(&format!("the state of {:?}", self.at), |rig| {
            rig.world.copies.load(Ordering::SeqCst) == count(At::Copying)
                && rig.world.exchanges.load(Ordering::SeqCst) == count(At::Swapping)
        })
        .await;
        assert_eq!(
            self.world.staging().exists(),
            self.folder,
            "the staging folder"
        );
        assert_eq!(*self.world.invites.lock().unwrap(), self.accepted);
        let tokens = self.net.shell.read(|exec| {
            let places = exec.places().keys();
            let rows = places.flat_map(|p| exec.tokens().row(p.as_str(), SUBJECT));
            format!("{:?}", rows.collect::<Vec<_>>())
        });
        for invite in &self.accepted {
            assert!(
                !holds(tokens.as_bytes(), invite),
                "a token holds the invite"
            );
        }
    }
}

async fn check_join(steps: &[Step]) {
    log();
    let (orders, ordered) = mpsc::unbounded_channel();
    let world = Arc::new(World {
        dir: tempfile::tempdir().expect("a folder"),
        copies: AtomicUsize::new(0),
        exchanges: AtomicUsize::new(0),
        invites: Mutex::default(),
        removable: AtomicBool::new(true),
        orders,
        ordered: tokio::sync::Mutex::new(ordered),
    });
    let mut rig = Rig {
        net: JoinNet::start(Double(world.clone())),
        world: world.clone(),
        at: At::Idle,
        waiter: None,
        accepted: Vec::new(),
        folder: false,
        removable: true,
    };
    for step in steps {
        rig.step(*step).await;
        rig.check().await;
    }

    let Rig {
        net,
        waiter,
        accepted,
        ..
    } = rig;
    drop(net);
    if let Some(waiter) = waiter {
        let told = tokio::time::timeout(LIMIT, waiter.end()).await;
        assert_eq!(told.expect("the waiter hears the stop"), JoinEnd::Stopped);
    }
    let stopped = async {
        while world.copies.load(Ordering::SeqCst) + world.exchanges.load(Ordering::SeqCst) > 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::time::timeout(LIMIT, stopped)
        .await
        .expect("the stop of the session ends the join");
    let log = std::mem::take(&mut *log().lock().unwrap());
    for invite in accepted {
        assert!(!holds(&log, &invite), "the log holds the invite");
    }
}

#[test]
fn a_join_ends_once_and_its_copy_ends_with_it() {
    use Step::*;
    use Way::*;
    let fixed: [&[Step]; 5] = [
        &[
            Join(2),
            CopyEnds(Well),
            Cancel,
            Join(1),
            ExchangeEnds(Well),
            Join(1),
        ],
        &[Join(1), Join(1), Cancel, Join(1), CopyEnds(Well)],
        &[Join(1), CopyEnds(Fails), Join(1), CopyEnds(Panics), Join(1)],
        &[
            Join(1),
            CopyEnds(Well),
            ExchangeEnds(Fails),
            Join(1),
            CopyEnds(Well),
            ExchangeEnds(Panics),
            Join(1),
            CopyEndsAndCancel,
        ],
        &[
            Removable(false),
            Join(1),
            Cancel,
            Join(1),
            CopyEnds(Fails),
            Removable(true),
            Join(1),
            Cancel,
        ],
    ];
    let way = || prop_oneof![3 => Just(Well), 1 => Just(Fails), 1 => Just(Panics)];
    let step = prop_oneof![
        4 => (1..4usize).prop_map(Join),
        2 => Just(Cancel),
        3 => way().prop_map(CopyEnds),
        1 => Just(CopyEndsAndCancel),
        3 => way().prop_map(ExchangeEnds),
        1 => any::<bool>().prop_map(Removable),
    ];
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    over(&fixed, prop::collection::vec(step, 1..24), 96, |steps| {
        runtime.block_on(check_join(steps));
    });
}
