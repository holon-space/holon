//! `SqlStore` against the tree the test typed: changes beside a second writer,
//! a write that fails in the middle, rows that nobody can read, and a new open
//! of the file after each step.

mod model;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Once;
use std::sync::Weak;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use holon_api::BlockWriteField;
use holon_api::EntityRef;
use holon_api::EntityUri;
use holon_api::InlineMark;
use holon_api::MarkSpan;
use holon_api::SystemClock;
use holon_api::TestClock;
use holon_api::Value;
use holon_api::block::Block;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::Expect;
use holon_file_sync::store_port::LineNow;
use holon_file_sync::store_port::PageView;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoreChange;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StorePort;
use holon_file_sync::store_port::StoreRefusal;
use holon_file_sync::store_port::StoreVersion;
use holon_file_sync::store_port::StoreView;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::store_port::WantedLine;
use holon_file_sync::store_port::Wants;
use holon_file_sync::types::ChangeNo;
use holon_file_sync_ports::loro_store::ProjectedRows;
use holon_file_sync_ports::sql_store::SqlStore;
use holon_turso::matview_manager::drop_named_view;
use holon_turso::matview_manager::reconcile_named_view;
use holon_turso::schema_module::SchemaModule;
use holon_turso::schema_modules::BlockSchemaModule;
use holon_turso::schema_modules::CoreSchemaModule;
use holon_turso::schema_modules::LinkSchemaModule;
use holon_turso::schema_modules::fixed_view_tables_sql;
use holon_turso::schema_modules::fixed_views;
use holon_turso::sql_utils::sql_statements;
use holon_turso::turso::DbHandle;
use holon_turso::turso::TursoBackend;
use holon_turso::turso::TxNext;
use model::Model;
use model::Outcome;
use model::POOL;
use model::Row;
use model::Spoiled;
use model::Tables;
use model::bare_block;
use model::has_backward;
use model::has_empty_link;
use model::loses_a_link;
use model::pool_id;
use model::raw_marks;
use model::root;
use model::set_field;
use model::starts_as_page;
use model::unheld;
use model::unset;
use model::uri;
use model::with_sets;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;
use tokio::sync::broadcast;
use tracing::Instrument;

use crate::setup::THREADS;
use crate::setup::copy_dir;
use crate::setup::run_side_by_side;

const COUNTS: &[&str] = &[
    "apply done",
    "apply done: the other writer was first",
    "apply done: the other writer was later",
    "apply stale",
    "apply stale: only by the other writer",
    "apply never: cycle",
    "apply never: page below",
    "apply never: no such document",
    "apply never: no value",
    "apply error after a break",
    "decided done",
    "decided done: a parent the view did not read",
    "decided done: the other writer was first",
    "decided done: the other writer was later",
    "decided stale: only by the other writer",
    "decided stale",
    "decided never: cycle",
    "decided never: page below",
    "decided never: no such document",
    "decided never: no value",
    "decided no change",
    "decided error after a break",
    "the root as a target: the caller stops, the store answers",
    "views compared",
    "line deleted",
    "line not held",
    "line elsewhere",
    "line here",
    "line not reachable",
    "page below shown",
    "rebuild: lines of the old life not deleted",
    "beside damage: a change is done",
    "beside damage: a change below the damaged block is done",
    "beside damage: a change of the damaged block is not done",
    "beside damage: a damaged page is shown below its parent",
    "beside damage: a damaged block above a page",
    "beside damage: a line is not loaded",
    "beside damage: a create next to a block at the root without a key",
    "beside damage: a move next to a block at the root without a key",
    "never: a create with a link without a length",
    "never: marks with a link without a length",
    "never: a create with a mark that ends before it starts",
    "never: marks with a mark that ends before it starts",
    "never: a create with a link behind the text",
    "never: marks with a link behind the text",
    "done: marks that touch",
    "done: marks that overlap",
    "done: marks written in another order",
    "done: a mark without a length goes",
    "done: a mark ends with a shorter text",
    "done: a link goes with its mark",
    "done: a link goes that another writer left behind the text",
    "done: a text got longer after a mark was cut",
    "done: a shorter text, then its marks",
    "done: marks, then their shorter text",
    "done: link found its page at the write",
    "done: link by name waits",
    "done: waiting link found a page",
    "done: link lost its target",
    "done: a former page went with its parent",
    "done: sibling with a new key has the new origin",
    "done: a row not written keeps its origin",
    "done: a changed row has the time of its change",
    "done: the same value again keeps the time",
    "done: a written row keeps its write_seq",
    "done: an expect of a field that the change does not write",
    "done: a block found its advice of the life before",
    "done: a list written in another order",
    "done: a list written with an id twice",
    "done: a list expected in another order",
    "done: a sub-tree expected with a list in another order",
    "writer: Content",
    "writer: Short",
    "writer: DeleteLeaf",
    "writer: Insert",
    "writer: Put",
    "writer: Tag",
    "writer: Property",
];

/// Each has to be written and to be expected with its value of now.
const FIELDS: [&str; 15] = [
    "content",
    "content_type",
    "source_language",
    "source_name",
    "marks",
    "collapsed",
    "widget_only",
    "block_type",
    "tags",
    "task_state",
    "p",
    "bag",
    "requires",
    "advice_suppressed",
    "contributes_to",
];

static SEEN: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());

/// The kinds that were not counted since the last call.
fn never_drawn() -> Vec<String> {
    let seen = std::mem::take(&mut *SEEN.lock().expect("counts"));
    for (c, n) in &seen {
        eprintln!("count {c}: {n}");
    }
    COUNTS
        .iter()
        .map(|c| c.to_string())
        .chain(
            FIELDS
                .iter()
                .flat_map(|f| [format!("done: {f} written"), format!("done: {f} expected")]),
        )
        .chain(
            Damage::ALL
                .iter()
                .map(|d| format!("damaged page: {}", d.name())),
        )
        .filter(|c| !seen.contains_key(c))
        .collect()
}

/// The versions the port gave, by life of the block table. The test knows
/// only "same life" and "another life", never the form of a version.
#[derive(Default)]
struct Lives {
    now: Option<String>,
    old: Vec<String>,
}

impl Lives {
    /// Learns the version of this life from a view that reads nothing.
    async fn learn(&mut self, store: &SqlStore) {
        let wants = Wants {
            pages: Vec::new(),
            lines: Vec::new(),
            known: None,
        };
        let v = store.view(&wants).await.expect("an empty view").version.0;
        match &self.now {
            Some(now) => assert_eq!(&v, now, "two versions in one life"),
            None => {
                assert!(!self.old.contains(&v), "{v} names an earlier life too");
                self.now = Some(v);
            }
        }
    }

    fn now(&self) -> &str {
        self.now.as_deref().expect("learned at the open")
    }

    fn next_life(&mut self) {
        self.old.push(self.now.take().expect("a life before"));
    }
}

/// A call that does not end is a red: the store must answer.
struct Ends(#[allow(dead_code)] std::sync::mpsc::Sender<()>);

impl Ends {
    fn in_time(what: String) -> Ends {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let waited = rx.recv_timeout(std::time::Duration::from_secs(60));
            if waited == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                eprintln!("HANG: {what} did not end in 60 s");
                std::process::abort()
            }
        });
        Ends(tx)
    }
}

fn count(name: &str) {
    *SEEN
        .lock()
        .expect("counts")
        .entry(name.to_string())
        .or_default() += 1;
}

/// A number that no other call gave: a trace, a text of a second writer.
fn fresh() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::Relaxed) + 1
}

/// The span of a caller in the trace `origin`.
fn call_span(origin: u128) -> tracing::Span {
    use opentelemetry::trace::SpanContext;
    use opentelemetry::trace::SpanId;
    use opentelemetry::trace::TraceContextExt;
    use opentelemetry::trace::TraceFlags;
    use opentelemetry::trace::TraceId;
    use tracing_opentelemetry::OpenTelemetrySpanExt;

    let span = tracing::info_span!(target: "sql_store_test", "call");
    span.set_parent(
        opentelemetry::Context::new().with_remote_span_context(SpanContext::new(
            TraceId::from(origin),
            SpanId::from(1),
            TraceFlags::SAMPLED,
            true,
            Default::default(),
        )),
    )
    .expect("the trace of a call");
    span
}

fn trace_calls() {
    use opentelemetry::trace::TracerProvider;
    use tracing_subscriber::Layer;
    use tracing_subscriber::layer::SubscriberExt;

    let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder().build();
    let layer = tracing_opentelemetry::layer()
        .with_tracer(provider.tracer("sql_store_test"))
        .with_filter(tracing_subscriber::filter::filter_fn(|m| {
            m.target() == "sql_store_test"
        }));
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layer))
        .expect("the one subscriber of the test");
}

fn origin_json(origin: u128) -> String {
    serde_json::json!({
        "Local": { "operation_id": "00000000000000aa", "trace_id": format!("{origin:032x}") }
    })
    .to_string()
}

/// Few, so that links by name find pages.
const TITLES: [&str; 3] = ["Plan", "Log", "Top"];

/// Draws the choices of one step from a fixed list of numbers.
struct Pick(Vec<u32>, usize);

impl Pick {
    fn n(&mut self, bound: usize) -> usize {
        assert!(bound > 0, "a pick among nothing");
        let v = self.0[self.1 % self.0.len()];
        self.1 += 1;
        v as usize % bound
    }
    fn of<T: Clone>(&mut self, xs: &[T]) -> T {
        xs[self.n(xs.len())].clone()
    }
    fn chance(&mut self, num: usize, den: usize) -> bool {
        self.n(den) < num
    }
    fn text(&mut self) -> String {
        if self.chance(1, 2) {
            return self.of(&TITLES).to_string();
        }
        let len = self.n(4);
        (0..len)
            .map(|_| self.of(&['a', 'b', ' ', '\n', 'é', '"', '\0']))
            .collect()
    }
}

#[derive(Debug, Clone)]
struct Case {
    order: Vec<&'static str>,
    present: Vec<(bool, u32)>,
    minted_keys: bool,
    steps: Vec<(u8, Vec<u32>)>,
}

fn case() -> impl Strategy<Value = Case> {
    (
        Just(POOL.to_vec()).prop_shuffle(),
        prop::collection::vec((prop::bool::weighted(0.8), any::<u32>()), POOL.len()),
        any::<bool>(),
        prop::collection::vec(
            (any::<u8>(), prop::collection::vec(any::<u32>(), 199)),
            1..8,
        ),
    )
        .prop_map(|(order, present, minted_keys, steps)| Case {
            order,
            present,
            minted_keys,
            steps,
        })
}

fn first_tree(case: &Case) -> Model {
    let mut m = Model::default();
    for (bare, (here, pick)) in case.order.iter().zip(&case.present) {
        if !*here {
            continue;
        }
        let id = pool_id(bare);
        let mut parents = vec![root()];
        parents.extend(m.present());
        let parent = parents[*pick as usize % parents.len()].clone();
        let content = if starts_as_page(&id) {
            TITLES[(pick >> 8) as usize % 3]
        } else {
            bare
        };
        let mut block = bare_block(&id, &parent, content);
        let mut k = Pick((0..29).map(|i| pick.rotate_left(5 * i)).collect(), 0);
        for _ in 0..k.n(5) {
            let (field, value) = draw_field(&mut k);
            if field != BlockWriteField::Marks {
                set_field(&mut block, &field, &value);
            }
        }
        if k.chance(1, 2) {
            block.advice_suppressed = vec![uri(&pool_id(k.of(&POOL)))];
        }
        // Without this, a run seldom expects one of them with its value of now.
        block.collapsed |= k.chance(1, 3);
        block.widget_only |= k.chance(1, 3);
        if k.chance(1, 3) {
            block
                .properties
                .insert("task_state".to_string(), Value::String("TODO".to_string()));
        }
        m.add_last(block, fresh().into(), i64::from(pick % 4));
    }
    m
}

/// The sort keys of the first tree. Not minted: one key for all, so the order
/// is the order of the ids, and the port must give keys before it can insert.
fn first_keys(m: &mut Model, minted: bool) -> BTreeMap<String, String> {
    let mut keys = BTreeMap::new();
    for list in m.kids.values_mut() {
        if minted {
            let minted = holon_core::fractional_index::gen_n_keys(list.len()).expect("keys");
            keys.extend(list.iter().cloned().zip(minted));
        } else {
            list.sort();
            keys.extend(list.iter().map(|id| (id.clone(), "A0".to_string())));
        }
    }
    keys
}

async fn seed(db: &DbHandle, m: &Model, keys: &BTreeMap<String, String>) {
    let mut order = vec![root()];
    let mut at = 0;
    while at < order.len() {
        order.extend(m.kids[&order[at]].iter().cloned());
        at += 1;
    }
    let tables = m.tables();
    for id in order.into_iter().skip(1) {
        let row = &tables.rows[&id];
        let mut names = vec!["id", "sort_key", "_change_origin"];
        let mut values = vec![text(&id), text(&keys[&id]), text(&origin_json(row.origin))];
        for (name, value) in &row.columns {
            names.push(name);
            values.push(value.as_deref().map_or(turso::Value::Null, text));
        }
        let marks: Vec<String> = (1..=names.len()).map(|i| format!("?{i}")).collect();
        db.execute(
            &format!(
                "INSERT INTO block_raw ({}) VALUES ({})",
                names.join(", "),
                marks.join(", ")
            ),
            values,
        )
        .await
        .expect("seed a block");
        for (table, target) in &row.edges {
            db.execute(
                &format!("INSERT INTO {table} VALUES (?1, ?2)"),
                vec![text(&id), text(target)],
            )
            .await
            .expect("seed an edge");
        }
    }
}

fn text(s: &str) -> turso::Value {
    turso::Value::Text(s.to_string())
}

/// The tables, read without the port, and the sort key of each row.
async fn on_disk(db: &DbHandle) -> (Tables, BTreeMap<String, String>) {
    const COLUMNS: [&str; 14] = [
        "parent_id",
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
        "write_seq",
    ];
    let get = |row: &holon_api::StorageEntity, c: &str| match row.get(c) {
        Some(Value::String(v)) => Some(v.clone()),
        Some(Value::Null) => None,
        other => panic!("{c} of {row:?} is {other:?}"),
    };
    let s = |row: &holon_api::StorageEntity, c: &str| get(row, c).expect("a text");
    let read = async |sql: String| {
        db.query_positional(&sql, Vec::new())
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
    };
    // As text: a read by the name of the column would parse it.
    let columns = COLUMNS.map(|c| format!("'' || {c} AS c_{c}")).join(", ");
    let rows = read(format!(
        "SELECT id AS row_id, sort_key AS row_key, '' || _change_origin AS row_origin, {columns} \
         FROM block_raw WHERE id <> 'sentinel:no_parent' ORDER BY parent_id, sort_key, id"
    ))
    .await;
    let mut t = Model::default().tables();
    let mut keys = BTreeMap::new();
    for row in &rows {
        let id = s(row, "row_id");
        let origin: serde_json::Value =
            serde_json::from_str(&s(row, "row_origin")).expect("an origin is JSON");
        let local = &origin["Local"];
        assert!(local["operation_id"].is_string(), "{id} has {origin}");
        let trace = local["trace_id"].as_str().expect("a trace");
        let columns: BTreeMap<String, Option<String>> = COLUMNS
            .iter()
            .map(|c| (c.to_string(), get(row, &format!("c_{c}"))))
            .collect();
        let parent = columns["parent_id"].clone().expect("a parent");
        t.rows.insert(
            id.clone(),
            Row {
                columns,
                edges: BTreeSet::new(),
                origin: u128::from_str_radix(trace, 16).expect("a trace is hex"),
            },
        );
        keys.insert(id.clone(), s(row, "row_key"));
        t.kids.entry(id.clone()).or_default();
        t.kids.entry(parent).or_default().push(id);
    }
    for (table, from, to) in [
        ("block_tags", "block_id", "tag"),
        ("block_requires", "block_id", "required_id"),
        ("advice_suppressed", "anchor_id", "lesson_id"),
        ("block_contributes_to", "block_id", "target_id"),
    ] {
        for row in read(format!("SELECT {from} AS f, {to} AS t FROM {table}")).await {
            let (of, to) = (s(&row, "f"), s(&row, "t"));
            match t.rows.get_mut(&of) {
                Some(r) => {
                    r.edges.insert((table.to_string(), to));
                }
                None if table == "advice_suppressed" => {
                    t.kept_advice.insert((of, to));
                }
                None => panic!("{table} holds {row:?} of no block"),
            }
        }
    }
    for row in read(
        "SELECT source_block_id AS f, target AS t, kind AS k, resolved_id AS r FROM block_links"
            .to_string(),
    )
    .await
    {
        t.links
            .insert((s(&row, "f"), s(&row, "t"), s(&row, "k")), get(&row, "r"));
    }
    (t, keys)
}

pub struct Db {
    backend: TursoBackend,
    pub handle: DbHandle,
    file: Weak<turso_core::Database>,
}

pub async fn open_file(path: &Path) -> Db {
    let db = TursoBackend::open_database(path).expect("open the database file");
    let file = Arc::downgrade(&db);
    let (backend, handle) = TursoBackend::new(db, broadcast::channel(64).0).expect("backend");
    Db {
        backend,
        handle,
        file,
    }
}

/// Ends the hold on the file and opens it again: the end of the process.
async fn reopen(db: Db, path: &Path) -> Db {
    db.handle.shutdown().await.expect("shutdown");
    let Db {
        backend,
        handle,
        file,
    } = db;
    drop(handle);
    drop(backend);
    while file.strong_count() > 0 {
        tokio::task::yield_now().await;
    }
    let db = open_file(path).await;
    schema(&db.handle).await;
    db
}

/// A write of another writer, put into the queue of the store now: it runs
/// before every command that is sent after it. `no`: its trace, and its text.
#[derive(Debug, Clone)]
struct Writer {
    no: u64,
    id: String,
    what: What,
    /// Sent by a task that has used up its tokio budget.
    spent: bool,
}

