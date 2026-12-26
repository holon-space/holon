//! A top-level block's text starts near the left edge on a phone-width window.
//!
//! The real app renders the journals feed and a plain page in the main panel.
//! For each window width `outline_width()` draws, the test resizes the ONE
//! booted window (a resize is what a phone rotation does) and reads the painted
//! x of each row's `rendered_text`:
//! - Phone (w < 600): a top-level block's text starts at or before
//!   [`PHONE_TEXT_START_MAX_PX`]. This reads the clipped x; clipping can only
//!   raise a left edge, so a pass holds for the laid-out box too.
//! - Depth (every w): text start grows strictly with depth.
//! - Desktop (w >= 600): the desktop offsets are unchanged: text start sits
//!   [`DESKTOP_TEXT_OFFSET`] right of the main panel, and at 1200 px it is
//!   [`DESKTOP_TEXT_START_AT_1200`].
//! - Creation slot (every w): each painted creation slot leads with a bullet
//!   box at the x and size of a block bullet of some depth. The journals path
//!   must paint one: the feed holds an empty day. The main panel's slot comes
//!   and goes across resizes, so this judges it only when it is painted.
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
use holon_api::Value;
use holon_api::perspective::PHONE_WIDTH_BREAKPOINT_PX;
use holon_frontend::geometry::GeometryProvider;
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
use crate::pbt_harness::settle::HANG_DEADLINE;
use crate::pbt_harness::settle::settle_window;

const WINDOW_H: f32 = 800.0;
const SLOT_BULLET: &str = "block_bullet::__virtual:";
/// `rendered_text`'s inner left padding (rendered_text.rs): the glyphs start
/// this far right of the tracked box.
const TEXT_PAD: f32 = 12.0;
/// Layout px from taffy floats: 1 px covers rounding, nothing else.
const TOLERANCE: f32 = 1.0;
/// Upper limit of the text start in a phone-width window.
const PHONE_TEXT_START_MAX_PX: f32 = 80.0;
/// Text start on the desktop layout at 1200 px, measured on both paths.
const DESKTOP_TEXT_START_AT_1200: f32 = 388.0;
/// Text start minus the main panel's x on the base desktop layout: indent 20 +
/// gutter 20 + gap 4 + bullet 16 + row gaps 4 + text padding 12, on the
/// desktop layout.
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
        HANG_DEADLINE,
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
    fn measure(
        &self,
        path: &str,
        rows: &[EntityUri],
        width: f32,
    ) -> (f32, Vec<f32>, Vec<RenderedElement>) {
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
                && (path != "journals" || elements.iter().any(|e| e.el_id.starts_with(SLOT_BULLET)))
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
        (panel, starts, elements)
    }

    fn check(&self, path: &str, rows: &[EntityUri], width: f32) -> Result<(), TestCaseError> {
        let (panel, starts, elements) = self.measure(path, rows, width);
        {
            let blocks: Vec<&RenderedElement> = rows
                .iter()
                .map(|r| {
                    let id = holon_frontend::block_bullet_id_for(r.as_str());
                    elements
                        .iter()
                        .find(|e| e.el_id == id)
                        .unwrap_or_else(|| panic!("vacuity: at {width}px {id} is not painted"))
                })
                .collect();
            let slots: Vec<&RenderedElement> = elements
                .iter()
                .filter(|e| e.el_id.starts_with(SLOT_BULLET))
                .collect();
            proptest::prop_assert!(
                path != "journals" || !slots.is_empty(),
                "Slot bullet at {width}px: the empty journal day's creation slot paints no bullet; \
                 painted slot \
                 elements: {:?}",
                elements
                    .iter()
                    .filter(|e| e.el_id.contains("__virtual"))
                    .map(|e| (e.el_id.as_str(), e.x, e.y, e.width, e.height))
                    .collect::<Vec<_>>()
            );
            for slot in slots {
                proptest::prop_assert!(
                    blocks.iter().any(|b| (slot.x - b.x).abs() <= TOLERANCE
                        && (slot.width - b.width).abs() <= TOLERANCE
                        && (slot.height - b.height).abs() <= TOLERANCE),
                    "Slot bullet at {width}px: slot bullet {} (x {}, {}x{}) must match the box of a \
                     block bullet at some depth; block bullets: {:?}",
                    slot.el_id,
                    slot.x,
                    slot.width,
                    slot.height,
                    blocks
                        .iter()
                        .map(|b| (b.el_id.as_str(), b.x, b.width, b.height))
                        .collect::<Vec<_>>()
                );
            }
        }
        for pair in starts.windows(2) {
            proptest::prop_assert!(
                pair[1] > pair[0],
                "Depth at {width}px on {path}: text start must grow with depth, got {starts:?}"
            );
        }
        let top = starts[0];
        if width < PHONE_WIDTH_BREAKPOINT_PX {
            proptest::prop_assert!(
                top <= PHONE_TEXT_START_MAX_PX + TOLERANCE,
                "Phone budget at {width}px on {path}: a top-level block's text starts at {top}px, past the \
                 {PHONE_TEXT_START_MAX_PX}px phone budget (panel x {panel}, all depths {starts:?})"
            );
        } else {
            proptest::prop_assert!(
                (top - panel - DESKTOP_TEXT_OFFSET).abs() <= TOLERANCE,
                "Desktop offset at {width}px on {path}: text starts {}px right of the main panel, the \
                 desktop layout puts it {DESKTOP_TEXT_OFFSET}px right",
                top - panel
            );
            if width == 1200.0 {
                proptest::prop_assert!(
                    (top - DESKTOP_TEXT_START_AT_1200).abs() <= TOLERANCE,
                    "Desktop offset at 1200px on {path}: text starts at {top}px, the base desktop layout \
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

/// The real app in one headless window, booted and settled.
struct Booted {
    app: HeadlessAppContext,
    runtime: Arc<tokio::runtime::Runtime>,
    env: TestEnvironment,
    rebind: holon_gpui::RebindHandle,
    window: gpui::AnyWindowHandle,
    bounds: BoundsRegistry,
}

impl Booted {
    fn shutdown(self) {
        let Booted {
            mut app,
            env,
            rebind,
            ..
        } = self;
        drop(rebind);
        app.update(|cx| cx.shutdown());
        app.run_until_parked();
        std::mem::forget(app);
        std::mem::forget(env);
    }
}

fn boot(title: &'static str) -> Booted {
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
                None,
                title,
                cx,
            )
        })
        .expect("window opened");
    let window = rebind.window();
    settle_frame(&app, &bounds, &runtime, &env);
    Booted {
        app,
        runtime,
        env,
        rebind,
        window,
        bounds,
    }
}

#[test]
fn phone_width_outline_text_start() {
    let Booted {
        mut app,
        runtime,
        env,
        rebind,
        window,
        bounds,
    } = boot("Holon-Phone-Width-Outline");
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

    Booted {
        app,
        runtime,
        env,
        rebind,
        window,
        bounds,
    }
    .shutdown();
}

// Long block text wraps inside its row.
//
// One booted window shows four long-text slots (two plain, two tasks) and a
// one-line park block on the graft page. Each case writes generated contents
// into the slots, resizes the window and reads the painted boxes:
// - Right edge: each slot's text box ends at or before the right edge of every
//   tracked ancestor (the block row, the tree item, the panel).
// - Edit box: after a click on a slot, its `editable_text` box has the x and
//   width of its `rendered_text` box.
// A content-only column parent is
// `block_text_in_a_column_keeps_its_width`.

/// A row below this height paints only after `Wrap::reveal` scrolls to it.
const WRAP_WINDOW_H: f32 = 4000.0;
const WRAP_CASES: u32 = 12;
/// The block row's chrome left of a plain block's text: bullet 16 + gap 2 +
/// empty toggle 0 + gap 2 (block_profile.yaml `default`).
const PLAIN_CHROME: f32 = 20.0;
/// A task's state toggle box (state_toggle.rs): the extra chrome left of a
/// task's text.
const TASK_TOGGLE_W: f32 = 20.0;
const PARK_CONTENT: &str = "Park";

/// Four slots `(id, is_task)` and a park block on one path. A click on the
/// park block ends a slot's edit; its first height is one line.
struct WrapTree {
    path: &'static str,
    slots: [(&'static str, bool); 4],
    park: &'static str,
    /// Each slot is the child of the one before, so the slots cover four
    /// depths.
    chained: bool,
}

/// Top-level blocks of the graft page.
const MAIN_TOP: WrapTree = WrapTree {
    path: "main-top",
    slots: [
        ("wrap-plain-0", false),
        ("wrap-task-0", true),
        ("wrap-plain-1", false),
        ("wrap-task-1", true),
    ],
    park: "wrap-park",
    chained: false,
};
/// Under the graft tree's `parent`: block depth 1..=4.
const MAIN_DEEP: WrapTree = WrapTree {
    path: "main-deep",
    slots: [
        ("deep-plain-1", false),
        ("deep-task-2", true),
        ("deep-plain-3", false),
        ("deep-task-4", true),
    ],
    park: "deep-park",
    chained: true,
};
/// Under a journal day in the journals feed: block depth 0..=3.
const JOURNAL_DEEP: WrapTree = WrapTree {
    path: "journals",
    slots: [
        ("day-plain-0", false),
        ("day-task-1", true),
        ("day-plain-2", false),
        ("day-task-3", true),
    ],
    park: "day-park",
    chained: true,
};
/// The visible prefixes of two blocks that clipped on a phone, plus filler
/// words.
const CARD_GREY_BULLET: &str = "Make grey bullet for empty block so that a row with no text still \
                                reads as a block on a narrow phone screen and the user can tap it";
const CARD_LEFT_SPACE: &str = "Waste less space on the left side of the outline so that more of \
                               each line fits on a narrow phone screen without a horizontal scroll";

#[derive(Clone, Debug)]
struct WrapCase {
    width: f32,
    contents: [String; 4],
    keyword: String,
}

fn wrap_case() -> impl proptest::strategy::Strategy<Value = WrapCase> {
    use holon_integration_tests::pbt::generators::MODEL_DEFAULT_ACTIVE_KEYWORDS;
    use holon_integration_tests::pbt::generators::long_block_content_strategy;
    use proptest::strategy::Strategy;
    (
        outline_width(),
        proptest::array::uniform4(long_block_content_strategy()),
        // `set_field` refuses `?` on a block with empty content (a question
        // needs text), and the slots draw empty content.
        proptest::sample::select(
            MODEL_DEFAULT_ACTIVE_KEYWORDS
                .iter()
                .copied()
                .filter(|k| *k != "?")
                .collect::<Vec<_>>(),
        ),
    )
        .prop_map(|(width, contents, keyword)| WrapCase {
            width,
            contents,
            keyword: keyword.to_string(),
        })
}

/// Four slots of six such sentences each. At the 600px breakpoint the
/// sidebar leaves a depth-4 task 84px of text, so the main-deep slots paint
/// taller than the window together.
fn tall_case(width: f32) -> WrapCase {
    let tall = [CARD_LEFT_SPACE; 6].join(" ");
    WrapCase {
        width,
        contents: [tall.clone(), tall.clone(), tall.clone(), tall],
        keyword: "TODO".to_string(),
    }
}

/// The two clipped contents, each as a plain block and as a task.
fn card_case(width: f32) -> WrapCase {
    WrapCase {
        width,
        contents: [
            CARD_GREY_BULLET.to_string(),
            CARD_GREY_BULLET.to_string(),
            CARD_LEFT_SPACE.to_string(),
            CARD_LEFT_SPACE.to_string(),
        ],
        keyword: "TODO".to_string(),
    }
}

fn set_block_field(
    runtime: &tokio::runtime::Runtime,
    env: &TestEnvironment,
    id: &str,
    field: &str,
    value: &str,
) {
    let mut params: holon_api::StorageEntity = HashMap::new();
    params.insert("id".into(), Value::String(EntityUri::block(id).to_string()));
    params.insert("field".into(), Value::String(field.to_string()));
    params.insert("value".into(), Value::String(value.to_string()));
    runtime
        .block_on(env.test_ctx().execute_op("block", "set_field", params))
        .unwrap_or_else(|e| panic!("set {field} of {id} to {value:?}: {e:#}"));
}

/// The block's text box: `rendered_text` in read mode, `editable_text` while
/// it edits.
fn text_box<'a>(
    elements: &'a [RenderedElement],
    entity: &EntityUri,
) -> Option<&'a RenderedElement> {
    match (
        painted(elements, entity, "rendered_text"),
        painted(elements, entity, "editable_text"),
    ) {
        (Some(read), None) => Some(read),
        (None, Some(edit)) => Some(edit),
        (None, None) => None,
        (Some(_), Some(_)) => panic!("{entity} paints a rendered_text AND an editable_text box"),
    }
}

/// The tracked ancestors of `el`, nearest first.
fn ancestors<'a>(
    elements: &'a [RenderedElement],
    el: &RenderedElement,
) -> Vec<&'a RenderedElement> {
    let by_id: HashMap<&str, &RenderedElement> =
        elements.iter().map(|e| (e.el_id.as_str(), e)).collect();
    let mut chain = Vec::new();
    let mut next = el.parent_id.as_deref();
    while let Some(id) = next {
        let parent = by_id
            .get(id)
            .unwrap_or_else(|| panic!("{} names parent {id}, which is not painted", el.el_id));
        chain.push(*parent);
        next = parent.parent_id.as_deref();
    }
    chain
}

