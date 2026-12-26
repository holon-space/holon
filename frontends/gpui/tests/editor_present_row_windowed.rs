//! An editor shows the row as it is stored now: text, marks and task keyword
//! of one version, at each click and while it is open.
//!
//! Each case grafts a fresh row, maybe opens and leaves it once (so a kept
//! editor exists) with or without typing in it, changes the row from outside at
//! a drawn moment, and then leaves it, types one key at a drawn place, or types
//! a keyword by hand.
//! - Shown: the editor's text is the keyword and the source text of the row
//!   from the model.
//! - Key: the store is that version plus the key, at the letter the caret stood
//!   at; the editor shows what the store holds.
//! - Leave: leaving the editor writes nothing.
//!
//! One gap is allowed and counted: with Loro, a line in which the person typed
//! shows a change from another device only after they leave it. In such a case
//! the store still gets every letter, and the next click shows the present row.
//! A keyword or a letter typed at or in a mark that is out of date can bring
//! that mark back; the store then holds the present letters with exactly the
//! old mark.
//!
//! Run: `cargo test -p holon-gpui --features pbt --test main
//! editor_present_row_windowed:: -- --test-threads=1`

use std::cell::Cell;
use std::collections::HashMap;

use holon_api::EntityUri;
use holon_api::widget_spec::DataRow;
use holon_frontend::editor_view_model::EditorViewModel;
use holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_ID;
use holon_integration_tests::pbt::window_slice::seed::graft_displayed_text_tree;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

use crate::pbt_harness::window::Booted;
use crate::pbt_harness::window::Counts;
use crate::pbt_harness::window::Win;
use crate::pbt_harness::window::boot;
use crate::pbt_harness::window::painted;
use crate::pbt_harness::window::run_part;
use crate::pbt_harness::window::set_block_field;
use crate::pbt_harness::window::text_box;

const WIDTH: f32 = 700.0;
const HEIGHT: f32 = 800.0;
const CASES: u32 = 8;
/// The new parent of a row that moves while it edits.
const HOME_ROW: &str = "epr-home";
const KEYWORDS: [&str; 4] = ["", "TODO", "DONE", "LATER"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mark {
    None,
    Bold,
    Link,
}

/// A row as the outside writes it: the first word carries the mark.
#[derive(Clone, Debug, PartialEq)]
struct Row {
    first: &'static str,
    rest: String,
    mark: Mark,
    keyword: &'static str,
}

impl Row {
    fn source(&self) -> String {
        let first = match self.mark {
            Mark::None => self.first.to_string(),
            Mark::Bold => format!("*{}*", self.first),
            Mark::Link => format!("[[{}]]", self.first),
        };
        if self.rest.is_empty() {
            first
        } else {
            format!("{first} {}", self.rest)
        }
    }

    /// The text an editor shows for the row: the keyword, then the source.
    fn shown(&self) -> String {
        if self.keyword.is_empty() {
            self.source()
        } else {
            format!("{} {}", self.keyword, self.source())
        }
    }

    fn plain(&self) -> String {
        if self.rest.is_empty() {
            self.first.to_string()
        } else {
            format!("{} {}", self.first, self.rest)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    /// The control: nothing comes from outside.
    Nothing,
    Text,
    Marks,
    Keyword,
    All,
    /// The word the caret stands in is replaced.
    WordAtCursor,
    /// The word the caret stands in is deleted.
    DeleteAtCursor,
    Deleted,
    Moved,
}

impl Change {
    fn apply(self, row: &Row) -> Row {
        let mut row = row.clone();
        let next_mark = |m| match m {
            Mark::None => Mark::Bold,
            Mark::Bold => Mark::Link,
            Mark::Link => Mark::None,
        };
        let next_keyword = |k: &str| {
            let i = KEYWORDS
                .iter()
                .position(|w| *w == k)
                .expect("a known keyword");
            KEYWORDS[(i + 1) % KEYWORDS.len()]
        };
        match self {
            Change::Text => row.rest.push_str(" gamma"),
            Change::Marks => row.mark = next_mark(row.mark),
            Change::Keyword => row.keyword = next_keyword(row.keyword),
            Change::All => {
                row.rest.push_str(" gamma");
                row.mark = next_mark(row.mark);
                row.keyword = next_keyword(row.keyword);
            }
            Change::WordAtCursor => row.rest = "zeta".to_string(),
            Change::DeleteAtCursor => row.rest = String::new(),
            Change::Nothing | Change::Deleted | Change::Moved => {}
        }
        row
    }

    fn situation(self) -> &'static str {
        match self {
            Change::Nothing => "change: nothing",
            Change::Text => "change: text",
            Change::Marks => "change: marks",
            Change::Keyword => "change: keyword",
            Change::All => "change: all",
            Change::WordAtCursor => "change: the word at the caret",
            Change::DeleteAtCursor => "change: the word at the caret deleted",
            Change::Deleted => "change: row deleted",
            Change::Moved => "change: row moved",
        }
    }
}

/// What the person did with the row before the case starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Before {
    Never,
    Opened,
    /// Opened, one letter typed and deleted again.
    Typed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Moment {
    BeforeClick,
    Open,
    /// Between two keys, with no frame between them.
    BetweenKeys,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum At {
    /// Before the first letter after the keyword.
    Start,
    /// Inside the first word, the one a mark covers.
    InFirst,
    /// Inside the second word.
    InRest,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Leave,
    Key(At),
    /// The shown keyword is deleted and another one typed.
    TypeKeyword,
}

#[derive(Clone)]
struct Case {
    start: Row,
    before: Before,
    change: Change,
    moment: Moment,
    action: Action,
}

impl std::fmt::Debug for Case {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:?} {:?} {:?} start {:?} before: {:?}",
            self.change,
            self.moment,
            self.action,
            self.start.shown(),
            self.before
        )
    }
}

