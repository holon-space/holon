//! "Turn into page" on a line whose title belongs to a page that exists: a
//! page of that title with content stays as it is and the command refuses, an
//! empty page is filled, and one undo takes each success back.
//!
//! @pbt kind harness
//! @pbt covers turn-into-page-keeps-the-page — convert_block_to_page never
//!   writes over the page of the line's title that has content, with and
//!   without Loro (pages of a destination path are not checked)

#![cfg(feature = "pbt")]

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures::FutureExt;
use holon_api::Value;
use holon_api::link_parser::PageId;
use holon_filesystem::FileSystem;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;
use proptest::prelude::*;

const TITLE: &str = "Big Plan";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Page {
    Absent,
    Empty,
    Text,
    Tag,
    Property,
    Child,
    /// The page with a text, under another page now.
    MovedAway,
    /// Only its place tells it from a page to fill.
    EmptyMovedAway,
}

const PAGES: [Page; 8] = [
    Page::Absent,
    Page::Empty,
    Page::Text,
    Page::Tag,
    Page::Property,
    Page::Child,
    Page::MovedAway,
    Page::EmptyMovedAway,
];

const OTHER_TITLE: &str = "Other plan";
const SPELLINGS: [&str; 4] = [TITLE, "bIG pLAN", "Big  Plan", OTHER_TITLE];

/// One line in a page of its own, and the page that may hold its title.
#[derive(Clone, Copy, Debug)]
struct Scenario {
    page: Page,
    /// The page holds the id its path derives, or one of its own.
    derived_id: bool,
    line: &'static str,
    line_has_text: bool,
    line_has_child: bool,
    twice: bool,
}

fn scenario() -> impl Strategy<Value = Scenario> {
    (
        prop::sample::select(PAGES.to_vec()),
        any::<bool>(),
        prop::sample::select(SPELLINGS.to_vec()),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(page, derived_id, line, line_has_text, line_has_child, twice)| Scenario {
                page,
                derived_id,
                line,
                line_has_text,
                line_has_child,
                twice,
            },
        )
}

fn members() -> Vec<Scenario> {
    let same = |page| Scenario {
        page,
        derived_id: true,
        line: TITLE,
        line_has_text: false,
        line_has_child: true,
        twice: false,
    };
    let mut out: Vec<Scenario> = PAGES.into_iter().map(same).collect();
    out.extend(SPELLINGS.map(|line| Scenario {
        line,
        ..same(Page::Text)
    }));
    // Found by its place alone, in each spelling.
    out.extend(SPELLINGS.map(|line| Scenario {
        line,
        derived_id: false,
        ..same(Page::Text)
    }));
    out.extend([true, false].map(|line_has_child| Scenario {
        line_has_child,
        twice: true,
        ..same(Page::Absent)
    }));
    out.extend(
        [Page::Absent, Page::Empty, Page::Text, Page::MovedAway].map(|page| Scenario {
            line_has_text: true,
            line_has_child: false,
            twice: true,
            ..same(page)
        }),
    );
    out.push(Scenario {
        line_has_text: true,
        ..same(Page::Absent)
    });
    // The page has no content after the first run, and the line links to it.
    out.push(Scenario {
        line_has_child: false,
        twice: true,
        ..same(Page::Empty)
    });
    out
}

impl Scenario {
    fn page_id(&self, n: usize) -> String {
        if !self.derived_id {
            return format!("own-{n}");
        }
        PageId::for_path(&format!("Home{n}/{TITLE}"))
            .expect("page id")
            .as_str()
            .trim_start_matches("block:")
            .to_string()
    }

    fn files(&self, n: usize) -> Vec<(String, String)> {
        let kid = if self.line_has_child {
            format!("** kid\n:PROPERTIES:\n:ID: kid-{n}\n:END:\n")
        } else {
            String::new()
        };
        let text = if self.line_has_text {
            "A detail.\n"
        } else {
            ""
        };
        let mut files = vec![(
            format!("Home{n}.org"),
            format!(
                "#+ID: home-{n}\n* {}\n:PROPERTIES:\n:ID: line-{n}\n:END:\n{text}{kid}",
                self.line
            ),
        )];
        let body = match self.page {
            Page::Absent => return files,
            Page::Empty | Page::Tag | Page::Property | Page::EmptyMovedAway => String::new(),
            Page::Text | Page::MovedAway => "\nA sentence of the person.\n".to_string(),
            Page::Child => format!("* Own note\n:PROPERTIES:\n:ID: note-{n}\n:END:\n"),
        };
        files.push((
            format!("Home{n}/{TITLE}.org"),
            format!("#+ID: {}\n{body}", self.page_id(n)),
        ));
        files
    }

