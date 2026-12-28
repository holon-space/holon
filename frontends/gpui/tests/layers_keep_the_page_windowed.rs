//! A person who touches a layer over the page (Settings, search, a share
//! window, a menu, the sidebar of a phone) changes nothing on the page behind
//! it, in a REAL window over a REAL booted session.
//!
//! Drawn: the window shape, a page of lines, tasks and links that is longer
//! than the window, the row with the cursor, and acts: a layer is opened the
//! way a person opens it, one gesture by finger or mouse lands on a drawn
//! point, a letter is typed, the layer is closed. After each of these the page
//! is the same: its rows stand where they stood, the store holds the same
//! blocks, the cursor is in the same row and no row menu is open. When the
//! layer is gone, a typed letter goes into the row with the cursor.
//!
//! The sidebar of a phone lays the page out anew when it opens and closes, so
//! there the places of the rows are compared around the gesture. It must also
//! scroll its own list, and close at a press beside it.
//!
//! A popup of the line (slash, link) that is open when a layer comes is no
//! longer painted, and a tap where its entry was changes nothing. A second
//! layer can come while the first is open; they close in a drawn order, and a
//! letter typed while one is left reaches no row.
//!
//! Each gesture also runs once on the bare page, where it must change it.
//!
//! Run: `cargo test -p holon-gpui --features pbt --test main
//! layers_keep_the_page_windowed:: -- --test-threads=1`
//! ⚠ `--test-threads=1` mandatory (gpui `HeadlessAppContext` is not
//! parallel-safe).

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use gpui::AssetSource;
use gpui::HeadlessAppContext;
use gpui::InputEvent;
use gpui::Pixels;
use gpui::Point;
use holon_api::EntityUri;
use holon_frontend::FrontendSession;
use holon_frontend::geometry::ElementInfo;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::reactive::BuilderServices;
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
use holon_pbt_core::EditorLeg;
use holon_pbt_core::capabilities::CapRegion;
use holon_pbt_core::capabilities::SutFocusWrite;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use crate::pbt_harness::settle::HANG_DEADLINE;
use crate::pbt_harness::settle::settle_window;
use crate::pbt_harness::settle::settle_window_until;
use crate::pbt_harness::settle::wait_until;
use crate::pbt_harness::touch::touch_drag;
use crate::pbt_harness::touch::touch_long_press;
use crate::pbt_harness::touch::touch_tap;
use crate::pbt_harness::windowed_wide::real_text_system;

const PAGE: &str = "layers-page";
const OTHER_PAGE: &str = "layers-other";
const LEFT_SIDEBAR: &str = "block:default-left-sidebar";
/// Pages beside the one that is shown: more than the sidebar of a phone shows.
const SIDEBAR_PAGES: usize = 30;
const DEVICES_SECTION: &str = "devices-section";
/// Rows below the first ones of the window that a window of either shape shows.
const ROWS_IN_SIGHT: usize = 8;
/// A drag on the title row moves the window, which a test window cannot do.
const BELOW_TITLE_ROW: f32 = holon_gpui::PHONE_TOUCH_TARGET_PX + 1.0;
/// Taps outside a layer that may be needed to close it: a menu of the layer
/// itself takes the first one.
const MAX_CLOSING_TAPS: usize = 3;
/// Pictures after which a page that was laid out anew must stand still.
const MAX_PAINTS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Phone,
    Desktop,
}

impl Shape {
    fn size(self) -> (f32, f32) {
        match self {
            Shape::Phone => (393.0, 852.0),
            Shape::Desktop => (1512.0, 900.0),
        }
    }

    fn rows(self) -> usize {
        match self {
            Shape::Phone => 40,
            Shape::Desktop => 55,
        }
    }

