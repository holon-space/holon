//! A tap into a line that can be edited asks the system for the soft keyboard,
//! also when the line has the caret already: the system's back key closes the
//! keyboard and leaves the focus where it was. No act other than a tap or a
//! cursor that comes into a line (Enter, the closing search, a jump from the
//! search) asks for it.
//!
//! Drawn: sequences of acts on the phone-shaped outline of the action-bar rig,
//! with the window active: finger taps into a line, a long press on the caret
//! line followed by a tap beside its menu, a tap on no line, a finger scroll
//! that starts on a line, an outside edit of a line, the system reporting the
//! keyboard open or closed (the back key, a late answer), the window going to
//! the background and back, a letter from a hardware keyboard, a tap on the
//! page title (a line without an editor), the phone turning and back, and the
//! search: opened with its button, the back key maybe, a tap into its field,
//! closed with a tap beside it, Enter after a tap into a line, and a jump from
//! the search to the page of the outline.
//!
//! Oracle, read from `keyboard_show_requests` / `keyboard_hide_requests` after
//! each act, with every deferred hide run out:
//! - K1: a tap into a line raises at least one show request, and no hide
//!   follows it;
//! - a cursor that comes into a line with Enter or a jump raises a show and no
//!   hide: see [`Act::Enter`], [`Act::Jump`];
//! - K2: every other act raises none;
//! - K3: a report from the system raises neither a show nor a hide;
//! - turning the phone raises neither a show nor a hide;
//! - the search: see [`Act::Search`].
//!
//! Run: `cargo nextest run -p holon-gpui --test main --features holon-gpui/pbt
//! soft_keyboard_tap_windowed::`

use gpui::AppContext;
use gpui::IntoElement;
use gpui::Pixels;
use gpui::Point;
use holon_api::EntityUri;
use holon_frontend::geometry::ElementInfo;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::user_driver::UserDriver;
use holon_gpui::search_ui::hit_row_id;
use holon_gpui::search_ui::hit_subtitle_id;
use holon_gpui::soft_keyboard;
use holon_integration_tests::pbt::composed::case_budget::cases_or;
use holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_CONTENT;
use holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_ID;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use crate::action_bar_windowed::Fixture;
use crate::action_bar_windowed::PHONE_WINDOW;
use crate::action_bar_windowed::with_action_bar_window;
use crate::pbt_harness::touch::touch_drag;
use crate::pbt_harness::touch::touch_long_press;
use crate::pbt_harness::touch::touch_tap;
use crate::pbt_harness::windowed_wide::resize_window;

/// The rows `graft_displayed_text_tree` puts in the outline.
const ROWS: [&str; 3] = ["parent", "c1", "c2"];
/// In the field of the search, which stands in the middle of the window.
const SEARCH_FIELD_Y: f32 = 110.0;
/// On the backdrop of the search, above its panel.
const BESIDE_SEARCH: (f32, f32) = (5.0, 5.0);

#[derive(Clone, Copy, Debug)]
enum Act {
    /// A finger tap in the middle of the row where the window paints it.
    Tap(usize),
    /// A held finger on the caret line, then a tap on its left end, beside the
    /// menu the press opens. Nothing happens when no line has the caret.
    LongPressCaretLine,
    /// A finger tap below every line.
    TapOffLine,
    /// A finger that lands on a line and drags the outline.
    Scroll,
    /// The row's text changes through the store, not through the window.
    OutsideEdit(usize),
    /// The system reports the keyboard open (`true`) or closed (`false`).
    SystemKeyboard(bool),
    /// Another window comes to the front, then this one again.
    AwayAndBack,
    /// A letter from a hardware keyboard.
    HardwareLetter,
    /// A finger tap on the page title, which has no editor.
    TapTitle,
    /// The window takes the turned size, then its own again.
    Turn,
    /// A tap on the search button, the back key if `back_between`, a tap into
    /// the search field, and a tap beside the search.
    ///
    /// Opening the search is the act of a person who starts a query: it asks
    /// for the keyboard and hides nothing. The back key is a report from the
    /// system (K3). The tap into the field asks (K1). After the close the
    /// keyboard follows the caret: a line that has it again asks anew and no
    /// hide comes, because its focus gain claims a newer generation than the
    /// hide of the search; with no line with the caret a hide comes.
    Search { back_between: bool },
    /// A tap into the row, then Enter: a new line takes the cursor.
    Enter(usize),
    /// The search opened with its button, the title of the page of the outline
    /// typed, and a tap on its hit: the page opens with the cursor in a line.
    Jump,
}

