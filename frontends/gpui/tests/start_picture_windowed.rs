//! The first window of a start, not the real root of the pages: a stand-in for
//! the pages counts what reaches it. The real pages take this window in
//! `window_joins_session_windowed_pbt`.
//!
//! @pbt kind windowed
//! @pbt covers start-picture — a window is there while any step of a start is
//! held, it names the step from 1 s after the start of the process, or after
//! its own begin when a start before it failed, the error or the pages take
//! its place in the same window, a key or a touch before the pages does nothing
//! @pbt overlaps running_session_slot_pbt — kept: that rig has no window to
//! look at

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;

use futures::future::BoxFuture;
use gpui::AnyWindowHandle;
use gpui::AssetSource;
use gpui::Context;
use gpui::FocusHandle;
use gpui::InteractiveElement;
use gpui::IntoElement;
use gpui::KeyDownEvent;
use gpui::KeyUpEvent;
use gpui::Keystroke;
use gpui::MouseButton;
use gpui::MouseDownEvent;
use gpui::MouseUpEvent;
use gpui::ParentElement;
use gpui::Pixels;
use gpui::PlatformInput;
use gpui::Point;
use gpui::Render;
use gpui::StatefulInteractiveElement;
use gpui::Styled;
use gpui::TestApp;
use gpui::Window;
use gpui::div;
use gpui::point;
use gpui::px;
use holon_api::Clock;
use holon_api::Mono;
use holon_app::BootComponent;
use holon_app::BootError;
use holon_app::BootStage;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::starting::StartStep;
use holon_gpui::boot_error_view::show_boot_error;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::geometry::TransparentTracker;
use holon_gpui::running_session::SessionSlot;
use holon_gpui::start_view::ProcessStart;
use holon_gpui::start_view::QUIET;
use holon_gpui::start_view::open_start_window;
use holon_gpui::start_view::step_text;
use proptest::prelude::Just;
use proptest::prelude::ProptestConfig;
use proptest::prelude::Strategy;
use proptest::prelude::any;
use proptest::prelude::prop_oneof;
use proptest::proptest;

use crate::pbt_harness::settle::HANG_DEADLINE;
use crate::pbt_harness::settle::poll_until;

const PAGES: &str = "the pages";
const CAUSE: &str = "planted failure of the start";
const WAY_OUT: &str = "Close Holon and open it again";
const WAIT: Duration = Duration::from_secs(20);

#[derive(Debug, Default)]
struct ProcessClock(AtomicU64);

impl Clock for ProcessClock {
    fn now_millis(&self) -> i64 {
        unreachable!("the start view reads only the monotonic clock")
    }

    fn now(&self) -> Mono {
        Mono::from_origin(self.elapsed())
    }

    fn sleep_until(&self, _: Mono) -> BoxFuture<'static, ()> {
        unreachable!("the start view waits on the executor of its window")
    }

    fn sleep_blocking(&self, _: Duration) {
        unreachable!("the start view never blocks")
    }

    fn utc_offset_seconds_at(&self, _: i64) -> i32 {
        unreachable!("the start view reads only the monotonic clock")
    }
}

