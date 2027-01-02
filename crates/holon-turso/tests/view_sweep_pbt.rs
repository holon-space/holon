//! Contract: at rest the database file holds only the watch views in use, the
//! last ones that were given back and the preload; an open page keeps its view
//! and gets each change, whatever the order of opens, closes, writes and quits.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use holon_api::Change;
use holon_api::SystemClock;
use holon_api::Timings;
use holon_api::Value;
use holon_turso::matview_manager::MatviewManager;
use holon_turso::turso::DbHandle;
use holon_turso::turso::RowChangeStream;
use holon_turso::turso::TursoBackend;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;
use tokio::sync::broadcast;

/// The idle views that the database keeps.
const KEEP: usize = 20;
const QUIET: Duration = Duration::from_millis(20);
const QUERIES: usize = 27;
const PRELOAD_SQL: &str = "SELECT id FROM items";
const WAIT: Duration = Duration::from_secs(20);
/// The clean-up dropped nothing for this long.
const STANDSTILL: Duration = Duration::from_secs(5);

fn plain_sql(q: usize) -> String {
    format!("SELECT id, content FROM items WHERE content LIKE '%{q}%'")
}

/// The last query reads the view of the first one.
fn sql(q: usize) -> String {
    if q == QUERIES - 1 {
        format!(
            "SELECT id, content FROM {}",
            MatviewManager::compute_view_name(&plain_sql(0))
        )
    } else {
        plain_sql(q)
    }
}

fn expected(items: &BTreeMap<String, String>, q: usize) -> BTreeMap<String, String> {
    let needle = if q == QUERIES - 1 { 0 } else { q }.to_string();
    items
        .iter()
        .filter(|(_, content)| content.contains(&needle))
        .map(|(id, content)| (id.clone(), content.clone()))
        .collect()
}

#[derive(Clone, Debug)]
enum Op {
    Open(usize),
    Close(usize),
    /// Open and close this many pages in a row, from this query on.
    Visit(usize, usize),
    /// Ask for a view and go before listening to it.
    Want(usize),
    Write(usize, String),
    Delete(usize),
    Rest,
    /// Quit after this many ms and start again on the same file.
    Quit(u64),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0..QUERIES).prop_map(Op::Open),
        3 => (0usize..8).prop_map(Op::Close),
        4 => (0..QUERIES, 1..=QUERIES).prop_map(|(from, n)| Op::Visit(from, n)),
        2 => (0..QUERIES).prop_map(Op::Want),
        3 => ((0usize..4), "[0-5]{1,3}").prop_map(|(id, c)| Op::Write(id, c)),
        1 => (0usize..4).prop_map(Op::Delete),
        2 => Just(Op::Rest),
        2 => (0u64..60).prop_map(Op::Quit),
    ]
}

/// How often a run met each situation.
#[derive(Debug, Default, Clone, Copy)]
struct Drawn {
    cases: usize,
    rests: usize,
    /// A rest that began with more idle views than may stay.
    rest_over_the_limit: usize,
    /// A rest with an open page beside more idle views than may stay.
    open_page_beside_the_clean_up: usize,
    write_over_the_limit: usize,
    quit_over_the_limit: usize,
    start_over_the_limit: usize,
    /// A page opened again whose view must have stayed.
    opened_again_kept: usize,
    /// A page opened again whose view may be gone.
    opened_again_older: usize,
    second_page_of_a_query: usize,
    untaken: usize,
    /// At a rest only the view that reads it holds the base view.
    base_held_by_its_reader: usize,
}

struct Page {
    q: usize,
    view: String,
    rows: BTreeMap<String, String>,
    stream: RowChangeStream,
}

fn text(row: &holon_core::storage::StorageEntity, column: &str) -> String {
    match row.get(column) {
        Some(Value::String(s)) => s.clone(),
        other => panic!("row {row:?}: {column} is {other:?}, not text"),
    }
}

impl Page {
    async fn open(manager: &MatviewManager, q: usize) -> Self {
        let (view, stream) = manager
            .ensure_and_subscribe(&sql(q), None)
            .await
            .unwrap_or_else(|e| panic!("open query {q}: {e:#}"));
        let rows = manager
            .query_view(&view)
            .await
            .unwrap_or_else(|e| panic!("snapshot of {view}: {e:#}"))
            .iter()
            .map(|row| (text(row, "id"), text(row, "content")))
            .collect();
        Self {
            q,
            view,
            rows,
            stream,
        }
    }

