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

struct Wrap<'a> {
    app: std::cell::RefCell<&'a mut HeadlessAppContext>,
    window: gpui::AnyWindowHandle,
    bounds: &'a BoundsRegistry,
    runtime: &'a tokio::runtime::Runtime,
    env: &'a TestEnvironment,
    sink: &'a FrameSink,
    tree: &'a WrapTree,
    /// What each slot holds now, so a case writes only what changed.
    current: std::cell::RefCell<[String; 4]>,
    keyword: std::cell::RefCell<String>,
    /// The park block's read-mode height: one line.
    one_line_h: std::cell::Cell<Option<f32>>,
    wrapped_cases: std::cell::Cell<u32>,
}

impl Wrap<'_> {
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

    /// Click the park block, then wait until `slot` paints read mode.
    fn leave_edit(&self, slot: &EntityUri, width: f32) {
        let park_uri = EntityUri::block(self.tree.park);
        let park = text_box(&self.reveal(&park_uri, width), &park_uri)
            .expect("park painted")
            .clone();
        self.click(park.x + 4.0, park.y + 4.0);
        self.reveal(slot, width);
        self.frame_until(
            || format!("at {width}px {slot} did not leave its edit"),
            |els| painted(els, slot, "rendered_text").is_some(),
        );
    }

    /// Write the case into the slots and resize the window.
    fn apply(&self, case: &WrapCase) {
        for (i, (id, is_task)) in self.tree.slots.iter().enumerate() {
            if self.current.borrow()[i] != case.contents[i] {
                set_block_field(self.runtime, self.env, id, "content", &case.contents[i]);
                self.current.borrow_mut()[i] = case.contents[i].clone();
            }
            if *is_task && *self.keyword.borrow() != case.keyword {
                set_block_field(self.runtime, self.env, id, "task_state", &case.keyword);
            }
        }
        *self.keyword.borrow_mut() = case.keyword.clone();
        self.runtime.block_on(self.env.settle());
        let reported = resize_window(
            &mut self.app.borrow_mut(),
            self.window,
            case.width,
            WRAP_WINDOW_H,
        );
        assert_eq!(
            reported, case.width,
            "the window reports {reported}px after a resize to {}px",
            case.width
        );
        self.settle();
        let engine = self
            .env
            .reactive_engine
            .get()
            .cloned()
            .expect("reactive engine");
        let viewport = engine
            .ui_state()
            .viewport()
            .expect("the window pushed a viewport into UiState");
        assert_eq!(
            viewport.width_px, case.width,
            "UiState viewport is {}px but the window is {}px",
            viewport.width_px, case.width
        );
    }

    fn check(&self, case: &WrapCase) -> Result<(), TestCaseError> {
        let width = case.width;
        let engine = self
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
        let park = text_box(&self.reveal(&park_uri, width), &park_uri)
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
            let elements = self.reveal(&uri, width);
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
                self.bounds,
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
            &self.reveal(&target_uri, width),
            &target_uri,
            "rendered_text",
        )
        .expect("the target paints read mode")
        .clone();
        self.click(read.x + 4.0, read.y + 4.0);
        let after = self.frame_until(
            || format!("at {width}px a click on {target_uri} painted no editable_text"),
            |els| painted(els, &target_uri, "editable_text").is_some(),
        );
        let edit = painted(&after, &target_uri, "editable_text").expect("editable painted");
        eprintln!(
            "[wrap-edit] path={} width={width} slot={target_uri} read_x={} read_w={} edit_x={} edit_w={}",
            self.tree.path, read.x, read.width, edit.x, edit.width
        );
        check_inside_row(
            self.bounds,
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
            set_block_field(self.runtime, self.env, id, "content", id);
        }
        self.runtime.block_on(self.env.settle());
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
            app: std::cell::RefCell::new(&mut app),
            window,
            bounds: &bounds,
            runtime: &runtime,
            env: &env,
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
