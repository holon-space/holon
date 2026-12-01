//! Finger input as the Android platform layer delivers it to gpui.
//!
//! gpui-mobile (rev 49f07d2, `src/android/window.rs`) turns touches into
//! mouse and scroll-wheel events before gpui sees them; these helpers dispatch
//! that same event sequence into a test window. Momentum fling after the
//! finger lifts is not modelled.

use gpui::AnyWindowHandle;
use gpui::HeadlessAppContext;
use gpui::InputEvent;
use gpui::MouseButton;
use gpui::Pixels;
use gpui::Point;

/// The distance a finger travels before a touch is a scroll, not a tap.
/// shortcut: a copy of gpui-mobile `SCROLL_SLOP` (src/android/window.rs:1602),
/// replace when the fork exports its touch classifier (#1617).
pub const SCROLL_SLOP: f32 = 8.0;

fn dispatch(
    app: &mut HeadlessAppContext,
    window: AnyWindowHandle,
    events: Vec<gpui::PlatformInput>,
) {
    app.update(|cx| {
        window
            .update(cx, |_, win, cx| {
                for event in events {
                    win.dispatch_event(event, cx);
                }
            })
            .unwrap_or_else(|e| panic!("touch input: the window is gone: {e}"));
    });
}

fn assert_inside(app: &mut HeadlessAppContext, window: AnyWindowHandle, p: Point<Pixels>) {
    let size = app.update(|cx| {
        window
            .update(cx, |_, win, _| win.viewport_size())
            .unwrap_or_else(|e| panic!("touch input: the window is gone: {e}"))
    });
    assert!(
        p.x >= Pixels::ZERO && p.y >= Pixels::ZERO && p.x < size.width && p.y < size.height,
        "touch point {p:?} lies outside the {size:?} window"
    );
}

/// A finger that lands and lifts within the slop: gpui sees MouseDown and
/// MouseUp at the landing point when the finger lifts (window.rs:1735-1764).
pub fn touch_tap(app: &mut HeadlessAppContext, window: AnyWindowHandle, at: Point<Pixels>) {
    assert_inside(app, window, at);
    dispatch(
        app,
        window,
        vec![
            gpui::MouseDownEvent {
                position: at,
                button: MouseButton::Left,
                modifiers: Default::default(),
                click_count: 1,
                first_mouse: false,
            }
            .to_platform_input(),
            gpui::MouseUpEvent {
                position: at,
                button: MouseButton::Left,
                modifiers: Default::default(),
                click_count: 1,
            }
            .to_platform_input(),
        ],
    );
}

/// A finger drag from `from` to `to` in `steps` equal moves, one frame per
/// move. The sequence is the fork's for a drag past the slop:
/// - every move: MouseMove with the left button pressed (window.rs:1729);
/// - the first move past the slop: ScrollWheel `Started` with the delta from
///   the landing point; each later move: ScrollWheel `Moved` with its own delta
///   (window.rs:1678-1709, flushed once per frame at :1395-1430);
/// - the lift: ScrollWheel `Ended` with the rest of the delta, then MouseUp
///   (window.rs:1801, :1807). No MouseDown.
///
/// The caller settles the window afterwards.
pub fn touch_drag(
    app: &mut HeadlessAppContext,
    window: AnyWindowHandle,
    from: Point<Pixels>,
    to: Point<Pixels>,
    steps: usize,
) {
    assert!(steps >= 1, "a drag needs at least one move");
    let (fx, fy) = (f32::from(from.x), f32::from(from.y));
    let (tx, ty) = (f32::from(to.x), f32::from(to.y));
    assert!(
        ((tx - fx).powi(2) + (ty - fy).powi(2)).sqrt() > SCROLL_SLOP,
        "a drag from {from:?} to {to:?} stays within the {SCROLL_SLOP}px slop: that is a tap, \
         use touch_tap"
    );
    assert_inside(app, window, from);
    assert_inside(app, window, to);

    let point = |x: f32, y: f32| Point {
        x: Pixels::from(x),
        y: Pixels::from(y),
    };
    let wheel = |at: Point<Pixels>, dx: f32, dy: f32, phase: gpui::TouchPhase| {
        gpui::ScrollWheelEvent {
            position: at,
            delta: gpui::ScrollDelta::Pixels(point(dx, dy)),
            modifiers: Default::default(),
            touch_phase: phase,
        }
        .to_platform_input()
    };

    let mut scrolling_from: Option<(f32, f32)> = None;
    for k in 1..=steps {
        let t = k as f32 / steps as f32;
        let (x, y) = (fx + (tx - fx) * t, fy + (ty - fy) * t);
        let at = point(x, y);
        let mut frame = vec![
            gpui::MouseMoveEvent {
                position: at,
                pressed_button: Some(MouseButton::Left),
                modifiers: Default::default(),
            }
            .to_platform_input(),
        ];
        match scrolling_from {
            None => {
                let (dx, dy) = (x - fx, y - fy);
                if (dx * dx + dy * dy).sqrt() > SCROLL_SLOP {
                    frame.push(wheel(at, dx, dy, gpui::TouchPhase::Started));
                    scrolling_from = Some((x, y));
                }
            }
            Some((px, py)) => {
                frame.push(wheel(at, x - px, y - py, gpui::TouchPhase::Moved));
                scrolling_from = Some((x, y));
            }
        }
        dispatch(app, window, frame);
    }

    let (px, py) = scrolling_from.expect("the last move is past the slop, so the drag scrolls");
    dispatch(
        app,
        window,
        vec![
            wheel(to, tx - px, ty - py, gpui::TouchPhase::Ended),
            gpui::MouseUpEvent {
                position: to,
                button: MouseButton::Left,
                modifiers: Default::default(),
                click_count: 1,
            }
            .to_platform_input(),
        ],
    );
}