    fn layers(self) -> &'static [Layer] {
        match self {
            Shape::Phone => &[
                Layer::Settings,
                Layer::Search,
                Layer::AcceptTicket,
                Layer::ShareError,
                Layer::ShareTicket,
                Layer::Quarantine,
                Layer::TabList,
                Layer::TitleMenu,
                Layer::Sidebar,
            ],
            Shape::Desktop => &[
                Layer::Settings,
                Layer::Search,
                Layer::AcceptTicket,
                Layer::ShareError,
                Layer::ShareTicket,
                Layer::Quarantine,
                Layer::TabList,
            ],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layer {
    Settings,
    Search,
    AcceptTicket,
    ShareError,
    ShareTicket,
    Quarantine,
    TabList,
    TitleMenu,
    Sidebar,
}

/// The layers that can come while another one is open: they arrive by
/// themselves.
const ARRIVING: [Layer; 4] = [
    Layer::ShareError,
    Layer::AcceptTicket,
    Layer::ShareTicket,
    Layer::Quarantine,
];

impl Layer {
    /// A person can close it while another layer stands over it.
    fn closes_from_below(self) -> bool {
        self == Layer::Search || ARRIVING.contains(&self)
    }

    /// A tap at any point of it, away from its controls, changes no page.
    fn takes_a_tap_anywhere(self) -> bool {
        !matches!(self, Layer::TabList | Layer::TitleMenu | Layer::Sidebar)
    }
}

/// What opens a popup of the line.
#[derive(Debug, Clone, Copy)]
enum Trigger {
    Slash,
    Link,
}

impl Trigger {
    /// A link popup lists the blocks that match the letters after `[[`.
    fn letters(self) -> &'static [&'static str] {
        match self {
            Trigger::Slash => &[" ", "/"],
            Trigger::Link => &[" ", "[", "[", "L", "i"],
        }
    }
}

/// A layer that comes while the one of the act is open.
#[derive(Debug, Clone, Copy)]
struct Second {
    layer: Layer,
    /// When the first layer can be closed from below.
    first_closes_first: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gesture {
    Tap,
    LongPress,
    DragUp,
    DragDown,
    Click,
    RightClick,
    WheelDown,
    WheelUp,
}

const GESTURES: [Gesture; 8] = [
    Gesture::Tap,
    Gesture::LongPress,
    Gesture::DragUp,
    Gesture::DragDown,
    Gesture::Click,
    Gesture::RightClick,
    Gesture::WheelDown,
    Gesture::WheelUp,
];

impl Gesture {
    fn moves_the_view(self) -> bool {
        matches!(
            self,
            Gesture::DragUp | Gesture::DragDown | Gesture::WheelDown | Gesture::WheelUp
        )
    }
}

/// A place in the area that the act may touch, in hundredths of its size.
type Spot = (u8, u8);

#[derive(Debug, Clone, Copy)]
struct Act {
    layer: Layer,
    gesture: Gesture,
    spot: Spot,
    second: Option<Second>,
    anew: Option<Anew>,
}

/// When, while the layer is open, the page makes its rows and their editors
/// anew: the sidebar moves behind the layer, there and back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Anew {
    BeforeTheGesture,
    BeforeTheClose,
}

#[derive(Debug, Clone, Copy)]
enum RowKind {
    Line,
    Task,
    Link,
}

#[derive(Debug, Clone)]
struct Case {
    shape: Shape,
    /// Repeated down the page.
    kinds: Vec<RowKind>,
    /// The row with the cursor, counted from the top of the window.
    cursor: Option<usize>,
    /// Typed into the row with the cursor before the first act.
    popup: Option<Trigger>,
    acts: Vec<Act>,
}

/// Drawn cases in which a popup of the line was painted when a layer came,
/// and in which two layers were open at once.
static POPUPS_UNDER_A_LAYER: AtomicUsize = AtomicUsize::new(0);
static TWO_LAYERS: AtomicUsize = AtomicUsize::new(0);
/// Letters that must reach a line whose editor was made anew under the layer.
static LETTERS_AFTER_ANEW: AtomicUsize = AtomicUsize::new(0);

fn case_strategy() -> impl Strategy<Value = Case> {
    let kind = prop_oneof![
        Just(RowKind::Line),
        Just(RowKind::Task),
        Just(RowKind::Link)
    ];
    (
        prop_oneof![Just(Shape::Phone), Just(Shape::Desktop)],
        prop::collection::vec(kind, 1..6),
        prop::option::weighted(0.9, 0..ROWS_IN_SIGHT),
        prop::option::weighted(0.9, prop_oneof![Just(Trigger::Slash), Just(Trigger::Link)]),
    )
        .prop_flat_map(|(shape, kinds, cursor, popup)| {
            let second = (prop::sample::select(&ARRIVING[..]), any::<bool>()).prop_map(
                |(layer, first_closes_first)| Second {
                    layer,
                    first_closes_first,
                },
            );
            let act = (
                prop::sample::select(shape.layers()),
                prop::sample::select(&GESTURES[..]),
                (0..=100u8, 0..=100u8),
                prop::option::weighted(0.6, second),
                prop::option::of(prop_oneof![
                    Just(Anew::BeforeTheGesture),
                    Just(Anew::BeforeTheClose)
                ]),
            )
                .prop_map(|(layer, gesture, spot, second, anew)| Act {
                    layer,
                    gesture,
                    spot,
                    // The sidebar is closed by its own gestures.
                    second: second.filter(|s| s.layer != layer && layer != Layer::Sidebar),
                    anew: anew.filter(|_| layer != Layer::Sidebar),
                });
            prop::collection::vec(act, 1..6).prop_map(move |acts| Case {
                shape,
                kinds: kinds.clone(),
                cursor,
                popup: popup.filter(|_| cursor.is_some()),
                acts,
            })
        })
}

/// One layer with each gesture. What scrolls lands on the sidebar and on the
/// dimmed area beside it.
fn static_example(shape: Shape, layer: Layer) -> Case {
    let mut acts = Vec::new();
    for gesture in GESTURES {
        let mut act = Act {
            layer,
            gesture,
            spot: (50, 40),
            second: None,
            anew: None,
        };
        acts.push(act);
        if layer == Layer::Sidebar && gesture.moves_the_view() {
            act.spot = (85, 40);
            acts.push(act);
        }
    }
    Case {
        shape,
        kinds: vec![RowKind::Line, RowKind::Task, RowKind::Link],
        cursor: Some(2),
        popup: None,
        acts,
    }
}

/// A popup of the line is open when the layer comes.
fn popup_under(shape: Shape, trigger: Trigger, layer: Layer) -> Case {
    Case {
        shape,
        kinds: vec![RowKind::Line],
        cursor: Some(4),
        popup: Some(trigger),
        acts: vec![Act {
            layer,
            gesture: Gesture::Tap,
            spot: (50, 40),
            second: None,
            anew: None,
        }],
    }
}

/// Search is open when a share error comes, and search is closed first.
fn search_closed_under_a_share_error(shape: Shape) -> Case {
    Case {
        shape,
        kinds: vec![RowKind::Line],
        cursor: Some(4),
        popup: None,
        acts: vec![Act {
            layer: Layer::Search,
            gesture: Gesture::Tap,
            spot: (50, 40),
            second: Some(Second {
                layer: Layer::ShareError,
                first_closes_first: true,
            }),
            anew: None,
        }],
    }
}

/// The row with the cursor is made anew while the Settings are open.
fn row_made_anew_under_the_settings(shape: Shape, anew: Anew) {
    LETTERS_AFTER_ANEW.store(0, Ordering::Relaxed);
    case(&Case {
        shape,
        kinds: vec![RowKind::Line],
        cursor: Some(2),
        popup: None,
        acts: vec![Act {
            layer: Layer::Settings,
            gesture: Gesture::Tap,
            spot: (50, 40),
            second: None,
            anew: Some(anew),
        }],
    })
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        LETTERS_AFTER_ANEW.load(Ordering::Relaxed),
        1,
        "the row with the cursor was out of sight, so no letter was judged"
    );
}

/// A page with lines that a person can choose instead of the one shown.
fn other_page_org() -> String {
    let mut org = format!("#+ID: {OTHER_PAGE}\n");
    for line in 0..3 {
        org += &format!("* Other {line}\n:PROPERTIES:\n:ID: {OTHER_PAGE}-{line}\n:END:\n");
    }
    org
}

fn row_id(row: usize) -> String {
    format!("layers-row-{row}")
}

fn page_org(shape: Shape, kinds: &[RowKind]) -> String {
    let mut org = format!("#+ID: {PAGE}\n");
    for row in 0..shape.rows() {
        let text = match kinds[row % kinds.len()] {
            RowKind::Line => format!("Line {row}"),
            RowKind::Task => format!("TODO Task {row}"),
            RowKind::Link => format!("See [[block:{}][row {row}]] too", row_id(0)),
        };
        org += &format!("* {text}\n:PROPERTIES:\n:ID: {}\n:END:\n", row_id(row));
    }
    org
}

/// Each painted row: its widget and its place.
type PaintedRows = BTreeMap<String, (String, [i32; 4])>;

/// What a person can lose on the page.
#[derive(Debug, Clone, PartialEq)]
struct PageState {
    painted: PaintedRows,
    blocks: BTreeMap<String, String>,
    cursor: Option<String>,
    row_menus: Vec<String>,
}

impl PageState {
    /// The first thing that differs, as `was -> is`.
    fn change_to(&self, now: &PageState) -> Option<String> {
        if self.cursor != now.cursor {
            return Some(format!(
                "the cursor moved: {:?} -> {:?}",
                self.cursor, now.cursor
            ));
        }
        if self.row_menus != now.row_menus {
            return Some(format!("a row menu opened: {:?}", now.row_menus));
        }
        for (id, was) in &self.blocks {
            let is = now.blocks.get(id);
            if is != Some(was) {
                return Some(format!("block {id} changed: {was:?} -> {is:?}"));
            }
        }
        if self.blocks.len() != now.blocks.len() {
            return Some(format!(
                "the store has {} blocks, not {}",
                now.blocks.len(),
                self.blocks.len()
            ));
        }
        for (id, was) in &self.painted {
            let is = now.painted.get(id);
            if is != Some(was) {
                return Some(format!("the page moved: row {id} {was:?} -> {is:?}"));
            }
        }
        (self.painted.len() != now.painted.len()).then(|| {
            format!(
                "the page shows {} rows, not {}",
                now.painted.len(),
                self.painted.len()
            )
        })
    }
}