#[derive(Debug, Clone)]
enum What {
    /// As the editor: the counter goes up.
    Content,
    /// The same, with a text that ends before most marks start.
    Short,
    DeleteLeaf,
    /// Last below the parent.
    Insert(String),
    /// Last below the parent, which can be the one of now.
    Put(String),
    /// The row of the block stays as it is.
    Tag(&'static str, bool),
    Property,
}

const LAST_KEY: &str =
    "COALESCE((SELECT max(sort_key) FROM block_raw WHERE parent_id = ?3), 'a0') || 'z'";

impl Writer {
    fn word(&self) -> String {
        match self.what {
            What::Short => "w".to_string(),
            _ => format!("w{}", self.no),
        }
    }

    fn sql(&self) -> (String, Vec<turso::Value>) {
        let id = text(&self.id);
        let origin = text(&origin_json(self.no.into()));
        let word = text(&self.word());
        match &self.what {
            What::Content | What::Short => (
                "UPDATE block_raw SET content = ?3, write_seq = write_seq + 1, _change_origin = ?2 \
                 WHERE id = ?1"
                    .to_string(),
                vec![id, origin, word],
            ),
            What::DeleteLeaf => (
                "DELETE FROM block_raw WHERE id = ?1".to_string(),
                vec![id],
            ),
            What::Insert(parent) => (
                format!(
                    "INSERT INTO block_raw (id, _change_origin, parent_id, sort_key, content, \
                     created_at, updated_at) VALUES (?1, ?2, ?3, {LAST_KEY}, ?4, 5, 7)"
                ),
                vec![id, origin, text(parent), word],
            ),
            What::Put(parent) => (
                format!(
                    "UPDATE block_raw SET parent_id = ?3, sort_key = {LAST_KEY}, \
                     _change_origin = ?2 WHERE id = ?1 AND ?3 NOT IN (WITH RECURSIVE down(id) AS \
                     (SELECT id FROM block_raw WHERE id = ?1 UNION SELECT c.id FROM block_raw c \
                     JOIN down d ON c.parent_id = d.id) SELECT id FROM down)"
                ),
                vec![id, origin, text(parent)],
            ),
            What::Tag(tag, true) => (
                "INSERT OR IGNORE INTO block_tags (block_id, tag) VALUES (?1, ?2)".to_string(),
                vec![id, text(tag)],
            ),
            What::Tag(tag, false) => (
                "DELETE FROM block_tags WHERE block_id = ?1 AND tag = ?2".to_string(),
                vec![id, text(tag)],
            ),
            What::Property => (
                "UPDATE block_raw SET properties = json_object('p', ?3), property_kinds = NULL, \
                 _change_origin = ?2 WHERE id = ?1"
                    .to_string(),
                vec![id, origin, word],
            ),
        }
    }

    /// Sends the write without waiting for it.
    fn send(&self, db: &DbHandle) {
        let (sql, params) = self.sql();
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        if self.spent {
            let mut n = 0;
            while tokio::task::coop::has_budget_remaining() {
                let _ = std::pin::pin!(tokio::task::coop::consume_budget())
                    .as_mut()
                    .poll(&mut cx);
                n += 1;
                assert!(n < 1000, "the budget does not end");
            }
        }
        // Unconstrained: with the budget spent, a constrained poll returns
        // Pending before it sends. Pending here: sent, nobody waits for it.
        let mut write = std::pin::pin!(tokio::task::unconstrained(db.execute(&sql, params)));
        let _ = write.as_mut().poll(&mut cx);
    }

    /// Whether this state takes the write: it is drawn before the change, and
    /// can run after it.
    fn fits(&self, m: &Model) -> bool {
        match &self.what {
            What::Insert(parent) => !m.nodes.contains_key(&self.id) && m.here(parent),
            What::DeleteLeaf => m.kids.get(&self.id).is_some_and(Vec::is_empty),
            What::Put(parent) => {
                m.nodes.contains_key(&self.id) && m.here(parent) && !m.below(parent, &self.id)
            }
            _ => m.nodes.contains_key(&self.id),
        }
    }

    /// The tree after the write.
    fn apply(&self, m: &Model) -> Model {
        let mut m = m.clone();
        if !self.fits(&m) {
            return m;
        }
        let id = self.id.as_str();
        let word = self.word();
        let origin = u128::from(self.no);
        match &self.what {
            What::Insert(parent) => {
                let mut block = bare_block(id, parent, &word);
                block.tags = Default::default();
                m.add_last(block, origin, 0);
            }
            What::DeleteLeaf => {
                m.take_from_parent(id);
                m.nodes.remove(id);
                m.kids.remove(id);
            }
            What::Put(parent) => {
                m.take_from_parent(id);
                m.kids.get_mut(parent).expect("parent").push(id.to_string());
                let n = m.nodes.get_mut(id).expect("node");
                n.block.parent_id = uri(parent);
                n.origin = origin;
            }
            What::Content | What::Short => {
                let n = m.nodes.get_mut(id).expect("node");
                n.block.content = word;
                n.write_seq += 1;
                n.origin = origin;
            }
            What::Property => {
                let n = m.nodes.get_mut(id).expect("node");
                n.block.properties = [("p".to_string(), Value::String(word))].into();
                n.origin = origin;
            }
            What::Tag(tag, on) => {
                let block = &mut m.nodes.get_mut(id).expect("node").block;
                let mut tags: BTreeSet<String> = block.tags.to_vec().into_iter().collect();
                if *on {
                    tags.insert(tag.to_string());
                } else {
                    tags.remove(*tag);
                }
                block.tags = holon_api::Tags::from_tag_iter(tags);
            }
        }
        m
    }

