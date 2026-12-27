//! The new file built beside a stored database holds every row of it, and its
//! views hold what views made over all rows hold.

use std::ffi::OsString;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use holon_turso::db_open::OpenOutcome;
use holon_turso::db_open::VIEW_FORMAT;
use holon_turso::db_open::next_file;
use holon_turso::scalar_fns;
use holon_turso::schema_modules::fixed_views;
use holon_turso::turso::TursoBackend;
use proptest::prelude::*;
use tokio::sync::OnceCell;
use tokio::sync::broadcast;
use turso_core::ConnectOpts;
use turso_core::Connection;
use turso_core::Database;
use turso_core::Value;

use crate::block_view_contract_pbt;
use crate::block_view_contract_pbt::Vault;
use crate::block_view_contract_pbt::vaults;
use crate::block_with_path_upkeep_scaling::runtime;
use crate::warm_reboot_keeps_matviews::ensure_all;

/// More than two parts of the copy.
const LINES: usize = 450;

/// The one table a new file gets its own content for.
const BUILD_RECORD: &str = "holon_db_fn_set";

/// The tables the fixed views read.
const FIXED_VIEW_TABLES: [&str; 9] = [
    "block_raw",
    "block_requires",
    "block_tags",
    "advice_suppressed",
    "block_contributes_to",
    "block_links",
    "navigation_history",
    "navigation_cursor",
    "block_history",
];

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

fn drop_fixed_views(conn: &Arc<Connection>) {
    for view in fixed_views().iter().rev() {
        exec(conn, &format!("DROP VIEW {}", view.name));
    }
}

/// An edge table whose first declaration had a foreign key on its target.
struct Junction {
    table: &'static str,
    source: &'static str,
    target: &'static str,
    index: &'static str,
}

const JUNCTIONS: [Junction; 2] = [
    Junction {
        table: "block_requires",
        source: "block_id",
        target: "required_id",
        index: "idx_block_requires_required",
    },
    Junction {
        table: "advice_suppressed",
        source: "anchor_id",
        target: "lesson_id",
        index: "idx_advice_suppressed_lesson",
    },
];

impl Junction {
    fn staging(&self) -> String {
        format!("{}__pre_target_fk", self.table)
    }

    fn create_index(&self, conn: &Arc<Connection>) {
        let Junction {
            table,
            target,
            index,
            ..
        } = self;
        exec(conn, &format!("CREATE INDEX {index} ON {table}({target})"));
    }

    /// The table as an old build declared it, with the rows it has.
    fn with_target_key(&self, conn: &Arc<Connection>) {
        let Junction {
            table,
            source,
            target,
            ..
        } = self;
        exec(conn, &format!("ALTER TABLE {table} RENAME TO moved"));
        exec(
            conn,
            &format!(
                "CREATE TABLE {table} (
                    {source} TEXT NOT NULL,
                    {target} TEXT NOT NULL,
                    PRIMARY KEY ({source}, {target}),
                    FOREIGN KEY ({source}) REFERENCES block_raw(id) ON DELETE CASCADE,
                    FOREIGN KEY ({target}) REFERENCES block_raw(id) ON DELETE CASCADE
                )"
            ),
        );
        exec(conn, &format!("INSERT INTO {table} SELECT * FROM moved"));
        exec(conn, "DROP TABLE moved");
        self.create_index(conn);
    }

    /// What a migration off that declaration leaves when it stops after its
    /// rename, or, when `created`, after it has made the present table.
    fn interrupted(&self, conn: &Arc<Connection>, created: bool) {
        let Junction {
            table,
            source,
            target,
            index,
        } = self;
        self.with_target_key(conn);
        // The key on the source has let no such row in.
        exec(
            conn,
            &format!("DELETE FROM {table} WHERE {source} NOT IN (SELECT id FROM block_raw)"),
        );
        let staging = self.staging();
        exec(conn, &format!("ALTER TABLE {table} RENAME TO {staging}"));
        exec(conn, &format!("DROP INDEX {index}"));
        if created {
            exec(
                conn,
                &format!(
                    "CREATE TABLE {table} (
                        {source} TEXT NOT NULL,
                        {target} TEXT NOT NULL,
                        PRIMARY KEY ({source}, {target}),
                        FOREIGN KEY ({source}) REFERENCES block_raw(id) ON DELETE CASCADE
                    )"
                ),
            );
            self.create_index(conn);
        }
    }
}