struct Booted {
    app: HeadlessAppContext,
    bundle: ComposedSut,
    session: Arc<FrontendSession>,
    engine: Arc<ReactiveEngine>,
    bounds: BoundsRegistry,
    rebind: RebindHandle,
    runtime: Arc<tokio::runtime::Runtime>,
    shape: Shape,
}

impl Booted {
    fn settle(&self) {
        settle_window(
            &self.app,
            &self.bounds,
            self.engine.ui_watermark(),
            &mut || {},
            HANG_DEADLINE,
        )
        .unwrap_or_else(|e| panic!("window settle: {e}"));
    }

    fn painted_ids(&self) -> BTreeSet<String> {
        self.bounds
            .all_elements()
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }

    fn page(&self) -> Result<PageState, String> {
        let elements = self.bounds.all_elements();
        let snapshot = self
            .runtime
            .block_on(self.session.block_query().snapshot())
            .map_err(|e| format!("block snapshot: {e:#}"))?;
        let blocks = snapshot
            .iter_blocks()
            .filter(|b| is_row(b.id.as_str()))
            .map(|b| {
                (
                    b.id.as_str().to_string(),
                    format!("{:?} {:?}", b.content, b.properties.get("task_state")),
                )
            })
            .collect();
        Ok(PageState {
            painted: painted_rows(&self.bounds),
            blocks,
            cursor: self.engine.focused_block().map(|b| b.as_str().to_string()),
            row_menus: elements
                .iter()
                .filter(|(id, i)| id.starts_with("editor-menu-") && i.has_visible_area())
                .map(|(id, _)| id.clone())
                .collect(),
        })
    }

    fn element(&self, id: &str) -> Result<ElementInfo, String> {
        self.bounds.element_info(id).ok_or_else(|| {
            format!(
                "the window paints no {id}; painted: {:?}",
                self.painted_ids()
            )
        })
    }

    fn tap(&mut self, id: &str) -> Result<(), String> {
        let at = point(self.element(id)?.center());
        touch_tap(&mut self.app, self.rebind.window(), at);
        self.settle();
        Ok(())
    }

    fn dispatch(&mut self, events: Vec<gpui::PlatformInput>) {
        let window = self.rebind.window();
        self.app.update(|cx| {
            window
                .update(cx, |_, win, cx| {
                    for event in events {
                        win.dispatch_event(event, cx);
                    }
                })
                .unwrap_or_else(|e| panic!("the window is gone: {e}"));
        });
    }

    fn mouse_click(&mut self, button: gpui::MouseButton, position: Point<Pixels>) {
        self.dispatch(vec![
            gpui::MouseMoveEvent {
                position,
                pressed_button: None,
                modifiers: Default::default(),
            }
            .to_platform_input(),
            gpui::MouseDownEvent {
                button,
                position,
                modifiers: Default::default(),
                click_count: 1,
                first_mouse: false,
            }
            .to_platform_input(),
            gpui::MouseUpEvent {
                button,
                position,
                modifiers: Default::default(),
                click_count: 1,
            }
            .to_platform_input(),
        ]);
    }

    fn type_letter(&mut self, letter: &str) {
        let window = self.rebind.window();
        let keystroke = gpui::Keystroke {
            modifiers: Default::default(),
            key: letter.to_string(),
            key_char: Some(letter.to_string()),
        };
        self.app.update(|cx| {
            window
                .update(cx, |_, win, cx| win.dispatch_keystroke(keystroke, cx))
                .unwrap_or_else(|e| panic!("the window is gone: {e}"))
        });
        self.settle();
    }

    /// The block query shows a letter only after the window is at rest: waits
    /// until `arrived`. The caller judges a letter that never comes.
    fn wait_for_letter(&self, arrived: &mut dyn FnMut() -> bool) {
        let start = Instant::now();
        wait_until(
            &self.app,
            self.engine.ui_watermark(),
            &mut || self.settle(),
            arrived,
            HANG_DEADLINE.at_most(Duration::from_secs(10)),
        );
        let waited = start.elapsed();
        if waited > Duration::from_secs(1) {
            eprintln!("SLOW LETTER: the block query took {waited:?}");
        }
    }

