#![allow(clippy::disallowed_methods)] // A second line beside the one under test, not a field of the app.
//! What an open, focused line shows while an undo or redo comes back from the
//! store in pieces, and what a person's typing in between keeps.
//!
//! The real `editable_text` builder draws a real editor. The test itself puts
//! the text of the store into the node, so "one letter is back, the rest not
//! yet" is an exact state and no product code has to wait for it.
//!
//! Run: cargo test -p holon-gpui --test main redo_draws_in_the_focused_row::

use std::collections::HashMap;
use std::sync::Arc;

use futures_signals::signal::Mutable;
use gpui::ClipboardItem;
use gpui::EntityInputHandler;
use gpui::Focusable;
use gpui::TestAppContext;
use gpui::VisualTestContext;
use gpui::prelude::*;
use gpui_component::input::Input;
use gpui_component::input::InputState;
use holon_api::BEFORE_TEXT_PARAM;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::widget_spec::DataRow;
use holon_frontend::ReactiveViewModel;
use holon_frontend::RenderContext;
use holon_gpui::entity_view_registry::CacheKey;
use holon_gpui::entity_view_registry::EntityCache;
use holon_gpui::entity_view_registry::LocalEntityScope;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::navigation_state::NavigationState;
use holon_gpui::render::builders;
use holon_gpui::render::builders::GpuiRenderContext;
use holon_gpui::views::EditorView;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use crate::support::TestServices;

const ROW: &str = "block:redo-row";
const KEYWORD: &str = "TODO ";

/// One event. A place is taken modulo the places the text has.
#[derive(Clone, Debug)]
enum Act {
    /// An undo or redo of this line was applied.
    Replay,
    /// Letters appear in the stored text: a piece of a replay, or another
    /// device.
    StoreInserts(usize, String),
    /// Letters go from the stored text.
    StoreRemoves(usize, usize),
    /// Another device puts letters in place of some, and the row's own channel
    /// brings the text, also into the line with the focus.
    OtherDevice(usize, usize, String),
    /// A key goes to the line that has the focus.
    Key(char),
    Paste(String),
    /// Select the letter before the caret and cut it.
    Cut,
    Left,
    /// Select the letter before the caret, or one more.
    SelectLeft,
    /// An input method shows letters that are not final.
    Compose(String),
    ComposeCommit(String),
    ComposeCancel,
    /// The input method ends without a word; its letters stay on the screen.
    ComposeUnmark,
    LeaveLine,
    EnterLine,
}

#[derive(Clone, Debug)]
struct Case {
    /// The line is a task, and the editor shows its keyword.
    task: bool,
    text: String,
    acts: Vec<Act>,
}

struct Line {
    vm: Arc<ReactiveViewModel>,
    services: Arc<TestServices>,
    bounds: BoundsRegistry,
    cache: EntityCache,
    other_line: gpui::Entity<InputState>,
}

impl Render for Line {
    fn render(
        &mut self,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        self.bounds
            .begin_pass(holon_frontend::render_epoch::EngineSeq::default());
        let ctx = GpuiRenderContext::new(
            RenderContext::default(),
            self.services.clone(),
            self.bounds.clone(),
            LocalEntityScope::new().with_cache(self.cache.clone()),
            NavigationState::new(),
            window,
            cx,
        );
        gpui::div()
            .size_full()
            .child(Input::new(&self.other_line))
            .child(builders::render(&self.vm, &ctx))
    }
}

/// The line on the screen, and what must be true of it.
struct Rig<'a> {
    cx: &'a mut VisualTestContext,
    line: gpui::Entity<Line>,
    input: gpui::Entity<InputState>,
    row: Mutable<Arc<DataRow>>,
    services: Arc<TestServices>,
    /// The length of the task keyword that the line shows in front of its text.
    prefix: usize,
    store: Vec<char>,
    shown: Vec<char>,
    /// The text the store was last told, or that came from it.
    settled: Vec<char>,
    /// The text of the line that the person goes to.
    other_line: String,
    /// A replay was applied and the person changed nothing since.
    follows: bool,
    focused: bool,
    /// The letters of the input method that are not final.
    composing: Option<std::ops::Range<usize>>,
    /// The moving end of the selection, when there is one.
    caret: usize,
    /// The other end of the selection.
    anchor: usize,
    sent: usize,
}

