//! A warm reboot over an unchanged schema must keep every materialized view the
//! schema modules own, not drop and rebuild it.
//!
//! Rebuilding `block_with_path` (a recursive CTE over every block) cost
//! 2.5–2.8 s of each warm boot at 10k blocks and 40 s at 50k. The oracle is
//! the DDL the actor executes (its `holon_latency` `matview_ddl` events), not
//! wall time.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;

use holon_core::storage::Resource;
use holon_turso::matview_manager::reconcile_named_view;
use holon_turso::schema_module::SchemaModule;
use holon_turso::schema_modules::*;
use holon_turso::turso::DbHandle;
use holon_turso::turso::TursoBackend;
use tokio::sync::broadcast;
use tracing::field::Field;
use tracing::field::Visit;
use tracing_subscriber::layer::Context;
use tracing_subscriber::layer::Layer;

/// The worker threads of each recording test's runtime, where its actors run.
/// Other tests of this binary boot databases at the same time and emit the same
/// events, so a recorder hears only the threads of its own test.
const REBOOT_WORKERS: &str = "warm-reboot-workers";
const UPGRADE_WORKERS: &str = "stopped-upgrade-workers";

/// The object name of every `matview_ddl` event from [`REBOOT_WORKERS`].
#[derive(Clone, Default)]
struct DdlTargets(Arc<Mutex<Vec<String>>>);

impl DdlTargets {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

#[derive(Default)]
struct LatencyFields {
    stage: Option<String>,
    view: Option<String>,
}

impl Visit for LatencyFields {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "stage" => self.stage = Some(value.to_string()),
            "view" => self.view = Some(value.to_string()),
            _ => {}
        }
    }

    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
}

/// The object of the DDL statement whose end this event of `workers` tells.
fn ddl_target(event: &tracing::Event<'_>, workers: &str) -> Option<String> {
    if event.metadata().target() != "holon_latency"
        || std::thread::current().name() != Some(workers)
    {
        return None;
    }
    let mut fields = LatencyFields::default();
    event.record(&mut fields);
    (fields.stage.as_deref() == Some("matview_ddl"))
        .then(|| fields.view.expect("matview_ddl event names its object"))
}

impl<S: tracing::Subscriber> Layer<S> for DdlTargets {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        if let Some(target) = ddl_target(event, REBOOT_WORKERS) {
            self.0.lock().unwrap().push(target);
        }
    }
}

/// Name and bytes of each file of a database.
type Files = Vec<(std::ffi::OsString, Vec<u8>)>;

/// The files of the database in `dir` after each DDL statement that changed
/// them: what a process killed there leaves behind.
#[derive(Clone)]
struct Stops {
    dir: std::path::PathBuf,
    places: Arc<Mutex<Vec<(String, Files)>>>,
}

impl<S: tracing::Subscriber> Layer<S> for Stops {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        let Some(target) = ddl_target(event, UPGRADE_WORKERS) else {
            return;
        };
        let mut files: Files = std::fs::read_dir(&self.dir)
            .expect("read the database folder")
            .map(|entry| {
                let entry = entry.expect("entry of the database folder");
                let bytes = std::fs::read(entry.path()).expect("read a database file");
                (entry.file_name(), bytes)
            })
            .collect();
        files.sort();
        let mut places = self.places.lock().unwrap();
        if places.last().is_none_or(|(_, last)| *last != files) {
            places.push((target, files));
        }
    }
}

fn modules() -> Vec<Box<dyn SchemaModule>> {
    vec![
        Box::new(CoreSchemaModule),
        Box::new(BlockSchemaModule),
        Box::new(BlockMatviewSchemaModule),
        Box::new(BlockRequirementEdgesSchemaModule),
        Box::new(TrustProposalsSchemaModule),
        Box::new(BlockHierarchySchemaModule),
        Box::new(NavigationSchemaModule),
        Box::new(SyncStateSchemaModule),
        Box::new(IntegrationStateSchemaModule),
        Box::new(OperationsSchemaModule),
        Box::new(HistorySchemaModule),
        Box::new(BlockDerivedSchemaModule),
        Box::new(AutomationsJournalSchemaModule),
        Box::new(JournalDayPagesSchemaModule),
        Box::new(JournalFeedSchemaModule),
        Box::new(LinkSchemaModule),
        Box::new(IdentitySchemaModule),
    ]
}