/// The box `id` was laid out in. `RenderedElement`'s rect is cut at the clip
/// edge, so it cannot show text that runs past a row ending at the window edge.
fn layout_box(bounds: &BoundsRegistry, id: &str) -> holon_frontend::geometry::Rect {
    bounds
        .element_info(id)
        .unwrap_or_else(|| panic!("{id} is painted but has no bounds entry"))
        .clip
        .layout
}

/// The `text`'s laid-out box ends at or before the right edge of each tracked
/// ancestor's laid-out box and of the window.
fn check_inside_row(
    bounds: &BoundsRegistry,
    elements: &[RenderedElement],
    text: &RenderedElement,
    window_w: f32,
    label: &str,
) -> Result<(), TestCaseError> {
    let chain = ancestors(elements, text);
    proptest::prop_assert!(
        !chain.is_empty(),
        "vacuity: {label}: the text box {} has no tracked ancestor to judge against",
        text.el_id
    );
    let t = layout_box(bounds, &text.el_id);
    let right = t.x + t.width;
    proptest::prop_assert!(
        right <= window_w + TOLERANCE,
        "Text box {label}: the text box ends at {right}px, past the {window_w}px window (layout x {} \
         width {})",
        t.x,
        t.width
    );
    for a in &chain {
        let b = layout_box(bounds, &a.el_id);
        proptest::prop_assert!(
            right <= b.x + b.width + TOLERANCE,
            "Text box {label}: the text box ends at {right}px, {}px past its ancestor {} `{}` (layout \
             x {} width {}); text box layout x {} width {}",
            right - (b.x + b.width),
            a.widget_type,
            a.el_id,
            b.x,
            b.width,
            t.x,
            t.width
        );
    }
    Ok(())
}

/// One booted window and the gestures the properties of this file drive it
/// with.
struct Win<'a> {
    app: std::cell::RefCell<&'a mut HeadlessAppContext>,
    window: gpui::AnyWindowHandle,
    bounds: &'a BoundsRegistry,
    runtime: &'a tokio::runtime::Runtime,
    env: &'a TestEnvironment,
}

struct Wrap<'a> {
    win: Win<'a>,
    sink: &'a FrameSink,
    tree: &'a WrapTree,
    /// What each slot holds now, so a case writes only what changed.
    current: std::cell::RefCell<[String; 4]>,
    keyword: std::cell::RefCell<String>,
    /// The park block's read-mode height: one line.
    one_line_h: std::cell::Cell<Option<f32>>,
    wrapped_cases: std::cell::Cell<u32>,
}

impl Win<'_> {
    /// Resize the window and settle until the engine lays out for `width`.
    fn resize(&self, width: f32, height: f32) {
        let reported = resize_window(&mut self.app.borrow_mut(), self.window, width, height);
        assert_eq!(
            reported, width,
            "the window reports {reported}px after a resize to {width}px"
        );
        self.settle();
        let viewport = self
            .env
            .reactive_engine
            .get()
            .expect("reactive engine")
            .ui_state()
            .viewport()
            .expect("the window pushed a viewport into UiState");
        assert_eq!(
            viewport.width_px, width,
            "UiState viewport is {}px but the window is {width}px",
            viewport.width_px
        );
    }

    fn elements(&self) -> Vec<RenderedElement> {
        let engine = self
            .env
            .reactive_engine
            .get()
            .cloned()
            .expect("reactive engine");
        let sut = window_wide(Box::new(self.bounds.clone()), engine);
        self.runtime
            .block_on(async { sut.rendered_elements().await })
    }

    fn settle(&self) {
        settle_frame(&self.app.borrow(), self.bounds, self.runtime, self.env);
    }

    /// Settle until `ready` holds on the painted elements. Each retry waits for
    /// a watermark change or a window task; the deadline is a hang guard.
    fn frame_until(
        &self,
        what: impl FnOnce() -> String,
        ready: impl Fn(&[RenderedElement]) -> bool,
    ) -> Vec<RenderedElement> {
        const HANG_GUARD: Duration = Duration::from_secs(45);
        let engine = self
            .env
            .reactive_engine
            .get()
            .cloned()
            .expect("reactive engine");
        let app = self.app.borrow();
        let mut painted = None;
        let reached = crate::pbt_harness::settle::wait_until(
            &**app,
            engine.ui_watermark(),
            &mut || self.settle(),
            &mut || {
                let elements = self.elements();
                let ok = ready(&elements);
                painted = Some(elements);
                ok
            },
            HANG_DEADLINE.at_most(HANG_GUARD),
        );
        assert!(reached, "hang guard: after {HANG_GUARD:?} {}", what());
        painted.expect("wait_until tried ready at least once")
    }

    fn click(&self, x: f32, y: f32) {
        use gpui::InputEvent;
        let position = gpui::Point {
            x: gpui::px(x),
            y: gpui::px(y),
        };
        let window = self.window;
        self.app.borrow_mut().update(|cx| {
            window
                .update(cx, |_, window, cx| {
                    window.dispatch_event(
                        gpui::MouseDownEvent {
                            position,
                            button: gpui::MouseButton::Left,
                            modifiers: Default::default(),
                            click_count: 1,
                            first_mouse: false,
                        }
                        .to_platform_input(),
                        cx,
                    );
                    window.dispatch_event(
                        gpui::MouseUpEvent {
                            position,
                            button: gpui::MouseButton::Left,
                            modifiers: Default::default(),
                            click_count: 1,
                        }
                        .to_platform_input(),
                        cx,
                    );
                })
                .expect("window alive for a click")
        });
        self.settle();
    }

    /// The main panel's painted box.
    fn main_panel(&self, elements: &[RenderedElement]) -> RenderedElement {
        let panel = EntityUri::block("default-main-panel");
        elements
            .iter()
            .find(|e| e.widget_type == "live_block" && e.entity_id.as_ref() == Some(&panel))
            .expect("the main panel paints a live_block")
            .clone()
    }

    /// A mouse wheel over the main panel: `dy > 0` scrolls toward the top.
    fn wheel(&self, dy: f32) {
        use gpui::InputEvent;
        let panel = self.main_panel(&self.elements());
        let position = gpui::Point {
            x: gpui::px(panel.x + panel.width / 2.0),
            y: gpui::px(panel.y + panel.height / 2.0),
        };
        let window = self.window;
        self.app.borrow_mut().update(|cx| {
            window
                .update(cx, |_, window, cx| {
                    window.dispatch_event(
                        gpui::MouseMoveEvent {
                            position,
                            pressed_button: None,
                            modifiers: Default::default(),
                        }
                        .to_platform_input(),
                        cx,
                    );
                    window.dispatch_event(
                        gpui::ScrollWheelEvent {
                            position,
                            delta: gpui::ScrollDelta::Pixels(gpui::Point {
                                x: gpui::px(0.0),
                                y: gpui::px(dy),
                            }),
                            modifiers: Default::default(),
                            touch_phase: gpui::TouchPhase::Moved,
                        }
                        .to_platform_input(),
                        cx,
                    );
                })
                .expect("window alive for a wheel")
        });
        self.settle();
    }

    /// Scroll the main panel until `uri`'s text box starts inside it, and
    /// return that frame. The panel is a virtualized list: a row far below
    /// the window paints no box. Scroll-into-view does not find rows nested
    /// this deep, so the test scrolls with the wheel.
    fn reveal(&self, uri: &EntityUri, width: f32) -> Vec<RenderedElement> {
        const MAX_STEPS: u32 = 64;
        self.wheel(1.0e6);
        for _ in 0..MAX_STEPS {
            let elements = self.elements();
            let panel = self.main_panel(&elements);
            match text_box(&elements, uri).map(|b| b.y) {
                Some(y) if y >= panel.y && y + 8.0 <= panel.y + panel.height => return elements,
                Some(y) => self.wheel(panel.y - y),
                None => self.wheel(-WRAP_WINDOW_H / 2.0),
            }
        }
        panic!(
            "hang guard: after {MAX_STEPS} wheel steps at {width}px the text box of {uri} does not \
             start inside the main panel"
        )
    }
}

