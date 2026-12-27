//! Two real editors in one window. The person clicks and types while the store
//! gives either line a new text; the window focus, the caret and the next
//! letter stay where the person put them.
//!
//! The mounts of the editors are not part of this rig: both lines keep their
//! editor, which is the moment between a click on another line and the end of
//! the old line's editor.
//!
//! @pbt kind windowed
//! @pbt covers reload-keeps-focus — a new text for a line, from its own typed
//! word or from outside, moves neither the window focus nor the caret's letter
//! @pbt overlaps general_e2e_composed_pbt — kept: no headless test has a
//! window focus

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use futures_signals::signal::Mutable;
use gpui::Context;
use gpui::Entity;
use gpui::Focusable;
use gpui::TestAppContext;
use gpui::VisualTestContext;
use gpui::Window;
use gpui::div;
use gpui::point;
use gpui::prelude::*;
use gpui::px;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::widget_spec::DataRow;
use holon_frontend::reactive::BuilderServices;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::navigation_state::NavigationState;
use holon_gpui::views::EditorView;
use holon_integration_tests::pbt::composed::case_budget::cases_or;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;
use support::TestServices;

use crate::support;

const IDS: [&str; 2] = ["block:line-a", "block:line-b"];
const TEXTS: [&str; 2] = ["first line", "second line"];
const LINE_HEIGHT: f32 = 100.0;

#[derive(Clone, Debug)]
enum Step {
    /// A click into the line, `x` pixels from its left edge.
    Click {
        line: usize,
        x: f32,
    },
    Type(char),
    /// Another writer puts `text` before the line's text.
    OutsidePrepend {
        line: usize,
        text: String,
    },
    OutsideReplace {
        line: usize,
        text: String,
    },
}

fn step() -> impl Strategy<Value = Step> {
    let line = 0..IDS.len();
    prop_oneof![
        3 => (line.clone(), prop::sample::select(vec![1.0f32, 30.0, 60.0, 400.0]))
            .prop_map(|(line, x)| Step::Click { line, x }),
        3 => prop::char::range('a', 'e').prop_map(Step::Type),
        2 => (line.clone(), "[p-s]{1,4}")
            .prop_map(|(line, text)| Step::OutsidePrepend { line, text }),
        2 => (line, "[t-z]{0,14}")
            .prop_map(|(line, text)| Step::OutsideReplace { line, text }),
    ]
}

fn fixed_cases() -> [(&'static str, Vec<Step>); 2] {
    let new_text_of_a = || Step::OutsideReplace {
        line: 0,
        text: "new text".into(),
    };
    [
        (
            "the line that was typed into is loaded again after the click on the other line",
            vec![
                Step::Click { line: 0, x: 400.0 },
                Step::Type('a'),
                Step::Click { line: 1, x: 400.0 },
                new_text_of_a(),
                Step::Type('b'),
            ],
        ),
        (
            "a change from outside to a line that nobody typed into",
            vec![
                Step::Click { line: 1, x: 400.0 },
                new_text_of_a(),
                Step::Type('b'),
            ],
        ),
    ]
}

struct TwoLines([Entity<EditorView>; 2]);

impl Render for TwoLines {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex_col()
            .children(self.0.iter().map(|editor| {
                div()
                    .w_full()
                    .h(px(LINE_HEIGHT))
                    .flex_none()
                    .child(editor.clone())
            }))
    }
}

/// The store's rows: a letter reaches its row by the write that the editor
/// sends, and each write comes back to the editors, as in the product.
struct Store {
    services: Arc<TestServices>,
    rows: [Mutable<Arc<DataRow>>; 2],
    taken: usize,
}

fn row(content: &str, write_seq: i64) -> Arc<DataRow> {
    let mut row = DataRow::new();
    row.insert("content".into(), Value::String(content.into()));
    row.insert("write_seq".into(), Value::Integer(write_seq));
    Arc::new(row)
}

impl Store {
    fn content(&self, line: usize) -> String {
        self.rows[line].lock_ref()["content"]
            .as_string()
            .expect("a row's content is a string")
            .to_string()
    }

    fn write_from_outside(&self, line: usize, text: &str) {
        self.rows[line].set(row(text, holon_api::write_seq::next().get()));
    }