    fn gesture(&mut self, gesture: Gesture, at: Point<Pixels>) {
        let window = self.rebind.window();
        let height = self.shape.size().1;
        let y = f32::from(at.y);
        let dragged = |by: f32| {
            gpui::point(
                at.x,
                gpui::px((y + by).clamp(BELOW_TITLE_ROW, height - 2.0)),
            )
        };
        match gesture {
            Gesture::Tap => touch_tap(&mut self.app, window, at),
            Gesture::LongPress => touch_long_press(&mut self.app, window, at),
            Gesture::DragUp => touch_drag(&mut self.app, window, at, dragged(-240.0), 6),
            Gesture::DragDown => touch_drag(&mut self.app, window, at, dragged(240.0), 6),
            Gesture::Click => self.mouse_click(gpui::MouseButton::Left, at),
            Gesture::RightClick => self.mouse_click(gpui::MouseButton::Right, at),
            Gesture::WheelDown | Gesture::WheelUp => {
                let by = if gesture == Gesture::WheelDown {
                    -240.0
                } else {
                    240.0
                };
                self.dispatch(vec![
                    gpui::ScrollWheelEvent {
                        position: at,
                        delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(by))),
                        modifiers: Default::default(),
                        touch_phase: gpui::TouchPhase::Moved,
                    }
                    .to_platform_input(),
                ]);
            }
        }
        self.settle();
    }

    fn is_open(&mut self, layer: Layer) -> bool {
        let rebind = &self.rebind;
        match layer {
            Layer::Settings => self.bounds.element_info(DEVICES_SECTION).is_some(),
            Layer::Search => self.app.update(|cx| rebind.search_modal_open(cx)),
            Layer::AcceptTicket => self
                .app
                .update(|cx| rebind.share_state(cx).read(cx).show_accept_modal),
            Layer::ShareError => self
                .app
                .update(|cx| rebind.share_state(cx).read(cx).share_error.is_some()),
            Layer::ShareTicket => self
                .app
                .update(|cx| rebind.share_state(cx).read(cx).share_modal.is_some()),
            Layer::Quarantine => self
                .app
                .update(|cx| !rebind.share_state(cx).read(cx).quarantines.is_empty()),
            Layer::TabList => self
                .bounds
                .element_info(holon_gpui::tab_strip::TAB_LIST_NEW_ID)
                .is_some(),
            Layer::TitleMenu => self.bounds.element_info("accept-ticket-toggle").is_some(),
            Layer::Sidebar => self
                .bounds
                .element_info(holon_frontend::geometry::OVERLAY_SCRIM_ID)
                .is_some(),
        }
    }

    /// A phone keeps the rarer buttons in the menu of the title row.
    fn tap_title_button(&mut self, id: &str) -> Result<(), String> {
        if self.shape == Shape::Phone {
            self.tap(holon_gpui::TITLE_OVERFLOW_ID)?;
        }
        self.tap(id)
    }

    fn open(&mut self, layer: Layer) -> Result<(), String> {
        match layer {
            Layer::Settings => self.tap(holon_gpui::SETTINGS_GEAR_ID)?,
            Layer::Search => self.tap("search-open")?,
            Layer::AcceptTicket => self.tap_title_button("accept-ticket-toggle")?,
            Layer::ShareError => self.set_share_error(Some("the share was refused".into())),
            Layer::ShareTicket => self.share(|s| {
                s.share_modal = Some(holon_gpui::share_ui::ShareTicket {
                    ticket: "layers-ticket".into(),
                    shared_tree_id: "layers-tree".into(),
                    mount_block_id: row_id(0),
                })
            }),
            Layer::Quarantine => self.share(|s| {
                s.quarantines.push(holon_gpui::share_ui::QuarantineEvent {
                    subject: "layers-page.org".into(),
                    quarantine_path: "/tmp/layers-quarantine".into(),
                })
            }),
            Layer::TabList => self.tap_title_button(holon_gpui::tab_strip::TAB_COUNT_BUTTON_ID)?,
            Layer::TitleMenu => self.tap(holon_gpui::TITLE_OVERFLOW_ID)?,
            Layer::Sidebar => self.set_sidebar(true),
        }
        if !self.is_open(layer) {
            return Err(format!(
                "{layer:?} did not open; painted: {:?}",
                self.painted_ids()
            ));
        }
        Ok(())
    }

    fn close(&mut self, layer: Layer) -> Result<(), String> {
        for _ in 0..MAX_CLOSING_TAPS {
            if !self.is_open(layer) {
                return Ok(());
            }
            match layer {
                Layer::ShareError => self.set_share_error(None),
                Layer::AcceptTicket => self.share(|s| s.close_accept()),
                Layer::ShareTicket => self.share(|s| s.share_modal = None),
                Layer::Quarantine => self.share(|s| s.quarantines.clear()),
                _ => {
                    let at = self.outside(layer, (50, 50));
                    touch_tap(&mut self.app, self.rebind.window(), at);
                    self.settle();
                }
            }
        }
        if self.is_open(layer) {
            return Err(format!(
                "{layer:?} is still open after {MAX_CLOSING_TAPS} taps"
            ));
        }
        Ok(())
    }

    fn set_share_error(&mut self, error: Option<String>) {
        self.share(|s| s.share_error = error);
    }

    /// What the share backend does to the share windows.
    fn share(&mut self, change: impl FnOnce(&mut holon_gpui::share_ui::ShareUiState)) {
        let rebind = &self.rebind;
        self.app.update(|cx| {
            rebind.share_state(cx).update(cx, |s, cx| {
                change(s);
                cx.emit(holon_gpui::share_ui::NotifyShareUi);
                cx.notify();
            })
        });
        self.settle();
    }

    fn press_escape(&mut self) {
        let window = self.rebind.window();
        let keystroke = gpui::Keystroke {
            modifiers: Default::default(),
            key: "escape".to_string(),
            key_char: None,
        };
        self.app.update(|cx| {
            window
                .update(cx, |_, win, cx| win.dispatch_keystroke(keystroke, cx))
                .unwrap_or_else(|e| panic!("the window is gone: {e}"))
        });
        self.settle();
    }

    /// Closes a layer that may stand under another one.
    fn close_from_below(&mut self, layer: Layer) -> Result<(), String> {
        assert!(
            layer.closes_from_below(),
            "{layer:?} cannot close from below"
        );
        if layer == Layer::Search {
            self.press_escape();
        }
        self.close(layer)
    }

    /// The entries of a popup of the line that the window paints, the highest
    /// first.
    fn popup_entries(&self) -> Vec<(String, Point<Pixels>)> {
        let mut entries: Vec<_> = self
            .bounds
            .all_elements()
            .into_iter()
            .filter(|(id, i)| id.starts_with("popup-item-") && i.has_visible_area())
            .map(|(id, i)| (id, i.y, point(i.center())))
            .collect();
        entries.sort_by(|a, b| a.1.total_cmp(&b.1));
        entries.into_iter().map(|(id, _, at)| (id, at)).collect()
    }

    /// Where the sidebar shows which of the listed pages.
    fn sidebar_places(&self) -> BTreeMap<usize, i32> {
        let elements = self.bounds.all_elements();
        (0..SIDEBAR_PAGES)
            .filter_map(|place| {
                let id = format!("block:{}", sidebar_page(place));
                elements
                    .iter()
                    .find(|(_, i)| i.entity_id.as_deref() == Some(&id) && i.has_visible_area())
                    .map(|(_, i)| (place, i.y.round() as i32))
            })
            .collect()
    }

    /// The sidebar itself, not the dimmed area beside it.
    fn on_sidebar(&self, at: Point<Pixels>) -> Result<bool, String> {
        let scrim = self.element(holon_frontend::geometry::OVERLAY_SCRIM_ID)?;
        Ok(f32::from(at.x) < scrim.x)
    }

    /// The part of the sidebar that scrolls; a strip on both sides does not.
    fn on_sidebar_column(&self, at: Point<Pixels>) -> Result<bool, String> {
        let scrim = self.element(holon_frontend::geometry::OVERLAY_SCRIM_ID)?;
        let (_, column) = self
            .bounds
            .all_elements()
            .into_iter()
            .find(|(_, i)| i.widget_type.as_ref() == "column" && i.x + i.width <= scrim.x)
            .ok_or("the open sidebar paints no column")?;
        Ok((column.x..=column.x + column.width).contains(&f32::from(at.x)))
    }

    /// Draws the window again, for a page that still owes a paint.
    fn repaint(&mut self) {
        let window = self.rebind.window();
        self.app.update(|cx| {
            window
                .update(cx, |_, win, _| win.refresh())
                .unwrap_or_else(|e| panic!("the window is gone: {e}"))
        });
        self.settle();
    }

    fn set_sidebar(&mut self, open: bool) {
        let services: Arc<dyn BuilderServices> = self.engine.clone();
        services.set_widget_open(LEFT_SIDEBAR, open);
        self.settle();
    }

    /// Moves the sidebar there and back behind the open layer. The page makes
    /// its rows anew both times, and can stand at another place after it.
    fn make_the_page_anew(&mut self, bare: &mut PageState) -> Result<(), String> {
        let open = self.shape == Shape::Desktop;
        self.set_sidebar(!open);
        self.rows_beside_the_sidebar()?;
        self.set_sidebar(open);
        bare.painted = self.rows_beside_the_sidebar()?;
        same(bare, self, "after the page was made anew under the layer")
    }

    /// The rows of a page that the sidebar moved. The page makes its list anew
    /// then, and the first pictures can come before the list has its rows.
    fn rows_beside_the_sidebar(&mut self) -> Result<PaintedRows, String> {
        let mut last = self.page()?.painted;
        for _ in 0..MAX_PAINTS {
            self.repaint();
            let now = self.page()?.painted;
            if !now.is_empty() && now == last {
                return Ok(now);
            }
            last = now;
        }
        Err(format!(
            "the page does not come to rest after the sidebar moved: {last:?}"
        ))
    }

    /// A point of the layer that is no control of it.
    fn outside(&self, layer: Layer, spot: Spot) -> Point<Pixels> {
        let (width, height) = self.shape.size();
        match layer {
            Layer::Settings
            | Layer::Search
            | Layer::AcceptTicket
            | Layer::ShareError
            | Layer::ShareTicket
            | Layer::Quarantine => inside(spot, 3.0..12.0, height * 0.2..height - 4.0),
            Layer::TitleMenu | Layer::TabList => {
                inside(spot, 4.0..width * 0.3, height * 0.6..height - 4.0)
            }
            // At the edge of the window is the handle of the other sidebar.
            Layer::Sidebar => inside(spot, width * 0.75..width * 0.93, height * 0.2..height - 4.0),
        }
    }

    /// Where the act lands. A press on a control of the layer does what the
    /// control says, so a press takes a point without one; what moves the view
    /// takes any point.
    fn point_of(&self, act: Act) -> Point<Pixels> {
        let (width, height) = self.shape.size();
        if act.gesture.moves_the_view() {
            // A finger needs room on both sides to be a drag.
            return inside(act.spot, 4.0..width - 4.0, 60.0..height - 60.0);
        }
        match act.layer {
            // The labels of the panel, over the rows of the page.
            Layer::Settings if act.spot.0 >= 20 => {
                let panel = ((width - 640.0) / 2.0).max(16.0);
                inside(
                    act.spot,
                    panel + 30.0..panel + 90.0,
                    height * 0.2..height * 0.45,
                )
            }
            layer => self.outside(layer, act.spot),
        }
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

/// The page that the sidebar lists at `place`.
fn is_row(uri: &str) -> bool {
    uri.contains("layers-row-")
}

/// The rows of the page that a person sees: the widget and its place.
fn painted_rows(bounds: &BoundsRegistry) -> PaintedRows {
    bounds
        .all_elements()
        .into_iter()
        .filter(|(_, i)| {
            matches!(i.widget_type.as_ref(), "editable_text" | "rendered_text")
                && i.has_visible_area()
        })
        .filter_map(|(_, i)| {
            let uri = i.entity_id.as_deref().filter(|uri| is_row(uri))?;
            let place = [i.x, i.y, i.width, i.height].map(|v| v.round() as i32);
            Some((uri.to_string(), (i.widget_type.to_string(), place)))
        })
        .collect()
}

fn sidebar_page(place: usize) -> String {
    format!("layers-side-{place:02}")
}

fn point((x, y): (f32, f32)) -> Point<Pixels> {
    gpui::point(gpui::px(x), gpui::px(y))
}

fn inside(spot: Spot, x: std::ops::Range<f32>, y: std::ops::Range<f32>) -> Point<Pixels> {
    let at = |part: u8, of: std::ops::Range<f32>| {
        of.start + (of.end - of.start) * f32::from(part) / 100.0
    };
    point((at(spot.0, x), at(spot.1, y)))
}

fn boot(case: &Case) -> Booted {
    let (width, height) = case.shape.size();
    // SAFETY: single-threaded test setup, before any window or runtime thread
    // reads the environment.
    unsafe { std::env::set_var("HOLON_INITIAL_WINDOW_SIZE", format!("{width}x{height}")) };
    let assets: Arc<dyn AssetSource> = Arc::new(());
    let mut app = HeadlessAppContext::with_platform(real_text_system(), assets, || {
        gpui_platform::current_headless_renderer()
    });
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let resolver: IdResolver = Arc::new(Mutex::new(BTreeMap::new()));
    let mut set = ComponentSet::full_headless();
    // As the app saves typed text; the set implies the per-letter cell.
    set.wiring.editor_leg = EditorLeg::Dispatch;
    let org = page_org(case.shape, &case.kinds);
    let mut files = vec![("layers-page.org".to_string(), org)];
    files.extend((0..SIDEBAR_PAGES).map(|place| {
        let page = sidebar_page(place);
        (format!("{page}.org"), format!("#+ID: {page}\n"))
    }));
    files.push((format!("{OTHER_PAGE}.org"), other_page_org()));
    let seed: Vec<_> = files
        .iter()
        .map(|(name, org)| (name.as_str(), org.as_str()))
        .collect();
    let bundle = runtime
        .block_on(async { compose_sut_windowed_base_seeded(&set, &resolver, &seed, &[]).await });
    let session = bundle.session.clone().expect("booted FrontendSession");
    let engine = bundle.reactive.clone().expect("booted ReactiveEngine");
    let frontend = bundle.frontend.clone().expect("booted frontend component");
    let bus = frontend.degraded_bus().expect("the session's degraded bus");
    let share_backend = runtime
        .block_on(frontend.share_backend())
        .expect("the session's share backend");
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
                "Holon-LayersKeepThePage-Windowed",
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
        shape: case.shape,
    };
    settle_window_until(
        &booted.app,
        &booted.bounds,
        booted.engine.ui_watermark(),
        &|bounds| !painted_rows(bounds).is_empty(),
        HANG_DEADLINE,
    )
    .unwrap_or_else(|e| panic!("the page shows its rows: {e}"));
    booted
}