impl<'a> Rig<'a> {
    fn open(cx: &'a mut TestAppContext, case: &Case) -> Self {
        let row = EntityUri::parse(ROW).unwrap();
        let mut data = DataRow::from([
            ("id".to_string(), Value::String(ROW.to_string())),
            ("content".to_string(), Value::String(case.text.clone())),
            // A replay writes with the token of the first typing, which the
            // row's own channel drops as an old echo.
            ("write_seq".to_string(), Value::Integer(-1)),
        ]);
        if case.task {
            data.insert("task_state".into(), Value::String(KEYWORD.trim().into()));
        }
        let data = Arc::new(data);
        let mut vm = ReactiveViewModel::from_widget(
            "editable_text",
            HashMap::from([("content".to_string(), Value::String(case.text.clone()))]),
        )
        .with_entity(data.clone());
        let row_data = Mutable::new(data);
        vm.data = row_data.read_only();
        let services = TestServices::new();
        let cache = EntityCache::default();
        let mut line = None;
        let (_root, cx) = cx.add_window_view({
            let (services, cache, line) = (services.clone(), cache.clone(), &mut line);
            move |window, cx| {
                let view = cx.new(|cx| Line {
                    vm: Arc::new(vm),
                    services,
                    bounds: BoundsRegistry::new(),
                    cache,
                    other_line: cx.new(|cx| InputState::new(window, cx)),
                });
                *line = Some(view.clone());
                gpui_component::Root::new(view, window, cx)
            }
        });
        cx.run_until_parked();
        let key = CacheKey::Ephemeral(format!("editable-text-{row}-content"));
        let editor: gpui::Entity<EditorView> = cache.read().unwrap()[&key]
            .clone()
            .downcast()
            .expect("the builder keeps an editor under this key");
        let input = editor.read_with(cx, |view, _| view.input_entity().clone());
        let prefix = if case.task { KEYWORD.len() } else { 0 };
        let store: Vec<char> = case.text.chars().collect();
        let shown = surface(prefix, &store);
        let mut rig = Self {
            cx,
            line: line.expect("the window built its line"),
            input,
            row: row_data,
            services,
            prefix,
            store,
            settled: shown.clone(),
            caret: shown.len(),
            anchor: shown.len(),
            shown,
            other_line: String::new(),
            follows: false,
            focused: false,
            composing: None,
            sent: 0,
        };
        rig.focus(true);
        rig.cx.simulate_keystrokes("end");
        rig
    }

    fn close(self) {
        self.cx.update(|window, _| window.remove_window());
        self.cx.run_until_parked();
    }

    fn focus(&mut self, on_line: bool) {
        let handle = if on_line {
            self.input.read_with(self.cx, |i, cx| i.focus_handle(cx))
        } else {
            self.line
                .read_with(self.cx, |l, cx| l.other_line.focus_handle(cx))
        };
        self.cx.update(|window, cx| window.focus(&handle, cx));
        self.focused = on_line;
        self.draw();
    }

    fn draw(&mut self) {
        self.line.update(self.cx, |_, cx| cx.notify());
        self.cx.run_until_parked();
    }

    /// The store holds another text now, and the line is drawn again.
    fn stored(&mut self, at: usize, removed: usize, text: &str) {
        let added: Vec<char> = text.chars().collect();
        self.store.splice(at..at + removed, added.iter().copied());
        self.store_row();
        self.draw();
        self.follow(Some((at + self.prefix, removed, added.len())));
    }

    /// The node and its row hold the text of the store. The row has the token
    /// of the first typing, so its own channel drops it as an old echo.
    fn store_row(&self) {
        let content = Value::String(self.store.iter().collect());
        let mut data = DataRow::clone(&self.row.get_cloned());
        data.insert("content".into(), content.clone());
        data.insert("write_seq".into(), Value::Integer(-1));
        self.line.read_with(self.cx, |line, _| {
            line.vm.props.lock_mut().insert("content".into(), content);
        });
        self.row.set(Arc::new(data));
    }