fn act_strategy() -> impl Strategy<Value = Act> {
    prop_oneof![
        3 => (0..ROWS.len()).prop_map(Act::Tap),
        1 => Just(Act::LongPressCaretLine),
        1 => Just(Act::TapOffLine),
        1 => Just(Act::Scroll),
        1 => (0..ROWS.len()).prop_map(Act::OutsideEdit),
        2 => any::<bool>().prop_map(Act::SystemKeyboard),
        1 => Just(Act::AwayAndBack),
        1 => Just(Act::HardwareLetter),
        1 => Just(Act::TapTitle),
        1 => Just(Act::Turn),
        1 => any::<bool>().prop_map(|back_between| Act::Search { back_between }),
        1 => (0..ROWS.len()).prop_map(Act::Enter),
        1 => Just(Act::Jump),
    ]
}

fn static_examples() -> Vec<Vec<Act>> {
    use Act::*;
    vec![
        // The back key, then the same line.
        vec![Tap(1), SystemKeyboard(true), SystemKeyboard(false), Tap(1)],
        // A tap into a line after a tap into another one hides nothing.
        vec![Tap(0), SystemKeyboard(true), Tap(1), Tap(2), Tap(0)],
        // The cursor in a line that Enter made, then the search over it.
        vec![
            Enter(1),
            SystemKeyboard(true),
            Search {
                back_between: false,
            },
        ],
        // A jump with no line with the cursor, and from the caret line.
        vec![Jump],
        vec![Tap(2), SystemKeyboard(true), Jump, Tap(1)],
        // Enter after the back key, and twice in a row.
        vec![
            Tap(1),
            SystemKeyboard(true),
            SystemKeyboard(false),
            Enter(1),
        ],
        vec![Enter(2), Enter(0)],
        // The back key twice, the app in the background and back, the same
        // line.
        vec![
            Tap(1),
            SystemKeyboard(true),
            SystemKeyboard(false),
            SystemKeyboard(false),
            AwayAndBack,
            Tap(1),
        ],
        // A tap while the keyboard closes: the system reports closed after it.
        vec![Tap(2), SystemKeyboard(true), Tap(2), SystemKeyboard(false)],
        // A long press in the caret line opens the menu, not the keyboard.
        vec![Tap(0), SystemKeyboard(true), LongPressCaretLine],
        // A tap on no line, then the same line again.
        vec![Tap(1), TapOffLine, Tap(1)],
        // The acts that must not ask, with the caret in a line.
        vec![
            Tap(1),
            SystemKeyboard(true),
            Scroll,
            OutsideEdit(1),
            OutsideEdit(2),
            HardwareLetter,
            AwayAndBack,
        ],
        // The search over the caret line, the back key in it, then the line.
        vec![
            Tap(1),
            SystemKeyboard(true),
            Search { back_between: true },
            Tap(1),
        ],
        // The search with no line with the caret.
        vec![Search {
            back_between: false,
        }],
        // The phone turns with the keyboard open, then the same line.
        vec![Tap(1), SystemKeyboard(true), Turn, Tap(1)],
        // The title has no editor.
        vec![Tap(1), TapTitle, Tap(1)],
    ]
}

struct Requests {
    show: u64,
    hide: u64,
}

fn requests() -> Requests {
    Requests {
        show: soft_keyboard::keyboard_show_requests(),
        hide: soft_keyboard::keyboard_hide_requests(),
    }
}

