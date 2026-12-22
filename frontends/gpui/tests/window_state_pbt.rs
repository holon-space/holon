//! Rig W: the state of each Android window, in the fork's own module
//! (`gpui_mobile::window_state`), driven on the Mac.
//!
//! @pbt kind state-machine
//! @pbt covers android-window-state — a window starts empty, and its end
//!   changes nothing in another window
//!
//! Each drawn window runs in `Windows::run` on its own thread, as
//! `android_main` does; the test sends it the steps its loop and its event
//! handler take. Typed text comes from a further thread, as from the Java UI
//! thread. Windows overlap: a new one starts while older ones have quit and
//! not yet ended.
//!
//! What each property assures:
//! - a new window starts empty: no flag, no text, no quit, height 0, no bar
//!   style. Catches state that one window leaves for the next.
//! - a call from another thread reaches the newest living window, and with none
//!   it is an error with the call's name. Catches a current window that is set
//!   once, or a window that a panic left in the list.
//! - the end of a window changes nothing in another window and removes only
//!   itself from the list.
//! - each typed command is applied once, in order, in the window that was
//!   current when it was typed, or it is reported. Never both, never none.
//! - after the window has handled `Pause`, and after `SaveState`, no typed text
//!   waits.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread::JoinHandle;

use gpui_mobile::StatusBarContentStyle;
use gpui_mobile::SystemChromeStyle;
use gpui_mobile::window_state::Editor;
use gpui_mobile::window_state::NoWindow;
use gpui_mobile::window_state::Pending;
use gpui_mobile::window_state::TextInput;
use gpui_mobile::window_state::TextInputCommand;
use gpui_mobile::window_state::WindowCore;
use gpui_mobile::window_state::WindowId;
use gpui_mobile::window_state::Windows;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;

const DRAWN_PANIC: &str = "drawn panic of the window thread";

#[derive(Clone, Debug)]
enum Op {
    /// The event handler records an event.
    Event(Pending),
    /// One pass of the loop: apply text, then act on the recorded events.
    LoopPass,
    Frame,
    SaveState,
    Focus(bool),
    InitDone,
    Height(f32),
    Bar(SystemChromeStyle),
    Quit,
    End,
    Panic,
}

#[derive(Clone, Debug)]
enum Typed {
    Replace,
    Mark,
    Unmark,
    Enter,
}

#[derive(Clone, Debug)]
enum Action {
    Start {
        enter_blurs: bool,
    },
    Type(Typed),
    Window(usize, Op),
    /// The handler records `Pause`, the loop takes it, then maybe a frame.
    Paused(usize, bool),
}

fn pending_strategy() -> impl Strategy<Value = Pending> {
    prop::sample::select(Pending::ALL.to_vec())
}

fn bar_strategy() -> impl Strategy<Value = SystemChromeStyle> {
    (
        prop::option::of(prop::sample::select(vec![0x101010u32, 0xffffff])),
        prop::bool::ANY,
    )
        .prop_map(|(color, light)| SystemChromeStyle {
            status_bar_color: color,
            status_bar_style: if light {
                StatusBarContentStyle::Light
            } else {
                StatusBarContentStyle::Dark
            },
            navigation_bar_color: color,
        })
}

fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => pending_strategy().prop_map(Op::Event),
        3 => Just(Op::Event(Pending::Pause)),
        4 => Just(Op::LoopPass),
        3 => Just(Op::Frame),
        2 => Just(Op::SaveState),
        3 => prop::bool::ANY.prop_map(Op::Focus),
        1 => Just(Op::InitDone),
        2 => prop::sample::select(vec![0.0f32, 120.0, 300.5]).prop_map(Op::Height),
        2 => bar_strategy().prop_map(Op::Bar),
        3 => Just(Op::Quit),
        3 => Just(Op::End),
        1 => Just(Op::Panic),
    ]
}

fn action_strategy() -> impl Strategy<Value = Action> {
    prop_oneof![
        3 => prop::bool::ANY.prop_map(|enter_blurs| Action::Start { enter_blurs }),
        5 => prop_oneof![
            3 => Just(Typed::Replace),
            1 => Just(Typed::Mark),
            1 => Just(Typed::Unmark),
            1 => Just(Typed::Enter),
        ]
        .prop_map(Action::Type),
        12 => (0..5usize, op_strategy()).prop_map(|(i, op)| Action::Window(i, op)),
        2 => (0..5usize, prop::bool::ANY).prop_map(|(i, frame)| Action::Paused(i, frame)),
    ]
}