    /// The row's own channel brings the text of another device.
    fn arrived(&mut self, at: usize, removed: usize, text: &str) -> Result<(), TestCaseError> {
        // Else two changes come at once, and the texts cannot tell them apart.
        let showed_the_store = self.shown == surface(self.prefix, &self.store);
        self.store.splice(at..at + removed, text.chars());
        let content = Value::String(self.store.iter().collect());
        let mut data = DataRow::clone(&self.row.get_cloned());
        data.insert("content".into(), content.clone());
        data.insert(
            "write_seq".into(),
            Value::Integer(holon_api::write_seq::next().get()),
        );
        self.row.set(Arc::new(data));
        self.line.read_with(self.cx, |line, _| {
            line.vm.props.lock_mut().insert("content".into(), content);
        });
        self.draw();
        let was = std::mem::take(&mut self.shown);
        self.shown = surface(self.prefix, &self.store);
        self.settled = self.shown.clone();
        if was == self.shown {
            return Ok(());
        }
        let drawn = self.caret_now();
        let at_its_letter = carets_after_foreign_text(&was, &self.shown, self.caret)
            .iter()
            .any(|places| places.contains(&drawn));
        prop_assert!(
            !self.focused || !showed_the_store || at_its_letter,
            "the caret at {} of {:?} went to {} of {:?}",
            self.caret,
            was,
            drawn,
            &self.shown
        );
        self.caret = drawn;
        self.anchor = drawn;
        Ok(())
    }

    /// The line shows the store again, when it may.
    fn follow(&mut self, change: Option<(usize, usize, usize)>) {
        if self.composing.is_some() || (self.focused && !self.follows) {
            return;
        }
        let was = std::mem::take(&mut self.shown);
        self.shown = surface(self.prefix, &self.store);
        self.settled = self.shown.clone();
        if was == self.shown {
            return;
        }
        self.caret = match change {
            Some((_, removed, added)) if was.len() + added == self.shown.len() + removed => {
                caret_after_piece(&was, &self.shown, self.caret, removed, added)
            }
            // More than this change comes in at once: no one letter to keep.
            _ => self.caret_now(),
        };
        self.anchor = self.caret;
    }

    /// The person put `text` in place of the letters `range` of the line.
    fn typed(&mut self, range: std::ops::Range<usize>, text: &str) {
        let added: Vec<char> = text.chars().collect();
        self.caret = range.start + added.len();
        self.anchor = self.caret;
        let was = self.shown.clone();
        self.shown.splice(range, added);
        self.follows &= was == self.shown;
    }

    /// The shown text goes to the store, with the text the line showed before.
    /// A line that no longer starts with its keyword is no task any more: the
    /// store holds all of it as text.
    fn is_sent(&mut self) -> Result<(), TestCaseError> {
        let intents = self.services.recorded_intents();
        if self.shown == self.settled {
            return Ok(());
        }
        prop_assert!(
            intents.len() > self.sent,
            "the store hears nothing of the change"
        );
        self.sent = intents.len();
        let text = |key: &str| match &intents[self.sent - 1].params[key] {
            Value::String(text) => text.clone(),
            other => panic!("{key} is {other:?}"),
        };
        prop_assert_eq!(text("value"), self.shown.iter().collect::<String>());
        prop_assert_eq!(
            text(BEFORE_TEXT_PARAM),
            self.settled.iter().collect::<String>()
        );
        self.settled = self.shown.clone();
        let line: String = self.shown.iter().collect();
        let was_task = self.prefix > 0;
        if !line.starts_with(KEYWORD) {
            self.prefix = 0;
        }
        self.store = self.shown[self.prefix..].to_vec();
        if was_task && self.prefix == 0 {
            let mut data = DataRow::clone(&self.row.get_cloned());
            data.insert("task_state".into(), Value::String(String::new()));
            self.row.set(Arc::new(data));
        }
        self.store_row();
        self.draw();
        Ok(())
    }

    fn selected(&self) -> std::ops::Range<usize> {
        self.caret.min(self.anchor)..self.caret.max(self.anchor)
    }

    fn caret_now(&mut self) -> usize {
        self.input
            .read_with(self.cx, |i, _| i.value()[..i.cursor()].chars().count())
    }

