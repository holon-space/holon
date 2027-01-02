//! Contract: at rest the database file holds only the watch views in use, the
//! last ones that were given back and the preload; an open page keeps its view
//! and gets each change, whatever the order of opens, closes, writes and quits.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use futures::FutureExt;
use futures::StreamExt;
use holon_api::Change;
use holon_api::SystemClock;
use holon_api::Timings;
use holon_api::Value;
use holon_turso::matview_lease::ViewLease;
use holon_turso::matview_manager::MatviewManager;
use holon_turso::turso::DbHandle;
use holon_turso::turso::RowChangeStream;
use holon_turso::turso::TursoBackend;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;
use tokio::sync::broadcast;

use crate::idle_views::KEPT as KEEP;

const QUIET: Duration = Duration::from_millis(20);
const QUERIES: usize = 27;
/// The DROP of this name is a syntax error, so the engine refuses it. It sorts
/// before each other watch view, so it is the oldest idle one at a start.
const REFUSED: &str = "watch_view_0-refused";
const REFUSAL: &str = "the database refused to drop an idle view";
const PRELOAD_SQL: &str = "SELECT id, content FROM items";
/// The query of the preload, after the plain ones and the reader of the base
/// view.
const PRELOAD: usize = QUERIES;
const WAIT: Duration = Duration::from_secs(20);
/// The clean-up dropped nothing for this long.
const STANDSTILL: Duration = Duration::from_secs(5);

fn plain_sql(q: usize) -> String {
    format!("SELECT id, content FROM items WHERE content LIKE '%{q}%'")
}

/// The last query reads the view of the first one.
fn sql(q: usize) -> String {
    if q == PRELOAD {
        PRELOAD_SQL.to_string()
    } else if q == QUERIES - 1 {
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
        .filter(|(_, content)| q == PRELOAD || content.contains(&needle))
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
    /// This many writes in a row, each a few ms after the one before.
    Type(usize),
    Rest,
    /// Quit after this many ms and start again on the same file.
    Quit(u64),
    /// Leave a view in the file whose drop the engine refuses, then `Quit(0)`.
    QuitWithRefused,
    /// Somebody else makes a view over the base view, past the actor's leases.
    ReadFromOutside,
    /// The reset of the app.
    Reset,
    /// A page asks for its view, the reset comes before it listens, and the
    /// page opens all the same.
    ResetBeforeListening(usize),
    /// A page asks before a reset and goes without listening, after another
    /// page opened the same query.
    LeaveAfterReset(usize),
    /// A page asks for its view and listens only after many other pages were
    /// opened and closed and the clean-up ended.
    OpenLate(usize),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0..=PRELOAD).prop_map(Op::Open),
        3 => (0usize..8).prop_map(Op::Close),
        4 => (0..QUERIES, 1..=QUERIES).prop_map(|(from, n)| Op::Visit(from, n)),
        2 => (0..=PRELOAD).prop_map(Op::Want),
        3 => ((0usize..4), "[0-5]{1,3}").prop_map(|(id, c)| Op::Write(id, c)),
        1 => (0usize..4).prop_map(Op::Delete),
        2 => (1usize..6).prop_map(Op::Type),
        2 => Just(Op::Rest),
        2 => (0u64..60).prop_map(Op::Quit),
        1 => Just(Op::QuitWithRefused),
        1 => Just(Op::ReadFromOutside),
        2 => Just(Op::Reset),
        1 => (0..=PRELOAD).prop_map(Op::ResetBeforeListening),
        1 => (0..=PRELOAD).prop_map(Op::LeaveAfterReset),
        1 => (0..=PRELOAD).prop_map(Op::OpenLate),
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
    /// The same, and the reader is not one of the watch views.
    base_held_from_outside: usize,
    /// A rest over the limit whose oldest idle view cannot be dropped.
    refused_over_the_limit: usize,
    /// Two looks at the file, with more idle views than may stay, that both
    /// ended before the quiet time after a write was over.
    looks_beside_typing: usize,
    reset_beside_an_open_page: usize,
    /// The preload opened after a reset dropped it.
    preload_made_again: usize,
    /// A page that asked and did not listen yet, beside a clean-up.
    asked_beside_the_clean_up: usize,
}

/// The log of the clean-up.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    /// The lines that tell a refused drop.
    fn refusals(&self) -> Vec<String> {
        self.lines_with(REFUSAL)
    }

    /// The lines that tell a reset.
    fn resets(&self) -> Vec<String> {
        self.lines_with("for their live subscribers")
    }

    fn lines_with(&self, what: &str) -> Vec<String> {
        String::from_utf8(self.0.lock().expect("log").clone())
            .expect("utf-8 log")
            .lines()
            .filter(|line| line.contains(what))
            .map(str::to_string)
            .collect()
    }
}

