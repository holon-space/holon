//! The new file built beside a stored database holds every row of it, and its
//! views hold what views made over all rows hold.

use std::sync::Arc;

use holon_turso::db_open::OpenOutcome;
use holon_turso::db_open::next_file;
use holon_turso::scalar_fns;
use holon_turso::schema_modules::fixed_views;
use holon_turso::turso::TursoBackend;
use tokio::sync::broadcast;
use turso_core::ConnectOpts;
use turso_core::Connection;
use turso_core::Value;

use crate::warm_reboot_keeps_matviews::ensure_all;

/// More than two parts of the copy.
const LINES: usize = 450;

/// The one table a new file gets its own content for.
const BUILD_RECORD: &str = "holon_db_fn_set";

fn exec(conn: &Arc<Connection>, sql: &str) {
    conn.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// The rows of `sql`, sorted, each as its debug text.
fn rows(conn: &Arc<Connection>, sql: &str) -> Vec<String> {
    let mut found: Vec<String> = conn
        .prepare(sql)
        .and_then(|mut stmt| stmt.run_collect_rows())
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .iter()
        .map(|row| format!("{row:?}"))
        .collect();
    found.sort();
    found
}

fn texts(conn: &Arc<Connection>, sql: &str, at: usize) -> Vec<String> {
    conn.prepare(sql)
        .and_then(|mut stmt| stmt.run_collect_rows())
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .iter()
        .map(|row| match &row[at] {
            Value::Text(text) => text.as_str().to_string(),
            other => panic!("{sql}: {other:?}"),
        })
        .collect()
}

fn tables(conn: &Arc<Connection>) -> Vec<String> {
    texts(
        conn,
        "SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name",
        0,
    )
    .into_iter()
    .filter(|name| !name.starts_with("__turso_internal_") && name != BUILD_RECORD)
    .collect()
}

/// Three rows in `table`, whose values name blocks where the column does.
fn fill(conn: &Arc<Connection>, table: &str) {
    let info = format!("PRAGMA table_info(\"{table}\")");
    let (names, types) = (texts(conn, &info, 1), texts(conn, &info, 2));
    for i in 1..=3 {
        let values: Vec<String> = names
            .iter()
            .zip(&types)
            .map(
                |(name, sql_type)| match (name.as_str(), sql_type.as_str()) {
                    (_, "INTEGER") => (1000 + i).to_string(),
                    (_, "REAL") => format!("{i}.5"),
                    (name, _) if name.ends_with("block_id") || name.ends_with("resolved_id") => {
                        format!("'b{i}'")
                    }
                    ("required_id" | "target_id" | "anchor_id" | "lesson_id", _) => {
                        format!("'b{}'", i + 1)
                    }
                    (name, _) => format!("'{name}-{i}'"),
                },
            )
            .collect();
        exec(
            conn,
            &format!("INSERT INTO \"{table}\" VALUES ({})", values.join(", ")),
        );
    }
}

fn store(conn: &Arc<Connection>) {
    exec(conn, "PRAGMA foreign_keys = OFF");
    // The declaration of stores whose targets still carry a foreign key.
    for view in fixed_views().iter().rev() {
        exec(conn, &format!("DROP VIEW {}", view.name));
    }
    exec(conn, "DROP TABLE advice_suppressed");
    exec(
        conn,
        "CREATE TABLE advice_suppressed (
            anchor_id TEXT NOT NULL,
            lesson_id TEXT NOT NULL,
            PRIMARY KEY (anchor_id, lesson_id),
            FOREIGN KEY (anchor_id) REFERENCES block_raw(id) ON DELETE CASCADE,
            FOREIGN KEY (lesson_id) REFERENCES block_raw(id) ON DELETE CASCADE
        )",
    );
    exec(
        conn,
        "CREATE INDEX idx_advice_suppressed_lesson ON advice_suppressed(lesson_id)",
    );
    for view in fixed_views() {
        exec(
            conn,
            &format!("CREATE MATERIALIZED VIEW {} AS {}", view.name, view.select),
        );
        for index in view.index_statements() {
            exec(conn, &index);
        }
    }
    exec(
        conn,
        "CREATE TABLE note_raw (id TEXT PRIMARY KEY, \"order\" INTEGER, score REAL, body BLOB)",
    );
    exec(conn, "CREATE INDEX idx_note_score ON note_raw(score)");
    exec(conn, "CREATE TABLE \"kept rows\" (a TEXT, b TEXT)");
    for table in tables(conn) {
        let empty = rows(conn, &format!("SELECT * FROM \"{table}\"")).is_empty();
        if empty && table != "block_raw" && table != "sqlite_sequence" {
            fill(conn, &table);
        }
    }
    exec(
        conn,
        "INSERT INTO note_raw VALUES
            ('empty', NULL, NULL, NULL),
            ('bounds', -9223372036854775808, 1e308, x'00ff'),
            (CAST(x'610062' AS TEXT), 0, 0.1, 'text in a blob column')",
    );
    exec(conn, "DELETE FROM navigation_history WHERE id = 1003");
    exec(
        conn,
        "UPDATE navigation_history SET closed_at = NULL WHERE id = 1001",
    );
    exec(conn, "UPDATE navigation_cursor SET history_id = 1001");
    exec(
        conn,
        "INSERT INTO block_raw (id, parent_id, content, properties) VALUES
            ('block:journals', 'sentinel:no_parent', 'Journals', NULL),
            ('day', 'block:journals', '2026-01-01', NULL),
            ('proposed', 'b0', 'a proposal', '{\"_proposal\": {\"status\": \"open\"}}')",
    );
    exec(conn, "INSERT INTO block_tags VALUES ('day', 'Page')");
    for i in 0..LINES {
        let parent = match i {
            0 => "sentinel:no_parent".to_string(),
            _ => format!("b{}", (i - 1) / 3),
        };
        exec(
            conn,
            &format!(
                "INSERT INTO block_raw (id, parent_id, sort_key, content, properties) VALUES
                 ('b{i}', '{parent}', 'A{i}', 'line {i}', '{{\"n\": {i}}}')"
            ),
        );
    }
}

