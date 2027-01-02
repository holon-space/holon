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
//! closed with a tap beside it, and each field that takes text: opened, tapped
//! into and left ([`Act::Field`]), Enter after a tap into a line, and a jump
//! from the search to the page of the outline. A second walk over a page
//! several screens tall drags the caret line out of sight and back.
//!
//! Oracle, read from `keyboard_show_requests` / `keyboard_hide_requests` after
//! each act, with every deferred hide run out:
//! - K1: a tap into a line or a field raises at least one show request, and no
//!   hide follows a tap into a line;
//! - a cursor that comes into a line with Enter or a jump raises a show and no
//!   hide: see [`Act::Enter`], [`Act::Jump`];
//! - K2: every other act raises none;
//! - K3: a report from the system raises neither a show nor a hide;
//! - turning the phone raises neither a show nor a hide;
//! - a field stands above the open keyboard, and the keyboard closes when the
//!   focus leaves the fields for a place without text: see [`Act::Field`];
//! - the search: see [`Act::Search`];
//! - a caret line out of sight keeps the keyboard: see [`Act::ScrollAway`].
//!
//! Beside the walks: without a keyboard no layer over the page moves or changes
//! its size, and on the desktop the keys still work after the search closed.
//!
//! Run: `cargo nextest run -p holon-gpui --test main --features holon-gpui/pbt
//! soft_keyboard_tap_windowed::`

use std::time::Duration;

use gpui::AppContext;
use gpui::Focusable;
use gpui::IntoElement;
use gpui::Pixels;
use gpui::Point;
use holon_api::EntityUri;
use holon_api::QueryLanguage;
use holon_api::SourceLanguage;
use holon_frontend::geometry::ElementInfo;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::user_driver::UserDriver;
use holon_gpui::search_ui::hit_row_id;
use holon_gpui::search_ui::hit_subtitle_id;
use holon_gpui::soft_keyboard;
use holon_gpui::text_field::TextField;
use holon_gpui::text_field::TextFieldKind;
use holon_integration_tests::pbt::composed::case_budget::cases_or;
use holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_CONTENT;
use holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_ID;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use crate::action_bar_windowed::DESKTOP_WINDOW;
use crate::action_bar_windowed::FOCUSED_ROW;
use crate::action_bar_windowed::Fixture;
use crate::action_bar_windowed::KEYBOARD_HEIGHT_PX;
use crate::action_bar_windowed::PHONE_WINDOW;
use crate::action_bar_windowed::RESTING_INSET_PX;
use crate::action_bar_windowed::painted_op_buttons;
use crate::action_bar_windowed::press_point;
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
/// The row whose line the fields walk taps into.
const LINE_ROW: usize = 1;
/// A block below the outline whose render is a compose box.
const COMPOSE_ID: &str = "kbd-compose";
const COMPOSE_RENDER: &str = "input_box(#{placeholder: \"Message\", submit_label: \"Send\", \
                              text_param: \"content\", action: navigation_focus(#{region: \"main\"})})";
/// Rows below the outline that make the page several screens tall.
const FILLER_ROWS: usize = 60;
/// Drags that must move a line out of sight, or back into it.
const MAX_DRAGS: usize = 24;
/// An operation of a line that asks for a text: the block to embed.
const TEXT_PARAM_OP: &str = "embed_entity";
const TEXT_PARAM: &str = "target_uri";
/// A block below the compose box whose render is the button of
/// [`TEXT_PARAM_OP`] for the line [`LINE_ROW`].
const OP_ID: &str = "kbd-op";
const OP_RENDER: &str = "list(#{item_template: op_button(col(\"name\"))})";
/// The invite field of the Devices section of Settings.
const INVITE_FIELD: &str = "pairing-invite-field";
/// The button beside it that pastes the clipboard into it.
const PASTE_BUTTON: &str = "pairing-paste";
/// Made up; no real invite goes into a test, and the test prints only its
/// length.
const PASTED: &str = "made-up-text-for-the-invite-field";
/// How long a letter may wait for the field that takes it.
const LETTER_DEADLINE: Duration = Duration::from_secs(5);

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
    /// keyboard follows the caret: a line that has it again takes the keyboard
    /// over, so it asks anew and no hide comes; with no line with the caret a
    /// hide comes.
    Search { back_between: bool },
    /// A tap into the row, then Enter: a new line takes the cursor.
    Enter(usize),
    /// The search opened with its button, the title of the page of the outline
    /// typed, and a tap on its hit: the page opens with the cursor in a line.
    Jump,
    /// Open the home of a field that takes text, tap into it (K1, no hide),
    /// report the keyboard open, and leave the field ([`leave`]).
    ///
    /// With the keyboard open the field stands above it. The focus comes back
    /// from a closed layer as after [`Act::Search`]; a closed popup of an
    /// operation leaves no field with the focus, so the keyboard hides; from
    /// the compose box into a line the keyboard stays. The popup of an
    /// operation takes the focus from the caret line when it opens, so the
    /// keyboard hides before the tap into its field.
    Field(TextFieldKind),
    /// A tap into the caret line if there is one, a tap on the Settings gear,
    /// and a tap beside Settings; no tap into its field.
    ///
    /// Settings takes the focus, so the keyboard of the caret line hides once
    /// and nothing asks. When Settings closes the line has the focus again and
    /// asks anew, as every focus that arrives in a field.
    Settings,
    /// As [`Act::Settings`] with the title menu, which has no field and leaves
    /// nothing with the focus; nothing in it is chosen.
    TitleMenu,
    /// A tap into the compose box, then the title menu as in
    /// [`Act::TitleMenu`]: the compose box hides the keyboard when the menu
    /// opens, and has the focus again when it closes.
    TitleMenuOverCompose,
    /// Drag the caret line out of sight until the outline draws it no more,
    /// let the grace of a hide run out, and drag it back. The caret stays in
    /// the line, so the keyboard neither shows nor hides.
    ScrollAway,
}