impl ProcessClock {
    fn elapsed(&self) -> Duration {
        Duration::from_millis(self.0.load(Ordering::SeqCst))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Touch {
    No,
    Whole,
    /// Down before the pages, up after them.
    Half,
}

#[derive(Clone, Debug)]
struct Hold {
    /// `None` holds the boot before it names a step of its own.
    step: Option<StartStep>,
    millis: u64,
    touch: Touch,
    second_window: bool,
}

#[derive(Clone, Debug)]
struct Case {
    millis_before_window: u64,
    holds: Vec<Hold>,
    fails: bool,
    /// How long the next start in the same process takes, after a failed one.
    next_millis: u64,
}

fn millis() -> impl Strategy<Value = u64> {
    prop_oneof![Just(0), Just(1), Just(999), Just(1000), 0..1500u64]
}

fn hold(step: Option<StartStep>) -> impl Strategy<Value = Hold> {
    let touch = prop_oneof![Just(Touch::No), Just(Touch::Whole), Just(Touch::Half)];
    (millis(), touch, any::<bool>()).prop_map(move |(millis, touch, second_window)| Hold {
        step,
        millis,
        touch,
        second_window,
    })
}

fn case() -> impl Strategy<Value = Case> {
    let named = prop_oneof![
        Just(StartStep::Opening),
        Just(StartStep::Joining),
        Just(StartStep::ReadingFiles)
    ]
    .prop_flat_map(|step| hold(Some(step)));
    (
        millis(),
        hold(None),
        proptest::collection::vec(named, 0..4),
        any::<bool>(),
        millis(),
    )
        .prop_map(
            |(millis_before_window, first, named, fails, next_millis)| Case {
                millis_before_window,
                holds: std::iter::once(first).chain(named).collect(),
                fails,
                next_millis,
            },
        )
}

fn fixed_cases() -> Vec<Case> {
    let held = |step, millis| Hold {
        step,
        millis,
        touch: Touch::No,
        second_window: false,
    };
    let case = |holds, fails| Case {
        millis_before_window: 0,
        holds,
        fails,
        next_millis: 1000,
    };
    vec![
        case(vec![held(None, 1000)], false),
        case(
            vec![
                held(None, 0),
                held(Some(StartStep::Joining), 1000),
                held(Some(StartStep::ReadingFiles), 1),
            ],
            false,
        ),
        // The error comes before the text is due.
        case(vec![held(None, 1)], true),
        case(vec![held(Some(StartStep::ReadingFiles), 1200)], true),
        // The process is old, but the next start in it is short.
        Case {
            next_millis: 999,
            ..case(vec![held(None, 1200)], true)
        },
        // A second window of the phone opens during the start.
        case(
            vec![
                held(None, 1000),
                Hold {
                    second_window: true,
                    ..held(Some(StartStep::ReadingFiles), 1)
                },
            ],
            false,
        ),
        case(
            vec![Hold {
                second_window: true,
                ..held(None, 1000)
            }],
            true,
        ),
        case(
            vec![Hold {
                touch: Touch::Half,
                ..held(Some(StartStep::Opening), 1000)
            }],
            false,
        ),
    ]
}

/// The pages: they count the keys and touches that act on them.
struct Pages {
    focus: FocusHandle,
    acted: Rc<Cell<usize>>,
    bounds: BoundsRegistry,
}

impl Render for Pages {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let act = |acted: &Rc<Cell<usize>>| {
            let acted = acted.clone();
            move || acted.set(acted.get() + 1)
        };
        let (key, click) = (act(&self.acted), act(&self.acted));
        div()
            .id("pages")
            .size_full()
            .track_focus(&self.focus)
            .on_key_down(move |_, _, _| key())
            .on_click(move |_, _, _| click())
            .child(
                TransparentTracker::new(
                    "pages-text".to_string(),
                    "pages",
                    self.bounds.clone(),
                    div().child(PAGES).into_any_element(),
                )
                .with_displayed_text(PAGES),
            )
    }
}

struct PhoneWindow {
    handle: AnyWindowHandle,
    bounds: BoundsRegistry,
    acted: Rc<Cell<usize>>,
}

impl PhoneWindow {
    fn texts(&self) -> Vec<String> {
        self.bounds.flush();
        self.bounds
            .all_elements()
            .into_iter()
            .filter_map(|(_, e)| e.displayed_text.as_deref().map(str::to_string))
            .collect()
    }
}

/// One held point of a boot.
struct Held {
    step: Option<StartStep>,
    go: mpsc::Sender<()>,
}

struct Rig {
    app: TestApp,
    clock: Arc<ProcessClock>,
    slot: &'static SessionSlot<()>,
    held: (mpsc::Sender<Held>, mpsc::Receiver<Held>),
    windows: Vec<PhoneWindow>,
}

impl Rig {
    fn new() -> Self {
        let clock = Arc::new(ProcessClock::default());
        Self {
            app: TestApp::with_text_system_and_assets(
                gpui_platform::current_text_system(),
                Arc::new(()) as Arc<dyn AssetSource>,
            ),
            slot: Box::leak(Box::new(SessionSlot::new(ProcessStart::now(clock.clone())))),
            clock,
            held: mpsc::channel(),
            windows: Vec::new(),
        }
    }