/// What the editor of one window received, as tokens comparable with what was
/// typed: `R<n>`, `M<n>`, `U`, `E`.
type AppliedLog = Arc<Mutex<HashMap<WindowId, Vec<String>>>>;

struct TestEditor {
    window: WindowId,
    focused: bool,
    enter_blurs: bool,
    log: AppliedLog,
}

impl TestEditor {
    fn record(&self, token: String) {
        self.log
            .lock()
            .unwrap()
            .entry(self.window)
            .or_default()
            .push(token);
    }
}

struct Input<'a>(&'a TestEditor);

impl TextInput for Input<'_> {
    fn replace_text(&mut self, _: std::ops::Range<usize>, text: &str) {
        self.0.record(format!("R{text}"));
    }
    fn set_marked_text(
        &mut self,
        _: std::ops::Range<usize>,
        text: &str,
        _: std::ops::Range<usize>,
    ) {
        self.0.record(format!("M{text}"));
    }
    fn unmark_text(&mut self) {
        self.0.record("U".to_string());
    }
}

impl Editor for TestEditor {
    fn with_focused<R>(&mut self, f: impl FnOnce(&mut dyn TextInput) -> R) -> Option<R> {
        if !self.focused {
            return None;
        }
        Some(f(&mut Input(self)))
    }
    fn key_enter(&mut self) {
        assert!(
            self.focused,
            "a soft Return was dispatched with no focused editor"
        );
        self.record("E".to_string());
        if self.enter_blurs {
            self.focused = false;
        }
    }
}

/// What a window thread tells the test after a step.
#[derive(Debug, Default)]
struct StepReply {
    pause_taken: bool,
}

struct LiveWindow {
    id: WindowId,
    core: Arc<WindowCore>,
    steps: mpsc::Sender<(Op, mpsc::Sender<StepReply>)>,
    thread: JoinHandle<()>,
}

#[derive(Debug, Clone, PartialEq)]
struct Snapshot {
    pending: Vec<bool>,
    init_done: bool,
    quit: bool,
    waiting: usize,
    height: f32,
    bar: Option<SystemChromeStyle>,
    reported: usize,
}

fn snapshot(core: &WindowCore) -> Snapshot {
    Snapshot {
        pending: Pending::ALL.iter().map(|p| core.is_pending(*p)).collect(),
        init_done: core.init_done(),
        quit: core.quit_requested(),
        waiting: core.waiting_text_len(),
        height: core.keyboard_height(),
        bar: core.bar_style(),
        reported: core.reported_text(),
    }
}

/// The loop of one window, as `run_event_loop` takes these steps.
fn window_body(
    window: &Arc<WindowCore>,
    mut editor: TestEditor,
    steps: mpsc::Receiver<(Op, mpsc::Sender<StepReply>)>,
) {
    for (op, reply) in steps {
        let mut step = StepReply::default();
        match op {
            Op::Event(event) => window.set_pending(event),
            Op::LoopPass => {
                window.apply_text(&mut editor);
                step.pause_taken = window.take_pause(&mut editor);
                for event in Pending::ALL {
                    if event != Pending::Pause {
                        window.take_pending(event);
                    }
                }
            }
            Op::Frame => {
                window.apply_text(&mut editor);
                window.take_render_dirty();
            }
            Op::SaveState => {
                window.settle_text(&mut editor, "SaveState");
            }
            Op::Focus(focused) => editor.focused = focused,
            Op::InitDone => window.set_init_done(true),
            Op::Height(height) => window.set_keyboard_height(height),
            Op::Bar(style) => {
                window.replace_bar_style(style);
            }
            Op::Quit => window.request_quit(),
            Op::End => {
                window.settle_text(&mut editor, "the end of the loop");
                reply.send(step).unwrap();
                return;
            }
            Op::Panic => {
                reply.send(step).unwrap();
                panic!("{DRAWN_PANIC}");
            }
        }
        reply.send(step).unwrap();
    }
    panic!("the test dropped the steps of a living window");
}

#[derive(Default)]
struct DrawCounts {
    start_before_older_end: AtomicUsize,
    text_waits_at_end_focused: AtomicUsize,
    text_waits_at_end_unfocused: AtomicUsize,
    panic: AtomicUsize,
    pause_then_nothing: AtomicUsize,
    pause_then_frame: AtomicUsize,
    no_window_call: AtomicUsize,
}

