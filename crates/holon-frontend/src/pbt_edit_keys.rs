//! What keys and frames do in an open editor after another writer replaced its
//! text: the text cell, the generated cases and the model that the terminal app
//! and the blit app are both tested with.

use std::panic::catch_unwind;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use futures::stream::BoxStream;
use proptest::prelude::*;
use proptest::sample::Index;
use proptest::sample::select;
use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;

use crate::cell::Cell;
use crate::cell::CellBacking;
use crate::cell::CursorAnchor;
use crate::cell::CursorBias;
use crate::cell::TextCellBacking;
use crate::cell::TextDelta;
use crate::cell::TextOp;
use crate::editor_view_model::EditorViewModel;

/// The edit state of one app, driven through the functions its key handler
/// and its background task call.
pub trait KeyEditor {
    /// An editor on `vm` with the cursor at byte offset `cursor`.
    fn open(vm: EditorViewModel, cursor: usize) -> Self;
    /// What the background task does for one remote delta.
    fn on_remote_delta(&mut self);
    /// What the key handler does for one key. `Some` when it ends edit mode.
    fn press(&mut self, stroke: Stroke) -> Option<Exit>;
    /// The text and the cursor that a frame hands to the renderer.
    fn frame(&mut self) -> (String, usize);
    /// The cursor, as a byte offset.
    fn cursor(&self) -> usize;
}

/// How a key ends edit mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Leave,
    /// Split the block at the cursor.
    Split,
    /// Join with the previous sibling.
    Join,
}

/// One, two and four byte characters.
const ALPHABET: &[char] = &['a', 'b', ' ', 'é', '😀'];

/// The text cell of the edited block, which other writers share.
struct SharedText {
    text: Mutex<String>,
    refuses: AtomicBool,
}

impl CellBacking<String> for SharedText {
    fn current(&self) -> String {
        self.text.lock().unwrap().clone()
    }
    fn signal(&self) -> BoxStream<'static, String> {
        Box::pin(futures::stream::empty())
    }
    fn apply_replace(
        &self,
        text: String,
    ) -> futures::future::BoxFuture<'static, anyhow::Result<()>> {
        *self.text.lock().unwrap() = text;
        Box::pin(async { Ok(()) })
    }
    fn as_text_backing(&self) -> Option<&dyn TextCellBacking> {
        Some(self)
    }
}

impl TextCellBacking for SharedText {
    fn apply_text_op(&self, op: TextOp) -> anyhow::Result<()> {
        anyhow::ensure!(!self.refuses.load(Ordering::Acquire), "refused {op:?}");
        let mut text = self.text.lock().unwrap();
        let mut chars: Vec<char> = text.chars().collect();
        match op {
            TextOp::Insert {
                pos_codepoint,
                text,
            } => {
                chars.splice(pos_codepoint..pos_codepoint, text.chars());
            }
            TextOp::Delete {
                pos_codepoint,
                len_codepoint,
            } => {
                chars.drain(pos_codepoint..pos_codepoint + len_codepoint);
            }
        }
        *text = chars.into_iter().collect();
        Ok(())
    }
    fn anchor_cursor(&self, char_offset: usize, bias: CursorBias) -> CursorAnchor {
        CursorAnchor::new(Box::new(char_offset), bias)
    }
    fn resolve_cursor(&self, anchor: &CursorAnchor) -> usize {
        *anchor.inner.downcast_ref::<usize>().expect("offset anchor")
    }
    fn remote_deltas(&self) -> BoxStream<'static, TextDelta> {
        Box::pin(futures::stream::empty())
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Stroke {
    Char(char),
    Backspace,
    Delete,
    Left,
    Right,
    Home,
    End,
    Enter,
    CtrlX,
}

#[derive(Clone, Copy, Debug)]
enum Step {
    /// A key, with whether the cell refuses its write.
    Key(Stroke, bool),
    /// The app draws a frame.
    Frame,
}

#[derive(Clone, Debug)]
struct Case {
    before: String,
    /// Byte offset, on a character boundary of `before`.
    cursor: usize,
    /// The text another writer puts in place of `before`.
    after: String,
    /// The background task saw the outside edit before the first step.
    task_ran: bool,
    steps: Vec<Step>,
}

struct Model {
    chars: Vec<char>,
    cursor: usize,
}

impl Model {
    /// How many whole characters stand before the cursor.
    fn index(&self) -> usize {
        let mut end = 0;
        self.chars
            .iter()
            .take_while(|c| {
                end += c.len_utf8();
                end <= self.cursor
            })
            .count()
    }