    /// Apply batches until the page holds `want`.
    async fn reach(&mut self, want: &BTreeMap<String, String>) {
        let deadline = tokio::time::Instant::now() + WAIT;
        while &self.rows != want {
            let batch = tokio::time::timeout_at(deadline, self.stream.next())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "the open page of query {} (view {}) holds {:?}, not {want:?}: a change \
                         did not reach it",
                        self.q, self.view, self.rows
                    )
                })
                .unwrap_or_else(|| panic!("the stream of view {} ended", self.view));
            for item in batch.inner.items {
                match item.change {
                    Change::Created { data, .. } | Change::Updated { data, .. } => {
                        self.rows.insert(text(&data, "id"), text(&data, "content"));
                    }
                    Change::Deleted { id, .. } => {
                        self.rows.remove(&id);
                    }
                    Change::FieldsChanged { .. } => panic!("a matview emits no FieldsChanged"),
                }
            }
        }
    }
}

/// A view that no page holds.
struct Closed {
    view: String,
    /// Fewer than `KEEP` views were closed after it at every moment since.
    must_stay: bool,
}

struct Session {
    _backend: TursoBackend,
    handle: DbHandle,
    manager: MatviewManager,
    pages: Vec<Page>,
    preload: String,
    /// The views given back in this session, newest first.
    closed: Vec<Closed>,
    /// The views of earlier sessions that nobody asked for in this one.
    left: BTreeSet<String>,
}

fn base() -> String {
    MatviewManager::compute_view_name(&plain_sql(0))
}

fn dependent() -> String {
    MatviewManager::compute_view_name(&sql(QUERIES - 1))
}

impl Session {
    async fn start(path: &Path) -> Self {
        let db = TursoBackend::open_database(path).expect("open the database file");
        let timings = Timings {
            idle_view_quiet: QUIET,
            ..Timings::default()
        };
        let (backend, handle) = TursoBackend::new_with_timings(
            db,
            broadcast::channel(64).0,
            &timings,
            Arc::new(SystemClock),
        )
        .expect("backend");
        handle
            .execute_ddl(
                "CREATE TABLE IF NOT EXISTS items (id TEXT PRIMARY KEY, content TEXT NOT NULL)",
            )
            .await
            .expect("create items");
        let manager = MatviewManager::new(handle.clone(), Arc::new(tokio::sync::Mutex::new(())));
        let preload = manager.preload(PRELOAD_SQL).await.expect("preload");
        let mut left = views_in_file(&handle).await;
        left.remove(&preload);
        Self {
            _backend: backend,
            handle,
            manager,
            pages: Vec::new(),
            preload,
            closed: Vec::new(),
            left,
        }
    }

    async fn quit(self) {
        drop(self.pages);
        self.handle.shutdown().await.expect("shutdown");
    }

    fn over_the_limit(&self) -> bool {
        self.closed.len() + self.left.len() > KEEP
    }

    fn taken(&mut self, view: &str) {
        self.closed.retain(|c| c.view != view);
        self.left.remove(view);
    }

    fn given_back(&mut self, view: String) {
        if self.pages.iter().any(|p| p.view == view) {
            return;
        }
        self.taken(&view);
        let must_stay = view != base();
        self.closed.insert(0, Closed { view, must_stay });
        for older in self.closed.iter_mut().skip(KEEP) {
            older.must_stay = false;
        }
    }

    async fn ask(&mut self, q: usize) {
        let view = self
            .manager
            .ensure_view(&sql(q))
            .await
            .unwrap_or_else(|e| panic!("ask for query {q}: {e:#}"));
        self.given_back(view);
    }

    async fn want(&mut self, q: usize) {
        if q == QUERIES - 1 {
            self.ask(0).await;
        }
        self.ask(q).await;
    }