impl Wrap<'_> {
    /// Click the park block, then wait until `slot` paints read mode.
    fn leave_edit(&self, slot: &EntityUri, width: f32) {
        let park_uri = EntityUri::block(self.tree.park);
        let park = text_box(&self.win.reveal(&park_uri, width), &park_uri)
            .expect("park painted")
            .clone();
        self.win.click(park.x + 4.0, park.y + 4.0);
        self.win.reveal(slot, width);
        self.win.frame_until(
            || format!("at {width}px {slot} did not leave its edit"),
            |els| painted(els, slot, "rendered_text").is_some(),
        );
    }

    /// Write the case into the slots and resize the window.
    fn apply(&self, case: &WrapCase) {
        for (i, (id, is_task)) in self.tree.slots.iter().enumerate() {
            if self.current.borrow()[i] != case.contents[i] {
                set_block_field(
                    self.win.runtime,
                    self.win.env,
                    id,
                    "content",
                    &case.contents[i],
                );
                self.current.borrow_mut()[i] = case.contents[i].clone();
            }
            if *is_task && *self.keyword.borrow() != case.keyword {
                set_block_field(
                    self.win.runtime,
                    self.win.env,
                    id,
                    "task_state",
                    &case.keyword,
                );
            }
        }
        *self.keyword.borrow_mut() = case.keyword.clone();
        self.win.runtime.block_on(self.win.env.settle());
        self.win.resize(case.width, WRAP_WINDOW_H);
    }

    fn check(&self, case: &WrapCase) -> Result<(), TestCaseError> {
        let width = case.width;
        let engine = self
            .win
            .env
            .reactive_engine
            .get()
            .cloned()
            .expect("reactive engine");
        // A case that failed after its click leaves that slot editing.
        let editing = engine.ui_state().focused_block().filter(|f| {
            self.tree
                .slots
                .iter()
                .any(|(id, _)| EntityUri::block(id) == *f)
        });
        if let Some(slot) = editing {
            self.leave_edit(&slot, width);
        }
        self.apply(case);
        let park_uri = EntityUri::block(self.tree.park);
        let park = text_box(&self.win.reveal(&park_uri, width), &park_uri)
            .expect("park painted")
            .clone();
        if self.one_line_h.get().is_none() {
            assert_eq!(
                park.widget_type, "rendered_text",
                "the park block edits before the first case"
            );
            self.one_line_h.set(Some(park.height));
        }
        let one_line_h = self.one_line_h.get().expect("one-line height");
        let mut wrapped = false;
        for (i, (id, is_task)) in self.tree.slots.iter().enumerate() {
            let uri = EntityUri::block(id);
            let elements = self.win.reveal(&uri, width);
            let text = painted(&elements, &uri, "rendered_text").unwrap_or_else(|| {
                panic!(
                    "vacuity: at {width}px slot {id} paints no rendered_text (it should not edit)"
                )
            });
            let content = &case.contents[i];
            if let Some(shown) = &text.displayed_text {
                if !content.contains(['[', '*', '~']) {
                    proptest::prop_assert_eq!(
                        shown,
                        &holon_api::content_canonical::canonicalize_stored_content(content, false),
                        "stale frame: at {}px slot {} shows other text than the case wrote",
                        width,
                        id
                    );
                }
            }
            let chain: Vec<String> = ancestors(&elements, text)
                .iter()
                .map(|a| format!("{}({}+{})", a.widget_type, a.x, a.width))
                .collect();
            eprintln!(
                "[wrap] path={} width={width} slot={id} task={is_task} chars={} marks={} spaceless_run={} \
                 shown={} text_x={} text_y={} text_w={} text_h={} right={} chain={chain:?}",
                self.tree.path,
                content.len(),
                content.contains("[["),
                content.split(' ').any(|w| w.len() >= 60),
                text.displayed_text.is_some(),
                text.x,
                text.y,
                text.width,
                text.height,
                text.x + text.width
            );
            wrapped |= text.height > one_line_h + TOLERANCE;
            // The shadow tracker `rendered_text#N` sits between the widget box
            // and the row.
            let row = *ancestors(&elements, text)
                .iter()
                .find(|a| a.widget_type != "rendered_text")
                .expect("a tracked ancestor above the text box");
            assert_eq!(
                row.widget_type, "row",
                "{id}: the text box's parent is not the block row"
            );
            let chrome = PLAIN_CHROME + if *is_task { TASK_TOGGLE_W } else { 0.0 };
            proptest::prop_assert!(
                (text.x - row.x - chrome).abs() <= TOLERANCE,
                "vacuity: at {}px slot {} (task {}) starts {}px right of its row, the block row \
                 puts it {}px right",
                width,
                id,
                is_task,
                text.x - row.x,
                chrome
            );
            check_inside_row(
                self.win.bounds,
                &elements,
                text,
                width,
                &format!("on {} at {width}px slot {id}", self.tree.path),
            )?;
        }
        if wrapped {
            self.wrapped_cases.set(self.wrapped_cases.get() + 1);
        }

        let target = (0..self.tree.slots.len())
            .max_by_key(|i| case.contents[*i].len())
            .expect("four slots");
        let target_uri = EntityUri::block(self.tree.slots[target].0);
        let read = painted(
            &self.win.reveal(&target_uri, width),
            &target_uri,
            "rendered_text",
        )
        .expect("the target paints read mode")
        .clone();
        self.win.click(read.x + 4.0, read.y + 4.0);
        let after = self.win.frame_until(
            || format!("at {width}px a click on {target_uri} painted no editable_text"),
            |els| painted(els, &target_uri, "editable_text").is_some(),
        );
        let edit = painted(&after, &target_uri, "editable_text").expect("editable painted");
        eprintln!(
            "[wrap-edit] path={} width={width} slot={target_uri} read_x={} read_w={} edit_x={} edit_w={}",
            self.tree.path, read.x, read.width, edit.x, edit.width
        );
        check_inside_row(
            self.win.bounds,
            &after,
            edit,
            width,
            &format!("at {width}px editing {target_uri}"),
        )?;
        proptest::prop_assert!(
            (edit.x - read.x).abs() <= TOLERANCE && (edit.width - read.width).abs() <= TOLERANCE,
            "Edit box at {width}px on {target_uri}: the read box is x {} width {}, the edit box is x {} \
             width {}",
            read.x,
            read.width,
            edit.x,
            edit.width
        );
        self.leave_edit(&target_uri, width);
        Ok(())
    }
}

impl Wrap<'_> {
    /// The static examples, then the random cases; then every slot goes back
    /// to a one-line content so the next tree paints in the window.
    fn run(&self) {
        for width in [360.0, 1200.0] {
            self.check(&card_case(width)).unwrap_or_else(|e| {
                panic!(
                    "static example on {}: the card contents at {width}px: {e}",
                    self.tree.path
                )
            });
            self.sink
                .capture_pass(&format!("wrap-{}-card-{width}px", self.tree.path));
        }
        self.check(&tall_case(600.0)).unwrap_or_else(|e| {
            panic!(
                "static example on {}: tall contents at 600px: {e}",
                self.tree.path
            )
        });
        let mut runner = TestRunner::new(Config {
            cases: WRAP_CASES,
            failure_persistence: None,
            ..Config::default()
        });
        if let Err(e) = runner.run(&wrap_case(), |case| self.check(&case)) {
            panic!("{}: {e}", self.tree.path);
        }
        assert!(
            self.wrapped_cases.get() > 0,
            "vacuity on {}: no case drew a content that wraps, so the right-edge check judged no wrapping text",
            self.tree.path
        );
        for (id, _) in self.tree.slots {
            set_block_field(self.win.runtime, self.win.env, id, "content", id);
        }
        self.win.runtime.block_on(self.win.env.settle());
    }
}

/// Graft `tree` under `root`: the slots (tasks get TODO), then the park block.
fn graft_wrap_tree(
    runtime: &tokio::runtime::Runtime,
    env: &TestEnvironment,
    tree: &WrapTree,
    root: &str,
) {
    let mut parent = root.to_string();
    for (id, is_task) in tree.slots {
        runtime
            .block_on(env.create_block(id, &parent, id))
            .unwrap_or_else(|e| panic!("graft {id} under {parent}: {e:#}"));
        if is_task {
            set_block_field(runtime, env, id, "task_state", "TODO");
        }
        if tree.chained {
            parent = id.to_string();
        }
    }
    runtime
        .block_on(env.create_block(tree.park, root, PARK_CONTENT))
        .unwrap_or_else(|e| panic!("graft {} under {root}: {e:#}", tree.park));
    runtime.block_on(env.settle());
}

#[test]
fn long_block_text_wraps_inside_the_row() {
    use holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_ID;
    let Booted {
        mut app,
        runtime,
        env,
        rebind,
        window,
        bounds,
    } = boot("Holon-Phone-Width-Wrap");
    let sink = FrameSink::new(&app, window);
    runtime
        .block_on(graft_displayed_text_tree(&env))
        .expect("graft the main-panel tree");
    graft_wrap_tree(&runtime, &env, &MAIN_TOP, GRAFT_PAGE_ID);
    // `parent` is the top-level block `graft_displayed_text_tree` grafts.
    graft_wrap_tree(&runtime, &env, &MAIN_DEEP, "parent");
    runtime
        .block_on(graft_empty_journal_day(&env, DAY_ID, DAY_CONTENT))
        .expect("graft the day page");
    graft_wrap_tree(&runtime, &env, &JOURNAL_DEEP, DAY_ID);
    for tree in [&MAIN_TOP, &MAIN_DEEP, &JOURNAL_DEEP] {
        if tree.path == JOURNAL_DEEP.path {
            focus_main(&runtime, &env, &EntityUri::block(JOURNALS_ID));
        }
        Wrap {
            win: Win {
                app: std::cell::RefCell::new(&mut app),
                window,
                bounds: &bounds,
                runtime: &runtime,
                env: &env,
            },
            sink: &sink,
            tree,
            current: std::cell::RefCell::new(tree.slots.map(|(id, _)| id.to_string())),
            keyword: std::cell::RefCell::new("TODO".to_string()),
            one_line_h: std::cell::Cell::new(None),
            wrapped_cases: std::cell::Cell::new(0),
        }
        .run();
    }
    Booted {
        app,
        runtime,
        env,
        rebind,
        window,
        bounds,
    }
    .shutdown();
}
// Row pitch: the vertical room a one-line block takes.

/// The fixed widths of the pitch properties: phones, both sides of the
/// breakpoint, and a wide desktop.
const PITCH_WIDTHS: [f32; 6] = [360.0, 393.0, 599.0, 600.0, 1200.0, 1512.0];
const LEFT_SIDEBAR: &str = "block:default-left-sidebar";

const PT_PLAIN_A: &str = "pt-plain-a";
const PT_PLAIN_B: &str = "pt-plain-b";
const PT_TASK_A: &str = "pt-task-a";
const PT_TASK_B: &str = "pt-task-b";
const PT_EMPTY: &str = "pt-empty";
const PT_TWO_LINES: &str = "pt-two-lines";
const PT_MARKED: &str = "pt-marked";
const PT_CONFLICT: &str = "pt-conflict";
const PT_QUERY: &str = "pt-query";
const PT_QUERY_DATA: &str = "pt-query-data";
const PT_IMAGE: &str = "pt-image";
const PT_CODE: &str = "pt-code";
const PT_PARK: &str = "pt-park";

/// The text rows of the pitch page, top-level under the graft page, in
/// order.
const PT_TEXT_ROWS: [(&str, &str); 10] = [
    (PT_PLAIN_A, "Alpha row"),
    (PT_PLAIN_B, "Bravo row"),
    (PT_TASK_A, "Charlie task"),
    (PT_TASK_B, "Delta task"),
    (PT_EMPTY, "empty"),
    (PT_TWO_LINES, "First line\nSecond line"),
    // The link names another page: on its own page the row would come back
    // below as a linked reference, with the same bullet id.
    (PT_MARKED, "**bold** and `code` and [[Journals]]"),
    (PT_CONFLICT, "Conflict copy"),
    (PT_QUERY, "Query head"),
    (PT_PARK, PARK_CONTENT),
];

fn create_typed_block(
    runtime: &tokio::runtime::Runtime,
    env: &TestEnvironment,
    id: &str,
    parent: &str,
    content_type: holon_api::ContentType,
    content: &str,
) {
    let mut params: holon_api::StorageEntity = HashMap::new();
    params.insert("id".into(), Value::String(EntityUri::block(id).to_string()));
    params.insert(
        "parent_id".into(),
        Value::String(EntityUri::block(parent).to_string()),
    );
    params.insert("content".into(), Value::String(content.to_string()));
    params.insert("content_type".into(), content_type.into());
    runtime
        .block_on(env.test_ctx().execute_op("block", "create", params))
        .unwrap_or_else(|e| panic!("create {content_type:?} block {id}: {e:#}"));
}

