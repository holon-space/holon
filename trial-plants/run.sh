#!/usr/bin/env bash
# Upkeep of the view `block` in plain SQL, without Holon: rows read, bytes stored, pages written per change.
# Public code only: the turso fork at the public commit below, made-up rows. Usage: run-2567.sh [short|full]. All output goes to stdout.
set -uo pipefail
rev=fb7667a07e6ac0629495a94a74317f64c9d72fe7
D=${P0_WORK:-/tmp/c2567-5}; mkdir -p "$D/data"
export RUSTUP_TOOLCHAIN=${P0_TOOLCHAIN:-nightly-2026-11-12} P0_DIR="$D/data" CARGO_BUILD_JOBS=8
if [ ! -d "$D/turso/core" ]; then
  src=$(ls -d "${CARGO_HOME:-$HOME/.cargo}"/git/checkouts/turso-*/fb7667a 2>/dev/null | head -1)
  if [ -n "$src" ]; then cp -r "$src" "$D/turso"; else
    git clone -q https://github.com/nightscape/turso.git "$D/turso" && git -C "$D/turso" checkout -q "$rev"; fi
  chmod -R u+w "$D/turso"
  cat > "$D/engine.patch" <<'P0_END'
diff -ruN a/core/incremental/vdbe_maintenance/source.rs b/core/incremental/vdbe_maintenance/source.rs
--- a/core/incremental/vdbe_maintenance/source.rs	2026-12-27 01:59:41
+++ b/core/incremental/vdbe_maintenance/source.rs	2026-12-27 01:59:41
@@ -77,7 +77,7 @@
     let ast::OneSelect::Select { columns, from, .. } = &select.body.select else {
         return false;
     };
-    select.body.compounds.is_empty()
+    (select.body.compounds.is_empty() || std::env::var_os("P0_COMPOUND").is_some())
         && from
             .as_ref()
             .is_none_or(|from| from_stores_declared_classes(from, schema, &ctes))
diff -ruN a/core/lib.rs b/core/lib.rs
--- a/core/lib.rs	2026-12-27 01:48:13
+++ b/core/lib.rs	2026-12-27 01:48:13
@@ -71,6 +71,7 @@
 mod ext;
 mod fast_lock;
 mod function;
+pub mod p0;
 mod incremental;
 mod incremental_blob;
 pub use incremental_blob::Blob;
diff -ruN a/core/p0.rs b/core/p0.rs
--- a/core/p0.rs	1970-01-01 01:00:00
+++ b/core/p0.rs	2026-12-27 01:48:13
@@ -0,0 +1,38 @@
+//! Rows read per materialized view and per b-tree, while switched on.
+use crate::vdbe::builder::CursorType;
+use std::collections::BTreeMap;
+use std::sync::atomic::{AtomicBool, Ordering};
+use std::sync::Mutex;
+
+pub static ON: AtomicBool = AtomicBool::new(false);
+static VIEW: Mutex<String> = Mutex::new(String::new());
+static ROWS: Mutex<BTreeMap<(String, String), u64>> = Mutex::new(BTreeMap::new());
+
+pub fn view(name: &str) {
+    if ON.load(Ordering::Relaxed) {
+        *VIEW.lock().unwrap() = name.to_string();
+    }
+}
+
+#[inline(always)]
+pub fn row(cursor: &CursorType) {
+    if ON.load(Ordering::Relaxed) {
+        count(cursor);
+    }
+}
+
+#[inline(never)]
+fn count(cursor: &CursorType) {
+    let from = match cursor {
+        CursorType::BTreeTable(t) | CursorType::MaterializedView(t, _) => t.name.clone(),
+        CursorType::BTreeIndex(i) => format!("{}/{}", i.table_name, i.name),
+        CursorType::ViewDelta { table, .. } => format!("delta of {}", table.name),
+        _ => "other".to_string(),
+    };
+    let view = VIEW.lock().unwrap().clone();
+    *ROWS.lock().unwrap().entry((view, from)).or_insert(0) += 1;
+}
+
+pub fn take() -> BTreeMap<(String, String), u64> {
+    std::mem::take(&mut *ROWS.lock().unwrap())
+}
diff -ruN a/core/vdbe/execute.rs b/core/vdbe/execute.rs
--- a/core/vdbe/execute.rs	2026-12-27 01:48:13
+++ b/core/vdbe/execute.rs	2026-12-27 01:55:48
@@ -1812,7 +1812,7 @@
 }
 
 pub fn op_rewind(
-    _program: &Program,
+    program: &Program,
     state: &mut ProgramState,
     insn: &Insn,
     _pager: &Arc<Pager>,
@@ -1848,6 +1848,7 @@
         state.pc = pc_if_empty.as_offset_int();
     } else {
         // Rewind positions to the first row, which is effectively a read
+        crate::p0::row(&program.cursor_ref[*cursor_id].1);
         state.record_rows_read(1);
         state.pc += 1;
     }