    fn apply(&mut self, act: &Act) -> Result<(), TestCaseError> {
        // A task without text shows its keyword only; what a letter typed
        // directly behind the keyword means is not this property.
        let writable = self.focused && self.shown.len() >= self.prefix;
        let typing = writable && self.composing.is_none();
        match act {
            Act::Replay if self.focused => {
                self.services
                    .arm_authority_reseed(EntityUri::parse(ROW).unwrap());
                // A replay that ends inside a composition waits for its end.
                self.follows = true;
                self.draw();
                self.follow(None);
            }
            Act::StoreInserts(at, text) => {
                self.stored(at % (self.store.len() + 1), 0, text);
            }
            Act::StoreRemoves(at, count) if !self.store.is_empty() => {
                let at = at % self.store.len();
                self.stored(at, *count.min(&(self.store.len() - at)), "");
            }
            Act::OtherDevice(at, count, text)
                if self.composing.is_none() && !self.follows && self.shown == self.settled =>
            {
                let at = at % (self.store.len() + 1);
                self.arrived(at, *count.min(&(self.store.len() - at)), text)?;
            }
            Act::Key(key) if !self.focused => {
                self.cx.simulate_input(&key.to_string());
                self.other_line.push(*key);
            }
            Act::Key(key) if typing => {
                self.cx.simulate_input(&key.to_string());
                self.typed(self.selected(), &key.to_string());
                self.is_sent()?;
            }
            Act::Paste(text) if typing => {
                self.cx
                    .write_to_clipboard(ClipboardItem::new_string(text.clone()));
                self.cx.simulate_keystrokes("secondary-v");
                self.typed(self.selected(), text);
                self.is_sent()?;
            }
            Act::Cut if typing && self.caret > self.prefix => {
                self.cx.simulate_keystrokes("shift-left secondary-x");
                self.caret -= 1;
                self.typed(self.selected(), "");
                self.is_sent()?;
            }
            Act::Left if typing && self.caret > self.prefix => {
                self.cx.simulate_keystrokes("left");
                self.caret = if self.selected().is_empty() {
                    self.caret - 1
                } else {
                    self.selected().start
                };
                self.anchor = self.caret;
            }
            Act::SelectLeft if typing && self.caret > self.prefix => {
                self.cx.simulate_keystrokes("shift-left");
                self.caret -= 1;
            }
            Act::Compose(text) if writable => {
                self.input.update_in(self.cx, |input, window, cx| {
                    input.replace_and_mark_text_in_range(None, text, None, window, cx);
                });
                self.cx.run_until_parked();
                let follows = self.follows;
                let again = self.composing.is_some();
                let range = self.composing.take().unwrap_or(self.selected());
                let was = self.shown.clone();
                self.typed(range.clone(), text);
                // The input method shows the same letters again.
                self.follows = again && follows && was == self.shown;
                self.composing = Some(range.start..self.caret);
            }
            Act::ComposeCommit(text) => {
                self.end_composition(text)?;
            }
            Act::ComposeCancel => {
                self.end_composition("")?;
            }
            Act::ComposeUnmark if self.composing.is_some() => {
                self.input
                    .update_in(self.cx, |input, window, cx| input.unmark_text(window, cx));
                self.draw();
                self.composing = None;
                self.follow(None);
            }
            // Letters of an unmarked composition are not sent at once; what
            // becomes of them when the person leaves is not this property.
            Act::LeaveLine if typing && self.shown == self.settled => {
                self.focus(false);
                self.follow(None);
            }
            Act::EnterLine if !self.focused => {
                self.focus(true);
                self.follow(None);
                // A selection of before the visit elsewhere is not this
                // property.
                self.cx.simulate_keystrokes("end");
                self.caret = self.shown.len();
                self.anchor = self.caret;
            }
            _ => {}
        }
        Ok(())
    }

    fn end_composition(&mut self, text: &str) -> Result<(), TestCaseError> {
        let Some(range) = self.composing.take() else {
            return Ok(());
        };
        self.input.update_in(self.cx, |input, window, cx| {
            input.replace_text_in_range(None, text, window, cx);
        });
        self.cx.run_until_parked();
        let follows = self.follows;
        self.typed(range, text);
        self.follows = follows && self.shown == self.settled;
        self.follow(None);
        self.is_sent()
    }