/// The row at `place` from the top of the window, and a point on its text. The
/// first two may be cut off.
fn row_in_sight(page: &PageState, place: usize) -> Result<(String, Point<Pixels>), String> {
    let mut rows: Vec<_> = page.painted.iter().collect();
    rows.sort_by_key(|(_, (_, [_, y, ..]))| *y);
    let (uri, (_, [x, y, _, height])) = rows
        .get(place + 2)
        .ok_or_else(|| format!("the window shows only {} rows", rows.len()))?;
    let at = point((*x as f32 + 6.0, *y as f32 + *height as f32 / 2.0));
    Ok(((*uri).clone(), at))
}

fn put_cursor(booted: &mut Booted, place: usize) -> Result<String, String> {
    let (uri, at) = row_in_sight(&booted.page()?, place)?;
    touch_tap(&mut booted.app, booted.rebind.window(), at);
    booted.settle();
    match booted.page()?.cursor {
        Some(cursor) if cursor == uri => Ok(uri),
        cursor => Err(format!("a tap on row {uri} left the cursor in {cursor:?}")),
    }
}

fn same(bare: &PageState, booted: &Booted, when: &str) -> Result<(), String> {
    match bare.change_to(&booted.page()?) {
        Some(change) => Err(format!("{when}: {change}")),
        None => Ok(()),
    }
}

