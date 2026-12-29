//! A page draws while another writer changes its lines without a pause.
//!
//! The writer writes to `block_raw`, the way every store projection writes.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use holon::api::backend_engine::BackendEngine;
use holon::api::ui_watcher::watch_ui;
use holon::di::test_helpers::create_test_engine;
use holon_api::EntityUri;
use holon_api::UiEvent;
use holon_api::UiState;
use holon_api::WatchHandle;
use holon_api::live_data::DeliveryCursor;
use holon_api::live_data::reporting_to;
use holon_api::render_types::RenderExpr;
use proptest::prelude::*;

const PAGE: &str = "block:page";
const OTHER_PAGE: &str = "block:other-page";
/// The page's query child; only a drawing with it holds this id.
const QUERY: &str = "block:page::query";
const QUIET: Duration = Duration::from_millis(100);
const HANGS: Duration = Duration::from_secs(10);

async fn write(engine: &BackendEngine, statements: Vec<String>) {
    let statements = statements.into_iter().map(|sql| (sql, Vec::new()));
    engine
        .db_handle()
        .transaction(statements.collect())
        .await
        .expect("write");
}

/// The drawing and its rows, without the id that a row has in its view.
type Picture = (RenderExpr, BTreeMap<String, String>);

struct Watch {
    handle: WatchHandle,
    cursor: Arc<DeliveryCursor>,
    ui: UiState,
}

impl Watch {
    async fn open(engine: &Arc<BackendEngine>) -> Self {
        let page = EntityUri::parse(PAGE).expect("a block uri");
        let cursor = Arc::new(DeliveryCursor::default());
        let handle = reporting_to(cursor.clone(), watch_ui(engine.clone(), page))
            .await
            .expect("watch");
        let nothing_yet = RenderExpr::FunctionCall {
            name: "nothing yet".to_string(),
            args: Vec::new(),
        };
        Self {
            handle,
            cursor,
            ui: UiState::new(nothing_yet),
        }
    }

    fn apply(&mut self, event: UiEvent) {
        let seq = event.seq();
        self.ui.apply_event(event);
        self.cursor.applied_through(seq);
    }

    /// Waits for the drawing of a page that has no row.
    async fn draws_an_error(&mut self) {
        while !matches!(self.ui.render_expr(), RenderExpr::FunctionCall { name, .. } if name == "error")
        {
            let event = self.handle.recv().await.expect("the watch goes on");
            self.apply(event);
        }
    }

    /// Waits for a drawing that holds `sign`, with its rows.
    async fn draws(&mut self, sign: &str) {
        loop {
            let event = self.handle.recv().await.expect("the watch goes on");
            let rows = matches!(event, UiEvent::Data { .. });
            self.apply(event);
            if rows && format!("{:?}", self.ui.render_expr()).contains(sign) {
                return;
            }
        }
    }

    /// The picture once nothing came for `QUIET` and every batch that was sent
    /// to the watch is applied.
    async fn at_rest(&mut self) -> Picture {
        let rest = tokio::time::timeout(HANGS, async {
            loop {
                match tokio::time::timeout(QUIET, self.handle.recv()).await {
                    Ok(event) => self.apply(event.expect("the watch goes on")),
                    Err(_) if !self.cursor.is_lagging() => return,
                    Err(_) => {}
                }
            }
        });
        let rest = rest.await;
        assert!(rest.is_ok(), "never at rest: {:?}", self.cursor);
        let rows = self.ui.data().iter().map(|(id, row)| {
            let row: BTreeMap<_, _> = row.iter().filter(|(k, _)| *k != "_rowid").collect();
            (id.clone(), format!("{row:?}"))
        });
        (self.ui.render_expr(), rows.collect())
    }
}

/// When the page is opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Opened {
    BesideTheWriter,
    Before,
    /// Its first drawing is an error.
    BeforeItHasARow,
}

fn a_page(id: &str) -> [String; 2] {
    [
        format!(
            "INSERT INTO block_raw (id, parent_id, content) VALUES ('{id}', \
             'sentinel:no_parent', 'a page')"
        ),
        format!("INSERT INTO block_tags (block_id, tag) VALUES ('{id}', 'Page')"),
    ]
}

/// The pages, and `lines` lines of `written`.
async fn engine_with(pages: &[&str], written: &str, lines: usize) -> Arc<BackendEngine> {
    let engine = create_test_engine().await.expect("boot an engine");
    let mut setup: Vec<String> = pages.iter().flat_map(|id| a_page(id)).collect();
    setup.extend((0..lines).map(|i| {
        format!(
            "INSERT INTO block_raw (id, parent_id, content) VALUES ('block:line-{i}', \
             '{written}', 'line')"
        )
    }));
    write(&engine, setup).await;
    engine
}