/// A window that only takes the front from the window under test.
struct Elsewhere;

impl gpui::Render for Elsewhere {
    fn render(&mut self, _: &mut gpui::Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
        gpui::div()
    }
}

fn row_uri(row: usize) -> String {
    EntityUri::block(ROWS[row]).to_string()
}

fn painted(f: &Fixture<'_>, uri: &str, widget: &str) -> Option<ElementInfo> {
    f.bounds
        .all_elements()
        .into_iter()
        .map(|(_, info)| info)
        .find(|info| {
            info.entity_id.as_deref() == Some(uri)
                && info.widget_type.as_ref() == widget
                && info.has_visible_area()
        })
}

/// The row where the window paints it: its editor with the caret, its text
/// without.
fn painted_row(f: &Fixture<'_>, row: usize) -> Result<ElementInfo, String> {
    let uri = row_uri(row);
    painted(f, &uri, "editable_text")
        .or_else(|| painted(f, &uri, "rendered_text"))
        .ok_or_else(|| format!("the outline paints no row {uri}"))
}

fn caret_line(f: &Fixture<'_>) -> Option<usize> {
    (0..ROWS.len()).find(|&row| painted(f, &row_uri(row), "editable_text").is_some())
}

fn center(info: &ElementInfo) -> Point<Pixels> {
    gpui::point(
        gpui::px(info.x + info.width / 2.0),
        gpui::px(info.y + info.height / 2.0),
    )
}

fn inside(p: Point<Pixels>, info: &ElementInfo) -> bool {
    let (x, y) = (f32::from(p.x), f32::from(p.y));
    x >= info.x && x < info.x + info.width && y >= info.y && y < info.y + info.height
}

fn is_line(info: &ElementInfo) -> bool {
    matches!(
        info.widget_type.as_ref(),
        "editable_text" | "rendered_text" | "selectable"
    ) && info.has_visible_area()
}

/// A point below every painted line, on no line and no button.
fn off_line(f: &Fixture<'_>) -> Result<Point<Pixels>, String> {
    let elements = f.bounds.all_elements();
    let lowest = elements
        .iter()
        .map(|(_, info)| info)
        .filter(|info| is_line(info))
        .max_by(|a, b| (a.y + a.height).total_cmp(&(b.y + b.height)))
        .ok_or("the window paints no line")?;
    let p = gpui::point(
        gpui::px(lowest.x + 10.0),
        gpui::px(lowest.y + lowest.height + 24.0),
    );
    if let Some((id, _)) = elements.iter().find(|(id, info)| {
        inside(p, info)
            && (is_line(info)
                || (info.has_visible_area()
                    && (id.starts_with("op-button-") || id.starts_with("op_button#"))))
    }) {
        return Err(format!("the point {p:?} below the lines lies on {id}"));
    }
    Ok(p)
}

/// The painted h1 of the page title: the least tall box of the page row, so
/// not the outline it heads.
fn title_point(f: &Fixture<'_>) -> Result<Point<Pixels>, String> {
    let uri = EntityUri::block(GRAFT_PAGE_ID).to_string();
    let elements = f.bounds.all_elements();
    let title = elements
        .iter()
        .map(|(_, info)| info)
        .filter(|info| info.entity_id.as_deref() == Some(uri.as_str()) && info.has_visible_area())
        .min_by(|a, b| a.height.total_cmp(&b.height))
        .ok_or_else(|| format!("the window paints no page title {uri}"))?;
    let p = center(title);
    if let Some((id, _)) = elements.iter().find(|(_, info)| {
        is_line(info) && info.entity_id.as_deref() != Some(uri.as_str()) && inside(p, info)
    }) {
        return Err(format!(
            "the point {p:?} of the page title lies on the line {id}"
        ));
    }
    Ok(p)
}

fn search_open(f: &mut Fixture<'_>) -> bool {
    let rebind = f.rebind;
    f.app.update(|cx| rebind.search_modal_open(cx))
}