    /// Opens a window as `mobile::open_holon_window` does. If it boots, its
    /// boot stops at each of `steps`.
    fn open_window(&mut self, steps: Vec<Option<StartStep>>, fails: bool) {
        let bounds = BoundsRegistry::new();
        let acted = Rc::new(Cell::new(0));
        let before = self.app.windows();
        let held = Mutex::new(self.held.0.clone());
        let slot = self.slot;
        let (pages_bounds, pages_acted) = (bounds.clone(), acted.clone());
        let view_bounds = bounds.clone();
        self.app.update(|cx| {
            open_start_window(
                cx,
                slot,
                view_bounds,
                || 0.0,
                move |starting| {
                    for step in steps {
                        if let Some(step) = step {
                            starting.runs(step);
                        }
                        let (go, gone) = mpsc::channel();
                        let point = Held { step, go };
                        held.lock().unwrap().send(point).expect("the test listens");
                        gone.recv().expect("the test releases each step");
                    }
                    if fails {
                        return Err(BootError::new(
                            BootComponent::Turso,
                            BootStage::EngineResolve,
                            anyhow::anyhow!(CAUSE),
                        ));
                    }
                    Ok(())
                },
                move |cx, window, _| {
                    window
                        .update(cx, |_, window, cx| {
                            window.replace_root(cx, |window, cx| {
                                let focus = cx.focus_handle();
                                window.focus(&focus, cx);
                                Pages {
                                    focus,
                                    acted: pages_acted,
                                    bounds: pages_bounds,
                                }
                            });
                        })
                        .expect("the window of the start takes the pages");
                    Ok(())
                },
                |e, show| {
                    show_boot_error(&e, None, show, |e| {
                        panic!("the error is not on screen: {e:#}")
                    })
                },
            )
        });
        let opened: Vec<_> = self
            .app
            .windows()
            .into_iter()
            .filter(|w| !before.contains(w))
            .collect();
        assert_eq!(opened.len(), 1, "no window while a step is held");
        self.windows.push(PhoneWindow {
            handle: opened[0],
            bounds,
            acted,
        });
    }

    fn next_hold(&mut self) -> Held {
        let mut held = None;
        poll_until(HANG_DEADLINE.at_most(WAIT), || {
            // A window that waited for a failed start begins the next one.
            self.app.run_until_parked();
            held = self.held.1.try_recv().ok();
            held.is_some()
        });
        self.app.run_until_parked();
        held.expect("the boot reaches its next step")
    }

    fn pass(&mut self, millis: u64) {
        self.clock.0.fetch_add(millis, Ordering::SeqCst);
        self.app.advance_clock(Duration::from_millis(millis));
        self.app.run_until_parked();
    }

    fn send(&mut self, window: usize, input: PlatformInput) {
        let handle = self.windows[window].handle;
        self.app.update(|cx| {
            handle
                .update(cx, |_, window, cx| {
                    window.dispatch_event(input, cx);
                })
                .expect("the window lives")
        });
    }

    fn press(&mut self, window: usize) {
        self.send(
            window,
            PlatformInput::KeyDown(KeyDownEvent {
                keystroke: Keystroke::parse("a").unwrap(),
                is_held: false,
                prefer_character_input: false,
            }),
        );
        self.send(
            window,
            PlatformInput::MouseDown(MouseDownEvent {
                position: middle(),
                button: MouseButton::Left,
                click_count: 1,
                ..Default::default()
            }),
        );
    }

    fn release(&mut self, window: usize) {
        self.send(
            window,
            PlatformInput::KeyUp(KeyUpEvent {
                keystroke: Keystroke::parse("a").unwrap(),
            }),
        );
        self.send(
            window,
            PlatformInput::MouseUp(MouseUpEvent {
                position: middle(),
                button: MouseButton::Left,
                click_count: 1,
                ..Default::default()
            }),
        );
    }

