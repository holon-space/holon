//! "Turn into page" on a line whose title belongs to a page that exists: a
//! page of that title with content stays as it is and the command refuses, an
//! empty page is filled, and one undo takes each success back.
//!
//! On a destination path, also when a link makes the path, a page that holds
//! the id of its path keeps its content. At its place with its title it is
//! used; without a title and with content the command refuses. One undo takes
//! "Turn into page" back; a link has no undo entry.
//!
//! @pbt kind harness
//! @pbt covers turn-into-page-keeps-the-page — convert_block_to_page never
//!   writes over the page of the line's title that has content, with and
//!   without Loro
//! @pbt covers pages-of-a-path-keep-their-content — convert_block_to_page with
//!   a destination path and create_page_from_link look at each page of the path
//!   that SQL calls missing, by its derived id, in the write authority before
//!   the first write

#![cfg(feature = "pbt")]

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use holon_api::EntityName;
use holon_api::OpOrigin;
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

/// What stands at one page of a destination path before the command.
#[derive(Clone, Copy, Debug)]
struct Stop {
    page: Page,
    /// A page without a title has a blank first line.
    titled: bool,
    /// Loro has the page and SQL not yet.
    late: bool,
}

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
    /// The pages of the destination path, root first; none = no path is given.
    path: [Option<Stop>; 2],
    /// A link makes the path, instead of "Turn into page".
    from_link: bool,
}

