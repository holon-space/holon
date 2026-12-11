//! Finger input as gpui-mobile delivers it to gpui.
//!
//! Every touch goes through the fork's own classifier
//! (`gpui_mobile::touch::TouchClassifier`), and the events it makes are
//! dispatched into a test window, one frame per touch. Momentum fling after
//! the finger lifts is not modelled.

use std::time::Duration;

use gpui::AnyWindowHandle;
use gpui::HeadlessAppContext;
use gpui::Pixels;
use gpui::Point;
use gpui_mobile::touch::Gesture;
use gpui_mobile::touch::LONG_PRESS;
pub use gpui_mobile::touch::SCROLL_SLOP;
use gpui_mobile::touch::Touch;
use gpui_mobile::touch::TouchAction;
use gpui_mobile::touch::TouchClassifier;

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

/// One finger on the Android path: pointer 0, a tap's click count 1.
struct Finger {
    classifier: TouchClassifier,
}

impl Finger {
    fn new() -> Self {
        Self {
            classifier: TouchClassifier::default(),
        }
    }

    fn touch(
        &mut self,
        app: &mut HeadlessAppContext,
        window: AnyWindowHandle,
        action: TouchAction,
        at: Point<Pixels>,
        time: Duration,
    ) {
        let gestures = self.classifier.touch(Touch {
            pointer: 0,
            action,
            x: f32::from(at.x),
            y: f32::from(at.y),
            at: time,
        });
        Self::send(app, window, gestures);
    }

    fn frame(&mut self, app: &mut HeadlessAppContext, window: AnyWindowHandle, time: Duration) {
        let gestures = self.classifier.frame(time).into_iter().collect();
        Self::send(app, window, gestures);
    }

    fn send(app: &mut HeadlessAppContext, window: AnyWindowHandle, gestures: Vec<Gesture>) {
        let events = gestures
            .into_iter()
            .flat_map(|g| g.platform_inputs(Default::default(), 1))
            .collect();
        dispatch(app, window, events);
    }
}

/// A finger that lands and lifts at once within the slop: a tap.
pub fn touch_tap(app: &mut HeadlessAppContext, window: AnyWindowHandle, at: Point<Pixels>) {
    assert_inside(app, window, at);
    let mut finger = Finger::new();
    finger.touch(app, window, TouchAction::Down, at, Duration::ZERO);
    finger.touch(app, window, TouchAction::Up, at, Duration::ZERO);
}

/// A finger that lands and rests still until the long-press time has passed,
/// then lifts. The fork's frame clock decides what gpui sees.
pub fn touch_long_press(app: &mut HeadlessAppContext, window: AnyWindowHandle, at: Point<Pixels>) {
    assert_inside(app, window, at);
    let mut finger = Finger::new();
    finger.touch(app, window, TouchAction::Down, at, Duration::ZERO);
    finger.frame(app, window, LONG_PRESS);
    finger.touch(app, window, TouchAction::Up, at, LONG_PRESS);
}

/// A finger drag from `from` to `to` in `steps` equal moves, one frame per
/// move, then the lift. The moves come 1 ms apart, so a drag never rests long
/// enough to be a long press. The caller settles the window afterwards.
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

    let mut finger = Finger::new();
    finger.touch(app, window, TouchAction::Down, from, Duration::ZERO);
    for k in 1..=steps {
        let t = k as f32 / steps as f32;
        let at = Point {
            x: Pixels::from(fx + (tx - fx) * t),
            y: Pixels::from(fy + (ty - fy) * t),
        };
        finger.touch(
            app,
            window,
            TouchAction::Move,
            at,
            Duration::from_millis(k as u64),
        );
    }
    finger.touch(
        app,
        window,
        TouchAction::Up,
        to,
        Duration::from_millis(steps as u64),
    );
}
