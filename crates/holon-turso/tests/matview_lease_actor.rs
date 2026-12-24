//! Contract of the actor-owned matview lifecycle, driven through `DbHandle`.
//!
//! Every assertion here relies on the actor's FIFO command queue rather than on
//! sleeping: `release_view_lease` is fire-and-forget, but the very next
//! `db.query(..)` is queued behind it, so by the time that query answers the
//! release (and any reap it triggered) has already run to completion. A test
//! that needed a sleep would be evidence that the lifecycle is NOT confined to
//! command processing.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::Context;
use std::task::Poll;
use std::task::Wake;
use std::task::Waker;

use futures::FutureExt;
use futures::future::BoxFuture;
use holon_api::Value;
use holon_core::storage::Result;
use holon_turso::matview_lease::LeaseGrant;
use holon_turso::matview_lease::MatviewStatsSnapshot;
use holon_turso::turso::DbHandle;
use holon_turso::turso::TursoBackend;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

const PROBE_SELECT: &str = "SELECT id, content FROM lease_probe";
const PROBE_VIEW: &str = "watch_view_probe";

async fn booted() -> DbHandle {
    let (_backend, db) = TursoBackend::new_in_memory()
        .await
        .expect("in-memory turso backend");
    db.execute_ddl("CREATE TABLE lease_probe (id TEXT PRIMARY KEY, content TEXT)")
        .await
        .expect("create probe table");
    // Leaked on purpose: the backend owns the connection the actor runs on, and
    // dropping it here would tear the actor down mid-test.
    std::mem::forget(_backend);
    db
}

async fn view_exists(db: &DbHandle, view_name: &str) -> bool {
    !db.query(
        &format!("SELECT name FROM sqlite_master WHERE type='view' AND name='{view_name}'"),
        HashMap::new(),
    )
    .await
    .expect("probe sqlite_master")
    .is_empty()
}

