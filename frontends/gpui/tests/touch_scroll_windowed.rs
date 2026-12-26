//! A finger drag scrolls the mobile action bar sideways and the outline
//! up and down.
//!
//! The bar's buttons are observed through their laid-out (unclipped) boxes,
//! `clip.layout`: `op-button-{op}-..` names the button, `op_button#{seq}` at
//! the same layout x gives its width. The recorded x and width are clipped to
//! the bar, so they cannot tell a scrolled-out button from one at the edge. The
//! bar container is not tracked; it is `w_full`, so the window width is its
//! right edge.

use gpui::Pixels;
use gpui::Point;
use holon_api::EntityUri;
use holon_frontend::geometry::GeometryProvider;
use holon_gpui::render::builders::style::LayoutStyle;
use holon_integration_tests::pbt::composed::case_budget::cases_or;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use crate::action_bar_windowed::FOCUSED_ROW;
use crate::action_bar_windowed::Fixture;
use crate::action_bar_windowed::entity_box;
use crate::action_bar_windowed::painted_op_buttons;
use crate::action_bar_windowed::press_point;
use crate::action_bar_windowed::with_action_bar_window;
use crate::pbt_harness::touch::SCROLL_SLOP;
use crate::pbt_harness::touch::touch_drag;
use crate::pbt_harness::touch::touch_tap;

const WINDOW_HEIGHT: u32 = 852;
const EDGE: f32 = 0.5;

fn pt(x: f32, y: f32) -> Point<Pixels> {
    Point {
        x: Pixels::from(x),
        y: Pixels::from(y),
    }
}

#[derive(Clone, Debug)]
struct Button {
    op: String,
    x: f32,
    width: f32,
    y: f32,
    height: f32,
}

/// The painted bar, left to right by layout x (the recorded x of every
/// scrolled-out button is clipped to the same edge). Panics when a named button
/// has no positional twin at its x: then the census itself is broken.
fn bar(f: &Fixture<'_>) -> Vec<Button> {
    let positional: Vec<(f32, f32)> = f
        .bounds
        .all_elements()
        .into_iter()
        .filter(|(id, i)| id.starts_with("op_button#") && i.height > 0.0)
        .map(|(_, i)| (i.clip.layout.x, i.clip.layout.width))
        .collect();
    let mut buttons = painted_op_buttons(&f.bounds)
        .into_iter()
        .map(|(op, _, i)| {
            let x = i.clip.layout.x;
            let width = positional
                .iter()
                .find(|(px, _)| (px - x).abs() < EDGE)
                .unwrap_or_else(|| {
                    panic!("op button {op} at layout x={x} has no op_button# twin: {positional:?}")
                })
                .1;
            Button {
                op,
                x,
                width,
                y: i.y,
                height: i.height,
            }
        })
        .collect::<Vec<_>>();
    buttons.sort_by(|a, b| a.x.total_cmp(&b.x));
    buttons
}

fn hidden_right(bar: &[Button], width: f32) -> bool {
    bar.iter().any(|b| b.x + b.width > width + EDGE)
}

fn hidden_left(bar: &[Button]) -> bool {
    bar.iter().any(|b| b.x < -EDGE)
}

fn offset(bar: &[Button]) -> f32 {
    bar.first().expect("the bar paints a button").x
}

fn fully_shown(b: &Button, width: f32) -> bool {
    b.x >= -EDGE && b.x + b.width <= width + EDGE
}

#[derive(Clone, Debug)]
struct Drag {
    length: f32,
    degrees: f32,
    /// -1 drags the finger left (uncovers the right side), +1 right.
    sign: f32,
    steps: usize,
}

#[derive(Clone, Debug)]
struct BarCase {
    width: u32,
    focus_c1: bool,
    drags: Vec<Drag>,
}