    fn count(&self) {
        count(match self.what {
            What::Content => "writer: Content",
            What::Short => "writer: Short",
            What::DeleteLeaf => "writer: DeleteLeaf",
            What::Insert(_) => "writer: Insert",
            What::Put(_) => "writer: Put",
            What::Tag(..) => "writer: Tag",
            What::Property => "writer: Property",
        });
    }
}

/// The blocks with a row in the table of links.
fn with_links(m: &Model) -> Vec<String> {
    let ids: BTreeSet<String> = m.links.keys().map(|(id, _, _)| id.clone()).collect();
    ids.into_iter().collect()
}

/// A writer, often of a row that `change` names. A link left by a deleted
/// block can draw one that finds no row.
fn draw_writer(m: &Model, k: &mut Pick, change: &StoreChange) -> Option<Writer> {
    let mut texts = with_links(m);
    texts.retain(|id| {
        change.writes.iter().any(|w| {
            matches!(w, BlockWrite::SetField { block, field: BlockWriteField::Content, .. }
                if block.as_str() == id)
        })
    });
    if !texts.is_empty() && k.chance(1, 2) {
        return Some(Writer {
            no: fresh(),
            id: k.of(&texts),
            what: What::Short,
            spent: k.chance(1, 3),
        });
    }
    let mut named: Vec<EntityUri> = Vec::new();
    for (_, e) in &change.expects {
        named.push(match e {
            Expect::Field { block, .. } | Expect::Place { block, .. } => block.clone(),
            Expect::Absent(id) => id.clone(),
            Expect::Subtree { blocks, .. } => blocks[k.n(blocks.len())].block.id.clone(),
        });
    }
    for w in &change.writes {
        match w {
            BlockWrite::Create { block, .. } => {
                named.extend([block.block.id.clone(), block.place.parent.clone()])
            }
            BlockWrite::Move { block, place } => {
                named.extend([block.clone(), place.parent.clone()])
            }
            BlockWrite::SetField { block, .. } | BlockWrite::Delete(block) => {
                named.push(block.clone())
            }
        }
    }
    named.retain(|id| !id.is_no_parent());
    let id = if !named.is_empty() && k.chance(2, 3) {
        k.of(&named).as_str().to_string()
    } else {
        pool_id(k.of(&POOL))
    };
    let mut parents = vec![root()];
    parents.extend(m.present());
    let what = if m.nodes.contains_key(&id) {
        match k.n(6) {
            0 => What::Content,
            1 => What::DeleteLeaf,
            2 => What::Put(k.of(&parents)),
            3 => What::Put(m.parent(&id)),
            4 => {
                let tag = k.of(&["Page", "x"]);
                What::Tag(tag, !m.nodes[&id].block.tags.contains(tag))
            }
            _ => What::Property,
        }
    } else {
        What::Insert(k.of(&parents))
    };
    let writer = Writer {
        no: fresh(),
        id,
        what,
        spent: k.chance(1, 3),
    };
    writer.fits(m).then_some(writer)
}

/// What a change may name: the present ids, or any of the pool.
struct Scope {
    targets: Vec<String>,
    parents: Vec<String>,
    new_ids: Vec<String>,
}

impl Scope {
    fn all(m: &Model, k: &mut Pick) -> Scope {
        let pool: Vec<String> = POOL.iter().map(|b| pool_id(b)).collect();
        let present = m.present();
        let targets = if !present.is_empty() && k.chance(4, 5) {
            present.clone()
        } else {
            pool.clone()
        };
        let mut parents = vec![root()];
        parents.extend(if k.chance(9, 10) {
            present
        } else {
            pool.clone()
        });
        let free: Vec<String> = pool.iter().filter(|id| !m.here(id)).cloned().collect();
        Scope {
            targets,
            parents,
            new_ids: if k.chance(5, 6) { free } else { pool },
        }
    }
}

fn draw_place(m: &Model, k: &mut Pick, scope: &Scope, moving: Option<&str>) -> Place {
    let parent = k.of(&scope.parents);
    let kids: Vec<String> = m
        .kids
        .get(&parent)
        .map(|l| {
            l.iter()
                .filter(|x| Some(x.as_str()) != moving)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let after = if !kids.is_empty() && k.chance(2, 3) {
        Some(k.of(&kids))
    } else if scope.new_ids.is_empty() || k.chance(9, 10) {
        None
    } else {
        Some(k.of(&scope.new_ids)).filter(|a| Some(a.as_str()) != moving)
    };
    Place {
        parent: uri(&parent),
        after: after.map(|a| uri(&a)),
    }
}

fn link(target: EntityRef) -> InlineMark {
    InlineMark::Link {
        target,
        label: "l".to_string(),
    }
}

fn link_to(name: &str) -> InlineMark {
    link(EntityRef::Name { name: name.into() })
}

/// In any order; two can touch or overlap, and few have no length or end before
/// they start.
fn draw_marks(k: &mut Pick) -> Vec<MarkSpan> {
    (0..k.n(4))
        .map(|_| {
            let mark = match k.n(7) {
                0 => InlineMark::Bold,
                1 => link(EntityRef::External {
                    url: "https://example.org".into(),
                }),
                2 => link(EntityRef::Scheme {
                    raw: pool_id(k.of(&POOL)),
                }),
                3 | 4 => link_to(k.of(&TITLES)),
                _ => link_to(k.of(&["Top/Plan", "Log/Plan", "Plan/Log", "x/", "a b", "Plan "])),
            };
            let start = k.n(7);
            let end = match k.n(24) {
                0 | 1 => start,
                2 => start.saturating_sub(1),
                _ => start + 1 + k.n(4),
            };
            MarkSpan { start, end, mark }
        })
        .collect()
}

const FLOATS: [f64; 7] = [1.0, -0.0, 0.1, 1e300, 1.0, f64::NAN, f64::NEG_INFINITY];

/// A text of another length for a block, with new marks in the same change, or
/// without them.
fn draw_text_and_marks(k: &mut Pick, block: &str) -> Vec<BlockWrite> {
    let set = |field: BlockWriteField, value: String| BlockWrite::SetField {
        block: uri(block),
        field,
        value: Some(Value::String(value)),
    };
    let content = k.of(&["", "so", "some", "some bold words"]).to_string();
    let content = set(BlockWriteField::Content, content);
    let marks = set(
        BlockWriteField::Marks,
        holon_api::marks_to_json(&draw_marks(k)),
    );
    match k.n(4) {
        0 => vec![content, marks],
        1 => vec![marks, content],
        2 => vec![marks],
        _ => vec![content],
    }
}

fn draw_field(k: &mut Pick) -> (BlockWriteField, Option<Value>) {
    let name = if k.chance(1, 3) {
        k.of(&["marks", "marks", "content", "tags"])
    } else {
        k.of(&FIELDS)
    };
    let field = BlockWriteField::parse(name).expect("a field");
    let text = |s: &str| Some(Value::String(s.to_string()));
    let value = match field {
        BlockWriteField::Content => k.chance(11, 12).then(|| Value::String(k.text())),
        BlockWriteField::ContentType => text(k.of(&["text", "source", "image", "text", "bogus"])),
        BlockWriteField::SourceLanguage => k.of(&[None, text("python"), text("holon_prql")]),
        BlockWriteField::SourceName => k.chance(2, 3).then(|| Value::String(k.text())),
        BlockWriteField::Marks => k
            .chance(5, 6)
            .then(|| Value::String(holon_api::marks_to_json(&draw_marks(k)))),
        BlockWriteField::Collapsed | BlockWriteField::WidgetOnly => k.of(&[
            None,
            Some(Value::Boolean(false)),
            Some(Value::Boolean(true)),
        ]),
        BlockWriteField::BlockType => {
            k.of(&[None, Some(Value::Null), text("person"), text("project")])
        }
        BlockWriteField::Tags => {
            let tags: Vec<Value> = ["Page", "x", "y"]
                .iter()
                .filter(|_| k.chance(1, 2))
                .map(|t| Value::String(t.to_string()))
                .collect();
            (!tags.is_empty() || k.chance(1, 2)).then_some(Value::Array(tags))
        }
        BlockWriteField::TaskState => k.of(&[None, text("TODO"), text("DONE")]),
        BlockWriteField::Property(_) if field.as_str() == "bag" => k.chance(3, 4).then(|| {
            let object = |entries: Vec<(&str, Value)>| {
                Value::Object(
                    entries
                        .into_iter()
                        .map(|(n, v)| (n.to_string(), v))
                        .collect(),
                )
            };
            let inner = object(vec![
                (
                    "z",
                    if k.chance(1, 3) {
                        Value::Float(k.of(&FLOATS))
                    } else {
                        Value::Integer(k.n(3) as i64)
                    },
                ),
                ("a", Value::Boolean(true)),
            ]);
            object(vec![
                ("y", inner.clone()),
                ("b", inner),
                ("m", Value::String(k.text())),
            ])
        }),
        BlockWriteField::Property(_)
            if ["requires", "advice_suppressed", "contributes_to"].contains(&field.as_str()) =>
        {
            let ids: Vec<Value> = (0..k.n(4))
                .map(|_| Value::String(pool_id(k.of(&POOL))))
                .collect();
            (!ids.is_empty() || k.chance(1, 2)).then_some(Value::Array(ids))
        }
        BlockWriteField::Property(_) => match k.n(7) {
            6 => Some(Value::Json(r#"[1,{"a":null}]"#.to_string())),
            0 => None,
            4 => Some(Value::Null),
            5 => Some(Value::Float(k.of(&FLOATS))),
            1 => Some(Value::Integer(k.n(3) as i64)),
            2 => Some(Value::DateTime("2026-08-22T10:00:00Z".to_string())),
            _ => Some(Value::String(k.text())),
        },
    };
    (field, value)
}

fn draw_change(m: &Model, k: &mut Pick, scope: &Scope) -> StoreChange {
    let mut expects = Vec::new();
    for _ in 0..k.n(3) {
        let kind = k.of(&[0, 0, 0, 0, 1, 2, 3]);
        if kind == 2 || scope.targets.is_empty() {
            if !scope.new_ids.is_empty() {
                expects.push(Expect::Absent(uri(&k.of(&scope.new_ids))));
            }
            continue;
        }
        let t = k.of(&scope.targets);
        let here = m.nodes.contains_key(&t);
        if kind == 1 && !here && scope.parents.is_empty() {
            continue;
        }
        expects.push(match kind {
            0 => {
                let (mut field, value) = draw_field(k);
                if here && k.chance(2, 3) {
                    // The first two are set in every block.
                    let filled: Vec<BlockWriteField> = FIELDS[2..]
                        .iter()
                        .map(|f| BlockWriteField::parse(f).expect("a field"))
                        .filter(|f| m.field(&t, f).is_some())
                        .collect();
                    let rare: Vec<BlockWriteField> = filled
                        .iter()
                        .filter(|f| {
                            ["collapsed", "widget_only", "source_name", "task_state"]
                                .contains(&f.as_str())
                        })
                        .cloned()
                        .collect();
                    if !rare.is_empty() && k.chance(1, 2) {
                        field = k.of(&rare);
                    } else if !filled.is_empty() {
                        field = k.of(&filled);
                    }
                }
                let mut value = if here && k.chance(9, 10) {
                    m.field(&t, &field)
                } else {
                    value
                };
                if let Some(Value::Array(items)) = &mut value
                    && field != BlockWriteField::Tags
                    && k.chance(1, 2)
                {
                    items.reverse();
                }
                Expect::Field {
                    block: uri(&t),
                    field,
                    value,
                }
            }
            1 => Expect::Place {
                block: uri(&t),
                place: if here && (scope.parents.is_empty() || k.chance(2, 3)) {
                    m.place(&t)
                } else {
                    draw_place(m, k, scope, Some(&t))
                },
            },
            _ if !here => Expect::Subtree {
                blocks: vec![StoredBlock {
                    block: bare_block(&t, &root(), "new"),
                    place: m.place_or_root(),
                }],
                pages: Vec::new(),
            },
            _ => {
                let (ids, below) = m.parts(&t);
                let mut blocks: Vec<StoredBlock> = ids.iter().map(|i| m.stored(i)).collect();
                let mut pages = m.page_belows(&below);
                match k.n(4) {
                    0 => {
                        let i = k.n(blocks.len());
                        blocks[i].block.content.push('x');
                    }
                    1 => {
                        pages.pop();
                    }
                    2 => {
                        for b in &mut blocks {
                            b.block.requires.reverse();
                            b.block.contributes_to.reverse();
                        }
                    }
                    _ => {}
                }
                Expect::Subtree { blocks, pages }
            }
        });
    }
    let mut writes = Vec::new();
    if k.chance(1, 10) {
        let with_page: Vec<String> = m
            .present()
            .into_iter()
            .filter(|id| !m.parts(id).1.is_empty())
            .collect();
        if !with_page.is_empty() {
            writes = delete_with_its_pages(m, &k.of(&with_page));
        }
    }
    if let Some((id, lesson)) = m.kept_advice.first()
        && k.chance(1, 2)
    {
        let mut block = bare_block(id, &root(), "back");
        if k.chance(1, 2) {
            block.advice_suppressed = vec![uri(lesson)];
        }
        writes.push(BlockWrite::Create {
            block: Box::new(StoredBlock {
                block,
                place: m.place_or_root(),
            }),
            moved_from: None,
        });
    }
    if k.chance(1, 5) {
        writes.extend(page_that_a_link_waits_for(m, k));
    }
    if !m.nodes.is_empty() && k.chance(1, 4) {
        let block = k.of(&m.present());
        writes.extend(draw_text_and_marks(k, &block));
    }
    let linked = with_links(m);
    if !linked.is_empty() && k.chance(1, 4) {
        writes.push(BlockWrite::SetField {
            block: uri(&k.of(&linked)),
            field: BlockWriteField::Content,
            value: Some(Value::String(k.text())),
        });
    }
    for _ in 0..k.n(4) {
        let kind = if m.nodes.is_empty() {
            0
        } else {
            k.of(&[0, 1, 1, 1, 1, 2, 3])
        };
        if kind == 0 || scope.targets.is_empty() {
            if scope.new_ids.is_empty() || scope.parents.is_empty() {
                continue;
            }
            let id = k.of(&scope.new_ids);
            let place = draw_place(m, k, scope, None);
            let mut block = bare_block(&id, place.parent.as_str(), &k.text());
            for _ in 0..k.n(5) {
                let (field, value) = draw_field(k);
                if !set_field(&mut block, &field, &value)
                    && matches!(field, BlockWriteField::Property(_))
                    && unheld(&block).is_none()
                {
                    let value = value.expect("a value that no field holds");
                    block.properties.insert(field.as_str().to_string(), value);
                }
            }
            let mut ids =
                || -> Vec<EntityUri> { (0..k.n(4)).map(|_| uri(&pool_id(k.of(&POOL)))).collect() };
            block.requires = ids();
            block.advice_suppressed = ids();
            block.contributes_to = ids();
            if k.chance(1, 3) {
                block.marks = Some(draw_marks(k));
            }
            writes.push(BlockWrite::Create {
                block: Box::new(StoredBlock { block, place }),
                moved_from: None,
            });
            continue;
        }
        if kind == 2 && scope.parents.is_empty() {
            continue;
        }
        let t = k.of(&scope.targets);
        writes.push(match kind {
            1 => {
                let (field, value) = draw_field(k);
                BlockWrite::SetField {
                    block: uri(&t),
                    field,
                    value,
                }
            }
            2 => BlockWrite::Move {
                block: uri(&t),
                place: draw_place(m, k, scope, Some(&t)),
            },
            _ => BlockWrite::Delete(uri(&t)),
        });
    }
    StoreChange {
        doc: if k.chance(1, 30) {
            StoreDoc::Layout
        } else {
            StoreDoc::Global
        },
        expects: expects.into_iter().map(|e| (StoreDoc::Global, e)).collect(),
        writes,
    }
}

impl Model {
    fn place_or_root(&self) -> Place {
        Place {
            parent: EntityUri::no_parent(),
            after: None,
        }
    }
}

/// Gives a page the title that a link by name waits for.
fn page_that_a_link_waits_for(m: &Model, k: &mut Pick) -> Option<BlockWrite> {
    let waits: Vec<String> = m
        .links
        .iter()
        .filter(|((_, _, kind), to)| kind == "page" && to.is_none())
        .filter_map(|((_, target, _), _)| target.rsplit('/').next())
        .filter(|title| !title.is_empty())
        .map(ToString::to_string)
        .collect();
    let free: Vec<&str> = POOL
        .into_iter()
        .filter(|b| b.starts_with('p') && !m.here(&pool_id(b)))
        .collect();
    let pages: Vec<String> = m.present().into_iter().filter(|p| m.is_page(p)).collect();
    if waits.is_empty() {
        return None;
    }
    let title = k.of(&waits);
    if !free.is_empty() && (pages.is_empty() || k.chance(1, 2)) {
        let block = bare_block(&pool_id(k.of(&free)), &root(), &title);
        return Some(BlockWrite::Create {
            block: Box::new(StoredBlock {
                block,
                place: m.place_or_root(),
            }),
            moved_from: None,
        });
    }
    (!pages.is_empty()).then(|| BlockWrite::SetField {
        block: uri(&k.of(&pages)),
        field: BlockWriteField::Content,
        value: Some(Value::String(title)),
    })
}

/// Takes the tag from each page below `top`, then deletes `top`.
fn delete_with_its_pages(m: &Model, top: &str) -> Vec<BlockWrite> {
    let mut m = m.clone();
    let mut writes = Vec::new();
    while let Some(page) = m.parts(top).1.first().cloned() {
        writes.push(BlockWrite::SetField {
            block: uri(&page),
            field: BlockWriteField::Tags,
            value: None,
        });
        m.nodes.get_mut(&page).expect("node").block.tags = Default::default();
    }
    writes.push(BlockWrite::Delete(uri(top)));
    writes
}

/// What a view is asked for; the version it knows is known only in the run.
#[derive(Debug, Clone)]
struct Asked {
    pages: Vec<EntityUri>,
    lines: Vec<WantedLine>,
    known: Base,
}

#[derive(Debug, Clone, Copy)]
enum Base {
    Unknown,
    OtherStore,
    OldLife,
    Now,
}

impl Asked {
    fn wants(&self, lives: &Lives) -> Wants {
        Wants {
            pages: self.pages.clone(),
            lines: self.lines.clone(),
            known: match self.known {
                Base::Unknown => None,
                Base::OtherStore => Some(StoreVersion("loro:another-store".into())),
                Base::OldLife => Some(StoreVersion(
                    lives.old.last().expect("a life before").clone(),
                )),
                Base::Now => Some(StoreVersion(lives.now().into())),
            },
        }
    }
}

fn draw_asked(k: &mut Pick, lives: &Lives) -> Asked {
    let pages: Vec<EntityUri> = POOL[..3]
        .iter()
        .filter(|_| k.chance(1, 2))
        .map(|b| uri(&pool_id(b)))
        .collect();
    let lines = (0..k.n(4))
        .map(|_| WantedLine {
            line: uri(&pool_id(POOL[k.n(POOL.len())])),
            in_base: k.chance(3, 4),
        })
        .fold(Vec::<WantedLine>::new(), |mut v, l| {
            if !v.iter().any(|x| x.line == l.line) {
                v.push(l);
            }
            v
        });
    let known = match k.n(6) {
        0 => Base::Unknown,
        1 => Base::OtherStore,
        2 if !lives.old.is_empty() => Base::OldLife,
        _ => Base::Now,
    };
    Asked {
        pages,
        lines,
        known,
    }
}

/// Whether the other writer writes before the change or after it. `Later`: the
/// write is sent while the store holds what the change is decided on.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Turn {
    First,
    Later,
}

#[derive(Debug, Clone)]
enum Step {
    Apply {
        change: StoreChange,
        writer: Option<(Turn, Writer)>,
        /// The statement before which the write fails.
        broken: Option<usize>,
    },
    Decided {
        asked: Asked,
        change: Option<StoreChange>,
        writer: Option<(Turn, Writer)>,
        broken: Option<usize>,
    },
    RootTarget {
        asked: Asked,
        change: StoreChange,
        decided: bool,
    },
    /// A change while a row is damaged.
    Damaged {
        damage: Damage,
        /// The block with the damage.
        at: String,
        asked: Asked,
        change: StoreChange,
        decided: bool,
        broken: Option<usize>,
    },
    Rebuild,
}

fn every_id(known: Base) -> Asked {
    Asked {
        pages: POOL[..3].iter().map(|b| uri(&pool_id(b))).collect(),
        lines: POOL
            .iter()
            .map(|b| WantedLine {
                line: uri(&pool_id(b)),
                in_base: true,
            })
            .collect(),
        known,
    }
}

/// A row as no writer of the app leaves it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Damage {
    ContentType,
    /// No JSON.
    Properties,
    /// JSON, but no object.
    PropertyList,
    PropertyKinds,
    Marks,
    BlockType,
    /// A column of `block_raw` with a value of another type.
    WrongType(&'static str),
    /// The same in a table with one row for each value.
    WrongEdge(&'static str, &'static str),
    ItsOwnParent,
    /// The parent is below the block.
    Circle,
    NoParent,
}

/// What a call may answer beside damage.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Fate {
    /// As if nothing were damaged.
    AsAlways,
    /// The change needs a value that nobody can read.
    NotDone,
    /// An error, or as always.
    Either,
}

impl Damage {
    const ALL: &[Damage] = &[
        Damage::ContentType,
        Damage::Properties,
        Damage::PropertyList,
        Damage::PropertyKinds,
        Damage::Marks,
        Damage::BlockType,
        Damage::WrongType("parent_id"),
        Damage::WrongType("sort_key"),
        Damage::WrongType("content"),
        Damage::WrongType("content_type"),
        Damage::WrongType("source_language"),
        Damage::WrongType("source_name"),
        Damage::WrongType("properties"),
        Damage::WrongType("property_kinds"),
        Damage::WrongType("marks"),
        Damage::WrongType("collapsed"),
        Damage::WrongType("widget_only"),
        Damage::WrongType("block_type"),
        Damage::WrongType("created_at"),
        Damage::WrongType("updated_at"),
        Damage::WrongEdge("block_tags", "tag"),
        Damage::WrongEdge("block_requires", "required_id"),
        Damage::WrongEdge("advice_suppressed", "lesson_id"),
        Damage::WrongEdge("block_contributes_to", "target_id"),
        Damage::ItsOwnParent,
        Damage::Circle,
        Damage::NoParent,
    ];

    fn name(self) -> String {
        format!("{self:?}")
    }

    fn spoiled(self, m: &Model, at: &str) -> Spoiled {
        let gone = m.subtree(at);
        match self {
            Damage::ItsOwnParent | Damage::NoParent | Damage::WrongType("parent_id") => {
                Spoiled::Tree {
                    circle: self == Damage::ItsOwnParent,
                    gone,
                    cause: vec![at.to_string()],
                }
            }
            Damage::Circle => {
                let last = &gone[1];
                let mut cause = m.above(last);
                cause.retain(|id| gone.contains(id));
                cause.push(last.clone());
                Spoiled::Tree {
                    circle: true,
                    gone,
                    cause,
                }
            }
            _ => Spoiled::Row {
                id: at.to_string(),
                column: self.column(m, at).0,
            },
        }
    }

    /// The column with the damage and what stands in it.
    fn column(self, m: &Model, at: &str) -> (&'static str, turso::Value) {
        let (column, bad) = match self {
            Damage::WrongEdge(_, column) => return (column, turso::Value::Blob(vec![0xff])),
            Damage::WrongType(column) => {
                let number = ["collapsed", "widget_only", "created_at", "updated_at"];
                let bad = if number.contains(&column) {
                    text("no")
                } else {
                    turso::Value::Blob(vec![0xff])
                };
                return (column, bad);
            }
            Damage::ContentType => ("content_type", "bogus".into()),
            Damage::Properties => ("properties", "{ no".into()),
            Damage::PropertyList => ("properties", "[1]".into()),
            Damage::PropertyKinds => ("property_kinds", "{ no".into()),
            Damage::Marks => ("marks", "[ no".into()),
            Damage::BlockType => ("block_type", "no type".into()),
            Damage::ItsOwnParent => ("parent_id", at.to_string()),
            Damage::Circle => ("parent_id", m.subtree(at)[1].clone()),
            Damage::NoParent => ("parent_id", pool_id("gone")),
        };
        (column, text(&bad))
    }

    /// A key that is no text stands after all others, so only the last child
    /// keeps its place, and only among lines of one kind. A line without a
    /// kind that can be read stands with the headlines.
    fn fits(self, m: &Model, at: &str) -> bool {
        match self {
            Damage::Circle => m.subtree(at).len() > 1,
            Damage::WrongType("sort_key") => {
                let kids = &m.kids[&m.parent(at)];
                kids.last().unwrap() == at && kids.iter().all(|id| m.rank(id) == m.rank(at))
            }
            Damage::ContentType | Damage::WrongType("content_type") => m.rank(at) == 2,
            _ => true,
        }
    }
}

/// Every id that `change` reads a place or a value of; the sub-tree of what it
/// moves, deletes or expects whole.
fn named_by(m: &Model, change: &StoreChange) -> BTreeSet<String> {
    let mut ids: BTreeSet<String> = BTreeSet::new();
    let mut whole = |id: &EntityUri| {
        if m.nodes.contains_key(id.as_str()) {
            ids.extend(m.subtree(id.as_str()));
        } else {
            ids.insert(id.as_str().to_string());
        }
    };
    let mut places: Vec<&Place> = Vec::new();
    let mut single: Vec<&EntityUri> = Vec::new();
    for (_, e) in &change.expects {
        match e {
            Expect::Field { block, .. } | Expect::Absent(block) => single.push(block),
            Expect::Place { block, place } => {
                single.push(block);
                places.push(place);
            }
            Expect::Subtree { blocks, .. } => {
                whole(&blocks[0].block.id);
                places.push(&blocks[0].place);
            }
        }
    }
    for w in &change.writes {
        match w {
            BlockWrite::Create { block, .. } => {
                single.push(&block.block.id);
                places.push(&block.place);
            }
            BlockWrite::Move { block, place } => {
                whole(block);
                places.push(place);
            }
            BlockWrite::Delete(block) => whole(block),
            BlockWrite::SetField {
                block,
                field: BlockWriteField::Tags,
                ..
            } if deletes(change) => whole(block),
            BlockWrite::SetField { block, .. } => single.push(block),
        }
    }
    for place in places {
        single.push(&place.parent);
        single.extend(&place.after);
    }
    ids.extend(single.into_iter().map(|id| id.as_str().to_string()));
    ids
}

fn deletes(change: &StoreChange) -> bool {
    change
        .writes
        .iter()
        .any(|w| matches!(w, BlockWrite::Delete(_)))
}

/// `room`: the siblings of the damaged block have keys with room between them.
fn fate(m: &Model, spoiled: Option<&Spoiled>, room: bool, change: &StoreChange) -> Fate {
    match spoiled {
        None => Fate::AsAlways,
        Some(Spoiled::Tree { gone, .. }) => {
            let mut m = m.clone();
            m.take_from_parent(&gone[0]);
            if named_by(&m, change).iter().any(|id| gone.contains(id)) {
                Fate::NotDone
            } else {
                Fate::AsAlways
            }
        }
        Some(Spoiled::Row { id, column }) => {
            let of_it = change.expects.iter().any(|(_, e)| match e {
                Expect::Field { block, .. } => block.as_str() == id,
                Expect::Subtree { blocks, .. } => blocks.iter().any(|b| b.block.id.as_str() == id),
                _ => false,
            }) || change
                .writes
                .iter()
                .any(|w| matches!(w, BlockWrite::SetField { block, .. } if block.as_str() == id));
            if of_it {
                Fate::NotDone
            } else if named_by(m, change).contains(id)
                || *column == "sort_key" && !room && named_by(m, change).contains(&m.parent(id))
            {
                Fate::Either
            } else {
                Fate::AsAlways
            }
        }
    }
}

/// `drawn` without what the model cannot tell while the parent of `at` is
/// wrong: the places below its parent of before, and links by name, which look
/// at the parent of a page and at titles. Half of the time it also goes into
/// the wrong tree.
fn beside_damage(
    m: &Model,
    spoiled: &Spoiled,
    at: &str,
    drawn: StoreChange,
    k: &mut Pick,
) -> StoreChange {
    let empty = Vec::new();
    let gone = match spoiled {
        Spoiled::Tree { gone, .. } => gone,
        Spoiled::Row { column, .. } if *column == "content" => &empty,
        Spoiled::Row { .. } => return drawn,
    };
    let parent = m.parent(at);
    let mut out = change(Vec::new(), Vec::new());
    let known = |part: &StoreChange| {
        let ids = named_by(m, part);
        (gone.is_empty() || !ids.contains(&parent)) && !ids.iter().any(|id| gone.contains(id))
    };
    for (_, e) in drawn.expects {
        let part = change(vec![e], Vec::new());
        if known(&part) {
            out.expects.extend(part.expects);
        }
    }
    for mut w in drawn.writes {
        match &mut w {
            BlockWrite::Create { block, .. } => block.block.marks = None,
            BlockWrite::SetField { field, .. } if *field == BlockWriteField::Marks => continue,
            _ => {}
        }
        let part = change(Vec::new(), vec![w]);
        if known(&part) {
            out.writes.extend(part.writes);
        }
    }
    if !gone.is_empty() && k.chance(1, 2) {
        let block = uri(&k.of(gone));
        out.writes.push(BlockWrite::Move {
            block: block.clone(),
            place: Place {
                parent: block,
                after: None,
            },
        });
    }
    out
}

fn draw_step(kind: u8, m: &Model, k: &mut Pick, lives: &Lives) -> Step {
    let empty = m.nodes.is_empty();
    match kind {
        0..=5 => {
            let scope = Scope::all(m, k);
            let change = draw_change(m, k, &scope);
            Step::Apply {
                writer: k
                    .chance(1, 3)
                    .then(|| draw_writer(m, k, &change))
                    .flatten()
                    .map(|w| (k.of(&[Turn::First, Turn::Later]), w)),
                broken: k.chance(1, 5).then(|| k.n(4)),
                change,
            }
        }
        6..=9 => {
            let asked = draw_asked(k, lives);
            let scope = Scope::all(m, k);
            let change = k.chance(7, 8).then(|| draw_change(m, k, &scope));
            let named = change.clone().unwrap_or(StoreChange {
                doc: StoreDoc::Global,
                expects: Vec::new(),
                writes: Vec::new(),
            });
            let writer = k.chance(1, 2).then(|| draw_writer(m, k, &named)).flatten();
            Step::Decided {
                asked,
                change,
                writer: writer.map(|w| (k.of(&[Turn::First, Turn::Later]), w)),
                broken: k.chance(1, 5).then(|| k.n(4)),
            }
        }
        11 if !empty
            && Damage::WrongType("sort_key").fits(m, m.kids[&root()].last().unwrap())
            && k.chance(1, 2) =>
        {
            let at = m.kids[&root()].last().expect("a block at the root").clone();
            let mut scope = Scope::all(m, k);
            scope.parents = vec![root()];
            let t = k.of(&m.present());
            let free: Vec<&str> = POOL.into_iter().filter(|b| !m.here(&pool_id(b))).collect();
            let write = if !free.is_empty() && k.chance(1, 2) {
                let id = pool_id(k.of(&free));
                create(
                    bare_block(&id, &root(), "new"),
                    draw_place(m, k, &scope, None),
                )
            } else {
                BlockWrite::Move {
                    block: uri(&t),
                    place: draw_place(m, k, &scope, Some(&t)),
                }
            };
            Step::Damaged {
                damage: Damage::WrongType("sort_key"),
                at,
                asked: every_id(Base::Now),
                change: change(Vec::new(), vec![write]),
                decided: k.chance(1, 2),
                broken: None,
            }
        }
        10..=12 if !empty && (kind > 10 || k.chance(1, 2)) => {
            let mut shown = m.present();
            if k.chance(3, 4) {
                shown.retain(|id| m.is_page(id) || m.above(id).iter().any(|a| m.is_page(a)));
            }
            if shown.is_empty() {
                shown = m.present();
            }
            let at = k.of(&shown);
            let mut fits: Vec<Damage> = Damage::ALL.to_vec();
            fits.retain(|d| d.fits(m, &at));
            let damage = k.of(&fits);
            let asked = if k.chance(1, 4) {
                draw_asked(k, lives)
            } else {
                every_id(Base::Now)
            };
            let scope = Scope::all(m, k);
            let spoiled = damage.spoiled(m, &at);
            Step::Damaged {
                change: beside_damage(m, &spoiled, &at, draw_change(m, k, &scope), k),
                damage,
                at,
                asked,
                decided: k.chance(1, 2),
                broken: k.chance(1, 6).then(|| k.n(3)),
            }
        }
        13 if !empty => Step::Rebuild,
        _ => Step::RootTarget {
            change: change_of_the_root(k.n(8)),
            asked: draw_asked(k, lives),
            decided: k.chance(2, 3),
        },
    }
}

fn change_of_the_root(kind: usize) -> StoreChange {
    let block = EntityUri::no_parent();
    let place = Place {
        parent: block.clone(),
        after: None,
    };
    let (field, value) = (BlockWriteField::Content, Some(Value::String("x".into())));
    let mut change = StoreChange {
        doc: StoreDoc::Global,
        expects: Vec::new(),
        writes: Vec::new(),
    };
    match kind {
        0 => change.writes.push(BlockWrite::Delete(block)),
        1 => change.writes.push(BlockWrite::Move { block, place }),
        2 => change.writes.push(BlockWrite::SetField {
            block,
            field,
            value,
        }),
        3 => change
            .expects
            .push((StoreDoc::Global, Expect::Place { block, place })),
        4 => change.expects.push((
            StoreDoc::Global,
            Expect::Field {
                block,
                field,
                value,
            },
        )),
        5 => change
            .expects
            .push((StoreDoc::Global, Expect::Absent(block))),
        _ => {
            let block = StoredBlock {
                block: bare_block(block.as_str(), block.as_str(), "x"),
                place,
            };
            if kind == 6 {
                let blocks = vec![block];
                let pages = Vec::new();
                let whole = Expect::Subtree { blocks, pages };
                change.expects.push((StoreDoc::Global, whole));
            } else {
                change.writes.push(BlockWrite::Create {
                    block: Box::new(block),
                    moved_from: None,
                });
            }
        }
    }
    change
}

/// The values of the block `a` of [`fixed_tree`], and others for the same
/// fields.
fn two_values(field: &str) -> (Option<Value>, Option<Value>) {
    let text = |s: &str| Some(Value::String(s.to_string()));
    let marks = |mark: InlineMark| {
        let span = MarkSpan {
            start: 0,
            end: 2,
            mark,
        };
        Some(Value::String(holon_api::marks_to_json(&[span])))
    };
    let ids = |bare: &[&str]| {
        Some(Value::Array(
            bare.iter().map(|b| Value::String(pool_id(b))).collect(),
        ))
    };
    let bag = |key: &str| Some(Value::Object([(key.to_string(), Value::Integer(1))].into()));
    match field {
        "content" => (text("a text"), text("another text")),
        "content_type" => (text("source"), text("image")),
        "source_language" => (text("python"), text("holon_prql")),
        "source_name" => (text("n"), text("m")),
        "marks" => (marks(InlineMark::Bold), marks(link_to("Plan"))),
        "collapsed" | "widget_only" => (Some(Value::Boolean(true)), None),
        "block_type" => (text("person"), text("project")),
        "tags" => (
            Some(Value::Array(vec![Value::String("x".into())])),
            Some(Value::Array(vec![Value::String("y".into())])),
        ),
        "task_state" => (text("TODO"), text("DONE")),
        "p" => (
            Some(Value::Integer(1)),
            Some(Value::DateTime("2026-08-22T10:00:00Z".to_string())),
        ),
        "bag" => (bag("y"), bag("z")),
        "requires" | "advice_suppressed" | "contributes_to" => {
            (ids(&["b", "c"]), ids(&["p2", "a", "p2"]))
        }
        other => panic!("no values for {other}"),
    }
}

/// p0 "Plan" holds `a` (every field set, with the child `b`), `c` and the page
/// p1 "Log" with `d`; `e` is on no page. `f` and p2 are not there.
fn fixed_tree() -> Model {
    let mut m = Model::default();
    let top = root();
    for (bare, parent, content) in [
        ("p0", top.as_str(), "Plan"),
        ("a", "p0", "a text"),
        ("b", "a", "b"),
        ("c", "p0", "c"),
        ("p1", "p0", "Log"),
        ("d", "p1", "d"),
        ("e", top.as_str(), "e"),
    ] {
        let parent = if parent == top {
            top.clone()
        } else {
            pool_id(parent)
        };
        let mut block = bare_block(&pool_id(bare), &parent, content);
        if bare == "a" {
            for f in FIELDS {
                let field = BlockWriteField::parse(f).expect("a field");
                assert!(set_field(&mut block, &field, &two_values(f).0));
            }
        }
        m.add_last(block, fresh().into(), 3);
    }
    m
}

fn at(parent: &str, after: Option<&str>) -> Place {
    Place {
        parent: uri(&pool_id(parent)),
        after: after.map(|a| uri(&pool_id(a))),
    }
}

fn at_top() -> Place {
    Place {
        parent: EntityUri::no_parent(),
        after: None,
    }
}

fn create(block: Block, place: Place) -> BlockWrite {
    BlockWrite::Create {
        block: Box::new(StoredBlock { block, place }),
        moved_from: None,
    }
}

fn set(bare: &str, field: &str, value: Option<Value>) -> BlockWrite {
    BlockWrite::SetField {
        block: uri(&pool_id(bare)),
        field: BlockWriteField::parse(field).expect("a field"),
        value,
    }
}

fn says(bare: &str, field: &str, value: Option<Value>) -> Expect {
    Expect::Field {
        block: uri(&pool_id(bare)),
        field: BlockWriteField::parse(field).expect("a field"),
        value,
    }
}

fn change(expects: Vec<Expect>, writes: Vec<BlockWrite>) -> StoreChange {
    StoreChange {
        doc: StoreDoc::Global,
        expects: expects.into_iter().map(|e| (StoreDoc::Global, e)).collect(),
        writes,
    }
}

fn writer(bare: &str, what: What) -> Writer {
    Writer {
        no: fresh(),
        id: pool_id(bare),
        spent: false,
        what,
    }
}

/// p0 with lines on it, on a page below, on no page and not there.
fn asked(known: Base) -> Asked {
    let line = |bare: &str, in_base| WantedLine {
        line: uri(&pool_id(bare)),
        in_base,
    };
    Asked {
        pages: vec![uri(&pool_id("p0"))],
        lines: vec![
            line("a", true),
            line("d", true),
            line("e", true),
            line("f", true),
            line("p2", false),
        ],
        known,
    }
}

struct Fixed {
    name: String,
    minted_keys: bool,
    tree: Model,
    steps: Vec<Step>,
}

/// One state and change for each kind that is counted, so that no run depends
/// on what the generator draws.
fn fixed_cases() -> Vec<Fixed> {
    let text = |s: &str| Some(Value::String(s.to_string()));
    let word = |bare: &str| set(bare, "content", text("new"));
    let apply = |change, writer: Option<Writer>| Step::Apply {
        change,
        writer: writer.map(|w| (Turn::Later, w)),
        broken: None,
    };
    let decided = |change, writer| Step::Decided {
        asked: asked(Base::Now),
        change,
        writer,
        broken: None,
    };
    let move_into_itself = || {
        change(
            vec![],
            vec![BlockWrite::Move {
                block: uri(&pool_id("a")),
                place: at("b", None),
            }],
        )
    };
    let case = |name: &str, steps| Fixed {
        name: name.to_string(),
        minted_keys: true,
        tree: fixed_tree(),
        steps,
    };
    let tree = fixed_tree();

    let mut no_document = change(vec![], vec![word("e")]);
    no_document.doc = StoreDoc::Layout;
    let f = |parent: &str| bare_block(&pool_id("f"), &pool_id(parent), "f");
    let page = |bare: &str, content: &str| bare_block(&pool_id(bare), &root(), content);
    let link = |name: &str| {
        let span = MarkSpan {
            start: 0,
            end: 1,
            mark: link_to(name),
        };
        Some(Value::String(holon_api::marks_to_json(&[span])))
    };

    let fields = FIELDS
        .iter()
        .map(|name| {
            let field = BlockWriteField::parse(name).expect("a field");
            let mut now = tree.field(&pool_id("a"), &field);
            if let Some(Value::Array(ids)) = &mut now {
                ids.reverse();
            }
            let new = two_values(name).1;
            apply(
                change(vec![says("a", name, now)], vec![set("a", name, new)]),
                None,
            )
        })
        .chain([apply(
            change(vec![says("e", "content", text("e"))], vec![word("c")]),
            None,
        )])
        .collect();

    let ids = |bare: &[&str]| bare.iter().map(|b| uri(&pool_id(b))).collect::<Vec<_>>();
    let mut listed = f("c");
    listed.requires = ids(&["c", "a", "c"]);
    listed.advice_suppressed = ids(&["p1", "e", "b"]);
    listed.contributes_to = ids(&["b", "a"]);
    let mut listed_again = listed.clone();
    listed_again.requires = ids(&["c", "a"]);
    let lists = vec![
        apply(change(vec![], vec![create(listed, at("c", None))]), None),
        apply(
            change(
                vec![Expect::Subtree {
                    blocks: vec![StoredBlock {
                        block: listed_again,
                        place: at("c", None),
                    }],
                    pages: Vec::new(),
                }],
                vec![word("f")],
            ),
            None,
        ),
    ];

    let mut advised = page("c", "back");
    advised.advice_suppressed = ids(&["b"]);
    let mut had_advice = fixed_tree();
    had_advice
        .nodes
        .get_mut(&pool_id("c"))
        .expect("node")
        .block
        .advice_suppressed = ids(&["b"]);

    let root_target = |i: usize| Step::RootTarget {
        asked: asked(Base::Now),
        change: change_of_the_root(i / 2),
        decided: i % 2 == 0,
    };
    let beside = |damage: Damage, bare: &str, change, decided| Step::Damaged {
        damage,
        at: pool_id(bare),
        asked: every_id(Base::Now),
        change,
        decided,
        broken: None,
    };
    // A line of a page, a page with a line and a page below, the page below,
    // and a line of another page.
    let damaged = Damage::ALL
        .iter()
        .map(|&damage| {
            let mut spots = vec!["a", "p0", "p1", "d"];
            spots.retain(|x| damage.fits(&fixed_tree(), &pool_id(x)));
            let steps = spots.into_iter().flat_map(|x| {
                [
                    change(
                        vec![says("c", "content", text("c"))],
                        vec![set("c", "collapsed", None)],
                    ),
                    change(vec![], vec![create(f("p1"), at("p1", None))]),
                    change(vec![], vec![BlockWrite::Delete(uri(&pool_id("f")))]),
                    change(vec![], vec![word("e")]),
                    change(vec![], vec![word(x)]),
                ]
                .into_iter()
                .enumerate()
                .filter(move |(i, _)| {
                    // These name what the model cannot tell beside a wrong
                    // tree.
                    let tree = damage.spoiled(&fixed_tree(), &pool_id(x));
                    matches!(tree, Spoiled::Row { .. }) || [1, 3].contains(i) && x != "d"
                })
                .map(move |(i, change)| beside(damage, x, change, i % 2 == 0))
                .collect::<Vec<_>>()
            });
            case(&format!("damage: {}", damage.name()), steps.collect())
        })
        .collect::<Vec<_>>();
    let marks = |spans: Vec<(usize, usize, InlineMark)>| {
        let spans: Vec<MarkSpan> = spans
            .into_iter()
            .map(|(start, end, mark)| MarkSpan { start, end, mark })
            .collect();
        set("c", "marks", text(&holon_api::marks_to_json(&spans)))
    };
    let says_c = |s: &str| set("c", "content", text(s));
    let bold_link = || marks(vec![(0, 7, InlineMark::Bold), (5, 9, link_to("Plan"))]);
    let both_orders = |broken| {
        let spans = || marks(vec![(0, 7, InlineMark::Bold), (3, 9, link_to("Plan"))]);
        [vec![says_c("some"), spans()], vec![spans(), says_c("some")]]
            .into_iter()
            .flat_map(move |writes| {
                [
                    Step::Apply {
                        change: change(vec![], writes),
                        writer: None,
                        broken,
                    },
                    apply(change(vec![], vec![says_c("some other words")]), None),
                ]
            })
            .collect::<Vec<_>>()
    };
    let removed = FIELDS
        .iter()
        .flat_map(|name| {
            let gone = || set("a", name, None);
            [
                vec![gone()],
                vec![set("a", "content", text("new text")), gone()],
                vec![gone(), set("a", "content", text("new"))],
            ]
        })
        .map(|writes| Fixed {
            name: format!("removed: {writes:?}"),
            minted_keys: true,
            tree: fixed_tree(),
            steps: vec![apply(change(vec![], writes), None)],
        });
    let inside = |v: Value| Value::Object([("in".to_string(), v)].into());
    let date = Value::DateTime("2026-08-22T10:00:00Z".to_string());
    let no_values = [f64::NAN, f64::INFINITY]
        .map(Value::Float)
        .into_iter()
        .flat_map(|v| [v.clone(), inside(v)])
        .chain([
            Value::REMOVED,
            inside(date.clone()),
            Value::Array(vec![date]),
            inside(Value::Json("[1]".to_string())),
        ])
        .flat_map(|v| {
            let mut block = f("p0");
            block.properties.insert("p".to_string(), v.clone());
            [
                change(vec![], vec![word("e"), set("c", "p", Some(v))]),
                change(vec![], vec![word("e"), create(block, at("p0", None))]),
            ]
        })
        .map(|c| apply(c, None))
        .collect();
    let odd_values = [
        Value::Null,
        Value::Float(1.0),
        Value::Float(-0.0),
        Value::Float(1e300),
        Value::Object([("in".to_string(), Value::Null)].into()),
        Value::String("a\0b".to_string()),
        Value::DateTime("2026-08-22T10:00:00Z".to_string()),
        Value::Json("[1]".to_string()),
    ]
    .into_iter()
    .map(|v| {
        apply(
            change(
                vec![],
                vec![
                    set("c", "p", Some(v)),
                    set("c", "content", text("a\0b")),
                    marks(vec![(0, 2, link_to("a b")), (0, 3, link_to("Plan "))]),
                ],
            ),
            None,
        )
    })
    .collect();

    let null_expected = [None, Some(Value::Null)]
        .into_iter()
        .flat_map(|told| {
            [
                change(vec![], vec![set("c", "p", Some(Value::Null))]),
                change(vec![says("c", "p", told)], vec![word("c")]),
            ]
        })
        .map(|c| apply(c, None))
        .collect();

    let create_marked = |spans: &[(usize, usize, InlineMark)]| {
        let mut block = f("p0");
        block.content = "some bold words".to_string();
        block.marks = Some(
            spans
                .iter()
                .cloned()
                .map(|(start, end, mark)| MarkSpan { start, end, mark })
                .collect(),
        );
        create(block, at("p0", None))
    };
    let delete = |bare: &str| BlockWrite::Delete(uri(&pool_id(bare)));
    let side_by_side = [
        vec![(4, 6, link_to("Plan")), (0, 4, InlineMark::Bold)],
        vec![(0, 2, link_to("Plan")), (2, 4, link_to("Plan"))],
        vec![(1, 5, link_to("Log")), (0, 7, InlineMark::Bold)],
        vec![(0, 3, link_to("Plan")), (0, 3, link_to("Plan"))],
        vec![(3, 3, InlineMark::Bold), (0, 3, link_to("Top"))],
        vec![(20, 22, InlineMark::Bold), (9, 30, link_to("Log"))],
    ]
    .into_iter()
    .flat_map(|spans| {
        [
            change(vec![], vec![create_marked(&spans)]),
            change(vec![], vec![delete("f")]),
            change(
                vec![],
                vec![set("c", "content", text("some bold words")), marks(spans)],
            ),
        ]
    })
    .map(|c| apply(c, None))
    .collect();
    let empty_links = [
        vec![(3, 3, link_to("Plan"))],
        vec![(0, 2, InlineMark::Bold), (0, 0, link_to("Plan"))],
    ]
    .into_iter()
    .flat_map(|spans| {
        [
            change(vec![], vec![word("e"), create_marked(&spans)]),
            change(vec![], vec![word("e"), marks(spans)]),
        ]
    })
    .map(|c| apply(c, None))
    .collect();
    let backward = [
        vec![(4, 2, link_to("Plan"))],
        vec![(4, 2, InlineMark::Bold)],
    ]
    .into_iter()
    .flat_map(|spans| {
        [
            change(vec![], vec![word("e"), create_marked(&spans)]),
            change(vec![], vec![word("e"), marks(spans)]),
        ]
    })
    .map(|c| apply(c, None))
    .collect();
    let behind = |start| vec![(0, 7, InlineMark::Bold), (start, 20, link_to("Plan"))];
    let links_behind = vec![
        vec![word("e"), create_marked(&behind(15))],
        vec![
            create_marked(&behind(5)),
            set("f", "content", text("some")),
            word("e"),
        ],
        vec![says_c("some bold words"), marks(behind(15))],
        vec![says_c("some bold words"), marks(behind(14))],
        vec![says_c("some"), bold_link()],
        vec![bold_link(), says_c("some")],
        vec![marks(vec![(6, 7, link_to("Plan"))])],
        vec![says_c("some")],
    ]
    .into_iter()
    .map(|writes| apply(change(vec![], writes), None))
    .collect();
    let mut one_more_page = fixed_tree();
    one_more_page.add_last(page("p2", "Top"), fresh().into(), 3);
    let top_after = |after: Option<&str>| Place {
        after: after.map(|a| uri(&pool_id(a))),
        ..at_top()
    };
    let new_at_top = |after| create(page("f", "f"), top_after(after));
    let c_to_top = |after| BlockWrite::Move {
        block: uri(&pool_id("c")),
        place: top_after(after),
    };
    let beside_the_root_page = || -> Vec<Step> {
        [
            new_at_top(None),
            delete("f"),
            new_at_top(Some("p0")),
            delete("f"),
            new_at_top(Some("e")),
            c_to_top(None),
            c_to_top(Some("p0")),
            c_to_top(Some("f")),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, write)| {
            let change = change(vec![], vec![write]);
            beside(Damage::WrongType("sort_key"), "p2", change, i % 2 == 0)
        })
        .collect()
    };

    let same_text = apply(
        change(vec![says("e", "content", text("new"))], vec![word("e")]),
        None,
    );
    let mut cases = vec![
        case(
            "the same text again",
            vec![apply(change(vec![], vec![word("e")]), None), same_text],
        ),
        case("a null is expected", null_expected),
        case("marks side by side", side_by_side),
        case("a link without a length", empty_links),
        case("a mark that ends before it starts", backward),
        case("a link behind the text", links_behind),
        Fixed {
            tree: one_more_page.clone(),
            ..case("a root page without a key", beside_the_root_page())
        },
        Fixed {
            tree: one_more_page,
            minted_keys: false,
            ..case(
                "a root page without a key, and no room beside it",
                vec![
                    beside(
                        Damage::WrongType("sort_key"),
                        "p2",
                        change(vec![], vec![new_at_top(Some("e"))]),
                        false,
                    ),
                    beside(
                        Damage::WrongType("sort_key"),
                        "p2",
                        change(vec![], vec![c_to_top(None)]),
                        true,
                    ),
                ],
            )
        },
        case("values that JSON does not have", no_values),
        case("values at the edge", odd_values),
        case("a text cuts its marks", {
            let mut steps = vec![
                apply(
                    change(vec![], vec![says_c("some bold words"), bold_link()]),
                    None,
                ),
                apply(change(vec![], vec![says_c("some")]), None),
                apply(change(vec![], vec![says_c("some other words")]), None),
            ];
            for broken in [None, Some(0), Some(1), Some(2), Some(3)] {
                steps.extend(both_orders(broken));
            }
            steps
        }),
        case("a text cuts the link that another writer left behind it", {
            let linked = || {
                apply(
                    change(vec![], vec![says_c("some bold words"), bold_link()]),
                    None,
                )
            };
            let short = || writer("c", What::Short);
            vec![
                linked(),
                Step::Apply {
                    change: change(vec![], vec![word("c")]),
                    writer: Some((Turn::First, short())),
                    broken: None,
                },
                linked(),
                apply(change(vec![], vec![word("e")]), Some(short())),
                decided(Some(change(vec![], vec![says_c("some other words")])), None),
                // Only the bold mark is cut: the link keeps the page it found,
                // which has another title by now.
                apply(
                    change(
                        vec![],
                        vec![
                            says_c("some bold words"),
                            marks(vec![(0, 1, link_to("Plan")), (5, 9, InlineMark::Bold)]),
                        ],
                    ),
                    None,
                ),
                apply(change(vec![], vec![word("p0")]), Some(short())),
                apply(change(vec![], vec![word("c")]), None),
            ]
        }),
        case(
            "another writer writes a block that is gone, with its link left",
            vec![
                apply(
                    change(vec![], vec![says_c("some bold words"), bold_link()]),
                    Some(writer("c", What::DeleteLeaf)),
                ),
                decided(
                    Some(change(vec![], vec![word("e")])),
                    Some((Turn::First, writer("c", What::Short))),
                ),
            ],
        ),
        case(
            "a decided change beside another writer",
            vec![
                decided(
                    Some(change(vec![], vec![word("e")])),
                    Some((Turn::First, writer("c", What::Content))),
                ),
                decided(
                    Some(change(vec![], vec![word("e")])),
                    Some((Turn::Later, writer("c", What::Content))),
                ),
                decided(
                    Some(change(
                        vec![says("d", "content", text("d"))],
                        vec![word("e")],
                    )),
                    Some((Turn::First, writer("d", What::Content))),
                ),
                // The other writer would close a circle after the change.
                decided(
                    Some(change(
                        vec![],
                        vec![BlockWrite::Move {
                            block: uri(&pool_id("c")),
                            place: at("e", None),
                        }],
                    )),
                    Some((Turn::Later, writer("e", What::Put(pool_id("c"))))),
                ),
            ],
        ),
        case(
            "a decided change",
            vec![
                Step::Decided {
                    asked: asked(Base::OtherStore),
                    change: None,
                    writer: None,
                    broken: None,
                },
                decided(Some(change(vec![], vec![set("e", "content", None)])), None),
                decided(Some(move_into_itself()), None),
                decided(Some(no_document.clone()), None),
                decided(
                    Some(change(
                        vec![],
                        vec![BlockWrite::Delete(uri(&pool_id("p0")))],
                    )),
                    None,
                ),
                Step::Decided {
                    asked: asked(Base::Unknown),
                    change: Some(change(vec![], vec![word("e")])),
                    writer: None,
                    broken: Some(0),
                },
                decided(
                    Some(change(vec![], vec![create(f("p1"), at("p1", Some("d")))])),
                    None,
                ),
            ],
        ),
        case(
            "a change after another writer",
            [
                (
                    change(vec![says("c", "content", text("c"))], vec![word("e")]),
                    writer("c", What::Content),
                ),
                (change(vec![], vec![word("c")]), writer("c", What::Content)),
                (
                    change(vec![], vec![create(f("p0"), at("p0", None))]),
                    writer("f", What::Insert(pool_id("p1"))),
                ),
            ]
            .into_iter()
            .map(|(change, w)| Step::Apply {
                change,
                writer: Some((Turn::First, w)),
                broken: None,
            })
            .collect(),
        ),
        case(
            "a change beside another writer",
            [
                writer("c", What::Content),
                writer("c", What::Property),
                writer("c", What::Tag("x", true)),
                writer("c", What::Put(pool_id("p1"))),
                writer("f", What::Insert(pool_id("p0"))),
                writer("d", What::DeleteLeaf),
            ]
            .into_iter()
            .map(|w| apply(change(vec![], vec![word("e")]), Some(w)))
            .chain([apply(
                change(vec![], vec![word("b")]),
                Some(writer("b", What::Content)),
            )])
            .collect(),
        ),
        case(
            "a line gets a text and goes, and another writer makes it again",
            vec![apply(
                change(
                    vec![],
                    vec![
                        create(f("p0"), at("p0", None)),
                        word("f"),
                        BlockWrite::Delete(uri(&pool_id("f"))),
                    ],
                ),
                Some(writer("f", What::Insert(pool_id("p0")))),
            )],
        ),
        case(
            "a line gets a text, goes and is made again",
            vec![apply(
                change(
                    vec![],
                    vec![
                        word("e"),
                        BlockWrite::Delete(uri(&pool_id("e"))),
                        create(bare_block(&pool_id("e"), &root(), "e"), at_top()),
                    ],
                ),
                None,
            )],
        ),
        case(
            "a change that is not written",
            vec![
                apply(
                    change(vec![says("e", "content", text("other"))], vec![word("e")]),
                    None,
                ),
                apply(move_into_itself(), None),
                apply(
                    change(vec![], vec![BlockWrite::Delete(uri(&pool_id("p0")))]),
                    None,
                ),
                apply(no_document, None),
                apply(change(vec![], vec![set("e", "content", None)]), None),
                Step::Apply {
                    change: change(vec![], vec![word("e"), word("c")]),
                    writer: None,
                    broken: Some(1),
                },
            ],
        ),
        case("each field", fields),
        case("lists in another order", lists),
        case(
            "links by name",
            vec![
                apply(change(vec![], vec![set("c", "marks", link("Top"))]), None),
                apply(
                    change(vec![], vec![create(page("p2", "Top"), at_top())]),
                    None,
                ),
                apply(
                    change(vec![], vec![BlockWrite::Delete(uri(&pool_id("p2")))]),
                    None,
                ),
                apply(change(vec![], vec![set("c", "marks", link("Plan"))]), None),
            ],
        ),
        case(
            "a former page goes with its parent",
            vec![apply(
                change(vec![], delete_with_its_pages(&tree, &pool_id("p0"))),
                None,
            )],
        ),
        Fixed {
            minted_keys: false,
            ..case(
                "siblings without room",
                vec![apply(
                    change(vec![], vec![create(f("p0"), at("p0", Some("a")))]),
                    None,
                )],
            )
        },
        Fixed {
            tree: had_advice.clone(),
            ..case(
                "the life after a rebuild: back and gone again in one change",
                vec![
                    Step::Rebuild,
                    apply(
                        change(
                            vec![],
                            vec![
                                create(advised.clone(), at_top()),
                                BlockWrite::Delete(advised.id.clone()),
                            ],
                        ),
                        None,
                    ),
                ],
            )
        },
        Fixed {
            tree: had_advice,
            ..case(
                "the life after a rebuild",
                vec![
                    Step::Rebuild,
                    apply(change(vec![], vec![create(advised, at_top())]), None),
                    Step::Decided {
                        asked: asked(Base::OldLife),
                        change: None,
                        writer: None,
                        broken: None,
                    },
                ],
            )
        },
        case(
            "a delete and a field, on blocks outside a wrong tree",
            [
                ("e", set("p0", "task_state", None)),
                ("c", set("p0", "tags", two_values("tags").1)),
            ]
            .into_iter()
            .map(|(gone, field)| {
                let delete = BlockWrite::Delete(uri(&pool_id(gone)));
                beside(
                    Damage::ItsOwnParent,
                    "b",
                    change(vec![], vec![delete, field]),
                    true,
                )
            })
            .collect(),
        ),
        case(
            "a delete and a field, above a damaged row",
            [
                vec![
                    BlockWrite::Delete(uri(&pool_id("d"))),
                    set("a", "tags", two_values("tags").1),
                ],
                vec![BlockWrite::Delete(uri(&pool_id("a")))],
            ]
            .into_iter()
            .map(|writes| beside(Damage::ContentType, "b", change(vec![], writes), true))
            .collect(),
        ),
        case("the root as a target", (0..16).map(root_target).collect()),
    ];
    cases.extend(damaged);
    cases.extend(removed);
    cases
}

fn count_view(view: &StoreView) {
    count("views compared");
    for now in view.lines.values() {
        match now {
            LineNow::Deleted => count("line deleted"),
            LineNow::NotHeld => count("line not held"),
            LineNow::Elsewhere { .. } => count("line elsewhere"),
            LineNow::Here(_) => count("line here"),
            LineNow::NotReachable(_) => count("line not reachable"),
            _ => {}
        }
    }
    for page in &view.pages {
        if let PageView::Loaded { below, .. } = page
            && !below.is_empty()
        {
            count("page below shown");
        }
    }
}

/// `before`: the counter when every earlier write had its number. `last`: no
/// other write came after the own one, so it has the last number.
fn check_number(
    call: &str,
    no: u64,
    before: u64,
    after: u64,
    last: bool,
    ctx: &dyn Fn() -> String,
) {
    assert!(
        no > before && no <= after && (!last || no == after),
        "{call}: Done({no}), the counter was {before} before the change and {after} at the end\n{}",
        ctx()
    );
}

/// A change that ended with `Done`, on `before`, under the trace `origin`.
struct Written {
    before: Model,
    /// The sort keys after a second writer that was first, where the test read
    /// them.
    keys_before: Option<BTreeMap<String, String>>,
    change: StoreChange,
    origin: u128,
}

/// The model does not know the clock: the disk says when a line changed, and
/// only a line that the change names can have another time than before.
fn take_times(before: &Model, change: &StoreChange, m: &mut Model, tables: &Tables, now: i64) {
    let (_, done) = before.predict(change, 0);
    for (id, node) in &mut m.nodes {
        // Another writer made it after the change, and gave it its time.
        if !done.nodes.contains_key(id) {
            continue;
        }
        // A line that the change makes has the time that the change gives it.
        let made = change.writes.iter().rposition(
            |w| matches!(w, BlockWrite::Create { block, .. } if block.block.id.as_str() == id),
        );
        // The value that each later write of this line leaves there.
        let left: Vec<Expect> = (change.writes.iter().skip(made.map_or(0, |i| i + 1)))
            .filter_map(|w| match w.clone() {
                BlockWrite::SetField {
                    block,
                    field,
                    value,
                } => Some((
                    block.clone(),
                    Expect::Field {
                        block,
                        field,
                        value,
                    },
                )),
                BlockWrite::Move { block, place } => {
                    Some((block.clone(), Expect::Place { block, place }))
                }
                BlockWrite::Create { .. } | BlockWrite::Delete(_) => None,
            })
            .filter(|(block, _)| block.as_str() == id)
            .map(|(_, left)| left)
            .collect();
        let (false, Some(row)) = (left.is_empty(), tables.rows.get(id)) else {
            continue;
        };
        let at = row.columns["updated_at"].as_ref().expect("a time");
        let at: i64 = at.parse().expect("a number");
        let is_expected = |left: &Expect| change.expects.iter().any(|(_, e)| e == left);
        if left.iter().all(is_expected) {
            count("done: the same value again keeps the time");
            continue;
        }
        if at != node.block.updated_at || left.iter().any(|l| !before.differing(l).is_empty()) {
            assert_eq!(at, now, "{id} changed and has another time");
            count("done: a changed row has the time of its change");
        }
        node.block.updated_at = at;
    }
}

/// The model does not know which siblings got a new sort key to make room: the
/// disk says it, and each of them carries the origin of the change.
fn check_stamps(
    w: &Written,
    m: &mut Model,
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) {
    let before = w.keys_before.as_ref().unwrap_or(before);
    let placed: Vec<&str> = w
        .change
        .writes
        .iter()
        .filter_map(|w| match w {
            BlockWrite::Create { block, .. } => Some(block.place.parent.as_str()),
            BlockWrite::Move { place, .. } => Some(place.parent.as_str()),
            _ => None,
        })
        .collect();
    for (id, was) in &w.before.nodes {
        if !m.nodes.contains_key(id) {
            continue;
        }
        let parent = m.parent(id);
        let now = m.nodes.get_mut(id).expect("node");
        if now.origin == was.origin && before.get(id) != after.get(id) {
            assert!(
                placed.contains(&parent.as_str()),
                "{id} got another sort key"
            );
            now.origin = w.origin;
            count("done: sibling with a new key has the new origin");
        } else if now.origin == was.origin {
            count("done: a row not written keeps its origin");
        } else if now.origin == w.origin && was.write_seq > 0 {
            count("done: a written row keeps its write_seq");
        }
    }
}

fn count_marks(m: &Model, done: &Model, change: &StoreChange) {
    for (id, n) in &done.nodes {
        let Some(was) = m.nodes.get(id) else { continue };
        let order: Vec<&BlockWriteField> = change
            .writes
            .iter()
            .filter_map(|w| match w {
                BlockWrite::SetField { block, field, .. } if block.as_str() == id => Some(field),
                _ => None,
            })
            .filter(|f| [BlockWriteField::Content, BlockWriteField::Marks].contains(f))
            .collect();
        let chars = |b: &Block| b.content.chars().count();
        let shorter = chars(&n.block) < chars(&was.block);
        let link_gone = || {
            let mut links = m.links.keys().filter(|key| key.0 == *id);
            links.any(|key| !done.links.contains_key(key))
        };
        if order[..] == [&BlockWriteField::Content] && loses_a_link(&was.block) && link_gone() {
            count("done: a link goes that another writer left behind the text");
        }
        match order[..] {
            [BlockWriteField::Content] if shorter && n.block.marks != was.block.marks => {
                count("done: a mark ends with a shorter text");
                if done.links.len() < m.links.len() {
                    count("done: a link goes with its mark");
                }
            }
            [BlockWriteField::Content]
                if chars(&n.block) > chars(&was.block)
                    && was
                        .block
                        .marks
                        .iter()
                        .flatten()
                        .any(|k| k.end == chars(&was.block)) =>
            {
                count("done: a text got longer after a mark was cut")
            }
            [BlockWriteField::Content, BlockWriteField::Marks] if shorter => {
                count("done: a shorter text, then its marks")
            }
            [BlockWriteField::Marks, BlockWriteField::Content] if shorter => {
                count("done: marks, then their shorter text")
            }
            _ => {}
        }
    }
}

/// How the marks of one write stand to each other.
fn count_spans(marks: &[MarkSpan]) {
    let pairs = || {
        marks
            .iter()
            .flat_map(|a| marks.iter().map(move |b| (a, b)))
            .filter(|(a, b)| !std::ptr::eq(*a, *b) && a.start < a.end && b.start < b.end)
    };
    for (what, is) in [
        ("marks that touch", pairs().any(|(a, b)| a.end == b.start)),
        (
            "marks that overlap",
            pairs().any(|(a, b)| a.start <= b.start && b.start < a.end),
        ),
        (
            "marks written in another order",
            marks.windows(2).any(|w| w[0].start > w[1].start),
        ),
        (
            "a mark without a length goes",
            marks.iter().any(|m| m.start == m.end),
        ),
    ] {
        if is {
            count(&format!("done: {what}"));
        }
    }
}

fn count_done(m: &Model, done: &Model, change: &StoreChange) {
    let mut written: Vec<(&str, &str)> = Vec::new();
    let another_order = |b: &Block| {
        let sets = with_sets(b.clone());
        b.requires != sets.requires || b.contributes_to != sets.contributes_to
    };
    for w in &change.writes {
        match w {
            BlockWrite::SetField {
                block,
                field,
                value,
            } => {
                count(&format!("done: {} written", field.as_str()));
                if let (BlockWriteField::Marks, Some(Value::String(json))) = (field, value) {
                    count_spans(&raw_marks(json));
                }
                written.push((block.as_str(), field.as_str()));
            }
            BlockWrite::Create { block, .. } => {
                count_spans(block.block.marks.as_deref().unwrap_or_default());
                let sets = with_sets(block.block.clone());
                if block.block.requires.len() > sets.requires.len() {
                    count("done: a list written with an id twice");
                }
                if another_order(&block.block) {
                    count("done: a list written in another order");
                }
            }
            _ => {}
        }
    }
    for (_, e) in &change.expects {
        if let Expect::Subtree { blocks, .. } = e
            && blocks.iter().any(|b| another_order(&b.block))
        {
            count("done: a sub-tree expected with a list in another order");
        }
    }
    for (_, e) in &change.expects {
        if let Expect::Field {
            block,
            field,
            value,
        } = e
            && unset(field, value.clone()).is_some()
        {
            count(&format!("done: {} expected", field.as_str()));
            if unset(field, value.clone()) != *value {
                count("done: a list expected in another order");
            }
            if !change.writes.is_empty() && !written.contains(&(block.as_str(), field.as_str())) {
                count("done: an expect of a field that the change does not write");
            }
        }
    }
    count_marks(m, done, change);
    if done.kept_advice != m.kept_advice {
        count("done: a block found its advice of the life before");
    }
    for (key, to) in &done.links {
        match (m.links.get(key), to) {
            (None, Some(_)) if key.2 == "page" => count("done: link found its page at the write"),
            (None, None) => count("done: link by name waits"),
            (Some(None), Some(_)) => count("done: waiting link found a page"),
            (Some(Some(_)), None) => count("done: link lost its target"),
            _ => {}
        }
    }
    if m.present()
        .iter()
        .any(|id| m.is_page(id) && !m.kids[id].is_empty() && !done.nodes.contains_key(id))
    {
        count("done: a former page went with its parent");
    }
}

/// Whether `change` puts a block below a parent that is in no wanted
/// sub-tree, so that the view did not read its children.
fn names_an_unread_parent(m: &Model, wants: &Wants, change: &StoreChange) -> bool {
    let read: BTreeSet<String> = wants
        .pages
        .iter()
        .chain(wants.lines.iter().map(|l| &l.line))
        .filter(|id| m.nodes.contains_key(id.as_str()))
        .flat_map(|id| m.parts(id.as_str()).0)
        .collect();
    change.writes.iter().any(|w| match w {
        BlockWrite::Create { block, .. } => !read.contains(block.place.parent.as_str()),
        BlockWrite::Move { place, .. } => !read.contains(place.parent.as_str()),
        _ => false,
    })
}

/// The sort keys, read by a command that waits in the queue of the store from
/// the first poll on.
async fn keys_in_turn(db: &DbHandle) -> BTreeMap<String, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut tx = Some(tx);
    db.transaction_decided(
        vec![(
            "SELECT id, sort_key FROM block_raw WHERE id <> 'sentinel:no_parent'".to_string(),
            Vec::new(),
        )],
        Box::new(move |rows| {
            tx.take()
                .expect("one round")
                .send(rows)
                .expect("the test waits for the keys");
            TxNext::Nothing
        }),
    )
    .await
    .expect("read the keys");
    let rows = rx.await.expect("the read ran").remove(0);
    rows.iter()
        .map(|row| {
            let get = |c: &str| row[c].as_string().expect("a text").to_string();
            (get("id"), get("sort_key"))
        })
        .collect()
}

struct Call<'a> {
    /// `Some`: `apply_decided` with this view.
    wants: Option<Wants>,
    change: Option<StoreChange>,
    writer: Option<(Turn, Writer)>,
    broken: Option<usize>,
    spoiled: Option<&'a Spoiled>,
    /// As in [`fate`].
    room: bool,
}