/// Whether this rig draws a field of `kind`.
fn reached(kind: TextFieldKind) -> bool {
    match kind {
        TextFieldKind::Line
        | TextFieldKind::Search
        | TextFieldKind::Compose
        | TextFieldKind::OpParam
        | TextFieldKind::Invite => true,
        // No render expression of the app builds an answer form; the tap into
        // its text is judged in `answer_form_windowed`.
        TextFieldKind::Answer => false,
    }
}

fn reached_kinds() -> Vec<TextFieldKind> {
    TextFieldKind::ALL
        .into_iter()
        .filter(|&kind| reached(kind))
        .collect()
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
        3 => prop::sample::select(reached_kinds()).prop_map(Act::Field),
        1 => Just(Act::Settings),
        1 => Just(Act::TitleMenu),
        1 => Just(Act::TitleMenuOverCompose),
    ]
}

/// The acts of the walk over a page several screens tall.
fn long_page_act_strategy() -> impl Strategy<Value = Act> {
    prop_oneof![
        2 => (0..ROWS.len()).prop_map(Act::Tap),
        2 => Just(Act::ScrollAway),
        1 => any::<bool>().prop_map(Act::SystemKeyboard),
        1 => Just(Act::HardwareLetter),
    ]
}

/// The lines, the search and the phone.
fn line_examples() -> Vec<Vec<Act>> {
    use Act::*;
    vec![
        // The back key, then the same line.
        vec![Tap(1), SystemKeyboard(true), SystemKeyboard(false), Tap(1)],
        // A letter from a hardware keyboard, with the keyboard closed and open.
        vec![Tap(1), HardwareLetter],
        vec![Tap(1), SystemKeyboard(true), HardwareLetter, HardwareLetter],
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
        // The same from the compose box: the focus comes into the line.
        vec![Tap(1), TitleMenuOverCompose, LongPressCaretLine],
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

/// Each field from a page without a caret, from the caret line, and from field
/// to field.
fn field_examples() -> Vec<Vec<Act>> {
    use Act::*;
    vec![
        vec![Field(TextFieldKind::Line)],
        vec![Field(TextFieldKind::Compose)],
        vec![Field(TextFieldKind::OpParam)],
        vec![Field(TextFieldKind::Invite)],
        vec![Field(TextFieldKind::Search)],
        vec![Tap(1), Field(TextFieldKind::Invite), Tap(2)],
        vec![
            Field(TextFieldKind::Compose),
            Field(TextFieldKind::Invite),
            Field(TextFieldKind::OpParam),
        ],
        // From the caret line with the keyboard up into the compose box.
        vec![Tap(1), SystemKeyboard(true), Field(TextFieldKind::Compose)],
    ]
}

/// The layers over the page: with the caret line below, with a field below,
/// with nothing below.
fn layer_examples() -> Vec<Vec<Act>> {
    use Act::*;
    vec![
        vec![Tap(1), SystemKeyboard(true), Settings],
        vec![Settings],
        vec![Tap(1), SystemKeyboard(true), TitleMenu],
        vec![TitleMenu],
        // The compose box left for a place without text, then the phone turns
        // while the compose box has the focus again.
        vec![TitleMenuOverCompose, SystemKeyboard(true), Turn],
        // The closed popup of an operation leaves no field with the focus,
        // while the line still looks edited; then each layer.
        vec![Field(TextFieldKind::OpParam), Field(TextFieldKind::Invite)],
        vec![
            Field(TextFieldKind::OpParam),
            Search {
                back_between: false,
            },
        ],
        vec![Field(TextFieldKind::OpParam), Settings],
        vec![Field(TextFieldKind::OpParam), TitleMenu],
    ]
}

fn long_page_examples() -> Vec<Vec<Act>> {
    use Act::*;
    vec![
        vec![Tap(1), ScrollAway],
        vec![
            Tap(0),
            SystemKeyboard(true),
            ScrollAway,
            HardwareLetter,
            ScrollAway,
        ],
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
        .filter(|(id, info)| is_line(info) || is_field(info) || (is_op(id) && info.height > 0.0))
        .map(|(_, info)| info)
        .max_by(|a, b| (a.y + a.height).total_cmp(&(b.y + b.height)))
        .ok_or("the window paints no line")?;
    let p = gpui::point(
        gpui::px(lowest.x + 10.0),
        gpui::px(lowest.y + lowest.height + 24.0),
    );
    if let Some((id, _)) = elements.iter().find(|(id, info)| {
        inside(p, info)
            && (is_line(info)
                || is_field(info)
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

fn is_field(info: &ElementInfo) -> bool {
    info.widget_type.as_ref() == "input_box_text" && info.has_visible_area()
}

fn compose_box(f: &Fixture<'_>) -> Result<ElementInfo, String> {
    f.bounds
        .all_elements()
        .into_iter()
        .map(|(_, info)| info)
        .find(is_field)
        .ok_or_else(|| "the window paints no compose box".to_string())
}

fn op_popup_id() -> String {
    format!("op-param-popup-{TEXT_PARAM_OP}-{}", row_uri(LINE_ROW))
}

fn visible(f: &Fixture<'_>, id: &str) -> Option<ElementInfo> {
    f.bounds
        .element_info(id)
        .filter(|info| info.has_visible_area())
}

fn is_op(id: &str) -> bool {
    id.starts_with("op-button-") || id.starts_with("op-param-")
}

fn painted_op_ids(f: &Fixture<'_>) -> Vec<String> {
    f.bounds
        .all_elements()
        .into_iter()
        .filter(|(id, info)| is_op(id) && info.height > 0.0)
        .map(|(id, _)| id)
        .collect()
}

fn tap_id(f: &mut Fixture<'_>, id: &str) -> Result<(), String> {
    let info = visible(f, id).ok_or_else(|| format!("the window paints no {id}"))?;
    touch_tap(f.app, f.window, at(info.center()));
    finish(f);
    Ok(())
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
            // The line can look edited while another field has the focus; then
            // the press brings the focus into the line.
            let arrives = line.focused != Some(true);
            touch_long_press(f.app, f.window, center(&line));
            finish(f);
            let pressed = requests();
            let asked = pressed.show - before.show;
            if asked != u64::from(arrives) {
                return Err(format!(
                    "act {n} {act:?}: a long press in the caret line {} (the focus came into it: \
                     {arrives}) asked for the keyboard {asked} times",
                    row_uri(row)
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
        Act::HardwareLetter => press(f, "x")?,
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
            let typing = page_has_focus(f);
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
            after_the_layer(f, act, n, &tapped, typing)?;
        }
        Act::Field(kind) => field(f, kind, n)?,
        Act::Settings => over_the_page(f, act, Door::Settings, typing(caret_before), n)?,
        Act::TitleMenu => over_the_page(f, act, Door::TitleMenu, typing(caret_before), n)?,
        Act::TitleMenuOverCompose => over_the_page(f, act, Door::TitleMenu, Typing::Compose, n)?,
        Act::ScrollAway => scroll_away(f, caret_before, n, &before)?,
    }
    let after = requests();
    let is_tap = matches!(
        act,
        Act::Tap(_)
            | Act::LongPressCaretLine
            | Act::Search { .. }
            | Act::Enter(_)
            | Act::Jump
            | Act::Field(_)
            | Act::Settings
            | Act::TitleMenu
            | Act::TitleMenuOverCompose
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

/// Whether something on the page has the focus of the window. Between acts
/// only a field holds it there: the other controls that take it lie in a
/// layer, or in the popup of an operation, which gives it away when it closes.
fn page_has_focus(f: &mut Fixture<'_>) -> bool {
    let window = f.window;
    f.app.update(|cx| {
        window
            .update(cx, |_, w, cx| w.focused(cx).is_some())
            .unwrap_or_else(|e| panic!("the window under test is gone: {e}"))
    })
}

/// After a layer closed, whose field had the focus: the field of the page that
/// had the focus before the layer opened (`typing`) has it again and asks
/// anew, and no hide comes. With none, a hide comes and nothing asks.
fn after_the_layer(
    f: &mut Fixture<'_>,
    act: Act,
    n: usize,
    tapped: &Requests,
    typing: bool,
) -> Result<(), String> {
    let closed = requests();
    let (asked, hid) = (closed.show - tapped.show, closed.hide - tapped.hide);
    match typing {
        true if asked == 0 || hid != 0 => Err(format!(
            "act {n} {act:?}: the layer closed and a field of the page had the focus before it \
             opened (caret line: {:?}), but the app asked {asked} times and hid {hid} times",
            caret_line(f).map(row_uri)
        )),
        false if asked != 0 || hid == 0 => Err(format!(
            "act {n} {act:?}: the layer closed and no field of the page had the focus before it \
             opened (caret line: {:?}), so a hide must come and nothing ask: the app asked \
             {asked} times and hid {hid} times",
            caret_line(f).map(row_uri)
        )),
        _ => Ok(()),
    }
}

/// How long the action bar may take to paint the operation with a text
/// parameter after the other buttons of the line.
const OP_BUTTON_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// Waits until the action bar paints the button of [`TEXT_PARAM_OP`] for
/// `target`.
fn wait_for_op_button(f: &mut Fixture<'_>, target: &str) -> Result<ElementInfo, String> {
    let deadline = std::time::Instant::now() + OP_BUTTON_DEADLINE;
    loop {
        if let Some((_, _, button)) = painted_op_buttons(&f.bounds)
            .into_iter()
            .find(|(op, on, _)| op == TEXT_PARAM_OP && on == target)
        {
            return Ok(button);
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "within {OP_BUTTON_DEADLINE:?} the page painted no {TEXT_PARAM_OP} for {target}; \
                 painted: {:?}",
                painted_op_ids(f)
            ));
        }
        f.settle();
    }
}

/// Opens the home of a field of `kind` and returns the point of a tap into it.
fn open_field(f: &mut Fixture<'_>, kind: TextFieldKind) -> Result<Point<Pixels>, String> {
    match kind {
        TextFieldKind::Line => Ok(center(&painted_row(f, LINE_ROW)?)),
        TextFieldKind::Compose => Ok(center(&compose_box(f)?)),
        TextFieldKind::OpParam => {
            touch_tap(f.app, f.window, center(&painted_row(f, LINE_ROW)?));
            finish(f);
            f.raise_keyboard();
            finish(f);
            let target = row_uri(LINE_ROW);
            let button = wait_for_op_button(f, &target)?;
            let up = requests();
            touch_tap(f.app, f.window, press_point(&button));
            finish(f);
            let popup = visible(f, &op_popup_id()).ok_or_else(|| {
                format!(
                    "{TEXT_PARAM_OP} opened no popup; painted: {:?}",
                    painted_op_ids(f)
                )
            })?;
            let opened = requests();
            if opened.show != up.show || opened.hide - up.hide != 1 {
                return Err(format!(
                    "the popup of {TEXT_PARAM_OP} took the focus from {target}, so the app must \
                     hide once and ask never: {} shows, {} hides",
                    opened.show - up.show,
                    opened.hide - up.hide
                ));
            }
            let submit = format!("op-param-submit-{TEXT_PARAM}");
            let submit = visible(f, &submit).ok_or_else(|| {
                format!(
                    "the popup of {TEXT_PARAM_OP} paints no {submit}; painted: {:?}",
                    painted_op_ids(f)
                )
            })?;
            // The text box is the first child of the popup, the OK button the
            // next one.
            Ok(at((
                popup.x + popup.width / 2.0,
                (popup.y + submit.y) / 2.0,
            )))
        }
        TextFieldKind::Invite => {
            tap_id(f, holon_gpui::SETTINGS_GEAR_ID)?;
            let (_, height) = viewport(f);
            scroll_to(f, INVITE_FIELD, height - RESTING_INSET_PX)
        }
        TextFieldKind::Search | TextFieldKind::Answer => {
            unreachable!("{kind:?} has no home of its own in the fields walk")
        }
    }
}

/// Drags Settings up until the box `id` ends above `bottom`.
fn scroll_to(f: &mut Fixture<'_>, id: &str, bottom: f32) -> Result<Point<Pixels>, String> {
    let (width, height) = viewport(f);
    let low = at((width / 2.0, height * 0.5));
    let high = at((width / 2.0, height * 0.35));
    for _ in 0..MAX_DRAGS {
        if let Some(field) = visible(f, id).filter(|i| i.y + i.height <= bottom) {
            return Ok(center(&field));
        }
        touch_drag(f.app, f.window, low, high, 4);
        f.settle();
    }
    Err(format!(
        "{MAX_DRAGS} drags do not bring {id} above y={bottom}: {:?}",
        f.bounds.element_info(id).map(|i| (i.y, i.height))
    ))
}

/// With the keyboard up over the focused invite field: a tap on Paste, then a
/// letter. The Paste button takes no focus, so the letter lands in the field
/// and the keyboard neither hides nor needs a second tap.
fn paste_then_type(
    f: &mut Fixture<'_>,
    act: Act,
    n: usize,
    keyboard_top: f32,
) -> Result<(), String> {
    f.app
        .update(|cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(PASTED.to_string())));
    let paste =
        scroll_to(f, PASTE_BUTTON, keyboard_top).map_err(|e| format!("act {n} {act:?}: {e}"))?;
    let before = requests();
    touch_tap(f.app, f.window, paste);
    finish(f);
    letter_lands(f, "z", &format!("act {n} {act:?}: after a tap on Paste"))?;
    finish(f);
    let after = requests();
    if after.show != before.show || after.hide != before.hide {
        return Err(format!(
            "act {n} {act:?}: Paste and a letter must neither ask nor hide: {} shows, {} hides",
            after.show - before.show,
            after.hide - before.hide
        ));
    }
    let letters = visible(f, INVITE_FIELD)
        .and_then(|info| info.displayed_text)
        .map(|text| text.chars().count());
    let want = PASTED.chars().count() + 1;
    if letters != Some(want) {
        return Err(format!(
            "act {n} {act:?}: after Paste and one letter the invite field holds {letters:?} \
             letters, not {want}"
        ));
    }
    Ok(())
}

/// The box of the field of `kind` that has the focus now. The search field
/// has none in the registry; its panel hangs from the top of the window.
fn field_box(f: &Fixture<'_>, kind: TextFieldKind) -> Result<Option<ElementInfo>, String> {
    let uri = row_uri(LINE_ROW);
    match kind {
        TextFieldKind::Line => painted(f, &uri, "editable_text")
            .map(Some)
            .ok_or_else(|| format!("{uri} has no editor after the tap")),
        TextFieldKind::Compose => compose_box(f).map(Some),
        TextFieldKind::OpParam => visible(f, &op_popup_id())
            .map(Some)
            .ok_or_else(|| "the popup of the operation is gone".to_string()),
        TextFieldKind::Invite => visible(f, INVITE_FIELD)
            .map(Some)
            .ok_or_else(|| "the invite field is gone".to_string()),
        TextFieldKind::Search => Ok(None),
        TextFieldKind::Answer => unreachable!("the rig draws no answer form"),
    }
}

fn field(f: &mut Fixture<'_>, kind: TextFieldKind, n: usize) -> Result<(), String> {
    let act = Act::Field(kind);
    if kind == TextFieldKind::Search {
        return perform(
            f,
            Act::Search {
                back_between: false,
            },
            n,
        );
    }
    let typing = page_has_focus(f);
    let into = open_field(f, kind).map_err(|e| format!("act {n} {act:?}: {e}"))?;
    let opened = requests();
    touch_tap(f.app, f.window, into);
    finish(f);
    let tapped = requests();
    if tapped.show == opened.show || tapped.hide != opened.hide {
        return Err(format!(
            "act {n} {act:?}: a tap into the field must ask for the keyboard and hide nothing: {} \
             shows, {} hides",
            tapped.show - opened.show,
            tapped.hide - opened.hide
        ));
    }
    f.raise_keyboard();
    finish(f);
    let (_, height) = viewport(f);
    let keyboard_top = height - RESTING_INSET_PX - KEYBOARD_HEIGHT_PX;
    // Nothing scrolls Settings by itself; a person must be able to.
    if kind == TextFieldKind::Invite {
        scroll_to(f, INVITE_FIELD, keyboard_top).map_err(|e| format!("act {n} {act:?}: {e}"))?;
    }
    let field = field_box(f, kind).map_err(|e| format!("act {n} {act:?}: {e}"))?;
    if let Some(info) = field.filter(|info| info.y + info.height > keyboard_top) {
        return Err(format!(
            "act {n} {act:?}: the field ends at y={} under the top of the keyboard at \
             y={keyboard_top}",
            info.y + info.height
        ));
    }
    if kind == TextFieldKind::Invite {
        paste_then_type(f, act, n, keyboard_top)?;
    }
    leave(f, kind, act, n, typing)
}

/// Leaves the field of `kind` that has the focus.
/// `typing`: whether a field of the page had the focus before the field's home
/// opened.
fn leave(
    f: &mut Fixture<'_>,
    kind: TextFieldKind,
    act: Act,
    n: usize,
    typing: bool,
) -> Result<(), String> {
    let before = requests();
    match kind {
        TextFieldKind::Line => Ok(()),
        TextFieldKind::Invite => {
            let (_, height) = viewport(f);
            touch_tap(f.app, f.window, at((5.0, height / 2.0)));
            finish(f);
            if visible(f, INVITE_FIELD).is_some() {
                return Err(format!(
                    "act {n} {act:?}: a tap beside Settings left it open"
                ));
            }
            after_the_layer(f, act, n, &before, typing)
        }
        TextFieldKind::OpParam => {
            let p = title_point(f)?;
            touch_tap(f.app, f.window, p);
            finish(f);
            if visible(f, &op_popup_id()).is_some() {
                return Err(format!(
                    "act {n} {act:?}: a tap on the title left the popup of the operation open"
                ));
            }
            if requests().hide == before.hide {
                return Err(format!(
                    "act {n} {act:?}: the popup of the operation closed with the focus in its \
                     field, and no hide came"
                ));
            }
            Ok(())
        }
        TextFieldKind::Compose => {
            touch_tap(f.app, f.window, center(&painted_row(f, LINE_ROW)?));
            finish(f);
            let after = requests();
            if after.show == before.show || after.hide != before.hide {
                return Err(format!(
                    "act {n} {act:?}: from the compose box into {} the keyboard must stay: {} \
                     shows, {} hides",
                    row_uri(LINE_ROW),
                    after.show - before.show,
                    after.hide - before.hide
                ));
            }
            Ok(())
        }
        TextFieldKind::Search | TextFieldKind::Answer => {
            unreachable!("{kind:?} is not left in the fields walk")
        }
    }
}

/// The field that is tapped into before a layer opens over the page.
#[derive(Clone, Copy, Debug)]
enum Typing {
    Line(usize),
    Compose,
    Nothing,
}

fn typing(caret: Option<usize>) -> Typing {
    caret.map_or(Typing::Nothing, Typing::Line)
}

/// Opens the layer behind `door` with a tap, and closes it with a tap beside
/// it. The keyboard of the field tapped into goes while the layer lies over
/// the page.
fn over_the_page(
    f: &mut Fixture<'_>,
    act: Act,
    door: Door,
    typing: Typing,
    n: usize,
) -> Result<(), String> {
    let before = requests();
    let into = match typing {
        Typing::Line(row) => Some(center(&painted_row(f, row)?)),
        Typing::Compose => Some(center(
            &compose_box(f).map_err(|e| format!("act {n} {act:?}: {e}"))?,
        )),
        Typing::Nothing => None,
    };
    if let Some(into) = into {
        touch_tap(f.app, f.window, into);
        finish(f);
    }
    let up = requests();
    if matches!(typing, Typing::Compose) && (up.show == before.show || up.hide != before.hide) {
        return Err(format!(
            "act {n} {act:?}: a tap into the compose box must ask for the keyboard and hide \
             nothing: {} shows, {} hides",
            up.show - before.show,
            up.hide - before.hide
        ));
    }
    let had = page_has_focus(f);
    let page = boxes(f);
    tap_id(f, door.button()).map_err(|e| format!("act {n} {act:?}: {e}"))?;
    let own = minus(&boxes(f), &page);
    if own.is_empty() {
        return Err(format!(
            "act {n} {act:?}: a tap on {} opened no {door:?}",
            door.button()
        ));
    }
    let opened = requests();
    let hides = u64::from(had);
    if opened.show != up.show || opened.hide - up.hide != hides {
        return Err(format!(
            "act {n} {act:?}: {door:?} lies over the page (tapped into: {typing:?}, a field had \
             the focus: {had}), so the app must hide {hides} times and ask never: {} shows, {} \
             hides",
            opened.show - up.show,
            opened.hide - up.hide
        ));
    }
    let beside = door.beside(viewport(f));
    touch_tap(f.app, f.window, at(beside));
    finish(f);
    if let Some((kind, _)) = minus(&boxes(f), &page).iter().find(|b| own.contains(b)) {
        return Err(format!(
            "act {n} {act:?}: a tap beside {door:?} left it open: a {kind} of it is still painted"
        ));
    }
    let closed = requests();
    let asked = closed.show - opened.show;
    let hid = closed.hide - opened.hide;
    match had {
        true if asked == 0 || hid != 0 => Err(format!(
            "act {n} {act:?}: {door:?} closed and the field tapped into ({typing:?}) has the \
             focus again, but the app asked {asked} times and hid {hid} times"
        )),
        false if asked != 0 || hid != 0 => Err(format!(
            "act {n} {act:?}: {door:?} closed and no field had the focus before it opened \
             (caret line: {:?}), but the app asked {asked} times and hid {hid} times",
            caret_line(f).map(row_uri)
        )),
        _ => Ok(()),
    }
}

fn scroll_away(
    f: &mut Fixture<'_>,
    caret: Option<usize>,
    n: usize,
    before: &Requests,
) -> Result<(), String> {
    let act = Act::ScrollAway;
    let Some(row) = caret else {
        return Ok(());
    };
    let uri = row_uri(row);
    let (width, height) = viewport(f);
    let low = at((width / 2.0, height * 0.45));
    let high = at((width / 2.0, height * 0.15));
    let mut drags = 0;
    while painted(f, &uri, "editable_text").is_some() || painted(f, &uri, "rendered_text").is_some()
    {
        if drags == MAX_DRAGS {
            return Err(format!(
                "act {n} {act:?}: {MAX_DRAGS} drags left {uri} in sight"
            ));
        }
        touch_drag(f.app, f.window, low, high, 4);
        f.settle();
        drags += 1;
    }
    finish(f);
    let mut back = 0;
    while painted(f, &uri, "editable_text").is_none() {
        if back == MAX_DRAGS {
            return Err(format!(
                "act {n} {act:?}: {MAX_DRAGS} drags back did not draw the editor of {uri}"
            ));
        }
        touch_drag(f.app, f.window, high, low, 4);
        f.settle();
        back += 1;
    }
    finish(f);
    let after = requests();
    if after.show != before.show || after.hide != before.hide {
        return Err(format!(
            "act {n} {act:?}: {uri} kept the caret out of sight, but the app asked {} times and \
             hid {} times",
            after.show - before.show,
            after.hide - before.hide
        ));
    }
    Ok(())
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    /// The outline, and a compose box below it.
    Short,
    /// The same, then rows for several screens.
    Long,
}

fn seed(f: &mut Fixture<'_>, page: Page) -> Result<(), String> {
    let parent = EntityUri::block(GRAFT_PAGE_ID).to_string();
    let rt = f.runtime.clone();
    let env = f.env;
    rt.block_on(async {
        env.create_block(COMPOSE_ID, &parent, "Compose").await?;
        env.create_source_block(
            &format!("{COMPOSE_ID}::src::0"),
            COMPOSE_ID,
            SourceLanguage::Query(QueryLanguage::HolonSql),
            &format!("SELECT id, content FROM block_raw WHERE id = 'block:{COMPOSE_ID}'"),
        )
        .await?;
        env.create_source_block(
            &format!("{COMPOSE_ID}::render::0"),
            COMPOSE_ID,
            SourceLanguage::Render,
            COMPOSE_RENDER,
        )
        .await?;
        env.create_block(OP_ID, &parent, "Operation").await?;
        env.create_source_block(
            &format!("{OP_ID}::src::0"),
            OP_ID,
            SourceLanguage::Query(QueryLanguage::HolonSql),
            &format!(
                "SELECT id, '{TEXT_PARAM_OP}' AS name, '{}' AS target_id FROM block_raw WHERE id \
                 = 'block:{OP_ID}'",
                row_uri(LINE_ROW)
            ),
        )
        .await?;
        env.create_source_block(
            &format!("{OP_ID}::render::0"),
            OP_ID,
            SourceLanguage::Render,
            OP_RENDER,
        )
        .await?;
        if page == Page::Long {
            for i in 0..FILLER_ROWS {
                env.create_block(
                    &format!("kbd-filler-{i:02}"),
                    &parent,
                    &format!("Filler {i}"),
                )
                .await?;
            }
        }
        anyhow::Ok(())
    })
    .map_err(|e| format!("seed the page: {e:#}"))?;
    rt.block_on(env.settle());
    f.settle();
    Ok(())
}

/// Starts of a page whose query block stays undrawn, before the case is red.
const PAGE_STARTS: usize = 3;

fn boot(page: Page, acts: &[Act]) -> Result<(), String> {
    for start in 1..=PAGE_STARTS {
        let mut out = Ok(());
        let mut undrawn = false;
        with_action_bar_window(PHONE_WINDOW, |f| {
            out = seed(f, page).and_then(|()| {
                undrawn = acts
                    .iter()
                    .any(|act| matches!(act, Act::Field(TextFieldKind::OpParam)))
                    && query_came_after_its_row(f)?;
                if undrawn { Ok(()) } else { run_case(f, acts) }
            })
        });
        if !undrawn {
            return out;
        }
        eprintln!("[soft-kbd] page start {start}: {UNDRAWN_QUERY_ENTRY}");
    }
    Err(format!(
        "{PAGE_STARTS} page starts one after the other: {UNDRAWN_QUERY_ENTRY}\nacts: {acts:?}"
    ))
}

/// The bug funnel entry of the one fault that lets a page start again.
macro_rules! undrawn_query_entry {
    () => {
        "2027-01-02-a-query-that-comes-after-its-row-is-not-drawn"
    };
}
const UNDRAWN_QUERY_ENTRY: &str = undrawn_query_entry!();
/// No build without the file of the entry.
const _: &str = include_str!(concat!(
    "../../../docs/Testing/bugfunnel/entries/",
    undrawn_query_entry!(),
    ".md"
));

/// Whether the page shows the block of the operation without its query, though
/// the app names it a query block when asked now: its row was built before the
/// query was known. A block without its query for any other reason is an error.
fn query_came_after_its_row(f: &mut Fixture<'_>) -> Result<bool, String> {
    let uri = EntityUri::block(OP_ID).to_string();
    let result_button = format!("vms_button::{uri}#qsrc::result");
    let deadline = std::time::Instant::now() + OP_BUTTON_DEADLINE;
    while std::time::Instant::now() < deadline {
        if f.bounds
            .all_elements()
            .iter()
            .any(|(id, _)| *id == result_button)
        {
            return Ok(false);
        }
        f.settle();
    }
    let sql = format!("SELECT * FROM block_raw WHERE id = '{uri}'");
    let rows = f
        .runtime
        .block_on(f.env.query_sql(&sql))
        .map_err(|e| format!("read {uri}: {e:#}"))?;
    let [row] = rows.as_slice() else {
        return Err(format!("{} rows for {uri}", rows.len()));
    };
    let profile = f
        .env
        .session()
        .resolve_row_profile(row)
        .ok_or_else(|| format!("no profile for {uri}"))?;
    let variants: Vec<&str> = profile.variants.iter().map(|v| v.name.as_str()).collect();
    if variants.contains(&"query_block_titled") {
        return Ok(true);
    }
    Err(format!(
        "within {OP_BUTTON_DEADLINE:?} the page drew no query for {uri}, and the app names it no \
         query block: {variants:?}"
    ))
}

/// Runs every fixed case, each in a window of its own, and joins all reds.
fn run_examples(page: Page, examples: &[Vec<Act>]) -> Result<(), String> {
    let reds: Vec<String> = examples
        .iter()
        .filter_map(|acts| boot(page, acts).err())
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
    if let Err(e) = run_examples(Page::Short, &line_examples()) {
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
        boot(Page::Short, &acts).map_err(TestCaseError::fail)
    });
    if let Err(e) = result {
        panic!("[soft-kbd-tap] property failed (shrunk): {e}");
    }
}

// The fixed cases are split over three tests: each boots a window per case, and
// the hang watchdog ends a test at 105 s.
#[test]
fn a_tap_into_each_field_asks_and_leaving_it_gives_the_keyboard_back() {
    if let Err(e) = run_examples(Page::Short, &field_examples()) {
        panic!("[soft-kbd-field] {e}");
    }
}

#[test]
fn a_layer_over_the_page_takes_the_keyboard_and_gives_it_back() {
    if let Err(e) = run_examples(Page::Short, &layer_examples()) {
        panic!("[soft-kbd-layer] {e}");
    }
}

#[test]
fn a_caret_line_out_of_sight_keeps_the_keyboard() {
    if let Err(e) = run_examples(Page::Long, &long_page_examples()) {
        panic!("[soft-kbd-scroll] {e}");
    }
    let mut runner = TestRunner::new(Config {
        cases: cases_or("PROPTEST_CASES", 2),
        max_shrink_iters: 8,
        failure_persistence: None,
        ..Config::default()
    });
    let result = runner.run(
        &prop::collection::vec(long_page_act_strategy(), 1..6),
        |acts| boot(Page::Long, &acts).map_err(TestCaseError::fail),
    );
    if let Err(e) = result {
        panic!("[soft-kbd-scroll] property failed (shrunk): {e}");
    }
}

/// A layer over the page that a tap opens and a tap beside it closes.
#[derive(Clone, Copy, Debug)]
enum Door {
    Settings,
    TitleMenu,
}

impl Door {
    fn button(self) -> &'static str {
        match self {
            Door::Settings => holon_gpui::SETTINGS_GEAR_ID,
            Door::TitleMenu => holon_gpui::TITLE_OVERFLOW_ID,
        }
    }

    fn beside(self, (width, height): (f32, f32)) -> (f32, f32) {
        match self {
            Door::Settings => (5.0, height / 2.0),
            Door::TitleMenu => (width * 0.15, height * 0.5),
        }
    }
}

/// What the window paints: the kind of each box (its id before '#', as the
/// number after it changes between frames) and the box, sorted.
type Boxes = Vec<(String, [f32; 4])>;

fn boxes(f: &Fixture<'_>) -> Boxes {
    let mut all: Boxes = f
        .bounds
        .all_elements()
        .into_iter()
        .filter(|(_, info)| info.has_visible_area())
        .map(|(id, info)| {
            let kind = id.split('#').next().unwrap_or_default().to_string();
            (kind, [info.x, info.y, info.width, info.height])
        })
        .collect();
    all.sort_by(|a, b| {
        a.0.cmp(&b.0).then_with(|| {
            a.1.iter()
                .zip(&b.1)
                .map(|(x, y)| x.total_cmp(y))
                .find(|o| o.is_ne())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    });
    all
}

/// The boxes of `all` that `page` has not, each box of `page` taken out once.
fn minus(all: &Boxes, page: &Boxes) -> Boxes {
    let mut rest = page.clone();
    all.iter()
        .filter(|b| match rest.iter().position(|p| p == *b) {
            Some(at) => {
                rest.swap_remove(at);
                false
            }
            None => true,
        })
        .cloned()
        .collect()
}

fn set_resting_inset(f: &mut Fixture<'_>, inset: f32) {
    let rebind = f.rebind;
    f.app.update(|cx| {
        rebind.set_safe_area_bottom(inset, cx);
        rebind.set_keyboard_height(0.0, cx);
    });
    finish(f);
}

/// Opens the layer behind `door` with a tap and closes it with a tap beside
/// it; returns the boxes that only the open layer paints.
fn layer_boxes(f: &mut Fixture<'_>, door: Door) -> Result<Boxes, String> {
    let page = boxes(f);
    tap_id(f, door.button())?;
    let own = minus(&boxes(f), &page);
    if own.is_empty() {
        return Err(format!("{door:?} paints no box of its own"));
    }
    let size = viewport(f);
    touch_tap(f.app, f.window, at(door.beside(size)));
    finish(f);
    if let Some((kind, _)) = minus(&boxes(f), &page).iter().find(|b| own.contains(b)) {
        return Err(format!(
            "a tap beside {door:?} left it open: a {kind} of it is still painted"
        ));
    }
    Ok(own)
}

/// Not for search: its panel has no box in the registry. It lies over the page
/// in the same way as the other layers.
fn layers_keep_their_boxes(f: &mut Fixture<'_>) -> Result<(), String> {
    for door in [Door::Settings, Door::TitleMenu] {
        set_resting_inset(f, 0.0);
        let bare = layer_boxes(f, door)?;
        set_resting_inset(f, RESTING_INSET_PX);
        let resting = layer_boxes(f, door)?;
        if bare != resting {
            return Err(format!(
                "with the bottom inset of a resting phone and no keyboard, {door:?} moved or \
                 resized: only without inset {:?}, only with inset {:?}",
                minus(&bare, &resting),
                minus(&resting, &bare)
            ));
        }
    }
    Ok(())
}

#[test]
fn without_a_keyboard_no_layer_moves_or_changes_its_size() {
    let mut out = Ok(());
    with_action_bar_window(PHONE_WINDOW, |f| out = layers_keep_their_boxes(f));
    if let Err(e) = out {
        panic!("[soft-kbd-layers] {e}");
    }
}

fn open_search_chord() -> Result<String, String> {
    holon_gpui::window_key_bindings()
        .into_iter()
        .find(|row| row.action == "open_search")
        .map(|row| row.chord)
        .ok_or_else(|| "the window publishes no chord for open_search".to_string())
}

fn letter_lands(f: &mut Fixture<'_>, key: &str, when: &str) -> Result<(), String> {
    let rt = f.runtime.clone();
    rt.block_on(
        f.driver
            .send_raw_keystroke_until_handled(key, &[], LETTER_DEADLINE),
    )
    .map_err(|e| format!("{when}: the letter {key:?} reached no field: {e:#}"))
}

fn search_by_keys(f: &mut Fixture<'_>, chord: &str, when: &str) -> Result<(), String> {
    press(f, chord)?;
    if !search_open(f) {
        return Err(format!("{when}: the key command {chord} opened no search"));
    }
    press(f, "escape")?;
    if search_open(f) {
        return Err(format!("{when}: escape left the search open"));
    }
    Ok(())
}

fn keys_after_the_search(f: &mut Fixture<'_>) -> Result<(), String> {
    let under_test = f.window;
    activate(f, under_test);
    let chord = open_search_chord()?;
    search_by_keys(f, &chord, "no line open")?;
    search_by_keys(f, &chord, "after the search closed with no line open")?;
    f.focus_row(FOCUSED_ROW);
    letter_lands(f, "q", "after a click into a line")?;
    search_by_keys(f, &chord, "with the caret in a line")?;
    letter_lands(f, "w", "after the search over the caret line closed")
}

#[test]
fn on_the_desktop_the_keys_work_after_the_search_closed() {
    let mut out = Ok(());
    with_action_bar_window(DESKTOP_WINDOW, |f| out = keys_after_the_search(f));
    if let Err(e) = out {
        panic!("[soft-kbd-desktop] {e}");
    }
}

/// The only content of its window: one field.
struct OneField(TextField);

impl gpui::Render for OneField {
    fn render(&mut self, _: &mut gpui::Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
        self.0.element()
    }
}

/// A phone has one window; a second window on the desktop stands for it here.
#[gpui::test]
fn a_window_that_closes_with_the_keyboard_up_hides_it(cx: &mut gpui::TestAppContext) {
    cx.update(gpui_component::init);
    let before = requests();
    let (_, vcx) = cx.add_window_view(|window, cx| {
        let field = TextField::new(
            TextFieldKind::Search,
            "the one field",
            window,
            cx,
            |state, _, _| state,
        );
        let focus = field.state().read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        let view = cx.new(|_| OneField(field));
        gpui_component::Root::new(view, window, cx)
    });
    vcx.run_until_parked();
    let shown = requests();
    assert_eq!(
        (shown.show - before.show, shown.hide - before.hide),
        (1, 0),
        "(shows, hides): the one field of a window has the focus, so the app must ask once and \
         hide nothing"
    );
    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    let closed = requests();
    assert_eq!(
        (closed.show - shown.show, closed.hide - shown.hide),
        (0, 1),
        "(shows, hides): the window closed with the keyboard up, so the app must hide once"
    );
}