/// Example-based: the first fixed case of the copy, with every table a store
/// has at boot; the drawn stores run the same comparison.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_with_every_kind_of_table_is_copied_whole() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("holon.db");
    let old_db = TursoBackend::open_database(&path).unwrap();
    let (backend, handle) = TursoBackend::new(old_db.clone(), broadcast::channel(64).0).unwrap();
    ensure_all(&handle).await;
    handle.shutdown().await.unwrap();
    drop(backend);
    let old = old_db.connect(ConnectOpts::new()).unwrap();
    store(&old);
    let log = std::fs::metadata(folder.path().join("holon.db-wal")).unwrap();
    assert!(log.len() > 0, "the last rows must still be in the log");

    let mut steps = Vec::new();
    let next = next_file::build(&old_db, &path, scalar_fns::ALL, &mut |done, all| {
        steps.push((done, all));
    })
    .unwrap();

    assert_eq!(next, folder.path().join("holon.db.next"));
    let (last, all) = *steps.last().unwrap();
    assert_eq!(last, all);
    assert!(steps.is_sorted() && steps.len() > LINES / 200);

    let (new_db, outcome) = TursoBackend::open_database_reporting_outcome(&next).unwrap();
    assert_eq!(outcome, OpenOutcome::KEPT);
    let new = new_db.connect(ConnectOpts::new()).unwrap();
    assert_eq!(tables(&old), tables(&new));
    for table in tables(&old) {
        let sql = format!("SELECT * FROM \"{table}\"");
        let stored = rows(&old, &sql);
        assert!(!stored.is_empty(), "{table} has no row to compare");
        assert_eq!(stored, rows(&new, &sql), "{table}");
    }
    let indexes = "SELECT name, tbl_name FROM sqlite_schema WHERE type = 'index' ORDER BY name";
    assert_eq!(rows(&old, indexes), rows(&new, indexes));
    let edge = "SELECT sql FROM sqlite_schema WHERE name = 'advice_suppressed'";
    assert!(!texts(&new, edge, 0)[0].contains("(lesson_id) REFERENCES"));

    let mut without_rows = Vec::new();
    for view in fixed_views() {
        let held = rows(&new, &format!("SELECT * FROM {}", view.name));
        exec(
            &new,
            &format!(
                "CREATE MATERIALIZED VIEW fresh_{} AS {}",
                view.name, view.select
            ),
        );
        let fresh = rows(&new, &format!("SELECT * FROM fresh_{}", view.name));
        assert_eq!(held, fresh, "{}", view.name);
        if held.is_empty() {
            without_rows.push(view.name);
        }
    }
    assert_eq!(
        without_rows,
        Vec::<String>::new(),
        "views with no row to compare"
    );
}
