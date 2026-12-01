//! A top-level block's text starts near the left edge on a phone-width window
//! (#1586).
//!
//! The real app renders the journals feed and a plain page in the main panel.
//! For each window width `outline_width()` draws, the test resizes the ONE
//! booted window (a resize is what a phone rotation does) and reads the painted
//! x of each row's `rendered_text`:
//! - P1 (w < 600): a top-level block's text starts at or before
//!   [`PHONE_TEXT_START_BUDGET`].
//! - P2 (every w): text start grows strictly with depth.
//! - P3 (w >= 600): the desktop offsets are unchanged: text start sits
//!   [`DESKTOP_TEXT_OFFSET`] right of the main panel, and at 1200 px it is
//!   [`DESKTOP_TEXT_START_AT_1200`].
//!
//! Each case checks every depth 0..=3 of a fixed tree instead of a generated
//! depth: the tree is grafted once per boot, and checking all depths each case
//! covers what a depth draw would reach.
//!
//! Run: `cargo test -p holon-gpui --features pbt --test main
//! phone_width_outline_windowed:: -- --test-threads=1`
//! ⚠ `--test-threads=1` mandatory (gpui `HeadlessAppContext` is not
//! parallel-safe).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use gpui::AssetSource;
use gpui::HeadlessAppContext;
use holon_api::EntityUri;
use holon_api::perspective::PHONE_WIDTH_BREAKPOINT_PX;
use holon_api::Value;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::launch_holon_window_rebindable;
use holon_gpui::navigation_state::NavigationState;
use holon_integration_tests::pbt::window_slice::builders::window_wide;
use holon_integration_tests::pbt::window_slice::seed::JOURNALS_ID;
use holon_integration_tests::pbt::window_slice::seed::graft_displayed_text_tree;
use holon_integration_tests::pbt::window_slice::seed::graft_empty_journal_day;
use holon_integration_tests::test_environment::TestEnvironment;
use holon_pbt_core::capabilities::RenderedElement;
use holon_pbt_core::capabilities::SutLayout;
use pbt_harness::windowed_wide::OUTLINE_WIDTH_EXAMPLES;
use pbt_harness::windowed_wide::outline_width;
use pbt_harness::windowed_wide::real_text_system;
use pbt_harness::windowed_wide::resize_window;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use crate::pbt_harness;
use crate::pbt_harness::capture::FrameSink;
use crate::pbt_harness::settle::settle_window;

const WINDOW_H: f32 = 800.0;
/// `rendered_text`'s inner left padding (rendered_text.rs): the glyphs start
/// this far right of the tracked box.
const TEXT_PAD: f32 = 12.0;
/// Layout px from taffy floats: 1 px covers rounding, nothing else.
const TOLERANCE: f32 = 1.0;
/// Martin's BUDGETB1586 ruling (holon-work #1586).
const PHONE_TEXT_START_BUDGET: f32 = 80.0;
/// Measured on the base at 1200 px, both paths (target/1586/d1-measure.md §3).
const DESKTOP_TEXT_START_AT_1200: f32 = 388.0;
/// Text start minus the main panel's x on the base desktop layout: indent 20 +
/// gutter 20 + gap 4 + bullet 16 + row gaps 4 + text padding 12
/// (target/1586/d1-measure.md §2).
const DESKTOP_TEXT_OFFSET: f32 = 76.0;
const MAIN_PANEL: &str = "block:default-main-panel";
const CASES: u32 = 16;

/// Sorts first in the date-DESC feed, so it is the day the window
/// materialises at the top of the main panel.
const DAY_ID: &str = "phone-day";
const DAY_CONTENT: &str = "2026-12-31";
/// Entry rows under [`DAY_ID`], block depth 0..=3.
const JOURNAL_ROWS: [&str; 4] = [
    "phone-entry-d0",
    "phone-entry-d1",
    "phone-entry-d2",
    "phone-entry-d3",
];
/// Rows under `c1` of the graft page, so the main panel has block depth 2 and
/// 3.
const MAIN_DEEP_ROWS: [&str; 2] = ["phone-main-d2", "phone-main-d3"];

fn settle_frame(
    app: &HeadlessAppContext,
    bounds: &BoundsRegistry,
    runtime: &tokio::runtime::Runtime,
    env: &TestEnvironment,
) {
    let engine = env
        .reactive_engine
        .get()
        .expect("reactive engine after start_app");
    settle_window(
        app,
        bounds,
        engine.ui_watermark(),
        &mut || runtime.block_on(env.settle()),
        Duration::from_secs(60),
    )
    .unwrap_or_else(|e| panic!("window settle: {e}"));
}