/// One change, in one piece: the other writer comes before all of it or after
/// all of it.
async fn call_step(
    store: &SqlStore,
    db: &DbHandle,
    m: &Model,
    call: Call<'_>,
    lives: &Lives,
) -> (Model, Option<Written>) {
    let Call {
        wants,
        change,
        writer,
        broken,
        spoiled,
        room,
    } = call;
    let kind = if wants.is_some() { "decided" } else { "apply" };
    if let Some(at) = broken {
        store.break_next_write_at(at);
    }
    let (first, later) = match writer {
        Some((Turn::First, w)) => (Some(w), None),
        Some((Turn::Later, w)) => (None, Some(w)),
        None => (None, None),
    };
    // Inside the piece the counter is the number of the last write before the
    // own one.
    let held = {
        let (later, db) = (later.clone(), db.clone());
        move || {
            if let Some(w) = &later {
                w.send(&db);
            }
            db.cdc_emitted_watermark()
        }
    };
    let before = db.cdc_emitted_watermark();
    let mut keys_before = std::pin::pin!(tokio::task::unconstrained(keys_in_turn(db)));
    let mut answered = None;
    if let Some(w) = &first {
        w.send(db);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        // The first poll sends the read; the answer can be there at once.
        if let std::task::Poll::Ready(keys) = keys_before.as_mut().poll(&mut cx) {
            answered = Some(keys);
        }
    }
    let origin = u128::from(fresh());
    let in_turn = Arc::new(Mutex::new(None::<u64>));
    let seen = Arc::new(Mutex::new(None::<StoreView>));
    let answer = match &wants {
        Some(wants) => {
            let (seen, in_turn, change) = (seen.clone(), in_turn.clone(), change.clone());
            let decide = Box::new(move |view: &StoreView| {
                *seen.lock().expect("seen") = Some(view.clone());
                *in_turn.lock().expect("in turn") = Some(held());
                change
            });
            store
                .apply_decided(wants, decide)
                .instrument(call_span(origin))
                .await
        }
        None => {
            let in_turn = in_turn.clone();
            store.before_next_commit(move || {
                *in_turn.lock().expect("in turn") = Some(held());
            });
            store
                .apply(change.clone().expect("a change to apply"))
                .instrument(call_span(origin))
                .await
                .map(Some)
        }
    };
    let after = db.cdc_emitted_watermark();
    let keys_before = match &first {
        Some(_) if answered.is_none() => Some(keys_before.await),
        _ => answered,
    };
    let start = first.as_ref().map_or_else(|| m.clone(), |w| w.apply(m));
    let in_turn = in_turn.lock().expect("in turn").take();
    let predicted = change.as_ref().map(|c| start.predict(c, origin));
    let fate = change
        .as_ref()
        .map_or(Fate::AsAlways, |c| fate(&start, spoiled, room, c));
    let ctx = || {
        format!(
            "{kind} {change:#?}\nfirst {first:?}, later {later:?}\nspoiled {spoiled:?}: \
             {fate:?}\nbefore {m:#?}"
        )
    };
    match &wants {
        Some(wants) => {
            let mut view = seen.lock().expect("seen").take().expect("decide ran");
            take_holds_at(&mut view, in_turn.expect("decide ran"));
            if let Some(spoiled) = spoiled {
                view = comparable(view, wants, spoiled);
            }
            let want = start.view_beside(spoiled, wants, lives.now());
            assert_eq!(
                view,
                want,
                "the view under the lock of {wants:?}\n{}",
                ctx()
            );
            count_view(&view);
        }
        None => {
            let change = change.as_ref().expect("a change to apply");
            let writes = matches!(&predicted, Some((Outcome::Done, _)));
            if fate == Fate::AsAlways && !change.writes.is_empty() {
                assert_eq!(
                    in_turn.is_some(),
                    writes,
                    "the hold comes before a write, and only then: {answer:?}\n{}",
                    ctx()
                );
            }
        }
    }
    if let Some(in_turn) = in_turn {
        let lands = first.as_ref().is_some_and(|w| w.fits(m));
        assert_eq!(
            in_turn > before,
            lands,
            "the counter was {before}, and {in_turn} in the turn of the change\n{}",
            ctx()
        );
        if first.is_some() && !lands {
            count("writer first: finds no row");
        }
        for w in first.iter().filter(|_| lands).chain(&later) {
            w.count();
        }
    }
    let beside = |what: &str| {
        if spoiled.is_some() {
            count(&format!("beside damage: {what}"));
        }
    };
    let mut written = None;
    let after_change = match (answer, predicted) {
        (Ok(None), None) => {
            count("decided no change");
            start
        }
        (Err(e), Some((outcome, _))) => {
            if fate == Fate::AsAlways {
                assert!(
                    broken.is_some() && outcome == Outcome::Done,
                    "{e:?}, predicted {outcome:?}\n{}",
                    ctx()
                );
                count(&format!("{kind} error after a break"));
            } else {
                beside("a change of the damaged block is not done");
            }
            start
        }
        (Ok(Some(Applied::Done(no))), Some((outcome, done))) => {
            assert_ne!(fate, Fate::NotDone, "Done\n{}", ctx());
            assert_eq!(outcome, Outcome::Done, "Done\n{}", ctx());
            if let Some(Spoiled::Row { id, .. }) = spoiled {
                assert!(
                    done.nodes.contains_key(id),
                    "a delete took {id}, which nobody can read\n{}",
                    ctx()
                );
            }
            let change = change.as_ref().expect("a change was done");
            count(&format!("{kind} done"));
            if !change.writes.is_empty() {
                beside("a change is done");
                if let Some(Spoiled::Row { id, .. }) = spoiled
                    && change.writes.iter().any(|w| {
                        matches!(w, BlockWrite::Create { block, .. }
                            if start.below(block.place.parent.as_str(), id))
                    })
                {
                    beside("a change below the damaged block is done");
                }
                if let Some(Spoiled::Row {
                    id,
                    column: "sort_key",
                }) = spoiled
                    && start.parent(id) == root()
                {
                    for w in &change.writes {
                        match w {
                            BlockWrite::Create { block, .. }
                                if block.place.parent.is_no_parent() =>
                            {
                                beside("a create next to a block at the root without a key")
                            }
                            BlockWrite::Move { place, .. } if place.parent.is_no_parent() => {
                                beside("a move next to a block at the root without a key")
                            }
                            _ => {}
                        }
                    }
                }
            }
            if let Some(wants) = &wants
                && names_an_unread_parent(&start, wants, change)
            {
                count("decided done: a parent the view did not read");
            }
            if done != start {
                let in_turn = in_turn.expect("the hold before a write");
                check_number(kind, no.0, in_turn, after, later.is_none(), &ctx);
                if first.is_some() {
                    count(&format!("{kind} done: the other writer was first"));
                }
                if later.is_some() {
                    count(&format!("{kind} done: the other writer was later"));
                }
            }
            count_done(&start, &done, change);
            written = Some(Written {
                before: start,
                keys_before,
                change: change.clone(),
                origin,
            });
            done
        }
        (Ok(Some(answer)), Some((outcome, _))) => {
            let (answer, name) = match answer {
                Applied::Stale(ids) => (Outcome::Stale(ids), "stale"),
                Applied::Never(mut refusal) => {
                    let name = match &mut refusal {
                        StoreRefusal::Cycle(_) => "never: cycle",
                        StoreRefusal::PageBelow { .. } => "never: page below",
                        StoreRefusal::NoSuchDocument(_) => "never: no such document",
                        StoreRefusal::NoValue { why, field, block } => {
                            assert!(!std::mem::take(why).is_empty(), "no reason\n{}", ctx());
                            if field == "marks" {
                                let writes = &change.as_ref().expect("a change").writes;
                                count(&why_no_marks(writes, block));
                            }
                            "never: no value"
                        }
                        other => panic!("the test draws nothing that is {other:?}"),
                    };
                    (Outcome::Never(refusal), name)
                }
                Applied::Done(_) => unreachable!("the arm before"),
            };
            if fate != Fate::NotDone {
                assert_eq!(answer, outcome, "{}", ctx());
            }
            count(&format!("{kind} {name}"));
            let alone = m.predict(change.as_ref().expect("a change"), origin).0;
            if name == "stale" && first.is_some() && alone == Outcome::Done {
                count(&format!("{kind} stale: only by the other writer"));
            }
            start
        }
        (answer, predicted) => panic!("answer {answer:?}, predicted {predicted:?}\n{}", ctx()),
    };
    let saved = store
        .save(&StoreDoc::Global)
        .await
        .expect("save of the one document");
    assert!(
        saved.0 >= after,
        "save says {saved:?}, the counter is {after}"
    );
    assert!(
        store.save(&StoreDoc::Layout).await.is_err(),
        "save of Layout"
    );
    let end = match &later {
        Some(w) if in_turn.is_some() => w.apply(&after_change),
        _ => after_change,
    };
    (end, written)
}