impl Case {
    /// A change at the caret needs a caret in the second word of an open
    /// editor; a change between two keys needs keys; a row that goes away
    /// does so while it edits.
    fn normalized(mut self) -> Self {
        match self.change {
            Change::WordAtCursor | Change::DeleteAtCursor => {
                if self.moment == Moment::BeforeClick {
                    self.moment = Moment::Open;
                }
                self.action = Action::Key(At::InRest);
            }
            Change::Deleted | Change::Moved => {
                self.moment = Moment::Open;
                self.action = Action::Key(At::End);
            }
            _ => {}
        }
        if self.moment == Moment::BetweenKeys && !matches!(self.action, Action::Key(_)) {
            self.action = Action::Key(At::End);
        }
        self
    }

    fn typed(&self) -> &'static str {
        match self.moment {
            Moment::BetweenKeys => "xy",
            _ => "x",
        }
    }
}

fn row(first: &'static str, rest: &str, mark: Mark, keyword: &'static str) -> Row {
    Row {
        first,
        rest: rest.to_string(),
        mark,
        keyword,
    }
}

fn case(start: Row, before: Before, change: Change, moment: Moment, action: Action) -> Case {
    Case {
        start,
        before,
        change,
        moment,
        action,
    }
    .normalized()
}

fn arb_case() -> impl Strategy<Value = Case> {
    let start = (
        prop::sample::select(vec!["alpha", "Journals"]),
        prop::sample::select(vec!["beta", "delta"]),
        prop::sample::select(vec![Mark::None, Mark::Bold, Mark::Link]),
        prop::sample::select(KEYWORDS.to_vec()),
    )
        .prop_map(|(f, r, m, k)| row(f, r, m, k));
    let change = prop::sample::select(vec![
        Change::Nothing,
        Change::Text,
        Change::Marks,
        Change::Keyword,
        Change::All,
        Change::WordAtCursor,
        Change::DeleteAtCursor,
        Change::Deleted,
        Change::Moved,
    ]);
    let moment = prop::sample::select(vec![Moment::BeforeClick, Moment::Open, Moment::BetweenKeys]);
    let action = prop::sample::select(vec![
        Action::Leave,
        Action::Key(At::Start),
        Action::Key(At::InFirst),
        Action::Key(At::InRest),
        Action::Key(At::End),
        Action::TypeKeyword,
    ]);
    let before = prop::sample::select(vec![Before::Never, Before::Opened, Before::Typed]);
    (start, before, change, moment, action).prop_map(|(s, b, c, m, a)| case(s, b, c, m, a))
}