/// Sets the text of one line after the other without a pause.
struct Writer {
    task: tokio::task::JoinHandle<()>,
    writes: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl Writer {
    fn start(engine: &Arc<BackendEngine>, lines: usize) -> Self {
        let writes = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn({
            let (engine, writes, stop) = (engine.clone(), writes.clone(), stop.clone());
            async move {
                while !stop.load(Ordering::Relaxed) {
                    let n = writes.fetch_add(1, Ordering::Relaxed);
                    let line = n % lines;
                    let update = format!(
                        "UPDATE block_raw SET content = 'text {n}' WHERE id = 'block:line-{line}'"
                    );
                    write(&engine, vec![update]).await;
                }
            }
        });
        Self { task, writes, stop }
    }

    fn writes(&self) -> usize {
        self.writes.load(Ordering::Relaxed)
    }

    /// Returns once the last write is committed.
    async fn end(self) {
        self.stop.store(true, Ordering::Relaxed);
        self.task.await.expect("the writer ends");
    }
}

/// Another writer sets the text of one line of `written` after the other. The
/// watched page then gets a query child: its drawing with the query comes while
/// the writer goes on, and once the writer ends the page equals one opened
/// then.
async fn draws_beside_a_writer(
    written: &str,
    lines: usize,
    opened: Opened,
) -> Result<(), TestCaseError> {
    let pages: &[&str] = match opened {
        Opened::BeforeItHasARow => &[OTHER_PAGE],
        Opened::BesideTheWriter | Opened::Before => &[PAGE, OTHER_PAGE],
    };
    let engine = engine_with(pages, written, lines).await;
    let mut watch = None;
    if opened != Opened::BesideTheWriter {
        let open = watch.insert(Watch::open(&engine).await);
        match opened {
            Opened::BeforeItHasARow => open.draws_an_error().await,
            _ => open.draws("").await,
        }
    }

    let writer = Writer::start(&engine, lines);
    while writer.writes() < 10 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    let mut change = vec![format!(
        "INSERT INTO block_raw (id, parent_id, content, content_type, source_language) VALUES \
         ('{QUERY}', '{PAGE}', 'SELECT * FROM block WHERE parent_id = ''{written}'' AND id <> ''{QUERY}''', 'source', \
         'holon_sql')"
    )];
    if opened == Opened::BeforeItHasARow {
        change.extend(a_page(PAGE));
    }
    write(&engine, change).await;
    let written_before = writer.writes();
    let mut watch = match watch {
        Some(watch) => watch,
        None => Watch::open(&engine).await,
    };
    let drawn = tokio::time::timeout(HANGS, watch.draws(QUERY)).await;
    let beside = writer.writes() - written_before;
    writer.end().await;
    prop_assert!(
        drawn.is_ok(),
        "{lines} lines of {written}, opened {opened:?}: no drawing in {HANGS:?} beside {beside} \
         writes"
    );
    let rested = watch.at_rest().await;
    let fresh = Watch::open(&engine).await.at_rest().await;
    prop_assert_eq!(fresh.1.len(), lines);
    prop_assert_eq!(rested, fresh);
    Ok(())
}

async fn names(engine: &BackendEngine, sql: &str) -> BTreeSet<String> {
    let rows = engine.db_handle().query(sql, HashMap::new()).await;
    rows.expect("query")
        .iter()
        .map(|row| format!("{row:?}"))
        .collect()
}

/// The watches that the engine or the database still knows.
async fn watches(engine: &BackendEngine) -> BTreeSet<String> {
    let mut left = names(engine, "SELECT watch_key, nonce FROM watch_context").await;
    left.extend(engine.watched_places());
    left
}

/// The page is opened beside the writer again and again, each time for the
/// milliseconds of one visit. Once all is quiet no watch is left, and no view
/// that one opening beside no writer does not make.
async fn leaves_nothing_behind(lines: usize, visits: Vec<u64>) -> Result<(), TestCaseError> {
    const VIEWS: &str = "SELECT name FROM sqlite_master WHERE sql LIKE 'CREATE MATERIALIZED VIEW%'";
    let engine = engine_with(&[PAGE, OTHER_PAGE], PAGE, lines).await;
    Watch::open(&engine).await.at_rest().await;
    let views = names(&engine, VIEWS).await;
    prop_assert!(!views.is_empty());

    let writer = Writer::start(&engine, lines);
    for visit in &visits {
        let _watch = Watch::open(&engine).await;
        tokio::time::sleep(Duration::from_millis(*visit)).await;
    }
    writer.end().await;

    let gone = tokio::time::timeout(HANGS, async {
        while !watches(&engine).await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    let gone = gone.await;
    prop_assert!(gone.is_ok(), "left: {:?}", watches(&engine).await);
    let made = names(&engine, VIEWS).await;
    prop_assert!(made.is_subset(&views), "{made:?} beside {views:?}");
    Ok(())
}

fn config() -> ProptestConfig {
    ProptestConfig {
        failure_persistence: None,
        max_shrink_iters: 4,
        ..ProptestConfig::with_cases(12)
    }
}

fn run<F: Future<Output = Result<(), TestCaseError>>>(case: F) -> Result<(), TestCaseError> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(case)
}

fn the_page_draws_beside_a_writer_of(written: &str) {
    let opened = prop_oneof![
        Just(Opened::BesideTheWriter),
        Just(Opened::Before),
        Just(Opened::BeforeItHasARow),
    ];
    proptest!(config(), |(lines in 1..100usize, opened in opened)| {
        run(draws_beside_a_writer(written, lines, opened))?;
    });
}

#[test]
fn a_page_that_opens_and_closes_beside_a_writer_leaves_nothing_behind() {
    proptest!(config(), |(
        lines in 1..100usize,
        visits in prop::collection::vec(0..60u64, 1..30),
    )| {
        run(leaves_nothing_behind(lines, visits))?;
    });
}

#[test]
fn a_page_draws_beside_a_writer_of_its_lines() {
    the_page_draws_beside_a_writer_of(PAGE);
}

/// The same load without a change of the page: it shows that a red of the test
/// above is not the load of the writer.
#[test]
fn a_page_draws_beside_a_writer_of_another_page() {
    the_page_draws_beside_a_writer_of(OTHER_PAGE);
}