/// Every module in dependency order, as the DI graph orders them at boot.
pub(crate) async fn ensure_all(handle: &DbHandle) {
    let mut pending = modules();
    let mut ready: HashSet<Resource> = HashSet::new();
    while !pending.is_empty() {
        let next = pending
            .iter()
            .position(|m| m.requires().iter().all(|r| ready.contains(r)))
            .unwrap_or_else(|| {
                panic!(
                    "no schema module is runnable; unmet requirements: {:?}",
                    pending
                        .iter()
                        .map(|m| (m.name().to_string(), m.requires()))
                        .collect::<Vec<_>>()
                )
            });
        let module = pending.remove(next);
        module
            .ensure_schema(handle)
            .await
            .unwrap_or_else(|e| panic!("ensure_schema {}: {e}", module.name()));
        module
            .initialize_data(handle)
            .await
            .unwrap_or_else(|e| panic!("initialize_data {}: {e}", module.name()));
        ready.extend(module.provides());
    }
}

/// A database path in `dir` that links to a file in `real`. A start never
/// replaces such a file, so the schema step makes changed views in it.
fn linked(dir: &Path, real: &Path) -> std::path::PathBuf {
    let path = dir.join("linked.db");
    std::os::unix::fs::symlink(real.join("linked.db"), &path).expect("link the database");
    path
}

async fn open(path: &Path) -> (TursoBackend, DbHandle) {
    let db = TursoBackend::open_database(path).expect("open db file");
    TursoBackend::new(db, broadcast::channel(64).0).expect("backend")
}

async fn view_sql(handle: &DbHandle) -> HashMap<String, String> {
    handle
        .query(
            "SELECT name, sql FROM sqlite_master WHERE type = 'view'",
            HashMap::new(),
        )
        .await
        .expect("read sqlite_master")
        .into_iter()
        .map(|row| match (row.get("name"), row.get("sql")) {
            (Some(holon_api::Value::String(n)), Some(holon_api::Value::String(s))) => {
                (n.clone(), s.clone())
            }
            other => panic!("view row without name/sql: {other:?}"),
        })
        .collect()
}

async fn paths(handle: &DbHandle) -> Vec<(String, String)> {
    handle
        .query(
            "SELECT id, path FROM block_with_path ORDER BY id",
            HashMap::new(),
        )
        .await
        .expect("read block_with_path")
        .into_iter()
        .map(|row| match (row.get("id"), row.get("path")) {
            (Some(holon_api::Value::String(i)), Some(holon_api::Value::String(p))) => {
                (i.clone(), p.clone())
            }
            other => panic!("block_with_path row without id/path: {other:?}"),
        })
        .collect()
}

async fn seed(handle: &DbHandle) {
    for (id, parent) in [
        ("block:root", "sentinel:no_parent"),
        ("block:child", "block:root"),
    ] {
        handle
            .execute(
                "INSERT INTO block_raw (id, parent_id, content) VALUES (?, ?, 'x')",
                vec![
                    turso::Value::Text(id.to_string()),
                    turso::Value::Text(parent.to_string()),
                ],
            )
            .await
            .expect("seed block_raw");
    }
}

fn expected_paths() -> Vec<(String, String)> {
    vec![
        (
            "block:child".to_string(),
            "/block:root/block:child".to_string(),
        ),
        ("block:root".to_string(), "/block:root".to_string()),
    ]
}

