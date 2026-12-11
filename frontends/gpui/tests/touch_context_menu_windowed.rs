//! A finger held still on a block's editor opens the editor's context menu,
//! and a tap on its items acts on that block, in a REAL window over a REAL
//! booted session with the share backend.
//!
//! Drawn: the window shape, the seeded row, and the menu item. Each case taps
//! the row to put the caret in it, long-presses the editor (`touch_long_press`,
//! the gpui-mobile classifier), and taps the item where the window painted it
//! (its `editor-menu-*` tracker). Then:
//! - Copy block ID: the clipboard holds the row's bare id;
//! - Share subtree…: the ticket modal is open, no share error, and the row now
//!   hangs under the ticket's mount block.
//!
//! Run: `cargo test -p holon-gpui --features pbt --test main
//! touch_context_menu_windowed:: -- --test-threads=1`
//! ⚠ `--test-threads=1` mandatory (gpui `HeadlessAppContext` is not
//! parallel-safe).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use gpui::AssetSource;
use gpui::HeadlessAppContext;
use gpui::Pixels;
use gpui::Point;
use holon_api::EntityUri;
use holon_frontend::FrontendSession;
use holon_frontend::geometry::ElementInfo;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::reactive::ReactiveEngine;
use holon_gpui::RebindHandle;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::launch_holon_window_rebindable_with_share;
use holon_gpui::navigation_state::NavigationState;
use holon_integration_tests::pbt::composed::builder::ComposedSut;
use holon_integration_tests::pbt::composed::builder::compose_sut_windowed_base_seeded;
use holon_integration_tests::pbt::composed::case_budget::cases_or;
use holon_integration_tests::pbt::op_write_cap::IdResolver;
use holon_pbt_core::ComponentSet;
use holon_pbt_core::capabilities::CapRegion;
use holon_pbt_core::capabilities::SutFocusWrite;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use crate::pbt_harness::settle::settle_window;
use crate::pbt_harness::touch::touch_long_press;
use crate::pbt_harness::touch::touch_tap;
use crate::pbt_harness::windowed_wide::real_text_system;

const SETTLE: Duration = Duration::from_secs(60);

const PAGE: &str = "touch-menu-page";
const PAGE_ORG: &str = concat!(
    "#+ID: touch-menu-page\n",
    "* First row\n",
    ":PROPERTIES:\n",
    ":ID: touch-menu-first\n",
    ":END:\n",
    "** Nested row\n",
    ":PROPERTIES:\n",
    ":ID: touch-menu-nested\n",
    ":END:\n",
    "* Second row\n",
    ":PROPERTIES:\n",
    ":ID: touch-menu-second\n",
    ":END:\n",
    "* Third row\n",
    ":PROPERTIES:\n",
    ":ID: touch-menu-third\n",
    ":END:\n",
);
/// Bare ids of the rows `PAGE_ORG` seeds under the page.
const ROWS: [&str; 4] = [
    "touch-menu-first",
    "touch-menu-nested",
    "touch-menu-second",
    "touch-menu-third",
];

const CLIPBOARD_BEFORE: &str = "clipboard before the copy";

#[derive(Debug, Clone, Copy)]
enum Shape {
    Phone,
    Desktop,
}

