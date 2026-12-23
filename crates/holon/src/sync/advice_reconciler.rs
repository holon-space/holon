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
//! Initial rows are pushed through the same channel *before* the stream drainer
//! starts, so the reconciler sees them first (ordering).

use holon_advice::AdviceReconcilerState;
use holon_advice::AdviceRuleStatus;
use holon_advice::AdviceRuleStatusHandle;
use holon_advice::ReconcilePlan;
use holon_advice::RuleEvent;
use holon_advice::StatusOutcome;
use holon_advice::parse_advice_rule;
use holon_advice::reconcile_advice_rule;
use holon_api::StorageEntity;
use holon_api::streaming::Change;
use tokio::sync::mpsc;
use tokio_stream::StreamExt;

use crate::storage::turso::DbHandle;
use crate::sync::MatviewManager;
use crate::sync::matview_manager::drop_named_view;

/// Marker that the reconciler is running. Its two tasks belong to the session's
/// `SessionShutdown`, which is what stops them — this handle owns no lifetime.
pub struct AdviceReconcilerHandle;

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

/// Execute one plan against the live DB, recording status. DDL failures are
/// surfaced (status + `tracing::error`), never swallowed.
async fn apply_reconcile_plan(
    db_handle: &DbHandle,
    status: &AdviceRuleStatusHandle,
    plan: ReconcilePlan,
) {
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
        StatusOutcome::Clear { block_id } => status.clear(&block_id),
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
            status.set(block_id, recorded);
        }
    }
}

/// Discover advice-rule blocks and keep their matviews reconciled with live
/// edits.
///
/// Returns a handle that must be held (on the engine) for the reconciler to
/// keep running. Watches [`holon_advice::GET_ADVICE_RULES_SQL`] via
/// `matview_manager` exactly like the profile resolver watches `PROFILE_SQL`.
pub async fn spawn_advice_reconciler(
    matview_manager: &MatviewManager,
    db_handle: DbHandle,
    status: AdviceRuleStatusHandle,
    shutdown: &holon_api::lifecycle::SessionShutdown,
) -> anyhow::Result<AdviceReconcilerHandle> {
    let watch = matview_manager
        .watch(holon_advice::GET_ADVICE_RULES_SQL)
        .await?;

    let (event_tx, mut event_rx) = mpsc::channel::<RuleEvent>(64);

    // Reconciler task: owns the DbHandle, runs DDL sequentially. Registered
    // with the session because a DDL statement issued after the storage actor
    // closes is exactly what an orderly shutdown exists to prevent.
    let reconciler_cancel = shutdown.token();
    let ddl_mutex = matview_manager.ddl_mutex();
    shutdown.spawn("advice-reconciler", async move {
        let mut state = AdviceReconcilerState::new();
        loop {
            // `biased`: a shutdown wins over a queued event, so no plan starts
            // against a store that is closing.
            let event = tokio::select! {
                biased;
                () = reconciler_cancel.cancelled() => return,
                event = event_rx.recv() => match event {
                    Some(event) => event,
                    None => return,
                },
            };
            let plan = state.plan(event, parse_advice_rule);
            let _no_new_watch = ddl_mutex.lock().await;
            apply_reconcile_plan(&db_handle, &status, plan).await;
        }
    });

    // Feed initial rows through the SAME channel first (ordering before the
    // stream).
    for row in watch.initial_rows {
        if let Some(event) = row_to_event(row)
            && event_tx.send(event).await.is_err()
        {
            return Ok(AdviceReconcilerHandle);
        }
    }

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

    Ok(AdviceReconcilerHandle)
}

/// Fixed cases, because each one forces a single order of events by a hold.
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
            "INSERT OR REPLACE INTO block (id, content, content_type, source_language) VALUES (?, \
             ?, 'source', 'holon_advice_rule_yaml')",
            vec![
                turso::Value::Text(RULE.into()),
                turso::Value::Text(yaml.into()),
            ],
        )
        .await
        .expect("write the rule");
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
            assert!(!watch.is_finished(), "the CREATE still waits in the database");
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
}
