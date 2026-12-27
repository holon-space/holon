//! A watched page sends an edited line once, and shows after every edit what
//! a watch that starts afterwards shows.
//!
//! The edits are writes to `block_raw`, the way every store projection writes.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use holon::api::backend_engine::BackendEngine;
use holon::api::ui_watcher::watch_ui;
use holon::di::test_helpers::create_test_engine;
use holon::entity_profile::ProfileResolving;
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
/// Only a hang guard.
const HANG_GUARD: Duration = Duration::from_secs(60);
/// A watch is quiet once it owes nothing for this long.
const QUIET: Duration = Duration::from_millis(100);

/// One write. A line index is taken modulo the lines that exist.
#[derive(Clone, Debug)]
enum Edit {
    LineText(usize, String),
    TaskWord(usize, Option<&'static str>),
    Tag(usize),
    AddLine(String),
    DeleteLine(usize),
    MoveOut(usize),
    MoveIn,
    PageText(String),
    /// The page's own query child; `None` removes it.
    Query(Option<&'static str>),
    /// The page's own render child; `None` removes it.
    Render(Option<&'static str>),
    FocusPage(bool),
}

/// Text that is plain, and text that decides how a line is drawn.
fn text() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => "[a-z ]{0,12}",
        1 => "(TODO|DONE) [a-z]{1,6}",
        1 => "[a-z]{1,6} #[a-z]{1,6}",
        1 => Just("see [[Other]]".to_string()),
        1 => Just("![](picture.png)".to_string()),
    ]
}

fn edit() -> impl Strategy<Value = Edit> {
    let query = prop_oneof![
        Just(None),
        Just(Some("SELECT * FROM block WHERE parent_id = 'block:page'")),
        Just(Some(
            "SELECT * FROM block WHERE parent_id = 'block:other-page'"
        )),
    ];
    let render = prop_oneof![
        Just(None),
        Just(Some("list(#{item_template: render_entity()})")),
        Just(Some("text(col(\"content\"))")),
    ];
    prop_oneof![
        4 => (any::<usize>(), text()).prop_map(|(i, t)| Edit::LineText(i, t)),
        1 => (any::<usize>(), prop_oneof![Just(None), Just(Some("TODO")), Just(Some("DONE"))])
            .prop_map(|(i, word)| Edit::TaskWord(i, word)),
        1 => any::<usize>().prop_map(Edit::Tag),
        1 => text().prop_map(Edit::AddLine),
        1 => any::<usize>().prop_map(Edit::DeleteLine),
        1 => any::<usize>().prop_map(Edit::MoveOut),
        1 => Just(Edit::MoveIn),
        1 => text().prop_map(Edit::PageText),
        1 => query.prop_map(Edit::Query),
        1 => render.prop_map(Edit::Render),
        1 => any::<bool>().prop_map(Edit::FocusPage),
    ]
}

type Statement = (String, Vec<turso::Value>);

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn sql(text: String) -> Statement {
    (text, Vec::new())
}

fn set_child(kind: &str, language: &str, content: Option<&str>) -> Vec<Statement> {
    let id = quoted(&format!("block:page::{kind}"));
    let delete = sql(format!("DELETE FROM block_raw WHERE id = {id}"));
    let insert = content.map(|content| {
        sql(format!(
            "INSERT INTO block_raw (id, parent_id, content, content_type, source_language) VALUES \
             ({id}, '{PAGE}', {}, 'source', '{language}')",
            quoted(content)
        ))
    });
    std::iter::once(delete).chain(insert).collect()
}

/// The lines of the watched page, by the ids they were written with.
struct Page {
    engine: Arc<BackendEngine>,
    lines: Vec<String>,
    moved_out: Vec<String>,
    created: usize,
}

impl Page {
    async fn with_lines(n: usize) -> Self {
        let mut page = Self {
            engine: create_test_engine().await.expect("boot an engine"),
            lines: Vec::new(),
            moved_out: Vec::new(),
            created: 0,
        };
        let mut statements: Vec<_> = [PAGE, OTHER_PAGE]
            .iter()
            .flat_map(|id| {
                [
                    sql(format!(
                        "INSERT INTO block_raw (id, parent_id, content) VALUES ('{id}', \
                         'sentinel:no_parent', 'a page')"
                    )),
                    sql(format!(
                        "INSERT INTO block_tags (block_id, tag) VALUES ('{id}', 'Page')"
                    )),
                ]
            })
            .collect();
        statements.extend([(1, PAGE), (2, OTHER_PAGE)].map(|(history, id)| {
            sql(format!(
                "INSERT INTO navigation_history (id, region, block_id) VALUES ({history}, \
                     'main', '{id}')"
            ))
        }));
        statements.extend(page.statements(&Edit::FocusPage(true)));
        for i in 0..n {
            statements.extend(page.statements(&Edit::AddLine(format!("line {i}"))));
        }
        page.write(statements).await;
        page
    }