impl DrawCounts {
    fn bump(counter: &AtomicUsize) {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

struct Case<'a> {
    windows: Arc<Windows<WindowCore>>,
    log: AppliedLog,
    live: Vec<LiveWindow>,
    /// Per window, the tokens typed while it was current.
    typed: HashMap<WindowId, Vec<String>>,
    /// Typed while no window lived: the call was an error.
    typed_without_window: usize,
    focus: HashMap<WindowId, bool>,
    /// The window whose last step was a `Pause` that its loop took.
    paused_last: HashMap<WindowId, bool>,
    ended: Vec<Arc<WindowCore>>,
    next_text: usize,
    counts: &'a DrawCounts,
}

impl Case<'_> {
    fn current(&self) -> Option<WindowId> {
        self.live.last().map(|w| w.id)
    }

    fn check_current(&self) -> Result<(), TestCaseError> {
        let listed = self.windows.living_ids();
        for window in &self.live {
            prop_assert!(
                listed.contains(&window.id),
                "the end of another window removed window {:?} from the list {:?}",
                window.id,
                listed
            );
        }
        let reached = self.windows.with_current("probe", |w| w.id());
        match self.current() {
            Some(id) => prop_assert_eq!(
                reached,
                Ok(id),
                "a call must reach the newest living window"
            ),
            None => prop_assert_eq!(
                reached,
                Err(NoWindow { call: "probe" }),
                "with no window a call is an error"
            ),
        }
        prop_assert_eq!(
            listed,
            self.live.iter().map(|w| w.id).collect::<Vec<_>>(),
            "only living windows can be reached, newest last"
        );
        Ok(())
    }

    fn start(&mut self, enter_blurs: bool) -> Result<(), TestCaseError> {
        if self.live.iter().any(|w| w.core.quit_requested()) {
            DrawCounts::bump(&self.counts.start_before_older_end);
        }
        let (ready_tx, ready_rx) = mpsc::channel();
        let (steps_tx, steps_rx) = mpsc::channel();
        let windows = Arc::clone(&self.windows);
        let log = Arc::clone(&self.log);
        let thread = std::thread::spawn(move || {
            windows.run(
                |core| core,
                move |window| {
                    let editor = TestEditor {
                        window: window.id(),
                        focused: false,
                        enter_blurs,
                        log,
                    };
                    ready_tx.send(Arc::clone(window)).unwrap();
                    window_body(window, editor, steps_rx);
                },
            )
        });
        let core = ready_rx
            .recv()
            .expect("the window thread died before it started");
        let fresh = snapshot(&core);
        prop_assert_eq!(
            fresh,
            Snapshot {
                pending: vec![false; Pending::ALL.len()],
                init_done: false,
                quit: false,
                waiting: 0,
                height: 0.0,
                bar: None,
                reported: 0,
            },
            "a new window must see nothing of an earlier one"
        );
        let id = core.id();
        prop_assert!(
            !self.live.iter().any(|w| w.id == id) && !self.ended.iter().any(|c| c.id() == id),
            "each window has its own number"
        );
        self.focus.insert(id, false);
        self.live.push(LiveWindow {
            id,
            core,
            steps: steps_tx,
            thread,
        });
        self.check_current()
    }

    fn type_text(&mut self, typed: Typed) -> Result<(), TestCaseError> {
        self.next_text += 1;
        let n = self.next_text;
        let (command, token) = match typed {
            Typed::Replace => (
                TextInputCommand::ReplaceText {
                    range_utf16: 0..0,
                    text: n.to_string(),
                },
                format!("R{n}"),
            ),
            Typed::Mark => (
                TextInputCommand::SetMarkedText {
                    range_utf16: 0..0,
                    text: n.to_string(),
                    selected_utf16: 0..0,
                },
                format!("M{n}"),
            ),
            Typed::Unmark => (TextInputCommand::UnmarkText, "U".to_string()),
            Typed::Enter => (TextInputCommand::KeyEnter, "E".to_string()),
        };
        let windows = Arc::clone(&self.windows);
        let reached = std::thread::spawn(move || {
            windows.with_current("push_text", |w| {
                w.push_text(command);
                w.id()
            })
        })
        .join()
        .expect("the typing thread panicked");
        match self.current() {
            Some(id) => {
                prop_assert_eq!(
                    reached,
                    Ok(id),
                    "typed text must reach the newest living window"
                );
                self.typed.entry(id).or_default().push(token);
                self.paused_last.insert(id, false);
            }
            None => {
                prop_assert_eq!(
                    reached,
                    Err(NoWindow { call: "push_text" }),
                    "typing with no window is an error with the call's name"
                );
                DrawCounts::bump(&self.counts.no_window_call);
                self.typed_without_window += 1;
            }
        }
        Ok(())
    }

