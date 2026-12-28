//! A press on any row opens that row's editor menu, and a tap on its items
//! acts on that row, in a REAL window over a REAL booted session with the share
//! backend.
//!
//! Drawn: the window shape and a sequence of steps: taps on rows (the caret
//! moves there), taps on no row, and presses (a held finger through the
//! gpui-mobile classifier, or a mouse right click) on a row where the window
//! paints it — its editor with the caret, its read-only text without — each
//! followed by a tap on a menu item where the window painted it (its
//! `editor-menu-*` tracker). After a press:
//! - only the pressed row's menu items are painted;
//! - Copy block ID: the clipboard holds the row's bare id;
//! - Share subtree…: the ticket modal is open, no share error, and the row now
//!   hangs under the ticket's mount block.
//!
//! After every step no editor menu is painted and no right click waits for an
//! editor to mount.
//!
//! Run: `cargo test -p holon-gpui --features pbt --test main
//! touch_context_menu_windowed:: -- --test-threads=1`
//! ⚠ `--test-threads=1` mandatory (gpui `HeadlessAppContext` is not
//! parallel-safe).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;

use gpui::AssetSource;
use gpui::HeadlessAppContext;
use gpui::Pixels;
use gpui::Point;
use holon_api::EntityUri;
use holon_frontend::FrontendSession;
use holon_frontend::geometry::ElementInfo;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::reactive::ReactiveEngine;
use holon_frontend::row_origin::RowOrigin;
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
use crate::pbt_harness::touch::touch_long_press;
use crate::pbt_harness::touch::touch_tap;
use crate::pbt_harness::windowed_wide::real_text_system;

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

/// How the row is pressed for its menu.
#[derive(Debug, Clone, Copy)]
enum Press {
    /// A finger held still (`touch_long_press`): the phone.
    Finger,
    /// A plain right click of the mouse: the desktop.
    Mouse,
}

#[derive(Debug, Clone, Copy)]
enum Aside {
    /// The empty input line that ends the page.
    EmptyLine,
    /// Below the empty input line.
    BelowTheLines,
}

#[derive(Debug, Clone, Copy)]
enum Step {
    /// A tap on the row where it is painted: the caret moves there.
    Tap(usize),
    /// A tap on no stored row, with the menu of the row `menu` open if it
    /// names one. On the empty line it starts a line, which goes when the
    /// caret leaves it empty.
    TapAside { place: Aside, menu: Option<usize> },
    /// A press on the row where it is painted (its editor with the caret, its
    /// read-only text without), then a tap on `item` in the menu.
    Press {
        row: usize,
        press: Press,
        item: Item,
    },
    /// A mouse right click on `row` and, before the window paints again, a
    /// click on `then`: the caret moves to `then` before `row`'s editor
    /// renders, so no menu opens. A drawn row with the caret gives way to a
    /// third row.
    RightClickThenClick { row: usize, then: usize },
}

#[derive(Debug, Clone)]
struct Case {
    shape: Shape,
    steps: Vec<Step>,
}

fn press_strategy() -> impl Strategy<Value = Press> {
    prop_oneof![Just(Press::Finger), Just(Press::Mouse)]
}

/// Share subtree moves the row under a mount and refuses a second share, so
/// only the last press of a case may draw it.
fn case_strategy() -> impl Strategy<Value = Case> {
    let step = prop_oneof![
        (0..ROWS.len()).prop_map(Step::Tap),
        (
            prop_oneof![Just(Aside::EmptyLine), Just(Aside::BelowTheLines)],
            prop::option::of(0..ROWS.len()),
        )
            .prop_map(|(place, menu)| Step::TapAside { place, menu }),
        (0..ROWS.len(), 1..ROWS.len()).prop_map(|(row, offset)| {
            Step::RightClickThenClick {
                row,
                then: (row + offset) % ROWS.len(),
            }
        }),
        (0..ROWS.len(), press_strategy()).prop_map(|(row, press)| Step::Press {
            row,
            press,
            item: Item::CopyBlockId,
        }),
    ];
    let last = (
        0..ROWS.len(),
        press_strategy(),
        prop_oneof![Just(Item::CopyBlockId), Just(Item::ShareSubtree)],
    )
        .prop_map(|(row, press, item)| Step::Press { row, press, item });
    (
        prop_oneof![Just(Shape::Phone), Just(Shape::Desktop)],
        prop::collection::vec(step, 0..5),
        last,
    )
        .prop_map(|(shape, mut steps, last)| {
            steps.push(last);
            Case { shape, steps }
        })
}