@@ -3539,7 +3540,7 @@
 // pointer-identity check.
 #[cfg_attr(not(test), inline(always))]
 pub fn op_next(
-    _program: &Program,
+    program: &Program,
     state: &mut ProgramState,
     insn: &Insn,
     _pager: &Arc<Pager>,
@@ -3569,6 +3570,7 @@
     };
     if !is_empty {
         // Increment metrics for row read
+        crate::p0::row(&program.cursor_ref[*cursor_id].1);
         state.record_rows_read(1);
         state.metrics.btree_next = state.metrics.btree_next.wrapping_add(1);
         state.metrics.search_count = state.metrics.search_count.wrapping_add(1);
@@ -6364,7 +6366,7 @@
 }
 
 pub fn op_seek_rowid(
-    _program: &Program,
+    program: &Program,
     state: &mut ProgramState,
     insn: &Insn,
     _pager: &Arc<Pager>,
@@ -6416,6 +6418,7 @@
                         let pc = if !matches!(seek_result, SeekResult::Found) {
                             target_pc.as_offset_int()
                         } else {
+                            crate::p0::row(&program.cursor_ref[*cursor_id].1);
                             state.pc + 1
                         };
                         (pc, true)
@@ -6638,6 +6641,7 @@
         op,
     ) {
         Ok(SeekInternalResult::Found) => {
+            crate::p0::row(&program.cursor_ref[*cursor_id].1);
             state.metrics.search_count = state.metrics.search_count.wrapping_add(1);
             state.pc += 1;
             Ok(InsnFunctionStepResult::Step)
@@ -13948,6 +13952,7 @@
         },
         insn
     );
+    let p0_from = &program.cursor_ref[*cursor].1;
     let cursor = must_be_btree_cursor!(*cursor, program.cursor_ref, state, "NotExists");
     let cursor = cursor.as_btree_mut();
     let exists = return_if_io!(
@@ -13956,6 +13961,7 @@
     );
 
     if exists {
+        crate::p0::row(p0_from);
         state.pc += 1;
     } else {
         state.pc = target_pc.as_offset_int();
diff -ruN a/core/vdbe/mod.rs b/core/vdbe/mod.rs
--- a/core/vdbe/mod.rs	2026-12-27 01:48:13
+++ b/core/vdbe/mod.rs	2026-12-27 01:48:13
@@ -257,7 +257,10 @@
                 }
 
                 let statement = stmt.as_mut().expect("maintenance statement was just built");