impl Shape {
    fn size(self) -> &'static str {
        match self {
            Shape::Phone => "393x852",
            Shape::Desktop => "1512x900",
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Item {
    CopyBlockId,
    ShareSubtree,
}

impl Item {
    /// The tracker the editor menu paints this item under, for the row `uri`.
    fn tracker(self, uri: &str) -> String {
        match self {
            Item::CopyBlockId => format!("editor-menu-copy-block-id-{uri}"),
            Item::ShareSubtree => format!("editor-menu-share-subtree-{uri}"),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Case {
    shape: Shape,
    row: usize,
    item: Item,
}

fn case_strategy() -> impl Strategy<Value = Case> {
    (
        prop_oneof![Just(Shape::Phone), Just(Shape::Desktop)],
        0..ROWS.len(),
        prop_oneof![Just(Item::CopyBlockId), Just(Item::ShareSubtree)],
    )
        .prop_map(|(shape, row, item)| Case { shape, row, item })
}

fn static_examples() -> [Case; 2] {
    [
        // A row with a child: the shared subtree is more than one block.
        Case {
            shape: Shape::Phone,
            row: 0,
            item: Item::ShareSubtree,
        },
        Case {
            shape: Shape::Desktop,
            row: 1,
            item: Item::CopyBlockId,
        },
    ]
}

struct Booted {
    app: HeadlessAppContext,
    bundle: ComposedSut,
    session: Arc<FrontendSession>,
    engine: Arc<ReactiveEngine>,
    bounds: BoundsRegistry,
    rebind: RebindHandle,
    runtime: Arc<tokio::runtime::Runtime>,
}

impl Booted {
    fn settle(&self) {
        settle_window(
            &self.app,
            &self.bounds,
            self.engine.ui_watermark(),
            &mut || {},
            SETTLE,
        )
        .unwrap_or_else(|e| panic!("window settle: {e}"));
    }

    /// The painted box of `widget` for the row `uri`.
    fn row_widget(&self, uri: &str, widget: &str) -> Option<ElementInfo> {
        self.bounds
            .all_elements()
            .into_iter()
            .map(|(_, info)| info)
            .find(|info| {
                info.entity_id.as_deref() == Some(uri)
                    && info.widget_type.as_ref() == widget
                    && info.has_visible_area()
            })
    }

    fn painted_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .bounds
            .all_elements()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        ids.sort();
        ids
    }

    fn set_clipboard(&mut self, text: &str) {
        self.app
            .update(|cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.to_string())));
    }

    fn clipboard(&mut self) -> Option<String> {
        self.app
            .update(|cx| cx.read_from_clipboard())
            .and_then(|item| item.text())
    }

    fn share_state(&mut self) -> (Option<holon_gpui::share_ui::ShareTicket>, Option<String>) {
        let rebind = &self.rebind;
        self.app.update(|cx| {
            let s = rebind.share_state(cx).read(cx);
            (s.share_modal.clone(), s.share_error.clone())
        })
    }

    fn parent_of(&self, uri: &str) -> Result<String, String> {
        let snapshot = self
            .runtime
            .block_on(self.session.block_query().snapshot())
            .map_err(|e| format!("block snapshot: {e:#}"))?;
        let parent = snapshot
            .iter_blocks()
            .find(|b| b.id.as_str() == uri)
            .map(|b| b.parent_id.as_str().to_string())
            .ok_or_else(|| format!("the store holds no block {uri}"));
        parent
    }

    fn shutdown(self) {
        let Booted {
            mut app,
            bundle,
            rebind,
            ..
        } = self;
        drop(rebind);
        app.update(|cx| cx.shutdown());
        app.run_until_parked();
        std::mem::forget(app);
        std::mem::forget(bundle);
    }
}

fn boot(shape: Shape) -> Booted {
    // SAFETY: single-threaded test setup, before any window or runtime thread
    // reads the environment.
    unsafe { std::env::set_var("HOLON_INITIAL_WINDOW_SIZE", shape.size()) };
    let assets: Arc<dyn AssetSource> = Arc::new(());
    let mut app = HeadlessAppContext::with_platform(real_text_system(), assets, || {
        gpui_platform::current_headless_renderer()
    });
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let resolver: IdResolver = Arc::new(Mutex::new(BTreeMap::new()));
    let set = ComponentSet::full_headless();
    let seed = [("touch-menu-page.org", PAGE_ORG)];
    let bundle = runtime
        .block_on(async { compose_sut_windowed_base_seeded(&set, &resolver, &seed, &[]).await });
    let session = bundle.session.clone().expect("booted FrontendSession");
    let engine = bundle.reactive.clone().expect("booted ReactiveEngine");
    let frontend = bundle.frontend.clone().expect("booted frontend component");
    let bus = frontend.degraded_bus().expect("the session's degraded bus");
    let share_backend = runtime
        .block_on(frontend.share_backend())
        .expect("the session's share backend: the menu's Share item is inert without it");
    runtime.block_on(async {
        frontend
            .apply_navigate_focus(CapRegion::Main, &EntityUri::block(PAGE))
            .await;
    });

    let bounds = BoundsRegistry::new();
    let rebind = app
        .update(|cx| {
            launch_holon_window_rebindable_with_share(
                session.clone(),
                engine.clone(),
                runtime.handle().clone(),
                NavigationState::new(),
                bounds.clone(),
                None,
                bus.clone(),
                share_backend,
                "Holon-TouchContextMenu-Windowed",
                cx,
            )
        })
        .expect("window opened over the booted session");
    let booted = Booted {
        app,
        bundle,
        session,
        engine,
        bounds,
        rebind,
        runtime,
    };
    booted.settle();
    booted
}

fn point(info: &ElementInfo) -> Point<Pixels> {
    let (x, y) = info.center();
    gpui::point(gpui::px(x), gpui::px(y))
}

fn run(booted: &mut Booted, case: Case) -> Result<(), String> {
    let row = ROWS[case.row];
    let uri = EntityUri::block(row).to_string();
    let window = booted.rebind.window();

    // The focused row already shows its editor; any other row needs a tap
    // first.
    let editor = match booted.row_widget(&uri, "editable_text") {
        Some(editor) => editor,
        None => {
            let text = booted.row_widget(&uri, "rendered_text").ok_or_else(|| {
                format!(
                    "the outline paints no row {uri}; painted: {:?}",
                    booted.painted_ids()
                )
            })?;
            touch_tap(&mut booted.app, window, point(&text));
            booted.settle();
            booted.row_widget(&uri, "editable_text").ok_or_else(|| {
                format!(
                    "a tap on row {uri} mounted no editor; painted: {:?}",
                    booted.painted_ids()
                )
            })?
        }
    };

    booted.set_clipboard(CLIPBOARD_BEFORE);
    let (modal, _) = booted.share_state();
    if modal.is_some() {
        return Err("the share modal is open before any share".into());
    }

    touch_long_press(&mut booted.app, window, point(&editor));
    booted.settle();
    let tracker = case.item.tracker(&uri);
    let item = booted
        .bounds
        .element_info(&tracker)
        .filter(|i| i.has_visible_area())
        .ok_or_else(|| {
            let menu: Vec<String> = booted
                .painted_ids()
                .into_iter()
                .filter(|id| id.starts_with("editor-menu-"))
                .collect();
            format!(
                "a still finger held for LONG_PRESS on row {uri} opened no context menu: \
                 {tracker} is not painted; editor menu items painted: {menu:?}"
            )
        })?;
    touch_tap(&mut booted.app, window, point(&item));
    booted.settle();

    match case.item {
        Item::CopyBlockId => {
            let got = booted.clipboard();
            if got.as_deref() != Some(row) {
                return Err(format!(
                    "Copy block ID on row {uri} left {got:?} on the clipboard, not the bare id \
                     {row:?}"
                ));
            }
        }
        Item::ShareSubtree => {
            let (modal, error) = booted.share_state();
            if let Some(e) = error {
                return Err(format!(
                    "Share subtree on row {uri} raised a share error: {e}"
                ));
            }
            let ticket = modal.ok_or_else(|| {
                format!("Share subtree on row {uri} opened no ticket modal and no error")
            })?;
            let parent = booted.parent_of(&uri)?;
            if parent != ticket.mount_block_id {
                return Err(format!(
                    "Share subtree on row {uri} opened a ticket for mount {}, but the row hangs \
                     under {parent}: the share is not of the long-pressed row",
                    ticket.mount_block_id
                ));
            }
        }
    }
    Ok(())
}

/// Boots fresh: a share moves the row under a mount and refuses a second share
/// of it, so no in-window reset gives the next case a clean row.
fn case(case: Case) -> Result<(), String> {
    let mut booted = boot(case.shape);
    let verdict = run(&mut booted, case);
    booted.shutdown();
    verdict
}

#[test]
fn a_held_finger_opens_the_editor_menu_and_its_items_act_on_the_row() {
    for (n, c) in static_examples().into_iter().enumerate() {
        if let Err(e) = case(c) {
            panic!("static example {n} {c:?}: {e}");
        }
    }
    let mut runner = TestRunner::new(Config {
        cases: cases_or("PROPTEST_CASES", 2),
        max_shrink_iters: 4,
        failure_persistence: None,
        ..Config::default()
    });
    if let Err(e) = runner.run(&case_strategy(), |c| case(c).map_err(TestCaseError::fail)) {
        panic!("{e}");
    }
}