/// A letter typed after the last layer closed goes into the row with the
/// cursor. A page that the sidebar moved can stand at another place, with the
/// row out of sight.
fn letter_reaches_the_cursor(
    booted: &mut Booted,
    bare: &PageState,
    cursor: Option<&str>,
) -> Result<(), String> {
    let Some(uri) = cursor.filter(|uri| bare.painted.contains_key(*uri)) else {
        return Ok(());
    };
    booted.type_letter("z");
    let mut now = booted.page()?;
    booted.wait_for_letter(&mut || {
        now = booted.page().unwrap();
        now.blocks[uri] != bare.blocks[uri]
    });
    let letters = |page: &PageState| page.blocks[uri].matches('z').count();
    if letters(&now) != letters(bare) + 1 {
        return Err(format!(
            "after the layer closed a typed letter did not reach the row with the cursor: \
             {:?} -> {:?}; the row was painted as {:?}",
            bare.blocks[uri],
            now.blocks[uri],
            bare.painted.get(uri)
        ));
    }
    Ok(())
}

/// The popup that was open when the layer came is not painted, and a tap where
/// its first entry was changes nothing.
fn popup_gone(
    booted: &mut Booted,
    layer: Layer,
    entry: (String, Point<Pixels>),
    bare: &PageState,
) -> Result<(), String> {
    POPUPS_UNDER_A_LAYER.fetch_add(1, Ordering::Relaxed);
    let painted = booted.popup_entries();
    if !painted.is_empty() {
        return Err(format!(
            "the popup of the line is painted over the layer: {:?}",
            painted.iter().map(|(id, _)| id).collect::<Vec<_>>()
        ));
    }
    if !layer.takes_a_tap_anywhere() {
        return Ok(());
    }
    let (id, at) = entry;
    touch_tap(&mut booted.app, booted.rebind.window(), at);
    booted.settle();
    same(
        bare,
        booted,
        &format!("after a tap where {id} was, at {at:?}"),
    )?;
    if !booted.is_open(layer) {
        booted.open(layer)?;
    }
    Ok(())
}

/// A second layer comes over the first one; they close in the drawn order,
/// and a letter typed while one of them is left reaches no row.
fn two_layers(
    booted: &mut Booted,
    first: Layer,
    second: Second,
    bare: &mut PageState,
    cursor: Option<&str>,
) -> Result<(), String> {
    // It arrives by itself: its button can lie under the first layer.
    if second.layer == Layer::AcceptTicket {
        booted.share(|s| s.open_accept());
        if !booted.is_open(Layer::AcceptTicket) {
            return Err("the accept ticket window did not open".into());
        }
    } else {
        booted.open(second.layer)?;
    }
    TWO_LAYERS.fetch_add(1, Ordering::Relaxed);
    same(bare, booted, "after a second layer came")?;
    booted.type_letter("q");
    same(bare, booted, "after a letter typed over two layers")?;
    if second.first_closes_first && first.closes_from_below() {
        booted.close_from_below(first)?;
    } else {
        booted.close(second.layer)?;
    }
    let left = if booted.is_open(first) {
        first
    } else {
        second.layer
    };
    if !booted.is_open(left) {
        return Err(format!("one close closed {first:?} and {:?}", second.layer));
    }
    same(
        bare,
        booted,
        &format!("after one layer closed, {left:?} left"),
    )?;
    booted.type_letter("q");
    same(
        bare,
        booted,
        &format!("after a letter typed over {left:?}, left"),
    )?;
    booted.close(left)?;
    same(bare, booted, "after both layers closed")?;
    letter_reaches_the_cursor(booted, bare, cursor)?;
    booted.repaint();
    *bare = booted.page()?;
    Ok(())
}

fn act(booted: &mut Booted, act: Act, cursor: Option<&str>) -> Result<(), String> {
    booted.repaint();
    let mut bare = booted.page()?;
    let popup = booted.popup_entries().into_iter().next();
    booted.open(act.layer)?;
    if act.layer == Layer::Sidebar {
        bare.painted = booted.rows_beside_the_sidebar()?;
    }
    same(&bare, booted, "after the layer opened")?;
    if let Some(entry) = popup {
        popup_gone(booted, act.layer, entry, &bare)?;
    }
    if let Some(second) = act.second {
        two_layers(booted, act.layer, second, &mut bare, cursor)?;
        booted.open(act.layer)?;
        same(&bare, booted, "after the layer opened again")?;
    }

    if act.anew == Some(Anew::BeforeTheGesture) {
        booted.make_the_page_anew(&mut bare)?;
    }
    let at = booted.point_of(act);
    if act.layer == Layer::Sidebar {
        gesture_on_the_sidebar(booted, act.gesture, at, &bare)?;
        booted.set_sidebar(false);
        bare.painted = booted.rows_beside_the_sidebar()?;
    } else {
        booted.gesture(act.gesture, at);
        same(&bare, booted, &format!("after the gesture at {at:?}"))?;
        if booted.is_open(act.layer) {
            booted.type_letter("q");
            same(&bare, booted, "after a letter typed over the layer")?;
            if act.anew == Some(Anew::BeforeTheClose) {
                booted.make_the_page_anew(&mut bare)?;
            }
        }
        booted.close(act.layer)?;
    }
    same(&bare, booted, "after the layer closed")?;
    if act.anew.is_some() && cursor.is_some_and(|uri| bare.painted.contains_key(uri)) {
        LETTERS_AFTER_ANEW.fetch_add(1, Ordering::Relaxed);
    }
    letter_reaches_the_cursor(booted, &bare, cursor)
}

/// The sidebar scrolls its own list, and a press beside it closes it.
fn gesture_on_the_sidebar(
    booted: &mut Booted,
    gesture: Gesture,
    at: Point<Pixels>,
    bare: &PageState,
) -> Result<(), String> {
    let on_sidebar = booted.on_sidebar(at)?;
    let on_column = booted.on_sidebar_column(at)?;
    let before = booted.sidebar_places();
    booted.gesture(gesture, at);
    let after = booted.sidebar_places();

    let closes = !on_sidebar && matches!(gesture, Gesture::Tap | Gesture::Click);
    if closes == booted.is_open(Layer::Sidebar) {
        return Err(format!(
            "after the gesture at {at:?} the sidebar is {}",
            if closes { "still open" } else { "closed" }
        ));
    }
    let more = match gesture {
        Gesture::DragUp | Gesture::WheelDown => !before.contains_key(&(SIDEBAR_PAGES - 1)),
        Gesture::DragDown | Gesture::WheelUp => !before.contains_key(&0),
        _ => false,
    };
    if on_column && more && before == after {
        return Err(format!(
            "after the gesture at {at:?} the sidebar did not scroll: {before:?}"
        ));
    }
    let mut bare = bare.clone();
    if closes {
        bare.painted = booted.rows_beside_the_sidebar()?;
    }
    same(&bare, booted, &format!("after the gesture at {at:?}"))
}