/// The kind of a refusal of the marks of `block`.
fn why_no_marks(writes: &[BlockWrite], block: &EntityUri) -> String {
    let mut last = "";
    for w in writes {
        let (what, spans) = match w {
            BlockWrite::Create { block: new, .. } if new.block.id == *block => {
                ("a create", new.block.marks.clone().unwrap_or_default())
            }
            BlockWrite::SetField {
                block: b,
                field: BlockWriteField::Marks,
                value: Some(Value::String(json)),
            } if b == block => match serde_json::from_str(json) {
                Ok(spans) => ("marks", spans),
                Err(_) => return "never: marks with a mark that ends before it starts".into(),
            },
            _ => continue,
        };
        if has_backward(&spans) {
            return format!("never: {what} with a mark that ends before it starts");
        }
        if has_empty_link(&spans) {
            return format!("never: {what} with a link without a length");
        }
        last = what;
    }
    format!("never: {last} with a link behind the text")
}

/// Takes `holds` off a view that no writer runs beside: the one document, with
/// the counter of now.
fn take_holds(view: &mut StoreView, db: &DbHandle) {
    take_holds_at(view, db.cdc_emitted_watermark());
}

fn take_holds_at(view: &mut StoreView, counter: u64) {
    assert_eq!(
        std::mem::take(&mut view.holds),
        [(StoreDoc::Global, ChangeNo(counter))],
        "what the view holds"
    );
}