fn static_examples() -> Vec<Case> {
    vec![
        // A row with a child, pressed with its caret: the shared subtree is
        // more than one block.
        Case {
            shape: Shape::Phone,
            steps: vec![
                Step::Tap(0),
                Step::Press {
                    row: 0,
                    press: Press::Finger,
                    item: Item::ShareSubtree,
                },
            ],
        },
        // The caret in one row, a long press on another.
        Case {
            shape: Shape::Phone,
            steps: vec![
                Step::Tap(0),
                Step::Press {
                    row: 2,
                    press: Press::Finger,
                    item: Item::CopyBlockId,
                },
            ],
        },
        // A row whose editor is cached, pressed, and the caret moved to
        // another row before that editor paints: no menu, no arm left; a
        // later press on it still opens its menu.
        Case {
            shape: Shape::Phone,
            steps: vec![
                Step::Tap(1),
                Step::Tap(3),
                Step::RightClickThenClick { row: 1, then: 0 },
                Step::Press {
                    row: 1,
                    press: Press::Finger,
                    item: Item::CopyBlockId,
                },
            ],
        },
        // The menu of a row open, then a tap on the empty line and one below.
        Case {
            shape: Shape::Phone,
            steps: vec![
                Step::TapAside {
                    place: Aside::EmptyLine,
                    menu: Some(3),
                },
                Step::TapAside {
                    place: Aside::BelowTheLines,
                    menu: Some(3),
                },
                Step::TapAside {
                    place: Aside::EmptyLine,
                    menu: None,
                },
            ],
        },
        // The desktop: a right click on a row while no row has the caret,
        // then on another after a click on no row, then a share.
        Case {
            shape: Shape::Desktop,
            steps: vec![
                Step::Press {
                    row: 1,
                    press: Press::Mouse,
                    item: Item::CopyBlockId,
                },
                Step::TapAside {
                    place: Aside::BelowTheLines,
                    menu: None,
                },
                Step::RightClickThenClick { row: 2, then: 0 },
                Step::Press {
                    row: 3,
                    press: Press::Mouse,
                    item: Item::CopyBlockId,
                },
                Step::Press {
                    row: 1,
                    press: Press::Finger,
                    item: Item::ShareSubtree,
                },
            ],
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
    /// The blocks in the store before the first step.
    seeded: usize,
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

    fn stored_blocks(&self) -> Result<usize, String> {
        let snapshot = self
            .runtime
            .block_on(self.session.block_query().snapshot())
            .map_err(|e| format!("block snapshot: {e:#}"))?;
        Ok(snapshot.iter_blocks().count())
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

    /// The row `uri` where the window paints it: its editor with the caret,
    /// its read-only text without.
    fn painted_row(&self, uri: &str) -> Result<ElementInfo, String> {
        self.row_widget(uri, "editable_text")
            .or_else(|| self.row_widget(uri, "rendered_text"))
            .ok_or_else(|| {
                format!(
                    "the outline paints no row {uri}; painted: {:?}",
                    self.painted_ids()
                )
            })
    }

    /// The empty input line: an editor while the caret is in it, else a button.
    fn empty_line(&self) -> Result<ElementInfo, String> {
        let uri = RowOrigin::creation_placeholder_id(&EntityUri::block(PAGE));
        self.row_widget(&uri, "editable_text")
            .or_else(|| self.row_widget(&uri, "selectable"))
            .ok_or_else(|| {
                format!(
                    "the page paints no empty line {uri}; painted: {:?}",
                    self.painted_ids()
                )
            })
    }

    fn aside(&self, place: Aside) -> Result<Point<Pixels>, String> {
        let line = self.empty_line()?;
        match place {
            Aside::EmptyLine => Ok(gpui::point(
                gpui::px(line.x + 10.0),
                gpui::px(line.y + line.height / 2.0),
            )),
            Aside::BelowTheLines => self.below(&line),
        }
    }

    /// A point below `line`, on no row.
    fn below(&self, line: &ElementInfo) -> Result<Point<Pixels>, String> {
        let p = gpui::point(
            gpui::px(line.x + 10.0),
            gpui::px(line.y + line.height + 24.0),
        );
        if let Some((id, _)) = self.bounds.all_elements().into_iter().find(|(_, info)| {
            matches!(info.widget_type.as_ref(), "editable_text" | "rendered_text")
                && info.has_visible_area()
                && f32::from(p.x) >= info.x
                && f32::from(p.x) < info.x + info.width
                && f32::from(p.y) >= info.y
                && f32::from(p.y) < info.y + info.height
        }) {
            return Err(format!(
                "the point {p:?} below the rows lies on the row widget {id}"
            ));
        }
        Ok(p)
    }

    fn editor_menu_items(&self) -> Vec<String> {
        self.bounds
            .all_elements()
            .into_iter()
            .filter(|(id, info)| id.starts_with("editor-menu-") && info.has_visible_area())
            .map(|(id, _)| id)
            .collect()
    }

    fn pending_menu_row(&mut self) -> Option<EntityUri> {
        self.app
            .update(|cx| holon_gpui::editor_menu::pending_row(cx))
    }

    fn right_click(&mut self, at: Point<Pixels>) {
        self.mouse_clicks(&[(gpui::MouseButton::Right, at)]);
    }

    /// Mouse clicks dispatched in one window update: the window does not paint
    /// between them.
    fn mouse_clicks(&mut self, clicks: &[(gpui::MouseButton, Point<Pixels>)]) {
        let window = self.rebind.window();
        self.app.update(|cx| {
            window
                .update(cx, |_, win, cx| {
                    for &(button, position) in clicks {
                        win.dispatch_event(
                            gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                                button,
                                position,
                                modifiers: gpui::Modifiers::default(),
                                click_count: 1,
                                first_mouse: false,
                            }),
                            cx,
                        );
                        win.dispatch_event(
                            gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                                button,
                                position,
                                modifiers: gpui::Modifiers::default(),
                                click_count: 1,
                            }),
                            cx,
                        );
                    }
                })
                .unwrap_or_else(|e| panic!("mouse click: the window is gone: {e}"));
        });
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
    let mut set = ComponentSet::full_headless();
    // The apps save typed text through operations; the cell that
    // `full_headless` implies is not in them.
    set.wiring.editor_leg = EditorLeg::Dispatch;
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
    let mut booted = Booted {
        app,
        bundle,
        session,
        engine,
        bounds,
        rebind,
        runtime,
        seeded: 0,
    };
    booted.settle();
    booted.seeded = booted.stored_blocks().expect("the seeded blocks");
    booted
}