/// The control, the known faults, and one case for each member of every drawn
/// list.
fn fixed_cases() -> Vec<Case> {
    use Action::*;
    use Before::*;
    use Change::*;
    use Moment::*;
    let link = || row("Journals", "word", Mark::Link, "LATER");
    let marks = [Mark::None, Mark::Bold, Mark::Link];
    let steps = [
        (BeforeClick, Leave),
        (Open, Key(At::Start)),
        (BetweenKeys, Key(At::InFirst)),
        (BeforeClick, TypeKeyword),
        (Open, Key(At::End)),
        (Open, Leave),
    ];
    // The control: each start mark, keyword, moment and action with nothing
    // from outside.
    let control = steps.into_iter().enumerate().map(|(i, (moment, action))| {
        case(
            row(
                ["alpha", "Journals"][i % 2],
                "beta",
                marks[(i / 2) % 3],
                KEYWORDS[i % 4],
            ),
            [Opened, Never, Typed][i % 3],
            Nothing,
            moment,
            action,
        )
    });
    control
        .chain([
            // A link becomes plain text between two clicks.
            case(link(), Opened, Marks, BeforeClick, Leave),
            case(link(), Opened, Marks, BeforeClick, Key(At::End)),
            case(link(), Opened, Marks, BeforeClick, Key(At::InFirst)),
            // Another device sets DONE before the click, and while the editor
            // is open.
            case(
                row("alpha", "beta", Mark::None, "TODO"),
                Opened,
                Change::Keyword,
                BeforeClick,
                Leave,
            ),
            case(
                row("alpha", "beta", Mark::None, "TODO"),
                Never,
                Change::Keyword,
                Open,
                Key(At::Start),
            ),
            // Bold arrives while the person types.
            case(
                row("alpha", "beta", Mark::None, ""),
                Never,
                Marks,
                BetweenKeys,
                Key(At::End),
            ),
            // A link goes while the person types in it.
            case(
                row("alpha", "beta", Mark::Link, ""),
                Never,
                Marks,
                BetweenKeys,
                Key(At::InFirst),
            ),
            // Text, marks and keyword arrive between two keys.
            case(
                row("alpha", "beta", Mark::None, ""),
                Never,
                All,
                BetweenKeys,
                Key(At::End),
            ),
            // Text arrives between two keys; the word at the caret is replaced
            // or deleted; the row is deleted or moved while the editor is open.
            case(
                row("alpha", "beta", Mark::Bold, ""),
                Never,
                Text,
                BetweenKeys,
                Key(At::InFirst),
            ),
            case(
                row("alpha", "beta", Mark::None, "DONE"),
                Never,
                WordAtCursor,
                Open,
                Key(At::InRest),
            ),
            case(
                row("alpha", "delta", Mark::Link, ""),
                Opened,
                DeleteAtCursor,
                BetweenKeys,
                Key(At::InRest),
            ),
            case(
                row("alpha", "beta", Mark::None, "TODO"),
                Opened,
                Deleted,
                Open,
                Key(At::End),
            ),
            case(
                row("Journals", "beta", Mark::Bold, ""),
                Never,
                Moved,
                Open,
                Key(At::End),
            ),
            // A keyword typed by hand over an old one.
            case(
                row("alpha", "beta", Mark::None, "TODO"),
                Opened,
                Change::Keyword,
                BeforeClick,
                TypeKeyword,
            ),
            case(
                row("alpha", "delta", Mark::Bold, "LATER"),
                Never,
                All,
                Open,
                TypeKeyword,
            ),
            case(
                row("Journals", "beta", Mark::Link, "DONE"),
                Opened,
                All,
                Open,
                Leave,
            ),
            case(
                row("alpha", "beta", Mark::None, ""),
                Opened,
                Text,
                BeforeClick,
                Key(At::Start),
            ),
            // The caret goes behind a word that came from outside.
            case(
                row("alpha", "beta", Mark::None, ""),
                Never,
                All,
                BeforeClick,
                Key(At::End),
            ),
            // Text comes in before and behind the caret.
            case(
                row("alpha", "beta", Mark::None, ""),
                Never,
                All,
                Open,
                Key(At::End),
            ),
            // A mark comes in before the word the caret stands in.
            case(
                row("alpha", "beta", Mark::None, ""),
                Never,
                Marks,
                Open,
                Key(At::InRest),
            ),
            // The person typed in the row before: the change comes before the
            // next click, and while the editor is open.
            case(link(), Typed, Marks, BeforeClick, Key(At::End)),
            case(link(), Typed, All, Open, Key(At::End)),
            case(
                row("alpha", "beta", Mark::Bold, "TODO"),
                Typed,
                All,
                Open,
                TypeKeyword,
            ),
            case(
                row("alpha", "beta", Mark::Bold, ""),
                Typed,
                Marks,
                Open,
                Key(At::Start),
            ),
            case(
                row("alpha", "beta", Mark::None, "TODO"),
                Typed,
                Change::Keyword,
                Open,
                Leave,
            ),
        ])
        .collect()
}

const SITUATIONS: &[&str] = &[
    "first open",
    "opened before",
    "typed before",
    "moment: before the click",
    "moment: editor open",
    "moment: between two keys",
    "action: leave",
    "action: key at the start",
    "action: key in the first word",
    "action: key in the second word",
    "action: key at the end",
    "action: keyword by hand",
    "change: nothing",
    "change: text",
    "change: marks",
    "change: keyword",
    "change: all",
    "change: the word at the caret",
    "change: the word at the caret deleted",
    "change: row deleted",
    "change: row moved",
];