fn stop() -> impl Strategy<Value = Stop> {
    (
        prop::sample::select(PAGES.to_vec()),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(|(page, titled, late)| Stop { page, titled, late })
}

/// A page stands below the first one only when that one is at its place, and
/// SQL cannot have a page before the page above it.
fn path_of(first: Stop, second: Option<Stop>) -> [Option<Stop>; 2] {
    let second = second.map(|mut second| {
        if second.at_place() && !first.at_place() {
            second.page = Page::Absent;
        }
        second.late |= second.at_place() && first.late;
        second
    });
    [Some(first), second]
}

fn no_path() -> impl Strategy<Value = [Option<Stop>; 2]> {
    Just([None, None])
}

fn some_path() -> impl Strategy<Value = [Option<Stop>; 2]> {
    (stop(), proptest::option::of(stop())).prop_map(|(first, second)| path_of(first, second))
}

fn scenario(path: impl Strategy<Value = [Option<Stop>; 2]>) -> impl Strategy<Value = Scenario> {
    (
        prop::sample::select(PAGES.to_vec()),
        any::<bool>(),
        prop::sample::select(SPELLINGS.to_vec()),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        path,
        any::<bool>(),
    )
        .prop_map(
            |(page, derived_id, line, line_has_text, line_has_child, twice, path, from_link)| {
                Scenario {
                    page,
                    derived_id,
                    line,
                    line_has_text,
                    line_has_child,
                    twice,
                    path,
                    from_link,
                }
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
        path: [None, None],
        from_link: false,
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

/// Each kind of page at each place of the path, for both commands.
fn path_members() -> Vec<Scenario> {
    let stop = |page, titled, late| Stop { page, titled, late };
    let mut paths = Vec::new();
    for late in [false, true] {
        for page in PAGES {
            paths.push([Some(stop(page, false, late)), None]);
        }
        paths.push([Some(stop(Page::Text, true, late)), None]);
        let above = stop(Page::Tag, true, false);
        for page in [Page::Empty, Page::Text] {
            paths.push(path_of(above, Some(stop(page, false, late))));
        }
        // The second page is refused when the first is not there yet.
        let absent = stop(Page::Absent, true, false);
        paths.push(path_of(absent, Some(stop(Page::MovedAway, true, late))));
    }
    let of = |path, from_link| Scenario {
        page: Page::Absent,
        derived_id: true,
        line: TITLE,
        line_has_text: false,
        line_has_child: true,
        twice: false,
        path,
        from_link,
    };
    paths
        .into_iter()
        .flat_map(|path| [of(path, false), of(path, true)])
        .collect()
}

impl Stop {
    fn at_place(&self) -> bool {
        !matches!(
            self.page,
            Page::Absent | Page::MovedAway | Page::EmptyMovedAway
        )
    }

    fn content(&self, name: &str) -> String {
        let title = if self.titled { name } else { "" };
        match self.page {
            Page::Text | Page::MovedAway => format!("{title}\nA sentence of the person."),
            _ => title.to_string(),
        }
    }
}

/// One page of the path of a scenario, with its derived id.
struct PathPage {
    stop: Stop,
    name: String,
    path: String,
    id: String,
    parent: String,
}

impl PathPage {
    fn note(&self) -> String {
        format!("{}-note", self.id)
    }

    async fn make(&self, session: &TestEnvironment) {
        let text = |s: &str| Value::String(s.to_string());
        if self.stop.page == Page::Absent {
            return;
        }
        let parent = match self.stop.at_place() {
            true => self.parent.as_str(),
            false => "block:elsewhere",
        };
        let page = vec![
            ("id", text(&self.id)),
            ("parent_id", text(parent)),
            ("content", text(&self.stop.content(&self.name))),
            ("tags", Value::Array(vec![text("Page")])),
        ];
        prepare(session, "create", page).await;
        if self.stop.page == Page::Child {
            let note = vec![
                ("id", text(&self.note())),
                ("parent_id", text(&self.id)),
                ("content", text("Own note")),
            ];
            prepare(session, "create", note).await;
        }
        if self.stop.at_place() {
            finish(session, self.stop.page, &self.id).await;
        }
    }

    /// What the store holds of this page, in the words of [`held`].
    fn facts(&self, content: &str) -> Vec<String> {
        if self.stop.page == Page::Absent {
            return Vec::new();
        }
        let mut facts = vec![
            format!("{} text {content:?}", self.id),
            format!("{} tag Page", self.id),
        ];
        match self.stop.page {
            Page::Tag => facts.push(format!("{} tag work", self.id)),
            Page::Property => facts.push(format!("{} effort", self.id)),
            Page::Child => facts.push(format!("{} under {}", self.note(), self.id)),
            _ => {}
        }
        facts
    }
}

/// Text, place, tags and effort of every row.
async fn held(session: &TestEnvironment) -> BTreeSet<String> {
    let rows = |sql: &'static str| async move { session.query_sql(sql).await.expect(sql) };
    let mut out = BTreeSet::new();
    for row in rows("SELECT id, parent_id, content, properties FROM block_raw").await {
        let get = |key: &str| {
            let text = row.get(key).and_then(|v| v.as_string());
            text.unwrap_or_default().to_string()
        };
        let id = get("id");
        out.insert(format!("{id} text {:?}", get("content")));
        out.insert(format!("{id} under {}", get("parent_id")));
        if format!("{:?}", row.get("properties")).contains("effort") {
            out.insert(format!("{id} effort"));
        }
    }
    for row in rows("SELECT block_id, tag FROM block_tags").await {
        let get = |key: &str| {
            let text = row.get(key).and_then(|v| v.as_string());
            text.expect(key).to_string()
        };
        out.insert(format!("{} tag {}", get("block_id"), get("tag")));
    }
    out
}

fn ids(seen: &Seen) -> BTreeSet<String> {
    seen.rows.iter().map(|[id, ..]| id.clone()).collect()
}

fn assert_holds(held: &BTreeSet<String>, wanted: &[String], what: &str) {
    let gone: Vec<_> = wanted.iter().filter(|fact| !held.contains(*fact)).collect();
    assert!(gone.is_empty(), "{what}: gone from the store: {gone:#?}");
}

/// The step runs as an agent, so the undo list holds only the command.
async fn prepare(session: &TestEnvironment, op: &str, params: Vec<(&str, Value)>) {
    let params = params.into_iter().map(|(k, v)| (Arc::from(k), v)).collect();
    let agent = OpOrigin::Agent {
        session_id: "prepare".to_string(),
        tool_call_id: op.to_string(),
    };
    session
        .engine()
        .execute_operation(&EntityName::new("block"), op, params, agent)
        .await
        .expect("prepare the page");
}

/// What a file or a create does not carry into the page is written by an
/// operation.
async fn finish(session: &TestEnvironment, page: Page, id: &str) {
    let text = |s: &str| Value::String(s.to_string());
    let (op, mut params) = match page {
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
    params.push(("id", text(id)));
    prepare(session, op, params).await;
}

impl Scenario {
    fn path_pages(&self, n: usize) -> Vec<PathPage> {
        let mut parent = "sentinel:no_parent".to_string();
        let mut path = String::new();
        let mut out = Vec::new();
        for (stop, name) in self.path.iter().zip(["Area", "Sub"]) {
            let Some(stop) = stop else { break };
            let name = format!("{name}{n}");
            path = match path.is_empty() {
                true => name.clone(),
                false => format!("{path}/{name}"),
            };
            let id = PageId::for_path(&path)
                .expect("page id")
                .as_str()
                .to_string();
            out.push(PathPage {
                stop: *stop,
                name,
                path: path.clone(),
                id: id.clone(),
                parent: std::mem::replace(&mut parent, id),
            });
        }
        out
    }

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
    let started = std::time::Instant::now();
    let session = builder.build(rt).await.expect("boot");
    session.settle().await;
    eprintln!("[turn-into-page] start took {:.1?}", started.elapsed());
    // Each scenario has a page of its own, so one red hides no other.
    let mut reds = Vec::new();
    for (n, scenario) in scenarios.iter().enumerate() {
        let what = format!("loro={loro} #{n} {scenario:?}");
        eprintln!("[turn-into-page] {what}");
        let started = std::time::Instant::now();
        let judged = AssertUnwindSafe(judge(&session, n, scenario, loro, &what));
        if judged.catch_unwind().await.is_err() {
            reds.push(what);
        }
        eprintln!("[turn-into-page] #{n} took {:.1?}", started.elapsed());
    }
    assert!(reds.is_empty(), "red scenarios: {reds:#?}");
}

/// Run the command of a scenario with a path. Whatever it answers, each page
/// of the path keeps its content; a refusal and an undo leave nothing behind.
async fn judge_path(
    session: &TestEnvironment,
    n: usize,
    scenario: &Scenario,
    loro: bool,
    what: &str,
) {
    let pages = scenario.path_pages(n);
    let late = |page: &PathPage| loro && page.stop.late && page.stop.page != Page::Absent;
    for page in pages.iter().filter(|page| !late(page)) {
        page.make(session).await;
    }
    let before = seen(session).await;
    let hold = match pages.iter().any(late) {
        true => {
            let projector = session.loro_sync_handle().expect("the projector");
            Some(projector.hold_outbound().await)
        }
        false => None,
    };
    for page in pages.iter().filter(|page| late(page)) {
        page.make(session).await;
    }
    let could = history(session).await;

    let names: Vec<_> = pages.iter().map(|page| page.name.as_str()).collect();
    let path = names.join("/");
    let (op, params) = match scenario.from_link {
        true => ("create_page_from_link", vec![("target", path.clone())]),
        false => (
            "convert_block_to_page",
            vec![
                ("target", format!("block:line-{n}")),
                ("destination_path", path.clone()),
            ],
        ),
    };
    let params = params
        .into_iter()
        .map(|(k, v)| (k.to_string(), Value::String(v)))
        .collect();
    for page in pages.iter().filter(|page| late(page)) {
        let sql = format!("SELECT id FROM block_raw WHERE id = '{}'", page.id);
        let rows = session.query_sql(&sql).await.expect("read the page row");
        assert!(
            rows.is_empty(),
            "RIG: the hold of the projection let the page {} into SQL before the command: {what}",
            page.name
        );
    }
    let refused = pages.iter().enumerate().find(|(i, page)| {
        let has_page_below = pages.get(i + 1).is_some_and(|below| below.stop.at_place());
        match page.stop.page {
            Page::Absent => false,
            // SQL shows the id free, or held at another place.
            Page::MovedAway | Page::EmptyMovedAway => late(page),
            Page::Empty => !page.stop.titled && has_page_below,
            Page::Text | Page::Tag | Page::Property | Page::Child => !page.stop.titled,
        }
    });
    let command = session.execute_operation("block", op, params);
    let outcome = match (hold, refused) {
        (Some(hold), None) => {
            // The command itself can wait for the late page. Ok is right in
            // both orders, so this time decides no verdict.
            let release = async move {
                tokio::time::sleep(Duration::from_millis(600)).await;
                drop(hold);
            };
            tokio::join!(command, release).0
        }
        (hold, _) => {
            let outcome = command.await;
            drop(hold);
            outcome
        }
    };

    let now = seen(session).await;
    let holds = held(session).await;
    let as_made = |page: &PathPage| page.facts(&page.stop.content(&page.name));
    let all_as_made: Vec<String> = pages.iter().flat_map(as_made).collect();
    let mut there = ids(&before);
    for page in pages.iter().filter(|page| late(page)) {
        there.insert(page.id.clone());
        if page.stop.page == Page::Child {
            there.insert(page.note());
        }
    }
    let nothing_left = |now: &Seen, holds: &BTreeSet<String>, stays: &[String], what: &str| {
        assert_holds(holds, &all_as_made, what);
        assert_eq!(ids(now), there, "{what}: the blocks of the store");
        let mut changed = difference(&before, now);
        changed.retain(|change| !stays.contains(change));
        let lost: Vec<_> = changed.iter().filter(|c| c.starts_with('-')).collect();
        assert!(lost.is_empty(), "{what}: lost {lost:#?}");
        assert!(
            pages.iter().any(late) || changed.is_empty(),
            "{what}: changed {changed:#?}"
        );
    };
    // A page that gets its first title gets a file. When undo takes the title
    // back, any command leaves that file, with the id line alone.
    let files_that_stay: Vec<String> = pages
        .iter()
        .filter(|page| page.stop.page == Page::Empty && !page.stop.titled)
        .map(|page| {
            let file = page.path.clone() + ".org";
            let file = session.org_root().join(file);
            let id = page.id.trim_start_matches("block:");
            format!("+ {}: #+ID: {id}", file.display())
        })
        .collect();
    match (outcome, refused) {
        (Err(notice), Some((_, page))) => {
            let what = format!("{what}: {notice:#}");
            nothing_left(&now, &holds, &[], &what);
            assert_eq!(history(session).await, could, "{what}: the undo list");
            assert!(
                format!("{notice:#}").contains(&page.name),
                "{what}: the notice names {}",
                page.name
            );
        }
        (Ok(()), None) => {
            for page in &pages {
                let content = match (page.stop.page, page.stop.titled) {
                    (Page::Empty, false) => page.name.clone(),
                    _ => page.stop.content(&page.name),
                };
                assert_holds(&holds, &page.facts(&content), what);
            }
            if pages
                .iter()
                .all(|p| p.stop.at_place() || p.stop.page == Page::Absent)
            {
                let mut wanted = there.clone();
                for page in &pages {
                    wanted.insert(page.id.clone());
                    let place = format!("{} under {}", page.id, page.parent);
                    assert_holds(&holds, &[place, format!("{} tag Page", page.id)], what);
                }
                if !scenario.from_link {
                    let made = PageId::for_page_under(&path, scenario.line).expect("page id");
                    let above = &pages.last().expect("a path has a page").id;
                    assert_holds(&holds, &[format!("{} under {above}", made.as_str())], what);
                    wanted.insert(made.as_str().to_string());
                }
                assert_eq!(ids(&now), wanted, "{what}: the blocks of the store");
            }
            if scenario.from_link {
                assert_eq!(history(session).await, could, "{what}: the undo list");
            } else {
                undo(session, what).await;
                let now = seen(session).await;
                let what = format!("{what}: after undo");
                nothing_left(&now, &held(session).await, &files_that_stay, &what);
            }
        }
        (outcome, refused) => {
            assert_holds(&holds, &all_as_made, &format!("{what}: {outcome:?}"));
            let refused = refused.map(|(_, page)| &page.name);
            panic!("{what}: must refuse {refused:?}, got {outcome:?}");
        }
    }
}

async fn judge(session: &TestEnvironment, n: usize, scenario: &Scenario, loro: bool, what: &str) {
    if scenario.path[0].is_some() {
        return judge_path(session, n, scenario, loro, what).await;
    }
    let id = format!("block:{}", scenario.page_id(n));
    finish(session, scenario.page, &id).await;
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

/// Every name is one part of `path_members()` and one test for each storage,
/// so that no single test needs the time of the whole list.
macro_rules! path_parts {
    ($($part:ident)+) => {
        const PATH_PARTS: &[&str] = &[$(stringify!($part)),+];

        mod each_kind_of_page_on_a_path_with_loro {
            $(#[test]
            fn $part() {
                super::run(true, &super::path_part(stringify!($part)));
            })+
        }

        mod each_kind_of_page_on_a_path_without_loro {
            $(#[test]
            fn $part() {
                super::run(false, &super::path_part(stringify!($part)));
            })+
        }
    };
}

// An odd number, so each part has both kinds: every second case goes by a link.
path_parts!(part_1 part_2 part_3 part_4 part_5);

fn path_part(name: &str) -> Vec<Scenario> {
    let part = PATH_PARTS.iter().position(|part| *part == name);
    path_members()
        .into_iter()
        .skip(part.expect("a part of the list"))
        .step_by(PATH_PARTS.len())
        .collect()
}

/// A fixed list has no input to draw, so this is no property test.
#[test]
fn the_parts_of_the_path_list_hold_each_case_once() {
    let sorted = |scenarios: Vec<Scenario>| {
        let mut cases: Vec<_> = scenarios.iter().map(|s| format!("{s:?}")).collect();
        cases.sort();
        cases
    };
    let parts = PATH_PARTS.iter().flat_map(|part| path_part(part)).collect();
    assert_eq!(sorted(parts), sorted(path_members()));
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
        scenarios in proptest::collection::vec(scenario(no_path()), 3..8)
    ) {
        run(loro, &scenarios);
    }

    #[test]
    fn a_page_of_a_path_with_content_is_never_written_over(
        loro in any::<bool>(),
        scenarios in proptest::collection::vec(scenario(some_path()), 3..8)
    ) {
        run(loro, &scenarios);
    }
}