-                match statement.step_subprogram()? {
+                crate::p0::view(view_name);
+                let p0_step = statement.step_subprogram();
+                crate::p0::view("");
+                match p0_step? {
                     StepResult::Done => {
                         *stmt = None;
                         *current_index += 1;
P0_END
  (cd "$D/turso" && patch -s -p1 < "$D/engine.patch") || exit 4
  mkdir -p "$D/turso/p0/src"; cp "$D/turso/Cargo.lock" "$D/turso/p0/Cargo.lock"
  # The version that Holon locks: 0.4.3 does not build on this toolchain.
  sed -i -e '/^name = "branches"/,/^checksum/{s/^version = .*/version = "0.4.6"/;s/^checksum = .*/checksum = "7436b21fd6195415058eb41c9090e156b556bc7e0377bb57c5c026a421521525"/}' "$D/turso/p0/Cargo.lock"
fi
cat > "$D/turso/p0/Cargo.toml" <<'P0_END'
[package]
name = "p0"
version = "0.0.0"
edition = "2021"
[workspace]
[dependencies]
turso_core = { path = "../core", default-features = false, features = ["fs", "json", "fts"] }
turso_sqlite = { path = "../sqlite/frontend" }
# Without `std` this dependency does not build on a nightly toolchain; Holon gets the feature from its other crates.
branches = { version = "0.4.6", features = ["std"] }
P0_END
cat > "$D/turso/p0/src/main.rs" <<'P0_END'
//! Upkeep of the view `block`, in plain SQL: rows read, bytes stored, pages written per change.
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;
use turso_core::{ConnectOpts, Connection, Database, DatabaseOpts, OpenFlags, PlatformIO, Value};

const COLS: [&str; 17] = [
    "id",
    "parent_id",
    "sort_key",
    "content",
    "content_type",
    "source_language",
    "source_name",
    "properties",
    "property_kinds",
    "marks",
    "collapsed",
    "widget_only",
    "block_type",
    "created_at",
    "updated_at",
    "_change_origin",
    "write_seq",
];
/// (table, line column, value column, column in `block`, one row for every so many lines)
const EDGES: [(&str, &str, &str, &str, usize); 4] = [
    ("block_requires", "block_id", "required_id", "requires", 16),
    ("block_tags", "block_id", "tag", "tags", 4),
    (
        "advice_suppressed",
        "anchor_id",
        "lesson_id",
        "advice_suppressed",
        64,
    ),
    (
        "block_contributes_to",
        "block_id",
        "target_id",
        "contributes_to",
        16,
    ),
];
const ALL: [usize; 4] = [0, 1, 2, 3];
const NOT_ROOT: &str = "WHERE b.id != 'sentinel:no_parent'";

struct Db {
    path: String,
    conn: Arc<Connection>,
    _db: Arc<Database>,
}

impl Db {
    fn new(name: &str) -> Db {
        let path = format!("{}/{name}.db", std::env::var("P0_DIR").expect("P0_DIR"));
        for end in ["", "-wal", "-shm"] {
            let file = format!("{path}{end}");
            if std::path::Path::new(&file).exists() {
                std::fs::remove_file(file).unwrap();
            }
        }
        let db = Database::open_file_with_flags(
            Arc::new(PlatformIO::new().unwrap()),
            &path,
            OpenFlags::Create,
            DatabaseOpts::default()
                .with_views(true)
                .with_index_method(true),
            None,
            Arc::new(turso_sqlite::SqliteDialect),
        )
        .unwrap();
        let conn = db.connect(ConnectOpts::new()).unwrap();
        let db = Db {
            path,
            conn,
            _db: db,
        };
        db.exec("PRAGMA foreign_keys = ON");
        db
    }
    fn exec(&self, sql: &str) {
        self.conn
            .execute(sql)
            .unwrap_or_else(|e| panic!("{}: {e}", &sql[..sql.len().min(300)]));
    }
    fn rows(&self, sql: &str) -> Vec<Vec<Value>> {
        self.conn
            .prepare(sql)
            .and_then(|mut s| s.run_collect_rows())
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
    }
    fn tables(&self) {
        self.exec(
            "CREATE TABLE block_raw (id TEXT PRIMARY KEY, parent_id TEXT, sort_key TEXT NOT NULL DEFAULT 'A0', \
             content TEXT NOT NULL DEFAULT '', content_type TEXT NOT NULL DEFAULT 'text', source_language TEXT, \
             source_name TEXT, properties TEXT, property_kinds TEXT, marks TEXT, collapsed INTEGER NOT NULL DEFAULT 0, \
             widget_only INTEGER NOT NULL DEFAULT 0, block_type TEXT, created_at INTEGER NOT NULL DEFAULT 0, \
             updated_at INTEGER NOT NULL DEFAULT 0, _change_origin TEXT, write_seq INTEGER NOT NULL DEFAULT 0, \
             FOREIGN KEY (parent_id) REFERENCES block_raw(id) DEFERRABLE INITIALLY DEFERRED)",
        );
        self.exec("CREATE INDEX idx_block_raw_parent_id ON block_raw(parent_id)");
        self.exec(
            "CREATE INDEX idx_block_raw_parent_sort_id ON block_raw(parent_id, sort_key, id)",
        );
        for (t, line, value, _, _) in EDGES {
            self.exec(&format!(
                "CREATE TABLE {t} ({line} TEXT NOT NULL, {value} TEXT NOT NULL, PRIMARY KEY ({line}, {value}), \
                 FOREIGN KEY ({line}) REFERENCES block_raw(id) ON DELETE CASCADE)"
            ));
            self.exec(&format!("CREATE INDEX idx_{t}_{value} ON {t}({value})"));
        }
        self.exec("INSERT INTO block_raw (id, parent_id) VALUES ('sentinel:no_parent', 'sentinel:no_parent')");
    }
    fn wal(&self) -> u64 {
        std::fs::metadata(format!("{}-wal", self.path)).map_or(0, |m| m.len())
    }
    fn checkpoint(&self) {
        self.rows("PRAGMA wal_checkpoint(TRUNCATE)");
        assert!(self.wal() <= 32, "wal not empty: {}", self.wal());
    }
}

fn b_cols() -> String {
    COLS.map(|c| format!("b.{c}")).join(", ")
}

fn agg_views(end: &str, edges: &[usize]) -> Vec<String> {
    edges
        .iter()
        .flat_map(|&e| {
            let (t, line, value, _, _) = EDGES[e];
            [
                format!("CREATE MATERIALIZED VIEW {t}_agg{end} AS SELECT {line} AS source_id, json_group_array({value}) AS vals FROM {t} GROUP BY {line}"),
                format!("CREATE INDEX idx_{t}_agg{end} ON {t}_agg{end}(source_id)"),
            ]
        })
        .collect()
}

fn block_index(name: &str) -> [String; 2] {
    ["id", "parent_id"].map(|c| format!("CREATE INDEX idx_{name}_{c} ON {name}({c})"))
}

/// `block` as main makes it, with only the joins `edges`.
fn joined(name: &str, end: &str, edges: &[usize]) -> Vec<String> {
    let mut sql = agg_views(end, edges);
    let (mut cols, mut joins) = (String::new(), String::new());
    for &e in edges {
        let (t, _, _, col, _) = EDGES[e];
        cols += &format!(", COALESCE({t}_agg{end}.vals, '[]') AS {col}");
        joins += &format!("LEFT OUTER JOIN {t}_agg{end} ON {t}_agg{end}.source_id = b.id ");
    }
    sql.push(format!(
        "CREATE MATERIALIZED VIEW {name} AS SELECT {}{cols} FROM block_raw b {joins}{NOT_ROOT}",
        b_cols()
    ));
    sql.extend(block_index(name));
    sql
}

/// One view per join, each with an index on `id`.
fn chain(name: &str) -> Vec<String> {
    let mut sql = agg_views("", &ALL);
    let (mut from, mut have) = ("block_raw".to_string(), String::new());
    for (e, (t, _, _, col, _)) in EDGES.iter().enumerate() {
        let view = if e == 3 {
            name.to_string()
        } else {
            format!("{name}_c{e}")
        };
        let filter = if e == 0 { NOT_ROOT } else { "" };
        sql.push(format!(
            "CREATE MATERIALIZED VIEW {view} AS SELECT {}{have}, COALESCE(s.vals, '[]') AS {col} \
             FROM {from} b LEFT OUTER JOIN {t}_agg s ON s.source_id = b.id {filter}",
            b_cols()
        ));
        if e < 3 {
            sql.push(format!("CREATE INDEX idx_{view}_id ON {view}(id)"));
        }
        have += &format!(", b.{col}");
        from = view;
    }
    sql.extend(block_index(name));
    sql
}

/// `block` with ONE join, to the summary view `edges_agg`.
fn block_over_one(name: &str, end: &str) -> Vec<String> {
    let mut sql = vec![format!(
        "CREATE INDEX idx_edges_agg{end} ON edges_agg{end}(source_id)"
    )];
    let cols: String = EDGES
        .iter()
        .map(|e| format!(", COALESCE(s.{0}, '[]') AS {0}", e.3))
        .collect();
    sql.push(format!(
        "CREATE MATERIALIZED VIEW {name} AS SELECT {}{cols} FROM block_raw b \
         LEFT OUTER JOIN edges_agg{end} s ON s.source_id = b.id {NOT_ROOT}",
        b_cols()
    ));
    sql.extend(block_index(name));
    sql
}

/// ONE summary straight over the four edge tables.
fn one(name: &str, end: &str) -> Vec<String> {
    let all = EDGES
        .map(|(t, line, value, col, _)| {
            format!("SELECT {line} AS source_id, '{col}' AS k, {value} AS v FROM {t}")
        })
        .join(" UNION ALL ");
    let sums = EDGES
        .map(|e| format!("json_group_array(v) FILTER (WHERE k = '{0}') AS {0}", e.3))
        .join(", ");
    let mut sql = vec![format!(
        "CREATE MATERIALIZED VIEW edges_agg{end} AS SELECT source_id, {sums} FROM ({all}) GROUP BY source_id"
    )];
    sql.extend(block_over_one(name, end));
    sql
}

/// ONE summary over the four summary views of today.
fn one_over_aggs(name: &str) -> Vec<String> {
    let mut sql = agg_views("", &ALL);
    let all = EDGES
        .map(|(t, _, _, col, _)| format!("SELECT source_id, '{col}' AS k, vals FROM {t}_agg"))
        .join(" UNION ALL ");
    let sums = EDGES
        .map(|e| format!("MAX(CASE WHEN k = '{0}' THEN vals END) AS {0}", e.3))
        .join(", ");
    sql.push(format!(
        "CREATE MATERIALIZED VIEW edges_agg AS SELECT source_id, {sums} FROM ({all}) GROUP BY source_id"
    ));
    sql.extend(block_over_one(name, ""));
    sql
}

/// The lines without the sentinel, as a view with an index: a join can seek it, a filter inside a join cannot.
fn lines_view(cols: &str) -> [String; 2] {
    [
        format!("CREATE MATERIALIZED VIEW block_lines AS SELECT {cols} FROM block_raw b {NOT_ROOT}"),
        "CREATE INDEX idx_block_lines_id ON block_lines(id)".into(),
    ]
}

/// `sql` with `block_lines` in place of the filter inside the first join.
fn from_lines(sql: Vec<String>) -> Vec<String> {
    let mut out = lines_view(&b_cols()).to_vec();
    out.extend(sql.iter().map(|s| s.replace("FROM block_raw b", "FROM block_lines b").replace(NOT_ROOT, "")));
    out
}

/// The four joins run over narrow rows (id and the lists); `block` is ONE inner join of the lines with them.
fn thin(name: &str, end: &str) -> Vec<String> {
    let mut sql = vec![
        format!("CREATE MATERIALIZED VIEW line_ids{end} AS SELECT b.id AS id FROM block_raw b {NOT_ROOT}"),
        format!("CREATE INDEX idx_line_ids{end} ON line_ids{end}(id)"),
    ];
    let (mut from, mut have) = (format!("line_ids{end}"), String::new());
    for (e, (t, _, _, col, _)) in EDGES.iter().enumerate() {
        let view = format!("line_edges{e}{end}");
        sql.push(format!(
            "CREATE MATERIALIZED VIEW {view} AS SELECT b.id AS id{have}, COALESCE(s.vals, '[]') AS {col} \
             FROM {from} b LEFT OUTER JOIN {t}_agg{end} s ON s.source_id = b.id"
        ));
        sql.push(format!("CREATE INDEX idx_{view} ON {view}(id)"));
        have += &format!(", b.{col}");
        from = view;
    }
    let cols: String = EDGES.iter().map(|e| format!(", s.{}", e.3)).collect();
    sql.push(format!(
        "CREATE MATERIALIZED VIEW {name} AS SELECT {}{cols} FROM block_raw b JOIN {from} s ON s.id = b.id",
        b_cols()
    ));
    sql.extend(block_index(name));
    sql
}

/// The ids do not come in the order of the lines, like the random ids of the product.
fn id(i: usize) -> String {
    format!(
        "block:{:08x}-0000-4000-8000-{i:012x}",
        (i as u32).wrapping_mul(2654435761)
    )
}

fn line_row(i: usize) -> String {
    let parent = if i == 0 {
        "sentinel:no_parent".into()
    } else {
        id((i - 1) / 8)
    };
    format!(
        "('{}', '{parent}', 'A{i:06}', '{}', '{{\"state\":\"TODO\",\"effort\":\"{i}\"}}', 1700000000000, 1700000000000, 'local', {i})",
        id(i),
        format!("line {i} ").repeat(60)
    )
}

fn insert_lines(rows: &[String]) -> String {
    format!(
        "INSERT INTO block_raw (id, parent_id, sort_key, content, properties, created_at, updated_at, _change_origin, write_seq) VALUES {}",
        rows.join(", ")
    )
}

fn edge_row(e: usize, i: usize, k: usize) -> String {
    format!("('{}', 'value-{}')", id(i), (i / EDGES[e].4 + k) % 17)
}

fn insert_edge(e: usize, rows: &str) -> String {
    let (t, line, value, _, _) = EDGES[e];
    format!("INSERT INTO {t} ({line}, {value}) VALUES {rows}")
}

fn seed(db: &Db, n: usize) {
    db.exec("BEGIN");
    let all: Vec<usize> = (0..n).collect();
    for part in all.chunks(200) {
        db.exec(&insert_lines(
            &part.iter().map(|&i| line_row(i)).collect::<Vec<_>>(),
        ));
        for e in ALL {
            let rows: Vec<String> = part
                .iter()
                .filter(|&&i| i % EDGES[e].4 == 0)
                .map(|&i| edge_row(e, i, 0))
                .collect();
            if !rows.is_empty() {
                db.exec(&insert_edge(e, &rows.join(", ")));
            }
        }
    }
    db.exec("COMMIT");
}

/// Adds the pages and payload bytes of the b-tree at `root`.
fn tree(file: &[u8], page: usize, usable: usize, root: usize, pages: &mut u64, payload: &mut u64) {
    *pages += 1;
    let p = &file[(root - 1) * page..root * page];
    let h = if root == 1 { 100 } else { 0 };
    let u16_at = |o: usize| u16::from_be_bytes([p[o], p[o + 1]]) as usize;
    let u32_at = |o: usize| u32::from_be_bytes(p[o..o + 4].try_into().unwrap()) as usize;
    let kind = p[h];
    assert!(
        [2, 5, 10, 13].contains(&kind),
        "page {root} has kind {kind}"
    );
    let interior = kind == 2 || kind == 5;
    for c in 0..u16_at(h + 3) {
        let mut at = u16_at(h + if interior { 12 } else { 8 } + 2 * c);
        if interior {
            tree(file, page, usable, u32_at(at), pages, payload);
            at += 4;
        }
        if kind == 5 {
            continue;
        }
        let mut size = 0usize;
        loop {
            size = (size << 7) | (p[at] & 127) as usize;
            at += 1;
            if p[at - 1] < 128 {
                break;
            }
        }
        *payload += size as u64;
        let most = if kind == 13 {
            usable - 35
        } else {
            (usable - 12) * 64 / 255 - 23
        };
        if size > most {
            let least = (usable - 12) * 32 / 255 - 23;
            let k = least + (size - least) % (usable - 4);
            let local = if k <= most { k } else { least };
            *pages += (size - local).div_ceil(usable - 4) as u64;
        }
    }
    if interior {
        tree(file, page, usable, u32_at(h + 8), pages, payload);
    }
}

fn sizes(db: &Db, variant: &str, n: usize) {
    db.checkpoint();
    let file = std::fs::read(&db.path).unwrap();
    let page = match u16::from_be_bytes([file[16], file[17]]) {
        1 => 65536,
        p => p as usize,
    };
    let usable = page - file[20] as usize;
    let mut named = 0;
    let mut out: Vec<(u64, u64, String)> = Vec::new();
    for r in db.rows("SELECT name, rootpage FROM sqlite_schema WHERE rootpage > 0") {
        let (mut pages, mut payload) = (0, 0);
        let root = r[1].to_string().parse().unwrap();
        tree(&file, page, usable, root, &mut pages, &mut payload);
        named += pages;
        out.push((pages, payload, r[0].to_string()));
    }
    out.sort_by(|a, b| b.cmp(a));
    println!(
        "SIZE {variant} n={n} file_bytes_per_line={} pages={} named_pages={named} page={page}",
        file.len() / n,
        file.len() / page
    );
    for (pages, payload, name) in out.iter().filter(|o| o.0 > 3) {
        println!(
            "  OBJ {variant} n={n} bytes_per_line={} payload_per_line={} {name}",
            *pages as usize * page / n,
            *payload as usize / n
        );
    }
}

fn change(db: &Db, variant: &str, n: usize, what: &str, sql: impl Fn(usize) -> String) {
    db.checkpoint();
    turso_core::p0::take();
    turso_core::p0::ON.store(true, Ordering::Relaxed);
    db.exec(&sql(0));
    turso_core::p0::ON.store(false, Ordering::Relaxed);
    let rows: BTreeMap<(String, String), u64> = turso_core::p0::take();
    let wal_pages = db.wal() / (4096 + 24);
    let mut ms: Vec<f64> = (1..4)
        .map(|k| {
            let s = sql(k);
            let t = Instant::now();
            db.exec(&s);
            t.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    ms.sort_by(f64::total_cmp);
    let total: u64 = rows.values().sum();
    println!(
        "CH {variant} n={n} {what} rows_read={total} wal_pages={wal_pages} ms={:.2}",
        ms[1]
    );
    for ((view, from), r) in rows {
        if r as usize >= n / 4 {
            println!("  READ {variant} n={n} {what} view={view} from={from} rows={r}");
        }
    }
}

fn measure(variant: &str, views: &[String], all_n: &[usize]) {
    for &n in all_n {
        let db = Db::new("m");
        db.tables();
        seed(&db, n);
        for sql in views {
            if let Err(e) = db.conn.execute(sql) {
                println!("REFUSED {variant}: {e} :: {}", &sql[..sql.len().min(200)]);
                return;
            }
        }
        sizes(&db, variant, n);
        // Lines without a child and without a row in any edge table.
        let bare = |k: usize| (0..n).rev().filter(|i| i % 4 != 0).nth(k).unwrap();
        // Lines without a child, with a row in each edge table.
        let full = |k: usize| (n - 1) / 64 * 64 - 64 * k;
        change(&db, variant, n, "new_line", |k| {
            insert_lines(&[line_row(n + k)])
        });
        change(&db, variant, n, "changed_line", |k| {
            format!(
                "UPDATE block_raw SET content = 'changed' WHERE id = '{}'",
                id(bare(k))
            )
        });
        for e in ALL {
            let (t, line, _, col, _) = EDGES[e];
            change(&db, variant, n, &format!("new_{col}"), |k| {
                insert_edge(e, &edge_row(e, bare(k + 4), 0))
            });
            change(&db, variant, n, &format!("second_{col}"), |k| {
                insert_edge(e, &edge_row(e, bare(k + 4), 1))
            });
            change(&db, variant, n, &format!("deleted_{col}"), |k| {
                format!("DELETE FROM {t} WHERE {line} = '{}'", id(full(k + 5)))
            });
        }
        change(&db, variant, n, "deleted_bare_line", |k| {
            format!("DELETE FROM block_raw WHERE id = '{}'", id(bare(k + 20)))
        });
        change(&db, variant, n, "deleted_line_with_edges", |k| {
            format!("DELETE FROM block_raw WHERE id = '{}'", id(full(k)))
        });
    }
}

/// The views exist, then all lines come, `part` lines per transaction, written as the product writes them.
fn import(variant: &str, views: &[String], n: usize, part: usize) {
    let db = Db::new("i");
    db.tables();
    for sql in views {
        if db.conn.execute(sql).is_err() {
            return println!("REFUSED import {variant}");
        }
    }
    db.checkpoint();
    let t = Instant::now();
    let mut wal = 0;
    for from in (0..n).step_by(part) {
        db.exec("BEGIN");
        for i in from..(from + part).min(n) {
            db.exec(&format!(
                "{} ON CONFLICT(id) DO UPDATE SET content = excluded.content",
                insert_lines(&[line_row(i)])
            ));
            for (e, (table, line, _, _, every)) in EDGES.iter().enumerate() {
                db.exec(&format!("DELETE FROM {table} WHERE {line} = '{}'", id(i)));
                if i % every == 0 {
                    db.exec(&insert_edge(e, &edge_row(e, i, 0)));
                }
            }
        }
        db.exec("COMMIT");
        wal = wal.max(db.wal());
    }
    println!(
        "IMPORT {variant} n={n} part={part} ms={:.0} largest_wal_bytes={wal}",
        t.elapsed().as_secs_f64() * 1e3
    );
}

/// The smallest case.
fn small() {
    for (name, from) in [
        ("left1", "a LEFT JOIN b ON b.a_id = a.id"),
        (
            "left2",
            "a LEFT JOIN b ON b.a_id = a.id LEFT JOIN c ON c.a_id = a.id",
        ),
        (
            "inner2",
            "a JOIN b ON b.a_id = a.id JOIN c ON c.a_id = a.id",
        ),
    ] {
        for n in [1000, 8000] {
            let db = Db::new("s");
            db.exec("CREATE TABLE a (id TEXT PRIMARY KEY, x TEXT)");
            for t in ["b", "c"] {
                db.exec(&format!("CREATE TABLE {t} (a_id TEXT, y TEXT)"));
                db.exec(&format!("CREATE INDEX idx_{t} ON {t}(a_id)"));
            }
            db.exec("BEGIN");
            for i in 0..n {
                db.exec(&format!("INSERT INTO a VALUES ('{i}', 'x')"));
                db.exec(&format!("INSERT INTO b VALUES ('{i}', 'b')"));
                if i % 4 == 0 {
                    db.exec(&format!("INSERT INTO c VALUES ('{i}', 'c')"));
                }
            }
            db.exec("COMMIT");
            let z = if name == "left1" { "" } else { ", c.y AS z" };
            db.exec(&format!(
                "CREATE MATERIALIZED VIEW m AS SELECT a.id, a.x, b.y{z} FROM {from}"
            ));
            for t in ["a", "b", "c"] {
                if t == "c" && name == "left1" {
                    continue;
                }
                change(&db, &format!("small_{name}"), n, &format!("new_{t}"), |k| {
                    if t == "a" {
                        format!("INSERT INTO a VALUES ('n{k}', 'x')")
                    } else {
                        format!("INSERT INTO {t} VALUES ('{}', 'new')", 4 * k + 5)
                    }
                });
            }
        }
    }
}

fn shown(db: &Db, view: &str) -> Vec<String> {
    let cols = EDGES.map(|e| e.3).join(", ");
    db.rows(&format!(
        "SELECT {}, {cols} FROM {view} b ORDER BY id",
        b_cols()
    ))
    .iter()
    .map(|r| {
        r.iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("|")
    })
    .collect()
}

/// Drawn changes: the new view equals the view of today after each transaction, and both equal fresh views.
fn drawn(cases: u64) {
    let (mut compared, mut fresh, mut lines, mut with_edges, mut red) =
        (0u64, 0u64, 0u64, 0u64, 0u64);
    for case in 1..=cases {
        let mut x = case.wrapping_mul(0x9E3779B97F4A7C15);
        let mut draw = |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 11) as usize % n
        };
        let db = Db::new("d");
        db.tables();
        for sql in joined("block", "", &ALL).iter().chain(&one("block1", "")).chain(&thin("block2", "")) {
            db.exec(sql);
        }
        let mut log: Vec<String> = Vec::new();
        for step in 0..30 {
            let alone = draw(4) == 0;
            let count = if alone { 1 } else { 1 + draw(6) };
            let mut todo = Vec::new();
            for _ in 0..count {
                let line = format!("l{}", draw(6));
                let (t, lc, vc, _, _) = EDGES[draw(4)];
                let value = ["a", "b", "\"q", ""][draw(4)];
                todo.push(match draw(10) {
                    0..=2 => format!(
                        "INSERT INTO block_raw (id, parent_id, content) VALUES ('{line}', 'sentinel:no_parent', 'c{}') \
                         ON CONFLICT(id) DO UPDATE SET content = excluded.content",
                        draw(3)
                    ),
                    3 => format!("DELETE FROM block_raw WHERE id = '{line}'"),
                    4 => format!("DELETE FROM {t} WHERE {lc} = '{line}'"),
                    5 => format!("DELETE FROM {t} WHERE {lc} = '{line}' AND {vc} = '{value}'"),
                    _ => format!(
                        "INSERT INTO {t} ({lc}, {vc}) SELECT id, '{value}' FROM block_raw WHERE id = '{line}' \
                         AND NOT EXISTS (SELECT 1 FROM {t} WHERE {lc} = '{line}' AND {vc} = '{value}')"
                    ),
                });
            }
            if !alone {
                todo.insert(0, "BEGIN".into());
                todo.push(if draw(6) == 0 { "ROLLBACK" } else { "COMMIT" }.into());
            }
            for sql in todo {
                db.exec(&sql);
                log.push(sql);
            }
            let (old, new, thin_rows) = (shown(&db, "block"), shown(&db, "block1"), shown(&db, "block2"));
            compared += 1;
            lines += old.len() as u64;
            with_edges += old.iter().filter(|r| !r.ends_with("[]|[]|[]|[]")).count() as u64;
            let mut bad = old != new || old != thin_rows;
            if step % 10 == 9 {
                let end = format!("_f{step}");
                let (f, f1, f2) = (format!("block{end}"), format!("block1{end}"), format!("block2{end}"));
                for sql in joined(&f, &end, &ALL).iter().chain(&one(&f1, &end)).chain(&thin(&f2, &end)) {
                    db.exec(sql);
                }
                fresh += 1;
                bad |= new != shown(&db, &f1) || old != shown(&db, &f) || old != shown(&db, &f2);
            }
            if bad {
                red += 1;
                if red <= 3 {
                    println!("DRAWN RED case={case} step={step}\n old={old:?}\n new={new:?}\n thin={thin_rows:?}\n log={log:?}");
                }
                break;
            }
        }
    }
    println!(
        "DRAWN cases={cases} compared={compared} with_fresh_views={fresh} lines={lines} \
         lines_with_edges={with_edges} red_cases={red}"
    );
}

fn main() {
    let short = std::env::args().nth(1).as_deref() == Some("short");
    let n: &[usize] = if short { &[1000] } else { &[1000, 8000] };
    let today = joined("block", "", &ALL);
    let mut thin_view = agg_views("", &ALL);
    thin_view.extend(thin("block", ""));
    let ways = [
        ("thin", thin_view),
        ("chain_lines", from_lines(chain("block"))),
        ("one", one("block", "")),
        ("one_over_aggs", one_over_aggs("block")),
        ("today_lines", from_lines(joined("block", "", &ALL))),
    ];
    // Like `one`, but the engine seeks an index on a view with UNION ALL too (switch in the patched copy only).
    let one_seek = from_lines(one("block", ""));
    println!("== part 1: the view of today");
    measure("today", &today, n);
    println!("== part 2: the ways to repair in SQL");
    for (name, views) in &ways {
        measure(name, views, n);
    }
    std::env::set_var("P0_COMPOUND", "1");
    measure("one_lines_engine", &one_seek, n);
    std::env::remove_var("P0_COMPOUND");
    println!("== part 3: drawn changes");
    drawn(if short { 5 } else { 300 });
    println!("== part 4: the smallest case");
    small();
    if short {
        return;
    }
    println!("== part 5: joins taken away");
    let some: [&[usize]; 10] = [
        &[],
        &[0],
        &[1],
        &[2],
        &[3],
        &[0, 1],
        &[1, 0],
        &[0, 1, 2],
        &[1, 2, 3],
        &[0, 2, 3],
    ];
    for edges in some {
        let name: Vec<&str> = edges.iter().map(|&e| EDGES[e].3).collect();
        measure(
            &format!("joins:{}", name.join("+")),
            &joined("block", "", edges),
            n,
        );
    }
    println!("== part 6: import");
    for (name, views) in std::iter::once(&("today", today)).chain(&ways) {
        for lines in [1000, 2000, 4000] {
            import(name, views, lines, lines);
        }
        import(name, views, 4000, 50);
    }
}
P0_END
cd "$D/turso/p0" || exit 5
echo "CELL build START $(date -u +%T)"
cargo build --release > "$D/build.log" 2>&1; rc=$?
echo "CELL build EXIT $rc $(date -u +%T)"
if [ $rc != 0 ]; then tail -5 "$D/build.log"; grep -aE -A12 '^error' "$D/build.log" | head -150; exit 3; fi
echo "CELL run START $(date -u +%T)"
RUST_BACKTRACE=1 ./target/release/p0 "${1:-full}"; rc=$?
echo "CELL run EXIT $rc $(date -u +%T)"
exit $rc