struct Probe<'a> {
    win: &'a Win<'a>,
    loro: bool,
    counts: Counts,
    next_id: Cell<u32>,
    /// Cases where the whole text from outside replaced the first of two keys.
    first_key_replaced: Cell<u32>,
    /// Cases with Loro where an editor with typed letters did not show the
    /// change from outside.
    shown_only_after_leaving: Cell<u32>,
    /// Cases with Loro where a key in an editor that showed an old mark brought
    /// that mark back.
    old_mark_back: Cell<u32>,
    /// Cases without Loro whose outside change a key's write overwrote.
    lost_between_key_and_write: Cell<u32>,
}

/// `(content, marks, task_state)` as the store holds them.
type Stored = (Option<String>, Option<String>, Option<String>);

fn stored_fields(row: &DataRow) -> Stored {
    let s = |k: &str| row.get(k).and_then(|v| v.as_string()).map(str::to_string);
    (s("content"), s("marks"), s("task_state"))
}

/// The stored row as source text: the keyword, then content with its marks
/// rendered back to their delimiters by the product.
pub(crate) fn surface(row: &DataRow) -> String {
    let content = row
        .get("content")
        .and_then(|v| v.as_string())
        .expect("a stored row has content");
    let marks = holon_frontend::link_segments::marks_of(row);
    let source = EditorViewModel::new(
        vec![],
        vec![],
        HashMap::new(),
        "content".into(),
        String::new(),
    )
    .project_authority(content, &marks, None);
    match row
        .get("task_state")
        .and_then(|v| v.as_string())
        .filter(|k| !k.is_empty())
    {
        Some(keyword) => format!("{keyword} {source}"),
        None => source,
    }
}

fn keyword_prefix_len(row: &Row) -> usize {
    if row.keyword.is_empty() {
        0
    } else {
        row.keyword.len() + 1
    }
}

/// The caret places of `at` in `surface` of `row`. `Start` before a mark's
/// opening delimiter and after it are the same letter.
fn anchors(surface: &str, row: &Row, at: At, end_word: &str) -> Vec<usize> {
    let body = keyword_prefix_len(row);
    let find = |w: &str| {
        surface[body..]
            .find(w)
            .map(|i| body + i)
            .unwrap_or_else(|| panic!("fixture: {w:?} is not in {surface:?}"))
    };
    match at {
        At::Start => {
            let mut v = vec![body, find(row.first)];
            v.dedup();
            v
        }
        At::InFirst => vec![find(row.first) + 2],
        At::InRest => vec![find(row.rest.split(' ').next().expect("a second word")) + 2],
        At::End => vec![find(end_word) + end_word.len()],
    }
}

fn insert(s: &str, at: usize, typed: &str) -> String {
    format!("{}{typed}{}", &s[..at], &s[at..])
}

/// The last word of the start row: an `End` caret stays after it when a
/// text is appended from outside.
fn end_word(row: &Row) -> &str {
    row.rest
        .split(' ')
        .next_back()
        .filter(|w| !w.is_empty())
        .unwrap_or(row.first)
}

