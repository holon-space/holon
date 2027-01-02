//! The advice-rule reconciler: discovery CDC → live matview DDL (ADR 0022 A1).
//!
//! An advice rule is a vault block (`source_language =
//! 'holon_advice_rule_yaml'`) discovered by the profile-pattern scan
//! ([`holon_advice::GET_ADVICE_RULES_SQL`]). When a rule block appears /
//! changes / is deleted, the engine must synthesize, diff, or tear down the
//! rule's `advice_rule_{slug}` matview.
//!
//! **DDL never runs inline in the CDC delivery path.** Running `CREATE/DROP
//! MATERIALIZED VIEW` from inside the task that drains the CDC stream deadlocks
//! the Turso `DatabaseActor` (it starves waiting on the very actor the DDL call
//! blocks on — the `turso_storage_pbt` deadlock precedent). So this splits into
//! two tasks:
//!
//! 1. **Drainer** — reads the discovery matview's CDC stream and does only
//!    cheap work: convert each `Change` into a [`RuleEvent`] and forward it
//!    over an mpsc channel. Never touches the DB.
//! 2. **Reconciler** — owns the `DbHandle`, receives events sequentially,
//!    parses the YAML, decides via the pure [`AdviceReconcilerState`], and runs
//!    the DROP/reconcile DDL one event at a time. Records the outcome in the
//!    [`AdviceRuleStatusHandle`].
//!
//! The reconciler applies the initial rows before the first event of the
//! channel.

use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures::FutureExt;
use holon_advice::AdviceReconcilerState;
use holon_advice::AdviceRule;
use holon_advice::AdviceRuleParseError;
use holon_advice::AdviceRuleStatus;
use holon_advice::AdviceRuleStatusHandle;
use holon_advice::ReconcilePlan;
use holon_advice::RuleEvent;
use holon_advice::StatusOutcome;
use holon_advice::parse_advice_rule;
use holon_advice::reconcile_advice_rule;
use holon_api::AdviceRuleState;
use holon_api::StorageEntity;
use holon_api::streaming::Change;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

use crate::storage::turso::DbHandle;
use crate::sync::MatviewManager;
use crate::sync::matview_manager::drop_named_view;

/// Marker that the reconciler is running. Its two tasks belong to the session's
/// `SessionShutdown`, which is what stops them — this handle owns no lifetime.
pub struct AdviceReconcilerHandle {
    pub rule: watch::Receiver<AdviceRuleState>,
}

/// Distil a CDC `Change` over the `(id, content)` discovery view into a
/// [`RuleEvent`].
///
/// `Created`/`Updated` carry the row (id + content); `Deleted` carries only the
/// id — which is exactly what [`RuleEvent::Deleted`] needs. `FieldsChanged` is
/// not emitted by this matview shape; if one ever arrives it is surfaced
/// loudly, not silently dropped.
fn row_to_event(data: StorageEntity) -> Option<RuleEvent> {
    let block_id = data.get("id").and_then(|v| v.as_string())?.to_string();
    let content = data
        .get("content")
        .and_then(|v| v.as_string())
        .unwrap_or_default()
        .to_string();
    Some(RuleEvent::Upserted { block_id, content })
}

fn change_to_event(change: Change<StorageEntity>) -> Option<RuleEvent> {
    match change {
        Change::Created { data, .. } | Change::Updated { data, .. } => row_to_event(data),
        Change::Deleted { id, .. } => Some(RuleEvent::Deleted { block_id: id }),
        Change::FieldsChanged { entity_id, .. } => {
            tracing::error!(
                %entity_id,
                "[AdviceReconciler] unexpected FieldsChanged on the advice-rule \
                 discovery view — the (id, content) matview should emit whole rows"
            );
            None
        }
    }
}

/// The one writer of all that others see of the rules: the state of the
/// active rule and the status on each rule block.
struct RuleBoard {
    state: watch::Sender<AdviceRuleState>,
    status: AdviceRuleStatusHandle,
    /// What each rule block offers: its view, the reason why it has none, or
    /// nothing.
    offers: BTreeMap<String, Option<AdviceRuleState>>,
}

impl RuleBoard {
    /// Takes the offered view away before a plan drops or builds it. A plan
    /// for another view leaves it open.
    fn begin(&self, plan: &ReconcilePlan) {
        self.state.send_if_modified(|state| {
            let untouched = matches!(&*state, AdviceRuleState::Ready { view, .. }
                if !plan
                    .drops
                    .iter()
                    .chain(plan.reconcile.iter().map(|rule| &rule.name))
                    .any(|slug| slug.matview_name() == *view));
            if !untouched {
                *state = AdviceRuleState::Building;
            }
            !untouched
        });
    }

    /// Offers one built view (v1 shows one rule), else one failure.
    fn publish(&self) {
        let mut offers = self.offers.values().flatten();
        let offer = offers
            .clone()
            .rfind(|offer| matches!(offer, AdviceRuleState::Ready { .. }))
            .or_else(|| offers.next_back())
            .cloned()
            .unwrap_or(AdviceRuleState::NoRule);
        self.state.send_if_modified(|state| {
            let changed = *state != offer;
            *state = offer;
            changed
        });
    }

    fn stop(&self) {
        self.state.send_replace(AdviceRuleState::Stopped);
    }
}