    /// The caret as the editor keeps it, in bytes.
    fn caret_bytes(&mut self) -> usize {
        self.input.read_with(self.cx, |i, _| i.cursor())
    }

    fn check(&mut self) -> Result<(), TestCaseError> {
        let shown = self.input.read_with(self.cx, |i, _| i.value().to_string());
        prop_assert_eq!(
            shown,
            self.shown.iter().collect::<String>(),
            "the line shows"
        );
        let has_focus = self
            .cx
            .update(|window, cx| self.input.read(cx).focus_handle(cx).is_focused(window));
        prop_assert_eq!(has_focus, self.focused, "the line has the focus");
        let other_line = self
            .line
            .read_with(self.cx, |l, cx| l.other_line.read(cx).value().to_string());
        prop_assert_eq!(&other_line, &self.other_line, "the other line shows");
        if self.focused && self.composing.is_none() {
            let caret = self.caret_now();
            prop_assert_eq!(caret, self.caret, "the caret in {:?}", self.shown);
        }
        Ok(())
    }
}

/// The text of the line for the stored text.
fn surface(prefix: usize, store: &[char]) -> Vec<char> {
    let shown: String = KEYWORD[..prefix]
        .chars()
        .chain(store.iter().copied())
        .collect();
    match store {
        [] => shown.trim_end().chars().collect(),
        _ => shown.chars().collect(),
    }
}

/// Where the caret stands after letters came into, or went from, `was`:
/// before the text that followed it, when that text is still the end of `now`.
/// Equal letters side by side permit more than one place for the change, so
/// each place that gives `now` is looked at.
fn caret_after_piece(
    was: &[char],
    now: &[char],
    caret: usize,
    removed: usize,
    added: usize,
) -> usize {
    let places = (0..=was.len() - removed)
        .filter(|at| was[..*at] == now[..*at] && was[at + removed..] == now[at + added..]);
    let carets: Vec<usize> = places
        .map(|at| match caret {
            _ if caret >= at + removed => caret + added - removed,
            _ if caret > at => at + added,
            _ => caret,
        })
        .collect();
    *carets
        .iter()
        .find(|c| **c + removed == caret + added)
        .or(carets.iter().max())
        .expect("the change has a place")
}

/// Where the caret may stand after another device put text in place of other
/// text: at the letter where it stood. When that letter went, in the new text
/// or at its ends. The texts cannot tell which of two equal letters came in, so
/// each place that explains the change counts.
fn carets_after_foreign_text(
    was: &[char],
    now: &[char],
    caret: usize,
) -> Vec<std::ops::RangeInclusive<usize>> {
    let same = |pair: &(&char, &char)| pair.0 == pair.1;
    let front = was.iter().zip(now).take_while(same).count();
    let back = was.iter().rev().zip(now.iter().rev()).take_while(same);
    let back = back.count();
    let kept = (front + back).min(was.len()).min(now.len());
    let (removed, added) = (was.len() - kept, now.len() - kept);
    (kept.saturating_sub(back)..=front.min(kept))
        .map(|at| match caret {
            _ if caret < at || (caret == at && at > 0 && removed == 0) => caret..=caret,
            _ if caret > at + removed => caret + added - removed..=caret + added - removed,
            _ => at..=at + added,
        })
        .collect()
}

fn run(cx: &mut TestAppContext, case: &Case) -> Result<(), TestCaseError> {
    let mut rig = Rig::open(cx, case);
    let result = rig.check().and_then(|()| {
        case.acts.iter().enumerate().try_for_each(|(i, act)| {
            rig.apply(act)
                .and_then(|()| rig.check())
                .map_err(|e| TestCaseError::fail(format!("after act {i}, {act:?}: {e}")))
        })
    });
    rig.close();
    result
}

fn acts() -> impl Strategy<Value = Act> {
    let word = "[a-zü]{1,4}";
    prop_oneof![
        3 => Just(Act::Replay),
        4 => (any::<usize>(), word).prop_map(|(at, text)| Act::StoreInserts(at, text)),
        2 => (any::<usize>(), 1..4usize).prop_map(|(at, count)| Act::StoreRemoves(at, count)),
        2 => (any::<usize>(), 0..3usize, word)
            .prop_map(|(at, count, text)| Act::OtherDevice(at, count, text)),
        2 => prop::char::range('a', 'z').prop_map(Act::Key),
        1 => word.prop_map(Act::Paste),
        1 => Just(Act::Cut),
        2 => Just(Act::Left),
        1 => Just(Act::SelectLeft),
        2 => word.prop_map(Act::Compose),
        1 => word.prop_map(Act::ComposeCommit),
        1 => Just(Act::ComposeCancel),
        1 => Just(Act::ComposeUnmark),
        1 => Just(Act::LeaveLine),
        2 => Just(Act::EnterLine),
    ]
}