    fn step(&mut self, index: usize, op: Op) -> Result<(), TestCaseError> {
        if self.live.is_empty() {
            return Ok(());
        }
        let index = index % self.live.len();
        let id = self.live[index].id;
        let ends = matches!(op, Op::End | Op::Panic);
        if ends {
            let waiting = self.live[index].core.waiting_text_len() > 0;
            if waiting && self.focus[&id] {
                DrawCounts::bump(&self.counts.text_waits_at_end_focused);
            }
            if waiting && !self.focus[&id] {
                DrawCounts::bump(&self.counts.text_waits_at_end_unfocused);
            }
            if matches!(op, Op::Panic) {
                DrawCounts::bump(&self.counts.panic);
            }
            if self.paused_last.get(&id).copied().unwrap_or(false) {
                DrawCounts::bump(&self.counts.pause_then_nothing);
            }
        }
        if matches!(op, Op::Frame) && self.paused_last.get(&id).copied().unwrap_or(false) {
            DrawCounts::bump(&self.counts.pause_then_frame);
        }
        if let Op::Focus(focused) = op {
            self.focus.insert(id, focused);
        }
        let others_before: Vec<(WindowId, Snapshot)> = self
            .live
            .iter()
            .filter(|w| w.id != id)
            .map(|w| (w.id, snapshot(&w.core)))
            .collect();

        let (reply_tx, reply_rx) = mpsc::channel();
        self.live[index]
            .steps
            .send((op.clone(), reply_tx))
            .expect("the window thread is gone");
        let reply = reply_rx.recv().expect("the window thread did not answer");

        if ends {
            let window = self.live.remove(index);
            let joined = window.thread.join();
            match op {
                Op::Panic => prop_assert!(
                    joined.is_err(),
                    "the drawn panic must reach the thread's end"
                ),
                _ => prop_assert!(joined.is_ok(), "the window thread panicked"),
            }
            prop_assert_eq!(
                window.core.waiting_text_len(),
                0,
                "after its end, no typed text waits in a window"
            );
            self.ended.push(window.core);
            let others_after: Vec<(WindowId, Snapshot)> = self
                .live
                .iter()
                .map(|w| (w.id, snapshot(&w.core)))
                .collect();
            prop_assert_eq!(
                others_after,
                others_before,
                "the end of a window changed another window"
            );
            self.check_current()?;
        } else {
            self.paused_last.insert(id, reply.pause_taken);
            let core = &self.live[index].core;
            if reply.pause_taken {
                prop_assert_eq!(
                    core.waiting_text_len(),
                    0,
                    "typed text waits after the window handled Pause"
                );
                prop_assert!(
                    !core.has_waiting_text(),
                    "the flag says text waits after Pause"
                );
            }
            if matches!(op, Op::SaveState) {
                prop_assert_eq!(
                    core.waiting_text_len(),
                    0,
                    "typed text waits after SaveState"
                );
            }
            let others_after: Vec<(WindowId, Snapshot)> = self
                .live
                .iter()
                .filter(|w| w.id != id)
                .map(|w| (w.id, snapshot(&w.core)))
                .collect();
            prop_assert_eq!(
                others_after,
                others_before,
                "a step of one window changed another window"
            );
        }
        Ok(())
    }

    /// Ends every window and checks that each typed command was applied once,
    /// in order, in its own window, or reported.
    fn finish(mut self) -> Result<(), TestCaseError> {
        while !self.live.is_empty() {
            self.step(0, Op::End)?;
        }
        let log = self.log.lock().unwrap().clone();
        for core in &self.ended {
            let id = core.id();
            let typed = self.typed.get(&id).cloned().unwrap_or_default();
            let applied = log.get(&id).cloned().unwrap_or_default();
            let mut rest = typed.iter();
            for token in &applied {
                prop_assert!(
                    rest.any(|t| t == token),
                    "window {:?} applied {:?}, which was not typed into it (or not in this order); typed {:?}, applied {:?}",
                    id,
                    token,
                    typed,
                    applied
                );
            }
            prop_assert_eq!(
                applied.len() + core.reported_text(),
                typed.len(),
                "in window {:?} applied {:?} plus {} reported must be all that was typed: {:?}",
                id,
                applied,
                core.reported_text(),
                typed
            );
        }
        prop_assert!(
            log.keys()
                .all(|id| self.ended.iter().any(|c| c.id() == *id)),
            "text was applied in a window that never started"
        );
        Ok(())
    }
}