/// A day of the journal, and a proposal below `parent`.
fn special_lines(conn: &Arc<Connection>, parent: &str) {
    exec(
        conn,
        &format!(
            "INSERT INTO block_raw (id, parent_id, content, properties) VALUES
                ('block:journals', 'sentinel:no_parent', 'Journals', NULL),
                ('day', 'block:journals', '2026-01-01', NULL),
                ('proposed', '{parent}', 'a proposal',
                 '{{\"_proposal\": {{\"status\": \"open\"}}}}')"
        ),
    );
    exec(conn, "INSERT INTO block_tags VALUES ('day', 'Page')");
}

fn store(conn: &Arc<Connection>) {
    drop_fixed_views(conn);
    JUNCTIONS[1].with_target_key(conn);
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
    let kept = (0..2 * EMPTY_LOG_AFTER).map(|i| format!("('{i}', 'kept')"));
    let kept = kept.collect::<Vec<_>>().join(", ");
    exec(conn, &format!("INSERT INTO \"kept rows\" VALUES {kept}"));
    exec(conn, "DELETE FROM navigation_history WHERE id = 1003");
    exec(
        conn,
        "UPDATE navigation_history SET closed_at = NULL WHERE id = 1001",
    );
    exec(conn, "UPDATE navigation_cursor SET history_id = 1001");
    special_lines(conn, "b0");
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

/// A stored database, open, in a folder of its own.
struct Old {
    folder: tempfile::TempDir,
    path: PathBuf,
    db: Arc<Database>,
    conn: Arc<Connection>,
    /// The tables of the first boot with their columns, each column with the
    /// text of its default.
    booted: Vec<(String, Vec<(String, String)>)>,
    booted_indexes: Vec<String>,
}

const INDEXES: &str = "SELECT name, tbl_name FROM sqlite_schema WHERE type = 'index'";

/// A database after its first boot. The record says that another build made its
/// views, as it does after an upgrade.
async fn booted() -> Old {
    static FILE: OnceCell<Vec<u8>> = OnceCell::const_new();
    let file = FILE
        .get_or_init(async || {
            let folder = tempfile::tempdir().unwrap();
            let path = folder.path().join("holon.db");
            let db = TursoBackend::open_database(&path).unwrap();
            let (backend, handle) =
                TursoBackend::new(db.clone(), broadcast::channel(64).0).unwrap();
            ensure_all(&handle).await;
            handle.shutdown().await.unwrap();
            drop(backend);
            let conn = db.connect(ConnectOpts::new()).unwrap();
            exec(&conn, "PRAGMA wal_checkpoint(TRUNCATE)");
            std::fs::read(&path).unwrap()
        })
        .await;
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("holon.db");
    std::fs::write(&path, file).unwrap();
    let db = TursoBackend::open_database(&path).unwrap();
    let conn = db.connect(ConnectOpts::new()).unwrap();
    exec(&conn, "PRAGMA foreign_keys = OFF");
    exec(
        &conn,
        &format!("UPDATE {BUILD_RECORD} SET signature = 'older_fn/1/v1;{VIEW_FORMAT}'"),
    );
    let booted = tables(&conn)
        .into_iter()
        .map(|table| (table.clone(), defaults(&conn, &table)))
        .collect();
    let booted_indexes = rows(&conn, INDEXES);
    Old {
        folder,
        path,
        db,
        conn,
        booted,
        booted_indexes,
    }
}

/// The columns of `table`, each with the SQL text of its default.
fn defaults(conn: &Arc<Connection>, table: &str) -> Vec<(String, String)> {
    let sql = format!("PRAGMA table_info(\"{table}\")");
    conn.prepare(&sql)
        .and_then(|mut stmt| stmt.run_collect_rows())
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .iter()
        .map(|row| match &row[4] {
            Value::Null => (row[1].to_string(), "NULL".to_string()),
            text => (row[1].to_string(), text.to_string()),
        })
        .collect()
}

/// The files beside the database and itself: name, length, and the bytes up to
/// a limit no store of these tests reaches.
fn files(folder: &Path) -> Vec<(OsString, u64, Vec<u8>)> {
    let mut found: Vec<_> = std::fs::read_dir(folder)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let file = std::fs::File::open(entry.path()).unwrap();
            let mut bytes = Vec::new();
            file.take(1 << 26).read_to_end(&mut bytes).unwrap();
            (entry.file_name(), entry.metadata().unwrap().len(), bytes)
        })
        .collect();
    found.sort();
    found
}

