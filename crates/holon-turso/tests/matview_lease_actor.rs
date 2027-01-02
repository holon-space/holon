//! Contract of the actor-owned matview lifecycle, driven through `DbHandle`.
//!
//! Every assertion here relies on the actor's FIFO command queue rather than on
//! sleeping: `release_view_lease` is fire-and-forget, but the very next
//! `db.query(..)` is queued behind it, so by the time that query answers the
//! release has already run to completion. Only the drop of an idle view waits
//! for time, and `idle_views::clean_up` lets that time pass.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::Context;
use std::task::Poll;
use std::task::Wake;
use std::task::Waker;

use futures::FutureExt;
use futures::future::BoxFuture;
use holon_api::TestClock;
use holon_api::Value;
use holon_core::storage::Result;
use holon_turso::matview_lease::LeaseGrant;
use holon_turso::matview_lease::MatviewStatsSnapshot;
use holon_turso::turso::DbHandle;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

use crate::idle_views;
use crate::idle_views::exists as view_exists;

const PROBE_SELECT: &str = "SELECT id, content FROM lease_probe";
const PROBE_VIEW: &str = "watch_view_probe";

async fn booted() -> (DbHandle, TestClock) {
    let (db, clock) = idle_views::in_memory();
    db.execute_ddl("CREATE TABLE lease_probe (id TEXT PRIMARY KEY, content TEXT)")
        .await
        .expect("create probe table");
    (db, clock)
}

async fn clean_up(db: &DbHandle, clock: &TestClock) {
    idle_views::clean_up(db, clock, "lease_probe").await;
}

