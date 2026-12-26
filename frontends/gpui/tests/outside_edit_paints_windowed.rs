//! A page file changed by another program: the window with its real root
//! paints the new text without any input.
//!
//! @pbt kind windowed
//! @pbt covers outside-edit-paints — an outside edit of a page that is open,
//! or that is opened after the edit, is on screen without a second look, with
//! the CRDT on and off
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone reads a view
//! model that it resolves itself, not what the window painted

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use gpui::AssetSource;
use gpui::TestApp;
use holon_api::EntityUri;
use holon_api::Value;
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
use holon_mcp::server::DebugServices;

use crate::pbt_harness::settle::HANG_DEADLINE;
use crate::pbt_harness::settle::poll_until;

const INDEX_ORG: &str = include_str!("../../../assets/default/index.org");
const JOURNALS_ORG: &str = include_str!("../../../assets/default/Journals.org");
const PAGE_ORG: &str = "#+ID: opage\n\
* first block\n:PROPERTIES:\n:ID: o-one\n:END:\n\
* second block\n:PROPERTIES:\n:ID: o-two\n:END:\n";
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