fn case(case: &Case) -> Result<(), String> {
    let mut booted = boot(case);
    let verdict = (|| {
        let cursor = case
            .cursor
            .map(|row| put_cursor(&mut booted, row))
            .transpose()?;
        if let Some(trigger) = case.popup {
            for letter in trigger.letters() {
                booted.type_letter(letter);
            }
            // The entries of a link popup come from a query.
            for _ in 0..MAX_PAINTS {
                if !booted.popup_entries().is_empty() {
                    break;
                }
                booted.repaint();
            }
            if booted.popup_entries().is_empty() {
                return Err(format!("no popup after {trigger:?} in {cursor:?}"));
            }
        }
        for (n, a) in case.acts.iter().enumerate() {
            act(&mut booted, *a, cursor.as_deref()).map_err(|e| format!("act {n} {a:?}: {e}"))?;
        }
        Ok(())
    })();
    booted.shutdown();
    verdict
}

/// Each gesture changes the page when no layer is over it, so a page that stays
/// the same under a layer says something.
#[test]
fn each_gesture_reaches_the_bare_page() {
    for shape in [Shape::Phone, Shape::Desktop] {
        let mut booted = boot(&Case {
            shape,
            kinds: vec![RowKind::Line],
            cursor: None,
            popup: None,
            acts: Vec::new(),
        });
        // Where a long page opens is not fixed. After a drag up it is not at
        // its top, and in this order each gesture can change something.
        let opened = booted.page().expect("the page as it opens");
        let (_, row) = row_in_sight(&opened, 3).expect("a row to drag");
        booted.gesture(Gesture::DragUp, gpui::point(row.x, gpui::px(400.0)));
        for gesture in [
            Gesture::Tap,
            Gesture::DragDown,
            Gesture::DragUp,
            Gesture::WheelUp,
            Gesture::WheelDown,
            Gesture::Click,
            Gesture::LongPress,
        ] {
            let place = if gesture == Gesture::Click { 5 } else { 3 };
            let before = booted.page().expect("the page before the gesture");
            let (_, at) = row_in_sight(&before, place).expect("a row to touch");
            let at = if gesture.moves_the_view() {
                gpui::point(at.x, gpui::px(400.0))
            } else {
                at
            };
            booted.gesture(gesture, at);
            let after = booted.page().expect("the page after the gesture");
            assert!(
                before.change_to(&after).is_some(),
                "{shape:?}: {gesture:?} at {at:?} changed nothing on the bare page"
            );
        }
        booted.shutdown();
    }
}

macro_rules! each_gesture_stays_on {
    ($($name:ident: $shape:ident $layer:ident,)*) => {$(
        #[test]
        fn $name() {
            case(&static_example(Shape::$shape, Layer::$layer)).unwrap_or_else(|e| panic!("{e}"));
        }
    )*};
}

each_gesture_stays_on! {
    each_gesture_stays_on_the_settings_of_a_phone: Phone Settings,
    each_gesture_stays_on_the_search_of_a_phone: Phone Search,
    each_gesture_stays_on_the_ticket_window_of_a_phone: Phone AcceptTicket,
    each_gesture_stays_on_the_share_error_of_a_phone: Phone ShareError,
    each_gesture_stays_on_the_tab_list_of_a_phone: Phone TabList,
    each_gesture_stays_on_the_title_menu_of_a_phone: Phone TitleMenu,
    each_gesture_stays_on_the_sidebar_of_a_phone: Phone Sidebar,
    each_gesture_stays_on_the_settings_of_a_desktop: Desktop Settings,
    each_gesture_stays_on_the_search_of_a_desktop: Desktop Search,
    each_gesture_stays_on_the_ticket_window_of_a_desktop: Desktop AcceptTicket,
    each_gesture_stays_on_the_share_error_of_a_desktop: Desktop ShareError,
    each_gesture_stays_on_the_tab_list_of_a_desktop: Desktop TabList,
    each_gesture_stays_on_the_share_ticket_of_a_phone: Phone ShareTicket,
    each_gesture_stays_on_the_share_ticket_of_a_desktop: Desktop ShareTicket,
    each_gesture_stays_on_the_quarantine_of_a_phone: Phone Quarantine,
    each_gesture_stays_on_the_quarantine_of_a_desktop: Desktop Quarantine,
}

macro_rules! fixed_case {
    ($($name:ident: $case:expr,)*) => {$(
        #[test]
        fn $name() {
            case(&$case).unwrap_or_else(|e| panic!("{e}"));
        }
    )*};
}

fixed_case! {
    a_slash_popup_goes_under_the_settings_of_a_phone:
        popup_under(Shape::Phone, Trigger::Slash, Layer::Settings),
    a_slash_popup_goes_under_the_settings_of_a_desktop:
        popup_under(Shape::Desktop, Trigger::Slash, Layer::Settings),
    a_link_popup_goes_under_the_search_of_a_phone:
        popup_under(Shape::Phone, Trigger::Link, Layer::Search),
    a_link_popup_goes_under_the_search_of_a_desktop:
        popup_under(Shape::Desktop, Trigger::Link, Layer::Search),
    search_closed_under_a_share_error_of_a_phone:
        search_closed_under_a_share_error(Shape::Phone),
    search_closed_under_a_share_error_of_a_desktop:
        search_closed_under_a_share_error(Shape::Desktop),
}

macro_rules! row_made_anew {
    ($($name:ident: $shape:ident $when:ident,)*) => {$(
        #[test]
        fn $name() {
            row_made_anew_under_the_settings(Shape::$shape, Anew::$when);
        }
    )*};
}

row_made_anew! {
    a_row_made_anew_under_a_layer_of_a_phone_gets_the_cursor_back: Phone BeforeTheClose,
    a_row_made_anew_under_a_layer_of_a_desktop_gets_the_cursor_back: Desktop BeforeTheClose,
    a_row_made_anew_under_a_layer_of_a_phone_takes_no_letter: Phone BeforeTheGesture,
    a_row_made_anew_under_a_layer_of_a_desktop_takes_no_letter: Desktop BeforeTheGesture,
}

/// What a person picks on a layer that can open a page.
#[derive(Debug, Clone, Copy)]
enum Choice {
    /// A page with lines, in the sidebar.
    OtherPage,
    /// A page without lines, in the sidebar.
    EmptyPage,
    /// The page that is shown, in the sidebar.
    SamePage,
    /// The dimmed area beside the sidebar.
    DimmedArea,
    /// The other tab, in the tab list; on a phone through the title menu.
    OtherTab,
}

impl Booted {
    fn all_blocks(&self) -> Result<BTreeMap<String, String>, String> {
        let snapshot = self
            .runtime
            .block_on(self.session.block_query().snapshot())
            .map_err(|e| format!("block snapshot: {e:#}"))?;
        Ok(snapshot
            .iter_blocks()
            .map(|b| (b.id.as_str().to_string(), format!("{:?}", b.content)))
            .collect())
    }