/// Builds the new file, which must fail, and returns the message. `at_end` runs
/// when the last row is copied. The files must be the ones `at_end` left.
fn refused(old: &Old, at_end: &dyn Fn()) -> String {
    let mut before = files(old.folder.path());
    let error = next_file::build(&old.db, &old.path, scalar_fns::ALL, &mut |done, all| {
        if done == all {
            at_end();
            before = files(old.folder.path());
            before.retain(|(name, ..)| !name.to_string_lossy().contains(".next"));
        }
    })
    .expect_err("the new file must be refused")
    .to_string();
    assert!(
        before == files(old.folder.path()),
        "the files changed after: {error}"
    );
    error
}

/// Example-based: the input is one number, the free space.
#[tokio::test(flavor = "multi_thread")]
async fn a_next_file_that_does_not_fit_the_disk_is_refused() {
    let old = booted().await;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&old.path)
        .unwrap();
    // A hole: it counts in the length and takes no space.
    let length = 1u64 << 43;
    file.set_len(length).unwrap();
    let log = std::fs::metadata(old.folder.path().join("holon.db-wal")).unwrap();
    assert!(log.len() > 0, "the log counts too");
    let needed = 6 * (length + log.len());

    let error = refused(&old, &|| {});

    assert!(error.contains(&format!("needs {needed} bytes")), "{error}");
    let numbers: Vec<u64> = error
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|digits| digits.parse().ok())
        .collect();
    let [.., free, missing] = numbers[..] else {
        panic!("{error}");
    };
    assert_eq!(free + missing, needed, "{error}");
}

/// Not drawn: it goes through every table the fixed views read.
#[tokio::test(flavor = "multi_thread")]
async fn a_stored_shape_that_would_lose_values_is_refused() {
    for table in FIXED_VIEW_TABLES {
        let old = booted().await;
        drop_fixed_views(&old.conn);
        let column = &texts(&old.conn, &format!("PRAGMA table_info({table})"), 1)[1];
        exec(
            &old.conn,
            &format!("ALTER TABLE {table} RENAME COLUMN {column} TO renamed"),
        );

        let error = refused(&old, &|| {});

        assert!(
            error.contains(table) && error.contains("renamed"),
            "{table}: {error}"
        );
    }
}

