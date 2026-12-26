//! A page file changed by another program: the window with its real root
//! paints the new text without any input.
//!
//! @pbt kind windowed
//! @pbt covers outside-edit-paints — an outside edit of a page that is open,
//! or that is opened after the edit, is on screen without a second look, with
//! the CRDT on and off
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone reads a view
//! model that it resolves itself, not what the window painted

use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use gpui::AssetSource;
use gpui::TestApp;
use holon_api::EntityUri;
use holon_api::Value;
use holon_core::storage::BlockQuery;
use holon_frontend::FrontendSession;
use holon_frontend::config::CrdtPreferences;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::McpConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::operations::OperationIntent;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveEngine;
use holon_gpui::di::GpuiModule;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::navigation_state::NavigationState;
use holon_integration_tests::pbt::composed::case_budget::composed_cases;
use holon_mcp::server::DebugServices;
use proptest::prelude::*;
use proptest::sample::Index;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use crate::pbt_harness::panic_message;
use crate::pbt_harness::settle::HANG_DEADLINE;
use crate::pbt_harness::settle::poll_until;

const INDEX_ORG: &str = include_str!("../../../assets/default/index.org");
const JOURNALS_ORG: &str = include_str!("../../../assets/default/Journals.org");
const PAGE_ORG: &str = "#+ID: opage\n\
* first block\n:PROPERTIES:\n:ID: o-one\n:END:\n\
* second block\n:PROPERTIES:\n:ID: o-two\n:END:\n\
* third block\n:PROPERTIES:\n:ID: o-three\n:END:\n";
const OTHER_ORG: &str = "#+ID: otherpage\n\
* elsewhere\n:PROPERTIES:\n:ID: o-else\n:END:\n";
const WAIT: Duration = Duration::from_secs(20);

struct Rig {
    _dir: tempfile::TempDir,
    vault: PathBuf,
    session: Arc<FrontendSession>,
    engine: Arc<ReactiveEngine>,
    bounds: BoundsRegistry,
    rt: tokio::runtime::Runtime,
    app: TestApp,
    _container: fluxdi::Application,
}

impl Rig {
    fn boot(crdt: bool) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = std::fs::canonicalize(dir.path()).expect("canonical tempdir");
        let (vault, config) = (root.join("vault"), root.join("config"));
        std::fs::create_dir_all(&vault).expect("vault");
        std::fs::create_dir_all(&config).expect("config");
        let index = INDEX_ORG.replace(":home: journals", ":home: opage");
        assert_ne!(index, INDEX_ORG, "the seed index names its home page");
        for (name, body) in [
            ("index.org", index.as_str()),
            ("Journals.org", JOURNALS_ORG),
            ("opage.org", PAGE_ORG),
            ("otherpage.org", OTHER_ORG),
        ] {
            std::fs::write(vault.join(name), body).expect("seed");
        }
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let mut container = fluxdi::Application::new(GpuiModule::new(
            HolonConfig {
                db_path: Some(root.join("holon.db")),
                vault: VaultConfig {
                    root: Some(vault.clone()),
                },
                crdt: CrdtPreferences {
                    enabled: Some(crdt),
                    ..Default::default()
                },
                mcp: McpConfig {
                    enabled: Some(false),
                },
                ..Default::default()
            },
            SessionConfig::new(
                holon_api::UiInfo {
                    available_widgets: holon_gpui::render_supported_widgets(),
                    screen_size: None,
                },
                Arc::new(holon_api::SystemClock),
            ),
            config,
            Default::default(),
        ));
        rt.block_on(container.bootstrap()).expect("bootstrap");
        let injector = container.injector();
        let session = injector.resolve::<FrontendSession>();
        let engine = injector.resolve::<ReactiveEngine>();
        let debug = injector.resolve::<DebugServices>();
        let conditions = (*injector.resolve::<Arc<holon_conditions::ConditionBus>>()).clone();