    fn expect_step(&mut self, step: StartStep, when: &str) {
        let want: Vec<String> = (self.clock.elapsed() >= QUIET)
            .then(|| step_text(step).to_string())
            .into_iter()
            .collect();
        for (n, window) in self.windows.iter().enumerate() {
            assert_eq!(
                window.texts(),
                want,
                "window {n} {when}, {:?} after the start of the process",
                self.clock.elapsed()
            );
        }
    }

    fn wait_for_text(&mut self, window: usize, what: &str, met: impl Fn(&[String]) -> bool) {
        let shown = poll_until(HANG_DEADLINE.at_most(WAIT), || {
            self.app.run_until_parked();
            met(&self.windows[window].texts())
        });
        assert!(
            shown,
            "window {window} does not show {what}, but {:?}",
            self.windows[window].texts()
        );
    }

    fn expect_pages(&mut self, window: usize) {
        self.wait_for_text(window, "only the pages", |t| t == [PAGES]);
        self.release(window);
        let acted = self.windows[window].acted.clone();
        assert_eq!(acted.get(), 0, "a key or touch before the pages acted");
        self.press(window);
        self.release(window);
        assert_eq!(acted.get(), 2, "the pages take a key and a touch");
    }
}

fn middle() -> Point<Pixels> {
    point(px(100.0), px(100.0))
}

fn run(case: &Case) {
    eprintln!("start picture case: {case:?}");
    let mut rig = Rig::new();
    rig.pass(case.millis_before_window);
    let steps = case.holds.iter().map(|h| h.step).collect();
    rig.open_window(steps, case.fails);
    let mut shown = StartStep::Opening;
    for hold in &case.holds {
        let held = rig.next_hold();
        shown = held.step.unwrap_or(shown);
        rig.expect_step(shown, "when the step begins");
        if hold.second_window && rig.windows.len() == 1 {
            rig.open_window(vec![None], false);
            rig.expect_step(shown, "beside a second window");
        }
        for window in 0..rig.windows.len() {
            if hold.touch != Touch::No {
                rig.press(window);
            }
            if hold.touch == Touch::Whole {
                rig.release(window);
            }
        }
        rig.expect_step(shown, "after a key and a touch");
        rig.pass(hold.millis);
        rig.expect_step(shown, "while the step is held");
        held.go.send(()).expect("the boot waits");
    }
    let count = rig.windows.len();
    if case.fails {
        let failed =
            |t: &[String]| matches!(t, [text] if text.contains(CAUSE) && text.contains(WAY_OUT));
        rig.wait_for_text(0, "the error with the way out", failed);
        // A second window starts Holon again; the first keeps its error. A
        // window that already waited keeps the text that it shows.
        let mut speaks = count == 2 && rig.clock.elapsed() >= QUIET;
        if count == 1 {
            rig.open_window(vec![None], false);
        }
        let held = rig.next_hold();
        for (millis, when) in [(0, "begins"), (case.next_millis, "is held")] {
            rig.pass(millis);
            speaks |= millis >= 1000;
            let want: &[&str] = if speaks {
                &[step_text(StartStep::Opening)]
            } else {
                &[]
            };
            assert_eq!(rig.windows[1].texts(), want, "the next start {when}");
        }
        held.go.send(()).expect("the boot waits");
        rig.expect_pages(1);
        rig.wait_for_text(0, "the error after the next start", failed);
    } else {
        for window in 0..count {
            rig.expect_pages(window);
        }
    }
    assert_eq!(
        rig.app.windows().len(),
        rig.windows.len(),
        "a start opens one window"
    );
}

#[test]
fn the_first_window_says_what_the_start_does() {
    for case in fixed_cases() {
        run(&case);
    }
    proptest!(ProptestConfig { cases: 64, failure_persistence: None, ..ProptestConfig::default() },
        |(case in case())| run(&case));
}