/// The graft page with one row of each kind the pitch cases name, plus an
/// image block and a code block between the query head and the park row.
fn graft_pitch_page(runtime: &tokio::runtime::Runtime, env: &TestEnvironment) {
    use holon_api::ContentType;
    use holon_api::QueryLanguage;
    use holon_api::SourceLanguage;
    use holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_ID;
    runtime
        .block_on(graft_displayed_text_tree(env))
        .expect("graft the main-panel tree");
    let source = |id: &str, parent: &str, language: SourceLanguage, content: &str| {
        runtime
            .block_on(env.create_source_block(id, parent, language, content))
            .unwrap_or_else(|e| panic!("graft source {id} under {parent}: {e:#}"));
    };
    for (id, content) in PT_TEXT_ROWS {
        if id == PT_PARK {
            create_typed_block(
                runtime,
                env,
                PT_IMAGE,
                GRAFT_PAGE_ID,
                ContentType::Image,
                "pitch-missing.png",
            );
            source(
                PT_CODE,
                GRAFT_PAGE_ID,
                SourceLanguage::Other("python".to_string()),
                "print('pitch')",
            );
        }
        runtime
            .block_on(env.create_block(id, GRAFT_PAGE_ID, content))
            .unwrap_or_else(|e| panic!("graft {id}: {e:#}"));
    }
    for id in [PT_TASK_A, PT_TASK_B, PT_CONFLICT, PT_QUERY] {
        set_block_field(runtime, env, id, "task_state", "TODO");
    }
    set_block_field(runtime, env, PT_EMPTY, "content", "");
    set_block_field(
        runtime,
        env,
        PT_CONFLICT,
        "pairing_conflict_of",
        &EntityUri::block(PT_PLAIN_A).to_string(),
    );
    runtime
        .block_on(env.create_block(PT_QUERY_DATA, GRAFT_PAGE_ID, "Query data"))
        .unwrap_or_else(|e| panic!("graft {PT_QUERY_DATA}: {e:#}"));
    for i in 1..=2 {
        source(
            &format!("pt-query-row-{i}"),
            PT_QUERY_DATA,
            SourceLanguage::Other("qdata".to_string()),
            &format!("QROW-{i}"),
        );
    }
    source(
        &format!("{PT_QUERY}::src::0"),
        PT_QUERY,
        SourceLanguage::Query(QueryLanguage::HolonSql),
        &format!(
            "SELECT id, content FROM block_raw WHERE parent_id = 'block:{PT_QUERY_DATA}' ORDER BY \
             content"
        ),
    );
    source(
        &format!("{PT_QUERY}::render::0"),
        PT_QUERY,
        SourceLanguage::Render,
        r#"list(#{sortkey: "content", item_template: rendered_text(col("content"))})"#,
    );
    runtime.block_on(env.settle());
}

impl Win<'_> {
    fn layout(&self, el: &RenderedElement) -> holon_frontend::geometry::Rect {
        layout_box(self.bounds, &el.el_id)
    }

    fn focused(&self) -> Option<EntityUri> {
        self.env
            .reactive_engine
            .get()
            .expect("reactive engine")
            .ui_state()
            .focused_block()
    }

    /// End every edit: the start state "nothing edited".
    fn blur(&self) {
        self.env
            .reactive_engine
            .get()
            .expect("reactive engine")
            .ui_state()
            .focused_block_mutable()
            .set(None);
        self.settle();
    }

    fn set_left_sidebar_open(&self, open: bool) {
        let services: Arc<dyn holon_frontend::reactive::BuilderServices> = self
            .env
            .reactive_engine
            .get()
            .cloned()
            .expect("reactive engine");
        services.set_widget_open(LEFT_SIDEBAR, open);
        self.settle();
    }

    /// Settle until each of `ids` paints a text box, read mode unless it is
    /// `editing`.
    fn rows_painted(
        &self,
        ids: &[&str],
        editing: Option<&str>,
        width: f32,
    ) -> Vec<RenderedElement> {
        self.frame_until(
            || format!("at {width}px the rows {ids:?} (editing {editing:?}) do not all paint"),
            |els| {
                ids.iter().all(|id| {
                    let want = if Some(*id) == editing {
                        "editable_text"
                    } else {
                        "rendered_text"
                    };
                    painted(els, &EntityUri::block(id), want).is_some()
                })
            },
        )
    }

    /// The laid-out text box of `id`; a row that paints none is a fixture
    /// error.
    fn text_rect(
        &self,
        els: &[RenderedElement],
        id: &str,
        width: f32,
    ) -> holon_frontend::geometry::Rect {
        let uri = EntityUri::block(id);
        self.layout(
            text_box(els, &uri)
                .unwrap_or_else(|| panic!("vacuity: at {width}px {uri} paints no text box")),
        )
    }

    /// Click `id` and wait until it edits. The click lands in the padding above
    /// the first text line: a link takes a click only on its glyphs.
    fn edit(&self, id: &str, width: f32) -> Vec<RenderedElement> {
        let uri = EntityUri::block(id);
        let els = self.elements();
        let read = self.text_rect(&els, id, width);
        let page = self.main_root();
        self.click(read.x + TEXT_PAD + 4.0, read.y + 2.0);
        assert_eq!(
            self.main_root(),
            page,
            "at {width}px the click that edits {uri} opened another page"
        );
        self.frame_until(
            || format!("at {width}px a click on {uri} painted no editable_text"),
            |els| painted(els, &uri, "editable_text").is_some(),
        )
    }

    fn main_root(&self) -> EntityUri {
        let rows = self
            .runtime
            .block_on(self.env.query_sql(ACTIVE_MAIN_ROOT_SQL))
            .expect("read the active Main root");
        let raw = rows
            .first()
            .and_then(|row| row.get("root_id"))
            .and_then(|v| v.as_string())
            .expect("the main region has a root");
        EntityUri::parse(raw).expect("focus_roots.root_id is a block URI")
    }
}

const ACTIVE_MAIN_ROOT_SQL: &str = "SELECT fr.root_id FROM focus_roots fr JOIN navigation_cursor \
                                    nc ON nc.history_id = fr.history_id WHERE fr.region = 'main' \
                                    AND nc.region = 'main'";

/// The pitch of a one-line block on a phone.
const PHONE_PITCH: f32 = 32.0;
/// The pitch of the desktop layout; it does not change.
const DESKTOP_PITCH: f32 = 42.0;
/// The pitch of two page rows in the left sidebar.
const PHONE_PAGE_ROW_PITCH: f32 = 32.0;
const DESKTOP_PAGE_ROW_PITCH: f32 = 34.0;
/// What the change must leave alone is compared without the rounding pixel.
const UNCHANGED: f32 = 0.01;
/// The widest free strip between the text boxes of two rows on a phone.
const PHONE_STRIP_MAX: f32 = 4.0;

fn expected_pitch(width: f32) -> f32 {
    if width < PHONE_WIDTH_BREAKPOINT_PX {
        PHONE_PITCH
    } else {
        DESKTOP_PITCH
    }
}

/// How far a height may be off: a rounding pixel on a phone, nothing on the
/// desktop layout.
fn slack(width: f32) -> f32 {
    if is_phone(width) {
        TOLERANCE
    } else {
        UNCHANGED
    }
}

fn is_phone(width: f32) -> bool {
    width < PHONE_WIDTH_BREAKPOINT_PX
}

/// Adjacent top-level rows of the pitch page whose upper row is one line
/// high and shows no notice or badge.
const PT_ONE_LINE_PAIRS: [(&str, &str); 5] = [
    (PT_PLAIN_A, PT_PLAIN_B),
    (PT_PLAIN_B, PT_TASK_A),
    (PT_TASK_A, PT_TASK_B),
    (PT_TASK_B, PT_EMPTY),
    (PT_EMPTY, PT_TWO_LINES),
];

/// Four adjacent top-level rows after the fixed ones; 1 and 3 are tasks.
const PT_SLOTS: [&str; 4] = ["pt-slot-0", "pt-slot-1", "pt-slot-2", "pt-slot-3"];
const MARKED: [&str; 3] = ["**bold** word", "`code` word", "[[Journals]] word"];

#[derive(Clone, Debug)]
enum Slot {
    Empty,
    OneLine(String),
    Marked(String),
    Wrapped,
}

impl Slot {
    fn content(&self) -> String {
        match self {
            Slot::Empty => String::new(),
            Slot::OneLine(s) => s.clone(),
            Slot::Marked(s) => s.clone(),
            Slot::Wrapped => [CARD_LEFT_SPACE; 3].join(" "),
        }
    }

    fn one_line(&self) -> bool {
        !matches!(self, Slot::Wrapped)
    }
}

fn slot() -> impl proptest::strategy::Strategy<Value = Slot> {
    use proptest::strategy::Just;
    use proptest::strategy::Strategy;
    proptest::prop_oneof![
        Just(Slot::Empty),
        "[A-Za-z]{1,8}( [A-Za-z]{1,6})?".prop_map(Slot::OneLine),
        proptest::sample::select(MARKED.to_vec()).prop_map(|s| Slot::Marked(s.to_string())),
        Just(Slot::Wrapped),
    ]
}

#[derive(Clone, Debug)]
struct PitchCase {
    width: f32,
    slots: [Slot; 4],
    keyword: String,
    edited: Option<usize>,
}

/// Task keywords a block with empty content takes (`?` needs text).
fn slot_keywords() -> Vec<&'static str> {
    holon_integration_tests::pbt::generators::MODEL_DEFAULT_ACTIVE_KEYWORDS
        .iter()
        .copied()
        .filter(|k| *k != "?")
        .collect()
}

fn pitch_case() -> impl proptest::strategy::Strategy<Value = PitchCase> {
    use proptest::strategy::Strategy;
    (
        outline_width(),
        proptest::array::uniform4(slot()),
        proptest::sample::select(slot_keywords()),
        proptest::option::of(0..PT_SLOTS.len()),
    )
        .prop_map(|(width, slots, keyword, edited)| PitchCase {
            width,
            slots,
            keyword: keyword.to_string(),
            edited,
        })
}

/// One case for each width; each of the three one-line slots is edited on a
/// phone and on the desktop.
fn fixed_pitch_cases() -> Vec<PitchCase> {
    PITCH_WIDTHS
        .into_iter()
        .zip([0, 1, 2].into_iter().cycle())
        .map(|(width, edited)| PitchCase {
            width,
            slots: [
                Slot::OneLine("Echo".to_string()),
                Slot::Empty,
                Slot::Marked(MARKED[2].to_string()),
                Slot::Wrapped,
            ],
            keyword: "TODO".to_string(),
            edited: Some(edited),
        })
        .collect()
}

/// A row whose text is one line and whose source text fills the line of a
/// narrow window.
fn long_source_in_the_editor(marked: &str) -> PitchCase {
    PitchCase {
        width: 300.0,
        slots: [
            Slot::Empty,
            Slot::Marked(marked.to_string()),
            Slot::Marked(MARKED[0].to_string()),
            Slot::Empty,
        ],
        keyword: "LATER".to_string(),
        edited: Some(1),
    }
}

/// Runs every fixed example and then `cases` drawn ones, and panics at the
/// end with every red, so one run shows each failing example of the part.
fn run_part<T: std::fmt::Debug>(
    part: &str,
    examples: Vec<T>,
    strategy: impl proptest::strategy::Strategy<Value = T>,
    cases: u32,
    counts: &Counts,
    check: impl Fn(&T) -> Result<(), TestCaseError>,
) {
    let mut reds = Vec::new();
    for example in examples {
        if let Err(e) = check(&example) {
            eprintln!("[red] {part}: static example {example:?}: {e}");
            reds.push(format!("static example {example:?}: {e}"));
        }
    }
    let mut runner = TestRunner::new(Config {
        cases,
        failure_persistence: None,
        // Each case drives the window; a long shrink adds minutes, not
        // information.
        max_shrink_iters: 8,
        ..Config::default()
    });
    if let Err(e) = runner.run(&strategy, |v| check(&v)) {
        eprintln!("[red] {part}: drawn: {e}");
        reds.push(format!("drawn: {e}"));
    }
    assert!(
        reds.is_empty(),
        "{part}: {} red:\n{}",
        reds.len(),
        reds.join("\n")
    );
    counts.assert_each(part);
}