        let bounds = BoundsRegistry::new();
        let mut app = TestApp::with_text_system_and_assets(
            gpui_platform::current_text_system(),
            Arc::new(()) as Arc<dyn AssetSource>,
        );
        app.update(|cx| {
            holon_gpui::launch_holon_window_rebindable(
                session.clone(),
                engine.clone(),
                rt.handle().clone(),
                NavigationState::with_input_router(debug.input_router.clone()),
                bounds.clone(),
                Some(debug.clone()),
                Some(conditions),
                None,
                "Holon",
                cx,
            )
        })
        .expect("the window opens");
        Self {
            _dir: dir,
            vault,
            session,
            engine,
            bounds,
            rt,
            app,
            _container: container,
        }
    }

    /// Runs what the app has to do. It sends no input, reads no view and
    /// moves no timer.
    fn pump(&mut self) {
        self.app.run_until_parked();
        std::thread::sleep(Duration::from_millis(2));
    }

    /// The text of the row `block` in the last painted frame.
    fn painted(&self, block: &str) -> Option<String> {
        self.bounds.all_elements().into_iter().find_map(|(_, e)| {
            (e.entity_id.as_deref() == Some(block)
                && matches!(e.widget_type.as_ref(), "editable_text" | "rendered_text")
                && e.has_visible_area())
            .then(|| e.displayed_text.as_deref().map(str::to_string))
            .flatten()
        })
    }

    /// Pumps until `block` is painted as `want`. Returns each text it was
    /// painted with on the way, with the time of its first frame.
    fn wait_painted(&mut self, block: &str, want: &str) -> Vec<(Duration, Option<String>)> {
        let start = Instant::now();
        let mut seen: Vec<(Duration, Option<String>)> = Vec::new();
        let met = poll_until(HANG_DEADLINE.at_most(WAIT), || {
            self.pump();
            let now = self.painted(block);
            if seen.last().is_none_or(|(_, last)| *last != now) {
                seen.push((start.elapsed(), now.clone()));
            }
            now.as_deref() == Some(want)
        });
        assert!(
            met,
            "{block} is not painted as {want:?} within {WAIT:?} without input; painted: {seen:?}; \
             the store has {:?}",
            self.stored(want)
        );
        seen
    }

    /// The block whose stored content is `content`.
    fn stored(&self, content: &str) -> Option<EntityUri> {
        self.rt
            .block_on(self.session.block_query().snapshot())
            .expect("a snapshot of the store")
            .iter_blocks()
            .find(|b| b.content == content)
            .map(|b| b.id.clone())
    }

    /// Waits for the change in the store. The window does not run meanwhile.
    fn wait_stored(&self, content: &str) -> EntityUri {
        let mut found = None;
        assert!(
            poll_until(HANG_DEADLINE.at_most(WAIT), || {
                found = self.stored(content);
                found.is_some() || {
                    std::thread::sleep(Duration::from_millis(5));
                    false
                }
            }),
            "{content:?} is not in the store within {WAIT:?}; the file:\n{}",
            page_file(&self.vault)
        );
        found.expect("the wait ends with a block")
    }

    /// The texts of the page's lines in the store, in order.
    fn stored_lines(&self) -> Vec<String> {
        self.rt
            .block_on(self.session.block_query().snapshot())
            .expect("a snapshot of the store")
            .children_ordered(&EntityUri::block("opage"))
            .into_iter()
            .map(|b| b.content)
            .collect()
    }

    /// The rows of the last painted frame whose text is one of `known`, from
    /// top to bottom.
    fn painted_lines(&self, known: &[String]) -> Vec<String> {
        let mut rows: Vec<_> = self
            .bounds
            .all_elements()
            .into_iter()
            .filter(|(_, e)| {
                matches!(e.widget_type.as_ref(), "editable_text" | "rendered_text")
                    && e.has_visible_area()
            })
            .filter_map(|(_, e)| Some((e.y, e.entity_id?, e.displayed_text?.to_string())))
            .filter(|(_, _, text)| known.contains(text))
            .collect();
        rows.sort_by(|a, b| a.0.total_cmp(&b.0));
        rows.dedup_by(|a, b| a.1 == b.1);
        rows.into_iter().map(|(_, _, text)| text).collect()
    }

    /// Pumps until the page is painted as `want`. Returns each painted state
    /// on the way.
    fn wait_painted_lines(&mut self, known: &[String], want: &[String]) -> Vec<Vec<String>> {
        let mut seen: Vec<Vec<String>> = Vec::new();
        let met = poll_until(HANG_DEADLINE.at_most(WAIT), || {
            self.pump();
            let now = self.painted_lines(known);
            if seen.last() != Some(&now) {
                seen.push(now.clone());
            }
            now == want
        });
        assert!(
            met,
            "the page is not painted as {want:?} within {WAIT:?} without input; painted: \
             {seen:?}; the store has {:?}",
            self.stored_lines()
        );
        seen
    }

    fn navigate(&self, page: &str) {
        self.engine.dispatch_intent(OperationIntent::new(
            "navigation".into(),
            "focus".into(),
            [
                ("region".to_string(), Value::String("main".into())),
                ("block_id".to_string(), Value::String(page.into())),
            ]
            .into_iter()
            .collect(),
        ));
    }

    /// Background tasks still hold views, and gpui counts these as leaks when
    /// the app is dropped.
    fn end(self) {
        let Self { mut app, .. } = self;
        app.update(|cx| cx.shutdown());
        app.run_until_parked();
        std::mem::forget(app);
    }
}

fn page_file(vault: &Path) -> String {
    std::fs::read_to_string(vault.join("opage.org")).expect("read opage.org")
}