    fn place(&mut self, index: usize) {
        self.cursor = self.chars[..index].iter().map(|c| c.len_utf8()).sum();
    }

    fn text(&self) -> String {
        self.chars.iter().collect()
    }

    /// Moves the cursor to the last boundary at or before it.
    fn correct(&mut self) -> usize {
        let at = self.index();
        self.place(at);
        at
    }

    fn press(&mut self, stroke: Stroke, refused: bool) -> Option<Exit> {
        let at = self.correct();
        match stroke {
            Stroke::Enter => return Some(Exit::Leave),
            Stroke::CtrlX => return Some(Exit::Split),
            Stroke::Backspace if at == 0 => return Some(Exit::Join),
            Stroke::Backspace => {
                self.place(at - 1);
                if !refused {
                    self.chars.remove(at - 1);
                }
            }
            Stroke::Delete if at < self.chars.len() && !refused => {
                self.chars.remove(at);
            }
            Stroke::Delete => {}
            Stroke::Left => self.place(at.saturating_sub(1)),
            Stroke::Right => self.place((at + 1).min(self.chars.len())),
            Stroke::Home => self.place(0),
            Stroke::End => self.place(self.chars.len()),
            Stroke::Char(c) => {
                self.cursor += c.len_utf8();
                if !refused {
                    self.chars.insert(at, c);
                }
            }
        }
        None
    }
}

fn check<E: KeyEditor>(case: &Case) {
    println!("{case:?}");
    let shared = Arc::new(SharedText {
        text: Mutex::new(case.before.clone()),
        refuses: AtomicBool::new(false),
    });
    let mut vm = EditorViewModel::new(
        Vec::new(),
        Vec::new(),
        std::collections::HashMap::new(),
        "content".to_string(),
        case.before.clone(),
    );
    vm.attach_cell(Cell::from_backing(
        shared.clone() as Arc<dyn CellBacking<String>>
    ));
    let mut editor = E::open(vm, case.cursor);
    let mut model = Model {
        chars: case.after.chars().collect(),
        cursor: case.cursor,
    };

    *shared.text.lock().unwrap() = case.after.clone();
    if case.task_ran {
        editor.on_remote_delta();
    }
    for &step in &case.steps {
        let Step::Key(stroke, refused) = step else {
            model.correct();
            let (text, cursor) = editor.frame();
            assert!(
                text.is_char_boundary(cursor),
                "the frame puts the cursor at {cursor}, no character boundary of {text:?}"
            );
            assert_eq!((text, cursor), (model.text(), model.cursor), "frame");
            continue;
        };
        shared.refuses.store(refused, Ordering::Release);
        let exit = editor.press(stroke);
        assert_eq!(exit, model.press(stroke, refused), "exit after {stroke:?}");
        let text = shared.current();
        assert_eq!(text, model.text(), "text after {stroke:?}");
        assert_eq!(editor.cursor(), model.cursor, "cursor after {stroke:?}");
        assert!(
            refused || text.is_char_boundary(editor.cursor()),
            "cursor {} is inside a character of {text:?} after {stroke:?}",
            editor.cursor()
        );
        if exit.is_some() {
            break;
        }
    }
}

fn fixed_cases() -> Vec<(&'static str, Case)> {
    let case = |before: &str, cursor, after: &str, task_ran, steps: &[Step]| Case {
        before: before.to_string(),
        cursor,
        after: after.to_string(),
        task_ran,
        steps: steps.to_vec(),
    };
    let x = Step::Key(Stroke::Char('x'), false);
    let backspace = Step::Key(Stroke::Backspace, false);
    let right = Step::Key(Stroke::Right, false);
    let split = Step::Key(Stroke::CtrlX, false);
    vec![
        (
            "shorter text, key before the task",
            case("abc", 3, "", false, &[x]),
        ),
        (
            "shorter text, key after the task",
            case("abc", 3, "", true, &[x]),
        ),
        (
            "empty text, backspace",
            case("abc", 3, "", false, &[backspace]),
        ),
        (
            "wide character over the cursor, key before the task",
            case("ab", 1, "é", false, &[backspace]),
        ),
        (
            "wide character over the cursor, key after the task",
            case("ab", 1, "é", true, &[backspace]),
        ),
        (
            "wide character over a later cursor, key before the task",
            case("aé", 3, "a😀", false, &[right]),
        ),
        (
            "wide character over a later cursor, key after the task",
            case("aé", 3, "a😀", true, &[right]),
        ),
        (
            "split inside a wide character, key before the task",
            case("aé", 3, "a😀", false, &[split]),
        ),
        (
            "split inside a wide character, key after the task",
            case("aé", 3, "a😀", true, &[split]),
        ),
        (
            "shorter text, frame before the task",
            case("abc", 3, "", false, &[Step::Frame]),
        ),
        (
            "wide character over the cursor, frame before the task",
            case("ab", 1, "é", false, &[Step::Frame, x]),
        ),
        ("same length", case("abc", 2, "xyz", false, &[x])),
        (
            "refused write, then a key",
            case(
                "ab",
                2,
                "ab",
                false,
                &[Step::Key(Stroke::Char('é'), true), x],
            ),
        ),
    ]
}

fn text() -> impl Strategy<Value = String> {
    prop::collection::vec(select(ALPHABET), 0..6).prop_map(|cs| cs.into_iter().collect())
}

fn stroke() -> impl Strategy<Value = Stroke> {
    prop_oneof![
        4 => select(ALPHABET).prop_map(Stroke::Char),
        4 => Just(Stroke::Backspace),
        2 => Just(Stroke::Delete),
        2 => Just(Stroke::Left),
        2 => Just(Stroke::Right),
        1 => Just(Stroke::Home),
        1 => Just(Stroke::End),
        1 => Just(Stroke::Enter),
        1 => Just(Stroke::CtrlX),
    ]
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        4 => (stroke(), prop::bool::weighted(0.15))
            .prop_map(|(stroke, refused)| Step::Key(stroke, refused)),
        1 => Just(Step::Frame),
    ]
}