/// Not drawn: it goes through every table with rows. Only the check inside
/// `build` can see a row that changes after it was copied.
#[tokio::test(flavor = "multi_thread")]
async fn a_table_that_differs_from_its_copy_is_refused() {
    let old = booted().await;
    store(&old.conn);
    exec(&old.conn, "DELETE FROM block_raw WHERE id > 'b1'");
    for table in tables(&old.conn) {
        let last = format!("rowid = (SELECT max(rowid) FROM \"{table}\")");
        for change in [
            format!("UPDATE \"{table}\" SET {{column}} = 77 WHERE {last}"),
            format!("DELETE FROM \"{table}\" WHERE {last}"),
        ] {
            let info = format!("PRAGMA table_info(\"{table}\")");
            let column = texts(&old.conn, &info, 1).pop().unwrap();
            let change = change.replace("{column}", &format!("\"{column}\""));

            let error = refused(&old, &|| exec(&old.conn, &change));

            assert!(
                error.contains(&format!("table {table} of the new file differs")),
                "{change}: {error}"
            );
        }
    }
}

/// What an older build left in one of the [`JUNCTIONS`].
#[derive(Debug, Clone, Copy, PartialEq)]
enum Shape {
    Present,
    TargetKey,
    /// Stopped in its migration; `created` as in [`Junction::interrupted`].
    Interrupted {
        created: bool,
    },
}

/// A table of a type declared at run time, or of no class at all.
#[derive(Debug, Clone)]
struct OwnTable {
    name: &'static str,
    key: &'static str,
    columns: Vec<&'static str>,
    rows: usize,
    /// Every row whose rowid this divides is deleted again.
    deleted: Option<usize>,
    picks: Vec<usize>,
}

#[derive(Debug, Clone)]
struct Store {
    vault: Vault,
    /// Lines that journal, trust and automation views show.
    special_lines: bool,
    /// Rows of each other table of a boot, and the values they take.
    rows: Vec<usize>,
    picks: Vec<usize>,
    /// The highest ids of `navigation_history` that are deleted again.
    last_deleted: usize,
    own_tables: Vec<OwnTable>,
    /// Columns that `block_raw` does not have yet.
    without_columns: Vec<&'static str>,
    without_table: Option<&'static str>,
    junctions: [Shape; 2],
    /// When the log is copied into the file: after no write, after the lines,
    /// or after all writes.
    log_copied: usize,
}

const LATER_COLUMNS: [&str; 8] = [
    "source_name",
    "properties",
    "property_kinds",
    "marks",
    "widget_only",
    "block_type",
    "_change_origin",
    "write_seq",
];
const LATER_TABLES: [&str; 3] = ["block_contributes_to", "block_links", "block_history"];
const OWN_TABLES: [&str; 5] = [
    "note_raw",
    "shopping_item_raw",
    "gcal_event",
    "kept rows",
    "note_raw__quarantined_1",
];

/// The values a column takes in a table whose rows no view reads.
fn own_values(declared: &str) -> &'static [&'static str] {
    match declared {
        "INTEGER" => &[
            "0",
            "-1",
            "9223372036854775807",
            "-9223372036854775808",
            "NULL",
        ],
        "REAL" => &["0.1", "-0.0", "1e308", "5e-324", "9e999", "3", "NULL"],
        "TEXT" => &[
            "''",
            "'it''s \"Ärger\"'",
            "'12'",
            "CAST(x'610062' AS TEXT)",
            "'line\nbreak'",
            "NULL",
        ],
        "BLOB" => &["x''", "x'00ff'", "'text'", "12", "-0.0", "NULL"],
        other => panic!("no values for type {other}"),
    }
}

fn own_tables() -> impl Strategy<Value = Vec<OwnTable>> {
    let one = (
        prop::sample::select(vec![
            "TEXT PRIMARY KEY",
            "INTEGER PRIMARY KEY",
            "INTEGER PRIMARY KEY AUTOINCREMENT",
            "TEXT",
        ]),
        prop::collection::vec(
            prop::sample::select(vec!["INTEGER", "REAL", "TEXT", "BLOB"]),
            1..5,
        ),
        // Around the ends of the parts of the copy.
        prop_oneof![3 => 0usize..4, 2 => 199usize..=201, 1 => 399usize..=401],
        prop::option::of(1usize..4),
        prop::collection::vec(0usize..60, 11),
    );
    prop::sample::subsequence(OWN_TABLES.to_vec(), 0..=3).prop_flat_map(move |names| {
        prop::collection::vec(one.clone(), names.len()).prop_map(move |tables| {
            names
                .iter()
                .zip(tables)
                .map(|(name, (key, columns, rows, deleted, picks))| OwnTable {
                    name,
                    key,
                    columns,
                    rows,
                    deleted,
                    picks,
                })
                .collect()
        })
    })
}