/// `view` as [`Model::view_beside`] gives it: no reason of a damage, the first
/// of the blocks that a damage can name, and no times of a block that stands in
/// for a damaged one.
fn comparable(mut view: StoreView, wants: &Wants, spoiled: &Spoiled) -> StoreView {
    for (page, asked) in view.pages.iter_mut().zip(&wants.pages) {
        match page {
            PageView::Damaged { block, why } => {
                assert!(!why.is_empty(), "no reason for the damage of {block}");
                why.clear();
                // Any block of a circle is as wrong as another, and a page in
                // it or below it can name itself.
                if let Spoiled::Tree { cause, circle, .. } = spoiled
                    && (cause.iter().any(|c| c == block.as_str()) || *circle && block == asked)
                {
                    *block = uri(&cause[0]);
                }
            }
            PageView::Loaded { above, .. } => {
                for b in above {
                    if matches!(spoiled, Spoiled::Row { id, .. } if id == b.id.as_str()) {
                        (b.created_at, b.updated_at) = (0, 0);
                    }
                }
            }
            _ => {}
        }
    }
    view
}

fn count_damage(view: &StoreView, damage: Damage, at: &str) {
    for page in &view.pages {
        match page {
            PageView::Damaged { .. } => count(&format!("damaged page: {}", damage.name())),
            PageView::Loaded { above, below, .. } => {
                if below.iter().any(|b| b.page.as_str() == at) {
                    count("beside damage: a damaged page is shown below its parent");
                }
                if above.iter().any(|b| b.id.as_str() == at) {
                    count("beside damage: a damaged block above a page");
                }
            }
            _ => {}
        }
    }
    if view.lines.values().any(|l| *l == LineNow::NotLoaded) {
        count("beside damage: a line is not loaded");
    }
}