fn cases() -> impl Strategy<Value = Case> {
    (
        text(),
        any::<Index>(),
        text(),
        any::<bool>(),
        prop::collection::vec(step(), 1..=6),
    )
        .prop_map(|(before, at, after, task_ran, steps)| {
            let boundaries: Vec<usize> = before
                .char_indices()
                .map(|(i, _)| i)
                .chain([before.len()])
                .collect();
            Case {
                cursor: *at.get(&boundaries),
                before,
                after,
                task_ran,
                steps,
            }
        })
}

/// Another writer replaces the text under the open editor, then the user
/// types: each key acts, and each frame shows the cursor, at the last character
/// boundary at or before the old cursor, whether or not the background task ran
/// first.
pub fn check_keys_after_an_outside_edit<E: KeyEditor>() {
    let red: Vec<&str> = fixed_cases()
        .into_iter()
        .filter(|(name, case)| {
            println!("fixed case: {name}");
            catch_unwind(|| check::<E>(case)).is_err()
        })
        .map(|(name, _)| name)
        .collect();
    let drawn = TestRunner::new(Config {
        cases: 2048,
        failure_persistence: None,
        ..Config::default()
    })
    .run(&cases(), |case| {
        check::<E>(&case);
        Ok(())
    });
    assert!(
        red.is_empty() && drawn.is_ok(),
        "red fixed cases: {red:#?}\ndrawn cases: {drawn:?}"
    );
}