fn viewport(f: &mut Fixture<'_>) -> (f32, f32) {
    let window = f.window;
    f.app.update(|cx| {
        window
            .update(cx, |_, w, _| {
                let size = w.viewport_size();
                (f32::from(size.width), f32::from(size.height))
            })
            .unwrap_or_else(|e| panic!("the window under test is gone: {e}"))
    })
}

fn at((x, y): (f32, f32)) -> Point<Pixels> {
    gpui::point(gpui::px(x), gpui::px(y))
}

/// Settle the window, then run out every deferred hide, so the counters after
/// an act hold everything the act caused.
fn finish(f: &mut Fixture<'_>) {
    f.settle();
    f.app.advance_clock(soft_keyboard::KEYBOARD_HIDE_GRACE * 2);
    f.app.run_until_parked();
    f.settle();
}

fn activate(f: &mut Fixture<'_>, window: gpui::AnyWindowHandle) {
    f.app.update(|cx| {
        window
            .update(cx, |_, w, _| w.activate_window())
            .unwrap_or_else(|e| panic!("activate a window: it is gone: {e}"))
    });
    f.app.run_until_parked();
    // Focus events come from the drawn frame.
    let under_test = f.window;
    f.app.update(|cx| {
        under_test
            .update(cx, |_, w, _| w.refresh())
            .unwrap_or_else(|e| panic!("the window under test is gone: {e}"))
    });
    finish(f);
}