    /// What a file does not carry into the page is written by an operation.
    async fn finish_page(&self, session: &TestEnvironment, n: usize) {
        let text = |s: &str| Value::String(s.to_string());
        let (op, params) = match self.page {
            Page::Tag => (
                "set_field",
                vec![
                    ("field", text("tags")),
                    ("value", Value::Array(vec![text("Page"), text("work")])),
                ],
            ),
            Page::Property => (
                "set_field",
                vec![("field", text("effort")), ("value", text("3"))],
            ),
            Page::MovedAway | Page::EmptyMovedAway => {
                ("move_block", vec![("parent_id", text("block:elsewhere"))])
            }
            Page::Absent | Page::Empty | Page::Text | Page::Child => return,
        };
        let id = text(&format!("block:{}", self.page_id(n)));
        let params = params
            .into_iter()
            .chain([("id", id)])
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        session
            .execute_operation("block", op, params)
            .await
            .expect("prepare the page");
    }

    fn refused(&self) -> bool {
        let there = match self.page {
            Page::Absent | Page::Empty => false,
            Page::Text | Page::Tag | Page::Property | Page::Child => true,
            // Only the id its old path derives still points to it.
            Page::MovedAway | Page::EmptyMovedAway => self.derived_id,
        };
        there && self.line != OTHER_TITLE
    }
}

/// Every org file, and every row's place and text.
#[derive(Debug, PartialEq)]
struct Seen {
    files: Vec<(String, String)>,
    rows: Vec<[String; 3]>,
}

async fn seen(session: &TestEnvironment) -> Seen {
    session.settle().await;
    let scan = FileSystem::scan_directory(session.org_fs.as_ref(), session.org_root())
        .await
        .expect("scan org dir");
    let mut files = Vec::new();
    for path in &scan.files {
        let text = FileSystem::read_to_string(session.org_fs.as_ref(), path)
            .await
            .expect("read org file");
        files.push((path.display().to_string(), text));
    }
    files.sort();
    let rows = session
        .query_sql("SELECT id, parent_id, content FROM block_raw ORDER BY id")
        .await
        .expect("read the rows")
        .iter()
        .map(|row| {
            ["id", "parent_id", "content"].map(|column| {
                row.get(column)
                    .and_then(|v| v.as_string())
                    .unwrap_or_default()
                    .to_string()
            })
        })
        .collect();
    Seen { files, rows }
}

/// The lines and rows that `now` lost (`-`) and gained (`+`).
fn difference(before: &Seen, now: &Seen) -> Vec<String> {
    let items = |seen: &Seen| -> Vec<String> {
        let lines = seen
            .files
            .iter()
            .flat_map(|(path, text)| text.lines().map(move |line| format!("{path}: {line}")));
        let rows = seen.rows.iter().map(|row| format!("row {row:?}"));
        lines.chain(rows).collect()
    };
    let (old, new) = (items(before), items(now));
    let lost = old.iter().filter(|i| !new.contains(i));
    let gained = new.iter().filter(|i| !old.contains(i));
    lost.map(|i| format!("- {i}"))
        .chain(gained.map(|i| format!("+ {i}")))
        .collect()
}

async fn assert_as_before(session: &TestEnvironment, before: &Seen, what: &str) {
    let now = seen(session).await;
    let changed = difference(before, &now);
    assert!(now == *before, "{what}: changed {changed:#?}");
}

async fn history(session: &TestEnvironment) -> (bool, bool) {
    (
        session.engine().can_undo().await,
        session.engine().can_redo().await,
    )
}

async fn turn_into_page(session: &TestEnvironment, n: usize) -> Result<(), String> {
    let params = HashMap::from([(
        "target".to_string(),
        Value::String(format!("block:line-{n}")),
    )]);
    let start = std::time::Instant::now();
    let outcome = session
        .execute_operation("block", "convert_block_to_page", params)
        .await;
    eprintln!("[turn-into-page] #{n} took {:?}", start.elapsed());
    outcome.map_err(|e| format!("{e:#}"))
}

