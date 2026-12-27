//! A watched page sends an edited line once, and shows after every edit what
//! a watch that starts afterwards shows.
//!
//! The edits are writes to `block_raw`, the way every store projection writes.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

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
        let cursor = Arc::new(DeliveryCursor::default());
        let page = EntityUri::parse(PAGE).expect("a block uri");
        let handle = reporting_to(cursor.clone(), watch_ui(self.engine.clone(), page))
            .await
            .expect("watch the page");
        Watch {
            handle,
            cursor,
            ui: UiState::new(RenderExpr::FunctionCall {
                name: "nothing yet".to_string(),
                args: Vec::new(),
            }),
            structures: 0,
            rows: 0,
        }
    }

    /// What a watch that starts now shows.
    async fn fresh_picture(&self) -> Picture {
        let mut watch = self.watch().await;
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
}

/// The drawing and its rows, each row without the id of its place in a view.
type Picture = (RenderExpr, BTreeMap<String, String>);

struct Watch {
    handle: WatchHandle,
    cursor: Arc<DeliveryCursor>,
    ui: UiState,
    structures: usize,
    rows: usize,
}

impl Watch {
    /// Applies events until the watch is quiet and owes no batch.
    async fn settle(&mut self) {
        let started = Instant::now();
        loop {
            match tokio::time::timeout(QUIET, self.handle.recv()).await {
                Ok(event) => {
                    let event = event.expect("the watch goes on");
                    let seq = event.seq();
                    match &event {
                        UiEvent::Structure { .. } => self.structures += 1,
                        UiEvent::Data { batch, .. } => self.rows += batch.inner.items.len(),
                    }
                    self.ui.apply_event(event);
                    self.cursor.applied_through(seq);
                }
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
                let row: BTreeMap<_, _> = row.iter().filter(|(k, _)| *k != "_rowid").collect();
                (id.clone(), format!("{row:?}"))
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