fn cases() -> impl Strategy<Value = Case> {
    (
        any::<bool>(),
        "[a-zü]{0,3}( [a-zü]{1,3})?",
        prop::collection::vec(acts(), 1..12),
    )
        .prop_map(|(task, text, acts)| Case {
            task,
            // A task whose text starts with a space shows no keyword.
            text: if task { text.replace(' ', "") } else { text },
            acts,
        })
}

/// A redo of the word "one" behind "alpha two", of which the letter "o" is
/// back.
fn half_a_redo(then: impl IntoIterator<Item = Act>) -> Case {
    let mut acts = vec![Act::Replay, Act::StoreInserts(9, "o".into())];
    acts.extend(then);
    Case {
        task: false,
        text: "alpha two".into(),
        acts,
    }
}

fn fixed_cases() -> Vec<(&'static str, Case)> {
    let rest = || Act::StoreInserts(10, "ne".into());
    let other_device = || Act::StoreInserts(0, "b".into());
    let in_a_line = |acts| Case {
        task: false,
        text: "alpha two".into(),
        acts,
    };
    vec![
        (
            "another device writes, the next key is for the other line",
            in_a_line(vec![Act::LeaveLine, other_device(), Act::Key('x')]),
        ),
        (
            "the same through the channel of the row",
            in_a_line(vec![
                Act::LeaveLine,
                Act::OtherDevice(9, 0, " b".into()),
                Act::Key('x'),
            ]),
        ),
        (
            "the rest of a redo, the next key is for the other line",
            half_a_redo([Act::LeaveLine, rest(), Act::Key('x')]),
        ),
        (
            "another device writes into the line with the focus",
            in_a_line(vec![
                Act::Left,
                Act::Left,
                Act::OtherDevice(2, 0, "b".into()),
                Act::Key('x'),
                Act::OtherDevice(0, 0, "ü".into()),
                Act::Key('y'),
                Act::OtherDevice(3, 9, "c".into()),
            ]),
        ),
        (
            "a key between the keyword and the text",
            Case {
                task: true,
                text: String::new(),
                acts: vec![
                    Act::OtherDevice(0, 0, "a".into()),
                    Act::Key('a'),
                    Act::Replay,
                    Act::LeaveLine,
                ],
            },
        ),
        ("a redo comes in two pieces", half_a_redo([rest()])),
        (
            "a redo of a task comes in two pieces",
            Case {
                task: true,
                ..half_a_redo([rest()])
            },
        ),
        (
            "a key after half a redo",
            half_a_redo([Act::Key('x'), rest(), Act::LeaveLine]),
        ),
        (
            "a key over a selection after half a redo",
            half_a_redo([
                Act::SelectLeft,
                Act::SelectLeft,
                Act::Key('x'),
                rest(),
                Act::LeaveLine,
            ]),
        ),
        (
            "a selection, then the other half and a key",
            half_a_redo([Act::SelectLeft, rest(), Act::Key('x')]),
        ),
        (
            "an undo in the line, then a key",
            Case {
                task: false,
                text: "alpha one two".into(),
                acts: vec![
                    Act::Left,
                    Act::Left,
                    Act::Left,
                    Act::Left,
                    Act::Replay,
                    Act::StoreRemoves(5, 4),
                    Act::Key('x'),
                ],
            },
        ),
        (
            "an undo of selected text, then a key",
            Case {
                task: false,
                text: "alpha two".into(),
                acts: vec![
                    Act::SelectLeft,
                    Act::SelectLeft,
                    Act::SelectLeft,
                    Act::Replay,
                    Act::StoreRemoves(5, 4),
                    Act::Key('x'),
                ],
            },
        ),
        (
            "a paste after half a redo",
            half_a_redo([Act::Paste("xy".into()), rest()]),
        ),
        ("a cut after half a redo", half_a_redo([Act::Cut, rest()])),
        (
            "a composition after half a redo",
            half_a_redo([
                Act::Compose("u".into()),
                rest(),
                Act::Compose("ü".into()),
                Act::ComposeCommit("ü".into()),
            ]),
        ),
        (
            "a composition that ends without a word",
            half_a_redo([Act::Compose("ü".into()), Act::ComposeUnmark, rest()]),
        ),
        (
            "a replay that ends in a composition",
            Case {
                task: false,
                text: "alpha two".into(),
                acts: vec![Act::Compose("ü".into()), Act::Replay, rest()],
            },
        ),
        (
            "another device writes after an undo without a key",
            half_a_redo([rest(), other_device()]),
        ),
        (
            "another device writes after an undo and a key",
            half_a_redo([rest(), Act::Key('x'), other_device()]),
        ),
        (
            "to another line and back",
            half_a_redo([Act::LeaveLine, Act::EnterLine, rest(), other_device()]),
        ),
        (
            "two undos quickly",
            half_a_redo([
                Act::Replay,
                Act::StoreRemoves(9, 1),
                Act::Replay,
                Act::StoreRemoves(5, 4),
            ]),
        ),
        (
            "letters before and behind the caret",
            half_a_redo([
                Act::Left,
                Act::Left,
                Act::StoreInserts(2, "l".into()),
                Act::StoreInserts(11, "n".into()),
                Act::StoreRemoves(0, 1),
            ]),
        ),
    ]
}

