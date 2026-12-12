//! The on-screen keyboard, headless: taps land on the key caps read off the
//! drawn screen, and the keys the keyboard types go through the hardware-key
//! edit path (`keys_of`, then `edit_buffer`). The text that comes out must
//! equal the text the tapped labels name.

use std::time::Duration;

use blit::FrameInfo;
use blit::PhysicalSize;
use blit::Point;
use blit::Ui;
use blit::input::Input;
use blit::input::Modifiers;
use blit::input::MouseButton;
use blit_tui::TuiContext;
use holon_frontend::cell::TextOp;
use proptest::prelude::*;
use proptest::sample::Index;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use crate::app_main::BufferEdit;
use crate::app_main::EditExit;
use crate::app_main::edit_buffer;
use crate::app_main::keys_of;
use crate::keyboard::Keyboard;

const COLUMNS: u16 = 80;
const ROWS: u16 = 24;

/// A key cap as drawn: its label and the cell of its first character.
#[derive(Clone, Debug)]
struct Cap {
    label: String,
    col: i32,
    row: i32,
}

fn separator(c: char) -> bool {
    c.is_whitespace() || ('\u{2500}'..='\u{257F}').contains(&c)
}

/// The caps on a screen: runs of characters between spaces and box lines.
fn caps_of(screen: &str) -> Vec<Cap> {
    let mut caps = Vec::new();
    for (row, line) in screen.lines().enumerate() {
        assert!(
            line.chars().all(|c| c.is_ascii() || separator(c)),
            "cap columns are read as char positions, so the keyboard draws ASCII and box lines \
             only: {line:?}"
        );
        let mut label = String::new();
        let mut start = 0;
        for (col, c) in line.chars().chain([' ']).enumerate() {
            if separator(c) {
                if !label.is_empty() {
                    caps.push(Cap {
                        label: std::mem::take(&mut label),
                        col: start as i32,
                        row: row as i32,
                    });
                }
            } else {
                if label.is_empty() {
                    start = col;
                }
                label.push(c);
            }
        }
    }
    caps
}

/// A blit tree on blit-tui's headless renderer that draws only the keyboard.
struct Rig {
    tree: blit::Tree<TuiContext>,
    cx: TuiContext,
    size: PhysicalSize,
    frames: u32,
    keyboard: Keyboard,
}

impl Rig {
    fn new() -> Self {
        let mut rig = Self {
            tree: blit::Tree::default(),
            cx: TuiContext::new(blit_tui::TuiRenderer::new(
                blit_tui::RendererConfig::new().columns(COLUMNS).rows(ROWS),
            )),
            size: PhysicalSize::new(i32::from(COLUMNS), i32::from(ROWS)),
            frames: 0,
            keyboard: Keyboard::default(),
        };
        let typed = rig.frame(Input::None);
        assert!(typed.is_empty(), "the keyboard typed {typed:?} untouched");
        rig
    }

    /// One frame carrying `input`; returns the keys the keyboard typed.
    fn frame(&mut self, input: Input<i32>) -> Vec<Input<i32>> {
        self.frames += 1;
        // A frame counter, not the clock: the keyboard does not animate.
        let now = Duration::from_millis(u64::from(self.frames) * 16);
        let keyboard = &mut self.keyboard;
        let cx = &mut self.cx;
        let mut typed = Vec::new();
        cx.store.clear();
        self.tree.build(
            cx,
            FrameInfo::new(self.size),
            now,
            input,
            |ui: Ui<'_, TuiContext>| {
                typed = keyboard.show(ui);
            },
        );
        self.tree.layout(cx);
        cx.renderer.begin_frame();
        self.tree.paint(
            cx,
            |cx, area, _| cx.renderer.push_clip(area),
            |cx| cx.renderer.pop_clip(),
        );
        cx.store.clear();
        cx.renderer.end_frame();
        typed
    }

    fn caps(&self) -> Vec<Cap> {
        caps_of(&self.cx.renderer.plain_text())
    }

    /// Press and release on `cap`, then one quiet frame so the screen shows
    /// the keyboard's new state.
    fn tap(&mut self, cap: &Cap) -> Vec<Input<i32>> {
        let position = Point::new(cap.col, cap.row);
        let mut typed = self.frame(Input::MouseDown {
            position,
            button: MouseButton::Primary,
            modifiers: Modifiers::NONE,
        });
        typed.extend(self.frame(Input::MouseUp {
            position,
            button: MouseButton::Primary,
            modifiers: Modifiers::NONE,
            leave: false,
        }));
        typed.extend(self.frame(Input::None));
        typed
    }
}

/// What a cap's label says a tap does to the text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Meaning {
    Type(char),
    Erase,
    /// Enter: ends the edit, as the hardware Enter key does.
    Submit,
    /// shift and the layer keys: they change the caps, not the text.
    Mode,
}

fn meaning(label: &str) -> Meaning {
    let mut chars = label.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Meaning::Type(c),
        _ => match label {
            "space" => Meaning::Type(' '),
            "del" => Meaning::Erase,
            "enter" => Meaning::Submit,
            "shift" | "123" | "abc" => Meaning::Mode,
            other => panic!("cap {other:?} has no meaning for the oracle"),
        },
    }
}

/// The oracle: text left and right of the cursor, and how the edit ended:
/// enter leaves it, and an erase with nothing left of the cursor joins the
/// block, as Backspace at column 0 does.
#[derive(Debug)]
struct Oracle {
    left: String,
    right: String,
    ended: Option<EditExit>,
}