fn stores() -> impl Strategy<Value = Store> {
    let shape = || {
        prop::sample::select(vec![
            Shape::Present,
            Shape::TargetKey,
            Shape::Interrupted { created: false },
            Shape::Interrupted { created: true },
        ])
    };
    (
        (vaults(), any::<bool>()),
        prop::collection::vec(0usize..4, 7),
        prop::collection::vec(0usize..60, 13),
        0usize..3,
        own_tables(),
        prop::sample::subsequence(LATER_COLUMNS.to_vec(), 0..=LATER_COLUMNS.len()),
        prop::option::of(prop::sample::select(LATER_TABLES.to_vec())),
        [shape(), shape()],
        0usize..3,
    )
        .prop_map(
            |(
                (vault, special_lines),
                rows,
                picks,
                last_deleted,
                own_tables,
                without_columns,
                without_table,
                junctions,
                log_copied,
            )| Store {
                vault,
                special_lines,
                rows,
                picks,
                last_deleted,
                own_tables,
                without_columns,
                without_table,
                junctions,
                log_copied,
            },
        )
}

impl OwnTable {
    fn write(&self, conn: &Arc<Connection>) {
        let OwnTable { name, key, .. } = self;
        let columns: Vec<String> = self
            .columns
            .iter()
            .enumerate()
            .map(|(at, declared)| format!(", \"order {at}\" {declared}"))
            .collect();
        exec(
            conn,
            &format!("CREATE TABLE \"{name}\" (id {key}{})", columns.concat()),
        );
        let last = self.columns.len() - 1;
        exec(
            conn,
            &format!("CREATE INDEX \"by {name}\" ON \"{name}\" (\"order {last}\")"),
        );
        let mut picks = self.picks.iter().cycle();
        let rows: Vec<String> = (0..self.rows as i64)
            .map(|row| {
                let id = match self.key.starts_with("INTEGER") {
                    true => (row * 11 - 300).to_string(),
                    false => format!("'id {row}'"),
                };
                let values = self.columns.iter().map(|declared| {
                    let values = own_values(declared);
                    format!(", {}", values[picks.next().unwrap() % values.len()])
                });
                format!("({id}{})", values.collect::<String>())
            })
            .collect();
        if !rows.is_empty() {
            exec(
                conn,
                &format!("INSERT INTO \"{name}\" VALUES {}", rows.join(", ")),
            );
        }
        if let Some(deleted) = self.deleted {
            exec(
                conn,
                &format!("DELETE FROM \"{name}\" WHERE rowid % {deleted} = 0"),
            );
        }
    }
}

impl Store {
    fn write(&self, conn: &Arc<Connection>) {
        let copy_log = |at: usize| {
            if self.log_copied == at {
                exec(conn, "PRAGMA wal_checkpoint(TRUNCATE)");
            }
        };
        drop_fixed_views(conn);
        block_view_contract_pbt::write(conn, &self.vault);
        // The views refuse a line whose properties are not JSON.
        exec(
            conn,
            "UPDATE block_raw SET properties = json_object('was', properties)
             WHERE NOT json_valid(properties)",
        );
        if self.special_lines {
            special_lines(conn, "block:b1");
        }
        copy_log(1);
        self.fill(conn);
        exec(conn, "UPDATE navigation_cursor SET history_id = 1");
        exec(
            conn,
            &format!(
                "DELETE FROM navigation_history
                 WHERE id > (SELECT max(id) FROM navigation_history) - {}",
                self.last_deleted
            ),
        );
        for table in &self.own_tables {
            table.write(conn);
        }
        for column in &self.without_columns {
            exec(conn, &format!("ALTER TABLE block_raw DROP COLUMN {column}"));
        }
        if let Some(table) = self.without_table {
            exec(conn, &format!("DROP TABLE {table}"));
        }
        for (junction, shape) in JUNCTIONS.iter().zip(self.junctions) {
            match shape {
                Shape::Present => {}
                Shape::TargetKey => junction.with_target_key(conn),
                Shape::Interrupted { created } => junction.interrupted(conn, created),
            }
        }
        copy_log(2);
    }