pub async fn write_column(db: &DbHandle, column: &str, value: turso::Value, id: &str) {
    for sql in ["PRAGMA foreign_keys = OFF", "PRAGMA foreign_keys = ON"] {
        db.execute(sql, Vec::new()).await.expect("foreign keys");
        if sql.ends_with("OFF") {
            db.execute(
                &format!("UPDATE block_raw SET {column} = ?1 WHERE id = ?2"),
                vec![value.clone(), text(id)],
            )
            .await
            .expect("write a column");
        }
    }
}

/// Damages the row; gives the column and what stood in it.
async fn spoil(
    db: &DbHandle,
    m: &Model,
    damage: Damage,
    at: &str,
) -> Option<(&'static str, turso::Value)> {
    drop_fixed_views(db).await;
    if let Damage::WrongEdge(table, _) = damage {
        db.execute(
            &format!("INSERT INTO {table} VALUES (?1, x'ff')"),
            vec![text(at)],
        )
        .await
        .expect("a value that is no text");
        return None;
    }
    let (column, bad) = damage.column(m, at);
    let rows = db
        .query_positional(
            &format!("SELECT '' || {column} AS was FROM block_raw WHERE id = ?1"),
            vec![text(at)],
        )
        .await
        .expect("read a column");
    let was = match &rows[0]["was"] {
        Value::String(was) => text(was),
        Value::Null => turso::Value::Null,
        other => panic!("{column} holds {other:?}"),
    };
    write_column(db, column, bad, at).await;
    Some((column, was))
}

/// Puts back what stood in the column. A block without a key stands last, and
/// a new one can stand before it with the key it had: then it gets one after
/// that. Gives the key of the block when it was without one.
async fn repair(
    db: &DbHandle,
    damage: Damage,
    at: &str,
    was: Option<(&'static str, turso::Value)>,
) -> Option<String> {
    match was {
        Some(("sort_key", turso::Value::Text(was))) => {
            let last = db
                .query_positional(
                    "SELECT id, sort_key AS k FROM block_raw WHERE id <> ?1 AND parent_id = \
                     (SELECT parent_id FROM block_raw WHERE id = ?1) \
                     AND id <> 'sentinel:no_parent' ORDER BY sort_key DESC, id DESC LIMIT 1",
                    vec![text(at)],
                )
                .await
                .expect("read the last sibling");
            let get = |c: &str| last[0][c].as_string().expect("a text").to_string();
            let key = if last.is_empty() || (get("k"), get("id")) < (was.clone(), at.to_string()) {
                was
            } else {
                holon_core::fractional_index::gen_key_between(Some(&get("k")), None)
                    .expect("a key after the last sibling")
            };
            db.execute(
                "UPDATE block_raw SET sort_key = ?1 WHERE id = ?2 AND typeof(sort_key) = 'blob'",
                vec![text(&key), text(at)],
            )
            .await
            .expect("repair a key");
            return Some(key);
        }
        Some((column, was)) => write_column(db, column, was, at).await,
        None => {
            let Damage::WrongEdge(table, column) = damage else {
                panic!("{damage:?} is in a column of the row");
            };
            db.execute(
                &format!("DELETE FROM {table} WHERE typeof({column}) = 'blob'"),
                Vec::new(),
            )
            .await
            .expect("take the value away");
        }
    }
    None
}

/// Whether each sibling of `at` has a key of its own that the generator made.
fn room_beside(m: &Model, at: &str, keys: &BTreeMap<String, String>) -> bool {
    let siblings = m.kids[&m.parent(at)].iter().filter(|id| *id != at);
    let mut own = BTreeSet::new();
    siblings
        .map(|id| &keys[id])
        .all(|key| holon_core::fractional_index::is_minted_key(key) && own.insert(key))
}

const NAMES_THE_ROOT: &str = " names the root";

tokio::task_local! {
    /// Set in a call that must panic because its change names the root.
    static NAMES_THE_ROOT_ON_PURPOSE: ();
}

/// The wanted panic of such a call is not printed: the judge of a red run takes
/// each printed panic for a failure. Every other one goes to the hook before.
fn quiet_wanted_panics() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let others = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let wanted = NAMES_THE_ROOT_ON_PURPOSE.try_with(|()| ()).is_ok()
                && info
                    .location()
                    .is_some_and(|at| at.file().ends_with("src/sql_store/mod.rs"))
                && info
                    .payload()
                    .downcast_ref::<String>()
                    .is_some_and(|said| said.ends_with(NAMES_THE_ROOT));
            if !wanted {
                others(info);
            }
        }));
    });
}

/// The root is no block: a change of it is a fault of the caller, who stops
/// in his own task. The store goes on.
async fn root_target_step(
    store: Arc<SqlStore>,
    db: &DbHandle,
    m: &Model,
    wants: Wants,
    change: StoreChange,
    decided: bool,
    lives: &Lives,
) {
    quiet_wanted_panics();
    let ended = tokio::spawn(NAMES_THE_ROOT_ON_PURPOSE.scope((), {
        let (store, wants) = (store.clone(), wants.clone());
        async move {
            if decided {
                store
                    .apply_decided(&wants, Box::new(move |_| Some(change)))
                    .await
            } else {
                store.apply(change).await.map(Some)
            }
        }
    }))
    .await;
    let said = match ended {
        Err(e) if e.is_panic() => e.into_panic(),
        other => panic!("the root as a target gave {other:?}"),
    };
    let said = said.downcast_ref::<String>().expect("a panic with a text");
    assert!(said.ends_with(NAMES_THE_ROOT), "the caller stops: {said}");
    let mut view = store.view(&wants).await.expect("the store answers");
    take_holds(&mut view, db);
    assert_eq!(view, m.view(&wants, lives.now()), "after a wrong call");
    count("the root as a target: the caller stops, the store answers");
}

/// The rebuild of a damaged database drops the block table and keeps the
/// rest; the open after it makes the table again. A base of the old life must
/// not read as deleted lines.
async fn rebuild(db: Db, path: &Path, m: &Model, lives: &mut Lives) -> Db {
    let old = lives.now().to_string();
    db.handle
        .execute(
            "UPDATE holon_db_fn_set SET signature = 'a;format-of-another-engine'",
            Vec::new(),
        )
        .await
        .expect("spoil the engine format record");
    let db = reopen(db, path).await;
    let empty = on_disk(&db.handle).await.0;
    assert!(empty.rows.is_empty(), "after the rebuild: {empty:?}");
    lives.next_life();
    let store = SqlStore::open(db.handle.clone(), Arc::new(SystemClock))
        .await
        .expect("open");
    lives.learn(&store).await;
    let wants = Wants {
        pages: Vec::new(),
        lines: m
            .present()
            .iter()
            .map(|id| WantedLine {
                line: uri(id),
                in_base: true,
            })
            .collect(),
        known: Some(StoreVersion(old)),
    };
    let mut view = store.view(&wants).await.expect("view after the rebuild");
    take_holds(&mut view, &db.handle);
    assert_eq!(
        view,
        Model::default().view(&wants, lives.now()),
        "after the rebuild"
    );
    assert!(view.older_than_known && wants.lines.len() == view.lines.len());
    if !wants.lines.is_empty() {
        count("rebuild: lines of the old life not deleted");
    }
    db
}

/// Leaves out the fixed views that an open adds to a file with lines: beside
/// them the engine refuses most of the damage that [`spoil`] writes. The next
/// open of the file builds them again, at the cost of a new file.
async fn drop_fixed_views(db: &DbHandle) {
    for view in fixed_views() {
        drop_named_view(db, &view.name)
            .await
            .expect("drop a fixed view");
    }
}

/// Made on the empty file, so that no open of it needs a new file.
async fn add_fixed_views(db: &DbHandle) {
    for ddl in fixed_view_tables_sql().flat_map(sql_statements) {
        db.execute_ddl(ddl).await.expect(ddl);
    }
    for view in fixed_views() {
        reconcile_named_view(db, &view.name, &view.select)
            .await
            .expect("a fixed view");
        for index in view.index_statements() {
            db.execute_ddl(&index).await.expect("its index");
        }
    }
}

pub async fn setup(db: &DbHandle) {
    drop_fixed_views(db).await;
    schema(db).await;
}

async fn schema(db: &DbHandle) {
    CoreSchemaModule
        .ensure_schema(db)
        .await
        .expect("core schema");
    BlockSchemaModule
        .ensure_schema(db)
        .await
        .expect("block schema");
    LinkSchemaModule
        .ensure_schema(db)
        .await
        .expect("link schema");
    // The counter of `Done` moves only when a view sees the change.
    for (name, select) in [
        (
            "probe_blocks",
            "SELECT id, parent_id, sort_key, content, content_type, source_language, \
             source_name, properties, marks, collapsed, widget_only, block_type, _change_origin \
             FROM block_raw",
        ),
        ("probe_tags", "SELECT block_id, tag FROM block_tags"),
        (
            "probe_advice",
            "SELECT anchor_id, lesson_id FROM advice_suppressed",
        ),
    ] {
        reconcile_named_view(db, name, select).await.expect(name);
    }
}

/// After a new open: the disk and a view hold the tree, in the same life.
async fn continue_step(db: &Db, m: &Model, asked: Asked, lives: &mut Lives) {
    assert_eq!(on_disk(&db.handle).await.0, m.tables(), "after a new open");
    let store = SqlStore::open(db.handle.clone(), Arc::new(SystemClock))
        .await
        .expect("open");
    lives.learn(&store).await;
    let wants = asked.wants(lives);
    let mut view = store.view(&wants).await.expect("view");
    take_holds(&mut view, &db.handle);
    assert_eq!(view, m.view(&wants, lives.now()), "the view of {wants:?}");
    count_view(&view);
}

/// A process that is killed now, without its shutdown, leaves the whole tree.
async fn killed_now(dir: &Path, m: &Model) {
    let left = tempfile::tempdir().expect("tempdir");
    copy_dir(dir, left.path());
    let db = open_file(&left.path().join("store.db")).await;
    assert_eq!(on_disk(&db.handle).await.0, m.tables(), "after a kill");
    db.handle.shutdown().await.expect("shutdown");
}

/// The steps between two opens of the file.
enum Steps {
    Fixed(Vec<Step>),
    Drawn(u8, Pick),
}

async fn run(mut m: Model, minted_keys: bool, parts: Vec<Steps>) {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("store.db");
    let mut db = open_file(&path).await;
    schema(&db.handle).await;
    add_fixed_views(&db.handle).await;
    let mut keys = first_keys(&mut m, minted_keys);
    seed(&db.handle, &m, &keys).await;
    assert_eq!(on_disk(&db.handle).await.0, m.tables(), "the seed");
    let mut lives = Lives::default();
    let clock = Arc::new(TestClock::new(1_000));
    for mut steps in parts {
        let len = match &steps {
            Steps::Fixed(steps) => steps.len(),
            Steps::Drawn(kind, _) if *kind < 10 => 4,
            Steps::Drawn(..) => 1,
        };
        for i in 0..len {
            // A new one each time: a seam that a change did not use goes with
            // it.
            let store = SqlStore::open(db.handle.clone(), clock.clone()).await;
            let store = Arc::new(store.expect("open"));
            lives.learn(&store).await;
            let step = match &mut steps {
                Steps::Fixed(steps) => steps[i].clone(),
                Steps::Drawn(kind, k) => draw_step(*kind, &m, k, &lives),
            };
            let now = clock.advance(1);
            let _ends = Ends::in_time(format!("{step:#?} on {m:#?}"));
            let written;
            (m, written) = match step {
                Step::Apply {
                    change,
                    writer,
                    broken,
                } => {
                    let call = Call {
                        wants: None,
                        change: Some(change),
                        writer,
                        broken,
                        spoiled: None,
                        room: true,
                    };
                    call_step(&store, &db.handle, &m, call, &lives).await
                }
                Step::Decided {
                    asked,
                    change,
                    writer,
                    broken,
                } => {
                    let call = Call {
                        wants: Some(asked.wants(&lives)),
                        change,
                        writer,
                        broken,
                        spoiled: None,
                        room: true,
                    };
                    call_step(&store, &db.handle, &m, call, &lives).await
                }
                Step::RootTarget {
                    asked,
                    change,
                    decided,
                } => {
                    let wants = asked.wants(&lives);
                    root_target_step(store, &db.handle, &m, wants, change, decided, &lives).await;
                    (m, None)
                }
                Step::Damaged {
                    damage,
                    at,
                    asked,
                    change,
                    decided,
                    broken,
                } => {
                    let wants = asked.wants(&lives);
                    let spoiled = damage.spoiled(&m, &at);
                    let was = spoil(&db.handle, &m, damage, &at).await;
                    let view = store.view(&wants).await;
                    let mut view = view.unwrap_or_else(|e| {
                        panic!("the view of {wants:?} beside {damage:?} at {at}: {e}\n{m:#?}")
                    });
                    take_holds(&mut view, &db.handle);
                    let want = m.view_beside(Some(&spoiled), &wants, lives.now());
                    let view = comparable(view, &wants, &spoiled);
                    assert_eq!(view, want, "the view beside {damage:?} at {at}");
                    count_damage(&want, damage, &at);
                    let call = Call {
                        wants: decided.then_some(wants),
                        change: Some(change),
                        writer: None,
                        broken,
                        spoiled: Some(&spoiled),
                        room: room_beside(&m, &at, &keys),
                    };
                    let end = call_step(&store, &db.handle, &m, call, &lives).await;
                    if let Some(key) = repair(&db.handle, damage, &at, was).await {
                        keys.insert(at, key);
                    }
                    end
                }
                Step::Rebuild => {
                    drop(store);
                    db = rebuild(db, &path, &m, &mut lives).await;
                    // The rebuild is no part of the port: what it leaves of the
                    // links is the start of the next life.
                    let empty = Model {
                        links: on_disk(&db.handle).await.0.links,
                        kept_advice: m
                            .nodes
                            .iter()
                            .flat_map(|(id, n)| {
                                n.block
                                    .advice_suppressed
                                    .iter()
                                    .map(|l| (id.clone(), l.as_str().to_string()))
                            })
                            .chain(m.kept_advice.iter().cloned())
                            .collect(),
                        ..Model::default()
                    };
                    (empty, None)
                }
            };
            let (tables, keys_now) = on_disk(&db.handle).await;
            if let Some(w) = &written {
                take_times(&w.before, &w.change, &mut m, &tables, now);
                check_stamps(w, &mut m, &keys, &keys_now);
            }
            keys = keys_now;
            assert_eq!(tables, m.tables(), "after the step");
        }
        killed_now(dir.path(), &m).await;
        db = reopen(db, &path).await;
        let asked = match &mut steps {
            Steps::Fixed(_) => asked(Base::Now),
            Steps::Drawn(_, k) => draw_asked(k, &lives),
        };
        continue_step(&db, &m, asked, &mut lives).await;
    }
    db.handle.shutdown().await.expect("shutdown");
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime")
}

#[test]
fn the_sql_store_keeps_what_was_typed_in_the_fixed_cases() {
    let rt = runtime();
    trace_calls();
    let cases = fixed_cases();
    eprintln!("{} fixed cases", cases.len());
    let cases = Mutex::new(cases.into_iter());
    // Each of them runs, so that one red does not hide another.
    let red = Mutex::new(Vec::new());
    let work = || {
        loop {
            let next = cases.lock().expect("the cases").next();
            let Some(case) = next else { break };
            eprintln!("fixed case: {}", case.name);
            let steps = vec![Steps::Fixed(case.steps)];
            let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                rt.block_on(run(case.tree, case.minted_keys, steps))
            }));
            if ended.is_err() {
                red.lock().expect("the red cases").push(case.name);
            }
        }
    };
    std::thread::scope(|s| {
        for _ in 0..THREADS {
            s.spawn(work);
        }
    });
    let red = red.into_inner().expect("the red cases");
    assert!(red.is_empty(), "red fixed cases: {red:#?}");
    let zero = never_drawn();
    assert!(zero.is_empty(), "no fixed case reaches: {zero:?}");
}

/// One of the parts of the property. Each draws its own cases, so that no part
/// alone needs most of the time limit of a test.
fn keeps_what_was_typed_in_drawn_cases() {
    let cases = std::env::var("SQL_STORE_CASES").map_or(40, |v| v.parse().expect("a number"));
    let rt = runtime();
    trace_calls();
    let config = Config {
        cases,
        failure_persistence: None,
        // A red run must print its case before nextest ends the test.
        max_shrink_time: 30_000,
        ..Config::default()
    };
    let drawn = AtomicU64::new(0);
    let result = run_side_by_side(config, case, |case| {
        drawn.fetch_add(1, Ordering::Relaxed);
        let parts = case
            .steps
            .iter()
            .map(|(kind, picks)| Steps::Drawn(kind % 14, Pick(picks.clone(), 0)))
            .collect();
        rt.block_on(run(first_tree(&case), case.minted_keys, parts));
        Ok(())
    });
    eprintln!("{} drawn cases", drawn.into_inner());
    let zero = never_drawn();
    if let Err(e) = result {
        panic!("{e}");
    }
    // A small run can miss a rare kind; the fixed cases reached each one.
    assert!(
        cases < 1000 || zero.is_empty(),
        "never drawn in {cases} cases: {zero:?}"
    );
}

#[test]
fn the_sql_store_keeps_what_was_typed_part_1() {
    keeps_what_was_typed_in_drawn_cases();
}

#[test]
fn the_sql_store_keeps_what_was_typed_part_2() {
    keeps_what_was_typed_in_drawn_cases();
}

#[test]
fn the_sql_store_keeps_what_was_typed_part_3() {
    keeps_what_was_typed_in_drawn_cases();
}

#[test]
fn the_sql_store_keeps_what_was_typed_part_4() {
    keeps_what_was_typed_in_drawn_cases();
}