    /// Empty when the edit names a line and there is none.
    fn statements(&mut self, edit: &Edit) -> Vec<Statement> {
        let line = |i: &usize| (!self.lines.is_empty()).then(|| i % self.lines.len());
        match edit {
            Edit::LineText(i, text) => line(i)
                .map(|i| {
                    sql(format!(
                        "UPDATE block_raw SET content = {} WHERE id = '{}'",
                        quoted(text),
                        self.lines[i]
                    ))
                })
                .into_iter()
                .collect(),
            Edit::TaskWord(i, word) => line(i)
                .map(|i| {
                    let properties = word.map_or("{}".to_string(), |word| {
                        format!("{{\"task_state\":\"{word}\"}}")
                    });
                    sql(format!(
                        "UPDATE block_raw SET properties = '{properties}' WHERE id = '{}'",
                        self.lines[i]
                    ))
                })
                .into_iter()
                .collect(),
            Edit::Tag(i) => line(i)
                .map(|i| {
                    sql(format!(
                        "INSERT OR IGNORE INTO block_tags (block_id, tag) VALUES ('{}', 'drawn')",
                        self.lines[i]
                    ))
                })
                .into_iter()
                .collect(),
            Edit::AddLine(text) => {
                self.created += 1;
                let id = format!("block:line-{}", self.created);
                let statement = sql(format!(
                    "INSERT INTO block_raw (id, parent_id, content) VALUES ('{id}', '{PAGE}', {})",
                    quoted(text)
                ));
                self.lines.push(id);
                vec![statement]
            }
            Edit::DeleteLine(i) => line(i)
                .map(|i| {
                    let id = self.lines.remove(i);
                    sql(format!("DELETE FROM block_raw WHERE id = '{id}'"))
                })
                .into_iter()
                .collect(),
            Edit::MoveOut(i) => line(i)
                .map(|i| {
                    let id = self.lines.remove(i);
                    let statement = sql(format!(
                        "UPDATE block_raw SET parent_id = '{OTHER_PAGE}' WHERE id = '{id}'"
                    ));
                    self.moved_out.push(id);
                    statement
                })
                .into_iter()
                .collect(),
            Edit::MoveIn => self
                .moved_out
                .pop()
                .map(|id| {
                    let statement = sql(format!(
                        "UPDATE block_raw SET parent_id = '{PAGE}' WHERE id = '{id}'"
                    ));
                    self.lines.push(id);
                    statement
                })
                .into_iter()
                .collect(),
            Edit::PageText(text) => vec![sql(format!(
                "UPDATE block_raw SET content = {} WHERE id = '{PAGE}'",
                quoted(text)
            ))],
            Edit::Query(query) => set_child("query", "holon_sql", *query),
            Edit::Render(render) => set_child("render", "render", *render),
            Edit::FocusPage(on) => vec![sql(format!(
                "INSERT OR REPLACE INTO navigation_cursor (region, history_id) VALUES ('main', {})",
                if *on { 1 } else { 2 }
            ))],
        }
    }