fn point(info: &ElementInfo) -> Point<Pixels> {
    let (x, y) = info.center();
    gpui::point(gpui::px(x), gpui::px(y))
}

fn press(booted: &mut Booted, row: usize, press: Press, item: Item) -> Result<(), String> {
    let id = ROWS[row];
    let uri = EntityUri::block(id).to_string();
    let window = booted.rebind.window();
    let target = booted.painted_row(&uri)?;
    let had_caret = target.widget_type.as_ref() == "editable_text";

    booted.set_clipboard(CLIPBOARD_BEFORE);
    let (modal, _) = booted.share_state();
    if modal.is_some() {
        return Err("the share modal is open before any share".into());
    }

    match press {
        Press::Finger => touch_long_press(&mut booted.app, window, point(&target)),
        Press::Mouse => booted.right_click(point(&target)),
    }
    booted.settle();
    let menu = booted.editor_menu_items();
    let tracker = item.tracker(&uri);
    let painted = booted
        .bounds
        .element_info(&tracker)
        .filter(|i| i.has_visible_area())
        .ok_or_else(|| {
            format!(
                "a {press:?} press on row {uri} (caret on it before: {had_caret}) opened no \
                 context menu: {tracker} is not painted; editor menu items painted: {menu:?}"
            )
        })?;
    if let Some(other) = menu.iter().find(|m| !m.ends_with(&format!("-{uri}"))) {
        return Err(format!(
            "a {press:?} press on row {uri} painted the menu item {other} of another row"
        ));
    }
    touch_tap(&mut booted.app, window, point(&painted));
    booted.settle();

    match item {
        Item::CopyBlockId => {
            let got = booted.clipboard();
            if got.as_deref() != Some(id) {
                return Err(format!(
                    "Copy block ID on row {uri} left {got:?} on the clipboard, not the bare id \
                     {id:?}"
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
                     under {parent}: the share is not of the pressed row",
                    ticket.mount_block_id
                ));
            }
        }
    }
    Ok(())
}