async fn undo(session: &TestEnvironment, what: &str) {
    let outcome = session.engine().undo().await.expect(what);
    assert!(outcome.applied(), "{what}: undo applies, got {outcome:?}");
}

fn folded(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// How many pages titled like `line` hold the line's child.
async fn pages_with_the_child(session: &TestEnvironment, n: usize, line: &str) -> usize {
    session
        .query_sql(&format!(
            "SELECT p.content FROM block_raw k JOIN block_raw p ON p.id = k.parent_id JOIN \
             block_tags t ON t.block_id = p.id AND t.tag = 'Page' WHERE k.id = 'block:kid-{n}'"
        ))
        .await
        .expect("the page of the child")
        .iter()
        .filter(|row| {
            row.get("content")
                .and_then(|v| v.as_string())
                .is_some_and(|text| folded(holon_api::block::title_of(text)) == folded(line))
        })
        .count()
}

/// Run the command, judge it, and leave the state from before it.
async fn command_and_back(
    session: &TestEnvironment,
    n: usize,
    scenario: &Scenario,
    refused: bool,
    moves_child: bool,
    what: &str,
) {
    let line = scenario.line;
    let before = seen(session).await;
    let could = history(session).await;
    match turn_into_page(session, n).await {
        Err(notice) => {
            assert_as_before(session, &before, &format!("{what}: {notice}")).await;
            assert!(refused, "{what}: must succeed, got: {notice}");
            assert_eq!(history(session).await, could, "{what}: the undo list");
            assert!(
                folded(&notice).contains(&folded(line)),
                "{what}: the notice names the page, got: {notice}"
            );
            let place = match scenario.page {
                Page::MovedAway | Page::EmptyMovedAway if scenario.refused() => "Elsewhere",
                _ => "exists already",
            };
            assert!(
                notice.contains(place),
                "{what}: the notice says where the page is, got: {notice}"
            );
        }
        Ok(()) => {
            assert!(!refused, "{what}: must refuse, but the command succeeded");
            session.settle().await;
            if moves_child {
                let homes = pages_with_the_child(session, n, line).await;
                assert_eq!(homes, 1, "{what}: the child moved to the page");
            }
            undo(session, what).await;
            assert_as_before(session, &before, &format!("{what}: after undo")).await;
        }
    }
}

async fn check(rt: Arc<tokio::runtime::Runtime>, loro: bool, scenarios: &[Scenario]) {
    let mut builder =
        TestEnvironmentBuilder::new().with_org_file("Elsewhere.org", "#+ID: elsewhere\n* note\n");
    if !loro {
        builder = builder.without_loro();
    }
    for (n, scenario) in scenarios.iter().enumerate() {
        for (path, text) in scenario.files(n) {
            builder = builder.with_org_file(path, text);
        }
    }
    let session = builder.build(rt).await.expect("boot");
    session.settle().await;
    // Each scenario has a page of its own, so one red hides no other.
    let mut reds = Vec::new();
    for (n, scenario) in scenarios.iter().enumerate() {
        let what = format!("loro={loro} #{n} {scenario:?}");
        eprintln!("[turn-into-page] {what}");
        let judged = AssertUnwindSafe(judge(&session, n, scenario, &what));
        if judged.catch_unwind().await.is_err() {
            reds.push(what);
        }
    }
    assert!(reds.is_empty(), "red scenarios: {reds:#?}");
}

async fn judge(session: &TestEnvironment, n: usize, scenario: &Scenario, what: &str) {
    scenario.finish_page(session, n).await;
    let refused = scenario.refused();
    let has_child = scenario.line_has_child;
    command_and_back(session, n, scenario, refused, has_child, what).await;
    if scenario.twice && !refused {
        turn_into_page(session, n).await.expect(what);
        let again = format!("{what}, second time");
        command_and_back(session, n, scenario, true, false, &again).await;
        undo(session, &again).await;
    }
}

fn run(loro: bool, scenarios: &[Scenario]) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("rt"),
    );
    rt.block_on(check(rt.clone(), loro, scenarios));
}

#[test]
fn each_kind_of_page_and_each_spelling_with_loro() {
    run(true, &members());
}

#[test]
fn each_kind_of_page_and_each_spelling_without_loro() {
    run(false, &members());
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 4,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn a_page_with_content_is_never_written_over(
        loro in any::<bool>(),
        scenarios in proptest::collection::vec(scenario(), 3..8)
    ) {
        run(loro, &scenarios);
    }
}