    /// The entry of `page` in the open sidebar, not the page behind it.
    fn sidebar_entry(&self, page: &str) -> Result<String, String> {
        let scrim = self.element(holon_frontend::geometry::OVERLAY_SCRIM_ID)?;
        let uri = format!("block:{page}");
        self.bounds
            .all_elements()
            .into_iter()
            .find(|(_, i)| {
                i.entity_id.as_deref() == Some(uri.as_str())
                    && i.has_visible_area()
                    && i.x + i.width <= scrim.x + 1.0
            })
            .map(|(id, _)| id)
            .ok_or_else(|| format!("the sidebar shows no entry of {page}"))
    }

    fn pick_the_other_tab(&mut self) -> Result<(), String> {
        self.open(Layer::TabList)?;
        let (id, _) = self
            .bounds
            .all_elements()
            .into_iter()
            .find(|(_, i)| &*i.widget_type == "tab_list_row")
            .ok_or("the tab list shows no other tab")?;
        self.tap(&id)?;
        self.rest_after(Layer::TabList)
    }

    /// A chosen page comes after some pictures.
    fn rest_after(&mut self, layer: Layer) -> Result<(), String> {
        for _ in 0..MAX_PAINTS / 2 {
            self.repaint();
        }
        if self.is_open(layer) {
            return Err(format!("{layer:?} is still open after the choice"));
        }
        Ok(())
    }
}

/// A letter typed after a choice on a layer goes where a person expects it.
/// Fixed cases, no drawn acts: after a choice the page is another one, which
/// the acts of a drawn case do not know.
fn choose(shape: Shape, choice: Choice) -> Result<(), String> {
    let mut booted = boot(&Case {
        shape,
        kinds: vec![RowKind::Line],
        cursor: None,
        popup: None,
        acts: Vec::new(),
    });
    let verdict = (|| {
        if let Choice::OtherTab = choice {
            let services: Arc<dyn BuilderServices> = booted.engine.clone();
            services.dispatch_intent(holon_frontend::operations::OperationIntent::new(
                "navigation".into(),
                "open_tab".into(),
                [
                    (
                        "region".to_string(),
                        holon_api::Value::String("main".into()),
                    ),
                    (
                        "block_id".to_string(),
                        holon_api::Value::String(format!("block:{OTHER_PAGE}")),
                    ),
                ]
                .into_iter()
                .collect(),
            ));
            booted.settle();
            booted.pick_the_other_tab()?;
        }
        let cursor = put_cursor(&mut booted, 2)?;
        match choice {
            Choice::OtherTab => booted.pick_the_other_tab()?,
            Choice::DimmedArea => {
                booted.open(Layer::Sidebar)?;
                let at = booted.outside(Layer::Sidebar, (50, 50));
                touch_tap(&mut booted.app, booted.rebind.window(), at);
                booted.settle();
                booted.rest_after(Layer::Sidebar)?;
            }
            Choice::OtherPage | Choice::EmptyPage | Choice::SamePage => {
                booted.open(Layer::Sidebar)?;
                let page = match choice {
                    Choice::OtherPage => OTHER_PAGE.to_string(),
                    Choice::EmptyPage => sidebar_page(0),
                    _ => PAGE.to_string(),
                };
                let entry = booted.sidebar_entry(&page)?;
                booted.tap(&entry)?;
                booted.rest_after(Layer::Sidebar)?;
            }
        }
        let before = booted.all_blocks()?;
        booted.type_letter("z");
        let mut after = booted.all_blocks()?;
        if !matches!(choice, Choice::OtherTab | Choice::SamePage) {
            booted.wait_for_letter(&mut || {
                after = booted.all_blocks().unwrap();
                after != before
            });
        }
        let changed: Vec<&String> = after
            .iter()
            .filter(|(id, text)| before.get(*id) != Some(*text))
            .map(|(id, _)| id)
            .collect();
        let lands = match choice {
            // A row of the page left behind never gets it; switching tabs
            // places no cursor.
            Choice::OtherTab => changed.iter().all(|id| !is_row(id)),
            // The first line of the chosen page has the cursor.
            Choice::OtherPage => changed == [&format!("block:{OTHER_PAGE}-0")],
            // The empty page gets its first line.
            Choice::EmptyPage => changed.len() == 1 && !before.contains_key(changed[0]),
            // The page opens anew with the cursor in its first line; the letter
            // is lost when that line is not drawn. No other line gets it.
            Choice::SamePage => changed.iter().all(|id| *id == "block:layers-row-0"),
            Choice::DimmedArea => changed == [&cursor],
        };
        if !lands {
            return Err(format!(
                "after {choice:?} from {cursor} a letter changed {:?}",
                changed
                    .iter()
                    .map(|id| format!("{id} {:?} -> {:?}", before.get(*id), after[*id]))
                    .collect::<Vec<_>>()
            ));
        }
        Ok(())
    })();
    booted.shutdown();
    verdict
}

macro_rules! a_letter_after_a_choice {
    ($($name:ident: $shape:ident $choice:ident,)*) => {$(
        #[test]
        fn $name() {
            choose(Shape::$shape, Choice::$choice).unwrap_or_else(|e| panic!("{e}"));
        }
    )*};
}

a_letter_after_a_choice! {
    a_letter_after_another_page_in_the_sidebar_goes_to_its_first_line: Phone OtherPage,
    a_letter_after_an_empty_page_in_the_sidebar_starts_its_first_line: Phone EmptyPage,
    a_letter_after_the_same_page_in_the_sidebar_reaches_no_line_behind_it: Phone SamePage,
    a_letter_after_the_dimmed_area_goes_into_the_row_with_the_cursor: Phone DimmedArea,
    a_letter_after_another_tab_of_a_phone_leaves_the_rows_behind: Phone OtherTab,
    a_letter_after_another_tab_of_a_desktop_leaves_the_rows_behind: Desktop OtherTab,
}

#[test]
fn what_a_person_does_on_a_layer_leaves_the_page_as_it_is() {
    let mut runner = TestRunner::new(Config {
        cases: cases_or("PROPTEST_CASES", 4),
        max_shrink_iters: 12,
        failure_persistence: None,
        ..Config::default()
    });
    POPUPS_UNDER_A_LAYER.store(0, Ordering::Relaxed);
    TWO_LAYERS.store(0, Ordering::Relaxed);
    LETTERS_AFTER_ANEW.store(0, Ordering::Relaxed);
    if let Err(e) = runner.run(&case_strategy(), |c| case(&c).map_err(TestCaseError::fail)) {
        panic!("{e}");
    }
    let popups = POPUPS_UNDER_A_LAYER.load(Ordering::Relaxed);
    let two = TWO_LAYERS.load(Ordering::Relaxed);
    let anew = LETTERS_AFTER_ANEW.load(Ordering::Relaxed);
    eprintln!(
        "drawn: {popups} layers over a popup, {two} times two layers at once, \
         {anew} letters into a row made anew"
    );
    assert!(
        popups > 0 && two > 0,
        "the drawn cases reached {popups} layers over a popup and {two} times two layers"
    );
}