fn edit_line(vault: &Path, from: &str, to: &str) {
    let before = page_file(vault);
    let after = before.replacen(&format!("* {from}\n"), &format!("* {to}\n"), 1);
    assert_ne!(before, after, "the outside edit finds its line");
    std::fs::write(vault.join("opage.org"), after).expect("the outside edit");
}

fn outside_edits_are_painted(crdt: bool, open: bool) {
    let mut rig = Rig::boot(crdt);
    let name = format!("crdt {crdt}, page open {open}");
    rig.wait_painted("block:o-one", "first block");

    let mut file = page_file(&rig.vault);
    file.push_str("* outside\n");
    std::fs::write(rig.vault.join("opage.org"), file).expect("the new line");
    let line = rig.wait_stored("outside");
    let seen = rig.wait_painted(line.as_str(), "outside");
    eprintln!("[look] {name}: new line painted {seen:?}");
    assert!(
        poll_until(HANG_DEADLINE.at_most(WAIT), || {
            rig.pump();
            page_file(&rig.vault).contains(line.id())
        }),
        "the new line gets its id in the file"
    );

    for (block, from, to) in [
        (line.as_str(), "outside", "outside edited"),
        ("block:o-one", "first block", "first block edited"),
        (line.as_str(), "outside edited", "outside edited twice"),
    ] {
        if !open {
            rig.navigate("block:otherpage");
            rig.wait_painted("block:o-else", "elsewhere");
            assert_eq!(rig.painted(block), None, "the page is not on screen");
        }
        assert!(!open || rig.painted(block).as_deref() == Some(from));
        edit_line(&rig.vault, from, to);
        rig.wait_stored(to);
        if !open {
            for _ in 0..50 {
                rig.pump();
            }
            rig.navigate("block:opage");
        }
        let seen = rig.wait_painted(block, to);
        eprintln!("[look] {name}: {to:?} painted {seen:?}");
    }
    rig.end();
}

#[test]
fn page_open_with_crdt() {
    outside_edits_are_painted(true, true);
}

#[test]
fn page_open_without_crdt() {
    outside_edits_are_painted(false, true);
}

#[test]
fn page_opened_after_the_edit_with_crdt() {
    outside_edits_are_painted(true, false);
}

#[test]
fn page_opened_after_the_edit_without_crdt() {
    outside_edits_are_painted(false, false);
}

#[derive(Debug, Clone)]
enum OutsideEdit {
    Text { line: Index, word: String },
    Add { word: String },
    Delete { line: Index },
    Move { line: Index, to: Index },
}

fn outside_edit() -> impl Strategy<Value = OutsideEdit> {
    let word = || "[a-z]{3,8}";
    prop_oneof![
        (any::<Index>(), word()).prop_map(|(line, word)| OutsideEdit::Text { line, word }),
        word().prop_map(|word| OutsideEdit::Add { word }),
        any::<Index>().prop_map(|line| OutsideEdit::Delete { line }),
        (any::<Index>(), any::<Index>()).prop_map(|(line, to)| OutsideEdit::Move { line, to }),
    ]
}

/// The file before its first headline, and one text per headline.
fn sections(file: &str) -> (String, Vec<String>) {
    let mut parts = file.split("\n* ");
    let head = format!("{}\n", parts.next().expect("split yields a first part"));
    let lines = parts.map(|p| format!("{}\n", p.trim_end())).collect();
    (head, lines)
}

fn titles(sections: &[String]) -> Vec<String> {
    sections
        .iter()
        .map(|s| {
            s.lines()
                .next()
                .expect("a headline has a title")
                .to_string()
        })
        .collect()
}

/// Saves `edit` into the page file. Returns the titles it leaves. `n` makes
/// each new title unique. Needs two lines or more.
fn save(vault: &Path, edit: &OutsideEdit, n: usize) -> Vec<String> {
    let (head, mut lines) = sections(&page_file(vault));
    let count = lines.len();
    assert!(count >= 2, "the page has {count} lines");
    match edit {
        OutsideEdit::Text { line, word } => {
            let line = &mut lines[line.index(count)];
            let (_, rest) = line
                .split_once('\n')
                .expect("a section ends with a line break");
            *line = format!("outside {word} {n}\n{rest}");
        }
        OutsideEdit::Add { word } => lines.push(format!("outside {word} {n}\n")),
        OutsideEdit::Delete { line } => {
            lines.remove(line.index(count));
        }
        OutsideEdit::Move { line, to } => {
            let from = line.index(count);
            let to = (from + 1 + to.index(count - 1)) % count;
            let line = lines.remove(from);
            lines.insert(to, line);
        }
    }
    let body: String = lines.iter().map(|l| format!("* {l}")).collect();
    std::fs::write(vault.join("opage.org"), format!("{head}{body}")).expect("the outside edit");
    titles(&lines)
}