    fn take_typed_writes(&mut self) {
        let intents = self.services.recorded_intents();
        for intent in &intents[self.taken..] {
            assert_eq!(intent.op_name, "set_field", "a letter is a plain write");
            let param = |name: &str| intent.params[name].clone();
            assert_eq!(param("field"), Value::String("content".into()));
            let line = IDS
                .iter()
                .position(|id| param("id") == Value::String((*id).into()))
                .expect("the write names one of the two lines");
            let (Value::String(text), Value::Integer(seq)) = (param("value"), param("write_seq"))
            else {
                panic!("a typed write carries its text and its number: {intent:?}");
            };
            self.rows[line].set(row(&text, seq));
        }
        self.taken = intents.len();
    }
}

#[derive(Debug, PartialEq)]
struct Seen {
    /// The line with the window focus.
    window_focus: Option<usize>,
    /// The line that Holon holds as the focused block.
    focused_block: Option<usize>,
    shown: [String; 2],
    stored: [String; 2],
    carets: [usize; 2],
}

fn seen(vcx: &mut VisualTestContext, editors: &[Entity<EditorView>; 2], store: &Store) -> Seen {
    let inputs = editors
        .each_ref()
        .map(|editor| editor.read_with(vcx, |editor, _| editor.input_entity().clone()));
    let focused_block = store.services.focused_block();
    vcx.update(|window, cx| Seen {
        window_focus: inputs
            .iter()
            .position(|input| input.read(cx).focus_handle(cx).is_focused(window)),
        focused_block: focused_block.map(|block| {
            IDS.iter()
                .position(|id| *id == block.as_str())
                .expect("the focused block is one of the two lines")
        }),
        shown: inputs
            .each_ref()
            .map(|input| input.read(cx).value().to_string()),
        stored: [store.content(0), store.content(1)],
        carets: inputs.each_ref().map(|input| input.read(cx).cursor()),
    })
}

/// The new text of `line`, and the places where its caret may stand now.
fn expect_new_text(expected: &mut Seen, line: usize, text: String) -> Vec<usize> {
    let old = &expected.shown[line];
    let caret = expected.carets[line];
    let places = match text.strip_suffix(old.as_str()) {
        Some(before) => vec![before.len() + caret],
        None => places_at_the_letter(old.as_bytes(), caret, text.as_bytes()),
    };
    expected.carets[line] = places[0];
    expected.shown[line] = text.clone();
    expected.stored[line] = text;
    places
}

/// The caret stands behind the letter to its left wherever the new text has
/// this letter, or behind the nearest letter to the left that is still there.
/// When none is, it stands before the nearest one to the right, and with no
/// letter left at its old place. The letters of a longest common subsequence
/// are still there; equal letters can make several, and each of them counts.
/// The texts of this test have one byte for each letter.
fn places_at_the_letter(old: &[u8], caret: usize, new: &[u8]) -> Vec<usize> {
    let all = common_letters(old, new);
    let mut places = Vec::new();
    for (j, letter) in new.iter().enumerate() {
        let (before, after) = (&new[..j], &new[j + 1..]);
        let behind = |i: usize| {
            let kept = common_letters(&old[..i], before) + 1 + common_letters(&old[caret..], after);
            i + 1 == caret || kept == all
        };
        if (0..caret).any(|i| old[i] == *letter && behind(i)) {
            places.push(j + 1);
        }
        let first = |i: usize| 1 + common_letters(&old[i + 1..], after) == all;
        if (caret..old.len()).any(|i| old[i] == *letter && first(i)) {
            places.push(j);
        }
    }
    if places.is_empty() {
        places.push(caret.min(new.len()));
    }
    places
}

/// The length of a longest common subsequence.
fn common_letters(a: &[u8], b: &[u8]) -> usize {
    let mut row = vec![0; b.len() + 1];
    for x in a {
        let mut corner = 0;
        for (j, y) in b.iter().enumerate() {
            let above = std::mem::replace(&mut corner, row[j + 1]);
            row[j + 1] = if x == y {
                above + 1
            } else {
                row[j + 1].max(row[j])
            };
        }
    }
    row[b.len()]
}