fn perform(f: &mut Fixture<'_>, act: Act, n: usize) -> Result<(), String> {
    let before = requests();
    let caret_before = caret_line(f);
    match act {
        Act::Tap(row) => tap_line(f, act, n, row, &before, caret_before)?,
        Act::Enter(row) => {
            tap_line(f, act, n, row, &before, caret_before)?;
            let tapped = requests();
            press(f, "enter")?;
            let line = wait_for_cursor_line(f, &row_uri(row))
                .map_err(|e| format!("act {n} {act:?}: Enter in {}: {e}", row_uri(row)))?;
            finish(f);
            came_into_a_line(act, n, &tapped, Some(line))?;
        }
        Act::Jump => jump_to_the_page(f, act, n)?,
        Act::LongPressCaretLine => {
            let Some(row) = caret_before else {
                return Ok(());
            };
            let line = painted_row(f, row)?;
            touch_long_press(f.app, f.window, center(&line));
            finish(f);
            let pressed = requests();
            if pressed.show != before.show {
                return Err(format!(
                    "act {n} {act:?}: a long press in the caret line {} asked for the keyboard \
                     {} times",
                    row_uri(row),
                    pressed.show - before.show
                ));
            }
            let beside = gpui::point(
                gpui::px(line.x + (line.width / 4.0).min(12.0)),
                gpui::px(line.y + line.height / 2.0),
            );
            touch_tap(f.app, f.window, beside);
            finish(f);
            if requests().show == pressed.show {
                return Err(format!(
                    "act {n} {act:?}: a tap into {} beside its menu asked for no keyboard",
                    row_uri(row)
                ));
            }
        }
        Act::TapOffLine => {
            let at = off_line(f)?;
            touch_tap(f.app, f.window, at);
            finish(f);
            let after = requests();
            if after.show != before.show {
                return Err(format!(
                    "act {n} {act:?}: a tap on no line at {at:?} asked for the keyboard"
                ));
            }
        }
        Act::Scroll => {
            let from = center(&painted_row(f, caret_before.unwrap_or(1))?);
            let to = gpui::point(from.x, from.y + gpui::px(80.0));
            touch_drag(f.app, f.window, from, to, 4);
            finish(f);
        }
        Act::OutsideEdit(row) => {
            let rt = f.runtime.clone();
            rt.block_on(
                f.env
                    .update_block_content(ROWS[row], &format!("outside edit {n}")),
            )
            .map_err(|e| format!("act {n} {act:?}: the outside edit failed: {e:#}"))?;
            rt.block_on(f.env.settle());
            finish(f);
        }
        Act::SystemKeyboard(open) => {
            if open {
                f.raise_keyboard();
            } else {
                f.rest_with_bottom_chrome();
            }
            finish(f);
            let after = requests();
            if after.hide != before.hide {
                return Err(format!(
                    "act {n} {act:?}: a report from the system made the app hide the keyboard"
                ));
            }
        }
        Act::AwayAndBack => {
            let elsewhere = f
                .app
                .update(|cx| {
                    cx.open_window(gpui::WindowOptions::default(), |_, cx| {
                        cx.new(|_| Elsewhere)
                    })
                })
                .map_err(|e| format!("act {n} {act:?}: open the other window: {e:#}"))?;
            activate(f, elsewhere.into());
            let under_test = f.window;
            activate(f, under_test);
            f.app.update(|cx| {
                elsewhere
                    .update(cx, |_, w, _| w.remove_window())
                    .unwrap_or_else(|e| panic!("the other window is gone: {e}"))
            });
            finish(f);
        }
        Act::HardwareLetter => {
            let keystroke =
                gpui::Keystroke::parse("x").map_err(|e| format!("parse the letter: {e:#}"))?;
            let window = f.window;
            f.app.update(|cx| {
                window
                    .update(cx, |_, w, cx| w.dispatch_keystroke(keystroke, cx))
                    .unwrap_or_else(|e| panic!("the window under test is gone: {e}"))
            });
            finish(f);
        }
        Act::TapTitle => {
            let p = title_point(f)?;
            touch_tap(f.app, f.window, p);
            finish(f);
        }
        Act::Turn => {
            let (width, height) = viewport(f);
            resize_window(f.app, f.window, height, width);
            finish(f);
            resize_window(f.app, f.window, width, height);
            finish(f);
            if requests().hide != before.hide {
                return Err(format!(
                    "act {n} {act:?}: turning the phone made the app hide the keyboard"
                ));
            }
        }
        Act::Search { back_between } => {
            let button = f
                .bounds
                .element_info("search-open")
                .ok_or_else(|| format!("act {n} {act:?}: the window paints no search button"))?;
            touch_tap(f.app, f.window, at(button.center()));
            finish(f);
            if !search_open(f) {
                return Err(format!(
                    "act {n} {act:?}: the search button opened no search"
                ));
            }
            let opened = requests();
            if opened.show == before.show || opened.hide != before.hide {
                return Err(format!(
                    "act {n} {act:?}: opening the search must ask for the keyboard and hide \
                     nothing: {} shows, {} hides",
                    opened.show - before.show,
                    opened.hide - before.hide
                ));
            }
            if back_between {
                f.rest_with_bottom_chrome();
                finish(f);
                let back = requests();
                if back.show != opened.show || back.hide != opened.hide {
                    return Err(format!(
                        "act {n} {act:?}: the back key over the search made the app ask or hide"
                    ));
                }
            }
            let field = requests();
            let (width, _) = viewport(f);
            touch_tap(f.app, f.window, at((width / 2.0, SEARCH_FIELD_Y)));
            finish(f);
            let tapped = requests();
            if tapped.show == field.show {
                return Err(format!(
                    "act {n} {act:?}: a tap into the search field asked for no keyboard"
                ));
            }
            if tapped.hide != field.hide {
                return Err(format!(
                    "act {n} {act:?}: a tap into the search field was followed by {} hides",
                    tapped.hide - field.hide
                ));
            }
            if !search_open(f) {
                return Err(format!(
                    "act {n} {act:?}: the tap into the search field closed it"
                ));
            }
            touch_tap(f.app, f.window, at(BESIDE_SEARCH));
            finish(f);
            if search_open(f) {
                return Err(format!(
                    "act {n} {act:?}: a tap beside the search left it open"
                ));
            }
            let closed = requests();
            match cursor_line(f) {
                Some(line) if closed.show == tapped.show || closed.hide != tapped.hide => {
                    return Err(format!(
                        "act {n} {act:?}: the search closed and {} has the caret again, but the \
                         app asked {} times and hid {} times",
                        line,
                        closed.show - tapped.show,
                        closed.hide - tapped.hide
                    ));
                }
                None if closed.hide == tapped.hide => {
                    return Err(format!(
                        "act {n} {act:?}: the search closed, no line has the caret, and no hide \
                         came"
                    ));
                }
                _ => {}
            }
        }
    }
    let after = requests();
    let is_tap = matches!(
        act,
        Act::Tap(_) | Act::LongPressCaretLine | Act::Search { .. } | Act::Enter(_) | Act::Jump
    );
    if !is_tap && after.show != before.show {
        return Err(format!(
            "act {n} {act:?}: no tap, but the app asked for the keyboard {} times (caret \
             before: {:?}, after: {:?})",
            after.show - before.show,
            caret_before.map(row_uri),
            caret_line(f).map(row_uri)
        ));
    }
    Ok(())
}