/// Execute one plan against the live DB, recording status. DDL failures are
/// surfaced (status + `tracing::error`), never swallowed.
async fn apply_reconcile_plan(db_handle: &DbHandle, board: &mut RuleBoard, plan: ReconcilePlan) {
    // Drops first (rename / teardown), so a rename can't briefly have two live
    // views.
    let mut ddl_error: Option<String> = None;
    for slug in &plan.drops {
        let view_name = slug.matview_name();
        if let Err(e) = drop_named_view(db_handle, &view_name).await {
            tracing::error!(%view_name, error = %format!("{e:#}"), "[AdviceReconciler] DROP failed");
            ddl_error = Some(format!("dropping {view_name}: {e:#}"));
        }
    }

    if let Some(rule) = &plan.reconcile {
        match reconcile_advice_rule(db_handle, rule).await {
            Ok(outcome) => {
                tracing::info!(
                    slug = rule.name.as_str(),
                    ?outcome,
                    "[AdviceReconciler] reconciled advice rule"
                );
            }
            Err(e) => {
                tracing::error!(
                    slug = rule.name.as_str(),
                    error = %format!("{e:#}"),
                    "[AdviceReconciler] matview synthesis/reconcile failed"
                );
                ddl_error = Some(format!("{e:#}"));
            }
        }
    }

    match plan.status {
        StatusOutcome::Clear { block_id } => {
            board.status.clear(&block_id);
            board.offers.remove(&block_id);
        }
        StatusOutcome::Set {
            block_id,
            status: intended,
        } => {
            // A DDL failure downgrades the intended `Active` to a visible
            // `DdlError`.
            let recorded = match ddl_error {
                Some(msg) => AdviceRuleStatus::DdlError(msg),
                None => intended,
            };
            let offer = if recorded.is_active() {
                plan.reconcile
                    .filter(|rule| rule.active)
                    .map(|rule| AdviceRuleState::Ready {
                        view: rule.name.matview_name(),
                        k: rule.k.get(),
                    })
            } else {
                Some(AdviceRuleState::Failed(recorded.to_string()))
            };
            board.status.set(block_id.clone(), recorded);
            board.offers.insert(block_id, offer);
        }
    }
}

/// Applies the rules. When that ends before the session does, every rule block
/// gets an error, also one that comes later, and the closed channel tells the
/// weaver.
async fn reconcile_rules(
    initial: Vec<RuleEvent>,
    events: mpsc::Receiver<RuleEvent>,
    mut board: RuleBoard,
    db_handle: DbHandle,
    ddl_mutex: Arc<Mutex<()>>,
    cancelled: impl Future<Output = ()>,
    parse: impl Fn(&str) -> Result<AdviceRule, AdviceRuleParseError>,
) {
    let mut events = ReceiverStream::new(events);
    let applied = apply_rules(
        initial,
        &mut events,
        &mut board,
        &db_handle,
        &ddl_mutex,
        cancelled,
        parse,
    );
    let ended = AssertUnwindSafe(applied).catch_unwind().await;
    let RuleBoard {
        state,
        status,
        offers,
    } = board;
    if *state.borrow() == AdviceRuleState::Stopped {
        return;
    }
    drop(state);
    let error = AdviceRuleStatus::DdlError(
        "the advice reconciler ended; advice does not update until the next start".into(),
    );
    for block_id in offers.into_keys() {
        status.set(block_id, error.clone());
    }
    while let Some(event) = events.next().await {
        match event {
            RuleEvent::Upserted { block_id, .. } => status.set(block_id, error.clone()),
            RuleEvent::Deleted { block_id } => status.clear(&block_id),
        }
    }
    if let Err(panic) = ended {
        std::panic::resume_unwind(panic);
    }
}

/// Applies the initial rules, then each event, one at a time.
async fn apply_rules(
    initial: Vec<RuleEvent>,
    events: &mut ReceiverStream<RuleEvent>,
    board: &mut RuleBoard,
    db_handle: &DbHandle,
    ddl_mutex: &Mutex<()>,
    cancelled: impl Future<Output = ()>,
    parse: impl Fn(&str) -> Result<AdviceRule, AdviceRuleParseError>,
) {
    let mut state = AdviceReconcilerState::new();
    for event in &initial {
        board.offers.insert(event.block_id().to_string(), None);
    }
    let mut initial_left = initial.len();
    let mut events = tokio_stream::iter(initial).chain(events);
    tokio::pin!(cancelled);
    loop {
        if initial_left == 0 {
            board.publish();
        }
        // `biased`: a shutdown wins over a queued event, so no plan starts
        // against a store that is closing.
        let event = tokio::select! {
            biased;
            () = &mut cancelled => return board.stop(),
            event = events.next() => match event {
                Some(event) => event,
                None => return,
            },
        };
        initial_left = initial_left.saturating_sub(1);
        board
            .offers
            .entry(event.block_id().to_string())
            .or_default();
        let plan = state.plan(event, &parse);
        board.begin(&plan);
        let _no_new_watch = ddl_mutex.lock().await;
        apply_reconcile_plan(db_handle, board, plan).await;
    }
}

/// Discover advice-rule blocks and keep their matviews reconciled with live
/// edits.
///
/// Watches [`holon_advice::GET_ADVICE_RULES_SQL`] via `matview_manager`
/// exactly like the profile resolver watches `PROFILE_SQL`.
pub async fn spawn_advice_reconciler(
    matview_manager: &MatviewManager,
    db_handle: DbHandle,
    status: AdviceRuleStatusHandle,
    shutdown: &holon_api::lifecycle::SessionShutdown,
) -> anyhow::Result<AdviceReconcilerHandle> {
    let watch = matview_manager
        .watch(holon_advice::GET_ADVICE_RULES_SQL)
        .await?;

    let (event_tx, event_rx) = mpsc::channel::<RuleEvent>(64);
    let (state, rule) = watch::channel(AdviceRuleState::Building);

    // Reconciler task: owns the DbHandle, runs DDL sequentially. Registered
    // with the session because a DDL statement issued after the storage actor
    // closes is exactly what an orderly shutdown exists to prevent.
    shutdown.spawn(
        "advice-reconciler",
        reconcile_rules(
            watch
                .initial_rows
                .into_iter()
                .filter_map(row_to_event)
                .collect(),
            event_rx,
            RuleBoard {
                state,
                status,
                offers: BTreeMap::new(),
            },
            db_handle,
            matview_manager.ddl_mutex(),
            shutdown.cancelled(),
            parse_advice_rule,
        ),
    );

    // Drainer task: CDC stream → RuleEvent → channel. No DB work here, but it
    // feeds the task above, so it stops with the session too.
    let mut stream = watch.stream;
    let drainer_cancel = shutdown.token();
    shutdown.spawn("advice-drainer", async move {
        loop {
            let batch = tokio::select! {
                biased;
                () = drainer_cancel.cancelled() => return,
                batch = stream.next() => match batch {
                    Some(batch) => batch,
                    None => return,
                },
            };
            for row_change in batch.inner.items {
                if let Some(event) = change_to_event(row_change.change)
                    && event_tx.send(event).await.is_err()
                {
                    return;
                }
            }
        }
    });

    Ok(AdviceReconcilerHandle { rule })
}