/// One or two edits in a row, with no frame between them.
fn drawn_edits_are_painted(rig: &mut Rig, crdt: bool, open: bool, edits: &[OutsideEdit]) {
    let mut want = titles(&sections(&page_file(&rig.vault)).1);
    let mut known = want.clone();
    rig.wait_painted_lines(&known, &want);
    if !open {
        rig.navigate("block:otherpage");
        rig.wait_painted("block:o-else", "elsewhere");
        assert_eq!(rig.painted_lines(&known), Vec::<String>::new());
    }
    for (n, edit) in edits.iter().enumerate() {
        want = save(&rig.vault, edit, n);
        known.extend(
            want.iter()
                .filter(|t| !known.contains(t))
                .cloned()
                .collect::<Vec<_>>(),
        );
        assert!(
            poll_until(HANG_DEADLINE.at_most(WAIT), || {
                std::thread::sleep(Duration::from_millis(5));
                rig.stored_lines() == want
                    && sections(&page_file(&rig.vault))
                        .1
                        .iter()
                        .all(|s| s.contains(":ID:"))
            }),
            "{edit:?} is not in the store as {want:?} within {WAIT:?}; the store has {:?}; the \
             file:\n{}",
            rig.stored_lines(),
            page_file(&rig.vault)
        );
    }
    if !open {
        for _ in 0..50 {
            rig.pump();
        }
        rig.navigate("block:opage");
    }
    let seen = rig.wait_painted_lines(&known, &want);
    eprintln!("[look] crdt {crdt}, page open {open}, {edits:?}: painted {seen:?}");
    if !open {
        let old: Vec<_> = seen
            .iter()
            .flatten()
            .filter(|t| !want.contains(t))
            .collect();
        assert!(
            old.is_empty(),
            "the opened page first painted the old {old:?}: {seen:?}"
        );
    }
}

/// Assures over the fixed cases: each kind of edit, and two edits that the
/// window takes in one frame.
#[test]
fn drawn_outside_edits_are_painted() {
    let cases = composed_cases("drawn_outside_edits_are_painted", "PROPTEST_CASES", 16, 32);
    let strategy = (
        any::<bool>(),
        any::<bool>(),
        prop::collection::vec(outside_edit(), 1..=2),
    );
    let mut runner = TestRunner::new(Config {
        cases,
        // A red try waits 20 s, and the hang watchdog stops the test at 105 s.
        max_shrink_iters: 1,
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(&strategy, |(crdt, open, edits)| {
            let mut rig = Rig::boot(crdt);
            let out = catch_unwind(AssertUnwindSafe(|| {
                drawn_edits_are_painted(&mut rig, crdt, open, &edits)
            }));
            rig.end();
            out.map_err(|p| TestCaseError::fail(panic_message(&p)))
        })
        .unwrap_or_else(|e| panic!("{e}\n{runner}"));
}

/// The time from the change in the store to the painted text. The start is
/// the last read of the store that did not have the change yet, so the
/// measured time is never too short by the reader's own interval.
#[test]
#[ignore = "measures latency; run it in a release build"]
fn store_change_is_painted_within_the_latency_limit() {
    const EDITS: usize = 100;
    for crdt in [true, false] {
        let mut rig = Rig::boot(crdt);
        rig.wait_painted("block:o-one", "first block");
        let mut times = Vec::new();
        let mut from = "first block".to_string();
        for n in 0..EDITS {
            let to = format!("outside {n}");
            let (session, rt) = (rig.session.clone(), rig.rt.handle().clone());
            let want = to.clone();
            let mut last_without = Instant::now();
            let store = std::thread::spawn(move || {
                loop {
                    let start = Instant::now();
                    let snapshot = rt
                        .block_on(session.block_query().snapshot())
                        .expect("a snapshot of the store");
                    if snapshot.iter_blocks().any(|b| b.content == want) {
                        return last_without;
                    }
                    last_without = start;
                }
            });
            edit_line(&rig.vault, &from, &to);
            rig.wait_painted("block:o-one", &to);
            let painted = Instant::now();
            let changed = store.join().expect("the store reader ends");
            times.push(painted.saturating_duration_since(changed));
            from = to;
        }
        rig.end();
        times.sort();
        let at = |p: usize| times[(EDITS * p).div_ceil(100) - 1];
        eprintln!(
            "[latency] crdt {crdt}, debug assertions {}, {EDITS} edits: p50 {:?} p95 {:?} max {:?}",
            cfg!(debug_assertions),
            at(50),
            at(95),
            at(100)
        );
        holon_api::duration_budget::DurationBudget::small("paint p95", Duration::from_millis(200))
            .check(at(95))
            .unwrap_or_else(|e| panic!("{e}"));
    }
}