fn focus_main(runtime: &tokio::runtime::Runtime, env: &TestEnvironment, block: &EntityUri) {
    let mut params: holon_api::StorageEntity = HashMap::new();
    params.insert("region".into(), Value::from(holon_api::Region::Main));
    params.insert("block_id".into(), Value::String(block.as_str().to_string()));
    runtime
        .block_on(env.test_ctx().execute_op("navigation", "focus", params))
        .unwrap_or_else(|e| panic!("focus Main on {block}: {e:#}"));
}

/// The one painted element of `widget_type` bound to `entity`; `None` when it
/// is not painted. Two painted boxes make the x ambiguous: a fixture error.
fn painted<'a>(
    elements: &'a [RenderedElement],
    entity: &EntityUri,
    widget_type: &str,
) -> Option<&'a RenderedElement> {
    let hits: Vec<&RenderedElement> = elements
        .iter()
        .filter(|e| e.entity_id.as_ref() == Some(entity) && e.widget_type == widget_type)
        .collect();
    assert!(
        hits.len() <= 1,
        "{entity} paints {} {widget_type} boxes: {:?}",
        hits.len(),
        hits.iter().map(|e| (&e.el_id, e.x)).collect::<Vec<_>>()
    );
    hits.first().copied()
}

struct Outline<'a> {
    app: std::cell::RefCell<&'a mut HeadlessAppContext>,
    window: gpui::AnyWindowHandle,
    bounds: &'a BoundsRegistry,
    runtime: &'a tokio::runtime::Runtime,
    env: &'a TestEnvironment,
    /// Frames at the static widths, when `HOLON_CAPTURE_DIR` is set.
    sink: &'a FrameSink,
}

impl Outline<'_> {
    /// Resize to `width`, settle until every row paints, and return the main
    /// panel's x and each row's text start, in row order.
    fn measure(&self, path: &str, rows: &[EntityUri], width: f32) -> (f32, Vec<f32>) {
        let engine = self
            .env
            .reactive_engine
            .get()
            .cloned()
            .expect("reactive engine");
        let reported = resize_window(&mut self.app.borrow_mut(), self.window, width, WINDOW_H);
        assert_eq!(
            reported, width,
            "the window reports {reported}px after a resize to {width}px"
        );
        settle_frame(&self.app.borrow(), self.bounds, self.runtime, self.env);
        let viewport = engine
            .ui_state()
            .viewport()
            .expect("the window pushed a viewport into UiState");
        assert_eq!(
            viewport.width_px, width,
            "UiState viewport is {}px but the window is {width}px: the layout under test is \
             not the one this width names",
            viewport.width_px
        );
        let sut = window_wide(Box::new(self.bounds.clone()), engine);
        let mut elements = self
            .runtime
            .block_on(async { sut.rendered_elements().await });
        for _ in 0..10 {
            if rows
                .iter()
                .all(|r| painted(&elements, r, "rendered_text").is_some())
            {
                break;
            }
            settle_frame(&self.app.borrow(), self.bounds, self.runtime, self.env);
            elements = self
                .runtime
                .block_on(async { sut.rendered_elements().await });
        }
        let starts: Vec<f32> = rows
            .iter()
            .map(|r| {
                painted(&elements, r, "rendered_text")
                    .unwrap_or_else(|| {
                        panic!(
                            "vacuity: at {width}px the {path} path painted no rendered_text for \
                             {r}, so its text start cannot be judged"
                        )
                    })
                    .x
                    + TEXT_PAD
            })
            .collect();
        let panel = painted(
            &elements,
            &EntityUri::parse(MAIN_PANEL).expect("panel uri"),
            "live_block",
        )
        .unwrap_or_else(|| panic!("vacuity: at {width}px no {MAIN_PANEL} live_block painted"))
        .x;
        eprintln!("[phone-width] path={path} width={width} panel_x={panel} text_starts={starts:?}");
        (panel, starts)
    }

    fn check(&self, path: &str, rows: &[EntityUri], width: f32) -> Result<(), TestCaseError> {
        let (panel, starts) = self.measure(path, rows, width);
        for pair in starts.windows(2) {
            proptest::prop_assert!(
                pair[1] > pair[0],
                "P2 at {width}px on {path}: text start must grow with depth, got {starts:?}"
            );
        }
        let top = starts[0];
        if width < PHONE_WIDTH_BREAKPOINT_PX {
            proptest::prop_assert!(
                top <= PHONE_TEXT_START_BUDGET + TOLERANCE,
                "P1 at {width}px on {path}: a top-level block's text starts at {top}px, past the \
                 {PHONE_TEXT_START_BUDGET}px phone budget (panel x {panel}, all depths {starts:?})"
            );
        } else {
            proptest::prop_assert!(
                (top - panel - DESKTOP_TEXT_OFFSET).abs() <= TOLERANCE,
                "P3 at {width}px on {path}: text starts {}px right of the main panel, the \
                 desktop layout puts it {DESKTOP_TEXT_OFFSET}px right",
                top - panel
            );
            if width == 1200.0 {
                proptest::prop_assert!(
                    (top - DESKTOP_TEXT_START_AT_1200).abs() <= TOLERANCE,
                    "P3 at 1200px on {path}: text starts at {top}px, the base desktop layout \
                     puts it at {DESKTOP_TEXT_START_AT_1200}px"
                );
            }
        }
        Ok(())
    }

    /// The static widths first, then the random draws, on one path.
    fn run(&self, path: &str, rows: &[EntityUri]) {
        for width in OUTLINE_WIDTH_EXAMPLES {
            self.check(path, rows, width)
                .unwrap_or_else(|e| panic!("static example {width}px: {e}"));
            self.sink.capture_pass(&format!("{path}-{width}px"));
        }
        let mut runner = TestRunner::new(Config {
            cases: CASES,
            failure_persistence: None,
            ..Config::default()
        });
        if let Err(e) = runner.run(&outline_width(), |width| self.check(path, rows, width)) {
            panic!("{path}: {e}");
        }
    }
}