    async fn write(&self, statements: Vec<Statement>) {
        if statements.is_empty() {
            return;
        }
        self.engine
            .db_handle()
            .transaction(statements)
            .await
            .expect("write the edits");
    }

    async fn watch(&self) -> Watch {
        Watch::open(&self.engine, PAGE).await
    }

    async fn fresh_picture(&self) -> Picture {
        fresh_picture(&self.engine, PAGE).await
    }
}

/// What a watch that starts now shows.
async fn fresh_picture(engine: &Arc<BackendEngine>, block: &str) -> Picture {
    let mut watch = Watch::open(engine, block).await;
    let started = Instant::now();
    while watch.structures == 0 {
        assert!(
            started.elapsed() < HANG_GUARD,
            "a fresh watch draws nothing"
        );
        watch.settle().await;
    }
    watch.picture()
}

/// A fresh picture that holds `sign` or not; a fresh watch can be ahead of the
/// lookups of the profiles.
async fn fresh_picture_with(
    engine: &Arc<BackendEngine>,
    block: &str,
    sign: &str,
    holds: bool,
) -> Result<Picture, TestCaseError> {
    let started = Instant::now();
    loop {
        let fresh = fresh_picture(engine, block).await;
        if format!("{fresh:?}").contains(sign) == holds {
            return Ok(fresh);
        }
        prop_assert!(
            started.elapsed() < Duration::from_secs(10),
            "a fresh watch holds {sign}: {}, after the write({holds}): {fresh:?}",
            !holds
        );
    }
}

/// The drawing and its rows: the variants that its profile offers for each row,
/// and the row without the id of its place in a view.
type Picture = (RenderExpr, BTreeMap<String, String>);

struct Watch {
    handle: WatchHandle,
    cursor: Arc<DeliveryCursor>,
    ui: UiState,
    structures: usize,
    rows: usize,
    profiles: Arc<dyn ProfileResolving>,
}

impl Watch {
    async fn open(engine: &Arc<BackendEngine>, block: &str) -> Self {
        let cursor = Arc::new(DeliveryCursor::default());
        let block = EntityUri::parse(block).expect("a block uri");
        let handle = reporting_to(cursor.clone(), watch_ui(engine.clone(), block))
            .await
            .expect("watch the block");
        Self {
            handle,
            cursor,
            ui: UiState::new(RenderExpr::FunctionCall {
                name: "nothing yet".to_string(),
                args: Vec::new(),
            }),
            structures: 0,
            rows: 0,
            profiles: engine.profile_resolver().clone(),
        }
    }

    /// Waits until the watch shows `fresh`, at most 5 s.
    async fn comes_to(&mut self, fresh: &Picture) {
        let started = Instant::now();
        while self.picture() != *fresh && started.elapsed() < Duration::from_secs(5) {
            self.settle().await;
        }
    }

    fn apply(&mut self, event: UiEvent) {
        let seq = event.seq();
        match &event {
            UiEvent::Structure { .. } => self.structures += 1,
            UiEvent::Data { batch, .. } => self.rows += batch.inner.items.len(),
        }
        self.ui.apply_event(event);
        self.cursor.applied_through(seq);
    }

    /// Applies events until a drawing holds `sign`.
    async fn draws(&mut self, sign: &str) {
        while !format!("{:?}", self.ui.render_expr()).contains(sign) {
            let event = self.handle.recv().await.expect("the watch goes on");
            self.apply(event);
        }
    }

    /// Applies events until the watch is quiet and owes no batch.
    async fn settle(&mut self) {
        let started = Instant::now();
        loop {
            match tokio::time::timeout(QUIET, self.handle.recv()).await {
                Ok(event) => self.apply(event.expect("the watch goes on")),
                Err(_) if !self.cursor.is_lagging() => return,
                Err(_) => {}
            }
            assert!(
                started.elapsed() < HANG_GUARD,
                "the watch still owes a batch: {:?}",
                self.cursor
            );
        }
    }