    async fn open(&mut self, q: usize, items: &BTreeMap<String, String>, drawn: &mut Drawn) {
        if q == QUERIES - 1 {
            self.ask(0).await;
        }
        let mut page = Page::open(&self.manager, q).await;
        page.reach(&expected(items, q)).await;
        if let Some(closed) = self.closed.iter().find(|c| c.view == page.view) {
            if closed.must_stay {
                drawn.opened_again_kept += 1;
            } else {
                drawn.opened_again_older += 1;
            }
        }
        if self.pages.iter().any(|p| p.view == page.view) {
            drawn.second_page_of_a_query += 1;
        }
        self.taken(&page.view);
        self.pages.push(page);
    }

    fn close(&mut self, n: usize) {
        let page = self.pages.remove(n);
        let view = page.view.clone();
        drop(page);
        self.given_back(view);
    }

    /// What holds at every moment; returns the idle views.
    fn check(&self, views: &BTreeSet<String>) -> Result<Vec<String>, TestCaseError> {
        for page in &self.pages {
            prop_assert!(
                views.contains(&page.view),
                "the view {} of an open page is gone",
                page.view
            );
        }
        prop_assert!(views.contains(&self.preload), "the preload view is gone");
        let base = base();
        let base_is_read = views.contains(&dependent());
        prop_assert!(
            !base_is_read || views.contains(&base),
            "the base view is gone while a view reads it"
        );
        for closed in &self.closed {
            prop_assert!(
                !closed.must_stay || views.contains(&closed.view),
                "{} is gone, and fewer than {} were closed after it",
                closed.view,
                KEEP
            );
        }
        // The base view may outlive newer ones: its reader held it.
        let closed: Vec<&String> = self
            .closed
            .iter()
            .map(|c| &c.view)
            .filter(|v| **v != base)
            .collect();
        if let Some(at) = closed.iter().position(|v| !views.contains(*v)) {
            let gone = closed[at];
            let older: Vec<&String> = closed[at..]
                .iter()
                .copied()
                .chain(self.left.iter().filter(|v| **v != base))
                .filter(|v| views.contains(*v))
                .collect();
            prop_assert!(
                older.is_empty(),
                "{} is gone before the older {:?}",
                gone,
                older
            );
        }
        Ok(views
            .iter()
            .filter(|v| **v != self.preload && !(**v == base && base_is_read))
            .filter(|v| self.pages.iter().all(|p| p.view != **v))
            .cloned()
            .collect())
    }

    async fn rest(&self, drawn: &mut Drawn) -> Result<(), TestCaseError> {
        drawn.rests += 1;
        let mut fewest = usize::MAX;
        let mut since = tokio::time::Instant::now();
        loop {
            let views = views_in_file(&self.handle).await;
            let idle = self.check(&views)?;
            if fewest == usize::MAX {
                let over = idle.len() > KEEP;
                drawn.rest_over_the_limit += usize::from(over);
                drawn.open_page_beside_the_clean_up += usize::from(over && !self.pages.is_empty());
                drawn.base_held_by_its_reader += usize::from(
                    views.contains(&dependent()) && self.pages.iter().all(|p| p.view != base()),
                );
            }
            if idle.len() <= KEEP {
                return Ok(());
            }
            if idle.len() < fewest {
                fewest = idle.len();
                since = tokio::time::Instant::now();
            }
            prop_assert!(
                since.elapsed() < STANDSTILL,
                "{} views of closed pages stay in the file, at most {} may: {} open, {} closed in \
                 this session, {} left by earlier ones",
                idle.len(),
                KEEP,
                self.pages.len(),
                self.closed.len(),
                self.left.len()
            );
            tokio::time::sleep(QUIET).await;
        }
    }
}

async fn views_in_file(handle: &DbHandle) -> BTreeSet<String> {
    handle
        .query(
            "SELECT name FROM sqlite_schema WHERE type = 'view' AND name LIKE 'watch_view_%'",
            HashMap::new(),
        )
        .await
        .expect("list the watch views")
        .iter()
        .map(|row| text(row, "name"))
        .collect()
}