/// Whether something on the page has the focus of the window.
fn page_has_focus(f: &mut Fixture<'_>) -> bool {
    let window = f.window;
    f.app.update(|cx| {
        window
            .update(cx, |_, w, cx| w.focused(cx).is_some())
            .unwrap_or_else(|e| panic!("the window under test is gone: {e}"))
    })
}

fn press(f: &mut Fixture<'_>, keys: &str) -> Result<(), String> {
    let keystroke = gpui::Keystroke::parse(keys).map_err(|e| format!("parse {keys:?}: {e:#}"))?;
    let window = f.window;
    f.app.update(|cx| {
        window
            .update(cx, |_, w, cx| w.dispatch_keystroke(keystroke, cx))
            .unwrap_or_else(|e| panic!("the window under test is gone: {e}"))
    });
    finish(f);
    Ok(())
}

/// The line drawn with its editor, of any row of the page.
fn editor_line(f: &Fixture<'_>) -> Option<String> {
    f.bounds
        .all_elements()
        .into_iter()
        .map(|(_, info)| info)
        .find(|info| info.widget_type.as_ref() == "editable_text" && info.has_visible_area())
        .and_then(|info| info.entity_id.as_deref().map(str::to_string))
}

/// The engine's focused block: the cursor, also where the drawing shows no
/// editor for it.
fn engine_caret(f: &Fixture<'_>) -> Option<String> {
    f.env
        .reactive_engine
        .get()
        .expect("reactive engine after start_app")
        .ui_state()
        .focused_block()
        .map(|caret| caret.to_string())
}

/// The line with the cursor: the one drawn with its editor, else the engine's
/// focused block while the window focus is on the page. The page title has no
/// editor, so a cursor on it is in no line.
fn cursor_line(f: &mut Fixture<'_>) -> Option<String> {
    if let Some(line) = editor_line(f) {
        return Some(line);
    }
    let page = EntityUri::block(GRAFT_PAGE_ID).to_string();
    engine_caret(f).filter(|caret| *caret != page && page_has_focus(f))
}

/// How long the line the engine names as the cursor may take to get an editor
/// that holds the window focus.
const CURSOR_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// Waits until the engine names a line other than `other` as the cursor and
/// that line has a drawn editor with the window focus; returns the line. Past
/// the deadline the message names both: the line the engine names, and its
/// editor and who holds the window focus.
fn wait_for_cursor_line(f: &mut Fixture<'_>, other: &str) -> Result<String, String> {
    let deadline = std::time::Instant::now() + CURSOR_DEADLINE;
    loop {
        let caret = engine_caret(f).filter(|caret| caret != other);
        let editor = match caret.as_deref() {
            Some(line) => painted(f, line, "editable_text"),
            None => None,
        };
        if let (Some(line), Some(true)) = (&caret, editor.as_ref().and_then(|e| e.focused)) {
            return Ok(line.clone());
        }
        if std::time::Instant::now() >= deadline {
            let editor = match editor {
                Some(e) => format!(
                    "is drawn at ({}, {}, {}x{}) with focused: {:?}",
                    e.x, e.y, e.width, e.height, e.focused
                ),
                None => "is not drawn".to_string(),
            };
            let holders = focused_editors(f);
            let window_focus = page_has_focus(f);
            return Err(format!(
                "within {CURSOR_DEADLINE:?} the line the engine names as the cursor ({caret:?}, \
                 other than {other}) got no editor with the window focus: its editor {editor}; \
                 drawn editors with the window focus: {holders:?} (the window has a focus: \
                 {window_focus}); {}",
                lines_and_caret(f)
            ));
        }
        f.settle();
    }
}