#[test]
fn the_sql_store_keeps_what_was_typed_part_5() {
    keeps_what_was_typed_in_drawn_cases();
}

/// A row whose id is no URI cannot be named, so the row directly behind it has
/// no place that can be told. Examples, not drawn cases: the tree of the large
/// property has no name for such a row.
#[test]
fn a_row_without_a_good_id_harms_only_the_row_behind_it() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    trace_calls();
    let mut harmed = BTreeSet::new();
    for after in [None, Some("p0"), Some("p2")] {
        let place = Place {
            after: after.map(|a| uri(&pool_id(a))),
            ..at_top()
        };
        for write in [
            create(bare_block(&pool_id("f"), &root(), "f"), place.clone()),
            BlockWrite::Move {
                block: uri(&pool_id("c")),
                place: place.clone(),
            },
        ] {
            harmed.insert(rt.block_on(beside_a_bad_id(write)));
        }
    }
    let new = ["c", "f"].map(pool_id);
    assert!(
        harmed.contains(&pool_id("p2")) && harmed.iter().any(|id| new.contains(id)),
        "only {harmed:?} stood behind the row"
    );
}

/// Writes at the root, where the row between p0 and p2 has a bad id; gives the
/// row behind it.
async fn beside_a_bad_id(write: BlockWrite) -> String {
    let dir = tempfile::tempdir().expect("temp dir");
    let db = open_file(&dir.path().join("store.db")).await;
    setup(&db.handle).await;
    let mut m = fixed_tree();
    m.add_last(
        bare_block(&pool_id("p2"), &root(), "Top"),
        fresh().into(),
        3,
    );
    let keys = first_keys(&mut m, true);
    seed(&db.handle, &m, &keys).await;
    let lost = pool_id("e");
    db.handle
        .execute(
            "UPDATE block_raw SET id = 'no uri' WHERE id = ?1",
            vec![text(&lost)],
        )
        .await
        .expect("a bad id");
    m.take_from_parent(&lost);
    m.nodes.remove(&lost);
    m.kids.remove(&lost);

    let now = 1_000;
    let clock = Arc::new(TestClock::new(now));
    let store = SqlStore::open(db.handle.clone(), clock)
        .await
        .expect("open");
    let mut lives = Lives::default();
    lives.learn(&store).await;
    let origin = u128::from(fresh());
    let change = change(vec![], vec![write]);
    let start = m;
    let (outcome, mut m) = start.predict(&change, origin);
    assert_eq!(outcome, Outcome::Done);
    let done = store
        .apply(change.clone())
        .instrument(call_span(origin))
        .await;
    assert!(matches!(done, Ok(Applied::Done(_))), "{done:?}: {change:?}");

    let (mut tables, _) = on_disk(&db.handle).await;
    take_times(&start, &change, &mut m, &tables, now);
    let at_root = tables.kids.get_mut(&root()).expect("the root");
    let i = at_root.iter().position(|id| id == "no uri").expect("kept");
    at_root.remove(i);
    let behind = at_root[i].clone();
    tables.rows.remove("no uri");
    tables.kids.remove("no uri");
    assert_eq!(tables, m.tables(), "after {change:?}");

    let wants = every_id(Base::Unknown).wants(&lives);
    let mut view = store.view(&wants).await.expect("a view");
    take_holds(&mut view, &db.handle);
    let mut want = m.view(&wants, lives.now());
    for (page, id) in want.pages.iter_mut().zip(&wants.pages) {
        if id.as_str() == behind {
            *page = PageView::Damaged {
                block: id.clone(),
                why: String::new(),
            };
        }
    }
    want.lines.insert(uri(&behind), LineNow::NotLoaded);
    for page in &mut view.pages {
        if let PageView::Damaged { why, .. } = page {
            assert!(!std::mem::take(why).is_empty(), "no reason");
        }
    }
    assert_eq!(view, want, "after {change:?}, {behind} is behind the row");
    db.handle.shutdown().await.expect("shutdown");
    behind
}

/// A line whose own row has a bad id: a page shown without it would read as a
/// page from which the line was deleted. One example for each place that the
/// row can have in the page.
#[test]
fn a_page_with_a_line_without_a_good_id_is_damaged() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    for (lost, parent) in [("a", "p0"), ("b", "a"), ("c", "p0"), ("p1", "p0")] {
        rt.block_on(page_around_a_bad_id(lost, parent));
    }
}

async fn page_around_a_bad_id(lost: &str, parent: &str) {
    let dir = tempfile::tempdir().expect("temp dir");
    let db = open_file(&dir.path().join("store.db")).await;
    setup(&db.handle).await;
    let m = fixed_tree();
    seed(&db.handle, &m, &first_keys(&mut m.clone(), true)).await;
    let store = SqlStore::open(db.handle.clone(), Arc::new(SystemClock))
        .await
        .expect("open");
    let mut lives = Lives::default();
    lives.learn(&store).await;
    let wants = Wants {
        pages: vec![uri(&pool_id("p0"))],
        ..every_id(Base::Now).wants(&lives)
    };
    let before = store.view(&wants).await.expect("a view");
    assert!(
        matches!(before.pages[..], [PageView::Loaded { .. }]),
        "{before:?}"
    );
    write_column(&db.handle, "id", text("no uri"), &pool_id(lost)).await;
    let view = store.view(&wants).await.expect("a view");
    match &view.pages[..] {
        [PageView::Damaged { block, why }] => {
            assert_eq!(block, &uri(&pool_id(parent)), "{lost}: {why}");
            assert!(why.contains("no uri"), "{lost}: {why}");
        }
        other => panic!("{lost} has a bad id: {other:?}"),
    }
    db.handle.shutdown().await.expect("shutdown");
}

/// The rows a view reads follow the wanted page and lines, not the store:
/// many root pages beside it and a large page below it are not read.
#[test]
fn a_view_reads_the_page_not_the_store() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let mut runner = TestRunner::new(Config {
        cases: 24,
        failure_persistence: None,
        ..Config::default()
    });
    let strategy = (
        1..30usize,
        1..30usize,
        0..6usize,
        prop::collection::vec(any::<bool>(), 6),
    );
    let result = runner.run(&strategy, |(roots, big, small, lines)| {
        rt.block_on(count_rows(roots, big, small, lines));
        Ok(())
    });
    if let Err(e) = result {
        panic!("{e}");
    }
}

async fn count_rows(roots: usize, big: usize, small: usize, lines: Vec<bool>) {
    let mut m = Model::default();
    let mut add = |id: String, parent: String| {
        m.add_last(bare_block(&id, &parent, "c"), 1, 0);
    };
    let wanted = pool_id("pw");
    let under = pool_id("pb");
    for i in 0..roots {
        add(pool_id(&format!("pr{i}")), root());
    }
    add(wanted.clone(), root());
    let mut chain = wanted.clone();
    for i in 0..small {
        add(pool_id(&format!("w{i}")), chain.clone());
        chain = pool_id(&format!("w{i}"));
    }
    add(under.clone(), wanted.clone());
    for i in 0..big {
        add(pool_id(&format!("x{i}")), under.clone());
    }
    let mut keys = BTreeMap::new();
    for list in m.kids.values() {
        let minted = holon_core::fractional_index::gen_n_keys(list.len()).expect("keys");
        keys.extend(list.iter().cloned().zip(minted));
    }
    let dir = tempfile::tempdir().expect("temp dir");
    let db = open_file(&dir.path().join("store.db")).await;
    setup(&db.handle).await;
    seed(&db.handle, &m, &keys).await;
    let store = SqlStore::open(db.handle.clone(), Arc::new(SystemClock))
        .await
        .expect("open");
    let mut lives = Lives::default();
    lives.learn(&store).await;
    let wants = Wants {
        pages: vec![uri(&wanted)],
        lines: (0..small)
            .filter(|i| lines[*i])
            .map(|i| WantedLine {
                line: uri(&pool_id(&format!("w{i}"))),
                in_base: true,
            })
            .collect(),
        known: Some(StoreVersion(lives.now().into())),
    };
    store.take_rows_read();
    let mut view = store.view(&wants).await.expect("view");
    let read = store.take_rows_read();
    take_holds(&mut view, &db.handle);
    assert_eq!(view, m.view(&wants, lives.now()), "the view of {wants:?}");
    // Each wanted id: its sub-tree down to the rows of the pages below, the
    // chain up to the root, and one sibling before it.
    let ids: Vec<String> = std::iter::once(wanted.clone())
        .chain(wants.lines.iter().map(|l| l.line.as_str().to_string()))
        .collect();
    let bound: usize = ids
        .iter()
        .map(|id| {
            let (blocks, pages) = m.parts(id);
            blocks.len() + pages.len() + m.above(id).len() + 1 + 1
        })
        .sum();
    assert!(
        read <= bound,
        "the view read {read} rows, the bound is {bound}: {roots} root pages, {big} blocks in \
         the page below, {small} in the page"
    );
    db.handle.shutdown().await.expect("shutdown");
}

/// The number of statements follows the size of a call: a view asks for 500
/// ids at a time, and a paste costs the same for each line. The trees of the
/// other tests are too small to show it.
#[test]
fn a_view_and_a_paste_send_few_statements() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let check = |(lines, pasted, beside, minted): (usize, usize, usize, bool)| {
        let one = rt.block_on(statements_of_a_view(1));
        let many = rt.block_on(statements_of_a_view(lines));
        let parts = (lines + 1).div_ceil(500);
        assert!(
            one > 0 && many <= one * parts,
            "a view of 1 line runs {one} statements, of {lines} lines {many}"
        );
        let once = rt.block_on(statements_of_a_paste(pasted, beside, minted));
        let twice = rt.block_on(statements_of_a_paste(2 * pasted, beside, minted));
        assert!(
            once > 0 && twice <= 2 * once,
            "beside {beside} lines (minted keys: {minted}) a paste of {pasted} lines runs {once} \
             statements, of {} lines {twice}",
            2 * pasted
        );
    };
    for fixed in [(499, 100, 0, true), (500, 20, 30, false)] {
        check(fixed);
    }
    let mut runner = TestRunner::new(Config {
        cases: 6,
        failure_persistence: None,
        ..Config::default()
    });
    let sizes = (1..1200usize, 1..60usize, 0..40usize, any::<bool>());
    let result = runner.run(&sizes, |sizes| {
        check(sizes);
        Ok(())
    });
    if let Err(e) = result {
        panic!("{e}");
    }
}

/// A store with the page `pw` and `lines` lines on it.
async fn store_with_lines(path: &Path, lines: usize, minted: bool) -> (Db, SqlStore, Model) {
    let mut m = Model::default();
    let page = pool_id("pw");
    m.add_last(bare_block(&page, &root(), "c"), 1, 0);
    m.add_last(bare_block(&pool_id("po"), &root(), "c"), 1, 0);
    for i in 0..lines {
        let id = pool_id(&format!("w{i}"));
        m.add_last(bare_block(&id, &page, "c"), 1, 0);
    }
    let keys = first_keys(&mut m, minted);
    let db = open_file(path).await;
    setup(&db.handle).await;
    seed(&db.handle, &m, &keys).await;
    let store = SqlStore::open(db.handle.clone(), Arc::new(SystemClock))
        .await
        .expect("open");
    store.take_statements();
    (db, store, m)
}

/// The lines of the page `pw` in the order of the store, and their keys.
async fn lines_in_order(db: &DbHandle) -> Vec<(String, String)> {
    let rows = db
        .query_positional(
            "SELECT id, hex(sort_key) AS k FROM block_raw WHERE parent_id = ?1 \
             ORDER BY sort_key, id",
            vec![text(&pool_id("pw"))],
        )
        .await
        .expect("the lines");
    let of = |r: &holon_api::StorageEntity, c: &str| r[c].as_string().expect("text").to_string();
    rows.iter().map(|r| (of(r, "id"), of(r, "k"))).collect()
}

/// A line whose key nobody can read, at each place of a page: a write beside it
/// takes its own place, and a write that names it changes nothing. Exhaustive
/// over a small space, so nothing is drawn; the large property damages only the
/// last child, because its model has no other place for such a line.
#[test]
fn a_line_without_a_key_moves_no_other_line() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    for minted in [true, false] {
        for bad in 0..3 {
            for after in [None, Some(0), Some(1), Some(2)] {
                for moved in [false, true] {
                    rt.block_on(beside_a_line_without_a_key(minted, bad, after, moved));
                }
            }
        }
    }
}

async fn beside_a_line_without_a_key(minted: bool, bad: usize, after: Option<usize>, moved: bool) {
    let line = |i: usize| pool_id(&format!("w{i}"));
    let dir = tempfile::tempdir().expect("temp dir");
    let (db, store, _) = store_with_lines(&dir.path().join("store.db"), 3, minted).await;
    let blob = turso::Value::Blob(vec![0xff]);
    write_column(&db.handle, "sort_key", blob, &line(bad)).await;
    let before = lines_in_order(&db.handle).await;

    let place = Place {
        after: after.map(|i| uri(&line(i))),
        parent: uri(&pool_id("pw")),
    };
    let new = pool_id(if moved { "po" } else { "n" });
    let write = if moved {
        let block = uri(&new);
        BlockWrite::Move { block, place }
    } else {
        create(bare_block(&new, &pool_id("pw"), "new"), place)
    };
    let end = store.apply(change(vec![], vec![write])).await;
    let now = lines_in_order(&db.handle).await;
    let case = format!("minted {minted}, damaged {bad}, after {after:?}, moved {moved}: {end:?}");
    // Without minted keys no place has room. All lines then need new keys, also
    // the damaged one.
    let refused = !minted || after == Some(bad);
    if refused {
        let names_it = format!("{} cannot be read", line(bad));
        assert!(
            matches!(&end, Err(why) if why.0.contains(&names_it)),
            "{case}"
        );
        assert_eq!(now, before, "{case}");
    } else {
        assert!(matches!(end, Ok(Applied::Done(_))), "{case}");
        let mut want: Vec<String> = (0..3).filter(|i| *i != bad).map(line).collect();
        let at = after.map_or(0, |i| {
            1 + want.iter().position(|id| *id == line(i)).expect("healthy")
        });
        want.insert(at, new);
        want.push(line(bad));
        let ids: Vec<String> = now.iter().map(|(id, _)| id.clone()).collect();
        assert_eq!(ids, want, "{case}");
        let keys: BTreeSet<&String> = now.iter().map(|(_, key)| key).collect();
        assert_eq!(
            keys.len(),
            now.len(),
            "{case}: two lines with one key: {now:?}"
        );
    }
    db.handle.shutdown().await.expect("shutdown");
}

async fn statements_of_a_view(lines: usize) -> usize {
    let dir = tempfile::tempdir().expect("temp dir");
    let (db, store, m) = store_with_lines(&dir.path().join("store.db"), lines, true).await;
    let wants = Wants {
        // The lines are on the other page, so the page does not give them.
        pages: vec![uri(&pool_id("po"))],
        lines: (0..lines)
            .map(|i| WantedLine {
                line: uri(&pool_id(&format!("w{i}"))),
                in_base: true,
            })
            .collect(),
        known: None,
    };
    let mut view = store.view(&wants).await.expect("view");
    let statements = store.take_statements();
    let version = view.version.0.clone();
    take_holds(&mut view, &db.handle);
    assert!(view == m.view(&wants, &version), "a view of {lines} lines");
    db.handle.shutdown().await.expect("shutdown");
    statements
}

/// Pastes `lines` lines, one after the other, in the middle of `beside` lines.
async fn statements_of_a_paste(lines: usize, beside: usize, minted: bool) -> usize {
    let dir = tempfile::tempdir().expect("temp dir");
    let (db, store, m) = store_with_lines(&dir.path().join("store.db"), beside, minted).await;
    let page = pool_id("pw");
    let mut after = m.kids[&page].get(beside / 2).map(|id| uri(id));
    let mut writes = Vec::new();
    for i in 0..lines {
        let id = pool_id(&format!("n{i}"));
        let place = Place {
            parent: uri(&page),
            after: after.replace(uri(&id)),
        };
        writes.push(create(bare_block(&id, &page, "new"), place));
    }
    let paste = change(Vec::new(), writes);
    let (outcome, done) = m.predict(&paste, 2);
    assert_eq!(outcome, Outcome::Done);
    let answer = store.apply(paste).await.expect("paste");
    let statements = store.take_statements();
    assert!(matches!(answer, Applied::Done(_)), "{answer:?}");
    let kids = db
        .handle
        .query_positional(
            "SELECT id FROM block_raw WHERE parent_id = ?1 ORDER BY sort_key, id",
            vec![text(&page)],
        )
        .await
        .expect("read the lines");
    let kids: Vec<&str> = kids
        .iter()
        .map(|row| row["id"].as_string().expect("a text"))
        .collect();
    assert_eq!(kids, done.kids[&page], "the order after the paste");
    db.handle.shutdown().await.expect("shutdown");
    statements
}

/// Example, not a property: one read with one condition. The Loro port asks
/// which lines have a row of a share; here is the block table itself, the tests
/// of that port have a double.
#[test]
fn only_a_row_with_the_mark_of_a_share_is_a_row_of_a_share() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        // More lines than one read asks for.
        let (db, _store, _) = store_with_lines(&dir.path().join("rows.db"), 600, true).await;
        let line = |i: usize| pool_id(&format!("w{i}"));
        for i in [0, 599] {
            let marked = text(r#"{"shared-tree-id":"s1"}"#);
            write_column(&db.handle, "properties", marked, &line(i)).await;
        }
        write_column(&db.handle, "properties", text("{damaged"), &line(1)).await;
        let asked: Vec<EntityUri> = (0..601).map(|i| uri(&line(i))).collect();
        let found = db.handle.of_shares(&asked).await.unwrap();
        assert_eq!(found, [uri(&line(0)), uri(&line(599))].into());
    });
}