impl Probe<'_> {
    fn stored(&self, id: &str) -> Option<DataRow> {
        let rows = self
            .win
            .runtime
            .block_on(self.win.env.query_sql(&format!(
                "SELECT id, content, marks, json_extract(properties, '$.task_state') AS task_state \
                 FROM block_raw WHERE id = 'block:{id}'"
            )))
            .unwrap_or_else(|e| panic!("read {id}: {e:#}"));
        assert!(rows.len() <= 1, "{id} is stored {} times", rows.len());
        rows.into_iter().next()
    }

    fn stored_row(&self, id: &str) -> DataRow {
        self.stored(id)
            .unwrap_or_else(|| panic!("{id} is not stored"))
    }

    fn shown(&self, id: &str) -> Option<String> {
        let els = self.win.elements();
        text_box(&els, &EntityUri::block(id)).and_then(|t| t.displayed_text.clone())
    }

    fn editing(&self, id: &str) -> bool {
        painted(&self.win.elements(), &EntityUri::block(id), "editable_text").is_some()
    }

    fn key(&self, k: &str) {
        let ks = gpui::Keystroke::parse(k).unwrap_or_else(|e| panic!("key {k:?}: {e:?}"));
        let window = self.win.window;
        self.win.app.borrow_mut().update(|cx| {
            window
                .update(cx, |_, window, cx| {
                    window.dispatch_keystroke(ks.clone(), cx)
                })
                .expect("the window is alive for a key")
        });
    }

    fn type_text(&self, text: &str) {
        for ch in text.chars() {
            match ch {
                ' ' => self.key("space"),
                c => self.key(&c.to_string()),
            }
        }
    }

    fn caret_to(&self, at: usize) {
        self.key("home");
        for _ in 0..at {
            self.key("right");
        }
        self.win.settle();
    }

    fn settle_all(&self) {
        self.win.settle();
        self.win.runtime.block_on(self.win.env.settle());
        self.win.settle();
    }

    /// Write `row` into `id`, only the fields that differ from `before`.
    fn write(&self, id: &str, row: &Row, before: Option<&Row>) {
        let (runtime, env) = (self.win.runtime, self.win.env);
        if before.map(Row::source) != Some(row.source()) {
            set_block_field(runtime, env, id, "content", &row.source());
            // A content write that keeps the text keeps the stored marks.
            if row.mark == Mark::None && before.is_some_and(|b| b.mark != Mark::None) {
                set_block_field(runtime, env, id, "marks", "[]");
            }
        }
        if before.map(|b| b.keyword) != Some(row.keyword) {
            set_block_field(runtime, env, id, "task_state", row.keyword);
        }
    }

    /// The stored `id` holds `row`: content, keyword, mark kinds, and its
    /// source text as the product renders it back.
    fn landed(&self, id: &str, row: &Row) -> Result<(), String> {
        let stored = self
            .stored(id)
            .ok_or_else(|| format!("{id} is not stored, the model is {:?}", row.shown()))?;
        let (content, marks, keyword) = stored_fields(&stored);
        let kinds: Vec<String> = holon_frontend::link_segments::marks_of(&stored)
            .iter()
            .map(|m| format!("{:?}", m.mark))
            .collect();
        let wanted = match row.mark {
            Mark::None => None,
            Mark::Bold => Some("Bold"),
            Mark::Link => Some("Link"),
        };
        let marks_ok = match wanted {
            None => kinds.is_empty(),
            Some(w) => kinds.len() == 1 && kinds[0].starts_with(w),
        };
        let source = surface(&stored);
        if content.as_deref() == Some(row.plain().as_str())
            && keyword.as_deref().unwrap_or_default() == row.keyword
            && marks_ok
            && source == row.shown()
        {
            Ok(())
        } else {
            Err(format!(
                "{id} stores content {content:?}, marks {marks:?}, keyword {keyword:?}, source \
                 {source:?}; the model is {:?}",
                row.shown()
            ))
        }
    }

    fn check_shown(&self, id: &str, wanted: &str, when: &str) -> Result<(), TestCaseError> {
        let shown = self.shown(id);
        prop_assert_eq!(
            shown.as_deref(),
            Some(wanted),
            "the editor shows {:?}, the stored row is {:?} ({})",
            shown,
            wanted,
            when
        );
        Ok(())
    }

    fn check(&self, case: &Case) -> Result<(), TestCaseError> {
        let n = self.next_id.get();
        self.next_id.set(n + 1);
        let id = format!("epr-{n}");
        let (runtime, env) = (self.win.runtime, self.win.env);
        runtime
            .block_on(env.create_block(&id, GRAFT_PAGE_ID, case.start.first))
            .unwrap_or_else(|e| panic!("graft {id}: {e:#}"));
        self.write(&id, &case.start, None);
        self.settle_all();
        self.landed(&id, &case.start)
            .unwrap_or_else(|e| panic!("fixture: the start row: {e}"));
        self.win.rows_painted(&[id.as_str()], None, WIDTH);
        if case.before != Before::Never {
            self.win.edit(&id, WIDTH);
            if case.before == Before::Typed {
                self.key("end");
                self.key("x");
                self.settle_all();
                self.key("backspace");
                self.settle_all();
            }
            self.win.blur();
            self.settle_all();
            self.landed(&id, &case.start)
                .unwrap_or_else(|e| panic!("fixture: the row after the first visit: {e}"));
        }
        let result = self.run(&id, case);
        self.win.blur();
        if self.stored(&id).is_some() {
            runtime
                .block_on(env.delete_block(&id))
                .unwrap_or_else(|e| panic!("delete {id}: {e:#}"));
        }
        self.settle_all();
        result
    }

    fn count(&self, case: &Case) {
        let c = &self.counts;
        c.hit(match case.before {
            Before::Never => "first open",
            Before::Opened => "opened before",
            Before::Typed => "typed before",
        });
        c.hit(match case.moment {
            Moment::BeforeClick => "moment: before the click",
            Moment::Open => "moment: editor open",
            Moment::BetweenKeys => "moment: between two keys",
        });
        c.hit(match case.action {
            Action::Leave => "action: leave",
            Action::Key(At::Start) => "action: key at the start",
            Action::Key(At::InFirst) => "action: key in the first word",
            Action::Key(At::InRest) => "action: key in the second word",
            Action::Key(At::End) => "action: key at the end",
            Action::TypeKeyword => "action: keyword by hand",
        });
        c.hit(case.change.situation());
    }

    fn run(&self, id: &str, case: &Case) -> Result<(), TestCaseError> {
        self.count(case);
        let present = case.change.apply(&case.start);
        let w_start = case.start.shown();
        let w_now = present.shown();
        let typed = case.typed();
        // The row the editor shows when the action starts.
        let mut editor_row = &present;
        match case.moment {
            Moment::BeforeClick => {
                self.change(id, case, &present);
                self.settle_all();
                self.landed(id, &present)
                    .unwrap_or_else(|e| panic!("fixture: the change from outside: {e}"));
                self.win.edit(id, WIDTH);
                self.check_shown(id, &w_now, "at the click after the change")?;
            }
            Moment::Open => {
                self.win.edit(id, WIDTH);
                self.check_shown(id, &w_start, "at the click")?;
                if let Action::Key(at) = case.action {
                    self.caret_to(anchors(&w_start, &case.start, at, end_word(&case.start))[0]);
                }
                self.change(id, case, &present);
                self.settle_all();
                match case.change {
                    Change::Deleted => return self.after_delete(id),
                    Change::Moved => return self.after_move(id, &w_start),
                    _ => {}
                }
                if let Err(e) = self.landed(id, &present) {
                    return Err(TestCaseError::fail(format!(
                        "the store lost the change from outside while the editor was open: {e}"
                    )));
                }
                if self.keeps_old_row(case, id, &w_start, &w_now) {
                    editor_row = &case.start;
                    self.count_old_row();
                } else {
                    self.check_shown(id, &w_now, "the change came while the editor was open")?;
                }
            }
            Moment::BetweenKeys => {
                self.win.edit(id, WIDTH);
                self.check_shown(id, &w_start, "at the click")?;
                let Action::Key(at) = case.action else {
                    unreachable!("normalized: keys between keys")
                };
                self.caret_to(anchors(&w_start, &case.start, at, end_word(&case.start))[0]);
                self.key("x");
                self.change(id, case, &present);
                self.key("y");
                self.settle_all();
            }
        }
        let new_keyword = ["LATER", "DONE", "TODO"]
            .into_iter()
            .find(|k| *k != present.keyword && *k != case.start.keyword)
            .expect("another keyword");
        match case.action {
            Action::Leave => return self.leave_and_click_again(id),
            Action::TypeKeyword => {
                self.caret_to(0);
                for _ in 0..keyword_prefix_len(editor_row) {
                    self.key("delete");
                }
                self.type_text(&format!("{new_keyword} "));
                self.settle_all();
            }
            Action::Key(at) => {
                if case.moment == Moment::BeforeClick {
                    self.caret_to(anchors(&w_now, &present, at, end_word(&present))[0]);
                }
                if case.moment != Moment::BetweenKeys {
                    self.type_text(typed);
                    self.settle_all();
                }
            }
        }
        let after = surface(&self.stored_row(id));
        // Without Loro a key's write can overwrite what came between the key
        // and its write: a known loss. The outside writes text, marks and
        // keyword one after the other, so each of them is lost or stays; the
        // keys stay.
        if !self.loro && case.moment == Moment::BetweenKeys && present != case.start {
            let Action::Key(at) = case.action else {
                unreachable!("normalized: keys between keys")
            };
            let versions = [&case.start, &present];
            let lost = versions
                .iter()
                .flat_map(|text| versions.map(|mark| (text, mark)))
                .flat_map(|(text, mark)| versions.map(|keyword| (text, mark, keyword)))
                .map(|(text, mark, keyword)| Row {
                    mark: mark.mark,
                    keyword: keyword.keyword,
                    ..(*text).clone()
                })
                .filter(|row| *row != present)
                .any(|row| {
                    let shown = row.shown();
                    anchors(&shown, &row, at, end_word(&case.start))
                        .into_iter()
                        .any(|p| insert(&shown, p, typed) == after)
                });
            if lost {
                eprintln!(
                    "[lost] without Loro the key's write overwrote the change from outside: {case:?}"
                );
                self.lost_between_key_and_write
                    .set(self.lost_between_key_and_write.get() + 1);
                return Ok(());
            }
        }
        // The outside writer sends a whole text and saw no typed letter, so it
        // can take away the key that was on its way. Each later key stays.
        let replaced = case.moment == Moment::BetweenKeys
            && present.source() != case.start.source()
            && !after.contains(typed);
        let typed = if replaced { &typed[1..] } else { typed };
        // `row` with the person's edit in it.
        let edited = |row: &Row| -> Vec<String> {
            let shown = row.shown();
            match case.action {
                Action::Leave => unreachable!("returned above"),
                Action::TypeKeyword => vec![format!("{new_keyword} {}", row.source())],
                Action::Key(at) => {
                    // An `End` caret stays after the word it was put after.
                    let at_caret = match case.moment {
                        Moment::BeforeClick => &present,
                        Moment::Open | Moment::BetweenKeys => &case.start,
                    };
                    anchors(&shown, row, at, end_word(at_caret))
                        .into_iter()
                        .map(|p| insert(&shown, p, typed))
                        .collect()
                }
            }
        };
        let expected = if matches!(case.change, Change::WordAtCursor | Change::DeleteAtCursor) {
            let kept = (0..after.len())
                .filter(|i| after[*i..].starts_with(typed))
                .any(|i| format!("{}{}", &after[..i], &after[i + typed.len()..]) == w_now);
            prop_assert!(
                kept,
                "after {typed:?} the store holds {after:?}: not the row from outside {w_now:?} \
                 with the typed letters"
            );
            vec![after.clone()]
        } else {
            edited(&present)
        };
        let old_mark = Row {
            mark: case.start.mark,
            ..present.clone()
        };
        let at_the_mark = matches!(
            case.action,
            Action::TypeKeyword | Action::Key(At::Start | At::InFirst)
        );
        if at_the_mark
            && self.may_keep_old_row(case)
            && !expected.contains(&after)
            && edited(&old_mark).contains(&after)
        {
            eprintln!("[mark] with Loro a key brought an old mark back: {case:?} -> {after:?}");
            self.old_mark_back.set(self.old_mark_back.get() + 1);
            return self.leave_and_click_again(id);
        }
        prop_assert!(
            expected.contains(&after),
            "after typing the store holds {after:?}, wanted one of {expected:?} (the stored row \
             {w_now:?} plus the keys)"
        );
        if replaced {
            self.first_key_replaced
                .set(self.first_key_replaced.get() + 1);
        }
        let own_text = match case.action {
            Action::Key(at) => anchors(&w_start, &case.start, at, end_word(&case.start))
                .into_iter()
                .map(|p| insert(&w_start, p, case.typed()))
                .find(|t| self.shown(id).as_deref() == Some(t)),
            Action::TypeKeyword => Some(format!("{new_keyword} {}", case.start.source())),
            Action::Leave => unreachable!("returned above"),
        };
        if !own_text.is_some_and(|own| self.keeps_old_row(case, id, &own, &after)) {
            self.check_shown(id, &after, "after the keys")?;
        } else if case.moment == Moment::BetweenKeys {
            self.count_old_row();
        }
        self.leave_and_click_again(id)
    }

    fn may_keep_old_row(&self, case: &Case) -> bool {
        self.loro
            && match case.moment {
                Moment::BeforeClick => false,
                Moment::Open => case.before == Before::Typed,
                Moment::BetweenKeys => true,
            }
    }

    /// The allowed gap: with Loro, an editor that holds typed letters keeps
    /// `own`, its own text, and not a change that came while it was open.
    fn keeps_old_row(&self, case: &Case, id: &str, own: &str, wanted: &str) -> bool {
        self.may_keep_old_row(case) && own != wanted && self.shown(id).as_deref() == Some(own)
    }

    fn count_old_row(&self) {
        self.shown_only_after_leaving
            .set(self.shown_only_after_leaving.get() + 1);
    }

    /// Leaving writes nothing, and the next click shows the stored row.
    fn leave_and_click_again(&self, id: &str) -> Result<(), TestCaseError> {
        let stored = self.stored_row(id);
        self.leave_writes_nothing(id, &stored)?;
        self.win.edit(id, WIDTH);
        self.check_shown(id, &surface(&stored), "at the click after leaving")
    }

    fn change(&self, id: &str, case: &Case, present: &Row) {
        let (runtime, env) = (self.win.runtime, self.win.env);
        match case.change {
            Change::Deleted => runtime
                .block_on(env.delete_block(id))
                .unwrap_or_else(|e| panic!("delete {id}: {e:#}")),
            Change::Moved => {
                let params: holon_api::StorageEntity = HashMap::from([
                    (
                        "id".into(),
                        holon_api::Value::String(EntityUri::block(id).to_string()),
                    ),
                    (
                        "parent_id".into(),
                        holon_api::Value::String(EntityUri::block(HOME_ROW).to_string()),
                    ),
                ]);
                runtime
                    .block_on(env.test_ctx().execute_op("block", "move_block", params))
                    .unwrap_or_else(|e| panic!("move {id} under {HOME_ROW}: {e:#}"))
            }
            _ => self.write(id, present, Some(&case.start)),
        }
    }

    fn leave_writes_nothing(&self, id: &str, before: &DataRow) -> Result<(), TestCaseError> {
        self.win.blur();
        self.settle_all();
        let after = self.stored_row(id);
        prop_assert_eq!(
            stored_fields(&after),
            stored_fields(before),
            "leaving the editor wrote to {}",
            id
        );
        Ok(())
    }

    /// The deleted row paints nothing, and a key brings it back to no store.
    fn after_delete(&self, id: &str) -> Result<(), TestCaseError> {
        let shown = self.shown(id);
        prop_assert!(shown.is_none(), "the deleted {id} still paints {shown:?}");
        self.type_text("x");
        self.settle_all();
        self.win.blur();
        self.settle_all();
        let stored = self.stored(id).map(|r| stored_fields(&r));
        prop_assert!(
            stored.is_none(),
            "a key after the delete stored {id} again: {stored:?}"
        );
        Ok(())
    }

    /// The moved row shows its unchanged text; a key lands at the caret when
    /// it still edits, and writes nothing when it does not.
    fn after_move(&self, id: &str, wanted: &str) -> Result<(), TestCaseError> {
        if let Some(shown) = self.shown(id) {
            prop_assert_eq!(&shown, wanted, "the moved {} shows another text", id);
        }
        let editing = self.editing(id);
        self.type_text("x");
        self.settle_all();
        let after = surface(&self.stored_row(id));
        let expected = if editing {
            format!("{wanted}x")
        } else {
            wanted.to_string()
        };
        prop_assert_eq!(
            &after,
            &expected,
            "after a key in the moved {} (still editing: {}) the store holds another text",
            id,
            editing
        );
        self.leave_writes_nothing(id, &self.stored_row(id))
    }
}