/// The lines whose drawn editor holds the window focus.
fn focused_editors(f: &Fixture<'_>) -> Vec<String> {
    f.bounds
        .all_elements()
        .into_iter()
        .filter(|(_, info)| {
            info.widget_type.as_ref() == "editable_text" && info.focused == Some(true)
        })
        .map(|(id, info)| format!("{id} {:?}", info.entity_id))
        .collect()
}

/// Each painted line (id, widget, box) and the engine's focused block, for a
/// message; no text.
fn lines_and_caret(f: &Fixture<'_>) -> String {
    let lines: Vec<String> = f
        .bounds
        .all_elements()
        .into_iter()
        .filter(|(_, info)| matches!(info.widget_type.as_ref(), "editable_text" | "rendered_text"))
        .map(|(id, info)| {
            format!(
                "{id} {} {:?} ({}, {}, {}x{}) focused: {:?}",
                info.widget_type,
                info.entity_id,
                info.x,
                info.y,
                info.width,
                info.height,
                info.focused
            )
        })
        .collect();
    format!(
        "painted lines: {lines:?}; engine caret: {:?}",
        engine_caret(f)
    )
}

fn painted_rows(f: &Fixture<'_>) -> Vec<String> {
    (0..ROWS.len())
        .filter(|&row| painted_row(f, row).is_ok())
        .map(row_uri)
        .collect()
}

/// A tap into `row` asks for the keyboard, and no hide follows it.
fn tap_line(
    f: &mut Fixture<'_>,
    act: Act,
    n: usize,
    row: usize,
    before: &Requests,
    caret_before: Option<usize>,
) -> Result<(), String> {
    let at = center(&painted_row(f, row)?);
    touch_tap(f.app, f.window, at);
    finish(f);
    let after = requests();
    if after.show == before.show {
        return Err(format!(
            "act {n} {act:?}: a tap into {} (caret before: {:?}) asked for no keyboard",
            row_uri(row),
            caret_before.map(row_uri)
        ));
    }
    if after.hide != before.hide {
        return Err(format!(
            "act {n} {act:?}: a tap into {} (caret before: {:?}, after: {:?}) was followed by {} \
             hides",
            row_uri(row),
            caret_before.map(row_uri),
            caret_line(f).map(row_uri),
            after.hide - before.hide
        ));
    }
    Ok(())
}

/// The cursor came into `line` since `from`: the app asked for the keyboard and
/// hid nothing.
fn came_into_a_line(
    act: Act,
    n: usize,
    from: &Requests,
    line: Option<String>,
) -> Result<(), String> {
    let now = requests();
    let (asked, hid) = (now.show - from.show, now.hide - from.hide);
    if asked == 0 || hid != 0 {
        return Err(format!(
            "act {n} {act:?}: the cursor came into {line:?}, but the app asked {asked} times and \
             hid {hid} times"
        ));
    }
    Ok(())
}

/// Types `text` into the field that has the focus.
fn type_text(f: &mut Fixture<'_>, text: &str) -> Result<(), String> {
    let rt = f.runtime.clone();
    for ch in text.chars() {
        let key = match ch {
            ' ' => "space".to_string(),
            ch => ch.to_string(),
        };
        rt.block_on(f.driver.send_raw_keystroke(&key, &[]))
            .map_err(|e| format!("type {key:?}: {e:#}"))?;
    }
    finish(f);
    Ok(())
}