    fn picture(&self) -> Picture {
        let rows = self
            .ui
            .data()
            .iter()
            .map(|(id, row)| {
                let profile = self.profiles.resolve_with_variants(row).0;
                let variants: Vec<_> = profile.variants.iter().map(|v| &v.name).collect();
                let row: BTreeMap<_, _> = row.iter().filter(|(k, _)| *k != "_rowid").collect();
                (id.clone(), format!("{variants:?} {row:?}"))
            })
            .collect();
        (self.ui.render_expr(), rows)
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

/// The number of rows sent again for each typed text on a page of `lines`.
async fn typed_texts_send_only_their_line(
    lines: usize,
    texts: Vec<(usize, String)>,
) -> Result<(), TestCaseError> {
    let mut page = Page::with_lines(lines).await;
    let mut watch = page.watch().await;
    let started = Instant::now();
    while watch.ui.data().len() < lines {
        prop_assert!(started.elapsed() < HANG_GUARD, "the page never came");
        watch.settle().await;
    }
    for (line, text) in texts {
        let before = watch.rows;
        let statements = page.statements(&Edit::LineText(line, text.clone()));
        page.write(statements).await;
        let fresh = page.fresh_picture().await;
        let started = Instant::now();
        while watch.picture() != fresh && started.elapsed() < HANG_GUARD {
            watch.settle().await;
        }
        watch.settle().await;
        prop_assert_eq!(watch.picture(), fresh);
        let sent = watch.rows - before;
        // A view may send an update as a delete and a create.
        prop_assert!(
            sent <= 2,
            "text {:?} in one line of a page of {} lines sent {} rows",
            text,
            lines,
            sent
        );
    }
    Ok(())
}

#[test]
fn a_typed_text_sends_only_its_line() {
    let plain = |i: usize| (i, format!("typed {i}"));
    for lines in [1, 10, 1000] {
        run(typed_texts_send_only_their_line(
            lines,
            vec![plain(0), plain(7)],
        ))
        .unwrap_or_else(|e| panic!("fixed page of {lines} lines: {e}"));
    }
    proptest::test_runner::TestRunner::new(ProptestConfig::with_cases(16))
        .run(
            &(
                1..30usize,
                proptest::collection::vec((any::<usize>(), text()), 1..5),
            ),
            |(lines, texts)| run(typed_texts_send_only_their_line(lines, texts)),
        )
        .unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn after_every_edit_the_picture_is_that_of_a_fresh_watch() {
    let steps = proptest::collection::vec(proptest::collection::vec(edit(), 1..4), 1..8);
    proptest::test_runner::TestRunner::new(ProptestConfig::with_cases(32))
        .run(&(0..12usize, steps), |(lines, steps)| {
            run(async {
                let mut page = Page::with_lines(lines).await;
                let mut watch = page.watch().await;
                for edits in steps {
                    let statements = edits.iter().flat_map(|e| page.statements(e)).collect();
                    page.write(statements).await;
                    let fresh = page.fresh_picture().await;
                    let started = Instant::now();
                    while watch.picture() != fresh && started.elapsed() < Duration::from_secs(10) {
                        watch.settle().await;
                    }
                    prop_assert_eq!(watch.picture(), fresh, "after {:?}", edits);
                }
                Ok(())
            })
        })
        .unwrap_or_else(|e| panic!("{e}"));
}

/// Another writer sets the text of one line of `written` after the other,
/// without a pause. The watched page then gets a query child: its drawing with
/// the query comes within 2 s, whether the page was open before or opens now.
async fn draws_beside_a_writer(
    written: &str,
    lines: usize,
    open_before: bool,
) -> Result<(), TestCaseError> {
    const SIGN: &str = "block:nowhere";
    let mut page = Page::with_lines(0).await;
    let line = |i: usize| format!("{written}-line-{i}");
    let inserts = (0..lines).map(|i| sql(block(&line(i), written, "line", "{}")));
    page.write(inserts.collect()).await;
    let mut watch = None;
    if open_before {
        let mut open = page.watch().await;
        while open.structures == 0 {
            open.settle().await;
        }
        watch = Some(open);
    }

    let writes = Arc::new(AtomicUsize::new(0));
    let updates: Vec<_> = (0..lines).map(line).collect();
    let writer = tokio::spawn({
        let (engine, writes) = (page.engine.clone(), writes.clone());
        async move {
            loop {
                let n = writes.fetch_add(1, Ordering::Relaxed);
                let id = &updates[n % updates.len()];
                let update = format!("UPDATE block_raw SET content = 'text {n}' WHERE id = '{id}'");
                let update = vec![sql(update)];
                engine.db_handle().transaction(update).await.expect("write");
            }
        }
    });
    while writes.load(Ordering::Relaxed) < 10 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    let query = "SELECT * FROM block WHERE parent_id = 'block:nowhere'";
    let statements = page.statements(&Edit::Query(Some(query)));
    page.write(statements).await;
    let written_before = writes.load(Ordering::Relaxed);
    let started = Instant::now();
    let mut watch = match watch {
        Some(watch) => watch,
        None => page.watch().await,
    };
    let in_time = tokio::time::timeout(
        Duration::from_secs(2).saturating_sub(started.elapsed()),
        watch.draws(SIGN),
    )
    .await
    .is_ok();
    let waited = started.elapsed();
    let beside = writes.load(Ordering::Relaxed) - written_before;
    writer.abort();
    let stopped = Instant::now();
    let later = tokio::time::timeout(Duration::from_secs(20), watch.draws(SIGN)).await;
    let case = format!("{lines} lines of {written}, open before: {open_before}");
    println!("{case}: in time {in_time}, waited {waited:?}, {beside} writes meanwhile");
    prop_assert!(
        in_time,
        "{}: no drawing in {:?} beside {} writes; {:?} after the writer stopped: {:?}",
        case,
        waited,
        beside,
        stopped.elapsed(),
        later.map(|()| "drawn")
    );
    Ok(())
}

fn every_page_draws_beside_a_writer_of(written: &str) {
    let config = ProptestConfig {
        failure_persistence: None,
        max_shrink_iters: 4,
        ..ProptestConfig::with_cases(12)
    };
    proptest::test_runner::TestRunner::new(config)
        .run(&(1..100usize, any::<bool>()), |(lines, open_before)| {
            run(draws_beside_a_writer(written, lines, open_before))
        })
        .unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn a_page_draws_beside_a_writer_of_its_lines() {
    every_page_draws_beside_a_writer_of(PAGE);
}

/// The same load without a change of the page: it shows that a red of the test
/// above is not the load of the writer.
#[test]
fn a_page_draws_beside_a_writer_of_another_page() {
    every_page_draws_beside_a_writer_of(OTHER_PAGE);
}

const PAUSES: [Option<u64>; 8] = [
    None,
    Some(100),
    Some(50),
    Some(20),
    Some(10),
    Some(5),
    Some(2),
    Some(0),
];

/// Milliseconds until the first drawing and until all rows, `None` when they
/// did not come, and the writes per second beside them.
struct Opening {
    drawing: Option<u128>,
    rows: Option<u128>,
    writes_per_second: f64,
}

async fn open_beside_a_writer(page: &Page, pause: Option<u64>) -> Opening {
    const GIVE_UP: Duration = Duration::from_secs(2);
    let writes = Arc::new(AtomicUsize::new(0));
    let writer = tokio::spawn({
        let (engine, writes, ids) = (page.engine.clone(), writes.clone(), page.lines.clone());
        async move {
            let Some(pause) = pause else { return };
            loop {
                let n = writes.load(Ordering::Relaxed);
                let id = &ids[n % ids.len()];
                let update = sql(format!(
                    "UPDATE block_raw SET content = 'text {n}' WHERE id = '{id}'"
                ));
                let db = engine.db_handle();
                db.transaction(vec![update]).await.expect("write");
                writes.fetch_add(1, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(pause)).await;
            }
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let before = writes.load(Ordering::Relaxed);
    let started = Instant::now();
    let mut watch = page.watch().await;
    let (mut drawing, mut rows) = (None, None);
    while rows.is_none() && started.elapsed() < GIVE_UP {
        let left = GIVE_UP.saturating_sub(started.elapsed());
        if let Ok(event) = tokio::time::timeout(left, watch.handle.recv()).await {
            watch.apply(event.expect("the watch goes on"));
        }
        let now = started.elapsed().as_millis();
        if watch.structures > 0 {
            drawing = drawing.or(Some(now));
        }
        if watch.ui.data().len() >= page.lines.len() {
            rows = Some(now);
        }
    }
    let wrote = writes.load(Ordering::Relaxed) - before;
    let writes_per_second = wrote as f64 / started.elapsed().as_secs_f64();
    writer.abort();
    Opening {
        drawing,
        rows,
        writes_per_second,
    }
}

fn print_openings(visit: &str, lines: usize, pause: Option<u64>, openings: &[Opening]) {
    let rate = openings[0].writes_per_second;
    let drawings: Vec<_> = openings.iter().map(|o| o.drawing).collect();
    let rows: Vec<_> = openings.iter().map(|o| o.rows).collect();
    println!("[pause]\t{visit}\t{lines}\t{pause:?}\t{rate:.0}\t{drawings:?}\t{rows:?}");
}

/// Prints when a page that opens beside a writer of its lines has its first
/// drawing and all its rows, by the pause between two writes: a page that was
/// open before, so its views exist, and a page that nobody has opened yet.
#[test]
#[ignore = "a measurement for a release build"]
fn the_pause_at_which_a_page_stays_empty() {
    println!("[pause]\tvisit\tlines\tpause ms\twrites/s\tdrawing ms\tall rows ms");
    for lines in [10, 100, 1000] {
        run(async {
            let page = Page::with_lines(lines).await;
            let mut first = page.watch().await;
            while first.ui.data().len() < lines {
                first.settle().await;
            }
            drop(first);
            for pause in PAUSES {
                let mut openings = Vec::new();
                for _ in 0..3 {
                    openings.push(open_beside_a_writer(&page, pause).await);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                print_openings("later", lines, pause, &openings);
            }
            Ok(())
        })
        .expect("measure");
    }
    for pause in PAUSES {
        run(async {
            let mut openings = Vec::new();
            for _ in 0..3 {
                let page = Page::with_lines(100).await;
                openings.push(open_beside_a_writer(&page, pause).await);
            }
            print_openings("first", 100, pause, &openings);
            Ok(())
        })
        .expect("measure");
    }
}

fn block(id: &str, parent: &str, content: &str, properties: &str) -> String {
    format!(
        "INSERT INTO block_raw (id, parent_id, content, properties) VALUES ('{id}', '{parent}', \
         {}, '{properties}')",
        quoted(content)
    )
}

fn source(id: &str, parent: &str, language: &str, content: &str) -> String {
    format!(
        "INSERT INTO block_raw (id, parent_id, content, content_type, source_language) VALUES \
         ('{id}', '{parent}', {}, 'source', '{language}')",
        quoted(content)
    )
}

/// `watched` stays the picture of a fresh watch while `write` switches one of
/// its inputs, first on; `write(false)` is the state of the setup. After
/// `write(true)` the picture holds `sign`.
fn an_open_watch_follows(
    watched: &str,
    setup: Vec<String>,
    cases: u32,
    sign: &str,
    write: impl Fn(bool) -> String,
) {
    let config = ProptestConfig {
        failure_persistence: None,
        max_shrink_iters: 4,
        ..ProptestConfig::with_cases(cases)
    };
    let steps = proptest::collection::vec(any::<bool>(), 1..5);
    proptest::test_runner::TestRunner::new(config)
        .run(&steps, |steps| {
            run(async {
                let engine = create_test_engine().await.expect("boot an engine");
                let db = engine.db_handle();
                let setup = setup.iter().cloned().map(sql).collect();
                db.transaction(setup).await.expect("write the setup");
                // The profiles of the setup reach the resolver on their own.
                let board = holon_api::EntityName::new("test_board");
                let started = Instant::now();
                while engine
                    .profile_resolver()
                    .resolve_collection_variants_named(&board)
                    .is_none()
                {
                    prop_assert!(started.elapsed() < HANG_GUARD, "the profile never came");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }

                let first = fresh_picture(&engine, watched).await;
                prop_assert!(!format!("{first:?}").contains(sign), "{:?}", first);
                let mut watch = Watch::open(&engine, watched).await;
                watch.comes_to(&first).await;
                prop_assert_eq!(&watch.picture(), &first, "wrong before the first step");
                for step in std::iter::once(true).chain(steps) {
                    db.transaction(vec![sql(write(step))]).await.expect("write");
                    let fresh = fresh_picture_with(&engine, watched, sign, step).await?;
                    watch.comes_to(&fresh).await;
                    prop_assert_eq!(watch.picture(), fresh, "after write({})", step);
                }
                Ok(())
            })
        })
        .unwrap_or_else(|e| panic!("{watched}, {sign}: {e}"));
}

/// Two perspectives, the profile that one of them names, and a page below
/// another page with a query on its own path.
fn world() -> Vec<String> {
    const NONE: &str = "sentinel:no_parent";
    const ROOT: &str = "block:root-layout";
    const QUERY: &str = "SELECT * FROM block WHERE parent_id = 'block:other-page'";
    let profile = "entity_name: test_board\ncomputed: {}\nvariants:\n  - name: board_view\n    \
                   priority: 0\n    render: 'board(#{item_template: render_entity(), lane_field: \
                   \"task_state\"})'\n";
    vec![
        block(ROOT, NONE, "root", "{}"),
        block("block:first-panel", ROOT, "first", "{}"),
        source(
            "block:first-panel::src",
            "block:first-panel",
            "holon_sql",
            QUERY,
        ),
        block(
            "block:tasks",
            NONE,
            "tasks",
            "{\"perspective_profile\":\"test_board\"}",
        ),
        block("block:tasks-panel", "block:tasks", "panel", "{}"),
        source(
            "block:tasks-panel::src",
            "block:tasks-panel",
            "holon_sql",
            QUERY,
        ),
        source("block:profile", NONE, "holon_entity_profile_yaml", profile),
        block("block:nested", "block:line", "nested", "{}"),
        block(OTHER_PAGE, NONE, "other", "{}"),
        block("block:above", NONE, "above", "{}"),
        block(PAGE, "block:above", "page", "{}"),
        block("block:line", PAGE, "line", "{}"),
        source(
            "block:page::query",
            PAGE,
            "holon_sql",
            "SELECT * FROM block_with_path WHERE path LIKE $context_path_prefix || '%'",
        ),
    ]
}

#[test]
fn a_query_on_the_path_follows_a_moved_ancestor() {
    let sign = "/block:other-page/block:above/block:page";
    an_open_watch_follows(PAGE, world(), 8, sign, |on| {
        let parent = if on { OTHER_PAGE } else { "sentinel:no_parent" };
        format!("UPDATE block_raw SET parent_id = '{parent}' WHERE id = 'block:above'")
    });
}

fn point_to_tasks(on: bool) -> String {
    let properties = if on {
        "{\"active_perspective\":\"block:tasks\"}"
    } else {
        "{}"
    };
    format!("UPDATE block_raw SET properties = '{properties}' WHERE id = 'block:root-layout'")
}

#[test]
fn a_panel_follows_the_active_perspective() {
    an_open_watch_follows("block:tasks-panel", world(), 8, "board", point_to_tasks);
}

#[test]
fn the_root_follows_a_panel_of_the_active_perspective() {
    let mut setup = world();
    setup.push(point_to_tasks(true));
    an_open_watch_follows("block:root-layout", setup, 8, "drawer", |on| {
        let properties = if on {
            "{\"collapse_to\":\"drawer\"}"
        } else {
            "{}"
        };
        format!("UPDATE block_raw SET properties = '{properties}' WHERE id = 'block:tasks-panel'")
    });
}

/// `PAGE` with a line and a block below the line, in focus and without a query.
fn focused_page() -> Vec<String> {
    let mut setup = world();
    setup.push("DELETE FROM block_raw WHERE id = 'block:page::query'".to_string());
    setup.push(format!(
        "INSERT INTO navigation_history (id, region, block_id) VALUES (1, 'main', '{PAGE}')"
    ));
    setup.push(
        "INSERT OR REPLACE INTO navigation_cursor (region, history_id) VALUES ('main', 1)"
            .to_string(),
    );
    setup
}

#[test]
fn a_page_follows_profiles_that_read_a_field_of_a_block() {
    let variant = |name: &str, condition: &str| {
        format!(
            "  - name: {name}\n    priority: 9\n    condition: '{condition}'\n    render: \
             'text(col(\"content\"))'\n"
        )
    };
    let profile = [
        "entity_name: block\ncomputed: {}\nvariants:\n".to_string(),
        variant(
            "by_tag",
            r#"is_def_var("tags") && tags != () && tags.contains("drawn")"#,
        ),
        variant("by_property", r#"is_def_var("color") && color == "red""#),
        variant(
            "by_task",
            r#"is_def_var("task_state") && task_state == "TODO""#,
        ),
    ]
    .concat();
    let mut setup = focused_page();
    setup.push(source(
        "block:block-profile",
        "sentinel:no_parent",
        "holon_entity_profile_yaml",
        &profile,
    ));
    for id in [PAGE, "block:line", "block:nested"] {
        let tag = |on: bool| {
            if on {
                format!("INSERT OR IGNORE INTO block_tags (block_id, tag) VALUES ('{id}', 'drawn')")
            } else {
                format!("DELETE FROM block_tags WHERE block_id = '{id}'")
            }
        };
        let property = |json: &'static str| {
            move |on: bool| {
                let json = if on { json } else { "{}" };
                format!("UPDATE block_raw SET properties = '{json}' WHERE id = '{id}'")
            }
        };
        an_open_watch_follows(PAGE, setup.clone(), 3, "by_tag", tag);
        let color = property("{\"color\":\"red\"}");
        an_open_watch_follows(PAGE, setup.clone(), 3, "by_property", color);
        let task = property("{\"task_state\":\"TODO\"}");
        an_open_watch_follows(PAGE, setup.clone(), 3, "by_task", task);
    }
}

fn query_child_of_a_line(on: bool) -> String {
    if on {
        source(
            "block:line::query",
            "block:line",
            "holon_sql",
            "SELECT * FROM block WHERE parent_id = 'block:other-page'",
        )
        .replace("INSERT INTO", "INSERT OR REPLACE INTO")
    } else {
        "DELETE FROM block_raw WHERE id = 'block:line::query'".to_string()
    }
}

/// The bundled profile draws a block with a query child in another way, but
/// the row of the block does not change when the child comes.
#[test]
fn a_page_follows_the_query_child_of_a_line() {
    let setup = focused_page();
    an_open_watch_follows(PAGE, setup, 8, "query_block", query_child_of_a_line);
}

/// The same without an open page: only the lookup of the profile is asked.
#[test]
fn a_page_opened_later_knows_the_query_child_of_a_line() {
    let config = ProptestConfig {
        failure_persistence: None,
        max_shrink_iters: 4,
        ..ProptestConfig::with_cases(8)
    };
    let steps = proptest::collection::vec(any::<bool>(), 1..5);
    proptest::test_runner::TestRunner::new(config)
        .run(&steps, |steps| {
            run(async {
                let engine = create_test_engine().await.expect("boot an engine");
                let db = engine.db_handle();
                let setup = focused_page().into_iter().map(sql).collect();
                db.transaction(setup).await.expect("write the setup");
                for step in std::iter::once(true).chain(steps) {
                    let write = sql(query_child_of_a_line(step));
                    db.transaction(vec![write]).await.expect("write");
                    fresh_picture_with(&engine, PAGE, "query_block", step).await?;
                }
                Ok(())
            })
        })
        .unwrap_or_else(|e| panic!("{e}"));
}