struct Page {
    q: usize,
    view: String,
    rows: BTreeMap<String, String>,
    stream: RowChangeStream,
}

/// The answer to a page that asked for its view and does not listen yet.
type Asked = ViewLease;

async fn ask_for(manager: &MatviewManager, q: usize) -> Asked {
    manager
        .ensure_view(&sql(q))
        .await
        .unwrap_or_else(|e| panic!("ask for query {q}: {e:#}"))
}

fn text(row: &holon_core::storage::StorageEntity, column: &str) -> String {
    match row.get(column) {
        Some(Value::String(s)) => s.clone(),
        other => panic!("row {row:?}: {column} is {other:?}, not text"),
    }
}

impl Page {
    async fn listen(manager: &MatviewManager, q: usize, asked: Asked) -> Self {
        let view = MatviewManager::compute_view_name(&sql(q));
        let stream = manager
            .subscribe(asked, &sql(q), None)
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
    /// The view of a page that asked for it and does not listen yet.
    asked: Option<String>,
    preload: String,
    /// Until a reset drops it, the pin of the start holds the preload.
    preload_pinned: bool,
    /// By reset of this session: how many preloaded views it dropped.
    resets: Vec<usize>,
    /// The resets told before this session.
    resets_before: usize,
    /// The views given back in this session, newest first.
    closed: Vec<Closed>,
    /// The views of earlier sessions that nobody asked for in this one.
    left: BTreeSet<String>,
    /// [`REFUSED`] is in the file.
    refused: bool,
    /// A view that is not a watch view reads the base view.
    outside: bool,
    log: Log,
    /// The refusals told before this session.
    told_before: usize,
}

fn base() -> String {
    MatviewManager::compute_view_name(&plain_sql(0))
}

fn dependent() -> String {
    MatviewManager::compute_view_name(&sql(QUERIES - 1))
}

impl Session {
    async fn start(path: &Path, log: &Log) -> Self {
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
        let preload = MatviewManager::compute_view_name(PRELOAD_SQL);
        let told_before = log.refusals().len();
        let resets_before = log.resets().len();
        manager.pin_view(PRELOAD_SQL).await.expect("preload");
        let mut left = views_in_file(&handle).await;
        left.remove(&preload);
        let refused = left.remove(REFUSED);
        let outside = !handle
            .query(
                "SELECT name FROM sqlite_schema WHERE name = 'outside_reader'",
                HashMap::new(),
            )
            .await
            .expect("look for the reader from outside")
            .is_empty();
        Self {
            _backend: backend,
            handle,
            manager,
            pages: Vec::new(),
            asked: None,
            preload,
            preload_pinned: true,
            resets: Vec::new(),
            resets_before,
            closed: Vec::new(),
            left,
            refused,
            outside,
            log: log.clone(),
            told_before,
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
        let pinned = self.preload_pinned && view == self.preload;
        if pinned || self.pages.iter().any(|p| p.view == view) {
            return;
        }
        self.taken(&view);
        let must_stay = view != base();
        self.closed.insert(0, Closed { view, must_stay });
        for older in self.closed.iter_mut().skip(KEEP) {
            older.must_stay = false;
        }
    }

    /// The caller goes after the actor answered it, mostly without having read
    /// the answer.
    async fn ask(&mut self, q: usize) {
        let (view, sql) = (MatviewManager::compute_view_name(&sql(q)), sql(q));
        let mut request = Box::pin(self.handle.acquire_view_lease(&view, &sql));
        let read = request.as_mut().now_or_never();
        assert!(
            views_in_file(&self.handle).await.contains(&view),
            "the view of query {q} was not made"
        );
        drop(request);
        if let Some(grant) = read {
            self.handle
                .release_view_lease(&view, grant.expect("lease a view"));
        }
        self.given_back(view);
    }

    async fn want(&mut self, q: usize) {
        if q == QUERIES - 1 {
            self.ask(0).await;
        }
        self.ask(q).await;
    }

    async fn open(&mut self, q: usize, items: &BTreeMap<String, String>, drawn: &mut Drawn) {
        let asked = self.ask_for(q).await;
        self.listen(q, asked, items, drawn).await;
    }

    async fn ask_for(&mut self, q: usize) -> Asked {
        if q == QUERIES - 1 {
            self.ask(0).await;
        }
        let asked = ask_for(&self.manager, q).await;
        // Here, because listening makes an absent view and hides the absence.
        assert!(
            views_in_file(&self.handle)
                .await
                .contains(asked.view_name()),
            "the view {asked} of query {q} is leased and is not in the file"
        );
        asked
    }

    async fn listen(
        &mut self,
        q: usize,
        asked: Asked,
        items: &BTreeMap<String, String>,
        drawn: &mut Drawn,
    ) {
        let mut page = Page::listen(&self.manager, q, asked).await;
        assert!(
            views_in_file(&self.handle).await.contains(&page.view),
            "the view {} of query {q} is open and is not in the file",
            page.view
        );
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
        drawn.preload_made_again += usize::from(q == PRELOAD && !self.preload_pinned);
        self.taken(&page.view);
        self.pages.push(page);
    }

    /// Only the views of open pages stay, and the ones the engine refuses to
    /// drop: [`REFUSED`] and a base view that another view reads.
    async fn reset(&mut self, drawn: &mut Drawn) -> Result<(), TestCaseError> {
        let base_was_read = self.base_is_read(&views_in_file(&self.handle).await);
        let open: BTreeSet<String> = self.pages.iter().map(|p| p.view.clone()).collect();
        drawn.reset_beside_an_open_page += usize::from(!open.is_empty());
        let refused = self.manager.rebuild_watch_views().await.err();
        let views = views_in_file(&self.handle).await;
        prop_assert!(
            open.is_subset(&views),
            "the reset took {:?} from open pages",
            open.difference(&views).collect::<Vec<_>>()
        );
        let base = base();
        let others: Vec<&String> = views
            .difference(&open)
            .filter(|v| *v != REFUSED && !(**v == base && base_was_read))
            .collect();
        prop_assert!(others.is_empty(), "the reset left {others:?}");
        prop_assert!(
            refused.is_some() || !self.refused,
            "the reset does not tell that {REFUSED} stays"
        );
        if let Some(e) = refused {
            prop_assert!(
                self.refused || base_was_read,
                "the reset failed without a view that the engine refuses to drop: {e:#}"
            );
        }
        let preload_dropped = self.preload_pinned && !open.contains(&self.preload);
        self.resets.push(usize::from(preload_dropped));
        self.preload_pinned &= !preload_dropped;
        self.closed.retain(|c| views.contains(&c.view));
        self.left.retain(|v| views.contains(v));
        Ok(())
    }

    async fn reset_before_listening(
        &mut self,
        q: usize,
        items: &BTreeMap<String, String>,
        drawn: &mut Drawn,
    ) -> Result<(), TestCaseError> {
        let asked = self.ask_for(q).await;
        self.taken(&MatviewManager::compute_view_name(&sql(q)));
        self.reset(drawn).await?;
        self.listen(q, asked, items, drawn).await;
        Ok(())
    }

    async fn leave_after_reset(
        &mut self,
        q: usize,
        items: &BTreeMap<String, String>,
        drawn: &mut Drawn,
    ) -> Result<(), TestCaseError> {
        let asked = self.ask_for(q).await;
        self.taken(&MatviewManager::compute_view_name(&sql(q)));
        self.reset(drawn).await?;
        self.open(q, items, drawn).await;
        drop(asked);
        Ok(())
    }

    async fn open_late(
        &mut self,
        q: usize,
        items: &BTreeMap<String, String>,
        drawn: &mut Drawn,
    ) -> Result<(), TestCaseError> {
        let asked = self.ask_for(q).await;
        let view = MatviewManager::compute_view_name(&sql(q));
        self.taken(&view);
        self.asked = Some(view);
        for other in (0..QUERIES - 1).filter(|other| *other != q) {
            self.open(other, items, drawn).await;
            self.close(self.pages.len() - 1);
        }
        drawn.asked_beside_the_clean_up += usize::from(self.over_the_limit());
        self.rest(drawn).await?;
        self.listen(q, asked, items, drawn).await;
        self.asked = None;
        Ok(())
    }

    fn close(&mut self, n: usize) {
        let page = self.pages.remove(n);
        let view = page.view.clone();
        drop(page);
        self.given_back(view);
    }

    fn base_is_read(&self, views: &BTreeSet<String>) -> bool {
        self.outside || views.contains(&dependent())
    }

    /// What holds at every moment; returns the idle views that can go.
    fn check(&self, views: &BTreeSet<String>) -> Result<Vec<String>, TestCaseError> {
        for page in &self.pages {
            prop_assert!(
                views.contains(&page.view),
                "the view {} of an open page is gone",
                page.view
            );
        }
        if let Some(view) = &self.asked {
            prop_assert!(
                views.contains(view),
                "the view {view} is gone, and the page that asked for it does not listen yet"
            );
        }
        prop_assert!(
            !self.preload_pinned || views.contains(&self.preload),
            "the preload view is gone"
        );
        prop_assert!(
            !self.refused || views.contains(REFUSED),
            "{REFUSED} is gone, so its drop was not refused"
        );
        let told = self.log.refusals().split_off(self.told_before);
        if let Some(other) = told.iter().find(|line| !line.contains(REFUSED)) {
            prop_assert!(
                false,
                "a drop that the engine must refuse was tried: {other}"
            );
        }
        prop_assert!(
            told.len() <= 1,
            "the refused drop is told {} times in one session",
            told.len()
        );
        let base = base();
        let base_is_read = self.base_is_read(views);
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
            .filter(|v| !(self.preload_pinned && **v == self.preload) && **v != REFUSED)
            .filter(|v| !(**v == base && base_is_read))
            .filter(|v| self.pages.iter().all(|p| p.view != **v))
            .filter(|v| self.asked.as_ref() != Some(*v))
            .cloned()
            .collect())
    }