async fn watch_view_names(db: &DbHandle) -> Vec<String> {
    db.query(
        "SELECT name FROM sqlite_master WHERE type='view' AND name LIKE 'watch_view_%' ORDER BY \
         name",
        HashMap::new(),
    )
    .await
    .expect("probe sqlite_master")
    .iter()
    .filter_map(|row| match row.get("name") {
        Some(Value::String(name)) => Some(name.clone()),
        _ => None,
    })
    .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lease_materializes_the_view_and_its_release_reaps_it() {
    let db = booted().await;
    assert_eq!(db.matview_stats().leased_views, 0);

    let grant = db
        .acquire_view_lease(PROBE_VIEW, PROBE_SELECT)
        .await
        .expect("acquire lease");

    assert!(view_exists(&db, PROBE_VIEW).await);
    let stats = db.matview_stats();
    assert_eq!(
        (stats.leased_views, stats.active_leases, stats.pinned),
        (1, 1, 0)
    );

    db.release_view_lease(PROBE_VIEW, grant);

    assert!(
        !view_exists(&db, PROBE_VIEW).await,
        "the release and the reap are one command, so the next query already sees the view gone"
    );
    let stats = db.matview_stats();
    assert_eq!(
        (stats.leased_views, stats.active_leases, stats.pinned),
        (0, 0, 0)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_last_release_reaps() {
    let db = booted().await;

    let first = db
        .acquire_view_lease(PROBE_VIEW, PROBE_SELECT)
        .await
        .expect("first lease");
    let second = db
        .acquire_view_lease(PROBE_VIEW, PROBE_SELECT)
        .await
        .expect("second lease");
    assert_ne!(
        first.lease_id, second.lease_id,
        "each grant must be distinguishable"
    );

    let stats = db.matview_stats();
    assert_eq!((stats.leased_views, stats.active_leases), (1, 2));

    db.release_view_lease(PROBE_VIEW, first);
    assert!(
        view_exists(&db, PROBE_VIEW).await,
        "a view with a live lease left must not be reaped"
    );
    assert_eq!(db.matview_stats().active_leases, 1);

    db.release_view_lease(PROBE_VIEW, second);
    assert!(!view_exists(&db, PROBE_VIEW).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pin_outlives_a_whole_lease_cycle() {
    let db = booted().await;

    db.ensure_pinned_view(PROBE_VIEW, PROBE_SELECT)
        .await
        .expect("pin the view");
    assert_eq!(db.matview_stats().pinned, 1);

    let grant = db
        .acquire_view_lease(PROBE_VIEW, PROBE_SELECT)
        .await
        .expect("lease a pinned view");
    db.release_view_lease(PROBE_VIEW, grant);

    assert!(
        view_exists(&db, PROBE_VIEW).await,
        "a pin is never released, so the lease cycle above cannot reap the view"
    );
    let stats = db.matview_stats();
    assert_eq!(
        (stats.leased_views, stats.active_leases, stats.pinned),
        (1, 0, 1)
    );
}

/// The `Creating` state: leases taken while the `CREATE` is parked on the
/// deferred-DDL queue must all be granted once the base table shows up.
#[tokio::test(flavor = "multi_thread")]
async fn leases_taken_while_the_create_is_parked_are_all_granted() {
    let (_backend, db) = TursoBackend::new_in_memory()
        .await
        .expect("in-memory turso backend");
    std::mem::forget(_backend);

    let deferred_view = "watch_view_deferred";
    let deferred_select = "SELECT id FROM arrives_later";

    let a = tokio::spawn({
        let db = db.clone();
        async move { db.acquire_view_lease(deferred_view, deferred_select).await }
    });
    let b = tokio::spawn({
        let db = db.clone();
        async move { db.acquire_view_lease(deferred_view, deferred_select).await }
    });

    // Let both acquires reach the actor before the dependency arrives; without
    // this the test could pass by taking the ordinary immediate-create path.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        !view_exists(&db, deferred_view).await,
        "the CREATE must stay parked while its base table is missing"
    );

    db.execute_ddl("CREATE TABLE arrives_later (id TEXT PRIMARY KEY)")
        .await
        .expect("create the awaited base table");

    let first = a.await.expect("join a").expect("first lease granted");
    let second = b.await.expect("join b").expect("second lease granted");
    assert_ne!(first.lease_id, second.lease_id);
    assert!(view_exists(&db, deferred_view).await);
    assert_eq!(db.matview_stats().active_leases, 2);

    db.release_view_lease(deferred_view, first);
    db.release_view_lease(deferred_view, second);
    assert!(!view_exists(&db, deferred_view).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn reset_drops_every_watch_view_and_makes_older_grants_inert() {
    let db = booted().await;

    let stale = db
        .acquire_view_lease(PROBE_VIEW, PROBE_SELECT)
        .await
        .expect("acquire lease");
    assert_eq!(watch_view_names(&db).await, vec![PROBE_VIEW.to_string()]);

    let dropped = db.reset_watch_views().await.expect("reset watch views");
    assert_eq!(dropped, 1);
    assert!(watch_view_names(&db).await.is_empty());
    assert_eq!(db.matview_stats().leased_views, 0);

    // The pre-reset grant now names a view of a bygone generation. Releasing it
    // must not touch the view the next acquire creates.
    db.release_view_lease(PROBE_VIEW, stale);
    let fresh = db
        .acquire_view_lease(PROBE_VIEW, PROBE_SELECT)
        .await
        .expect("re-acquire after reset");
    assert!(view_exists(&db, PROBE_VIEW).await);
    assert_eq!(db.matview_stats().active_leases, 1);

    db.release_view_lease(PROBE_VIEW, fresh);
    assert!(!view_exists(&db, PROBE_VIEW).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unparseable_select_fails_before_it_reaches_the_actor() {
    let db = booted().await;

    let err = db
        .acquire_view_lease(PROBE_VIEW, "SELECT FROM WHERE ((")
        .await
        .expect_err("a malformed SELECT must not be queued as DDL");
    let message = err.to_string();
    assert!(
        message.contains("failed to parse"),
        "the error must name the parse failure, got: {message}"
    );
    assert_eq!(db.matview_stats().leased_views, 0);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum View {
    Probe,
    /// Reads `Probe`: its CREATE waits for it, and holding it keeps `Probe`.
    Over,
    /// Its CREATE waits for `Op::CreateBase`.
    Deferred,
    /// Its CREATE fails.
    Broken,
}

const VIEWS: [View; 4] = [View::Probe, View::Over, View::Deferred, View::Broken];

impl View {
    fn name(self) -> &'static str {
        match self {
            Self::Probe => PROBE_VIEW,
            Self::Over => "watch_view_over",
            Self::Deferred => "watch_view_deferred",
            Self::Broken => "watch_view_broken",
        }
    }

    fn select(self) -> &'static str {
        match self {
            Self::Probe => PROBE_SELECT,
            Self::Over => "SELECT id FROM watch_view_probe",
            Self::Deferred => "SELECT id FROM arrives_later",
            Self::Broken => "SELECT no_such_column FROM lease_probe",
        }
    }
}

/// How long a caller waits for its answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Until {
    /// It reads the answer.
    Read,
    /// It is gone when the answer comes, and never reads it.
    Answered,
    /// It is gone before the actor takes its request.
    Sent,
}

const UNTIL: [Until; 3] = [Until::Read, Until::Answered, Until::Sent];

#[derive(Debug, Clone, Copy)]
enum Op {
    Lease(View, Until),
    Pin(View, Until),
    /// Give back one of the grants answered in earlier rounds, by index modulo
    /// their number; without one, nothing.
    Release(usize),
    CreateBase,
    Reset,
}

fn op() -> impl Strategy<Value = Op> {
    let view = || prop::sample::select(VIEWS.to_vec());
    let until = || prop_oneof![4 => Just(Until::Read), 1 => prop::sample::select(UNTIL.to_vec())];
    prop_oneof![
        5 => (view(), until()).prop_map(|(view, until)| Op::Lease(view, until)),
        2 => (view(), until()).prop_map(|(view, until)| Op::Pin(view, until)),
        5 => (0..8usize).prop_map(Op::Release),
        1 => Just(Op::CreateBase),
        1 => Just(Op::Reset),
    ]
}

/// A caller, and whether it is still there for the answer to its lease or pin.
#[derive(Debug, Clone, Copy)]
struct Asked {
    caller: usize,
    pin: bool,
    gone: bool,
}

enum Owned {
    Creating(Vec<Asked>),
    Live { leases: u64, pinned: bool },
}

/// What the actor owns after each command, and what each answer must show.
#[derive(Default)]
struct Model {
    views: BTreeMap<View, Owned>,
    base_exists: bool,
    generation: u64,
    /// The answers of this round by caller: whether it is a success, and the
    /// counters with it.
    answers: BTreeMap<usize, (bool, MatviewStatsSnapshot)>,
    /// By caller: the lease generation in which it was answered.
    generation_of: BTreeMap<usize, u64>,
}

impl Model {
    fn stats(&self) -> MatviewStatsSnapshot {
        let live = self.views.values().filter_map(|owned| match owned {
            Owned::Creating(_) => None,
            Owned::Live { leases, pinned } => Some((*leases, u64::from(*pinned))),
        });
        MatviewStatsSnapshot {
            leased_views: self.views.len() as u64,
            active_leases: live.clone().map(|(leases, _)| leases).sum(),
            pinned: live.map(|(_, pinned)| pinned).sum(),
        }
    }

    fn is_live(&self, view: View) -> bool {
        matches!(self.views.get(&view), Some(Owned::Live { .. }))
    }

    fn live_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .views
            .keys()
            .filter(|view| self.is_live(**view))
            .map(|view| view.name().to_string())
            .collect();
        names.sort();
        names
    }

    fn answer(&mut self, caller: usize, ok: bool) {
        let earlier = self.answers.insert(caller, (ok, self.stats()));
        assert!(earlier.is_none(), "caller {caller} is answered twice");
        self.generation_of.insert(caller, self.generation);
    }

    fn take(&mut self, view: View, asked: Asked) {
        match self.views.get_mut(&view) {
            Some(Owned::Creating(waiters)) => waiters.push(asked),
            Some(Owned::Live { .. }) => self.serve(view, vec![asked]),
            None => {
                self.views.insert(view, Owned::Creating(vec![asked]));
                self.run_ready_creates();
            }
        }
    }

    fn live(&mut self, view: View) -> (&mut u64, &mut bool) {
        match self.views.get_mut(&view) {
            Some(Owned::Live { leases, pinned }) => (leases, pinned),
            _ => panic!("{view:?} is not live"),
        }
    }

    fn serve(&mut self, view: View, waiters: Vec<Asked>) {
        for Asked { caller, pin, gone } in waiters {
            let (leases, pinned) = self.live(view);
            *pinned |= pin;
            *leases += u64::from(!pin && !gone);
            if !gone {
                self.answer(caller, true);
            }
        }
        self.reap_unheld(view);
    }

    fn reap_unheld(&mut self, view: View) {
        let kept_by_over = view == View::Probe && self.is_live(View::Over);
        let (leases, pinned) = self.live(view);
        if *leases == 0 && !*pinned && !kept_by_over {
            self.views.remove(&view);
        }
    }

    fn run_ready_creates(&mut self) {
        while let Some(view) = VIEWS.into_iter().find(|view| {
            matches!(self.views.get(view), Some(Owned::Creating(_)))
                && match view {
                    View::Probe | View::Broken => true,
                    View::Over => self.is_live(View::Probe),
                    View::Deferred => self.base_exists,
                }
        }) {
            let Some(Owned::Creating(waiters)) = self.views.remove(&view) else {
                unreachable!("found as Creating");
            };
            if view == View::Broken {
                self.fail(waiters);
            } else {
                self.views.insert(
                    view,
                    Owned::Live {
                        leases: 0,
                        pinned: false,
                    },
                );
                self.serve(view, waiters);
            }
        }
    }

    fn fail(&mut self, waiters: Vec<Asked>) {
        for asked in waiters.into_iter().filter(|asked| !asked.gone) {
            self.answer(asked.caller, false);
        }
    }

    fn release(&mut self, view: View, generation: u64) {
        if generation == self.generation {
            *self.live(view).0 -= 1;
            self.reap_unheld(view);
        }
    }

    fn reset(&mut self, caller: usize) {
        self.generation += 1;
        for owned in std::mem::take(&mut self.views).into_values() {
            if let Owned::Creating(waiters) = owned {
                self.fail(waiters);
            }
        }
        self.answer(caller, true);
    }
}

/// Reads the counters inside the wake-up that the actor's answer causes: no
/// caller can read them earlier, so no scheduling can hide a late count.
struct ReadAtAnswer {
    db: DbHandle,
    read: Arc<Mutex<Option<MatviewStatsSnapshot>>>,
}

impl Wake for ReadAtAnswer {
    fn wake(self: Arc<Self>) {
        *self.read.lock().expect("read") = Some(self.db.matview_stats());
    }
}

type Answer = Result<Option<(View, LeaseGrant)>>;

fn request(db: &DbHandle, op: Op) -> BoxFuture<'static, Answer> {
    let db = db.clone();
    async move {
        match op {
            Op::Lease(view, _) => db
                .acquire_view_lease(view.name(), view.select())
                .await
                .map(|grant| Some((view, grant))),
            Op::Pin(view, _) => db
                .ensure_pinned_view(view.name(), view.select())
                .await
                .map(|()| None),
            Op::CreateBase => db
                .execute_ddl("CREATE TABLE IF NOT EXISTS arrives_later (id TEXT PRIMARY KEY)")
                .await
                .map(|()| None),
            Op::Reset => db.reset_watch_views().await.map(|_| None),
            Op::Release(_) => unreachable!("a release has no answer"),
        }
    }
    .boxed()
}

/// A caller and its request, polled by hand: once to send it, and again when
/// the actor has worked through the round.
struct Caller {
    request: BoxFuture<'static, Answer>,
    waker: Waker,
    read: Arc<Mutex<Option<MatviewStatsSnapshot>>>,
}

impl Caller {
    fn new(db: &DbHandle, op: Op) -> Self {
        let read = Arc::new(Mutex::new(None));
        Self {
            request: request(db, op),
            waker: Waker::from(Arc::new(ReadAtAnswer {
                db: db.clone(),
                read: read.clone(),
            })),
            read,
        }
    }

    fn poll(&mut self) -> Option<(Answer, MatviewStatsSnapshot)> {
        let mut cx = Context::from_waker(&self.waker);
        let Poll::Ready(answer) = self.request.as_mut().poll(&mut cx) else {
            return None;
        };
        let read = self.read.lock().expect("read").take();
        Some((answer, read.expect("the answer wakes its caller")))
    }
}

/// One thread: all commands of a round are in the queue before the actor takes
/// the first, and each caller waits when its answer comes.
fn counters_follow_every_answer(rounds: &[Vec<Op>]) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let db = booted().await;
        let mut model = Model::default();
        let mut waiting: BTreeMap<usize, (Op, Caller)> = BTreeMap::new();
        let mut held: Vec<(View, LeaseGrant)> = Vec::new();
        let mut callers = 0usize..;

        // The empty round shows what the last unread answers gave back.
        for (round, ops) in rounds.iter().chain([&Vec::new()]).enumerate() {
            for op in ops {
                if let Op::Release(index) = op {
                    if !held.is_empty() {
                        let (view, grant) = held.remove(index % held.len());
                        db.release_view_lease(view.name(), grant);
                        model.release(view, grant.generation);
                    }
                    continue;
                }
                // The reset fails when a view that it drops has a live reader.
                if matches!(op, Op::Reset) && model.is_live(View::Over) {
                    continue;
                }
                let id = callers.next().expect("endless");
                let mut caller = Caller::new(&db, *op);
                assert!(caller.poll().is_none(), "answered before the actor ran");
                let asked = |pin, until| Asked {
                    caller: id,
                    pin,
                    gone: until == Until::Sent,
                };
                match *op {
                    Op::Lease(view, until) => model.take(view, asked(false, until)),
                    Op::Pin(view, until) => model.take(view, asked(true, until)),
                    Op::CreateBase => {
                        model.base_exists = true;
                        model.run_ready_creates();
                        model.answer(id, true);
                    }
                    Op::Reset => model.reset(id),
                    Op::Release(_) => unreachable!("sent above"),
                }
                if !matches!(op, Op::Lease(_, Until::Sent) | Op::Pin(_, Until::Sent)) {
                    waiting.insert(id, (*op, caller));
                }
            }

            let live = watch_view_names(&db).await;
            let settled = db.matview_stats();
            let expected = std::mem::take(&mut model.answers);
            let mut answers = BTreeMap::new();
            let mut unread = Vec::new();
            waiting.retain(|id, (op, caller)| {
                if let Op::Lease(view, Until::Answered) = *op {
                    let Some(stats) = *caller.read.lock().expect("read") else {
                        return true;
                    };
                    let ok = expected.get(id).is_some_and(|(ok, _)| *ok);
                    answers.insert(*id, (ok, stats));
                    if ok {
                        unread.push((view, model.generation_of[id]));
                    }
                    return false;
                }
                let Some((answer, stats)) = caller.poll() else {
                    return true;
                };
                if let Err(e) = &answer {
                    eprintln!("caller {id}, {op:?}: {e}");
                }
                answers.insert(*id, (answer.is_ok(), stats));
                held.extend(answer.ok().flatten());
                false
            });

            let at = format!("round {round} of {rounds:?}");
            assert_eq!(
                answers, expected,
                "the counters with each answer (by caller), {at}"
            );
            assert_eq!(settled, model.stats(), "the counters after {at}");
            assert_eq!(live, model.live_names(), "the views after {at}");
            for (view, generation) in unread {
                model.release(view, generation);
            }
        }
    });
}

/// Each way in which the actor answers a caller or drops a view.
#[rustfmt::skip]
fn fixed_rounds() -> Vec<Vec<Vec<Op>>> {
    use Op::*;
    use Until::*;
    use View::*;
    vec![
        // The CREATE runs at once.
        vec![vec![Lease(Probe, Read)], vec![Release(0)]],
        vec![vec![Pin(Probe, Read)]],
        // The view is live.
        vec![vec![Lease(Probe, Read)], vec![Lease(Probe, Read), Pin(Probe, Read), Lease(Probe, Read)], vec![Release(0), Release(0), Release(0)]],
        // The CREATE waits, with several callers behind it.
        vec![vec![Lease(Deferred, Read), Pin(Deferred, Read), Lease(Deferred, Read)], vec![CreateBase], vec![Release(0), Release(0)]],
        vec![vec![Lease(Over, Read), Lease(Over, Read)], vec![Lease(Probe, Read)]],
        // The CREATE fails.
        vec![vec![Lease(Broken, Read)], vec![Pin(Broken, Read), Lease(Broken, Read)]],
        // A reset ends live views and waiting callers, and a grant from before it is inert.
        vec![vec![Lease(Probe, Read), Lease(Deferred, Read), Pin(Deferred, Read)], vec![Reset, Lease(Probe, Read)], vec![Release(0)], vec![Release(0)]],
        // A view without a lease stays while a view that reads it is held.
        vec![vec![Lease(Probe, Read), Lease(Over, Read)], vec![Release(0)], vec![Release(0)]],
        // The caller is gone: the CREATE runs at once, the view is live, the CREATE waits.
        vec![vec![Lease(Probe, Sent)], vec![Lease(Probe, Answered)], vec![Pin(Probe, Sent)]],
        vec![vec![Lease(Probe, Read)], vec![Lease(Probe, Sent), Lease(Probe, Answered), Pin(Probe, Answered)], vec![Release(0)]],
        vec![vec![Lease(Deferred, Sent), Lease(Deferred, Read), Lease(Deferred, Answered)], vec![CreateBase], vec![Release(0)]],
        vec![vec![Lease(Deferred, Sent), Pin(Deferred, Sent)], vec![CreateBase]],
        vec![vec![Lease(Broken, Sent), Lease(Broken, Answered)]],
        // The reset runs after the answer that nobody read.
        vec![vec![Lease(Probe, Answered), Reset, Lease(Probe, Read)]],
    ]
}

#[test]
fn the_counters_show_a_command_as_soon_as_it_is_answered() {
    for rounds in fixed_rounds() {
        counters_follow_every_answer(&rounds);
    }
    TestRunner::new(ProptestConfig::with_cases(64))
        .run(
            &prop::collection::vec(prop::collection::vec(op(), 1..6), 1..8),
            |rounds| {
                counters_follow_every_answer(&rounds);
                Ok(())
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));
}