/// How many cases judged each situation; a situation no case reached fails
/// the run.
struct Counts(std::cell::RefCell<std::collections::BTreeMap<&'static str, u32>>);

impl Counts {
    fn new(situations: &[&'static str]) -> Self {
        Counts(std::cell::RefCell::new(
            situations.iter().map(|s| (*s, 0)).collect(),
        ))
    }

    fn hit(&self, situation: &'static str) {
        *self
            .0
            .borrow_mut()
            .get_mut(situation)
            .unwrap_or_else(|| panic!("{situation} is not a counted situation")) += 1;
    }

    fn assert_each(&self, part: &str) {
        let counts = self.0.borrow();
        eprintln!("[counts] {part}: {counts:?}");
        let empty: Vec<&&str> = counts
            .iter()
            .filter(|(_, n)| **n == 0)
            .map(|(s, _)| s)
            .collect();
        assert!(
            empty.is_empty(),
            "vacuity: {part}: no case judged {empty:?}; counts {counts:?}"
        );
    }
}

struct Pitch<'a> {
    win: Win<'a>,
    current: std::cell::RefCell<[String; 4]>,
    keyword: std::cell::RefCell<String>,
    counts: Counts,
}

impl<'a> Pitch<'a> {
    fn new(win: Win<'a>, situations: &[&'static str]) -> Self {
        Pitch {
            win,
            current: std::cell::RefCell::new(PT_SLOTS.map(|id| id.to_string())),
            keyword: std::cell::RefCell::new("TODO".to_string()),
            counts: Counts::new(situations),
        }
    }

    fn ids() -> Vec<&'static str> {
        PT_ONE_LINE_PAIRS
            .iter()
            .flat_map(|(a, b)| [*a, *b])
            .chain(PT_SLOTS)
            .collect()
    }

    fn apply(&self, case: &PitchCase) {
        let (runtime, env) = (self.win.runtime, self.win.env);
        for (i, id) in PT_SLOTS.iter().enumerate() {
            let content = case.slots[i].content();
            if self.current.borrow()[i] != content {
                set_block_field(runtime, env, id, "content", &content);
                self.current.borrow_mut()[i] = content;
            }
            if i % 2 == 1 && *self.keyword.borrow() != case.keyword {
                set_block_field(runtime, env, id, "task_state", &case.keyword);
            }
        }
        *self.keyword.borrow_mut() = case.keyword.clone();
        runtime.block_on(env.settle());
        self.win.resize(case.width, WRAP_WINDOW_H);
    }

    /// Each upper row of `pairs` starts `expected_pitch` above its lower
    /// neighbour. Read on the frame just painted: the boxes are looked up
    /// live.
    fn pitch_misses(
        &self,
        els: &[RenderedElement],
        pairs: &[(&str, &str)],
        width: f32,
        mode: &str,
    ) -> Vec<String> {
        self.pitch_misses_around(els, pairs, width, mode, None)
    }

    /// As [`Self::pitch_misses`], where the row `taller.0` is `taller.1`
    /// higher than one line.
    fn pitch_misses_around(
        &self,
        els: &[RenderedElement],
        pairs: &[(&str, &str)],
        width: f32,
        mode: &str,
        taller: Option<(&str, f32)>,
    ) -> Vec<String> {
        let want = expected_pitch(width);
        let pitches: Vec<f32> = pairs
            .iter()
            .map(|(upper, lower)| {
                self.win.text_rect(els, lower, width).y - self.win.text_rect(els, upper, width).y
            })
            .collect();
        eprintln!("[pitch] width={width} mode={mode} pitches={pitches:?} want={want}");
        pairs
            .iter()
            .zip(pitches)
            .filter(|((upper, _), pitch)| {
                let more = taller.filter(|(id, _)| id == upper).map_or(0.0, |t| t.1);
                (pitch - want - more).abs() > slack(width)
            })
            .map(|((upper, lower), pitch)| {
                format!("{upper} starts {pitch}px above {lower} ({mode})")
            })
            .collect()
    }

    /// The shortest row of bold letters whose source needs more lines in the
    /// editor than its text needs, with the font of this machine.
    fn source_that_wraps(&self) -> String {
        (1..)
            .map(|words| vec!["**a**"; words].join(" "))
            .find(|source| {
                let case = long_source_in_the_editor(source);
                self.win.blur();
                self.apply(&case);
                let height = |els: &[RenderedElement]| {
                    self.win.text_rect(els, PT_SLOTS[1], case.width).height
                };
                let read = height(&self.win.rows_painted(&[PT_SLOTS[1]], None, case.width));
                height(&self.win.edit(PT_SLOTS[1], case.width)) > read + TOLERANCE
            })
            .expect("a source of any length is tried")
    }

    fn check(&self, case: &PitchCase) -> Result<(), TestCaseError> {
        let width = case.width;
        self.win.blur();
        self.apply(case);
        let ids = Self::ids();
        let read = self.win.frame_until(
            || format!("at {width}px the pitch rows do not all paint the case's text"),
            |els| {
                ids.iter()
                    .all(|id| painted(els, &EntityUri::block(id), "rendered_text").is_some())
                    && PT_SLOTS.iter().enumerate().all(|(i, id)| {
                        let content = case.slots[i].content();
                        content.contains(['[', '*', '`'])
                            || painted(els, &EntityUri::block(id), "rendered_text")
                                .and_then(|t| t.displayed_text.as_ref())
                                .is_none_or(|shown| {
                                    *shown
                                        == holon_api::content_canonical::canonicalize_stored_content(
                                            &content, false,
                                        )
                                })
                    })
            },
        );
        let one_line_h = self.win.text_rect(&read, PT_PLAIN_A, width).height;
        let line_h = self.win.text_rect(&read, PT_TWO_LINES, width).height - one_line_h;
        let mut pairs: Vec<(&str, &str)> = PT_ONE_LINE_PAIRS.to_vec();
        for i in 0..PT_SLOTS.len() - 1 {
            if case.slots[i].one_line() {
                pairs.push((PT_SLOTS[i], PT_SLOTS[i + 1]));
            }
        }
        for (upper, _) in &pairs {
            let h = self.win.text_rect(&read, upper, width).height;
            let empty = *upper == PT_EMPTY
                || PT_SLOTS
                    .iter()
                    .position(|s| s == upper)
                    .is_some_and(|i| matches!(case.slots[i], Slot::Empty));
            if empty {
                proptest::prop_assert!(
                    (h - one_line_h).abs() <= TOLERANCE,
                    "Empty block at {}px: {} is {}px high, a one-line block {}px",
                    width,
                    upper,
                    h,
                    one_line_h
                );
                self.counts.hit("empty");
            } else {
                assert!(
                    (h - one_line_h).abs() <= TOLERANCE,
                    "fixture: at {width}px the one-line row {upper} is {h}px high, a one-line \
                     block {one_line_h}px: its content wraps"
                );
            }
        }
        let mut misses = self.pitch_misses(&read, &pairs, width, "read");
        self.counts
            .hit(if is_phone(width) { "phone" } else { "desktop" });
        self.counts.hit("task");
        if case.slots.iter().any(|s| matches!(s, Slot::Wrapped)) {
            self.counts.hit("wrapped");
        }
        if case.slots.iter().any(|s| matches!(s, Slot::Marked(_))) {
            self.counts.hit("marked");
        }
        if let Some(i) = case.edited {
            let id = PT_SLOTS[i];
            let before = self.win.text_rect(&read, id, width);
            let edit = self.win.edit(id, width);
            let after = self.win.text_rect(&edit, id, width);
            check_same_box(&before, &after, width, id)?;
            if matches!(case.slots[i], Slot::Empty) {
                proptest::prop_assert!(
                    (after.height - one_line_h).abs() <= TOLERANCE,
                    "Empty block at {}px: the editor of {} is {}px high, a one-line block {}px",
                    width,
                    id,
                    after.height,
                    one_line_h
                );
            }
            let more = after.height - before.height;
            if case.slots[i].one_line() {
                // The editor shows the source text: keyword and markup can
                // wrap a row that is one line as text.
                let lines = (more / line_h).round();
                let chars = |els: &[RenderedElement]| {
                    text_box(els, &EntityUri::block(id))
                        .and_then(|t| t.displayed_text.as_ref())
                        .map_or(0, |text| text.chars().count())
                };
                proptest::prop_assert!(
                    (more - lines * line_h).abs() <= TOLERANCE
                        && (lines == 0.0 || (lines > 0.0 && chars(&edit) > chars(&read))),
                    "Editor height at {}px: {} is {}px high as text ({} characters) and {}px \
                     in the editor ({} characters), a line is {}px",
                    width,
                    id,
                    before.height,
                    chars(&read),
                    after.height,
                    chars(&edit),
                    line_h
                );
                self.counts.hit(if lines == 0.0 {
                    "edited on one line"
                } else {
                    "edited on more lines"
                });
            }
            misses.extend(self.pitch_misses_around(
                &edit,
                &pairs,
                width,
                &format!("editing {id}"),
                Some((id, more)),
            ));
        }
        assert_pitch(misses, width)
    }

    /// The window goes over the breakpoint while it is open, with and without
    /// an edit.
    fn resize_over_the_limit(&self) -> Result<(), TestCaseError> {
        let pair = [(PT_PLAIN_A, PT_PLAIN_B)];
        let mut misses = Vec::new();
        // A desktop window whose outline list is as wide as the one of a phone
        // window: a list keeps its row heights while its own width stays.
        let list_width = |width: f32| {
            self.win.resize(width, WRAP_WINDOW_H);
            let els = self
                .win
                .rows_painted(&[PT_PLAIN_A, PT_PLAIN_B], None, width);
            tree_row(&els, text_box(&els, &EntityUri::block(PT_PLAIN_A)).unwrap()).width
        };
        self.win.blur();
        let phone = list_width(599.0);
        let same_list = 1200.0 - list_width(1200.0) + phone;
        proptest::prop_assert!(
            same_list > PHONE_WIDTH_BREAKPOINT_PX
                && (list_width(same_list) - phone).abs() < UNCHANGED,
            "fixture: the list of a {}px window is not as wide as the {}px of a phone's",
            same_list,
            phone
        );
        for (from, to) in [
            (599.0, 600.0),
            (600.0, 599.0),
            (599.0, same_list),
            (same_list, 599.0),
            (1200.0, 360.0),
            (360.0, 1512.0),
        ] {
            self.win.blur();
            self.win.resize(from, WRAP_WINDOW_H);
            self.win.rows_painted(&[PT_PLAIN_A, PT_PLAIN_B], None, from);
            self.win.resize(to, WRAP_WINDOW_H);
            let read = self.win.rows_painted(&[PT_PLAIN_A, PT_PLAIN_B], None, to);
            misses.extend(self.pitch_misses(
                &read,
                &pair,
                to,
                &format!("at {to}px resized from {from}px"),
            ));
            self.counts.hit("resize over the limit");

            self.win.blur();
            self.win.resize(from, WRAP_WINDOW_H);
            self.win.rows_painted(&[PT_PLAIN_A, PT_PLAIN_B], None, from);
            self.win.edit(PT_PLAIN_A, from);
            self.win.resize(to, WRAP_WINDOW_H);
            let edit = self
                .win
                .rows_painted(&[PT_PLAIN_A, PT_PLAIN_B], Some(PT_PLAIN_A), to);
            let editor = self.win.text_rect(&edit, PT_PLAIN_A, to);
            misses.extend(self.pitch_misses(
                &edit,
                &pair,
                to,
                &format!("at {to}px editing {PT_PLAIN_A}, resized from {from}px"),
            ));
            self.win.blur();
            let read = self.win.rows_painted(&[PT_PLAIN_A, PT_PLAIN_B], None, to);
            let text = self.win.text_rect(&read, PT_PLAIN_A, to);
            check_same_box(
                &text,
                &editor,
                to,
                &format!("{PT_PLAIN_A} edited while resized from {from}px"),
            )?;
            self.counts.hit("resize during an edit");
        }
        proptest::prop_assert!(
            misses.is_empty(),
            "Pitch after a resize over the breakpoint: {:?}",
            misses
        );
        Ok(())
    }
}