/// Without an act of the person the line shows each piece of a replay; with
/// one, no letter of the person goes, and the store hears of it as the person
/// saw it. The caret stays before its letter, and the focus in the line that
/// the person is in.
#[gpui::test]
fn a_replay_is_drawn_whole_and_takes_no_typed_letter(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let reds: Vec<String> = fixed_cases()
        .iter()
        .filter_map(|(name, case)| run(cx, case).err().map(|e| format!("{name}: {e}")))
        .collect();
    assert!(
        reds.is_empty(),
        "{} fixed cases:\n{}",
        reds.len(),
        reds.join("\n")
    );

    let cx = std::cell::RefCell::new(cx);
    TestRunner::new(Config {
        cases: 512,
        failure_persistence: None,
        ..Config::default()
    })
    .run(&cases(), |case| run(&mut cx.borrow_mut(), &case))
    .unwrap();
}

/// Letters of another device or of a file move the caret as they always did:
/// it keeps its place in the text, also when the same letters from the
/// person's own redo push it on.
#[gpui::test]
fn the_letters_of_another_device_do_not_push_the_caret(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let cx = std::cell::RefCell::new(cx);
    let own_and_foreign = |(text, lefts, added): (String, usize, String)| {
        let cx = &mut cx.borrow_mut();
        let lefts = lefts % (text.chars().count() + 1);
        let place = text.chars().count() - lefts;
        let line = |acts: Vec<Act>| Case {
            task: false,
            text: text.clone(),
            acts,
        };
        let redo = Act::StoreInserts(place, added.clone());

        let mut acts = vec![Act::Left; lefts];
        acts.extend([Act::Replay, redo.clone()]);
        run(cx, &line(acts))?;

        let mut rig = Rig::open(cx, &line(vec![]));
        for act in vec![Act::Left; lefts].iter().chain([&Act::LeaveLine]) {
            rig.apply(act)?;
        }
        let before = rig.caret_bytes();
        rig.apply(&redo)?;
        rig.check()?;
        let now: String = rig.shown.iter().collect();
        let kept = if now.ends_with(&text) {
            before + added.len()
        } else {
            before
        };
        prop_assert_eq!(rig.caret_bytes(), kept, "in {:?}", now);
        rig.close();
        Ok(())
    };
    own_and_foreign(("alpha two".into(), 0, " one".into())).unwrap();
    TestRunner::new(Config {
        cases: 32,
        failure_persistence: None,
        ..Config::default()
    })
    .run(
        &("[a-zü]{1,6}", any::<usize>(), "[a-zü]{1,4}"),
        own_and_foreign,
    )
    .unwrap();
}