fn mount<'a>(
    cx: &'a mut TestAppContext,
    store: &Store,
) -> ([Entity<EditorView>; 2], &'a mut VisualTestContext) {
    let services: Arc<dyn BuilderServices> = store.services.clone();
    let rows = store.rows.each_ref().map(|row| row.read_only());
    let slot = Rc::new(RefCell::new(None));
    let built = slot.clone();
    let (_, vcx) = cx.add_window_view(move |window, cx| {
        let editors = [0, 1].map(|line| {
            cx.new(|cx| {
                EditorView::new(
                    format!("editor-{line}"),
                    TEXTS[line].into(),
                    "content".into(),
                    IDS[line].into(),
                    EntityUri::parse(IDS[line]).expect("a block uri"),
                    Vec::new(),
                    Vec::new(),
                    services.clone(),
                    NavigationState::new(),
                    Some(rows[line].clone()),
                    BoundsRegistry::new(),
                    window,
                    cx,
                )
            })
        });
        *built.borrow_mut() = Some(editors.clone());
        let lines = cx.new(|_| TwoLines(editors));
        gpui_component::Root::new(lines, window, cx)
    });
    // gpui sends focus events only in an active window.
    vcx.update(|window, _| window.activate_window());
    vcx.run_until_parked();
    let editors = slot.borrow_mut().take().expect("the window built its view");
    (editors, vcx)
}

fn run_case(cx: &mut TestAppContext, steps: &[Step]) -> Result<(), String> {
    let mut store = Store {
        services: TestServices::with_registry_quiescent(
            Arc::new(support::BlockTreeRegistry::new()),
        ),
        rows: TEXTS.map(|text| Mutable::new(row(text, 0))),
        taken: 0,
    };
    let (editors, vcx) = mount(cx, &store);
    let mut expected = seen(vcx, &editors, &store);
    assert_eq!(expected.shown, TEXTS, "the lines show their texts");
    assert_eq!(expected.window_focus, None, "no line starts with the focus");

    let mut verdict = Ok(());
    for (n, step) in steps.iter().enumerate() {
        let mut carets = None;
        match step {
            Step::Click { line, x } => {
                vcx.update(|window, cx| window.draw(cx).clear(cx));
                let at = point(px(*x), px(*line as f32 * LINE_HEIGHT + 10.0));
                vcx.simulate_click(at, Default::default());
                expected.window_focus = Some(*line);
                expected.focused_block = Some(*line);
            }
            Step::Type(letter) => {
                vcx.simulate_keystrokes(&letter.to_string());
                if let Some(line) = expected.window_focus {
                    let at = expected.carets[line];
                    expected.shown[line].insert(at, *letter);
                    expected.stored[line] = expected.shown[line].clone();
                    expected.carets[line] = at + 1;
                }
            }
            Step::OutsidePrepend { line, text } => {
                let text = format!("{text}{}", store.content(*line));
                store.write_from_outside(*line, &text);
                carets = Some((*line, expect_new_text(&mut expected, *line, text)));
            }
            Step::OutsideReplace { line, text } => {
                store.write_from_outside(*line, text);
                carets = Some((*line, expect_new_text(&mut expected, *line, text.clone())));
            }
        }
        vcx.run_until_parked();
        store.take_typed_writes();
        vcx.run_until_parked();

        let now = seen(vcx, &editors, &store);
        if let Step::Click { line, .. } = step {
            expected.carets[*line] = now.carets[*line];
        }
        if let Some((line, places)) = carets {
            if places.contains(&now.carets[line]) {
                expected.carets[line] = now.carets[line];
            }
        }
        if now != expected {
            verdict = Err(format!(
                "after step {n} {step:?}:\n  expected {expected:?}\n  is       {now:?}"
            ));
            break;
        }
    }
    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    verdict
}

#[gpui::test]
fn a_new_text_for_a_line_moves_no_focus_and_no_caret(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let reds: Vec<String> = fixed_cases()
        .iter()
        .filter_map(|(name, steps)| Some(format!("{name}: {}", run_case(cx, steps).err()?)))
        .collect();
    assert!(reds.is_empty(), "fixed cases:\n{}", reds.join("\n"));

    let cx = RefCell::new(cx);
    TestRunner::new(Config {
        cases: cases_or("PROPTEST_CASES", 64),
        ..Config::default()
    })
    .run(&prop::collection::vec(step(), 1..=12), |steps| {
        run_case(&mut cx.borrow_mut(), &steps).map_err(TestCaseError::fail)
    })
    .unwrap_or_else(|e| panic!("{e}"));
}
