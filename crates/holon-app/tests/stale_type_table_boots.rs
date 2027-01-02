//! A stored `<type>_raw` table whose shape differs from the type's declaration
//! does not stop the boot.
//!
//! A column the declaration added (nullable, or with a default) is added to the
//! stored table, the rows survive, and an info condition says so. Any other
//! difference refuses only that type: the rest of Holon works, a condition
//! names the type, the table, the difference and the row count, the table is
//! quarantined so no read path finds it, writes to the type fail naming that
//! condition, and the condition's remedy builds the table again from the
//! document. No entry is deleted.
//!
//! @pbt kind harness
//! @pbt covers stale-type-table-boots — a stored type table that drifted from
//! its declaration is adapted (added column) or refused alone (anything else),
//! disclosed on the condition bus, with a remedy that keeps every entry
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone never changes a
//! type declaration between boots

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use holon::api::BackendEngine;
use holon::api::HolonService;
use holon_api::EntityName;
use holon_api::OpOrigin;
use holon_api::QueryEngine;
use holon_api::QueryLanguage;
use holon_api::StorageEntity;
use holon_api::Value;
use holon_conditions::Condition;
use holon_conditions::ConditionBus;
use holon_frontend::FrontendSession;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;

const FIRST_DB: &str = "first.db";
const LATER_DB: &str = "later.db";

struct Booted {
    engine: Arc<BackendEngine>,
    injector: fluxdi::Injector,
    bus: Arc<ConditionBus>,
    _session: Arc<FrontendSession>,
}

async fn boot(dir: &Path, db_file: &str) -> Booted {
    let config = HolonConfig {
        db_path: Some(dir.join(db_file)),
        vault: VaultConfig {
            root: Some(dir.to_path_buf()),
        },
        ..Default::default()
    };
    let bus = Arc::new(ConditionBus::new());
    let (session, engine, injector) = crate::isolated_boot::new_from_config_with_di(
        config,
        SessionConfig::new(
            holon_api::UiInfo::permissive(),
            std::sync::Arc::new(holon_api::SystemClock),
        ),
        dir.to_path_buf(),
        HashSet::new(),
        bus.clone(),
        |injector| {
            holon::testing::database_stuck_guard::report_database_stuck_in(injector);
            Ok(())
        },
        |injector| injector.clone(),
    )
    .await
    .expect("the shared wiring must boot a session");
    Booted {
        engine,
        injector,
        bus,
        _session: session,
    }
}

fn params(pairs: &[(&str, Value)]) -> StorageEntity {
    pairs
        .iter()
        .map(|(k, v)| ((*k).into(), v.clone()))
        .collect()
}

async fn op(booted: &Booted, entity: &str, op: &str, p: StorageEntity) -> anyhow::Result<()> {
    booted
        .engine
        .execute_operation(&EntityName::new(entity), op, p, OpOrigin::User)
        .await
        .map(|_| ())
        .map_err(|e| anyhow::anyhow!("{entity}.{op}: {e}"))
}

async fn stock(booted: &Booted, id: &str, extra: &[(&str, Value)]) -> anyhow::Result<()> {
    let mut fields = vec![
        ("id", Value::String(id.into())),
        ("name", Value::String(format!("{id} name"))),
        ("quantity", Value::Float(1.0)),
    ];
    fields.extend(extra.iter().cloned());
    op(booted, "pantry_item", "create", params(&fields)).await
}

async fn sql(booted: &Booted, sql: &str) -> Vec<StorageEntity> {
    booted
        .engine
        .db_handle()
        .query(sql, HashMap::new())
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
}