fn run_case(actions: Vec<Action>, counts: &DrawCounts) -> Result<(), TestCaseError> {
    let mut case = Case {
        windows: Arc::new(Windows::new()),
        log: Arc::default(),
        live: Vec::new(),
        typed: HashMap::new(),
        typed_without_window: 0,
        focus: HashMap::new(),
        paused_last: HashMap::new(),
        ended: Vec::new(),
        next_text: 0,
        counts,
    };
    case.check_current()?;
    for action in actions {
        match action {
            Action::Start { enter_blurs } => {
                if case.live.len() < 5 {
                    case.start(enter_blurs)?;
                }
            }
            Action::Type(typed) => case.type_text(typed)?,
            Action::Window(index, op) => case.step(index, op)?,
            Action::Paused(index, frame) => {
                case.step(index, Op::Event(Pending::Pause))?;
                case.step(index, Op::LoopPass)?;
                if frame {
                    case.step(index, Op::Frame)?;
                }
            }
        }
    }
    case.finish()
}

/// Holds each event, each kind of typed text and each step of a window.
fn fixed_case() -> Vec<Action> {
    let bar = |status_bar_style| {
        Op::Bar(SystemChromeStyle {
            status_bar_color: Some(0x101010),
            status_bar_style,
            navigation_bar_color: None,
        })
    };
    let typed = [Typed::Replace, Typed::Mark, Typed::Unmark, Typed::Enter].map(Action::Type);
    let mut actions = vec![
        Action::Type(Typed::Replace),
        Action::Start { enter_blurs: false },
        Action::Window(0, Op::InitDone),
        Action::Window(0, Op::Focus(true)),
        Action::Window(0, Op::Height(300.5)),
        Action::Window(0, bar(StatusBarContentStyle::Light)),
        Action::Window(0, bar(StatusBarContentStyle::Dark)),
    ];
    for event in Pending::ALL {
        actions.push(Action::Window(0, Op::Event(event)));
        actions.push(Action::Window(0, Op::LoopPass));
    }
    actions.extend(typed.clone());
    actions.extend([
        Action::Paused(0, true),
        Action::Start { enter_blurs: true },
        Action::Window(1, Op::Focus(true)),
    ]);
    actions.extend(typed.clone());
    actions.push(Action::Window(1, Op::SaveState));
    actions.extend(typed);
    actions.extend([
        Action::Window(1, Op::Focus(false)),
        Action::Paused(1, false),
        Action::Window(0, Op::Quit),
        Action::Window(0, Op::Frame),
        Action::Window(0, Op::End),
        Action::Window(0, Op::Panic),
    ]);
    actions
}

fn quiet_drawn_panics() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let drawn = info
            .payload()
            .downcast_ref::<String>()
            .is_some_and(|s| s == DRAWN_PANIC);
        if !drawn {
            default(info);
        }
    }));
}

#[test]
fn each_window_has_its_own_state() {
    quiet_drawn_panics();
    let counts = DrawCounts::default();
    let mut runner = TestRunner::new(Config {
        cases: 512,
        failure_persistence: None,
        ..Config::default()
    });
    run_case(fixed_case(), &counts).unwrap_or_else(|e| panic!("the fixed case: {e}"));
    let actions = prop::collection::vec(action_strategy(), 1..60);
    runner
        .run(&actions, |actions| run_case(actions, &counts))
        .unwrap_or_else(|e| panic!("{e}"));

    let required = [
        (
            "a start before the older end",
            &counts.start_before_older_end,
        ),
        (
            "text that waits at the end, focused editor",
            &counts.text_waits_at_end_focused,
        ),
        (
            "text that waits at the end, no focused editor",
            &counts.text_waits_at_end_unfocused,
        ),
        ("a panic", &counts.panic),
        ("Pause, then nothing any more", &counts.pause_then_nothing),
        ("Pause, then a frame", &counts.pause_then_frame),
        ("a call with no window", &counts.no_window_call),
    ];
    for (name, count) in required {
        let count = count.load(Ordering::Relaxed);
        println!("draw count: {name}: {count}");
        assert!(
            count >= 20,
            "too few draws of \"{name}\": {count} in 512 cases, need 20"
        );
    }
}