/// Every wheel event carries the current finger position (gpui-mobile
/// window.rs:1686, :1705), so a drag that leaves the bar's band scrolls what
/// lies under the finger instead. The drag keeps every step inside the band:
/// its length shrinks until the vertical travel fits.
fn drag_points(d: &Drag, bar: &[Button], width: f32) -> (Point<Pixels>, Point<Pixels>, f32) {
    let top = bar.iter().map(|b| b.y).fold(f32::INFINITY, f32::min);
    let bottom = bar
        .iter()
        .map(|b| b.y + b.height)
        .fold(f32::NEG_INFINITY, f32::max);
    let band = bottom - top - 2.0;
    let rad = d.degrees.to_radians();
    let length = if rad.sin() > 0.0 {
        d.length.min(band / rad.sin())
    } else {
        d.length
    };
    assert!(
        length > SCROLL_SLOP + 1.0,
        "drag {d:?} shrinks to {length}px inside the {band}px bar band: no scroll left to judge"
    );
    let dx = d.sign * length * rad.cos();
    let dy = length * rad.sin();
    let x0 = if d.sign < 0.0 { width - 2.0 } else { 2.0 };
    let y0 = top + 1.0;
    (pt(x0, y0), pt(x0 + dx, y0 + dy), dx)
}

fn run_bar_case(f: &mut Fixture<'_>, case: &BarCase) -> Result<(), String> {
    let width = case.width as f32;
    if case.focus_c1 {
        f.focus_row(FOCUSED_ROW);
    }
    f.raise_keyboard();
    for (n, d) in case.drags.iter().enumerate() {
        let before = bar(f);
        if before.is_empty() {
            return Err(format!(
                "drag {n}: the bar paints no button with the keyboard up"
            ));
        }
        let (from, to, dx) = drag_points(d, &before, width);
        touch_drag(f.app, f.window, from, to, d.steps);
        f.settle();
        let after = bar(f);
        if after.len() != before.len() {
            return Err(format!(
                "drag {n} {d:?} changed the bar's buttons: {before:?} -> {after:?}"
            ));
        }
        let moved = (offset(&after) - offset(&before)).abs() > EDGE;
        let room = if dx < 0.0 {
            hidden_right(&before, width)
        } else {
            hidden_left(&before)
        };
        if moved != room {
            return Err(format!(
                "drag {n} {d:?} from {from:?} to {to:?} at width {width}: buttons hidden on the \
                 side the finger uncovers = {room}, but moved = {moved} (first button x {} -> \
                 {}). Bar before: {before:?}",
                offset(&before),
                offset(&after)
            ));
        }
    }
    Ok(())
}

/// Drag left until the bar stops; every button must have been fully on screen
/// at some point, and the last one must take a tap inside the window.
fn run_reach_case(f: &mut Fixture<'_>, width: u32, focus_c1: bool) -> Result<(), String> {
    let w = width as f32;
    if focus_c1 {
        f.focus_row(FOCUSED_ROW);
    }
    f.raise_keyboard();
    let mut seen: Vec<Vec<Button>> = vec![bar(f)];
    let push = Drag {
        length: 300.0_f32.min(w - 4.0),
        degrees: 0.0,
        sign: -1.0,
        steps: 4,
    };
    for _ in 0..12 {
        let before = seen.last().expect("one observation").clone();
        let (from, to, _) = drag_points(&push, &before, w);
        touch_drag(f.app, f.window, from, to, push.steps);
        f.settle();
        let after = bar(f);
        if after.len() != before.len() {
            return Err(format!(
                "a left drag changed the bar's buttons: {before:?} -> {after:?}"
            ));
        }
        let stopped = (offset(&after) - offset(&before)).abs() <= EDGE;
        seen.push(after);
        if stopped {
            break;
        }
    }
    for (i, b) in seen[0].iter().enumerate() {
        if !seen.iter().any(|s| fully_shown(&s[i], w)) {
            return Err(format!(
                "button {} was never fully on screen in a {width}px window while the finger \
                 dragged the bar left until it stopped; its layout (x, width) per drag: {:?}",
                b.op,
                seen.iter()
                    .map(|s| (s[i].x, s[i].width))
                    .collect::<Vec<_>>()
            ));
        }
    }
    let tail = seen
        .last()
        .and_then(|s| s.last())
        .expect("the bar paints a button")
        .op
        .clone();
    let at = press_point(
        &painted_op_buttons(&f.bounds)
            .into_iter()
            .find(|(op, _, _)| *op == tail)
            .expect("the last button is still painted")
            .2,
    );
    if focus_c1 {
        assert_eq!(tail, "go_home", "the global ops close the bar");
        let engine = f
            .env
            .reactive_engine
            .get()
            .cloned()
            .expect("reactive engine after start_app");
        if engine.ui_state().focused_block().is_none() {
            return Err("c1 lost focus before the tap: the go_home check is vacuous".into());
        }
        touch_tap(f.app, f.window, at);
        f.settle();
        if let Some(still) = engine.ui_state().focused_block() {
            return Err(format!(
                "tapping go_home at {at:?} did not dispatch: the focus stays on {still:?}"
            ));
        }
    }
    Ok(())
}