/// Outside [`tests::drawn`] the cases are fixed, because each one forces a
/// single order of events by a hold.
#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use holon_api::clock::Grain;
    use holon_api::lifecycle::SessionShutdown;
    use holon_turso::matview_manager::ClockGrainSeeder;
    use holon_turso::turso::TursoBackend;
    use tokio::sync::Notify;
    use tokio::sync::oneshot;
    use tracing::instrument::WithSubscriber;
    use tracing_subscriber::prelude::*;

    use super::*;

    const RULE: &str = "block:rule";
    const VIEW: &str = "advice_rule_lessons";
    const LIMIT: Duration = Duration::from_secs(20);

    struct Session {
        _backend: TursoBackend,
        db: DbHandle,
        views: Arc<MatviewManager>,
        status: AdviceRuleStatusHandle,
        shutdown: SessionShutdown,
    }

    impl Session {
        /// A session that is still booting: a view may wait for its tables.
        async fn boot(file: &Path) -> Self {
            let database = TursoBackend::open_database(file).expect("open the database");
            let (cdc, _) = tokio::sync::broadcast::channel(1024);
            let (backend, db) = TursoBackend::new(database, cdc).expect("start the actor");
            for table in [
                "block (id TEXT PRIMARY KEY, content TEXT, content_type TEXT, source_language TEXT)",
                "block_raw (id TEXT PRIMARY KEY, block_type TEXT, properties TEXT)",
                "block_tags (block_id TEXT NOT NULL, tag TEXT NOT NULL, PRIMARY KEY (block_id, tag))",
                "clock (grain TEXT PRIMARY KEY, now TEXT)",
                "clock_reader (view TEXT, grain TEXT, PRIMARY KEY (view, grain))",
            ] {
                db.execute_ddl(&format!("CREATE TABLE IF NOT EXISTS {table}"))
                    .await
                    .expect("create a table");
            }
            let views = Arc::new(MatviewManager::new(
                db.clone(),
                Arc::new(tokio::sync::Mutex::new(())),
            ));
            Self {
                _backend: backend,
                db,
                views,
                status: AdviceRuleStatusHandle::new(),
                shutdown: SessionShutdown::new(),
            }
        }

        async fn start_reconciler(&self) {
            spawn_advice_reconciler(
                &self.views,
                self.db.clone(),
                self.status.clone(),
                &self.shutdown,
            )
            .await
            .expect("start the reconciler");
        }

        /// Waits until the rule's view stands and selects `anchor_tag`.
        async fn view_built_for(&self, anchor_tag: &str) {
            let sql = format!("SELECT sql FROM sqlite_master WHERE name = '{VIEW}'");
            let built = async {
                loop {
                    let rows = self.db.query(&sql, Default::default()).await.expect("read");
                    let stands = rows.first().and_then(|row| row.get("sql")?.as_string());
                    if stands.is_some_and(|sql| sql.contains(&format!("'{anchor_tag}'"))) {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            let in_time = tokio::time::timeout(LIMIT, built).await;
            let status = self.status.get(RULE);
            in_time.unwrap_or_else(|_| panic!("no view for '{anchor_tag}', status {status:?}"));
        }

        /// The reconciler records the status after the last DDL of a rule.
        async fn rule_is_active(&self) {
            let settled = async {
                while self.status.get(RULE).is_none() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            let _ = tokio::time::timeout(LIMIT, settled).await;
            let status = self.status.get(RULE);
            assert!(
                status.as_ref().is_some_and(AdviceRuleStatus::is_active),
                "{status:?}"
            );
        }
    }

    async fn put_rule(db: &DbHandle, anchor_tag: &str) {
        let yaml = format!(
            "name: lessons\nactive: true\nk: 3\nanchor:\n  has_tag: {anchor_tag}\ncandidates:\n  \
             tag_overlap_recency:\n    source:\n      has_tag: lesson\n"
        );
        db.execute(
            // ALLOW(sole_block_writer): test-only substrate seeding.
            "INSERT OR REPLACE INTO block (id, content, content_type, source_language) VALUES (?, \
             ?, 'source', 'holon_advice_rule_yaml')",
            vec![turso::Value::Text(RULE.into()), turso::Value::Text(yaml)],
        )
        .await
        .expect("write the rule");
    }

    /// A reconciler whose next event is in the hand of the test. The word
    /// `panic` as a rule makes it panic.
    fn reconciler_by_hand(
        session: &Session,
        initial: Vec<RuleEvent>,
    ) -> (
        mpsc::Sender<RuleEvent>,
        watch::Receiver<AdviceRuleState>,
        tokio::task::JoinHandle<()>,
    ) {
        let (events, event_rx) = mpsc::channel(64);
        let (state, rule) = watch::channel(AdviceRuleState::Building);
        let board = RuleBoard {
            state,
            status: session.status.clone(),
            offers: BTreeMap::new(),
        };
        let reconciler = reconcile_rules(
            initial,
            event_rx,
            board,
            session.db.clone(),
            session.views.ddl_mutex(),
            session.shutdown.cancelled(),
            |yaml| {
                assert!(yaml != "panic", "a forced panic");
                parse_advice_rule(yaml)
            },
        );
        let task = tokio::spawn(reconciler.with_current_subscriber());
        (events, rule, task)
    }

    fn rule_named(block_id: &str, name: &str, anchor_tag: &str) -> RuleEvent {
        RuleEvent::Upserted {
            block_id: block_id.into(),
            content: format!(
                "name: {name}\nactive: true\nk: 3\nanchor:\n  has_tag: \
                 {anchor_tag}\ncandidates:\n  tag_overlap_recency:\n    source:\n      has_tag: \
                 lesson\n"
            ),
        }
    }

    async fn ready(rule: &mut watch::Receiver<AdviceRuleState>, name: &str) {
        let is_ready = rule.wait_for(|state| {
            matches!(state, AdviceRuleState::Ready { view, .. } if *view == format!("advice_rule_{name}"))
        });
        tokio::time::timeout(LIMIT, is_ready)
            .await
            .expect("the view is ready in time")
            .expect("the reconciler lives");
    }

    #[derive(Clone, Copy, PartialEq)]
    enum End {
        Events,
        Panic,
        Shutdown,
    }

    async fn the_end_of_the_reconciler_is_visible(end: End) {
        let folder = tempfile::tempdir().expect("temp folder");
        let session = Session::boot(&folder.path().join("advice.db")).await;
        let first = rule_named(RULE, "lessons", "task");
        let (events, mut rule, task) = reconciler_by_hand(&session, vec![first]);
        ready(&mut rule, "lessons").await;
        let new_block = "block:new-rule";
        match end {
            End::Events => drop(events),
            End::Panic => {
                let event = RuleEvent::Upserted {
                    block_id: new_block.into(),
                    content: "panic".into(),
                };
                events.send(event).await.expect("the reconciler lives");
                drop(events);
            }
            End::Shutdown => session.shutdown.shutdown(LIMIT).await.expect("stop"),
        }
        let joined = tokio::time::timeout(LIMIT, task).await.expect("it ends");
        assert_eq!(joined.is_err(), end == End::Panic);

        let orderly = end == End::Shutdown;
        assert!(rule.has_changed().is_err(), "the channel is closed");
        assert_eq!(*rule.borrow() == AdviceRuleState::Stopped, orderly);
        assert_eq!(session.status.error(RULE).is_none(), orderly);
        assert_eq!(session.status.error(new_block).is_some(), end == End::Panic);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_reconciler_without_events_leaves_an_error() {
        the_end_of_the_reconciler_is_visible(End::Events).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_reconciler_that_panics_leaves_an_error() {
        the_end_of_the_reconciler_is_visible(End::Panic).await;
    }

    /// One rule waits in the channel when the reconciler dies, the other two
    /// events come after its end.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rule_that_the_dead_reconciler_never_saw_gets_an_error() {
        let folder = tempfile::tempdir().expect("temp folder");
        let session = Session::boot(&folder.path().join("advice.db")).await;
        let (events, mut rule, task) = reconciler_by_hand(&session, Vec::new());
        let mutex = session.views.ddl_mutex();
        let held = mutex.lock().await;
        let dies = RuleEvent::Upserted {
            block_id: "block:dies".into(),
            content: "panic".into(),
        };
        for event in [
            rule_named(RULE, "lessons", "task"),
            dies,
            rule_named("block:waits", "waits", "task"),
        ] {
            events.send(event).await.expect("the reconciler lives");
        }
        drop(held);
        tokio::time::timeout(LIMIT, async { while rule.changed().await.is_ok() {} })
            .await
            .expect("the channel closes in time");

        let late = rule_named("block:late", "late", "task");
        let removed = RuleEvent::Deleted {
            block_id: RULE.into(),
        };
        for event in [late, removed] {
            events.send(event).await.expect("a late rule is still read");
        }
        drop(events);
        let joined = tokio::time::timeout(LIMIT, task).await.expect("it ends");
        assert!(joined.is_err(), "the panic goes on");
        for block_id in ["block:dies", "block:waits", "block:late"] {
            assert!(session.status.error(block_id).is_some(), "{block_id}");
        }
        assert!(
            session.status.get(RULE).is_none(),
            "a removed block has a status"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_reconciler_that_is_stopped_leaves_no_error() {
        the_end_of_the_reconciler_is_visible(End::Shutdown).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_reconciler_that_panics_at_the_start_leaves_an_error_on_each_rule() {
        let folder = tempfile::tempdir().expect("temp folder");
        let session = Session::boot(&folder.path().join("advice.db")).await;
        let first = RuleEvent::Upserted {
            block_id: RULE.into(),
            content: "panic".into(),
        };
        let second = rule_named("block:second", "second", "task");
        let (events, _rule, task) = reconciler_by_hand(&session, vec![first, second]);
        drop(events);
        let joined = tokio::time::timeout(LIMIT, task).await.expect("it ends");
        assert!(joined.is_err());
        for block_id in [RULE, "block:second"] {
            assert!(session.status.error(block_id).is_some(), "{block_id}");
        }
    }

    /// The offered rule and its open watch stay as they are while another rule
    /// is edited and removed.
    #[tokio::test(flavor = "multi_thread")]
    async fn another_rule_leaves_the_offered_view_open() {
        let folder = tempfile::tempdir().expect("temp folder");
        let session = Session::boot(&folder.path().join("advice.db")).await;
        let (events, mut rule, _task) = reconciler_by_hand(&session, Vec::new());
        let offered = rule_named("block:z", "offered", "task");
        events.send(offered).await.expect("the reconciler lives");
        ready(&mut rule, "offered").await;
        let sql = "SELECT lesson_id AS id FROM advice_rule_offered";
        let mut open = session.views.watch(sql).await.expect("open a watch");
        rule.mark_unchanged();

        for event in [
            rule_named("block:a", "other", "task"),
            rule_named("block:a", "other", "project"),
            RuleEvent::Deleted {
                block_id: "block:a".into(),
            },
        ] {
            let removed = matches!(event, RuleEvent::Deleted { .. });
            events.send(event).await.expect("the reconciler lives");
            let applied = async {
                while session.status.get("block:a").is_none() != removed {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::time::timeout(LIMIT, applied).await.expect("in time");
        }
        assert!(!rule.has_changed().expect("the reconciler lives"));

        for sql in [
            // ALLOW(sole_block_writer): test-only substrate seeding.
            "INSERT INTO block_raw (id) VALUES ('block:t'), ('block:l')",
            "INSERT INTO block_tags VALUES ('block:t', 'task'), ('block:t', 'x'), ('block:l', \
             'lesson'), ('block:l', 'x')",
        ] {
            session.db.execute(sql, vec![]).await.expect("write rows");
        }
        tokio::time::timeout(LIMIT, open.stream.next())
            .await
            .expect("the watch still reports")
            .expect("the watch is open");
    }

    async fn watch_views(db: &DbHandle) -> usize {
        let sql = "SELECT name FROM sqlite_master WHERE name LIKE 'watch_view_%'";
        let views = db.query(sql, Default::default()).await;
        views.expect("list the watch views").len()
    }

    /// Edits the rule just before a watch view on it goes to the database, and
    /// holds that watch until the reconciler is at the chosen place.
    struct EditBeforeCreate {
        db: DbHandle,
        until: Until,
        create_is_next: Arc<Notify>,
    }

    enum Until {
        /// The reconciler has listed the views on the rule's view and drops
        /// them. It gets there only when nothing excludes it from this watch.
        ItDrops,
        /// It has the edit; the database is then busy while the CREATE waits.
        ItHasTheEdit,
    }

    #[async_trait::async_trait]
    impl ClockGrainSeeder for EditBeforeCreate {
        async fn seed(&self, _: Grain) -> anyhow::Result<()> {
            let open = watch_views(&self.db).await;
            put_rule(&self.db, "project").await;
            let hold = tokio::time::Instant::now() + Duration::from_millis(500);
            while watch_views(&self.db).await == open && tokio::time::Instant::now() < hold {}
            if let Until::ItHasTheEdit = self.until {
                let db = self.db.clone();
                tokio::spawn(async move {
                    db.query(
                        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < \
                         200000) SELECT count(*) AS c FROM n",
                        Default::default(),
                    )
                    .await
                    .expect("keep the database busy");
                });
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            self.create_is_next.notify_one();
            Ok(())
        }
    }

    async fn rule_edited_beside_a_new_watch(until: Until, cancel_the_watch: bool) {
        let folder = tempfile::tempdir().expect("temp folder");
        let session = Session::boot(&folder.path().join("advice.db")).await;
        let create_is_next = Arc::new(Notify::new());
        session.views.set_clock_seeder(Arc::new(EditBeforeCreate {
            db: session.db.clone(),
            until,
            create_is_next: create_is_next.clone(),
        }));
        put_rule(&session.db, "task").await;
        session.start_reconciler().await;
        session.view_built_for("task").await;
        session.rule_is_active().await;
        let mut open = Vec::new();
        for column in ["anchor_id", "lesson_id", "shared_tag_count"] {
            let sql = format!("SELECT {column} AS id FROM {VIEW}");
            open.push(session.views.watch(&sql).await.expect("open a watch"));
        }

        let views = session.views.clone();
        let watch = tokio::spawn(async move {
            views
                .watch(&format!(
                    "SELECT r.lesson_id AS id FROM {VIEW} r JOIN clock c ON c.grain = 'minute'"
                ))
                .await
                .map(drop)
        });
        create_is_next.notified().await;
        if cancel_the_watch {
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert!(
                !watch.is_finished(),
                "the CREATE still waits in the database"
            );
            watch.abort();
        }
        session.view_built_for("project").await;
        session.rule_is_active().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_watch_never_blocks_the_drop_of_the_rule_view() {
        rule_edited_beside_a_new_watch(Until::ItDrops, false).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_watch_never_blocks_the_drop_of_the_rule_view() {
        rule_edited_beside_a_new_watch(Until::ItHasTheEdit, true).await;
    }

    /// Stops the reconciler at its first warning: it has the list of the views
    /// on the rule's view and has dropped none of them.
    struct HoldBeforeTheDrop(std::sync::Mutex<Option<Hold>>);

    struct Hold {
        reached: oneshot::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for HoldBeforeTheDrop {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let of_the_drop = *event.metadata().level() == tracing::Level::WARN
                && event.metadata().target() == "holon_turso::matview_manager";
            if of_the_drop && let Some(hold) = self.0.lock().unwrap().take() {
                hold.reached.send(()).expect("the test waits");
                tokio::task::block_in_place(|| hold.release.recv()).expect("the test lives");
            }
        }
    }

    /// The reconciler has `change` of the offered rule and is held before the
    /// drop of its view.
    struct HeldBeforeTheDrop {
        session: Session,
        rule: watch::Receiver<AdviceRuleState>,
        go_on: std::sync::mpsc::Sender<()>,
        _events: mpsc::Sender<RuleEvent>,
        _folder: tempfile::TempDir,
    }

    async fn held_before_the_drop(change: RuleEvent) -> HeldBeforeTheDrop {
        let folder = tempfile::tempdir().expect("temp folder");
        let session = Session::boot(&folder.path().join("advice.db")).await;
        let (reached, at_the_drop) = oneshot::channel();
        let (go_on, release) = std::sync::mpsc::channel();
        let hold = HoldBeforeTheDrop(std::sync::Mutex::new(Some(Hold { reached, release })));
        let _held = tracing_subscriber::registry().with(hold).set_default();
        let (events, mut rule, _task) = reconciler_by_hand(&session, Vec::new());
        let first = rule_named(RULE, "lessons", "task");
        events.send(first).await.expect("the reconciler lives");
        ready(&mut rule, "lessons").await;
        let sql = format!("SELECT lesson_id AS id FROM {VIEW}");
        session.views.watch(&sql).await.expect("open a watch");

        events.send(change).await.expect("the reconciler lives");
        tokio::time::timeout(LIMIT, at_the_drop)
            .await
            .expect("the reconciler comes to the drop")
            .expect("the hold is in place");
        HeldBeforeTheDrop {
            session,
            rule,
            go_on,
            _events: events,
            _folder: folder,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_view_is_not_offered_when_its_drop_starts() {
        let mut at_the_drops = Vec::new();
        for change in [
            rule_named(RULE, "lessons", "project"),
            rule_named(RULE, "renamed", "task"),
            RuleEvent::Deleted {
                block_id: RULE.into(),
            },
        ] {
            let held = held_before_the_drop(change.clone()).await;
            at_the_drops.push((change, held.rule.borrow().clone()));
            held.go_on.send(()).expect("the reconciler is held");
        }
        at_the_drops.retain(|(_, state)| *state != AdviceRuleState::Building);
        assert!(at_the_drops.is_empty(), "still offered: {at_the_drops:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_watch_between_the_list_and_the_drop_waits() {
        let edit = rule_named(RULE, "lessons", "project");
        let HeldBeforeTheDrop {
            session,
            mut rule,
            go_on,
            _events,
            _folder,
        } = held_before_the_drop(edit).await;
        let views = session.views.clone();
        let mut late = tokio::spawn(async move {
            let sql = format!("SELECT anchor_id AS id FROM {VIEW}");
            views.watch(&sql).await.map(drop)
        });
        let in_the_gap = tokio::time::timeout(Duration::from_secs(1), &mut late).await;
        go_on.send(()).expect("the reconciler is held");

        let built = rule.wait_for(|state| *state != AdviceRuleState::Building);
        let built = tokio::time::timeout(LIMIT, built)
            .await
            .expect("the rebuild ends in time")
            .expect("the reconciler lives")
            .clone();
        assert!(matches!(built, AdviceRuleState::Ready { .. }), "{built:?}");
        assert!(in_the_gap.is_err(), "a watch opened before the drop");
        tokio::time::timeout(LIMIT, late)
            .await
            .expect("the watch is served in time")
            .expect("join the watch")
            .expect("the watch is served");
    }

    /// The ways beside a watch that create a watch view.
    #[derive(Clone, Copy, Debug)]
    enum CreatesWatchViews {
        Preload,
        Rebuild,
    }

    fn every_way_beside_a_watch() -> [CreatesWatchViews; 2] {
        [CreatesWatchViews::Preload, CreatesWatchViews::Rebuild]
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_way_to_create_a_watch_view_runs_between_the_list_and_the_drop() {
        let mut ran = Vec::new();
        for way in every_way_beside_a_watch() {
            let edit = rule_named(RULE, "lessons", "project");
            let held = held_before_the_drop(edit).await;
            let views = held.session.views.clone();
            let mut late = tokio::spawn(async move {
                match way {
                    CreatesWatchViews::Preload => {
                        let sql = format!("SELECT anchor_id AS id FROM {VIEW}");
                        views.preload(&sql).await;
                        Ok(())
                    }
                    CreatesWatchViews::Rebuild => views.rebuild_watch_views().await.map(drop),
                }
            });
            let in_the_gap = tokio::time::timeout(Duration::from_secs(1), &mut late).await;
            held.go_on.send(()).expect("the reconciler is held");
            if in_the_gap.is_ok() {
                ran.push(way);
            } else {
                tokio::time::timeout(LIMIT, late)
                    .await
                    .expect("it ends in time")
                    .expect("join it")
                    .expect("it succeeds");
            }
        }
        assert!(ran.is_empty(), "ran between the list and the drop: {ran:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_watch_before_the_rule_view_is_served() {
        watch_before_the_rule_view(true).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_watch_before_the_reconciler_is_served() {
        watch_before_the_rule_view(false).await;
    }

    async fn watch_before_the_rule_view(reconciler_runs: bool) {
        let folder = tempfile::tempdir().expect("temp folder");
        let session = Session::boot(&folder.path().join("advice.db")).await;
        if reconciler_runs {
            session.start_reconciler().await;
        }
        let views = session.views.clone();
        let watch = tokio::spawn(async move {
            views
                .watch(&format!("SELECT lesson_id AS id FROM {VIEW}"))
                .await
                .map(drop)
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!watch.is_finished(), "the watch waits for the rule's view");

        put_rule(&session.db, "task").await;
        let reconciled = async {
            if !reconciler_runs {
                session.start_reconciler().await;
            }
            session.view_built_for("task").await;
            session.rule_is_active().await;
            watch
                .await
                .expect("join the watch")
                .expect("the watch is served");
        };
        tokio::time::timeout(LIMIT, reconciled)
            .await
            .expect("the rule and the watch do not wait for each other");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn after_a_restart_an_unchanged_rule_view_can_be_watched() {
        let folder = tempfile::tempdir().expect("temp folder");
        let file = folder.path().join("advice.db");
        let first = Session::boot(&file).await;
        put_rule(&first.db, "task").await;
        first.start_reconciler().await;
        first.view_built_for("task").await;
        first.rule_is_active().await;
        first
            .shutdown
            .shutdown(LIMIT)
            .await
            .expect("stop the tasks");
        first.db.shutdown().await.expect("stop the database");
        drop(first);

        let second = Session::boot(&file).await;
        second.start_reconciler().await;
        second.rule_is_active().await;
        tokio::time::timeout(
            Duration::from_secs(5),
            second
                .views
                .watch(&format!("SELECT lesson_id AS id FROM {VIEW}")),
        )
        .await
        .expect("the watch does not wait for a view that stands")
        .expect("the watch is served");
    }

    /// Drawn histories of three rule blocks against a plain model, with a
    /// reader that opens the offered view as the weaver does. What a reader
    /// shows of an open view is drawn in the test of the weaver.
    mod drawn {
        use std::collections::BTreeSet;

        use proptest::prelude::*;
        use proptest::sample::select;
        use proptest::test_runner::Config;
        use proptest::test_runner::TestCaseError;
        use proptest::test_runner::TestRunner;

        use super::*;

        /// A rule name must be a slug.
        const UNPARSEABLE: &str = "Not A Slug";

        #[derive(Clone, Debug, PartialEq)]
        struct Rule {
            name: String,
            active: bool,
            anchor_tag: String,
            k: u8,
        }

        #[derive(Clone, Debug)]
        struct Step {
            block: String,
            /// `None` removes the block.
            rule: Option<Rule>,
            /// Whether the test looks before the next step comes.
            look: bool,
        }

        #[derive(Clone, Debug)]
        struct Case {
            /// So many steps are there before the reconciler starts.
            initial: usize,
            steps: Vec<Step>,
        }

        impl Step {
            fn event(&self) -> RuleEvent {
                let block_id = self.block.clone();
                match &self.rule {
                    None => RuleEvent::Deleted { block_id },
                    Some(rule) => RuleEvent::Upserted {
                        block_id,
                        content: format!(
                            "name: \"{}\"\nactive: {}\nk: {}\nanchor:\n  has_tag: \"{}\"\ncandidates:\n  \
                             tag_overlap_recency:\n    source:\n      has_tag: lesson\n",
                            rule.name, rule.active, rule.k, rule.anchor_tag
                        ),
                    },
                }
            }
        }

        #[derive(Debug, PartialEq)]
        enum Block {
            Offers(Rule),
            SwitchedOff,
            Refused,
        }

        #[derive(Default)]
        struct Model {
            /// The first block with a name keeps it.
            owners: BTreeMap<String, String>,
            blocks: BTreeMap<String, Block>,
        }

        impl Model {
            fn apply(&mut self, step: &Step) {
                let Step { block, rule, .. } = step;
                let Some(rule) = rule else {
                    self.owners.retain(|_, owner| owner != block);
                    self.blocks.remove(block);
                    return;
                };
                let free = self
                    .owners
                    .get(&rule.name)
                    .is_none_or(|owner| owner == block);
                self.owners.retain(|_, owner| owner != block);
                let accepted = free && rule.name != UNPARSEABLE && (1..=10).contains(&rule.k);
                if accepted {
                    self.owners.insert(rule.name.clone(), block.clone());
                }
                // The boundary to SQL refuses a quote in a tag.
                let now = match rule {
                    _ if !accepted => Block::Refused,
                    Rule { active: false, .. } => Block::SwitchedOff,
                    _ if rule.anchor_tag.contains('\'') => Block::Refused,
                    _ => Block::Offers(rule.clone()),
                };
                self.blocks.insert(block.clone(), now);
            }

            fn offered(&self) -> Option<(String, Rule)> {
                self.blocks.iter().rev().find_map(|(block, now)| match now {
                    Block::Offers(rule) => Some((block.clone(), rule.clone())),
                    _ => None,
                })
            }

            fn state(&self, status: &AdviceRuleStatusHandle) -> AdviceRuleState {
                if let Some((_, rule)) = self.offered() {
                    return AdviceRuleState::Ready {
                        view: format!("advice_rule_{}", rule.name),
                        k: rule.k,
                    };
                }
                let refused = |(_, now): &(&String, &Block)| **now == Block::Refused;
                match self.blocks.iter().rev().find(refused) {
                    Some((block, _)) => AdviceRuleState::Failed(
                        status.get(block).map(|s| s.to_string()).unwrap_or_default(),
                    ),
                    None => AdviceRuleState::NoRule,
                }
            }
        }

        #[derive(Debug)]
        struct Read {
            /// The first value that was not `Building`.
            first: Option<AdviceRuleState>,
            /// The anchors in the open watch, `None` without an offered view.
            anchors: Option<Result<Vec<String>, String>>,
        }

        async fn strings(db: &DbHandle, sql: &str) -> Result<Vec<String>, String> {
            let rows = db.query(sql, Default::default()).await;
            let rows = rows.map_err(|e| format!("{sql}: {e:#}"))?;
            Ok(rows
                .iter()
                .map(|row| row["id"].as_string().expect("a text id").to_string())
                .collect())
        }

        /// Opens a watch at each offered view and gives it up when the value
        /// moves. Answers a question only after every move.
        async fn follow(
            views: Arc<MatviewManager>,
            db: DbHandle,
            mut rule: watch::Receiver<AdviceRuleState>,
            mut questions: mpsc::Receiver<oneshot::Sender<Read>>,
        ) {
            let mut first = None;
            loop {
                let state = rule.borrow_and_update().clone();
                if state != AdviceRuleState::Building {
                    first.get_or_insert(state.clone());
                }
                let open = match &state {
                    AdviceRuleState::Ready { view, .. } => {
                        let sql = format!("SELECT anchor_id AS id FROM {view}");
                        tokio::select! {
                            biased;
                            moved = rule.changed() => match moved {
                                Ok(()) => continue,
                                Err(_) => return,
                            },
                            open = views.watch(&sql) => Some(open),
                        }
                    }
                    _ => None,
                };
                loop {
                    let question = tokio::select! {
                        biased;
                        moved = rule.changed() => match moved {
                            Ok(()) => break,
                            Err(_) => return,
                        },
                        question = questions.recv() => question,
                    };
                    let Some(question) = question else { return };
                    let anchors = match &open {
                        None => None,
                        Some(Err(e)) => Some(Err(format!("{e:#}"))),
                        Some(Ok(open)) => {
                            let sql = format!("SELECT id FROM {}", open.view_name);
                            Some(strings(&db, &sql).await)
                        }
                    };
                    let first = first.clone();
                    question
                        .send(Read { first, anchors })
                        .expect("the test waits");
                }
            }
        }

        async fn run(case: &Case) -> Result<(), String> {
            let folder = tempfile::tempdir().expect("temp folder");
            let session = Session::boot(&folder.path().join("advice.db")).await;
            // One anchor for each tag of a rule, one lesson for all. `%` joins
            // them, because no rule can name it.
            let mut ids: BTreeSet<_> = case
                .steps
                .iter()
                .filter_map(|step| Some(step.rule.as_ref()?.anchor_tag.replace('\'', "''")))
                .collect();
            ids.insert("lesson".into());
            for id in ids {
                for sql in [
                    // ALLOW(sole_block_writer): test-only substrate seeding.
                    format!("INSERT INTO block_raw (id) VALUES ('{id}')"),
                    format!("INSERT INTO block_tags VALUES ('{id}', '{id}'), ('{id}', '%')"),
                ] {
                    session.db.execute(&sql, vec![]).await.expect("write rows");
                }
            }
            let blocks: BTreeSet<_> = case.steps.iter().map(|step| &step.block).collect();
            let mut model = Model::default();
            let (initial, later) = case.steps.split_at(case.initial.min(case.steps.len()));
            initial.iter().for_each(|step| model.apply(step));
            let (events, mut rule, _task) =
                reconciler_by_hand(&session, initial.iter().map(Step::event).collect());
            let (questions, asked) = mpsc::channel(1);
            tokio::spawn(follow(
                session.views.clone(),
                session.db.clone(),
                rule.clone(),
                asked,
            ));
            let lock = session.views.ddl_mutex();

            let rounds = later.split_inclusive(|step| step.look);
            for round in std::iter::once(&later[..0]).chain(rounds) {
                let before = model.offered();
                for step in round {
                    model.apply(step);
                    events
                        .send(step.event())
                        .await
                        .expect("the reconciler lives");
                }
                // The reconciler waits without the lock only for the next
                // event, and one that merely yields runs on before this test.
                loop {
                    tokio::task::yield_now().await;
                    if events.capacity() == events.max_capacity() && lock.try_lock().is_ok() {
                        break;
                    }
                }

                for block in &blocks {
                    let status = session.status.get(block);
                    let holds = match model.blocks.get(*block) {
                        None => status.is_none(),
                        Some(Block::Refused) => status.as_ref().is_some_and(|s| !s.is_active()),
                        Some(_) => status.as_ref().is_some_and(AdviceRuleStatus::is_active),
                    };
                    if !holds {
                        return Err(format!("status of {block} after {round:?}: {status:?}"));
                    }
                }
                let moved = rule.has_changed().expect("the reconciler lives");
                let state = rule.borrow_and_update().clone();
                let demanded = model.state(&session.status);
                if state != demanded {
                    return Err(format!("after {round:?}: {state:?}, demanded {demanded:?}"));
                }
                let of_another_rule =
                    |(block, _): (String, _)| matches!(round, [step] if step.block != block);
                if moved && before == model.offered() && before.is_some_and(of_another_rule) {
                    return Err(format!("{round:?} moved the value of another rule"));
                }

                let views = "SELECT name AS id FROM sqlite_master WHERE type = 'view' AND name \
                             LIKE 'advice_rule_%' ORDER BY name";
                let standing = strings(&session.db, views).await?;
                let mut offers: Vec<_> = model
                    .blocks
                    .values()
                    .filter_map(|now| match now {
                        Block::Offers(rule) => Some(format!("advice_rule_{}", rule.name)),
                        _ => None,
                    })
                    .collect();
                offers.sort();
                if standing != offers {
                    return Err(format!("views {standing:?}, demanded {offers:?}"));
                }

                let (question, answer) = oneshot::channel();
                questions.send(question).await.expect("the reader lives");
                let read = tokio::time::timeout(LIMIT, answer)
                    .await
                    .map_err(|_| "the reader's watch does not open".to_string())?
                    .expect("the reader lives");
                let anchors = model.offered().map(|(_, rule)| Ok(vec![rule.anchor_tag]));
                if read.anchors != anchors {
                    return Err(format!("after {round:?}: {read:?}, demanded {anchors:?}"));
                }
                if round.is_empty() && read.first.as_ref() != Some(&demanded) {
                    return Err(format!("the start gives {read:?}, demanded {demanded:?}"));
                }
            }
            Ok(())
        }

        fn case() -> impl Strategy<Value = Case> {
            // Most often few names, tags and blocks, so that the steps meet.
            let name = prop_oneof![
                3 => select(vec!["lessons", "lessons", "other", UNPARSEABLE])
                    .prop_map(String::from),
                1 => "[a-z0-9_]{1,40}",
            ];
            let anchor_tag = prop_oneof![
                4 => select(vec!["task", "task", "project", "project", "a'b"])
                    .prop_map(String::from),
                1 => "[A-Za-z0-9_./:-][A-Za-z0-9 _./:-]{0,40}",
            ];
            let block = prop_oneof![
                4 => select(vec!["block:a", "block:b", "block:c"]).prop_map(String::from),
                1 => any::<u8>().prop_map(|n| format!("block:{n}")),
            ];
            let rule = (name, proptest::bool::weighted(0.8), anchor_tag, 0..=11u8).prop_map(
                |(name, active, anchor_tag, k)| Rule {
                    name,
                    active,
                    anchor_tag,
                    k,
                },
            );
            let step = (block, proptest::option::weighted(0.8, rule), any::<bool>())
                .prop_map(|(block, rule, look)| Step { block, rule, look });
            let steps = |most| proptest::collection::vec(step.clone(), 0..most);
            prop_oneof![
                3 => (0..4usize, steps(12)),
                1 => (0..100usize, steps(100)),
            ]
            .prop_map(|(initial, steps)| Case { initial, steps })
        }

        /// A start with so many rules that the reconciler yields between two.
        fn long_start() -> Case {
            let removed = Step {
                block: "block:a".into(),
                rule: None,
                look: false,
            };
            let last = Step {
                block: "block:c".into(),
                rule: Some(Rule {
                    name: "lessons".into(),
                    active: true,
                    anchor_tag: "task".into(),
                    k: 3,
                }),
                look: false,
            };
            let mut steps = vec![removed; 32];
            steps.push(last);
            Case { initial: 33, steps }
        }

        fn check(case: &Case) -> Result<(), String> {
            eprintln!("CASE {case:?}");
            tokio::runtime::Builder::new_current_thread()
                .event_interval(u32::MAX)
                .enable_all()
                .build()
                .expect("a runtime")
                .block_on(run(case))
                .inspect_err(|wrong| eprintln!("RED {wrong}"))
        }

        /// Assures that after each drawn history the value, the status of each
        /// rule block, the views in the store and an open reader agree with
        /// the rules.
        #[test]
        fn a_reader_of_the_value_follows_every_history_of_the_rules() {
            check(&long_start()).unwrap_or_else(|wrong| panic!("{wrong}"));
            TestRunner::new(Config {
                cases: 256,
                max_shrink_iters: 200,
                max_shrink_time: 60_000,
                failure_persistence: None,
                ..Config::default()
            })
            .run(&case(), |case| check(&case).map_err(TestCaseError::fail))
            .unwrap_or_else(|e| panic!("{e}"));
        }
    }
}