    /// Rows in the tables of a boot that `vault` does not write.
    fn fill(&self, conn: &Arc<Connection>) {
        let mut picks = self.picks.iter().cycle();
        let names = tables(conn)
            .into_iter()
            .filter(|name| name != "sqlite_sequence")
            .filter(|name| rows(conn, &format!("SELECT * FROM \"{name}\"")).is_empty());
        for (table, count) in names.zip(self.rows.iter().cycle()) {
            let info = format!("PRAGMA table_info(\"{table}\")");
            let columns: Vec<_> = texts(conn, &info, 1)
                .into_iter()
                .zip(texts(conn, &info, 2))
                .collect();
            for row in 0..*count {
                let values: Vec<String> = columns
                    .iter()
                    .enumerate()
                    .map(|(at, (name, declared))| {
                        let pick = picks.next().unwrap();
                        match declared.as_str() {
                            "INTEGER" if at == 0 => (row * 7 + 1).to_string(),
                            _ if name == "closed_at" && pick % 2 == 0 => "NULL".to_string(),
                            "INTEGER" => (pick % 5).to_string(),
                            "REAL" => format!("{pick}.5"),
                            _ if at == 0 => format!("'block:b{row}'"),
                            _ if name.ends_with("_id") => format!("'block:b{}'", pick % 24),
                            _ => format!("'{name} {pick}'"),
                        }
                    })
                    .collect();
                exec(
                    conn,
                    &format!("INSERT INTO \"{table}\" VALUES ({})", values.join(", ")),
                );
            }
        }
    }
}

/// The rows of the copy that the log of the new file may hold at once.
const EMPTY_LOG_AFTER: u64 = 2000;