/// Waits until the Loro projection has written every Loro change to Turso:
/// a typed write lands in Loro, its table row only after the projection.
async fn settled(booted: &Booted) {
    let projection = booted
        .injector
        .resolve::<holon_loro::loro_sync_controller::LoroProjection>();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    while !projection.is_settled().await.expect("the settle predicate") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the Loro projection did not settle within 20 s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

async fn engine_read(booted: &Booted, prql: &str) -> anyhow::Result<Vec<StorageEntity>> {
    let compiled = booted
        .engine
        .compile_to_sql(prql, QueryLanguage::HolonPrql)?;
    booted
        .engine
        .execute_query(compiled, HashMap::new(), None)
        .await
}

fn conditions(bus: &ConditionBus) -> Vec<Condition> {
    bus.subscribe().current
}

fn described(conditions: &[Condition]) -> Vec<String> {
    conditions
        .iter()
        .map(|c| {
            let detail = c.reason.detail(&c.subject);
            format!(
                "[{}] {} {} | {}",
                c.condition_key().kind,
                c.subject,
                detail.headline,
                detail.body.join(" | ")
            )
        })
        .collect()
}

/// Boot a fresh session, stock two pantry items and one person, shut down,
/// and hand back a copy of its database that `reshape` changed the way an
/// older binary would have left it.
async fn seed_then_reshape(dir: &Path, reshape: impl FnOnce(&Arc<turso_core::Connection>)) {
    {
        let first = boot(dir, FIRST_DB).await;
        let schema_conditions: Vec<String> = described(&conditions(&first.bus))
            .into_iter()
            .filter(|c| {
                [
                    "[type-table-refused]",
                    "[table-columns-added]",
                    "[table-rebuilt]",
                    "[table-reshaped]",
                    "[schema-module-failed]",
                ]
                .iter()
                .any(|kind| c.starts_with(kind))
            })
            .collect();
        assert!(
            schema_conditions.is_empty(),
            "a fresh database matches every declaration: {schema_conditions:#?}"
        );
        stock(&first, "pantry-item:flour", &[])
            .await
            .expect("stock flour");
        stock(&first, "pantry-item:salt", &[])
            .await
            .expect("stock salt");
        first
            .engine
            .db_handle()
            .execute(
                "INSERT INTO person_raw (id, email, role) VALUES ('person:ada', 'ada@x.y', NULL)",
                vec![],
            )
            .await
            .expect("a person row");
        holon_app::shutdown_session(&first.injector)
            .await
            .expect("shut the first session down");
    }
    for suffix in ["", "-wal"] {
        let from = dir.join(format!("{FIRST_DB}{suffix}"));
        if from.exists() {
            std::fs::copy(&from, dir.join(format!("{LATER_DB}{suffix}")))
                .expect("copy the first session's database");
        }
    }
    let db = holon::storage::turso::TursoBackend::open_database(dir.join(LATER_DB))
        .expect("open between the sessions");
    let conn = db.connect(turso_core::ConnectOpts::new()).expect("connect");
    reshape(&conn);
}

fn exec(conn: &Arc<turso_core::Connection>, sql: &str) {
    conn.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// Every view whose definition mentions `pantry_item`, with its SQL, in
/// creation order.
fn pantry_views(conn: &Arc<turso_core::Connection>) -> Vec<(String, String)> {
    let mut stmt = conn
        .prepare(
            "SELECT name, sql FROM sqlite_schema WHERE type = 'view' AND sql LIKE \
             '%pantry_item%' ORDER BY rowid",
        )
        .expect("prepare");
    stmt.run_collect_rows()
        .expect("list views")
        .into_iter()
        .map(|row| match row.as_slice() {
            [turso_core::Value::Text(name), turso_core::Value::Text(sql)] => {
                (name.as_str().to_string(), sql.as_str().to_string())
            }
            other => panic!("view row {other:?}"),
        })
        .collect()
}

/// Replace `pantry_item_raw` by a table of `columns` holding the same rows,
/// with the views over it dropped first.
fn rebuild_pantry_raw(conn: &Arc<turso_core::Connection>, columns: &str, copied: &str) {
    for (name, _) in pantry_views(conn).into_iter().rev() {
        exec(conn, &format!("DROP VIEW {name}"));
    }
    exec(conn, &format!("CREATE TABLE pantry_old ({columns})"));
    exec(
        conn,
        &format!("INSERT INTO pantry_old ({copied}) SELECT {copied} FROM pantry_item_raw"),
    );
    exec(conn, "DROP TABLE pantry_item_raw");
    exec(conn, &format!("CREATE TABLE pantry_item_raw ({columns})"));
    exec(
        conn,
        &format!("INSERT INTO pantry_item_raw ({copied}) SELECT {copied} FROM pantry_old"),
    );
    exec(conn, "DROP TABLE pantry_old");
}

const QUARANTINED: &str = "pantry_item_raw__quarantined";

/// Every stored row of `table`, each rendered with `quote()` and the storage
/// class of `quantity`, so equal output means byte-equal rows.
fn snapshot_sql(table: &str) -> String {
    format!(
        "SELECT quote(id) || ',' || quote(name) || ',' || quote(quantity) || ',' || \
         typeof(quantity) || ',' || quote(unit) || ',' || quote(opened_at) || ',' || \
         quote(best_before) || ',' || quote(properties) || ',' || quote(property_kinds) || \
         ',' || quote(product_id) AS r FROM {table} ORDER BY id"
    )
}

fn snapshot_of(conn: &Arc<turso_core::Connection>, table: &str) -> Vec<String> {
    let mut stmt = conn.prepare(snapshot_sql(table)).expect("prepare snapshot");
    stmt.run_collect_rows()
        .expect("snapshot rows")
        .into_iter()
        .map(|row| match row.as_slice() {
            [turso_core::Value::Text(r)] => r.as_str().to_string(),
            other => panic!("snapshot row {other:?}"),
        })
        .collect()
}

async fn stored_snapshot(booted: &Booted, table: &str) -> Vec<String> {
    sql(booted, &snapshot_sql(table))
        .await
        .iter()
        .map(|row| match row.get("r") {
            Some(Value::String(r)) => r.clone(),
            other => panic!("snapshot row {other:?}"),
        })
        .collect()
}

async fn tables_named(booted: &Booted, name: &str) -> usize {
    sql(
        booted,
        &format!("SELECT name FROM sqlite_schema WHERE type = 'table' AND name = '{name}'"),
    )
    .await
    .len()
}

const KEPT: &str = "id, name, quantity, unit, opened_at, best_before, properties, property_kinds";

#[tokio::test(flavor = "multi_thread")]
async fn a_declared_nullable_column_is_added_and_the_rows_survive() {
    let dir = tempfile::tempdir().expect("tempdir");
    seed_then_reshape(dir.path(), |conn| {
        rebuild_pantry_raw(
            conn,
            "\"id\" TEXT PRIMARY KEY NOT NULL, \"name\" TEXT NOT NULL, \"quantity\" REAL NOT \
             NULL, \"unit\" TEXT, \"opened_at\" TEXT, \"best_before\" TEXT, \"properties\" \
             TEXT, \"property_kinds\" TEXT",
            KEPT,
        );
        exec(
            conn,
            &format!("CREATE MATERIALIZED VIEW pantry_item AS SELECT {KEPT} FROM pantry_item_raw"),
        );
    })
    .await;

    let later = boot(dir.path(), LATER_DB).await;

    let rows = sql(&later, "SELECT id, product_id FROM pantry_item ORDER BY id").await;
    let read: Vec<(Option<&Value>, Option<&Value>)> = rows
        .iter()
        .map(|r| (r.get("id"), r.get("product_id")))
        .collect();
    assert_eq!(
        read,
        vec![
            (
                Some(&Value::String("pantry-item:flour".into())),
                Some(&Value::Null)
            ),
            (
                Some(&Value::String("pantry-item:salt".into())),
                Some(&Value::Null)
            ),
        ],
        "both stored rows must survive and read the added column as NULL"
    );

    stock(
        &later,
        "pantry-item:sugar",
        &[("product_id", Value::String("ean:123".into()))],
    )
    .await
    .expect("a write naming the added column must succeed");
    settled(&later).await;
    let sugar = sql(
        &later,
        "SELECT product_id FROM pantry_item WHERE id = 'pantry-item:sugar'",
    )
    .await;
    assert_eq!(
        sugar.first().and_then(|r| r.get("product_id")),
        Some(&Value::String("ean:123".into())),
        "the added column must round-trip through the matview"
    );

    let current = conditions(&later.bus);
    let shown = described(&current);
    let added = current
        .iter()
        .find(|c| c.condition_key().kind == "table-columns-added" && c.subject == "pantry_item")
        .unwrap_or_else(|| panic!("no info condition names the added column: {shown:#?}"));
    let text = described(std::slice::from_ref(added)).join("");
    assert!(
        text.contains("product_id") && text.contains("pantry_item_raw") && text.contains('2'),
        "the condition must name the column, the table and the row count: {text}"
    );
    assert!(
        !current
            .iter()
            .any(|c| c.condition_key().kind == "type-table-refused"),
        "an added nullable column refuses nothing: {shown:#?}"
    );
}

/// Seed a database whose `pantry_item_raw.quantity` is stored as TEXT while
/// the declaration says REAL, with the views over it restored, and return its
/// rows as [`snapshot_sql`] renders them.
async fn seed_refused_pantry(dir: &Path) -> Vec<String> {
    let all = format!("{KEPT}, product_id");
    let mut rows = Vec::new();
    seed_then_reshape(dir, |conn| {
        let views = pantry_views(conn);
        rebuild_pantry_raw(
            conn,
            "\"id\" TEXT PRIMARY KEY NOT NULL, \"name\" TEXT NOT NULL, \"quantity\" TEXT NOT \
             NULL, \"unit\" TEXT, \"opened_at\" TEXT, \"best_before\" TEXT, \"properties\" \
             TEXT, \"property_kinds\" TEXT, \"product_id\" TEXT",
            &all,
        );
        for (_, view_sql) in views {
            exec(conn, &view_sql);
        }
        rows = snapshot_of(conn, "pantry_item_raw");
    })
    .await;
    assert_eq!(rows.len(), 2, "the seed stores two pantry rows: {rows:#?}");
    rows
}

/// Refuses `pantry_item_raw` once more, as after the first seed.
fn refuse_again(dir: &Path) {
    let db = holon::storage::turso::TursoBackend::open_database(dir.join(LATER_DB))
        .expect("open between the sessions");
    let conn = db.connect(turso_core::ConnectOpts::new()).expect("connect");
    let views = pantry_views(&conn);
    rebuild_pantry_raw(
        &conn,
        "\"id\" TEXT PRIMARY KEY NOT NULL, \"name\" TEXT NOT NULL, \"quantity\" TEXT NOT \
         NULL, \"unit\" TEXT, \"opened_at\" TEXT, \"best_before\" TEXT, \"properties\" \
         TEXT, \"property_kinds\" TEXT, \"product_id\" TEXT",
        &format!("{KEPT}, product_id"),
    );
    for (_, view_sql) in views {
        exec(&conn, &view_sql);
    }
}

fn assert_refusal_disclosed(booted: &Booted) {
    let current = conditions(&booted.bus);
    let shown = described(&current);
    let refused = current
        .iter()
        .find(|c| c.condition_key().kind == "type-table-refused" && c.subject == "pantry_item")
        .unwrap_or_else(|| panic!("the drifted type is not disclosed: {shown:#?}"));
    let text = described(std::slice::from_ref(refused)).join("");
    for needle in ["pantry_item_raw", "quantity", "REAL", "TEXT", "2 rows"] {
        assert!(
            text.contains(needle),
            "the refusal must name the table, the difference and the row count (missing \
             {needle:?}): {text}"
        );
    }
}

/// No read path serves a row of the refused table, whatever SQL names it.
async fn assert_no_read_serves_the_refused_rows(booted: &Booted) {
    let mut served = Vec::new();

    let bypass = "SELECT CAST((SELECT quantity FROM pantry_item_raw WHERE id = \
                  'pantry-item:flour') AS TEXT) AS leaked";
    if let Ok(rows) = booted
        .engine
        .execute_query(bypass.to_string(), HashMap::new(), None)
        .await
    {
        served.push(format!("execute_query, CAST subquery: {rows:?}"));
    }

    if let Ok(result) = HolonService::new(booted.engine.clone())
        .execute_raw_sql("SELECT id, quantity FROM pantry_item_raw", HashMap::new())
        .await
    {
        served.push(format!("MCP execute_raw_sql: {:?}", result.rows));
    }

    if booted
        .engine
        .subscribe_sql("SELECT id, quantity FROM pantry_item_raw")
        .await
        .is_ok()
    {
        served.push("subscribe_sql opened a subscription".to_string());
    }

    let found = booted
        .engine
        .quick_open_search("flour")
        .await
        .expect("search keeps working while a type is refused");
    let hits = format!("{found:?}");
    if hits.contains("pantry-item:flour") {
        served.push(format!("quick-open search: {hits}"));
    }

    assert!(
        served.is_empty(),
        "read paths served the refused table: {served:#?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_column_type_refuses_only_that_type_until_the_table_is_built_again() {
    let dir = tempfile::tempdir().expect("tempdir");
    let stored = seed_refused_pantry(dir.path()).await;

    let later = boot(dir.path(), LATER_DB).await;
    assert_refusal_disclosed(&later);

    let person_sql = later
        .engine
        .compile_to_sql("from person", QueryLanguage::HolonPrql)
        .expect("compile from person");
    let people = later
        .engine
        .execute_query(person_sql, HashMap::new(), None)
        .await
        .expect("the rest of Holon must keep working");
    assert_eq!(people.len(), 1, "the person row must still be there");

    let write = stock(&later, "pantry-item:sugar", &[]).await;
    let error = write
        .expect_err("a write to the refused type must fail")
        .to_string();
    assert!(
        error.contains("pantry_item") && error.contains("type-table-refused"),
        "the write error must name the type and the condition: {error}"
    );

    let read = engine_read(&later, "from pantry_item").await;
    let error = read
        .expect_err("a read of the refused type must fail, not serve the undeclared shape")
        .to_string();
    assert!(
        error.contains("pantry_item") && error.contains("type-table-refused"),
        "the read error must name the type and the condition: {error}"
    );
    assert!(
        sql(
            &later,
            "SELECT name FROM sqlite_schema WHERE type = 'view' AND name = 'pantry_item'"
        )
        .await
        .is_empty(),
        "no stored view keeps serving the refused table"
    );
    assert_no_read_serves_the_refused_rows(&later).await;

    assert_eq!(
        stored_snapshot(&later, QUARANTINED).await,
        stored,
        "the refused rows are kept byte-equal in the quarantine table"
    );

    op(
        &later,
        "type_table",
        "rebuild_refused_table",
        params(&[("type", Value::String("pantry_item".into()))]),
    )
    .await
    .expect("the remedy must run");

    assert!(
        !conditions(&later.bus)
            .iter()
            .any(|c| c.condition_key().kind == "type-table-refused"),
        "the remedy must clear the condition"
    );
    assert_eq!(
        tables_named(&later, QUARANTINED).await,
        1,
        "the old table stays, because it has rows"
    );
    assert_eq!(
        pantry_ids(&later).await,
        ["pantry-item:flour", "pantry-item:salt"],
        "the type is served from a table built from the entries"
    );
    stock(
        &later,
        "pantry-item:sugar",
        &[("unit", Value::String("g".into()))],
    )
    .await
    .expect("after the remedy the type must be writable");
    settled(&later).await;
    let sugar = engine_read(&later, "from pantry_item")
        .await
        .expect("after the remedy the type reads again");
    let sugar: Vec<_> = (sugar.iter())
        .filter(|r| r.get("id") == Some(&Value::String("pantry-item:sugar".into())))
        .collect();
    assert_eq!(
        sugar.first().and_then(|r| r.get("quantity")),
        Some(&Value::Float(1.0)),
        "the recreated table must have the declared shape: {sugar:?}"
    );
    op(
        &later,
        "pantry_item",
        "consume",
        params(&[
            ("id", Value::String("pantry-item:sugar".into())),
            ("quantity", Value::Float(0.25)),
            ("unit", Value::String("g".into())),
        ]),
    )
    .await
    .expect("the operations the type adds beside create come back with it");
    settled(&later).await;
    let consumed = sql(
        &later,
        "SELECT quantity FROM pantry_item WHERE id = 'pantry-item:sugar'",
    )
    .await;
    assert_eq!(
        consumed.first().and_then(|r| r.get("quantity")),
        Some(&Value::Float(0.75)),
        "consume ran against the recreated table: {consumed:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_type_stays_quarantined_across_boots_until_the_remedy() {
    let dir = tempfile::tempdir().expect("tempdir");
    let stored = seed_refused_pantry(dir.path()).await;

    let first = boot(dir.path(), LATER_DB).await;
    assert_refusal_disclosed(&first);
    holon_app::shutdown_session(&first.injector)
        .await
        .expect("shut the first refusing session down");
    drop(first);

    let second = boot(dir.path(), LATER_DB).await;
    assert_refusal_disclosed(&second);
    assert_no_read_serves_the_refused_rows(&second).await;
    assert_eq!(
        tables_named(&second, "pantry_item_raw").await,
        0,
        "a second boot must not serve the refused type from a new empty table"
    );
    assert_eq!(
        stored_snapshot(&second, QUARANTINED).await,
        stored,
        "a second boot keeps the quarantined rows byte-equal, once"
    );

    op(
        &second,
        "type_table",
        "rebuild_refused_table",
        params(&[("type", Value::String("pantry_item".into()))]),
    )
    .await
    .expect("the remedy must run on a quarantined table");
    assert_eq!(
        stored_snapshot(&second, QUARANTINED).await,
        stored,
        "the remedy keeps the old table, which has rows"
    );
    stock(&second, "pantry-item:sugar", &[])
        .await
        .expect("after the remedy the type must be writable");
    holon_app::shutdown_session(&second.injector)
        .await
        .expect("shut the remedied session down");
    drop(second);

    let third = boot(dir.path(), LATER_DB).await;
    let shown = described(&conditions(&third.bus));
    assert!(
        !shown
            .iter()
            .any(|c| c.starts_with("[type-table-refused]")
                || c.starts_with("[schema-module-failed]")),
        "a boot after the remedy refuses nothing: {shown:#?}"
    );
    assert_eq!(
        pantry_ids(&third).await,
        ["pantry-item:flour", "pantry-item:salt", "pantry-item:sugar"],
        "the entries from before the refusal and the one after the remedy"
    );
}

/// The ids that the served type shows, in order.
async fn pantry_ids(booted: &Booted) -> Vec<String> {
    let rows = engine_read(booted, "from pantry_item")
        .await
        .expect("the type is served");
    let mut ids: Vec<String> = (rows.iter())
        .map(|row| match row.get("id") {
            Some(Value::String(id)) => id.clone(),
            other => panic!("id {other:?}"),
        })
        .collect();
    ids.sort();
    ids
}

/// Waits until the served type shows exactly `wanted`: a read right after a
/// write or the remedy can come before the view has the rows.
async fn comes_to_show_ids(booted: &Booted, wanted: &[String], at: &str) {
    let began = tokio::time::Instant::now();
    let deadline = began + std::time::Duration::from_secs(20);
    loop {
        let shown = pantry_ids(booted).await;
        if shown == wanted {
            let line = format!("SHOWN_AFTER_MS {} {at}\n", began.elapsed().as_millis());
            eprint!("{line}");
            if let Ok(path) = std::env::var("SHOWN_AFTER_LOG") {
                use std::io::Write;
                let mut log = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path);
                let log = log.as_mut().unwrap_or_else(|e| panic!("{path}: {e}"));
                log.write_all(line.as_bytes())
                    .unwrap_or_else(|e| panic!("{path}: {e}"));
            }
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{at}: shows {shown:?}, not {wanted:?} within 20 s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// An entry beside the two of the seed.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Entry {
    /// Another device adds it while the type is refused.
    Fits,
    /// The same, without the name that the type demands.
    DoesNotFit,
    /// Only the refused table has it, not the document.
    OnlyInTheTable,
}

/// What happens around the remedy, beside the entries.
#[derive(Debug, Clone, Copy, Default)]
struct Around {
    /// The document is from after the table: it has no pantry entry.
    document_after: bool,
    /// The old table has flour with another name than the document.
    other_value: bool,
    /// The remedy dies after it built the new table; the next start runs it.
    dies: bool,
    /// The built table is refused once more, and the remedy runs again.
    twice: bool,
}

const OTHER_VALUE: &str = "a value only the old table has";
const CAN_DIE: bool = cfg!(all(unix, feature = "crash-injection"));
const REMEDY_DIR: &str = "HOLON_TEST_REMEDY_THAT_DIES";

/// Not a check of its own: a session that runs the remedy and dies in it.
#[cfg(all(unix, feature = "crash-injection"))]
#[test]
fn a_remedy_that_dies() {
    let Ok(dir) = std::env::var(REMEDY_DIR) else {
        return;
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let booted = boot(Path::new(&dir), LATER_DB).await;
        settled(&booted).await;
        holon_filesystem::crash_injection::die_after(0);
        let ran = op(
            &booted,
            "type_table",
            "rebuild_refused_table",
            params(&[("type", Value::String("pantry_item".into()))]),
        )
        .await;
        panic!("the remedy did not die: {ran:?}");
    });
}

fn remedy_that_dies(dir: &Path) {
    use std::os::unix::process::ExitStatusExt;
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "stale_type_table_boots::a_remedy_that_dies",
            "--nocapture",
        ])
        .env(REMEDY_DIR, dir)
        .output()
        .expect("a process");
    assert_eq!(
        out.status.signal(),
        Some(6),
        "{:?}\n{}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The old tables, each with its rows as `id=name`.
async fn kept_tables(booted: &Booted) -> Vec<(String, Vec<String>)> {
    let mut kept = Vec::new();
    for table in quarantine_tables(booted).await {
        let rows = sql(
            booted,
            &format!("SELECT id, name FROM \"{table}\" ORDER BY id"),
        )
        .await;
        let rows = (rows.iter())
            .map(|row| format!("{:?}={:?}", row.get("id"), row.get("name")))
            .collect();
        kept.push((table, rows));
    }
    kept
}

/// How often the notices name `table` as kept.
fn times_named(notices: &[String], table: &str) -> usize {
    notices
        .join("")
        .matches(&format!("table {table} stays"))
        .count()
}

/// While the type is refused, a person adds a person; then the remedy runs, and
/// Holon starts twice more.
async fn check_remedy(entries: &[Entry], around: Around) {
    let dir = tempfile::tempdir().expect("tempdir");
    seed_refused_pantry(dir.path()).await;
    let ids_of = |kind: Entry| -> Vec<String> {
        (entries.iter().enumerate())
            .filter(|(_, entry)| **entry == kind)
            .map(|(n, _)| format!("pantry-item:drawn-{n}"))
            .collect()
    };
    let only_in_table = ids_of(Entry::OnlyInTheTable);
    let mut inserts: Vec<String> = (only_in_table.iter())
        .map(|id| {
            format!("INSERT INTO pantry_item_raw (id, name, quantity) VALUES ('{id}', 'n', '1')")
        })
        .collect();
    if around.other_value {
        inserts.push(format!(
            "UPDATE pantry_item_raw SET name = '{OTHER_VALUE}' WHERE id = 'pantry-item:flour'"
        ));
    }
    if around.document_after {
        std::fs::remove_dir_all(dir.path().join(".loro")).expect("the document goes");
    }
    between_sessions(
        dir.path(),
        &inserts.iter().map(String::as_str).collect::<Vec<_>>(),
    );

    let before = {
        let first = boot(dir.path(), LATER_DB).await;
        let kept = kept_tables(&first).await;
        let failed = format!("{:?}", first._session.boot_report().failed());
        if around.document_after {
            assert_eq!(failed, "[]", "no entry in the document waits for the table");
        } else {
            assert!(failed.contains("'pantry-item' has no table"), "{failed}");
        }
        holon_app::shutdown_session(&first.injector)
            .await
            .expect("a stop");
        kept
    };
    let refusing = boot(dir.path(), LATER_DB).await;
    let refused = |booted: &Booted| -> Vec<String> {
        (described(&conditions(&booted.bus)).into_iter())
            .filter(|c| c.starts_with("[type-table-refused]"))
            .collect()
    };
    let words = refused(&refusing).join("");
    let doc = (refusing.injector)
        .try_resolve::<holon_loro::LoroDocumentStore>()
        .expect("a LoroDocumentStore")
        .get_doc(holon_loro::DocScope::Global)
        .await
        .expect("the Global doc");
    doc.with_write(holon_loro::WriteOrigin::BlockOps, |txn| {
        let root =
            holon_loro::loro_entity_operations::entity_root_name(&EntityName::new("pantry_item"));
        let store = txn.get_map(root.as_str());
        for (n, entry) in entries.iter().enumerate() {
            if *entry == Entry::OnlyInTheTable {
                continue;
            }
            let row = store.ensure_mergeable_map(&format!("drawn-{n}"))?;
            row.insert("quantity", 1.0)?;
            if *entry == Entry::Fits {
                row.insert("name", "of another device")?;
            }
        }
        Ok(())
    })
    .expect("the entries of another device");
    let person = [
        ("id", Value::String("person:bo".into())),
        ("email", Value::String("bo@x.y".into())),
    ];
    op(&refusing, "person", "create", params(&person))
        .await
        .expect("a person");
    for wait in 0.. {
        let bo = sql(&refusing, "SELECT id FROM person WHERE id = 'person:bo'").await;
        if bo.len() == 1 {
            break;
        }
        assert!(wait < 100, "a refused type holds no other entry back");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    settled(&refusing).await;

    let refusing = if around.dies {
        holon_app::shutdown_session(&refusing.injector)
            .await
            .expect("a stop");
        drop(refusing);
        remedy_that_dies(dir.path());
        let next = boot(dir.path(), LATER_DB).await;
        assert!(!refused(&next).is_empty(), "the remedy is offered again");
        let kept = kept_tables(&next).await;
        for table in &before {
            assert!(kept.contains(table), "{table:?} after the death: {kept:#?}");
        }
        next
    } else {
        refusing
    };
    op(
        &refusing,
        "type_table",
        "rebuild_refused_table",
        params(&[("type", Value::String("pantry_item".into()))]),
    )
    .await
    .expect("the remedy runs");
    let mut wanted = ids_of(Entry::Fits);
    if !around.document_after {
        wanted.extend(["pantry-item:flour", "pantry-item:salt"].map(String::from));
    }
    wanted.sort();
    let notices: Vec<String> = (described(&conditions(&refusing.bus)).into_iter())
        .filter(|c| c.contains("type pantry_item"))
        .collect();
    comes_to_show_ids(
        &refusing,
        &wanted,
        &format!("after the remedy {notices:#?}"),
    )
    .await;
    let unfit = ids_of(Entry::DoesNotFit);
    for id in &unfit {
        let named = notices.join("").matches(&format!("'{id}'")).count();
        assert_eq!(named, 1, "the notice names {id} once: {notices:#?}");
    }
    let kept = kept_tables(&refusing).await;
    for table in &before {
        assert!(
            kept.contains(table),
            "an old table with rows stays: {kept:#?}"
        );
    }
    for (table, _) in &kept {
        assert_eq!(times_named(&notices, table), 1, "{table}: {notices:#?}");
    }
    if around.other_value {
        let flour = format!("SELECT name FROM {QUARANTINED} WHERE id = 'pantry-item:flour'");
        let held = sql(&refusing, &flour).await;
        assert_eq!(held.len(), 1, "{held:?}");
        assert_eq!(
            held[0].get("name"),
            Some(&Value::String(OTHER_VALUE.into()))
        );
    }
    let list = only_in_table.join("', '");
    let only = format!("SELECT id FROM {QUARANTINED} WHERE id IN ('{list}')");
    assert_eq!(sql(&refusing, &only).await.len(), only_in_table.len());
    assert_eq!(refused(&refusing), Vec::<String>::new());
    holon_app::shutdown_session(&refusing.injector)
        .await
        .expect("a stop");
    drop(refusing);

    for start in ["the first start after", "the second start after"] {
        let booted = boot(dir.path(), LATER_DB).await;
        assert_eq!(refused(&booted), Vec::<String>::new(), "{start}");
        comes_to_show_ids(&booted, &wanted, start).await;
        let failed = format!("{:?}", booted._session.boot_report().failed());
        for id in &unfit {
            let named = failed.matches(id.as_str()).count();
            assert_eq!(named, 1, "{start} names {id}, which stays stored: {failed}");
        }
        assert_eq!(failed == "[]", unfit.is_empty(), "{start}: {failed}");
        assert_eq!(kept_tables(&booted).await, kept, "{start}");
        let notices = described(&conditions(&booted.bus));
        for (table, _) in &kept {
            assert_eq!(times_named(&notices, table), 0, "{start}: {notices:#?}");
        }
        holon_app::shutdown_session(&booted.injector)
            .await
            .expect("a stop");
    }
    if around.twice {
        refuse_again(dir.path());
        let again = boot(dir.path(), LATER_DB).await;
        assert!(
            !refused(&again).is_empty(),
            "the built table is refused again"
        );
        op(
            &again,
            "type_table",
            "rebuild_refused_table",
            params(&[("type", Value::String("pantry_item".into()))]),
        )
        .await
        .expect("the remedy runs a second time");
        let second = kept_tables(&again).await;
        for table in &kept {
            assert!(
                second.contains(table),
                "the first old table stays: {second:#?}"
            );
        }
        let new: Vec<&String> = (second.iter())
            .map(|(table, _)| table)
            .filter(|table| kept.iter().all(|(first, _)| first != *table))
            .collect();
        assert_eq!(
            new.len(),
            usize::from(!wanted.is_empty()),
            "a second old table with a row stays under its own name: {second:#?}"
        );
        let notices: Vec<String> = (described(&conditions(&again.bus)).into_iter())
            .filter(|c| c.contains("type pantry_item"))
            .collect();
        for (table, _) in &second {
            let wanted = usize::from(Some(&table) == new.first());
            assert_eq!(
                times_named(&notices, table),
                wanted,
                "{table}: {notices:#?}"
            );
        }
        comes_to_show_ids(&again, &wanted, "after the second remedy").await;
        holon_app::shutdown_session(&again.injector)
            .await
            .expect("a stop");
    }
    assert!(
        words.contains("The table is built again from your entries. No entry is deleted."),
        "{words}"
    );
}

#[test]
fn the_remedy_loses_and_hides_no_entry() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(check_remedy(
        &[Entry::Fits, Entry::DoesNotFit, Entry::OnlyInTheTable],
        Around::default(),
    ));
    let fixed = [
        Around {
            other_value: true,
            ..Around::default()
        },
        Around {
            twice: true,
            ..Around::default()
        },
        Around {
            dies: CAN_DIE,
            ..Around::default()
        },
        Around {
            document_after: true,
            ..Around::default()
        },
    ];
    for around in fixed {
        runtime.block_on(check_remedy(&[Entry::Fits], around));
    }
    // The second old table is empty.
    let empty = Around {
        document_after: true,
        twice: true,
        ..Around::default()
    };
    runtime.block_on(check_remedy(&[], empty));
    let config = proptest::test_runner::Config {
        failure_persistence: None,
        max_shrink_iters: 8,
        ..proptest::test_runner::Config::with_cases(6)
    };
    let kinds = vec![Entry::Fits, Entry::DoesNotFit, Entry::OnlyInTheTable];
    let entries = proptest::collection::vec(proptest::sample::select(kinds), 0..5);
    let around = proptest::strategy::Strategy::prop_map(
        proptest::array::uniform4(proptest::arbitrary::any::<bool>()),
        |[document_after, other_value, dies, twice]| Around {
            document_after,
            other_value,
            dies: dies && CAN_DIE,
            twice,
        },
    );
    let result = proptest::test_runner::TestRunner::new(config).run(
        &(entries, around),
        |(entries, around)| {
            runtime.block_on(check_remedy(&entries, around));
            Ok(())
        },
    );
    if let Err(red) = result {
        panic!("{red}");
    }
}

/// Run `statements` on the database between two sessions.
fn between_sessions(dir: &Path, statements: &[&str]) {
    let db = holon::storage::turso::TursoBackend::open_database(dir.join(LATER_DB))
        .expect("open between the sessions");
    let conn = db.connect(turso_core::ConnectOpts::new()).expect("connect");
    for statement in statements {
        exec(&conn, statement);
    }
}

/// The stored tables whose name starts with [`QUARANTINED`].
async fn quarantine_tables(booted: &Booted) -> Vec<String> {
    sql(
        booted,
        &format!(
            "SELECT name FROM sqlite_schema WHERE type = 'table' AND substr(name, 1, {}) = \
             '{QUARANTINED}' ORDER BY name",
            QUARANTINED.len()
        ),
    )
    .await
    .iter()
    .map(|row| match row.get("name") {
        Some(Value::String(name)) => name.clone(),
        other => panic!("table name {other:?}"),
    })
    .collect()
}

/// The pantry_item refusal names every table in `held` and none in `foreign`,
/// and nothing claims it failed in some other way.
async fn assert_held_disclosed(booted: &Booted, held: &[&str], foreign: &[&str]) {
    let current = conditions(&booted.bus);
    let shown = described(&current);
    assert!(
        !shown
            .iter()
            .any(|c| c.starts_with("[schema-module-failed]") && c.contains("pantry_item")),
        "a held type is disclosed as refused, not as a failed setup: {shown:#?}"
    );
    let refused = current
        .iter()
        .find(|c| c.condition_key().kind == "type-table-refused" && c.subject == "pantry_item")
        .unwrap_or_else(|| panic!("the held type is not disclosed: {shown:#?}"));
    let text = described(std::slice::from_ref(refused)).join("");
    for table in held {
        assert!(
            text.contains(&format!("{table} (")),
            "the refusal must name {table}, which holds rows it keeps unread: {text}"
        );
    }
    for table in foreign {
        assert!(
            !text.contains(&format!("{table} (")) && !text.contains(&format!("{table},")),
            "the refusal must not claim {table}, which Holon never quarantined: {text}"
        );
    }
}

/// Run the pantry_item remedy and write to the type; every table in
/// `foreign` must keep its rows.
async fn run_remedy_then_write(booted: &Booted, foreign: &[&str]) {
    let mut kept = Vec::new();
    for table in foreign {
        kept.push(sql(booted, &format!("SELECT * FROM {table}")).await);
    }
    let mut with_rows = Vec::new();
    for table in quarantine_tables(booted).await {
        if !sql(booted, &format!("SELECT 1 AS one FROM \"{table}\" LIMIT 1"))
            .await
            .is_empty()
        {
            with_rows.push(table);
        }
    }
    op(
        booted,
        "type_table",
        "rebuild_refused_table",
        params(&[("type", Value::String("pantry_item".into()))]),
    )
    .await
    .expect("the remedy must run");
    assert!(
        !conditions(&booted.bus)
            .iter()
            .any(|c| c.condition_key().kind == "type-table-refused"),
        "the remedy must clear the condition"
    );
    assert_eq!(
        quarantine_tables(booted).await,
        with_rows,
        "every old table with a row stays, and only an empty one goes"
    );
    for (table, rows) in foreign.iter().zip(kept) {
        assert_eq!(
            sql(booted, &format!("SELECT * FROM {table}")).await,
            rows,
            "the remedy must leave {table}, which Holon never quarantined, untouched"
        );
    }
    stock(booted, "pantry-item:sugar", &[])
        .await
        .expect("after the remedy the type must be writable");
    settled(booted).await;
    let wanted = ["pantry-item:flour", "pantry-item:salt", "pantry-item:sugar"].map(String::from);
    comes_to_show_ids(
        booted,
        &wanted,
        "the entries from before the refusal and after the remedy",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_table_already_named_like_the_quarantine_does_not_let_the_refused_rows_be_read() {
    let dir = tempfile::tempdir().expect("tempdir");
    let stored = seed_refused_pantry(dir.path()).await;
    between_sessions(
        dir.path(),
        &[
            &format!("CREATE TABLE {QUARANTINED} (mine TEXT)"),
            &format!("INSERT INTO {QUARANTINED} (mine) VALUES ('users own table')"),
        ],
    );

    let later = boot(dir.path(), LATER_DB).await;
    assert_no_read_serves_the_refused_rows(&later).await;
    assert_eq!(
        tables_named(&later, "pantry_item_raw").await,
        0,
        "the refused table is moved out of its name"
    );
    let held = quarantine_tables(&later).await;
    assert_eq!(held.len(), 2, "both tables are kept: {held:?}");
    let refused_copy = held
        .iter()
        .find(|t| t.as_str() != QUARANTINED)
        .expect("the refused rows are kept under a free name");
    assert_eq!(
        stored_snapshot(&later, refused_copy).await,
        stored,
        "the refused rows are kept byte-equal"
    );
    assert_eq!(
        sql(&later, &format!("SELECT mine FROM {QUARANTINED}"))
            .await
            .len(),
        1,
        "the table that held the name is untouched"
    );
    assert_held_disclosed(&later, &[refused_copy], &[QUARANTINED]).await;
    run_remedy_then_write(&later, &[QUARANTINED]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_raw_table_recreated_beside_the_quarantine_is_not_served() {
    let dir = tempfile::tempdir().expect("tempdir");
    let stored = seed_refused_pantry(dir.path()).await;
    let first = boot(dir.path(), LATER_DB).await;
    assert_refusal_disclosed(&first);
    holon_app::shutdown_session(&first.injector)
        .await
        .expect("shut the refusing session down");
    drop(first);
    between_sessions(
        dir.path(),
        &[
            "CREATE TABLE pantry_item_raw (id TEXT PRIMARY KEY, quantity REAL)",
            "INSERT INTO pantry_item_raw (id, quantity) VALUES ('pantry-item:flour', 2.0)",
        ],
    );

    let second = boot(dir.path(), LATER_DB).await;
    assert_no_read_serves_the_refused_rows(&second).await;
    assert_eq!(
        tables_named(&second, "pantry_item_raw").await,
        0,
        "neither table holding pantry rows is served"
    );
    assert_eq!(
        stored_snapshot(&second, QUARANTINED).await,
        stored,
        "the first quarantine keeps its rows byte-equal"
    );
    assert_eq!(quarantine_tables(&second).await.len(), 2);
    let held = quarantine_tables(&second).await;
    let held: Vec<&str> = held.iter().map(String::as_str).collect();
    assert_held_disclosed(&second, &held, &[]).await;
    run_remedy_then_write(&second, &[]).await;
}

/// A healthy pantry_item is served, writable and has no remedy to run, and
/// `foreign`, a table Holon never quarantined, keeps its `foreign_rows` rows.
async fn assert_healthy_type_served_beside(booted: &Booted, foreign: &str, foreign_rows: usize) {
    let shown = described(&conditions(&booted.bus));
    assert!(
        !shown.iter().any(|c| c.contains("pantry_item")
            && (c.starts_with("[type-table-refused]") || c.starts_with("[schema-module-failed]"))),
        "a table Holon never quarantined must not take a healthy type offline: {shown:#?}"
    );
    let rows = engine_read(booted, "from pantry_item")
        .await
        .expect("the healthy type is served");
    assert_eq!(rows.len(), 2, "both stored rows are served: {rows:?}");
    assert_eq!(tables_named(booted, "pantry_item_raw").await, 1);
    assert_eq!(
        sql(booted, &format!("SELECT * FROM {foreign}")).await.len(),
        foreign_rows,
        "{foreign} is user data and stays as it is"
    );
    stock(booted, "pantry-item:sugar", &[])
        .await
        .expect("the healthy type stays writable");
    let remedy = op(
        booted,
        "type_table",
        "rebuild_refused_table",
        params(&[("type", Value::String("pantry_item".into()))]),
    )
    .await;
    assert!(
        remedy.is_err(),
        "a served type has no table to build again: {remedy:?}"
    );
    assert_eq!(
        sql(booted, &format!("SELECT * FROM {foreign}")).await.len(),
        foreign_rows,
        "a refused remedy drops nothing"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_table_created_through_mcp_with_a_quarantine_like_name_leaves_a_healthy_type_served()
 {
    let dir = tempfile::tempdir().expect("tempdir");
    seed_then_reshape(dir.path(), |_| {}).await;
    let first = boot(dir.path(), LATER_DB).await;
    assert_eq!(
        engine_read(&first, "from pantry_item")
            .await
            .expect("served")
            .len(),
        2
    );
    HolonService::new(first.engine.clone())
        .execute_raw_sql(
            "CREATE TABLE pantry_item_raw__quarantined_7 (totally TEXT)",
            HashMap::new(),
        )
        .await
        .expect("MCP raw SQL creates the table");
    holon_app::shutdown_session(&first.injector)
        .await
        .expect("shut the first session down");
    drop(first);

    let second = boot(dir.path(), LATER_DB).await;
    assert_healthy_type_served_beside(&second, "pantry_item_raw__quarantined_7", 0).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_user_table_named_like_the_quarantine_leaves_a_healthy_type_served() {
    let dir = tempfile::tempdir().expect("tempdir");
    seed_then_reshape(dir.path(), |_| {}).await;
    between_sessions(
        dir.path(),
        &[
            &format!("CREATE TABLE {QUARANTINED} (mine TEXT)"),
            &format!("INSERT INTO {QUARANTINED} (mine) VALUES ('users own table')"),
        ],
    );

    let later = boot(dir.path(), LATER_DB).await;
    assert_healthy_type_served_beside(&later, QUARANTINED, 1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_remedy_never_drops_a_table_holon_did_not_quarantine() {
    let dir = tempfile::tempdir().expect("tempdir");
    let stored = seed_refused_pantry(dir.path()).await;
    let foreign = "pantry_item_raw__quarantined_7";
    between_sessions(
        dir.path(),
        &[
            &format!("CREATE TABLE {foreign} (mine TEXT)"),
            &format!("INSERT INTO {foreign} (mine) VALUES ('users own table')"),
        ],
    );

    let later = boot(dir.path(), LATER_DB).await;
    assert_refusal_disclosed(&later);
    assert_no_read_serves_the_refused_rows(&later).await;
    assert_eq!(
        stored_snapshot(&later, QUARANTINED).await,
        stored,
        "the refused rows are kept byte-equal"
    );
    assert_held_disclosed(&later, &[QUARANTINED], &[foreign]).await;
    run_remedy_then_write(&later, &[foreign]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recorded_quarantine_that_is_no_longer_stored_refuses_the_type_until_the_remedy() {
    let dir = tempfile::tempdir().expect("tempdir");
    seed_refused_pantry(dir.path()).await;
    let first = boot(dir.path(), LATER_DB).await;
    assert_refusal_disclosed(&first);
    holon_app::shutdown_session(&first.injector)
        .await
        .expect("shut the refusing session down");
    drop(first);
    between_sessions(dir.path(), &[&format!("DROP TABLE {QUARANTINED}")]);

    let second = boot(dir.path(), LATER_DB).await;
    let current = conditions(&second.bus);
    let shown = described(&current);
    let refused = current
        .iter()
        .find(|c| c.condition_key().kind == "type-table-refused" && c.subject == "pantry_item")
        .unwrap_or_else(|| panic!("the record without its table is not disclosed: {shown:#?}"));
    let text = described(std::slice::from_ref(refused)).join("");
    assert!(
        text.contains(QUARANTINED) && text.contains("2 rows"),
        "the refusal must name the recorded table that is gone and the rows it held: {text}"
    );
    assert!(
        engine_read(&second, "from pantry_item").await.is_err(),
        "a type whose record and schema disagree is not served"
    );
    run_remedy_then_write(&second, &[]).await;
}