/// The watch views in the file, without those that `clean_up` made.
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
    .filter(|name| !idle_views::is_newer(name))
    .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lease_materializes_the_view_and_its_release_makes_it_idle() {
    let (db, clock) = booted().await;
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
        view_exists(&db, PROBE_VIEW).await,
        "one idle view stays for a page that opens again"
    );
    let stats = db.matview_stats();
    assert_eq!(
        (stats.leased_views, stats.active_leases, stats.pinned),
        (0, 0, 0)
    );

    clean_up(&db, &clock).await;
    assert!(
        !view_exists(&db, PROBE_VIEW).await,
        "the oldest of more idle views than may stay goes after the quiet time"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_last_release_makes_the_view_idle() {
    let (db, clock) = booted().await;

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
    clean_up(&db, &clock).await;
    assert!(
        view_exists(&db, PROBE_VIEW).await,
        "a view with a live lease left must not be dropped"
    );
    assert_eq!(db.matview_stats().active_leases, 1);

    db.release_view_lease(PROBE_VIEW, second);
    clean_up(&db, &clock).await;
    assert!(!view_exists(&db, PROBE_VIEW).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pin_outlives_a_whole_lease_cycle() {
    let (db, clock) = booted().await;

    db.ensure_pinned_view(PROBE_VIEW, PROBE_SELECT)
        .await
        .expect("pin the view");
    assert_eq!(db.matview_stats().pinned, 1);

    let grant = db
        .acquire_view_lease(PROBE_VIEW, PROBE_SELECT)
        .await
        .expect("lease a pinned view");
    db.release_view_lease(PROBE_VIEW, grant);
    clean_up(&db, &clock).await;

    assert!(
        view_exists(&db, PROBE_VIEW).await,
        "a pin is never released, so the view is not idle after the lease cycle above"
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
    let (db, clock) = idle_views::in_memory();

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
    idle_views::clean_up(&db, &clock, "arrives_later").await;
    assert!(!view_exists(&db, deferred_view).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn reset_drops_every_watch_view_and_makes_older_grants_inert() {
    let (db, clock) = booted().await;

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
    clean_up(&db, &clock).await;
    assert!(view_exists(&db, PROBE_VIEW).await);
    assert_eq!(db.matview_stats().active_leases, 1);

    db.release_view_lease(PROBE_VIEW, fresh);
    clean_up(&db, &clock).await;
    assert!(!view_exists(&db, PROBE_VIEW).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unparseable_select_fails_before_it_reaches_the_actor() {
    let (db, _) = booted().await;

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
    /// Reads `Probe`: its CREATE waits for it, and while it is in the file it
    /// keeps `Probe`.
    Over,
    /// Reads `Probe`, and its CREATE also waits for `Op::CreateBase`: a waiting
    /// view that keeps a live one.
    Both,
    /// Its CREATE waits for `Op::CreateBase`.
    Deferred,
    /// Its CREATE fails.
    Broken,
}

const VIEWS: [View; 5] = [
    View::Probe,
    View::Over,
    View::Both,
    View::Deferred,
    View::Broken,
];

impl View {
    fn name(self) -> &'static str {
        match self {
            Self::Probe => PROBE_VIEW,
            Self::Over => "watch_view_over",
            Self::Both => "watch_view_both",
            Self::Deferred => "watch_view_deferred",
            Self::Broken => "watch_view_broken",
        }
    }

    fn select(self) -> &'static str {
        match self {
            Self::Probe => PROBE_SELECT,
            Self::Over => "SELECT id FROM watch_view_probe",
            Self::Both => "SELECT p.id FROM watch_view_probe p JOIN arrives_later a ON a.id = p.id",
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
    /// It is gone when the answer comes, and never reads it: a later
    /// `Op::DropUnread` drops it.
    Answered,
    /// It is gone before the actor takes its request.
    Sent,
}

/// Where the callers with an unread answer are dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Where {
    Runtime,
    /// A thread without a runtime.
    Thread,
}

#[derive(Debug, Clone, Copy)]
enum Op {
    Lease(View, Until),
    Pin(View, Until),
    /// Give back one of the grants answered in earlier rounds, by index modulo
    /// their number; without one, nothing.
    Release(usize),
    /// Drop every caller whose answer came in an earlier round and was not
    /// read.
    DropUnread(Where),
    /// Fill the actor's queue. Only releases and drops follow it in its round:
    /// any other caller would wait for room in the queue.
    FillQueue,
    CreateBase,
    Reset,
    /// After its round, let more newer views be idle than may stay, and the
    /// quiet time pass.
    CleanUp,
}

fn until() -> impl Strategy<Value = Until> {
    prop_oneof![3 => Just(Until::Read), 1 => Just(Until::Answered), 1 => Just(Until::Sent)]
}

fn op() -> impl Strategy<Value = Op> {
    let view = || prop::sample::select(VIEWS.to_vec());
    prop_oneof![
        5 => (view(), until()).prop_map(|(view, until)| Op::Lease(view, until)),
        2 => (view(), until()).prop_map(|(view, until)| Op::Pin(view, until)),
        5 => (0..8usize).prop_map(Op::Release),
        3 => prop::sample::select(vec![Where::Runtime, Where::Thread]).prop_map(Op::DropUnread),
        2 => Just(Op::FillQueue),
        1 => Just(Op::CreateBase),
        1 => Just(Op::Reset),
        2 => Just(Op::CleanUp),
    ]
}

/// A reader of `Probe` is asked for, then `Probe` by a caller that is gone, so
/// only the reader keeps it.
fn hand_over() -> impl Strategy<Value = Vec<Op>> {
    let reader = prop::sample::select(vec![View::Over, View::Both]);
    (reader, until(), any::<bool>(), any::<bool>()).prop_map(|(reader, until, pin, clean_up)| {
        let ask = if pin { Op::Pin } else { Op::Lease };
        let mut ops = vec![ask(reader, until), Op::Lease(View::Probe, Until::Sent)];
        ops.extend(clean_up.then_some(Op::CleanUp));
        ops
    })
}

fn round() -> impl Strategy<Value = Vec<Op>> {
    let step = prop_oneof![8 => op().prop_map(|op| vec![op]), 1 => hand_over()];
    prop::collection::vec(step, 1..6).prop_map(|steps| steps.concat())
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

/// How often the property met each case that a caller alone cannot show.
#[derive(Debug, Default, Clone, Copy)]
struct Drawn {
    /// A clean-up left `Probe` without a lease because only a waiting `Both`
    /// reads it.
    kept_by_a_waiting_view: usize,
    /// A clean-up left `Probe` without a lease because a view in the file reads
    /// it.
    kept_by_a_view_in_the_file: usize,
    /// A clean-up dropped a view.
    dropped_by_the_clean_up: usize,
    /// A clean-up left a view that a grant of an older reset epoch, given back
    /// before, names.
    kept_from_an_older_release: usize,
    /// A caller was gone before the actor took its request.
    gone_before_the_actor: usize,
    /// Callers with an unread grant were dropped.
    unread_dropped: usize,
    /// A lease was given back while the actor's queue was full.
    given_back_into_a_full_queue: usize,
    /// Callers with an unread grant were dropped on a thread without a
    /// runtime.
    unread_dropped_outside_a_runtime: usize,
}

impl Drawn {
    /// Count, for each field, the cases that met it.
    fn add_case(&mut self, case: Drawn) {
        self.kept_by_a_waiting_view += case.kept_by_a_waiting_view.min(1);
        self.kept_by_a_view_in_the_file += case.kept_by_a_view_in_the_file.min(1);
        self.dropped_by_the_clean_up += case.dropped_by_the_clean_up.min(1);
        self.kept_from_an_older_release += case.kept_from_an_older_release.min(1);
        self.gone_before_the_actor += case.gone_before_the_actor.min(1);
        self.unread_dropped += case.unread_dropped.min(1);
        self.given_back_into_a_full_queue += case.given_back_into_a_full_queue.min(1);
        self.unread_dropped_outside_a_runtime += case.unread_dropped_outside_a_runtime.min(1);
    }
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
    /// Views in use that a release of an older generation named.
    named_by_an_older_release: BTreeSet<View>,
}

impl Model {
    fn stats(&self) -> MatviewStatsSnapshot {
        let live = self.views.values().filter_map(|owned| match owned {
            Owned::Creating(_) => None,
            Owned::Live { leases, pinned } => Some((*leases, u64::from(*pinned))),
        });
        MatviewStatsSnapshot {
            leased_views: self
                .views
                .keys()
                .filter(|view| !self.is_idle(**view))
                .count() as u64,
            active_leases: live.clone().map(|(leases, _)| leases).sum(),
            pinned: live.map(|(_, pinned)| pinned).sum(),
        }
    }

    fn is_live(&self, view: View) -> bool {
        matches!(self.views.get(&view), Some(Owned::Live { .. }))
    }

    fn is_idle(&self, view: View) -> bool {
        matches!(
            self.views.get(&view),
            Some(Owned::Live {
                leases: 0,
                pinned: false
            })
        )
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
    }

    /// Each idle view goes, unless another view reads it. The last reader that
    /// goes takes it along.
    fn clean_up(&mut self, drawn: &mut Drawn) {
        for view in [View::Over, View::Both, View::Deferred, View::Probe] {
            if !self.is_idle(view) {
                let kept = self.named_by_an_older_release.contains(&view) && self.is_live(view);
                drawn.kept_from_an_older_release += usize::from(kept);
                continue;
            }
            let readers = [View::Over, View::Both];
            if view == View::Probe && readers.iter().any(|r| self.views.contains_key(r)) {
                let in_the_file = readers.iter().any(|r| self.is_live(*r));
                drawn.kept_by_a_view_in_the_file += usize::from(in_the_file);
                drawn.kept_by_a_waiting_view += usize::from(!in_the_file);
                continue;
            }
            self.views.remove(&view);
            drawn.dropped_by_the_clean_up += 1;
        }
    }

    fn run_ready_creates(&mut self) {
        loop {
            // The CREATEs that wait run in the order in which they were asked
            // for.
            let ready = self.views.iter().filter_map(|(view, owned)| match owned {
                Owned::Creating(waiters) => Some((waiters[0].caller, *view)),
                Owned::Live { .. } => None,
            });
            let ready = ready.filter(|(_, view)| match view {
                View::Probe | View::Broken => true,
                View::Over => self.is_live(View::Probe),
                View::Both => self.is_live(View::Probe) && self.base_exists,
                View::Deferred => self.base_exists,
            });
            let Some((_, view)) = ready.min_by_key(|(caller, _)| *caller) else {
                return;
            };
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
        } else {
            self.named_by_an_older_release.insert(view);
        }
    }

    fn reset(&mut self, caller: usize) {
        self.generation += 1;
        self.named_by_an_older_release.clear();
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
            Op::Release(_) | Op::DropUnread(_) | Op::FillQueue | Op::CleanUp => {
                unreachable!("{op:?} has no answer")
            }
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

/// A caller whose grant came and was never read, with the generation of the
/// grant.
struct Unread {
    view: View,
    generation: u64,
    caller: Caller,
}

/// The actor's queue holds 256 commands. Each of these releases names a
/// generation the actor never has, so it gives nothing back.
fn fill_queue(db: &DbHandle) {
    for lease_id in 0..512 {
        db.release_view_lease(
            PROBE_VIEW,
            LeaseGrant {
                lease_id,
                generation: u64::MAX,
            },
        );
    }
}

fn drop_unread(unread: Vec<Unread>, at: Where) {
    match at {
        Where::Runtime => drop(unread),
        Where::Thread => std::thread::scope(|scope| {
            scope.spawn(move || drop(unread));
        }),
    }
}

/// Take the unread callers out, and give their leases back in the model.
fn give_back(model: &mut Model, unread: &mut Vec<Unread>, drawn: &mut Drawn) -> Vec<Unread> {
    let gone = std::mem::take(unread);
    for Unread {
        view, generation, ..
    } in &gone
    {
        model.release(*view, *generation);
    }
    drawn.unread_dropped += usize::from(!gone.is_empty());
    gone
}

/// A lease that an op after `Op::FillQueue` gives back.
enum Back {
    Grant(View, LeaseGrant),
    Unread(Vec<Unread>, Where),
}

/// One thread: all commands of a round are in the queue before the actor takes
/// the first, and each caller waits when its answer comes.
fn counters_follow_every_answer(rounds: &[Vec<Op>], drawn: &mut Drawn) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let (db, clock) = booted().await;
        let mut model = Model::default();
        let mut waiting: BTreeMap<usize, (Op, Caller)> = BTreeMap::new();
        // Each with the generation of the model in which it was answered.
        let mut held: Vec<(View, LeaseGrant, u64)> = Vec::new();
        let mut unread: Vec<Unread> = Vec::new();
        let mut callers = 0usize..;

        // The last round shows what the last unread answers gave back.
        let last = vec![Op::DropUnread(Where::Runtime), Op::CleanUp];
        for (round, ops) in rounds.iter().chain([&last]).enumerate() {
            let cleans_up = ops.iter().any(|op| matches!(op, Op::CleanUp));
            let fill = ops.iter().position(|op| matches!(op, Op::FillQueue));
            let (ops, after_fill) =
                fill.map_or((&ops[..], &[][..]), |at| (&ops[..at], &ops[at + 1..]));

            // What gives a lease back into a full queue overtakes the commands
            // in it, so the model takes it first.
            let mut back = Vec::new();
            for op in after_fill {
                match *op {
                    Op::Release(index) if !held.is_empty() => {
                        let (view, grant, generation) = held.remove(index % held.len());
                        model.release(view, generation);
                        back.push(Back::Grant(view, grant));
                        drawn.given_back_into_a_full_queue += 1;
                    }
                    Op::DropUnread(at) if !unread.is_empty() => {
                        let gone = give_back(&mut model, &mut unread, drawn);
                        drawn.given_back_into_a_full_queue += 1;
                        drawn.unread_dropped_outside_a_runtime += usize::from(at == Where::Thread);
                        back.push(Back::Unread(gone, at));
                    }
                    _ => {}
                }
            }

            for op in ops {
                match *op {
                    Op::Release(index) => {
                        if !held.is_empty() {
                            let (view, grant, generation) = held.remove(index % held.len());
                            db.release_view_lease(view.name(), grant);
                            model.release(view, generation);
                        }
                        continue;
                    }
                    Op::DropUnread(at) => {
                        drawn.unread_dropped_outside_a_runtime +=
                            usize::from(at == Where::Thread && !unread.is_empty());
                        drop_unread(give_back(&mut model, &mut unread, drawn), at);
                        continue;
                    }
                    Op::CleanUp => continue,
                    _ => {}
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
                    Op::Release(_) | Op::DropUnread(_) | Op::FillQueue | Op::CleanUp => {
                        unreachable!("sent above")
                    }
                }
                if matches!(op, Op::Lease(_, Until::Sent) | Op::Pin(_, Until::Sent)) {
                    drawn.gone_before_the_actor += 1;
                } else {
                    waiting.insert(id, (*op, caller));
                }
            }

            if fill.is_some() {
                fill_queue(&db);
                for back in back {
                    match back {
                        Back::Grant(view, grant) => db.release_view_lease(view.name(), grant),
                        Back::Unread(gone, at) => drop_unread(gone, at),
                    }
                }
            }

            let live = watch_view_names(&db).await;
            let settled = db.matview_stats();
            let expected = std::mem::take(&mut model.answers);
            let mut answers = BTreeMap::new();
            for (id, (op, mut caller)) in std::mem::take(&mut waiting) {
                if let Op::Lease(view, Until::Answered) = op {
                    let Some(stats) = *caller.read.lock().expect("read") else {
                        waiting.insert(id, (op, caller));
                        continue;
                    };
                    let ok = expected.get(&id).is_some_and(|(ok, _)| *ok);
                    answers.insert(id, (ok, stats));
                    if ok {
                        unread.push(Unread {
                            view,
                            generation: model.generation_of[&id],
                            caller,
                        });
                    }
                    continue;
                }
                let Some((answer, stats)) = caller.poll() else {
                    waiting.insert(id, (op, caller));
                    continue;
                };
                if let Err(e) = &answer {
                    eprintln!("caller {id}, {op:?}: {e}");
                }
                answers.insert(id, (answer.is_ok(), stats));
                // ALLOW(ok): printed above, and a failure is in `answers`.
                let granted = answer.ok().flatten();
                held.extend(granted.map(|(view, grant)| (view, grant, model.generation_of[&id])));
            }

            let at = format!("round {round} of {rounds:?}");
            assert_eq!(
                answers, expected,
                "the counters with each answer (by caller), {at}"
            );
            assert_eq!(settled, model.stats(), "the counters after {at}");
            assert_eq!(live, model.live_names(), "the views after {at}");

            if cleans_up {
                clean_up(&db, &clock).await;
                model.clean_up(drawn);
                // The jump of the clock wakes the timer of each waiting caller.
                for (_, caller) in waiting.values_mut() {
                    *caller.read.lock().expect("read") = None;
                    assert!(caller.poll().is_none(), "answered by the clean-up, {at}");
                }
                assert_eq!(
                    watch_view_names(&db).await,
                    model.live_names(),
                    "the views after the clean-up of {at}"
                );
                assert_eq!(
                    db.matview_stats(),
                    model.stats(),
                    "the counters after the clean-up of {at}"
                );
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
    use Where::*;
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
        // A late release from before the reset takes no lease from the view of after it.
        vec![vec![Lease(Probe, Read)], vec![Reset, Lease(Probe, Read)], vec![Release(0), CleanUp], vec![Release(0), CleanUp]],
        // A reset drops a view together with its live reader.
        vec![vec![Lease(Probe, Read), Lease(Over, Read)], vec![Reset, Lease(Over, Sent), Lease(Probe, Read)]],
        // A view without a lease stays while a view that reads it is held, and goes after it.
        vec![vec![Lease(Probe, Read), Lease(Over, Read)], vec![Release(0), CleanUp], vec![Release(0), CleanUp]],
        // A waiting view keeps the view that it reads, also when nobody else holds it.
        vec![vec![Lease(Both, Read), Lease(Probe, Sent)], vec![CleanUp], vec![CreateBase, CleanUp], vec![Release(0)]],
        vec![vec![Lease(Over, Read), Lease(Probe, Sent)], vec![Release(0)]],
        vec![vec![Lease(Over, Read)], vec![Lease(Probe, Answered)], vec![DropUnread(Runtime)], vec![Release(0)]],
        vec![vec![Lease(Over, Sent), Lease(Probe, Sent)]],
        // The caller is gone: the CREATE runs at once, the view is live, the CREATE waits.
        vec![vec![Lease(Probe, Sent)], vec![Lease(Probe, Answered)], vec![Pin(Probe, Sent)]],
        vec![vec![Lease(Probe, Read)], vec![Lease(Probe, Sent), Lease(Probe, Answered), Pin(Probe, Answered)], vec![Release(0)]],
        vec![vec![Lease(Deferred, Sent), Lease(Deferred, Read), Lease(Deferred, Answered)], vec![CreateBase], vec![Release(0)]],
        vec![vec![Lease(Deferred, Sent), Pin(Deferred, Sent)], vec![CreateBase]],
        vec![vec![Lease(Broken, Sent), Lease(Broken, Answered)]],
        // The reset runs after the answer that nobody read.
        vec![vec![Lease(Probe, Answered), Reset, Lease(Probe, Read)]],
        vec![vec![Lease(Probe, Answered)], vec![Reset], vec![DropUnread(Runtime)]],
        // An unread answer is dropped on a thread without a runtime.
        vec![vec![Lease(Probe, Answered)], vec![DropUnread(Thread)]],
        // A lease is given back while the queue is full, also by a drop without a runtime.
        vec![vec![Lease(Probe, Answered)], vec![FillQueue, DropUnread(Thread)]],
        vec![vec![Lease(Probe, Answered)], vec![FillQueue, DropUnread(Runtime)]],
        vec![vec![Lease(Probe, Read), Lease(Probe, Read)], vec![Lease(Probe, Read), FillQueue, Release(0), Release(1)]],
    ]
}

const RANDOM_CASES: u32 = 64;

#[test]
fn the_counters_show_a_command_as_soon_as_it_is_answered() {
    let mut fixed = Drawn::default();
    let failed: Vec<String> = fixed_rounds()
        .iter()
        .enumerate()
        .filter_map(|(index, rounds)| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut case = Drawn::default();
                counters_follow_every_answer(rounds, &mut case);
                fixed.add_case(case);
            }))
            .err()
            .map(|panic| {
                let message = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default();
                format!("fixed case {index}: {message}")
            })
        })
        .collect();
    assert!(failed.is_empty(), "{}", failed.join("\n"));

    let drawn = std::cell::RefCell::new(Drawn::default());
    TestRunner::new(ProptestConfig::with_cases(RANDOM_CASES))
        .run(&prop::collection::vec(round(), 1..8), |rounds| {
            let mut case = Drawn::default();
            counters_follow_every_answer(&rounds, &mut case);
            drawn.borrow_mut().add_case(case);
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
    eprintln!("cases with each, drawn in the fixed cases: {fixed:?}");
    eprintln!(
        "cases with each, drawn in the {RANDOM_CASES} random cases: {:?}",
        drawn.borrow()
    );
}

/// Callers go away at any moment on many threads, beside the running actor: a
/// property on one thread cannot see the time between the actor's answer and
/// the drop of its caller. No held view is dropped, also beside the clean-up of
/// the round before, and no lease is left.
#[test]
fn callers_that_go_away_beside_the_actor_leave_no_lease() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(6)
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let (db, clock) = booted().await;
        let (mut gone, mut granted) = (0u32, 0u32);
        for round in 0..400u64 {
            let callers: Vec<_> = (0..10u64)
                .map(|caller| {
                    let db = db.clone();
                    let patience = (round * 7919 + caller * 104_729) % 300;
                    tokio::spawn(async move {
                        let grant = tokio::select! {
                            biased;
                            () = async {
                                for _ in 0..patience {
                                    tokio::task::yield_now().await;
                                }
                            } => None,
                            grant = db.acquire_view_lease(PROBE_VIEW, PROBE_SELECT) => {
                                Some(grant.expect("lease"))
                            }
                        };
                        if grant.is_some() {
                            assert!(view_exists(&db, PROBE_VIEW).await, "a held view is gone");
                        }
                        grant
                    })
                })
                .collect();
            let mut held = Vec::new();
            for caller in callers {
                match caller.await.expect("caller") {
                    Some(grant) => held.push(grant),
                    None => gone += 1,
                }
            }
            granted += held.len() as u32;
            // The query is a round trip through the actor, so the releases of
            // the callers that went away are counted before the sample.
            let exists = view_exists(&db, PROBE_VIEW).await;
            assert_eq!(
                db.matview_stats().active_leases,
                held.len() as u64,
                "the leases after round {round}"
            );
            assert!(exists || held.is_empty(), "a held view is gone");
            for grant in held {
                db.release_view_lease(PROBE_VIEW, grant);
            }
            view_exists(&db, PROBE_VIEW).await;
            assert_eq!(db.matview_stats().leased_views, 0);
            // Not in each round: the next callers must also meet an idle view
            // and a running drop.
            if round % 8 == 0 {
                clean_up(&db, &clock).await;
                assert!(!view_exists(&db, PROBE_VIEW).await, "round {round}");
            } else if round % 2 == 0 {
                // The drop of the idle view runs beside the next callers.
                idle_views::start_clean_up(&db, &clock, "lease_probe").await;
            }
        }
        eprintln!("callers: {granted} read their grant, {gone} were gone before it");
        assert!(granted > 0 && gone > 0, "both ends of the race are drawn");
    });
}