impl Oracle {
    fn tap(&mut self, meaning: Meaning) {
        match meaning {
            Meaning::Type(c) => self.left.push(c),
            Meaning::Erase if self.left.is_empty() => self.ended = Some(EditExit::Join),
            Meaning::Erase => {
                self.left.pop();
            }
            Meaning::Submit => self.ended = Some(EditExit::Leave),
            Meaning::Mode => {}
        }
    }
}

/// The editor side: the buffer the hardware-key edit path builds.
#[derive(Debug)]
struct Editor {
    text: String,
    cursor: usize,
    exit: Option<EditExit>,
}

impl Editor {
    fn key(&mut self, input: &Input<i32>) {
        for key in keys_of(input) {
            assert!(
                self.exit.is_none(),
                "{key:?} arrived after the edit ended with {:?}",
                self.exit
            );
            match edit_buffer(&self.text, self.cursor, &key) {
                BufferEdit::Text { op, cursor } => {
                    apply(&mut self.text, op);
                    self.cursor = cursor;
                }
                BufferEdit::Exit(exit) => self.exit = Some(exit),
                other => panic!("the keyboard typed {key:?}, which the editor reads as {other:?}"),
            }
        }
    }
}

/// `TextOp` positions are codepoints, as Loro applies them.
fn apply(text: &mut String, op: TextOp) {
    let byte = |text: &str, at: usize| text.char_indices().nth(at).map_or(text.len(), |(i, _)| i);
    match op {
        TextOp::Insert {
            pos_codepoint,
            text: inserted,
        } => {
            let at = byte(text, pos_codepoint);
            text.insert_str(at, &inserted);
        }
        TextOp::Delete {
            pos_codepoint,
            len_codepoint,
        } => {
            let from = byte(text, pos_codepoint);
            let to = byte(text, pos_codepoint + len_codepoint);
            text.replace_range(from..to, "");
        }
    }
}

/// A tap: on the cap drawn with this label (upper case while shift is on),
/// or on the drawn cap the index picks.
#[derive(Clone, Debug)]
enum Tap {
    Label(&'static str),
    Pick(Index),
}

/// Taps from `before` with the cursor after `cursor_chars` characters; the
/// edited text must equal the oracle's after every tap. Returns the text and
/// how the edit ended; taps after the end are not run.
fn run(
    before: &str,
    cursor_chars: usize,
    taps: &[Tap],
) -> Result<(String, Option<EditExit>), TestCaseError> {
    let split = before
        .char_indices()
        .nth(cursor_chars)
        .map_or(before.len(), |(i, _)| i);
    let mut oracle = Oracle {
        left: before[..split].to_string(),
        right: before[split..].to_string(),
        ended: None,
    };
    let mut editor = Editor {
        text: before.to_string(),
        cursor: split,
        exit: None,
    };
    let mut rig = Rig::new();
    for tap in taps {
        let caps = rig.caps();
        let cap = match tap {
            Tap::Label(label) => caps
                .iter()
                .find(|cap| cap.label == *label)
                .unwrap_or_else(|| panic!("no cap {label:?} on screen; caps: {caps:?}")),
            Tap::Pick(index) => index.get(&caps),
        }
        .clone();
        oracle.tap(meaning(&cap.label));
        for input in rig.tap(&cap) {
            editor.key(&input);
        }
        prop_assert_eq!(
            editor.exit,
            oracle.ended,
            "how the tap on {:?} ended the edit",
            cap
        );
        prop_assert_eq!(
            &editor.text,
            &format!("{}{}", oracle.left, oracle.right),
            "after the tap on {:?}",
            cap
        );
        prop_assert_eq!(
            editor.cursor,
            oracle.left.len(),
            "cursor after the tap on {:?}",
            cap
        );
        if editor.exit.is_some() {
            break;
        }
    }
    Ok((editor.text, editor.exit))
}

/// (text before, cursor, tapped labels, text after, how the edit ended)
type FixedCase = (
    &'static str,
    usize,
    &'static [&'static str],
    &'static str,
    Option<EditExit>,
);

/// Fixed cases run first: shift is one-shot, the second layer types digits
/// and `abc` returns, erase removes the last typed character, enter submits
/// the typed text, and an erase at the start joins the block.
const FIXED: &[FixedCase] = &[
    ("", 0, &["shift", "H", "i"], "Hi", None),
    ("", 0, &["123", "1", "2", "abc", "a"], "12a", None),
    ("", 0, &["a", "b", "del", "c"], "ac", None),
    ("xy", 1, &["space", "z"], "x zy", None),
    (
        "",
        0,
        &["shift", "T", "a", "s", "k", "enter"],
        "Task",
        Some(EditExit::Leave),
    ),
    ("", 0, &["enter", "a"], "", Some(EditExit::Leave)),
    ("", 0, &["del"], "", Some(EditExit::Join)),
];

#[test]
fn taps_edit_the_text_their_labels_name() {
    for (before, cursor, labels, want, exit) in FIXED {
        let taps: Vec<Tap> = labels.iter().map(|label| Tap::Label(label)).collect();
        let got = run(before, *cursor, &taps)
            .unwrap_or_else(|e| panic!("{labels:?} from {before:?}: {e}"));
        assert_eq!(
            (got.0.as_str(), got.1),
            (*want, *exit),
            "{labels:?} from {before:?} at {cursor}"
        );
    }

    let cases = (
        "(\\PC|\\n|\\t){0,8}",
        0usize..9,
        prop::collection::vec(any::<Index>().prop_map(Tap::Pick), 0..40),
    );
    TestRunner::new(Config {
        failure_persistence: None,
        ..Config::default()
    })
    .run(&cases, |(before, cursor, taps)| {
        let cursor = cursor.min(before.chars().count());
        run(&before, cursor, &taps).map(|_| ())
    })
    .unwrap();
}