fn boot(
    width: u32,
    run: impl FnOnce(&mut Fixture<'_>) -> Result<(), String>,
) -> Result<(), String> {
    let mut out = Ok(());
    with_action_bar_window(&format!("{width}x{WINDOW_HEIGHT}"), |f| out = run(f));
    out
}

fn drag_strategy() -> impl Strategy<Value = Drag> {
    (9.0f32..300.0, 0.0f32..40.0, prop::bool::ANY, 1usize..=8).prop_map(
        |(length, degrees, left, steps)| Drag {
            length,
            degrees,
            sign: if left { -1.0 } else { 1.0 },
            steps,
        },
    )
}

fn bar_case_strategy() -> impl Strategy<Value = BarCase> {
    (
        prop::sample::select(vec![360u32, 393, 599]),
        prop::bool::ANY,
        prop::collection::vec(drag_strategy(), 1..=4),
    )
        .prop_map(|(width, focus_c1, drags)| BarCase {
            width,
            focus_c1,
            drags,
        })
}

fn runner() -> TestRunner {
    TestRunner::new(Config {
        cases: cases_or("PROPTEST_CASES", 4),
        // One window boot per shrink candidate.
        max_shrink_iters: 8,
        failure_persistence: None,
        ..Config::default()
    })
}

fn left(length: f32, degrees: f32) -> Drag {
    Drag {
        length,
        degrees,
        sign: -1.0,
        steps: 4,
    }
}

#[test]
fn a_finger_drag_moves_the_action_bar_exactly_when_buttons_hide_on_that_side() {
    let examples = [
        BarCase {
            width: 393,
            focus_c1: true,
            drags: vec![left(200.0, 0.0)],
        },
        BarCase {
            width: 393,
            focus_c1: false,
            drags: vec![left(200.0, 0.0)],
        },
        BarCase {
            width: 360,
            focus_c1: true,
            drags: vec![left(200.0, 30.0)],
        },
    ];
    for case in &examples {
        if let Err(e) = boot(case.width, |f| run_bar_case(f, case)) {
            panic!("[touch-bar] static example {case:?} failed: {e}");
        }
    }
    let result = runner().run(&bar_case_strategy(), |case| {
        boot(case.width, |f| run_bar_case(f, &case)).map_err(TestCaseError::fail)
    });
    if let Err(e) = result {
        panic!("[touch-bar] property failed (shrunk): {e}");
    }
}

#[test]
fn dragging_the_action_bar_left_reaches_every_button() {
    for (width, focus_c1) in [(393, true), (360, true), (599, false)] {
        if let Err(e) = boot(width, |f| run_reach_case(f, width, focus_c1)) {
            panic!("[touch-reach] static example ({width}, c1 focused = {focus_c1}) failed: {e}");
        }
    }
    let result = runner().run(
        &(
            prop::sample::select(vec![360u32, 393, 599]),
            prop::bool::ANY,
        ),
        |(width, focus_c1)| {
            boot(width, |f| run_reach_case(f, width, focus_c1)).map_err(TestCaseError::fail)
        },
    );
    if let Err(e) = result {
        panic!("[touch-reach] property failed (shrunk): {e}");
    }
}

const LONGEST_OUTLINE_DRAG: f32 = 400.0;

/// As many rows of the least height as fill the window and the longest drag.
fn outline_rows() -> usize {
    let row = LayoutStyle::default().tree_item_min_height;
    ((WINDOW_HEIGHT as f32 + LONGEST_OUTLINE_DRAG) / row).ceil() as usize
}

/// A vertical drag on an outline taller than the window moves a fully visible
/// row by exactly the drag length while scroll room is left.
fn run_outline_case(f: &mut Fixture<'_>, length: f32, steps: usize) -> Result<(), String> {
    let rt = f.runtime.clone();
    let row_count = outline_rows();
    for i in 0..row_count {
        let id = format!("touch-row-{i:02}");
        rt.block_on(f.env.create_block(&id, "parent", &id))
            .unwrap_or_else(|e| panic!("graft {id}: {e:#}"));
    }
    rt.block_on(f.env.settle());
    f.settle();
    let rows: Vec<(String, f32, f32)> = (0..row_count)
        .filter_map(|i| {
            let uri = EntityUri::block(&format!("touch-row-{i:02}")).to_string();
            entity_box(&f.bounds, &uri).map(|b| (uri, b.y, b.height))
        })
        .collect();
    if rows.len() == row_count {
        return Err(format!(
            "all {row_count} rows are on screen: the outline is not taller than the window"
        ));
    }
    let from_y = 700.0;
    touch_drag(
        f.app,
        f.window,
        pt(200.0, from_y),
        pt(200.0, from_y - length),
        steps,
    );
    f.settle();
    let full = rows.iter().map(|r| r.2).fold(0.0_f32, f32::max);
    let judged: Vec<(String, f32, f32)> = rows
        .iter()
        .filter(|(_, _, h)| *h >= full - EDGE)
        .filter_map(|(uri, y, _)| {
            entity_box(&f.bounds, uri)
                .filter(|b| b.height >= full - EDGE)
                .map(|b| (uri.clone(), *y, b.y))
        })
        .collect();
    let Some((uri, y0, y1)) = judged.first() else {
        return Err(format!(
            "no row is fully visible both before and after a {length}px drag; rows before: \
             {rows:?}"
        ));
    };
    if (y0 - y1 - length).abs() > EDGE {
        let last = EntityUri::block(&format!("touch-row-{:02}", row_count - 1)).to_string();
        if entity_box(&f.bounds, &last).is_some_and(|b| b.height >= full - EDGE) {
            return Err(format!(
                "page too short: its end came into view after {}px of a {length}px drag",
                y0 - y1
            ));
        }
        return Err(format!(
            "a {length}px upward drag moved {uri} from y={y0} to y={y1}, not by {length}px"
        ));
    }
    Ok(())
}

#[test]
fn a_vertical_finger_drag_scrolls_the_outline_by_its_length() {
    for (length, steps) in [(200.0, 4), (SCROLL_SLOP + 2.0, 1)] {
        if let Err(e) = boot(393, |f| run_outline_case(f, length, steps)) {
            panic!("[touch-outline] static example ({length}px, {steps} steps) failed: {e}");
        }
    }
    let result = runner().run(
        &(9.0f32..LONGEST_OUTLINE_DRAG, 1usize..=8),
        |(length, steps)| {
            boot(393, |f| run_outline_case(f, length, steps)).map_err(TestCaseError::fail)
        },
    );
    if let Err(e) = result {
        panic!("[touch-outline] property failed (shrunk): {e}");
    }
}