fn step(booted: &mut Booted, step: Step) -> Result<(), String> {
    let window = booted.rebind.window();
    match step {
        Step::Tap(row) => {
            let uri = EntityUri::block(ROWS[row]).to_string();
            let at = point(&booted.painted_row(&uri)?);
            touch_tap(&mut booted.app, window, at);
            booted.settle();
        }
        Step::TapAside { place, menu } => {
            if let Some(row) = menu {
                let uri = EntityUri::block(ROWS[row]).to_string();
                let at = point(&booted.painted_row(&uri)?);
                booted.right_click(at);
                booted.settle();
                if booted.editor_menu_items().is_empty() {
                    return Err(format!("a right click on row {uri} opened no menu"));
                }
            }
            let at = booted.aside(place)?;
            touch_tap(&mut booted.app, window, at);
            booted.settle();
            let open = booted.editor_menu_items();
            if !open.is_empty() {
                return Err(format!("a tap {place:?} left the menu open: {open:?}"));
            }
            if matches!(place, Aside::EmptyLine) {
                let started = booted.stored_blocks()?;
                if started != booted.seeded + 1 {
                    return Err(format!(
                        "a tap on the empty line left {started} blocks, of {} seeded",
                        booted.seeded
                    ));
                }
                let first = EntityUri::block(ROWS[0]).to_string();
                let at = point(&booted.painted_row(&first)?);
                touch_tap(&mut booted.app, window, at);
                booted.settle();
            }
            let left = booted.stored_blocks()?;
            if left != booted.seeded {
                return Err(format!(
                    "a tap {place:?} left {left} blocks, of {} seeded",
                    booted.seeded
                ));
            }
        }
        Step::Press {
            row,
            press: p,
            item,
        } => press(booted, row, p, item)?,
        Step::RightClickThenClick { row, then } => {
            // The step is about two rows without an editor: a press on the row
            // with the caret opens its menu at once, and a click on it moves
            // no focus. The row with the caret, if drawn, gives way to a third.
            let has_caret = |r: usize| {
                booted
                    .row_widget(&EntityUri::block(ROWS[r]).to_string(), "editable_text")
                    .is_some()
            };
            let third = (0..ROWS.len())
                .find(|r| *r != row && *r != then)
                .expect("four rows hold a third");
            let row = if has_caret(row) { third } else { row };
            let then = if has_caret(then) { third } else { then };
            let uri = EntityUri::block(ROWS[row]).to_string();
            let then_uri = EntityUri::block(ROWS[then]).to_string();
            let pressed = point(&booted.painted_row(&uri)?);
            let tapped = point(&booted.painted_row(&then_uri)?);
            booted.mouse_clicks(&[
                (gpui::MouseButton::Right, pressed),
                (gpui::MouseButton::Left, tapped),
            ]);
            booted.settle();
            if booted.row_widget(&then_uri, "editable_text").is_none() {
                return Err(format!(
                    "a tap on row {then_uri} right after a press on row {uri} left no caret \
                     on {then_uri}; painted: {:?}",
                    booted.painted_ids()
                ));
            }
        }
    }
    let menu = booted.editor_menu_items();
    if !menu.is_empty() {
        return Err(format!(
            "after the step an editor menu is still painted: {menu:?}"
        ));
    }
    if let Some(row) = booted.pending_menu_row() {
        return Err(format!(
            "after the step a right click still waits for the editor of {row}"
        ));
    }
    Ok(())
}

fn run(booted: &mut Booted, case: &Case) -> Result<(), String> {
    for (n, s) in case.steps.iter().enumerate() {
        step(booted, *s).map_err(|e| format!("step {n} {s:?}: {e}"))?;
    }
    Ok(())
}

/// Boots fresh: a share moves the row under a mount and refuses a second share
/// of it, so no in-window reset gives the next case a clean row.
fn case(case: &Case) -> Result<(), String> {
    let mut booted = boot(case.shape);
    let verdict = run(&mut booted, case);
    booted.shutdown();
    verdict
}

#[test]
fn a_press_on_any_row_opens_that_rows_editor_menu_and_its_items_act_on_it() {
    for (n, c) in static_examples().iter().enumerate() {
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
    if let Err(e) = runner.run(&case_strategy(), |c| case(&c).map_err(TestCaseError::fail)) {
        panic!("{e}");
    }
}