#[test]
fn phone_width_outline_text_start() {
    let assets: Arc<dyn AssetSource> = Arc::new(());
    let mut app = HeadlessAppContext::with_platform(real_text_system(), assets, || {
        gpui_platform::current_headless_renderer()
    });
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let env = runtime
        .block_on(async { TestEnvironment::new(runtime.clone()) })
        .expect("test environment");
    runtime.block_on(async { env.start_app(true).await.expect("start_app") });

    let session = env.session_arc();
    let engine = env.reactive_engine.get().cloned().expect("reactive engine");
    let debug_services = env.debug_services().cloned().expect("debug services");
    let bounds = BoundsRegistry::new();
    let rebind = app
        .update(|cx| {
            launch_holon_window_rebindable(
                session.clone(),
                engine.clone(),
                runtime.handle().clone(),
                NavigationState::new(),
                bounds.clone(),
                Some(debug_services.clone()),
                None,
                "Holon-Phone-Width-Outline",
                cx,
            )
        })
        .expect("window opened");
    let window = rebind.window();
    settle_frame(&app, &bounds, &runtime, &env);
    let sink = FrameSink::new(&app, window);

    runtime
        .block_on(graft_empty_journal_day(&env, DAY_ID, DAY_CONTENT))
        .expect("graft the day page");
    let mut parent = DAY_ID.to_string();
    for row in JOURNAL_ROWS {
        runtime
            .block_on(env.create_block(row, &parent, row))
            .unwrap_or_else(|e| panic!("graft {row} under {parent}: {e:#}"));
        parent = row.to_string();
    }
    runtime.block_on(env.settle());
    focus_main(&runtime, &env, &EntityUri::block(JOURNALS_ID));
    let journal_rows: Vec<EntityUri> = JOURNAL_ROWS.iter().map(|r| EntityUri::block(r)).collect();
    let outline = Outline {
        app: std::cell::RefCell::new(&mut app),
        window,
        bounds: &bounds,
        runtime: &runtime,
        env: &env,
        sink: &sink,
    };
    outline.run("journals", &journal_rows);

    // `parent` and `c1` are the ids `graft_displayed_text_tree` grafts.
    runtime
        .block_on(graft_displayed_text_tree(&env))
        .expect("graft the main-panel tree");
    let mut parent = "c1".to_string();
    for row in MAIN_DEEP_ROWS {
        runtime
            .block_on(env.create_block(row, &parent, row))
            .unwrap_or_else(|e| panic!("graft {row} under {parent}: {e:#}"));
        parent = row.to_string();
    }
    runtime.block_on(env.settle());
    let main_rows: Vec<EntityUri> = ["parent", "c1"]
        .into_iter()
        .chain(MAIN_DEEP_ROWS)
        .map(EntityUri::block)
        .collect();
    let outline = Outline {
        app: std::cell::RefCell::new(&mut app),
        window,
        bounds: &bounds,
        runtime: &runtime,
        env: &env,
        sink: &sink,
    };
    outline.run("main", &main_rows);

    drop(rebind);
    app.update(|cx| cx.shutdown());
    app.run_until_parked();
    std::mem::forget(app);
    std::mem::forget(env);
}