fn assert_pitch(misses: Vec<String>, width: f32) -> Result<(), TestCaseError> {
    proptest::prop_assert!(
        misses.is_empty(),
        "Pitch at {}px: the pitch for this width is {}px, but {:?}",
        width,
        expected_pitch(width),
        misses
    );
    Ok(())
}

/// The editor box has the x, y and width of the text box.
fn check_same_box(
    read: &holon_frontend::geometry::Rect,
    edit: &holon_frontend::geometry::Rect,
    width: f32,
    what: &str,
) -> Result<(), TestCaseError> {
    proptest::prop_assert!(
        (read.x - edit.x).abs() <= TOLERANCE
            && (read.y - edit.y).abs() <= TOLERANCE
            && (read.width - edit.width).abs() <= TOLERANCE,
        "Editor box at {}px on {}: text box {} but editor box {}",
        width,
        what,
        fmt_rect(read),
        fmt_rect(edit)
    );
    Ok(())
}

fn fmt_rect(r: &holon_frontend::geometry::Rect) -> String {
    format!("({}, {}, {}x{})", r.x, r.y, r.width, r.height)
}

/// Boot one window on the pitch page and hand it to `run`.
fn with_pitch_page(title: &'static str, extra_slots: bool, run: impl FnOnce(Win<'_>)) {
    use holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_ID;
    let Booted {
        mut app,
        runtime,
        env,
        rebind,
        window,
        bounds,
    } = boot(title);
    graft_pitch_page(&runtime, &env);
    if extra_slots {
        for id in PT_SLOTS {
            runtime
                .block_on(env.create_block(id, GRAFT_PAGE_ID, id))
                .unwrap_or_else(|e| panic!("graft {id}: {e:#}"));
        }
        for id in [PT_SLOTS[1], PT_SLOTS[3]] {
            set_block_field(&runtime, &env, id, "task_state", "TODO");
        }
        runtime.block_on(env.settle());
    }
    run(Win {
        app: std::cell::RefCell::new(&mut app),
        window,
        bounds: &bounds,
        runtime: &runtime,
        env: &env,
    });
    Booted {
        app,
        runtime,
        env,
        rebind,
        window,
        bounds,
    }
    .shutdown();
}

/// Two adjacent one-line blocks start 32px apart below the breakpoint and
/// 42px apart from it on, as text and while one edits; an empty block is as
/// high as a one-line block.
#[test]
fn one_line_rows_take_the_pitch_of_the_width() {
    with_pitch_page("Holon-Row-Pitch", true, |win| {
        let pitch = Pitch::new(
            win,
            &[
                "phone",
                "desktop",
                "edited on one line",
                "edited on more lines",
                "empty",
                "wrapped",
                "marked",
                "task",
            ],
        );
        let wraps = pitch.source_that_wraps();
        run_part(
            "pitch",
            fixed_pitch_cases()
                .into_iter()
                .chain([MARKED[2], MARKED[0], &wraps].map(long_source_in_the_editor))
                .collect(),
            pitch_case(),
            CASES,
            &pitch.counts,
            |case| pitch.check(case),
        );
    });
}

/// An open window that goes over the breakpoint in both directions
/// has the pitch of its new width, as text and during an edit, and the
/// editor follows the new width.
#[test]
fn an_open_window_takes_the_pitch_of_its_new_width() {
    with_pitch_page("Holon-Row-Pitch-Resize", false, |win| {
        let pitch = Pitch::new(win, &["resize over the limit", "resize during an edit"]);
        let reds = pitch.resize_over_the_limit();
        pitch.counts.assert_each("resize");
        reds.unwrap_or_else(|e| panic!("resize: {e}"));
    });
}

/// Rows whose bullet (and task circle) must sit on the first text line, with
/// the situation each one counts.
const MARK_ROWS: [(&str, &str); 7] = [
    (PT_PLAIN_A, "one line"),
    (PT_TASK_A, "task"),
    (PT_EMPTY, "empty"),
    (PT_TWO_LINES, "wrapped"),
    (PT_MARKED, "marked"),
    (PT_CONFLICT, "conflict copy"),
    (PT_QUERY, "titled query block"),
];
/// The rows of [`MARK_ROWS`] a click puts in edit mode: a focused titled
/// query block keeps its titled variant, so it has no edit mode.
const EDITABLE_MARK_ROWS: usize = MARK_ROWS.len() - 1;

/// The vertical middle of the tracked marker `el_id` drawn in the tree row of
/// `text`.
fn marker_middle(
    win: &Win<'_>,
    els: &[RenderedElement],
    el_id: &str,
    text: &RenderedElement,
) -> Option<f32> {
    let row = tree_row(els, text);
    els.iter()
        .find(|e| e.el_id == el_id && ancestors(els, e).iter().any(|a| a.el_id == row.el_id))
        .map(|e| win.layout(e))
        .map(|r| r.y + r.height / 2.0)
}

/// On one frame the bullet of each row of [`MARK_ROWS`], the circle of
/// each task row and the bullet of the creation row sit on the middle of
/// their first text line.
fn check_marks(
    win: &Win<'_>,
    els: &[RenderedElement],
    one_line_h: f32,
    width: f32,
    mode: &str,
    counts: &Counts,
) -> Result<(), TestCaseError> {
    for (id, situation) in MARK_ROWS {
        let line_middle = win.text_rect(els, id, width).y + one_line_h / 2.0;
        let mut markers = vec![("bullet", holon_frontend::block_bullet_id_for(id))];
        if [PT_TASK_A, PT_CONFLICT, PT_QUERY].contains(&id) {
            markers.push(("task circle", holon_frontend::block_task_toggle_id_for(id)));
        }
        for (marker, el_id) in markers {
            let text = text_box(els, &EntityUri::block(id)).expect("the row paints its text");
            let middle = marker_middle(win, els, &el_id, text)
                .unwrap_or_else(|| panic!("vacuity: at {width}px ({mode}) {el_id} is not painted"));
            proptest::prop_assert!(
                (middle - line_middle).abs() <= TOLERANCE,
                "Marker at {}px ({}): the {} of {} ({}) has its middle at {}, the first text line at {}",
                width,
                mode,
                marker,
                id,
                situation,
                middle,
                line_middle
            );
        }
        counts.hit(situation);
    }
    let slot_uri = EntityUri::block(&format!(
        "__virtual:{}",
        holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_ID
    ));
    if let Some(slot) = els
        .iter()
        .find(|e| e.widget_type == "selectable" && e.entity_id.as_ref() == Some(&slot_uri))
    {
        let text = els
            .iter()
            .find(|e| {
                e.widget_type == "text" && ancestors(els, e).iter().any(|a| a.el_id == slot.el_id)
            })
            .unwrap_or_else(|| panic!("at {width}px the creation row paints no text"));
        let line_middle = win.layout(text).y + one_line_h / 2.0;
        let el_id = SLOT_BULLET.to_string()
            + holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_ID;
        let middle = marker_middle(win, els, &el_id, text)
            .unwrap_or_else(|| panic!("vacuity: at {width}px {el_id} is not painted"));
        proptest::prop_assert!(
            (middle - line_middle).abs() <= TOLERANCE,
            "Marker at {}px ({}): the creation row's bullet has its middle at {}, its text line at {}",
            width,
            mode,
            middle,
            line_middle
        );
        counts.hit("creation row");
    }
    counts.hit(if is_phone(width) { "phone" } else { "desktop" });
    Ok(())
}

/// The editor box and the markers at one width, read mode and then while
/// `edited` edits.
fn check_alignment(
    win: &Win<'_>,
    width: f32,
    edited: Option<usize>,
    counts: &Counts,
) -> Result<(), TestCaseError> {
    let ids: Vec<&str> = MARK_ROWS.iter().map(|(id, _)| *id).collect();
    win.blur();
    win.resize(width, WRAP_WINDOW_H);
    let read = win.rows_painted(&ids, None, width);
    let one_line_h = win.text_rect(&read, PT_PLAIN_A, width).height;
    check_marks(win, &read, one_line_h, width, "read", counts)?;
    if let Some(i) = edited {
        let id = MARK_ROWS[i].0;
        let before = win.text_rect(&read, id, width);
        let edit = win.edit(id, width);
        check_same_box(&before, &win.text_rect(&edit, id, width), width, id)?;
        check_marks(
            win,
            &edit,
            one_line_h,
            width,
            &format!("editing {id}"),
            counts,
        )?;
        counts.hit("edited");
    }
    Ok(())
}

/// The editor box has the x, y and width of the text box, and the bullet and
/// the task circle sit on the middle of the first text line, for each kind of
/// row, at each width.
#[test]
fn row_markers_sit_on_the_first_text_line() {
    with_pitch_page("Holon-Row-Markers", false, |win| {
        let mut situations: Vec<&'static str> = MARK_ROWS.iter().map(|(_, s)| *s).collect();
        situations.extend(["creation row", "phone", "desktop", "edited"]);
        let counts = Counts::new(&situations);
        run_part(
            "markers",
            PITCH_WIDTHS
                .into_iter()
                .flat_map(|w| {
                    std::iter::once(None)
                        .chain((0..EDITABLE_MARK_ROWS).map(Some))
                        .map(move |e| (w, e))
                })
                .collect(),
            (outline_width(), proptest::option::of(0..EDITABLE_MARK_ROWS)),
            CASES,
            &counts,
            |(width, edited)| check_alignment(&win, *width, *edited, &counts),
        );
    });
}

/// (row, its height with one line of text, the height of a line), measured on
/// the base.
const TITLE_ROW_H: (&str, f32, f32) = ("title row", 32.0, 20.0);
const IMAGE_BLOCK_H: (&str, f32, f32) = ("image block", 34.0, 26.0);
const CODE_BLOCK_H: f32 = 32.0;

/// The tree row `el` is drawn in.
fn tree_row<'a>(els: &'a [RenderedElement], el: &RenderedElement) -> &'a RenderedElement {
    ancestors(els, el)
        .into_iter()
        .find(|a| a.widget_type == "tree_item")
        .unwrap_or_else(|| panic!("{} is not drawn in a tree row", el.el_id))
}