/// Builds the new file and compares it with the stored one. Returns the tables
/// and fixed views that have no row to compare.
fn check(old: &Old) -> Vec<String> {
    let Old {
        folder,
        path,
        db,
        conn,
        ..
    } = old;
    let before = files(folder.path());
    let (mut steps, mut emptied) = (Vec::new(), 0);
    let next = next_file::build(db, path, scalar_fns::ALL, &mut |done, all| {
        let log = std::fs::metadata(folder.path().join("holon.db.next-wal")).unwrap();
        if log.len() == 0 {
            emptied = done;
        }
        assert!(
            done - emptied < EMPTY_LOG_AFTER,
            "the log holds {emptied} to {done}"
        );
        steps.push((done, all));
    })
    .unwrap();

    assert_eq!(next, folder.path().join("holon.db.next"));
    let mut after = files(folder.path());
    after.retain(|(name, ..)| !name.to_string_lossy().contains(".next"));
    assert!(before == after, "the stored files changed");

    let (new_db, outcome) = TursoBackend::open_database_reporting_outcome(&next).unwrap();
    assert_eq!(outcome, OpenOutcome::KEPT);
    let new = new_db.connect(ConnectOpts::new()).unwrap();

    let stored = tables(conn);
    let mut expected: Vec<String> = stored.clone();
    expected.extend(old.booted.iter().map(|(table, _)| table.clone()));
    expected.sort();
    expected.dedup();
    assert_eq!(expected, tables(&new));

    let (mut empty, mut copied) = (Vec::new(), 0);
    for table in &stored {
        let columns: Vec<String> = defaults(conn, table)
            .iter()
            .map(|(column, _)| format!("\"{column}\""))
            .collect();
        let sql = format!("SELECT {} FROM \"{table}\"", columns.join(", "));
        let held = rows(conn, &sql);
        assert_eq!(held, rows(&new, &sql), "{table}");
        copied += held.len() as u64;
        if held.is_empty() {
            empty.push(table.clone());
        }
    }
    assert_eq!(steps.last().map_or(0, |(done, _)| *done), copied);
    assert!(steps.is_sorted() && steps.iter().all(|(_, all)| *all == copied));

    for (table, declared) in &old.booted {
        let had = match stored.contains(table) {
            true => defaults(conn, table),
            false => Vec::new(),
        };
        let has = defaults(&new, table);
        for column in declared {
            assert!(has.contains(column), "{table} has no {column:?}: {has:?}");
            let (name, default) = column;
            if !had.contains(column) {
                let other = format!("SELECT {name} FROM {table} WHERE {name} IS NOT {default}");
                assert_eq!(rows(&new, &other), Vec::<String>::new(), "{table}.{name}");
            }
        }
    }

    let mut indexes = rows(conn, INDEXES);
    indexes.extend(old.booted_indexes.iter().cloned());
    indexes.sort();
    indexes.dedup();
    assert_eq!(indexes, rows(&new, INDEXES));
    for junction in &JUNCTIONS {
        let sql = format!(
            "SELECT sql FROM sqlite_schema WHERE name = '{}'",
            junction.table
        );
        let key = format!("({}) REFERENCES", junction.target);
        assert!(!texts(&new, &sql, 0)[0].contains(&key), "{sql}");
    }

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
            empty.push(view.name);
        }
    }
    empty
}

/// The first boot on the new file ends the migrations that were interrupted in
/// the stored one: their rows are in the junctions.
async fn next_boot_ends_migrations(old: &Old, shapes: [Shape; 2]) {
    let interrupted: Vec<(&Junction, Vec<String>)> = JUNCTIONS
        .iter()
        .zip(shapes)
        .filter(|(_, shape)| matches!(shape, Shape::Interrupted { .. }))
        .map(|(junction, _)| {
            let sql = format!("SELECT * FROM {}", junction.staging());
            (junction, rows(&old.conn, &sql))
        })
        .collect();
    if interrupted.is_empty() {
        return;
    }
    let db = TursoBackend::open_database(old.folder.path().join("holon.db.next")).unwrap();
    let (backend, handle) = TursoBackend::new(db.clone(), broadcast::channel(64).0).unwrap();
    ensure_all(&handle).await;
    let new = db.connect(ConnectOpts::new()).unwrap();
    for (junction, held) in interrupted {
        let sql = format!("SELECT * FROM {}", junction.table);
        assert_eq!(held, rows(&new, &sql), "{}", junction.table);
        assert!(!tables(&new).contains(&junction.staging()));
    }
    handle.shutdown().await.unwrap();
    drop(backend);
}

/// The first case is fixed: a store with a row in every table and every fixed
/// view, more lines than two parts of the copy, more rows than the log may
/// hold, and its last writes in the log.
#[test]
fn the_new_file_holds_every_row_and_what_fresh_views_hold() {
    let rt = runtime();
    let old = rt.block_on(booted());
    store(&old.conn);
    let log = std::fs::metadata(old.folder.path().join("holon.db-wal")).unwrap();
    assert!(log.len() > 0, "the last rows must still be in the log");
    assert_eq!(check(&old), Vec::<String>::new(), "no row to compare");

    proptest!(ProptestConfig::with_cases(8), |(store in stores())| {
        let old = rt.block_on(booted());
        store.write(&old.conn);
        check(&old);
        rt.block_on(next_boot_ends_migrations(&old, store.junctions));
    });
}