/// One boot running every schema module: the DDL targets of that pass, the
/// stored views and the `block_with_path` rows.
async fn boot(
    path: &Path,
    ddl: &DdlTargets,
) -> (Vec<String>, HashMap<String, String>, Vec<(String, String)>) {
    let (backend, handle) = open(path).await;
    ddl.take();
    ensure_all(&handle).await;
    let ran = ddl.take();
    let views = view_sql(&handle).await;
    let paths = paths(&handle).await;
    handle.shutdown().await.expect("shutdown");
    drop(backend);
    (ran, views, paths)
}

fn rebuilt_views<'a>(ran: &'a [String], existing: &HashMap<String, String>) -> Vec<&'a String> {
    let mut rebuilt: Vec<&String> = ran.iter().filter(|n| existing.contains_key(*n)).collect();
    rebuilt.sort();
    rebuilt.dedup();
    rebuilt
}

#[test]
fn warm_reboot_rebuilds_no_matview_and_a_changed_base_rebuilds_its_dependents() {
    tokio::runtime::Builder::new_multi_thread()
        .thread_name(REBOOT_WORKERS)
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(async {
            for in_place in [true, false] {
                warm_reboot_on_own_workers(in_place).await;
            }
        });
}

/// The definition of `block` that joins every list in one view, and
/// `block_with_path` over it, as the stores of earlier releases hold them.
async fn plant_views_of_the_wide_block(handle: &DbHandle) {
    let fields = BlockSchemaModule.edge_fields();
    let columns: Vec<String> = holon_api::schema::BLOCK
        .columns()
        .iter()
        .map(|c| format!("b.{c}"))
        .chain(fields.iter().map(|d| {
            let agg = format!("{}_agg", d.join_table);
            format!("COALESCE({agg}.vals, '[]') AS {}", d.field.column())
        }))
        .collect();
    let joins: String = fields
        .iter()
        .map(|d| {
            format!(
                " LEFT OUTER JOIN {0}_agg ON {0}_agg.source_id = b.id",
                d.join_table
            )
        })
        .collect();
    let wide = format!(
        "SELECT {} FROM block_raw b{joins} WHERE b.id != 'sentinel:no_parent'",
        columns.join(", ")
    );
    reconcile_named_view(handle, "block", &wide)
        .await
        .expect("plant the wide block");
    // From the last to the first: each stands over the one before.
    for d in fields.iter().rev() {
        handle
            .execute_ddl(&format!("DROP VIEW block_ids_{}", d.field.column()))
            .await
            .expect("drop a view of the lists");
    }
    handle
        .execute_ddl("DROP VIEW block_ids")
        .await
        .expect("drop the view of the ids");
    let over_block =
        include_str!("../sql/schema/blocks_with_paths.sql").replace("FROM block_raw", "FROM block");
    for (view, select) in [
        ("block_with_path", over_block.as_str()),
        (
            "journal_day_pages",
            include_str!("../sql/schema/journal_day_pages_matview.sql"),
        ),
    ] {
        reconcile_named_view(handle, view, select)
            .await
            .unwrap_or_else(|e| panic!("plant {view} over the wide block: {e}"));
    }
}

/// Every view and index with its SQL, and the rows of the lines and of the
/// views over them.
async fn store(handle: &DbHandle) -> Vec<(String, Vec<String>)> {
    let mut held = Vec::new();
    for sql in [
        "SELECT type, name, sql FROM sqlite_master WHERE type IN ('view', 'index') ORDER BY name",
        "SELECT * FROM block_raw ORDER BY id",
        "SELECT * FROM block ORDER BY id",
        "SELECT * FROM block_with_path ORDER BY id",
        "SELECT * FROM journal_day_pages ORDER BY id",
    ] {
        let rows = handle
            .query(sql, HashMap::new())
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .into_iter()
            .map(|row| {
                let row: std::collections::BTreeMap<_, _> = row.into_iter().collect();
                format!("{row:?}")
            })
            .collect();
        held.push((sql.to_string(), rows));
    }
    held
}