/// The hit row of the search that names the page of the outline.
fn page_hit(f: &Fixture<'_>) -> Result<ElementInfo, String> {
    let page = EntityUri::block(GRAFT_PAGE_ID).to_string();
    let mut names = Vec::new();
    for i in 0.. {
        let Some(row) = f
            .bounds
            .element_info(&hit_row_id(i))
            .filter(|row| row.has_visible_area())
        else {
            break;
        };
        let name = f
            .bounds
            .element_info(&hit_subtitle_id(i))
            .and_then(|subtitle| subtitle.displayed_text)
            .map(|text| text.to_string());
        if name.as_deref() == Some(page.as_str()) {
            return Ok(row);
        }
        names.push(name);
    }
    Err(format!(
        "no hit of the search names {page}; hits: {names:?}"
    ))
}

fn jump_to_the_page(f: &mut Fixture<'_>, act: Act, n: usize) -> Result<(), String> {
    let button = f
        .bounds
        .element_info("search-open")
        .ok_or_else(|| format!("act {n} {act:?}: the window paints no search button"))?;
    touch_tap(f.app, f.window, at(button.center()));
    finish(f);
    if !search_open(f) {
        return Err(format!(
            "act {n} {act:?}: the search button opened no search"
        ));
    }
    type_text(f, GRAFT_PAGE_CONTENT).map_err(|e| format!("act {n} {act:?}: {e}"))?;
    let hit = page_hit(f).map_err(|e| format!("act {n} {act:?}: {e}"))?;
    let typed = requests();
    touch_tap(f.app, f.window, at(hit.center()));
    finish(f);
    if search_open(f) {
        return Err(format!(
            "act {n} {act:?}: the tap on the hit left the search open"
        ));
    }
    let page = EntityUri::block(GRAFT_PAGE_ID).to_string();
    let line = wait_for_cursor_line(f, &page)
        .map_err(|e| format!("act {n} {act:?}: the jump to the page: {e}"))?;
    finish(f);
    let rows = painted_rows(f);
    if rows.is_empty() {
        return Err(format!(
            "act {n} {act:?}: the jump opened no page with the rows; {}",
            lines_and_caret(f)
        ));
    }
    came_into_a_line(act, n, &typed, Some(line))
}

fn run_case(f: &mut Fixture<'_>, acts: &[Act]) -> Result<(), String> {
    // A phone app is the front window while a person uses it.
    let under_test = f.window;
    activate(f, under_test);
    for (n, &act) in acts.iter().enumerate() {
        perform(f, act, n).map_err(|e| format!("{e}\nacts: {acts:?}"))?;
    }
    Ok(())
}

fn boot(acts: &[Act]) -> Result<(), String> {
    let mut out = Ok(());
    with_action_bar_window(PHONE_WINDOW, |f| out = run_case(f, acts));
    out
}

/// Runs every fixed case, each in a window of its own, and joins all reds.
fn run_examples(examples: &[Vec<Act>]) -> Result<(), String> {
    let reds: Vec<String> = examples
        .iter()
        .filter_map(|acts| boot(acts).err())
        .collect();
    if reds.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{} of {} fixed cases failed:\n{}",
        reds.len(),
        examples.len(),
        reds.join("\n\n")
    ))
}

#[test]
fn each_tap_into_a_line_and_nothing_else_asks_for_the_keyboard() {
    if let Err(e) = run_examples(&static_examples()) {
        panic!("[soft-kbd-tap] {e}");
    }
    let mut runner = TestRunner::new(Config {
        cases: cases_or("PROPTEST_CASES", 4),
        // One window boot per shrink candidate.
        max_shrink_iters: 8,
        failure_persistence: None,
        ..Config::default()
    });
    let result = runner.run(&prop::collection::vec(act_strategy(), 1..8), |acts| {
        boot(&acts).map_err(TestCaseError::fail)
    });
    if let Err(e) = result {
        panic!("[soft-kbd-tap] property failed (shrunk): {e}");
    }
}