/// The page title row, an image block and a code block on the pitch
/// page are as high as on the base, at each fixed width.
#[test]
fn rows_without_a_bullet_keep_their_base_height() {
    with_pitch_page("Holon-Row-Pitch-Others", false, |win| {
        let title_id = format!(
            "text-block:{}-content",
            holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_ID
        );
        let mut reds = Vec::new();
        for width in PITCH_WIDTHS {
            win.blur();
            win.resize(width, WRAP_WINDOW_H);
            let els = win.rows_painted(&[PT_PLAIN_A, PT_PARK], None, width);
            let only = |what: &str, pred: &dyn Fn(&RenderedElement) -> bool| {
                let hits: Vec<&RenderedElement> = els.iter().filter(|e| pred(e)).collect();
                assert_eq!(
                    hits.len(),
                    1,
                    "vacuity: at {width}px the {what} paints {} boxes",
                    hits.len()
                );
                hits[0]
            };
            let title_text = only("title", &|e: &RenderedElement| e.el_id == title_id);
            let label = only("image block", &|e: &RenderedElement| {
                e.widget_type == "image"
            });
            let park = only("park row", &|e: &RenderedElement| {
                e.entity_id == Some(EntityUri::block(PT_PARK)) && e.widget_type == "rendered_text"
            });
            let image = tree_row(&els, label);
            // `graft_pitch_page` puts only the code block between the image
            // block and the park row, and its row carries no entity id.
            let (image_box, park_box) = (win.layout(image), win.layout(tree_row(&els, park)));
            let between: Vec<&RenderedElement> = els
                .iter()
                .filter(|e| {
                    e.widget_type == "tree_item"
                        && e.parent_id == image.parent_id
                        && win.layout(e).y >= image_box.y + image_box.height
                        && win.layout(e).y < park_box.y
                })
                .collect();
            assert_eq!(
                between.len(),
                1,
                "vacuity: at {width}px {} tree rows lie between the image block and the park row",
                between.len()
            );
            let code = between[0];
            let inside: Vec<String> = els
                .iter()
                .filter(|e| ancestors(&els, e).iter().any(|a| a.el_id == code.el_id))
                .map(|e| format!("{}:{:?}", e.widget_type, e.displayed_text))
                .collect();
            let title = win.layout(tree_row(&els, title_text)).height;
            let code = win.layout(code).height;
            let with_lines = |(what, one_line, line): (&'static str, f32, f32), text| {
                let lines = ((win.layout(text).height + UNCHANGED) / line).floor();
                (what, one_line + (lines - 1.0) * line, lines)
            };
            let (title_row, title_h, title_lines) = with_lines(TITLE_ROW_H, title_text);
            let (image_row, image_h, image_lines) = with_lines(IMAGE_BLOCK_H, label);
            eprintln!(
                "[r6] width={width} title={title} ({title_lines} lines) image={} ({image_lines} \
                 lines) code={code} code_row={inside:?}",
                image_box.height
            );
            for (what, got, base) in [
                (title_row, title, title_h),
                (image_row, image_box.height, image_h),
                ("code block", code, CODE_BLOCK_H),
            ] {
                if (got - base).abs() > UNCHANGED {
                    reds.push(format!(
                        "Height at {width}px: the {what} is {got}px high, on the base {base}px"
                    ));
                }
            }
        }
        assert!(reds.is_empty(), "{reds:#?}");
    });
}

/// Three titled query blocks whose render is a tree with `gap: 2`, `gap: 0`
/// and no gap, over three data rows each.
const GAP_TEMPLATES: [(&str, Option<u32>); 3] = [("g2", Some(2)), ("g0", Some(0)), ("gd", None)];
const GAP_ROWS: usize = 3;

fn graft_gap_page(runtime: &tokio::runtime::Runtime, env: &TestEnvironment) {
    use holon_api::QueryLanguage;
    use holon_api::SourceLanguage;
    use holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_ID;
    runtime
        .block_on(graft_displayed_text_tree(env))
        .expect("graft the main-panel tree");
    let source = |id: &str, parent: &str, language: SourceLanguage, content: &str| {
        runtime
            .block_on(env.create_source_block(id, parent, language, content))
            .unwrap_or_else(|e| panic!("graft source {id} under {parent}: {e:#}"));
    };
    for (tag, gap) in GAP_TEMPLATES {
        let data = format!("gap-{tag}-data");
        runtime
            .block_on(env.create_block(&data, GRAFT_PAGE_ID, &format!("Gap data {tag}")))
            .unwrap_or_else(|e| panic!("graft {data}: {e:#}"));
        for i in 1..=GAP_ROWS {
            source(
                &format!("gap-{tag}-row-{i}"),
                &data,
                SourceLanguage::Other("qdata".to_string()),
                &format!("Gap {tag} row {i}"),
            );
        }
        let head = format!("gap-{tag}");
        runtime
            .block_on(env.create_block(&head, GRAFT_PAGE_ID, &format!("Gap head {tag}")))
            .unwrap_or_else(|e| panic!("graft {head}: {e:#}"));
        source(
            &format!("{head}::src::0"),
            &head,
            SourceLanguage::Query(QueryLanguage::HolonSql),
            &format!(
                "SELECT id, content, parent_id FROM block_raw WHERE parent_id = 'block:{data}' \
                 ORDER BY content"
            ),
        );
        let gap_arg = gap.map_or(String::new(), |g| format!("gap: {g}, "));
        source(
            &format!("{head}::render::0"),
            &head,
            SourceLanguage::Render,
            &format!(
                r#"tree(#{{{gap_arg}parent_id: col("parent_id"), sortkey: col("content"), item_template: rendered_text(col("content"))}})"#
            ),
        );
    }
    runtime.block_on(env.settle());
}

/// The space between the tree rows of the template `tag`, top to bottom.
fn tree_gaps(win: &Win<'_>, els: &[RenderedElement], tag: &str) -> Vec<f32> {
    let prefix = format!("block:gap-{tag}-row-");
    let mut rows: Vec<holon_frontend::geometry::Rect> = els
        .iter()
        .filter(|e| {
            e.widget_type == "rendered_text"
                && e.entity_id
                    .as_ref()
                    .is_some_and(|u| u.as_str().starts_with(&prefix))
        })
        .map(|e| win.layout(tree_row(els, e)))
        .collect();
    rows.sort_by(|a, b| a.y.total_cmp(&b.y));
    rows.windows(2)
        .map(|p| p[1].y - (p[0].y + p[0].height))
        .collect()
}

fn check_gaps(win: &Win<'_>, width: f32, counts: &Counts) -> Result<(), TestCaseError> {
    use holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_ID;
    win.resize(width, WRAP_WINDOW_H);
    let row_painted = |tag: &str| {
        let prefix = format!("block:gap-{tag}-row-");
        move |els: &[RenderedElement]| {
            els.iter()
                .filter(|e| {
                    e.widget_type == "rendered_text"
                        && e.entity_id
                            .as_ref()
                            .is_some_and(|u| u.as_str().starts_with(&prefix))
                })
                .count()
                == GAP_ROWS
        }
    };
    let mut misses = Vec::new();
    for (path, panel) in [
        ("nested in the page", false),
        ("the panel's own list", true),
    ] {
        for (tag, gap) in GAP_TEMPLATES {
            if panel {
                focus_main(
                    win.runtime,
                    win.env,
                    &EntityUri::block(&format!("gap-{tag}")),
                );
            } else {
                focus_main(win.runtime, win.env, &EntityUri::block(GRAFT_PAGE_ID));
            }
            win.settle();
            let painted_rows = row_painted(tag);
            let els = win.frame_until(
                || format!("at {width}px ({path}) the rows of gap-{tag} do not all paint"),
                |els| painted_rows(els),
            );
            let want = gap.map_or(if is_phone(width) { 0.0 } else { 2.0 }, |g| g as f32);
            let gaps = tree_gaps(win, &els, tag);
            eprintln!("[gap] width={width} path={path} template={tag} gaps={gaps:?} want={want}");
            assert_eq!(gaps.len(), GAP_ROWS - 1, "vacuity: the rows of {tag}");
            if gaps.iter().any(|g| (g - want).abs() > TOLERANCE) {
                misses.push(format!(
                    "{path}: the tree with {} draws its rows {gaps:?} apart, want {want}",
                    gap.map_or("no gap:".to_string(), |g| format!("gap: {g}"))
                ));
            }
            counts.hit(match (panel, gap) {
                (false, Some(_)) => "nested, authored gap",
                (false, None) => "nested, default gap",
                (true, Some(_)) => "panel, authored gap",
                (true, None) => "panel, default gap",
            });
        }
    }
    counts.hit(if is_phone(width) { "phone" } else { "desktop" });
    proptest::prop_assert!(misses.is_empty(), "Gap at {}px: {:?}", width, misses);
    Ok(())
}

/// Gap: a tree with `gap: 2` or `gap: 0` keeps its number on both sides of
/// the breakpoint; a tree without `gap:` draws 0 below it and 2 from it on.
/// Both window paths: a tree nested in a page row and the main panel's own
/// list.
#[test]
fn tree_gap_follows_the_width_unless_authored() {
    let Booted {
        mut app,
        runtime,
        env,
        rebind,
        window,
        bounds,
    } = boot("Holon-Tree-Gap");
    graft_gap_page(&runtime, &env);
    {
        let win = Win {
            app: std::cell::RefCell::new(&mut app),
            window,
            bounds: &bounds,
            runtime: &runtime,
            env: &env,
        };
        let counts = Counts::new(&[
            "nested, authored gap",
            "nested, default gap",
            "panel, authored gap",
            "panel, default gap",
            "phone",
            "desktop",
        ]);
        run_part(
            "gap",
            PITCH_WIDTHS.to_vec(),
            outline_width(),
            6,
            &counts,
            |width| check_gaps(&win, *width, &counts),
        );
    }
    Booted {
        app,
        runtime,
        env,
        rebind,
        window,
        bounds,
    }
    .shutdown();
}

/// Adjacent rows of the pitch page a tap is aimed at.
const TAP_PAIRS: [(&str, &str); 2] = [(PT_PLAIN_B, PT_TASK_A), (PT_TASK_A, PT_TASK_B)];

/// Points 2px inside the lower edge of the upper row, 2px inside the upper
/// edge of the lower row, and the middle of the strip between them. Chained
/// pairs reach both edges of the middle row.
const TAP_POINTS: [&str; 3] = ["upper bottom", "strip", "lower top"];