async fn run(ops: Vec<Op>, drawn: &mut Drawn) -> Result<(), TestCaseError> {
    drawn.cases += 1;
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("sweep.db");
    let mut session = Session::start(&path).await;
    let mut items: BTreeMap<String, String> = BTreeMap::new();
    for op in ops {
        match op {
            Op::Open(q) => session.open(q, &items, drawn).await,
            Op::Close(n) if !session.pages.is_empty() => session.close(n % session.pages.len()),
            Op::Close(_) => {}
            Op::Visit(from, n) => {
                for q in (from..from + n).map(|q| q % QUERIES) {
                    session.open(q, &items, drawn).await;
                    session.close(session.pages.len() - 1);
                }
            }
            Op::Want(q) => {
                drawn.untaken += 1;
                session.want(q).await;
            }
            Op::Write(id, content) => {
                drawn.write_over_the_limit += usize::from(session.over_the_limit());
                let id = format!("i{id}");
                session
                    .handle
                    .execute(
                        "INSERT INTO items (id, content) VALUES (?, ?) ON CONFLICT(id) DO UPDATE \
                         SET content = excluded.content",
                        vec![
                            turso::Value::Text(id.clone()),
                            turso::Value::Text(content.clone()),
                        ],
                    )
                    .await
                    .expect("write an item");
                items.insert(id, content);
            }
            Op::Delete(id) => {
                let id = format!("i{id}");
                session
                    .handle
                    .execute(
                        "DELETE FROM items WHERE id = ?",
                        vec![turso::Value::Text(id.clone())],
                    )
                    .await
                    .expect("delete an item");
                items.remove(&id);
            }
            Op::Rest => session.rest(drawn).await?,
            Op::Quit(ms) => {
                drawn.quit_over_the_limit += usize::from(session.over_the_limit());
                tokio::time::sleep(Duration::from_millis(ms)).await;
                session.quit().await;
                session = Session::start(&path).await;
                drawn.start_over_the_limit += usize::from(session.over_the_limit());
            }
        }
        for page in &mut session.pages {
            let want = expected(&items, page.q);
            page.reach(&want).await;
        }
    }
    session.rest(drawn).await?;
    session.quit().await;
    Ok(())
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime")
}

fn fixed_cases() -> Vec<(&'static str, Vec<Op>)> {
    use Op::*;
    let reader = QUERIES - 1;
    vec![
        ("as many closed as may stay", vec![Visit(1, KEEP)]),
        ("one closed too many", vec![Visit(1, KEEP + 1)]),
        (
            "an open page and a write beside the clean-up",
            vec![Open(1), Visit(2, 24), Write(0, "1".into()), Rest],
        ),
        (
            "one of two pages of a query closed",
            vec![Open(1), Open(1), Close(0), Visit(2, 24), Rest],
        ),
        (
            "only the reader of the base view is open",
            vec![Open(reader), Visit(1, 25), Rest, Close(0), Visit(1, 25)],
        ),
        (
            "left by an earlier session",
            vec![Visit(0, QUERIES), Quit(0)],
        ),
        (
            "asked for and not taken",
            (1..=KEEP + 1).map(Want).collect(),
        ),
        (
            "opened again",
            vec![Visit(1, 22), Rest, Open(1), Open(22), Close(0), Rest],
        ),
    ]
}

#[test]
fn at_rest_only_views_in_use_the_last_closed_and_the_preload_stay() {
    let mut fixed = Drawn::default();
    let mut failed: Vec<String> = fixed_cases()
        .into_iter()
        .filter_map(|(name, ops)| {
            let end = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                runtime().block_on(run(ops, &mut fixed))
            }));
            match end {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(format!("fixed case \"{name}\": {e}")),
                Err(_) => Some(format!("fixed case \"{name}\": panicked, see above")),
            }
        })
        .collect();

    let drawn = std::cell::RefCell::new(Drawn::default());
    let config = ProptestConfig {
        cases: 24,
        // A failing case stands still for `STANDSTILL`.
        max_shrink_iters: 6,
        ..ProptestConfig::default()
    };
    if let Err(e) = TestRunner::new(config).run(&proptest::collection::vec(op(), 1..20), |ops| {
        runtime().block_on(run(ops, &mut drawn.borrow_mut()))
    }) {
        failed.push(format!("drawn case: {e}"));
    }
    eprintln!("drawn in the fixed cases: {fixed:?}");
    eprintln!("drawn in the random cases: {:?}", drawn.borrow());
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}