/// Not drawn: every place at which the upgrade can stop between two statements
/// is run.
#[test]
fn an_upgrade_stopped_after_any_statement_is_finished_by_the_next_start() {
    tokio::runtime::Builder::new_multi_thread()
        .thread_name(UPGRADE_WORKERS)
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(async {
            let dir = tempfile::tempdir().expect("tempdir");
            let real = tempfile::tempdir().expect("tempdir");
            let path = linked(dir.path(), real.path());
            let (backend, handle) = open(&path).await;
            ensure_all(&handle).await;
            seed(&handle).await;
            for (id, parent) in [("block:journals", "block:root"), ("block:day", "block:journals")] {
                handle
                    .execute(
                        &format!("INSERT INTO block_raw (id, parent_id, content) VALUES ('{id}', '{parent}', 'x')"),
                        vec![],
                    )
                    .await
                    .expect("seed a journal page");
            }
            for d in BlockSchemaModule.edge_fields() {
                for target in ["Page", "block:root"] {
                    handle
                        .execute(
                            &format!(
                                "INSERT INTO {} ({}, {}) VALUES ('block:day', '{target}')",
                                d.join_table, d.source_col, d.target_col
                            ),
                            vec![],
                        )
                        .await
                        .expect("seed an edge");
                }
            }
            let current = store(&handle).await;
            assert!(current.iter().all(|(_, rows)| !rows.is_empty()), "{current:#?}");
            plant_views_of_the_wide_block(&handle).await;
            assert_ne!(store(&handle).await, current, "the wide form is planted");
            handle.shutdown().await.expect("shutdown the old release");
            drop(backend);

            let stops = Stops {
                dir: dir.path().to_path_buf(),
                places: Arc::default(),
            };
            {
                let _recorder = crate::scoped_tracing::Scope::new("trace", stops.clone());
                let (backend, handle) = open(&path).await;
                ensure_all(&handle).await;
                assert_eq!(store(&handle).await, current, "the upgrade without a stop");
                handle.shutdown().await.expect("shutdown the upgrade");
                drop(backend);
            }

            let places = std::mem::take(&mut *stops.places.lock().unwrap());
            for view in ["block_ids", "block", "block_with_path", "journal_day_pages"] {
                assert!(
                    places.iter().any(|(target, _)| target == view),
                    "no stop at {view}"
                );
            }
            let mut red = Vec::new();
            for (at, (target, files)) in places.iter().enumerate() {
                let dir = tempfile::tempdir().expect("tempdir");
                let real = tempfile::tempdir().expect("tempdir");
                let path = linked(dir.path(), real.path());
                for (name, bytes) in files {
                    std::fs::write(dir.path().join(name), bytes).expect("write a database file");
                }
                let (backend, handle) = open(&path).await;
                ensure_all(&handle).await;
                for (held, expected) in store(&handle).await.iter().zip(&current) {
                    if held != expected {
                        red.push(format!("place {at}, after {target}: {}", held.0));
                    }
                }
                handle.shutdown().await.expect("shutdown the next start");
                drop(backend);
            }
            assert!(
                red.is_empty(),
                "{} of {} places differ: {red:#?}",
                red.len(),
                places.len()
            );
            eprintln!("[stops] {} places", places.len());
        });
}