fn run_mode(title: &'static str, loro: bool) {
    let started = std::time::Instant::now();
    let Booted {
        mut app,
        runtime,
        env,
        rebind,
        window,
        bounds,
    } = boot(title, loro);
    runtime
        .block_on(graft_displayed_text_tree(&env))
        .expect("graft the main-panel tree");
    runtime
        .block_on(env.create_block(HOME_ROW, GRAFT_PAGE_ID, "home"))
        .unwrap_or_else(|e| panic!("graft {HOME_ROW}: {e:#}"));
    runtime.block_on(env.settle());
    {
        let win = Win {
            app: std::cell::RefCell::new(&mut app),
            window,
            bounds: &bounds,
            runtime: &runtime,
            env: &env,
        };
        win.resize(WIDTH, HEIGHT);
        let probe = Probe {
            win: &win,
            loro,
            counts: Counts::new(SITUATIONS),
            next_id: Cell::new(0),
            first_key_replaced: Cell::new(0),
            shown_only_after_leaving: Cell::new(0),
            old_mark_back: Cell::new(0),
            lost_between_key_and_write: Cell::new(0),
        };
        let part = if loro { "with Loro" } else { "without Loro" };
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_part(part, fixed_cases(), arb_case(), CASES, &probe.counts, |c| {
                probe.check(c)
            })
        }));
        eprintln!(
            "[lost] {part}: {} cases where a key's write overwrote the change from outside, {} \
             where the text from outside replaced the first of two keys, {} where it showed only \
             after leaving, {} where an old mark came back; {:?} for the part",
            probe.lost_between_key_and_write.get(),
            probe.first_key_replaced.get(),
            probe.shown_only_after_leaving.get(),
            probe.old_mark_back.get(),
            started.elapsed()
        );
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }
    Booted {
        app,
        runtime,
        env,
        rebind,
        window,
        bounds,
    }
    .shutdown();
}

#[test]
fn the_editor_shows_the_present_row_with_loro() {
    run_mode("Holon-Editor-Present-Row-Loro", true);
}

#[test]
fn the_editor_shows_the_present_row_without_loro() {
    run_mode("Holon-Editor-Present-Row-Sql", false);
}