/// Each point is tapped from "nothing edited" and then again from "a row
/// edits" (the one the first tap focused).
fn check_taps(win: &Win<'_>, width: f32, counts: &Counts) -> Result<(), TestCaseError> {
    win.set_left_sidebar_open(false);
    win.resize(width, WRAP_WINDOW_H);
    let mut wide_strips = Vec::new();
    for (upper, lower) in TAP_PAIRS {
        for point in TAP_POINTS {
            win.blur();
            let els = win.rows_painted(&[upper, lower], None, width);
            let (u, l) = (
                win.text_rect(&els, upper, width),
                win.text_rect(&els, lower, width),
            );
            let strip = l.y - (u.y + u.height);
            if is_phone(width) && strip > PHONE_STRIP_MAX + TOLERANCE {
                wide_strips.push(format!("{upper}/{lower}: {strip}px"));
            }
            let (y, want): (f32, Vec<&str>) = match point {
                "upper bottom" => (u.y + u.height - 2.0, vec![upper]),
                "lower top" => (l.y + 2.0, vec![lower]),
                _ => (u.y + u.height + strip / 2.0, vec![]),
            };
            for start in ["nothing edited", "a row edited"] {
                let before = win.focused();
                assert_eq!(
                    before.is_some(),
                    start == "a row edited",
                    "the start state {start} does not hold: focused {before:?}"
                );
                // Right of both rows' task circles: a tap there toggles the
                // task.
                win.click(u.x.max(l.x) + TEXT_PAD + 4.0, y);
                let focused = win.focused();
                // A tap on the strip may end the edit; it opens no row.
                let ok = want.iter().any(|id| focused == Some(EntityUri::block(id)))
                    || (point == "strip" && (focused.is_none() || focused == before));
                proptest::prop_assert!(
                    ok,
                    "Tap at {}px on {} of {}/{} (y {}, {}) focused {:?}, want {:?} (strip: no new row)",
                    width,
                    point,
                    upper,
                    lower,
                    y,
                    start,
                    focused,
                    want
                );
                counts.hit(if start == "nothing edited" {
                    "tap, nothing edited"
                } else {
                    "tap, a row edited"
                });
                if focused.is_none() {
                    win.edit(PT_PARK, width);
                }
            }
        }
    }
    counts.hit(if is_phone(width) { "phone" } else { "desktop" });
    proptest::prop_assert!(
        wide_strips.is_empty(),
        "Tap strip at {}px: the free strip between two rows is at most {}px, but {:?}",
        width,
        PHONE_STRIP_MAX,
        wide_strips
    );
    Ok(())
}
/// The same taps on two neighbouring page rows of the left sidebar: a tap
/// opens the page of its row. Before each tap Main shows a block that is
/// neither of the two pages, so the root after it names the tapped row.
fn check_page_row_taps(win: &Win<'_>, width: f32, counts: &Counts) -> Result<(), TestCaseError> {
    let sidebar = EntityUri::parse(LEFT_SIDEBAR).expect("sidebar uri");
    let away = EntityUri::block(PT_PARK);
    let page_rows = |els: &[RenderedElement]| -> Vec<(EntityUri, holon_frontend::geometry::Rect)> {
        let mut rows: Vec<(EntityUri, holon_frontend::geometry::Rect)> = els
            .iter()
            .filter(|e| {
                e.widget_type == "selectable"
                    && e.el_id.starts_with("selectable-block:")
                    && ancestors(els, e)
                        .iter()
                        .any(|a| a.entity_id.as_ref() == Some(&sidebar))
            })
            .map(|e| {
                (
                    e.entity_id.clone().expect("a page row names its page"),
                    win.layout(e),
                )
            })
            .collect();
        rows.sort_by(|a, b| a.1.y.total_cmp(&b.1.y));
        rows
    };
    win.blur();
    win.set_left_sidebar_open(true);
    let rows = page_rows(&win.elements());
    proptest::prop_assert!(
        rows.len() >= 2,
        "vacuity: at {}px the sidebar shows {} page rows",
        width,
        rows.len()
    );
    let pitch = rows[1].1.y - rows[0].1.y;
    let want_pitch = if is_phone(width) {
        PHONE_PAGE_ROW_PITCH
    } else {
        DESKTOP_PAGE_ROW_PITCH
    };
    // The first two rows: each tap reopens the sidebar and moves Main away.
    for pair in rows.windows(2).take(1) {
        let ((upper, _), (lower, _)) = (&pair[0], &pair[1]);
        for point in TAP_POINTS {
            focus_main(win.runtime, win.env, &away);
            win.blur();
            win.set_left_sidebar_open(true);
            let now = page_rows(&win.elements());
            let rect = |uri: &EntityUri| {
                now.iter()
                    .find(|(u, _)| u == uri)
                    .map(|(_, r)| *r)
                    .unwrap_or_else(|| panic!("at {width}px the sidebar row of {uri} went away"))
            };
            let (u, l) = (rect(upper), rect(lower));
            let strip = l.y - (u.y + u.height);
            let (y, want): (f32, &EntityUri) = match point {
                "upper bottom" => (u.y + u.height - 2.0, upper),
                "lower top" => (l.y + 2.0, lower),
                _ => (u.y + u.height + strip / 2.0, &away),
            };
            let x = u.x.max(l.x) + 4.0;
            win.click(x, y);
            let root = win.main_root();
            eprintln!(
                "[tap-side] width={width} point={point} upper={upper} lower={lower} strip={strip} root={root}"
            );
            proptest::prop_assert!(
                *want == root,
                "Tap on page rows at {}px on {} of {}/{} (x {}, y {}) opened {}, want {}",
                width,
                point,
                upper,
                lower,
                x,
                y,
                root,
                want
            );
            counts.hit("tap on page rows");
        }
    }
    win.set_left_sidebar_open(false);
    focus_main(
        win.runtime,
        win.env,
        &EntityUri::block(holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_ID),
    );
    win.settle();
    proptest::prop_assert!(
        (pitch - want_pitch).abs() <= slack(width),
        "Page row pitch at {}px: two page rows start {}px apart, want {}px",
        width,
        pitch,
        want_pitch
    );
    Ok(())
}

/// Tap: a tap within a row reaches this row and never its neighbour; on a
/// phone the free strip between two rows is at most 4px.
#[test]
fn a_tap_reaches_the_row_it_lands_in() {
    with_pitch_page("Holon-Row-Tap", false, |win| {
        let counts = Counts::new(&[
            "tap, nothing edited",
            "tap, a row edited",
            "phone",
            "desktop",
        ]);
        run_part(
            "tap",
            PITCH_WIDTHS.to_vec(),
            outline_width(),
            3,
            &counts,
            |width| check_taps(&win, *width, &counts),
        );
    });
}

/// Tap: the same points on two neighbouring page rows of the left sidebar
/// open the page of the row they land in, and the strip between them opens
/// none. The rows start 32px apart on a phone and 34px on the desktop.
#[test]
fn a_tap_on_a_page_row_opens_that_page() {
    with_pitch_page("Holon-Page-Row-Tap", false, |win| {
        let counts = Counts::new(&["tap on page rows", "phone", "desktop"]);
        run_part(
            "page row tap",
            PITCH_WIDTHS.to_vec(),
            outline_width(),
            3,
            &counts,
            |width| {
                win.resize(*width, WRAP_WINDOW_H);
                check_page_row_taps(&win, *width, &counts)?;
                counts.hit(if is_phone(*width) { "phone" } else { "desktop" });
                Ok(())
            },
        );
    });
}

/// The click of [`Win::edit`] opens the editor of the row that ends with a
/// link, also at the widths where the link reaches the right edge of the row.
#[test]
fn the_edit_click_never_lands_on_the_link_of_the_marked_row() {
    use holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_ID;
    with_pitch_page("Holon-Marked-Click", false, |win| {
        let page = EntityUri::block(GRAFT_PAGE_ID);
        let marked = EntityUri::block(PT_MARKED);
        let counts = Counts::new(&["marked click"]);
        run_part(
            "marked click",
            std::iter::once(356.86237)
                .chain((300..=400).step_by(4).map(|w| w as f32))
                .collect(),
            300.0f32..400.0,
            16,
            &counts,
            |width: &f32| {
                focus_main(win.runtime, win.env, &page);
                win.blur();
                win.resize(*width, WRAP_WINDOW_H);
                win.rows_painted(&[PT_MARKED], None, *width);
                win.edit(PT_MARKED, *width);
                let (focused, root) = (win.focused(), win.main_root());
                counts.hit("marked click");
                eprintln!("[marked] width={width} focused={focused:?} root={root}");
                proptest::prop_assert!(
                    focused == Some(marked.clone()) && root == page,
                    "Edit click at {}px on the marked row focused {:?}, Main shows {}",
                    width,
                    focused,
                    root
                );
                Ok(())
            },
        );
    });
}

/// The node the real shadow builder emits for `dsl`, bound to one block row.
fn fixture_node(
    dsl: &str,
    content: &str,
) -> Arc<holon_frontend::reactive_view_model::ReactiveViewModel> {
    use holon_frontend::reactive::BuilderServices;
    holon_frontend::shadow_builders::register_render_dsl_widget_names();
    let mut row = holon_api::widget_spec::DataRow::new();
    row.insert(
        "id".to_string(),
        Value::String("block:q3-block".to_string()),
    );
    row.insert("content".to_string(), Value::String(content.to_string()));
    let ctx = holon_frontend::RenderContext::for_row_mutable(
        futures_signals::signal::Mutable::new(Arc::new(row)).read_only(),
    );
    let expr = holon_api::render_dsl::parse_render_dsl(dsl).expect("dsl parses");
    Arc::new(holon_frontend::StubBuilderServices::new().interpret(&expr, &ctx))
}

/// The one `rendered_text` box of a fixture and its tracked parent.
fn fixture_text(
    cx: &mut gpui::TestAppContext,
    dsl: &str,
    content: &str,
    width: f32,
) -> (
    holon_frontend::geometry::ElementInfo,
    holon_frontend::geometry::ElementInfo,
) {
    let snap = crate::support::render_reactive_fixture_quiescent_sized(
        cx,
        fixture_node(dsl, content),
        gpui::size(gpui::px(width), gpui::px(WRAP_WINDOW_H)),
    );
    // The shadow tracker `rendered_text#N` wraps the widget's own tracked box;
    // the outer one is the parent's flex item.
    let texts: Vec<_> = snap
        .of_type("rendered_text")
        .filter(|t| {
            let parent = t
                .parent_id
                .as_deref()
                .expect("a fixture text box has a parent");
            snap.entries
                .iter()
                .any(|(id, i)| id.as_str() == parent && i.widget_type.as_ref() != "rendered_text")
        })
        .collect();
    assert_eq!(
        texts.len(),
        1,
        "{dsl} at {width}px paints {} rendered_text boxes: {:?}",
        texts.len(),
        snap.entries
            .iter()
            .map(|(id, i)| (id, &i.widget_type, &i.parent_id, i.x, i.width))
            .collect::<Vec<_>>()
    );
    let text = texts[0].clone();
    let parent_id = text
        .parent_id
        .clone()
        .expect("the text box has a tracked parent");
    let parent = snap
        .entries
        .iter()
        .find(|(id, _)| id.as_str() == parent_id.as_ref())
        .unwrap_or_else(|| panic!("{dsl}: parent {parent_id} not painted"))
        .1
        .clone();
    (text, parent)
}

/// In a content-only `column` parent the text box keeps the column's width,
/// and it is as tall as the same text alone in a `row` (no vertical growth).
#[gpui::test]
fn block_text_in_a_column_keeps_its_width(cx: &mut gpui::TestAppContext) {
    use holon_integration_tests::pbt::generators::long_block_content_strategy;
    const COLUMN: &str = "column(rendered_text(col(\"content\")))";
    const ROW: &str = "row(rendered_text(col(\"content\")))";
    let cx = std::cell::RefCell::new(cx);
    let (short, _) = fixture_text(&mut cx.borrow_mut(), COLUMN, PARK_CONTENT, 360.0);
    let wrapped = std::cell::Cell::new(0u32);
    let check = |(width, content): (f32, String)| -> Result<(), TestCaseError> {
        let (in_column, column) = fixture_text(&mut cx.borrow_mut(), COLUMN, &content, width);
        let (in_row, _) = fixture_text(&mut cx.borrow_mut(), ROW, &content, width);
        eprintln!(
            "[q3] width={width} chars={} column_w={} col_text_w={} col_text_h={} row_text_w={} \
             row_text_h={}",
            content.len(),
            column.width,
            in_column.width,
            in_column.height,
            in_row.width,
            in_row.height
        );
        // The laid-out widths: the clipped rect would hide a text box wider
        // than its column.
        let (text_w, column_w) = (in_column.clip.layout.width, column.clip.layout.width);
        proptest::prop_assert!(
            (text_w - column_w).abs() <= TOLERANCE,
            "Column text at {width}px: the text box is laid out {text_w}px wide in a {column_w}px column"
        );
        proptest::prop_assert!(
            (in_column.height - in_row.height).abs() <= TOLERANCE,
            "Column text at {width}px: the text box is {}px tall in a column but {}px in a row",
            in_column.height,
            in_row.height
        );
        if in_column.height > short.height + TOLERANCE {
            wrapped.set(wrapped.get() + 1);
        }
        Ok(())
    };
    for width in [360.0, 1200.0] {
        check((width, CARD_LEFT_SPACE.to_string()))
            .unwrap_or_else(|e| panic!("static example at {width}px: {e}"));
    }
    let mut runner = TestRunner::new(Config {
        cases: CASES,
        failure_persistence: None,
        ..Config::default()
    });
    if let Err(e) = runner.run(&(outline_width(), long_block_content_strategy()), |v| {
        check(v)
    }) {
        panic!("{e}");
    }
    assert!(
        wrapped.get() > 0,
        "vacuity: no fixture text wrapped, so the column check never judged a multi-line box"
    );
}