    async fn rest(&self, drawn: &mut Drawn) -> Result<(), TestCaseError> {
        drawn.rests += 1;
        let mut fewest = usize::MAX;
        let mut refusal_due = false;
        let mut since = tokio::time::Instant::now();
        loop {
            let views = views_in_file(&self.handle).await;
            let idle = self.check(&views)?;
            if fewest == usize::MAX {
                let over = idle.len() > KEEP;
                drawn.rest_over_the_limit += usize::from(over);
                drawn.open_page_beside_the_clean_up += usize::from(over && !self.pages.is_empty());
                let unleased =
                    self.pages.iter().all(|p| p.view != base()) && self.asked != Some(base());
                drawn.base_held_by_its_reader +=
                    usize::from(views.contains(&dependent()) && unleased);
                drawn.base_held_from_outside +=
                    usize::from(over && self.outside && unleased && !views.contains(&dependent()));
                refusal_due = over && self.refused;
                drawn.refused_over_the_limit += usize::from(refusal_due);
            }
            if idle.len() <= KEEP {
                prop_assert!(
                    !refusal_due || self.log.refusals().len() == self.told_before + 1,
                    "nothing tells that {REFUSED} stays"
                );
                let told = self.log.resets().split_off(self.resets_before);
                prop_assert!(
                    told.len() == self.resets.len()
                        && told.iter().zip(&self.resets).all(|(line, preloaded)| {
                            line.contains(&format!("; {preloaded} preloaded views"))
                        }),
                    "resets that dropped {:?} preloaded views are told as {told:?}",
                    self.resets
                );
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

/// Write an item, and hold the clean-up to its quiet time: a view that is there
/// after the write is there in each look that ends before that time is over.
async fn type_one(
    session: &Session,
    content: &str,
    drawn: &mut Drawn,
) -> Result<(), TestCaseError> {
    let sent = std::time::Instant::now();
    write(&session.handle, "i0", content).await;
    let before = views_in_file(&session.handle).await;
    let idle = session.check(&before)?;
    tokio::time::sleep(QUIET / 4).await;
    let after = views_in_file(&session.handle).await;
    if sent.elapsed() < QUIET && idle.len() > KEEP {
        drawn.looks_beside_typing += 1;
        prop_assert!(
            before.is_subset(&after),
            "{:?} went {:?} after a write, and the clean-up waits {QUIET:?}",
            before.difference(&after).collect::<Vec<_>>(),
            sent.elapsed()
        );
    }
    Ok(())
}

async fn write(handle: &DbHandle, id: &str, content: &str) {
    handle
        .execute(
            "INSERT INTO items (id, content) VALUES (?, ?) ON CONFLICT(id) DO UPDATE SET content \
             = excluded.content",
            vec![
                turso::Value::Text(id.to_string()),
                turso::Value::Text(content.to_string()),
            ],
        )
        .await
        .expect("write an item");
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

async fn run(ops: Vec<Op>, log: &Log, drawn: &mut Drawn) -> Result<(), TestCaseError> {
    drawn.cases += 1;
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("sweep.db");
    let mut session = Session::start(&path, log).await;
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
                write(&session.handle, &id, &content).await;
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
            Op::Type(n) => {
                for n in 0..n {
                    let content = (n % 6).to_string();
                    type_one(&session, &content, drawn).await?;
                    items.insert("i0".to_string(), content);
                }
            }
            Op::ReadFromOutside if session.outside => {}
            Op::ReadFromOutside => {
                session.ask(0).await;
                let base = base();
                session
                    .handle
                    .execute_ddl(&format!(
                        "CREATE MATERIALIZED VIEW outside_reader AS SELECT id FROM {base}"
                    ))
                    .await
                    .expect("make a view over the base view");
                session.outside = true;
            }
            Op::Reset => session.reset(drawn).await?,
            Op::ResetBeforeListening(q) => session.reset_before_listening(q, &items, drawn).await?,
            Op::LeaveAfterReset(q) => session.leave_after_reset(q, &items, drawn).await?,
            Op::OpenLate(q) => session.open_late(q, &items, drawn).await?,
            Op::QuitWithRefused => {
                if !session.refused {
                    session
                        .handle
                        .execute_ddl(&format!(
                            "CREATE MATERIALIZED VIEW \"{REFUSED}\" AS SELECT id FROM items"
                        ))
                        .await
                        .expect("make a view that cannot be dropped");
                }
                session.quit().await;
                session = Session::start(&path, log).await;
                assert!(session.refused, "{REFUSED} is not in the file");
            }
            Op::Rest => session.rest(drawn).await?,
            Op::Quit(ms) => {
                drawn.quit_over_the_limit += usize::from(session.over_the_limit());
                tokio::time::sleep(Duration::from_millis(ms)).await;
                session.quit().await;
                session = Session::start(&path, log).await;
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
        (
            "the preload opened after a reset, beside an open page",
            vec![
                Open(1),
                Reset,
                Open(PRELOAD),
                Write(0, "1".into()),
                Visit(2, 24),
                Rest,
            ],
        ),
        (
            "a page that asked before a reset and listens after it",
            vec![
                ResetBeforeListening(1),
                Visit(2, 24),
                Write(0, "1".into()),
                Rest,
            ],
        ),
        (
            "a page that asked before a reset and goes after another opened",
            vec![LeaveAfterReset(1), Visit(2, 24), Write(0, "1".into()), Rest],
        ),
        (
            "two pages of a query, one from before a reset",
            vec![
                Open(1),
                Reset,
                Open(1),
                Close(1),
                Visit(2, 24),
                Write(0, "1".into()),
                Rest,
            ],
        ),
        (
            "a page from before a reset closed after it",
            vec![Open(1), Reset, Close(0), Visit(2, KEEP), Rest],
        ),
        (
            "a page that asked and listens after the clean-up",
            vec![OpenLate(1), Write(0, "1".into()), Rest],
        ),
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
        (
            "the oldest view cannot be dropped",
            vec![Visit(1, 25), QuitWithRefused, Rest, Visit(1, 25)],
        ),
        (
            "typing beside the clean-up",
            vec![Open(1), Visit(2, 24), Type(8), Rest],
        ),
        (
            "a view from outside reads the base view",
            vec![ReadFromOutside, Visit(1, 25), Rest, Quit(0), Visit(1, 25)],
        ),
    ]
}

#[test]
fn at_rest_only_views_in_use_the_last_closed_and_the_preload_stay() {
    let log = Log::default();
    let writer = log.clone();
    let _scope = crate::scoped_tracing::Scope::new(
        "error,holon_turso::matview_manager=info",
        tracing_subscriber::fmt::layer()
            .with_writer(move || writer.clone())
            .with_ansi(false),
    );
    let mut fixed = Drawn::default();
    let mut failed: Vec<String> = fixed_cases()
        .into_iter()
        .filter_map(|(name, ops)| {
            let end = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                runtime().block_on(run(ops, &log, &mut fixed))
            }));
            let failed = match end {
                Ok(Ok(())) => return None,
                Ok(Err(e)) => format!("fixed case \"{name}\": {e}"),
                Err(_) => format!("fixed case \"{name}\": panicked, see above"),
            };
            // Told at once: a later case can run into the time limit.
            eprintln!("{failed}");
            Some(failed)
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
        runtime().block_on(run(ops, &log, &mut drawn.borrow_mut()))
    }) {
        failed.push(format!("drawn case: {e}"));
    }
    eprintln!("drawn in the fixed cases: {fixed:?}");
    eprintln!("drawn in the random cases: {:?}", drawn.borrow());
    assert!(failed.is_empty(), "{}", failed.join("\n"));
    assert!(
        fixed.looks_beside_typing > 0,
        "no look at the file ended inside the quiet time after a write"
    );
}