/// `in_place`: the file cannot be replaced, so the schema step makes the
/// changed views. Otherwise the start puts a new file in its place.
async fn warm_reboot_on_own_workers(in_place: bool) {
    let ddl = DdlTargets::default();
    let _recorder = crate::scoped_tracing::Scope::new("trace", ddl.clone());

    let dir = tempfile::tempdir().expect("tempdir");
    let real = tempfile::tempdir().expect("tempdir");
    let path = match in_place {
        true => linked(dir.path(), real.path()),
        false => dir.path().join("warm.db"),
    };

    let (_, cold_views, _) = boot(&path, &ddl).await;
    assert!(
        cold_views.contains_key("block_with_path"),
        "the cold boot must create block_with_path, or this test proves nothing: {:?}",
        cold_views.keys()
    );
    {
        let (backend, handle) = open(&path).await;
        seed(&handle).await;
        handle.shutdown().await.expect("shutdown seeding");
        drop(backend);
    }

    let (warm_ddl, warm_views, warm_paths) = boot(&path, &ddl).await;
    let rebuilt = rebuilt_views(&warm_ddl, &cold_views);
    assert!(
        rebuilt.is_empty(),
        "a warm reboot over an unchanged schema ran DDL against these existing matviews: \
         {rebuilt:?}\nstored definitions:\n{}",
        rebuilt
            .iter()
            .map(|v| format!("  {v}: {}", cold_views[*v]))
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert_eq!(
        warm_views, cold_views,
        "the warm boot changed the stored view set"
    );
    assert_eq!(warm_paths, expected_paths(), "warm block_with_path rows");

    // A database written by a release whose `block` definition differed: the
    // stale `block` carries a `journal_day_pages` and a `block_with_path` built
    // over it.
    {
        let (backend, handle) = open(&path).await;
        reconcile_named_view(
            &handle,
            "block",
            "SELECT b.*, '[]' AS tags, '[]' AS requires, '[]' AS advice_suppressed \
             FROM block_raw b WHERE b.id != 'sentinel:no_parent'",
        )
        .await
        .expect("plant a stale block definition");
        reconcile_named_view(
            &handle,
            "journal_day_pages",
            include_str!("../sql/schema/journal_day_pages_matview.sql"),
        )
        .await
        .expect("build journal_day_pages over the stale block");
        reconcile_named_view(
            &handle,
            "block_with_path",
            &include_str!("../sql/schema/blocks_with_paths.sql")
                .replace("FROM block_raw", "FROM block"),
        )
        .await
        .expect("build block_with_path over the stale block");
        handle.shutdown().await.expect("shutdown stale boot");
        drop(backend);
    }
    let (upgrade_ddl, upgrade_views, upgrade_paths) = boot(&path, &ddl).await;
    for view in ["block", "journal_day_pages", "block_with_path"] {
        assert_eq!(
            upgrade_ddl.iter().any(|n| n == view),
            in_place,
            "the schema step rebuilds {view} over a changed `block` exactly when no new file \
             brought it; DDL ran: {upgrade_ddl:?}"
        );
    }
    assert_eq!(
        upgrade_views, cold_views,
        "the upgrade boot must converge on the current definitions"
    );
    assert_eq!(
        upgrade_paths,
        expected_paths(),
        "block_with_path rows after the cascade rebuild"
    );

    let (settled_ddl, _, _) = boot(&path, &ddl).await;
    let rebuilt = rebuilt_views(&settled_ddl, &cold_views);
    assert!(
        rebuilt.is_empty(),
        "the boot after an upgrade must rebuild nothing again: {rebuilt:?}"
    );

    // A database written by a release whose `block_with_path` had no
    // `sort_key`, and the same database after an upgrade boot that stopped
    // between the drop of that view and the new one.
    let current = include_str!("../sql/schema/blocks_with_paths.sql");
    let narrow: String = current
        .lines()
        .filter(|line| line.trim().trim_start_matches("b.") != "sort_key,")
        .map(|line| format!("{line}\n"))
        .collect();
    assert_eq!(
        current.lines().count() - narrow.lines().count(),
        2,
        "both arms lose the column"
    );
    for stopped_after_drop in [false, true] {
        let (backend, handle) = open(&path).await;
        reconcile_named_view(&handle, "block_with_path", &narrow)
            .await
            .expect("plant the narrow block_with_path");
        if stopped_after_drop {
            handle
                .execute_ddl("DROP VIEW block_with_path")
                .await
                .expect("stop after the drop");
        }
        handle.shutdown().await.expect("shutdown narrow boot");
        drop(backend);

        let (_, views, rows) = boot(&path, &ddl).await;
        assert_eq!(
            views, cold_views,
            "stopped after the drop: {stopped_after_drop}"
        );
        assert_eq!(
            rows,
            expected_paths(),
            "stopped after the drop: {stopped_after_drop}"
        );
    }
}
