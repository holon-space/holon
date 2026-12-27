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

use gpui::EntityInputHandler as _;
use gpui_component::WindowExt as _;
use holon_api::EntityUri;
use holon_api::widget_spec::DataRow;
use holon_frontend::editor_view_model::EditorViewModel;
use holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_ID;
use holon_integration_tests::pbt::window_slice::seed::graft_displayed_text_tree;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

use crate::pbt_harness::window::Booted;
use crate::pbt_harness::window::Counts;
use crate::pbt_harness::window::TEXT_PAD;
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
    /// Another text, with no word and no mark of the old one.
    Replaced,
    /// The second word gets the sign that opens the menu of commands.
    Slash,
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
            Change::Replaced => {
                row.first = "new";
                row.rest = String::new();
                row.mark = Mark::None;
            }
            Change::Slash => row.rest.insert(0, '/'),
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
            Change::Replaced => "change: another text",
            Change::Slash => "change: a slash before the second word",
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
    /// The letter behind the caret is deleted.
    Erase(At),
    /// Two letters come from the clipboard.
    Paste(At),
    /// A selection of two letters is typed over.
    Replace(At),
    /// A selection of two letters is there when the change comes, and is then
    /// typed over.
    ReplaceHeld(At),
    /// A letter is composed (IME, dead key) while the change comes.
    Compose(At),
    /// Enter cuts the row in two.
    Split(At),
    /// A letter, its undo, then Enter.
    UndoSplit(At),
    /// After the change a letter, its undo, then the redo.
    Redo(At),
    /// A letter, the change and the leaving with no frame between them.
    KeyThenLeave(At),
    /// The shown keyword is replaced by hand; Enter follows with no frame
    /// between them.
    KeywordSplit(At),
    /// Backspace at the start of the row below brings its text into this row.
    JoinBelow,
    /// The menu of pages is open when the change comes; then Enter.
    Menu,
}

impl Action {
    /// Enter, a join, or an entry of a menu; the other place steps change
    /// letters.
    fn changes_lines(self) -> bool {
        matches!(
            self,
            Action::Split(_)
                | Action::UndoSplit(_)
                | Action::KeywordSplit(_)
                | Action::JoinBelow
                | Action::Menu
        )
    }

    /// A step that uses a caret place.
    fn is_place_step(self) -> bool {
        !matches!(self, Action::Leave | Action::Key(_) | Action::TypeKeyword)
    }

    fn place(self) -> Option<At> {
        match self {
            Action::Key(at)
            | Action::Erase(at)
            | Action::Paste(at)
            | Action::Replace(at)
            | Action::ReplaceHeld(at)
            | Action::Compose(at)
            | Action::Split(at)
            | Action::UndoSplit(at)
            | Action::Redo(at)
            | Action::KeyThenLeave(at)
            | Action::KeywordSplit(at) => Some(at),
            Action::Leave | Action::TypeKeyword | Action::JoinBelow | Action::Menu => None,
        }
    }
}

/// Where the click that opens the line lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Click {
    /// On the first letter.
    Front,
    /// Behind the last letter.
    Behind,
}

#[derive(Clone)]
struct Case {
    start: Row,
    before: Before,
    change: Change,
    moment: Moment,
    action: Action,
    click: Click,
}

impl std::fmt::Debug for Case {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:?} {:?} {:?} start {:?} before: {:?} click: {:?}",
            self.change,
            self.moment,
            self.action,
            self.start.shown(),
            self.before,
            self.click
        )
    }
}

impl Case {
    /// A change at the caret needs a caret in the second word of an open
    /// editor; a change between two keys needs keys; a row that goes away
    /// does so while it edits; a line gets another text while it is closed,
    /// and then the row below joins it. No new text comes beside an open menu:
    /// with Loro the store may then place the entry at another letter.
    fn normalized(mut self) -> Self {
        match self.change {
            Change::WordAtCursor | Change::DeleteAtCursor => {
                if self.moment == Moment::BeforeClick {
                    self.moment = Moment::Open;
                }
                self.action = Action::Key(At::InRest);
            }
            Change::Replaced => {
                self.moment = Moment::BeforeClick;
                self.action = Action::JoinBelow;
            }
            Change::Deleted | Change::Moved => {
                self.moment = Moment::Open;
                self.action = Action::Key(At::End);
            }
            _ => {}
        }
        match self.action {
            Action::KeyThenLeave(_) => self.moment = Moment::BetweenKeys,
            Action::Compose(_) | Action::ReplaceHeld(_) => self.moment = Moment::Open,
            Action::Menu => {
                self.moment = Moment::Open;
                if matches!(self.change, Change::Text | Change::All | Change::Slash) {
                    self.change = Change::Keyword;
                }
            }
            Action::Key(_) => {}
            _ if self.moment == Moment::BetweenKeys => self.action = Action::Key(At::End),
            _ => {}
        }
        // The letters behind the caret are letters of the caret's word.
        let in_word = |at| match at {
            At::Start => At::InFirst,
            At::End => At::InRest,
            at => at,
        };
        self.action = match self.action {
            Action::Erase(at) => Action::Erase(in_word(at)),
            Action::Replace(at) => Action::Replace(in_word(at)),
            Action::ReplaceHeld(at) => Action::ReplaceHeld(in_word(at)),
            // A letter typed in a link opens the list of pages, and Enter then
            // takes a page from it.
            Action::UndoSplit(At::InFirst) if self.change.apply(&self.start).mark == Mark::Link => {
                Action::UndoSplit(At::InRest)
            }
            // The same behind a slash and the list of commands.
            Action::UndoSplit(At::InRest | At::End) if self.change == Change::Slash => {
                Action::UndoSplit(At::Start)
            }
            action => action,
        };
        self
    }

    /// The letters the action takes away behind the caret, and what it puts
    /// there.
    fn typed(&self) -> (usize, &'static str) {
        match (self.action, self.moment) {
            (Action::Erase(_), _) => (1, ""),
            (Action::Paste(_), _) => (0, "pq"),
            (Action::Replace(_) | Action::ReplaceHeld(_), _) => (2, "x"),
            (Action::Compose(_), _) => (0, "ü"),
            (Action::KeyThenLeave(_), _) => (0, "x"),
            (_, Moment::BetweenKeys) => (0, "xy"),
            _ => (0, "x"),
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
        click: Click::Front,
    }
    .normalized()
}

/// The same case with a click behind the text of the line.
fn behind(case: Case) -> Case {
    Case {
        click: Click::Behind,
        ..case
    }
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
    .project_authority(content, &marks, None)
    .text;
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
        At::InRest => {
            let word = row.rest.split(' ').next().expect("a second word");
            vec![find(word.trim_start_matches('/')) + 2]
        }
        At::End => vec![find(end_word) + end_word.len()],
    }
}

fn insert(s: &str, at: usize, typed: &str) -> String {
    replace(s, at, (0, typed))
}

fn replace(s: &str, at: usize, (gone, typed): (usize, &str)) -> String {
    format!("{}{typed}{}", &s[..at], &s[at + gone..])
}

/// The place of `at` in the content of `row`, which has no keyword and no
/// delimiters.
fn content_place(row: &Row, at: At, end_word: &str) -> usize {
    let content = Row {
        mark: Mark::None,
        keyword: "",
        ..row.clone()
    };
    anchors(&content.shown(), &content, at, end_word)[0]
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

    /// Click the closed line of `case` and wait until it edits.
    fn click(&self, id: &str, case: &Case) {
        match case.click {
            Click::Front => {
                self.win.edit(id, WIDTH);
            }
            Click::Behind => self.click_behind(id),
        }
    }

    /// A click behind the last letter of the last line.
    fn click_behind(&self, id: &str) {
        let read = self.win.text_rect(&self.win.elements(), id, WIDTH);
        self.win.click(
            read.x + read.width - TEXT_PAD / 2.0,
            read.y + read.height - 2.0,
        );
        self.win.frame_until(
            || format!("a click behind the text of {id} opened no editor"),
            |els| painted(els, &EntityUri::block(id), "editable_text").is_some(),
        );
    }

    /// The caret at `at` of `row` after the click of `case`. A click behind the
    /// text has put it at the end already.
    fn caret_after_click(&self, case: &Case, shown: &str, row: &Row, at: At) {
        if (case.click, at) != (Click::Behind, At::End) {
            self.caret_to(anchors(shown, row, at, end_word(row))[0]);
        }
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
            self.click(&id, case);
            if case.before == Before::Typed {
                self.key("end");
                self.key("x");
                self.settle_all();
                self.key("backspace");
                self.settle_all();
            }
            self.caret_to(0);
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
        if case.click == Click::Behind {
            c.hit("click: behind the text");
        }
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
            Action::Erase(_) => "action: delete",
            Action::Paste(_) => "action: paste",
            Action::Replace(_) => "action: typed over a selection",
            Action::ReplaceHeld(_) => "action: the change meets a selection",
            Action::Compose(_) => "action: the change meets a composition",
            Action::Redo(_) => "action: undo, then redo",
            Action::KeyThenLeave(_) => "action: leave at the same moment",
            Action::Split(_) => "action: enter",
            Action::UndoSplit(_) => "action: undo, then enter",
            Action::KeywordSplit(_) => "action: keyword by hand, then enter at once",
            Action::JoinBelow => "action: backspace joins the row below",
            Action::Menu => "action: the change meets an open menu",
        });
        c.hit(case.change.situation());
        if case.action.is_place_step() {
            let now = case.change.apply(&case.start).keyword;
            c.hit(match (case.start.keyword, now) {
                (old, new) if old == new => "keyword stays",
                ("", _) => "keyword comes",
                (_, "") => "keyword goes",
                (old, new) if old.len() == new.len() => "keyword of the same length",
                _ => "keyword of another length",
            });
        }
    }

    fn run(&self, id: &str, case: &Case) -> Result<(), TestCaseError> {
        self.count(case);
        let present = case.change.apply(&case.start);
        let w_start = case.start.shown();
        let w_now = present.shown();
        if case.action == Action::JoinBelow {
            return self.join_below(id, case, &present);
        }
        if case.action == Action::Menu {
            return self.pick_from_menu(id, case, &present);
        }
        let typed = case.typed().1;
        // The row the editor shows when the action starts.
        let mut editor_row = &present;
        match case.moment {
            Moment::BeforeClick => {
                self.change(id, case, &present);
                self.settle_all();
                self.landed(id, &present)
                    .unwrap_or_else(|e| panic!("fixture: the change from outside: {e}"));
                self.click(id, case);
                self.check_shown(id, &w_now, "at the click after the change")?;
            }
            Moment::Open => {
                self.click(id, case);
                self.check_shown(id, &w_start, "at the click")?;
                if let Some(at) = case.action.place() {
                    self.caret_after_click(case, &w_start, &case.start, at);
                }
                match case.action {
                    Action::ReplaceHeld(_) => self.select_two(),
                    Action::Compose(_) => self.compose("u", true),
                    _ => {}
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
                if matches!(case.action, Action::Compose(_)) {
                    // The editor shows the letter under way until it is done.
                } else if self.keeps_old_row(case, id, &w_start, &w_now) {
                    editor_row = &case.start;
                    self.count_old_row();
                } else {
                    self.check_shown(id, &w_now, "the change came while the editor was open")?;
                }
            }
            Moment::BetweenKeys => {
                self.click(id, case);
                self.check_shown(id, &w_start, "at the click")?;
                let at = case.action.place().expect("normalized: a key between keys");
                self.caret_after_click(case, &w_start, &case.start, at);
                self.key("x");
                self.change(id, case, &present);
                match case.action {
                    Action::KeyThenLeave(_) => self.win.blur(),
                    _ => self.key("y"),
                }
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
            Action::KeywordSplit(at) => {
                self.key("home");
                for _ in 0..keyword_prefix_len(editor_row) {
                    self.key("delete");
                }
                self.type_text(&format!("{new_keyword} "));
                let typed_row = Row {
                    keyword: new_keyword,
                    ..editor_row.clone()
                };
                let shown = typed_row.shown();
                self.key("home");
                for _ in 0..anchors(&shown, &typed_row, at, end_word(&case.start))[0] {
                    self.key("right");
                }
                let wanted = Row {
                    keyword: new_keyword,
                    ..present.clone()
                };
                return self.split(id, &typed_row, &wanted, at, end_word(&case.start));
            }
            Action::Key(at)
            | Action::Erase(at)
            | Action::Paste(at)
            | Action::Replace(at)
            | Action::ReplaceHeld(at)
            | Action::Compose(at)
            | Action::Split(at)
            | Action::UndoSplit(at)
            | Action::Redo(at)
            | Action::KeyThenLeave(at) => {
                let at_caret = match case.moment {
                    Moment::BeforeClick => {
                        self.caret_after_click(case, &w_now, &present, at);
                        &present
                    }
                    Moment::Open | Moment::BetweenKeys => &case.start,
                };
                match case.action {
                    Action::Split(_) => {
                        return self.split(id, editor_row, &present, at, end_word(at_caret));
                    }
                    Action::UndoSplit(_) => {
                        self.type_text("x");
                        self.settle_all();
                        self.key("secondary-z");
                        self.settle_all();
                        self.landed(id, &present).map_err(|e| {
                            TestCaseError::fail(format!("after a letter and its undo: {e}"))
                        })?;
                        self.check_shown(id, &w_now, "after a letter and its undo")?;
                        self.caret_to(anchors(&w_now, &present, at, end_word(at_caret))[0]);
                        return self.split(id, &present, &present, at, end_word(at_caret));
                    }
                    Action::Redo(_) => return self.redo(id, &present, at, end_word(at_caret)),
                    Action::KeyThenLeave(_) => {}
                    Action::ReplaceHeld(_) => self.type_text(typed),
                    Action::Compose(_) => self.compose(typed, false),
                    Action::Erase(_) => self.key("delete"),
                    Action::Paste(_) => {
                        self.win.app.borrow_mut().update(|cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(typed.into()))
                        });
                        self.key("secondary-v");
                    }
                    Action::Replace(_) => {
                        self.select_two();
                        self.type_text(typed);
                    }
                    _ if case.moment == Moment::BetweenKeys => {}
                    _ => self.type_text(typed),
                }
                self.settle_all();
            }
            Action::JoinBelow | Action::Menu => unreachable!("returned above"),
        }
        let after = surface(&self.stored_row(id));
        // Without Loro a key's write can overwrite what came between the key
        // and its write: a known loss. The outside writes text, marks and
        // keyword one after the other, so each of them is lost or stays; the
        // keys stay.
        if !self.loro && case.moment == Moment::BetweenKeys && present != case.start {
            let at = case.action.place().expect("normalized: a key between keys");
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
        let typed = (case.typed().0, if replaced { &typed[1..] } else { typed });
        // `row` with the person's edit in it.
        let edited = |row: &Row| -> Vec<String> {
            let shown = row.shown();
            match case.action {
                Action::TypeKeyword => vec![format!("{new_keyword} {}", row.source())],
                action => {
                    let at = action.place().expect("the other actions returned above");
                    // An `End` caret stays after the word it was put after.
                    let at_caret = match case.moment {
                        Moment::BeforeClick => &present,
                        Moment::Open | Moment::BetweenKeys => &case.start,
                    };
                    anchors(&shown, row, at, end_word(at_caret))
                        .into_iter()
                        .flat_map(|p| {
                            // A change that is shown leaves a cursor at the end
                            // of a selection: the input has no way to set one.
                            let cursor = matches!(action, Action::ReplaceHeld(_))
                                .then(|| insert(&shown, p + typed.0, typed.1));
                            std::iter::once(replace(&shown, p, typed)).chain(cursor)
                        })
                        .collect()
                }
            }
        };
        let expected = if matches!(case.change, Change::WordAtCursor | Change::DeleteAtCursor) {
            let typed = typed.1;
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
        let at_the_mark = matches!(case.action, Action::TypeKeyword)
            || matches!(case.action.place(), Some(At::Start | At::InFirst));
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
        if matches!(case.action, Action::KeyThenLeave(_)) {
            return self.leave_and_click_again(id);
        }
        let own_text = match case.action {
            Action::TypeKeyword => Some(format!("{new_keyword} {}", case.start.source())),
            action => {
                let at = action.place().expect("the other actions returned above");
                anchors(&w_start, &case.start, at, end_word(&case.start))
                    .into_iter()
                    .map(|p| replace(&w_start, p, case.typed()))
                    .find(|t| self.shown(id).as_deref() == Some(t))
            }
        };
        if !own_text.is_some_and(|own| self.keeps_old_row(case, id, &own, &after)) {
            self.check_shown(id, &after, "after the keys")?;
        } else if case.moment == Moment::BetweenKeys {
            self.count_old_row();
        }
        self.leave_and_click_again(id)
    }

    fn select_two(&self) {
        self.key("shift-right");
        self.key("shift-right");
        self.win.settle();
    }

    /// The platform's composition calls on the focused input: `text` under way,
    /// or `text` done.
    fn compose(&self, text: &str, under_way: bool) {
        let window = self.win.window;
        self.win.app.borrow_mut().update(|cx| {
            window
                .update(cx, |_, window, cx| {
                    let input = window.focused_input(cx).expect("an open editor");
                    input.update(cx, |input, cx| {
                        if under_way {
                            input.replace_and_mark_text_in_range(None, text, Some(0..1), window, cx)
                        } else {
                            input.replace_text_in_range(None, text, window, cx)
                        }
                    })
                })
                .expect("the window is alive for a composition")
        });
        self.win.settle();
    }

    /// The person's letter goes with its undo and comes back with its redo, at
    /// its place in the row from outside.
    fn redo(&self, id: &str, present: &Row, at: At, end_word: &str) -> Result<(), TestCaseError> {
        self.type_text("x");
        self.settle_all();
        self.key("secondary-z");
        self.settle_all();
        self.landed(id, present)
            .map_err(|e| TestCaseError::fail(format!("after a letter and its undo: {e}")))?;
        self.key(if cfg!(target_os = "macos") {
            "cmd-shift-z"
        } else {
            "ctrl-y"
        });
        self.settle_all();
        let shown = present.shown();
        let wanted: Vec<String> = anchors(&shown, present, at, end_word)
            .into_iter()
            .map(|p| insert(&shown, p, "x"))
            .collect();
        let after = surface(&self.stored_row(id));
        prop_assert!(
            wanted.contains(&after),
            "after the redo the store holds {after:?}, wanted one of {wanted:?}"
        );
        self.check_shown(id, &after, "after the redo")?;
        self.leave_and_click_again(id)
    }

    /// Enter in a line that shows `shown`, which is older than the stored row
    /// only where [`Self::keeps_old_row`] allows it: the row keeps the letters
    /// before the caret and its keyword, a new row below gets the others.
    fn split(
        &self,
        id: &str,
        shown: &Row,
        wanted: &Row,
        at: At,
        end_word: &str,
    ) -> Result<(), TestCaseError> {
        let before = self.siblings();
        self.key("enter");
        self.settle_all();
        let new: Vec<DataRow> = self
            .siblings()
            .into_iter()
            .filter(|row| before.iter().all(|old| old.get("id") != row.get("id")))
            .collect();
        let text = |row: &DataRow| stored_fields(row).0.unwrap_or_default();
        let content = wanted.plain();
        let cut = |place: usize| (content[..place].trim_end(), content[place..].trim_start());
        let (mut head, mut tail) = cut(content_place(wanted, at, end_word));
        let stored = self.stored_row(id);
        let mut got: Vec<String> = std::iter::once(&stored).chain(&new).map(text).collect();
        // Allowed gap: another device wrote in front of the caret and the line
        // still shows the text without it, so the stored text is cut at the
        // caret's byte in the shown one.
        let old_place = content_place(shown, at, end_word);
        if self.loro && content[..old_place] != shown.plain()[..old_place] {
            let old = cut(old_place);
            if got == [old.0, old.1] {
                self.counts.hit(CUT_AT_THE_OLD_PLACE);
                (head, tail) = old;
            }
        }
        let mut want = vec![head.to_string(), tail.to_string()];
        // At the start of the text either row may keep the id.
        if head.is_empty() {
            got.sort();
            want.sort();
        }
        let now = self.shown(id);
        for row in &new {
            let new_id = row.get("id").and_then(|v| v.as_string()).expect("an id");
            let new_id = EntityUri::parse(new_id).expect("a block id");
            self.win.blur();
            self.win
                .runtime
                .block_on(self.win.env.delete_block(new_id.id()))
                .unwrap_or_else(|e| panic!("delete {new_id}: {e:#}"));
        }
        self.settle_all();
        prop_assert_eq!(
            &got,
            &want,
            "Enter cut {:?} at another letter than the one at the caret (the editor shows {:?})",
            &content,
            now
        );
        if !head.is_empty() {
            let keyword = stored_fields(&stored).2.unwrap_or_default();
            prop_assert_eq!(keyword.as_str(), wanted.keyword, "the keyword after Enter");
        }
        self.leave_and_click_again(id)
    }

    /// The rows of the page, in no order.
    fn siblings(&self) -> Vec<DataRow> {
        self.win
            .runtime
            .block_on(self.win.env.query_sql(&format!(
                "SELECT id, content, marks, json_extract(properties, '$.task_state') AS task_state \
                 FROM block_raw WHERE parent_id = 'block:{GRAFT_PAGE_ID}'"
            )))
            .unwrap_or_else(|e| panic!("read the rows of the page: {e:#}"))
    }

    /// Backspace at the start of the row below: its text stands behind this
    /// row's, the caret between them, wherever it stood in this row before.
    fn join_below(&self, id: &str, case: &Case, present: &Row) -> Result<(), TestCaseError> {
        const BELOW: &str = "omega";
        let below = format!("{id}-below");
        let (runtime, env) = (self.win.runtime, self.win.env);
        runtime
            .block_on(env.create_block(&below, GRAFT_PAGE_ID, BELOW))
            .unwrap_or_else(|e| panic!("graft {below}: {e:#}"));
        self.settle_all();
        self.win.rows_painted(&[id, below.as_str()], None, WIDTH);
        if case.moment != Moment::BeforeClick {
            self.win.edit(id, WIDTH);
            self.check_shown(id, &case.start.shown(), "at the click")?;
            self.caret_to(0);
        }
        self.change(id, case, present);
        self.settle_all();
        self.landed(id, present)
            .unwrap_or_else(|e| panic!("fixture: the change from outside: {e}"));
        self.win.edit(&below, WIDTH);
        self.caret_to(0);
        self.key("backspace");
        self.settle_all();
        self.type_text("x");
        self.settle_all();
        let left = self.stored(&below);
        if left.is_some() {
            self.win.blur();
            runtime
                .block_on(env.delete_block(&below))
                .unwrap_or_else(|e| panic!("delete {below}: {e:#}"));
            self.settle_all();
        }
        prop_assert!(left.is_none(), "Backspace left the row below: {left:?}");
        let after = surface(&self.stored_row(id));
        let wanted = format!("{}x{BELOW}", present.shown());
        prop_assert_eq!(
            &after,
            &wanted,
            "after Backspace in the row below and a letter"
        );
        // With Loro a line in which the person typed shows the joined words
        // only after they leave it, like each change that they did not type.
        let own = format!("{}x", present.shown());
        if self.loro && case.before == Before::Typed && self.shown(id).as_deref() == Some(&own) {
            self.count_old_row();
        } else {
            self.check_shown(id, &after, "after Backspace in the row below and a letter")?;
        }
        self.leave_and_click_again(id)
    }

    /// Enter makes the two lines of `cut`, no letter and no mark goes, and no
    /// menu is open before it.
    fn check_cut(&self, cut: &Cut) -> Result<(), TestCaseError> {
        let n = self.next_id.get();
        self.next_id.set(n + 1);
        let id = format!("epr-{n}");
        let (runtime, env) = (self.win.runtime, self.win.env);
        runtime
            .block_on(env.create_block(&id, GRAFT_PAGE_ID, "new"))
            .unwrap_or_else(|e| panic!("graft {id}: {e:#}"));
        set_block_field(runtime, env, &id, "content", cut.source);
        if !cut.keyword.is_empty() {
            set_block_field(runtime, env, &id, "task_state", cut.keyword);
        }
        self.settle_all();
        self.win.rows_painted(&[id.as_str()], None, WIDTH);
        self.counts.hit(cut.situation);
        let menu_entry = |entry: &str| {
            self.win.frame_until(
                || format!("no selected entry {entry:?}: {cut:?}"),
                |els| {
                    els.iter()
                        .any(|e| e.widget_type == "popup_item_selected" && e.el_id.contains(entry))
                },
            );
        };
        self.click_behind(&id);
        for step in &cut.steps {
            match step {
                Step::Key(key) => self.key(key),
                Step::OpenMenu(letters) => {
                    self.type_text(letters);
                    menu_entry("");
                }
                Step::TakeNewPage => {
                    for _ in 0..3 {
                        self.key("down");
                    }
                    menu_entry("create_new");
                    self.key("enter");
                    self.settle_all();
                }
                Step::ClickFirstLetter => {
                    let line = self.win.text_rect(&self.win.elements(), &id, WIDTH);
                    self.win
                        .click(line.x + TEXT_PAD + 1.0, line.y + line.height / 2.0);
                }
            }
        }
        self.settle_all();
        let open_menu = self
            .win
            .elements()
            .iter()
            .any(|e| e.widget_type.starts_with("popup_item"));
        let own = self.stored_row(&id);
        let others: Vec<DataRow> = self
            .siblings()
            .into_iter()
            .filter(|row| row.get("id") != own.get("id"))
            .collect();
        self.key("enter");
        self.settle_all();
        let mut rows: Vec<(String, String)> = self
            .siblings()
            .iter()
            .filter(|row| others.iter().all(|other| other.get("id") != row.get("id")))
            .map(|row| {
                let id = row.get("id").and_then(|v| v.as_string()).expect("an id");
                (id.to_string(), surface(row).trim().to_string())
            })
            .collect();
        self.win.blur();
        for (row, _) in &rows {
            let row = EntityUri::parse(row).expect("a block id");
            runtime
                .block_on(env.delete_block(row.id()))
                .unwrap_or_else(|e| panic!("delete {row}: {e:#}"));
        }
        self.settle_all();
        // At the start or the end of the text either row may keep the id.
        rows.sort_by(|a, b| a.1.cmp(&b.1));
        let mut wanted = cut.lines.to_vec();
        wanted.sort();
        let got: Vec<String> = rows.into_iter().map(|(_, text)| text).collect();
        prop_assert_eq!(got, wanted, "the lines after Enter");
        prop_assert!(!open_menu, "a menu was open before Enter");
        Ok(())
    }

    /// The entry of the open menu stands in place of the letters that were
    /// typed for it, and no other letter goes.
    fn pick_from_menu(&self, id: &str, case: &Case, present: &Row) -> Result<(), TestCaseError> {
        const TYPED: &str = " ü [[qq";
        let with = |row: &Row, end: &str| Row {
            rest: format!("{}{end}", row.rest),
            ..row.clone()
        };
        let menu = |when: &str, entry: &str| {
            self.win.frame_until(
                || format!("no selected entry {entry:?} {when}: {case:?}"),
                |els| {
                    els.iter()
                        .any(|e| e.widget_type == "popup_item_selected" && e.el_id.contains(entry))
                },
            )
        };
        self.win.edit(id, WIDTH);
        self.check_shown(id, &case.start.shown(), "at the click")?;
        self.key("end");
        self.type_text(TYPED);
        menu("after the letters that open the menu", "");
        self.settle_all();
        self.write(id, &with(present, TYPED), Some(&with(&case.start, TYPED)));
        self.settle_all();
        menu("after the change from outside", "");
        // The line itself holds the letters too, so the menu offers it. The
        // last entry makes a new page.
        for _ in 0..3 {
            self.key("down");
        }
        menu("at the end of the menu", "create_new");
        self.key("enter");
        self.settle_all();
        let after = surface(&self.stored_row(id));
        let entry = with(present, " ü [[qq]]").shown();
        prop_assert_eq!(&after, &entry, "after Enter in the open menu");
        let own = with(&case.start, " ü [[qq]]").shown();
        if self.loro && self.shown(id).as_deref() == Some(&own) {
            self.count_old_row();
        } else {
            self.check_shown(id, &after, "after Enter in the open menu")?;
        }
        self.leave_and_click_again(id)
    }

    /// The keyword changes from outside in an open line, then Enter: the row is
    /// cut at the caret, and it keeps the keyword from outside.
    fn check_enter(&self, case: &Case) -> Result<(), TestCaseError> {
        let n = self.next_id.get();
        self.next_id.set(n + 1);
        let id = format!("epr-{n}");
        let (runtime, env) = (self.win.runtime, self.win.env);
        let Action::Key(at) = case.action else {
            unreachable!()
        };
        runtime
            .block_on(env.create_block(&id, GRAFT_PAGE_ID, case.start.first))
            .unwrap();
        self.write(&id, &case.start, None);
        self.settle_all();
        self.win.rows_painted(&[id.as_str()], None, WIDTH);
        self.count(case);
        self.win.edit(&id, WIDTH);
        if case.before == Before::Typed {
            self.key("end");
            self.key("x");
            self.settle_all();
            self.key("backspace");
            self.settle_all();
        }
        let shown = case.start.shown();
        self.caret_to(anchors(&shown, &case.start, at, end_word(&case.start))[0]);
        let present = case.change.apply(&case.start);
        self.change(&id, case, &present);
        self.settle_all();
        self.landed(&id, &present)
            .unwrap_or_else(|e| panic!("fixture: {e}"));
        let seen = self.shown(&id);
        let all = || -> Vec<(String, String, String)> {
            runtime.block_on(env.query_sql(
                "SELECT id, content, json_extract(properties, '$.task_state') AS task_state FROM block_raw"
            )).unwrap().into_iter().map(|r| {
                let s = |k: &str| r.get(k).and_then(|v| v.as_string()).unwrap_or("").to_string();
                (s("id"), s("content"), s("task_state"))
            }).collect()
        };
        let before = all();
        self.key("enter");
        self.settle_all();
        let after = all();
        let new: Vec<_> = after
            .iter()
            .filter(|r| !before.iter().any(|b| b.0 == r.0))
            .cloned()
            .collect();
        let old = after.iter().find(|r| r.0 == format!("block:{id}")).cloned();
        eprintln!("[mark] enter {case:?} shown {seen:?} -> old {old:?} new {new:?}");
        self.win.blur();
        for r in new
            .iter()
            .map(|r| r.0.trim_start_matches("block:").to_string())
            .chain([id.clone()])
        {
            runtime.block_on(env.delete_block(&r)).unwrap();
        }
        self.settle_all();
        let plain = present.plain();
        let cut = anchors(
            &plain,
            &Row {
                keyword: "",
                ..present.clone()
            },
            at,
            end_word(&case.start),
        )[0];
        let old = old.expect("the row is stored");
        prop_assert_eq!(
            (old.1.trim(), old.2.as_str()),
            (plain[..cut].trim(), present.keyword),
            "{:?}",
            case
        );
        prop_assert_eq!(new.len(), 1);
        prop_assert_eq!(new[0].1.trim(), plain[cut..].trim(), "{:?}", case);
        Ok(())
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
    run_cases_with(false, title, loro, fixed_cases(), arb_case(), SITUATIONS);
}

fn run_cases_with(
    enter: bool,
    title: &'static str,
    loro: bool,
    fixed: Vec<Case>,
    drawn: impl Strategy<Value = Case>,
    situations: &[&'static str],
) {
    in_window(title, loro, situations, |probe, part| {
        run_part(part, fixed, drawn, CASES, &probe.counts, |c| {
            if enter {
                probe.check_enter(c)
            } else {
                probe.check(c)
            }
        })
    });
}

/// Runs `body` in a window of its own, with the name of the store.
fn in_window(
    title: &'static str,
    loro: bool,
    situations: &[&'static str],
    body: impl FnOnce(&Probe<'_>, &str),
) {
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
            counts: Counts::new(situations),
            next_id: Cell::new(0),
            first_key_replaced: Cell::new(0),
            shown_only_after_leaving: Cell::new(0),
            old_mark_back: Cell::new(0),
            lost_between_key_and_write: Cell::new(0),
        };
        let part = if loro { "with Loro" } else { "without Loro" };
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(&probe, part)));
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

/// Each step that acts at a place in the text, in a row whose keyword, marks or
/// text came from outside.
fn arb_place_case(lines: bool) -> impl Strategy<Value = Case> {
    let start = (
        prop::sample::select(vec!["alpha", "Journals"]),
        prop::sample::select(vec!["beta", "delta"]),
        prop::sample::select(vec![Mark::None, Mark::Bold, Mark::Link]),
        prop::sample::select(KEYWORDS.to_vec()),
    )
        .prop_map(|(f, r, m, k)| row(f, r, m, k));
    let mut changes = vec![
        Change::Nothing,
        Change::Text,
        Change::Marks,
        Change::Keyword,
        Change::Keyword,
        Change::All,
        Change::Slash,
    ];
    if lines {
        // Only a join follows another text.
        changes.push(Change::Replaced);
    }
    let change = prop::sample::select(changes);
    let moment = prop::sample::select(vec![Moment::BeforeClick, Moment::Open]);
    let at = prop::sample::select(vec![At::Start, At::InFirst, At::InRest, At::End]);
    let action = at.prop_flat_map(move |at| {
        prop::sample::select(vec![
            Action::Erase(at),
            Action::Paste(at),
            Action::Replace(at),
            Action::ReplaceHeld(at),
            Action::Compose(at),
            Action::Split(at),
            Action::UndoSplit(at),
            Action::Redo(at),
            Action::KeyThenLeave(at),
            Action::KeywordSplit(at),
            Action::JoinBelow,
            Action::Menu,
        ])
        .prop_filter("a step of this test", move |a| a.changes_lines() == lines)
    });
    let before = prop::sample::select(vec![Before::Never, Before::Opened, Before::Typed]);
    let click = prop::sample::select(vec![Click::Front, Click::Behind]);
    (start, before, change, moment, action, click).prop_map(|(s, b, c, m, a, click)| Case {
        click,
        ..case(s, b, c, m, a)
    })
}

fn fixed_place_cases() -> Vec<Case> {
    use Action::*;
    use Before::*;
    use Change::*;
    use Moment::*;
    let plain = |keyword| row("alpha", "beta", Mark::None, keyword);
    // Another device sets, replaces or removes the keyword of an open row in
    // which the person typed.
    let typed_in = [
        ("", Split(At::InRest)),
        ("TODO", Split(At::InFirst)),
        ("DONE", Split(At::InRest)),
        ("LATER", Split(At::InFirst)),
        ("LATER", Split(At::End)),
        ("", Split(At::Start)),
        ("", Erase(At::InRest)),
        ("LATER", Paste(At::InFirst)),
        ("DONE", Replace(At::InRest)),
        ("TODO", ReplaceHeld(At::InRest)),
        ("", Compose(At::End)),
        ("TODO", Compose(At::InFirst)),
        ("LATER", Compose(At::InRest)),
        ("DONE", Redo(At::InRest)),
        ("LATER", KeyThenLeave(At::End)),
        ("", UndoSplit(At::InRest)),
        ("LATER", KeywordSplit(At::InRest)),
        ("", JoinBelow),
        ("LATER", JoinBelow),
        ("", Menu),
        ("LATER", Menu),
    ]
    .map(|(keyword, action)| case(plain(keyword), Typed, Change::Keyword, Open, action));
    // The same in a marked row, and in a row with nothing from outside.
    let bold = row("alpha", "delta", Mark::Bold, "");
    let link = row("Journals", "beta", Mark::Link, "TODO");
    typed_in
        .into_iter()
        .chain([
            case(
                bold.clone(),
                Typed,
                Change::Keyword,
                Open,
                Split(At::InRest),
            ),
            case(
                bold.clone(),
                Typed,
                Change::Keyword,
                Open,
                Replace(At::InFirst),
            ),
            case(
                link.clone(),
                Typed,
                Change::Keyword,
                Open,
                Split(At::InRest),
            ),
            case(link, Opened, Change::Keyword, BeforeClick, JoinBelow),
            // The place of the join is not in the text the editor showed.
            case(plain(""), Opened, Text, BeforeClick, JoinBelow),
            // The same place is beside another letter there.
            case(plain(""), Opened, Replaced, BeforeClick, JoinBelow),
            case(bold, Never, All, BeforeClick, Split(At::End)),
            case(plain("TODO"), Never, Marks, Open, Menu),
            case(plain("TODO"), Never, Marks, Open, Split(At::InRest)),
            // A sign that opens a menu comes from outside: no menu opens.
            case(
                row("alpha", "beta", Mark::Bold, ""),
                Never,
                Marks,
                Open,
                Split(At::InFirst),
            ),
            case(plain(""), Never, Slash, Open, Split(At::InRest)),
            behind(case(plain(""), Typed, Slash, Open, Split(At::End))),
            case(plain(""), Typed, Slash, Open, Split(At::InFirst)),
            // The click itself brings the sign: the closed line shows none.
            behind(case(
                row("Journals", "beta", Mark::Link, ""),
                Never,
                Nothing,
                BeforeClick,
                Split(At::InRest),
            )),
            behind(case(
                row("alpha", "/beta", Mark::Bold, ""),
                Never,
                Nothing,
                BeforeClick,
                Split(At::InRest),
            )),
            case(plain(""), Never, Text, Open, Split(At::End)),
            // The row reaches the editor, or waits for the end of a
            // composition.
            case(plain(""), Never, Change::Keyword, Open, Compose(At::End)),
            case(
                plain("TODO"),
                Never,
                Change::Keyword,
                Open,
                Compose(At::InRest),
            ),
            case(plain("LATER"), Never, All, Open, Compose(At::InFirst)),
            case(
                plain("TODO"),
                Never,
                Change::Keyword,
                Open,
                ReplaceHeld(At::InRest),
            ),
            case(plain(""), Never, Change::Keyword, Open, Redo(At::InFirst)),
            case(
                plain("DONE"),
                Never,
                Change::Keyword,
                Open,
                KeyThenLeave(At::InRest),
            ),
            case(plain("DONE"), Never, Nothing, Open, Erase(At::InFirst)),
            case(plain(""), Opened, Text, BeforeClick, Erase(At::InRest)),
            // The caret stood at the start when the person left the line.
            behind(case(
                plain("TODO"),
                Opened,
                Nothing,
                BeforeClick,
                Paste(At::End),
            )),
            behind(case(plain(""), Never, All, BeforeClick, Split(At::End))),
            case(plain("TODO"), Never, Marks, Open, Paste(At::InRest)),
            case(plain(""), Never, Slash, Open, Replace(At::InRest)),
            behind(case(
                row("Journals", "beta", Mark::Link, ""),
                Never,
                Nothing,
                BeforeClick,
                Paste(At::End),
            )),
            case(plain(""), Never, Nothing, Open, KeywordSplit(At::InRest)),
            case(
                plain("LATER"),
                Never,
                Nothing,
                Open,
                KeywordSplit(At::InFirst),
            ),
        ])
        .collect()
}

const LETTER_SITUATIONS: &[&str] = &[
    "click: behind the text",
    "first open",
    "opened before",
    "typed before",
    "moment: before the click",
    "moment: editor open",
    "moment: between two keys",
    "action: delete",
    "action: paste",
    "action: typed over a selection",
    "action: the change meets a selection",
    "action: the change meets a composition",
    "action: undo, then redo",
    "action: leave at the same moment",
    "change: nothing",
    "change: text",
    "change: marks",
    "change: keyword",
    "change: all",
    "change: a slash before the second word",
    "keyword stays",
    "keyword comes",
    "keyword goes",
    "keyword of the same length",
    "keyword of another length",
];

const LINE_SITUATIONS: &[&str] = &[
    "click: behind the text",
    "first open",
    "opened before",
    "typed before",
    "moment: before the click",
    "moment: editor open",
    "action: enter",
    "action: undo, then enter",
    "action: keyword by hand, then enter at once",
    "action: backspace joins the row below",
    "action: the change meets an open menu",
    "change: nothing",
    "change: text",
    "change: marks",
    "change: keyword",
    "change: all",
    "change: another text",
    "change: a slash before the second word",
    "keyword stays",
    "keyword comes",
    "keyword goes",
    "keyword of the same length",
    "keyword of another length",
];

/// Counted, so that the repair of this gap turns the test red until the
/// exemption in `Probe::split` is gone.
const CUT_AT_THE_OLD_PLACE: &str = "gap of holon-work #2512: enter cuts at the old place";

/// The steps that use a caret place: those that change `lines`, or those that
/// change letters. One test for both comes close to the time limit of a test.
fn run_places(title: &'static str, loro: bool, lines: bool) {
    let mut situations = if lines {
        LINE_SITUATIONS.to_vec()
    } else {
        LETTER_SITUATIONS.to_vec()
    };
    if loro && lines {
        situations.push(CUT_AT_THE_OLD_PLACE);
    }
    run_cases_with(
        false,
        title,
        loro,
        fixed_place_cases()
            .into_iter()
            .filter(|case| case.action.changes_lines() == lines)
            .collect(),
        arb_place_case(lines),
        &situations,
    );
}

#[test]
fn a_step_acts_at_the_letter_the_caret_stands_at_with_loro() {
    run_places("Holon-Editor-Lines-Loro", true, true);
}

#[test]
fn a_step_acts_at_the_letter_the_caret_stands_at_without_loro() {
    run_places("Holon-Editor-Lines-Sql", false, true);
}

#[test]
fn a_letter_changes_where_the_caret_stands_with_loro() {
    run_places("Holon-Editor-Letters-Loro", true, false);
}

#[test]
fn a_letter_changes_where_the_caret_stands_without_loro() {
    run_places("Holon-Editor-Letters-Sql", false, false);
}

/// A line, what the person does in it after a click behind its text, and the
/// two lines that Enter then makes of it.
#[derive(Clone, Debug)]
struct Cut {
    situation: &'static str,
    source: &'static str,
    keyword: &'static str,
    steps: Vec<Step>,
    lines: [String; 2],
}

#[derive(Clone, Copy, Debug)]
enum Step {
    Key(&'static str),
    /// Letters, and the menu that they open.
    OpenMenu(&'static str),
    /// The last entry of the open menu of pages.
    TakeNewPage,
    ClickFirstLetter,
}

/// End, `lefts` letters to the left, Enter.
fn cut_after_click(source: &'static str, keyword: &'static str, lefts: usize) -> Cut {
    let (head, tail) = source.split_at(source.len() - lefts);
    let head = if keyword.is_empty() {
        head.to_string()
    } else {
        format!("{keyword} {head}")
    };
    Cut {
        situation: "a click, then enter",
        source,
        keyword,
        steps: std::iter::once(Step::Key("end"))
            .chain(std::iter::repeat_n(Step::Key("left"), lefts))
            .collect(),
        lines: [head.trim_end().to_string(), tail.to_string()],
    }
}

/// End, `lefts` letters to the left into a finished link that nobody types,
/// Enter: behind the letters of the link, or in front of them.
fn cut_at_a_finished_link(lefts: usize, lines: [&str; 2]) -> Cut {
    Cut {
        situation: "the caret in a finished link, then enter",
        lines: lines.map(str::to_string),
        ..cut_after_click("ab [[t-widget:aa][cd]]", "", lefts)
    }
}

/// Behind the first word of `alpha beta`.
const BEHIND_ALPHA: [Step; 6] = [
    Step::Key("home"),
    Step::Key("right"),
    Step::Key("right"),
    Step::Key("right"),
    Step::Key("right"),
    Step::Key("right"),
];

const LEAVING: [&str; 5] = [
    "a menu left by left",
    "a menu left by right",
    "a menu left by home",
    "a menu left by end",
    "a menu left by a click",
];

/// Letters that open a menu, then the caret leaves their word, then Enter.
fn cut_after_a_left_menu(typed: &'static str, leaving: &'static str) -> Cut {
    let (steps, head, tail) = match leaving {
        "a menu left by left" => (
            vec![Step::Key("left"); typed.len()],
            "alpha".to_string(),
            format!("{} beta", typed.trim_start()),
        ),
        "a menu left by right" => (
            vec![Step::Key("right")],
            format!("alpha{typed}"),
            "beta".to_string(),
        ),
        "a menu left by end" => (
            vec![Step::Key("end")],
            format!("alpha{typed} beta"),
            String::new(),
        ),
        to_the_start => (
            vec![if to_the_start == "a menu left by home" {
                Step::Key("home")
            } else {
                Step::ClickFirstLetter
            }],
            String::new(),
            format!("alpha{typed} beta"),
        ),
    };
    Cut {
        situation: leaving,
        source: "alpha beta",
        keyword: "",
        steps: BEHIND_ALPHA
            .into_iter()
            .chain([Step::OpenMenu(typed)])
            .chain(steps)
            .collect(),
        lines: [head, tail],
    }
}

/// The lines with marks end in a word without one. The last link goes to the
/// page of these rows, the others to a target that is not there.
const MARKED: [&str; 5] = [
    "*ab* cd two",
    "ab [[t-widget:aa][cd]] two",
    "*ab* [[t-widget:aa][cd]] two",
    "[[t-widget:aa][cd]] two",
    "ab [[block:wslice-graft-page][cd]] two",
];
const MENU_LETTERS: [&str; 2] = [" [[qq", " /del"];

fn fixed_cuts() -> Vec<Cut> {
    let link = MARKED[1];
    let both = MARKED[2];
    assert!(MARKED[4].contains(GRAFT_PAGE_ID), "a link to a page");
    let mut cuts = vec![
        cut_after_click("ab cd two", "", 3),
        cut_after_click(
            "ab [[t-widget:aa][cd]] two three four five six seven",
            "",
            3,
        ),
        cut_after_click(link, "TODO", 3),
        cut_after_click(both, "TODO", 3),
        cut_at_a_finished_link(2, ["ab [[t-widget:aa][cd]]", ""]),
        cut_at_a_finished_link(4, ["ab", "[[t-widget:aa][cd]]"]),
        // Inside the command the menu stays, and the entry replaces it whole.
        Cut {
            situation: "an entry of a menu, then enter",
            source: "alpha beta",
            keyword: "",
            steps: BEHIND_ALPHA
                .into_iter()
                .chain([
                    Step::OpenMenu(" [[qq"),
                    Step::Key("left"),
                    Step::TakeNewPage,
                ])
                .collect(),
            lines: ["alpha [[qq]]".to_string(), "beta".to_string()],
        },
    ];
    cuts.extend(MARKED.map(|source| cut_after_click(source, "", 3)));
    for typed in MENU_LETTERS {
        cuts.extend(LEAVING.map(|leaving| cut_after_a_left_menu(typed, leaving)));
    }
    cuts
}

fn arb_cut() -> impl Strategy<Value = Cut> {
    prop_oneof![
        (
            prop::sample::select(MARKED.to_vec()),
            prop::sample::select(KEYWORDS.to_vec()),
            1..=3usize,
        )
            .prop_map(|(source, keyword, lefts)| cut_after_click(source, keyword, lefts)),
        (
            prop::sample::select(MENU_LETTERS.to_vec()),
            prop::sample::select(LEAVING.to_vec()),
        )
            .prop_map(|(typed, leaving)| cut_after_a_left_menu(typed, leaving)),
    ]
}

fn run_cuts(title: &'static str, loro: bool) {
    const SITUATIONS: &[&str] = &[
        "a click, then enter",
        "the caret in a finished link, then enter",
        "an entry of a menu, then enter",
        LEAVING[0],
        LEAVING[1],
        LEAVING[2],
        LEAVING[3],
        LEAVING[4],
    ];
    in_window(title, loro, SITUATIONS, |probe, part| {
        run_part(part, fixed_cuts(), arb_cut(), CASES, &probe.counts, |cut| {
            probe.check_cut(cut)
        })
    });
}

#[test]
fn enter_cuts_the_line_when_nobody_types_for_a_menu_with_loro() {
    run_cuts("Holon-Editor-Cuts-Loro", true);
}

#[test]
fn enter_cuts_the_line_when_nobody_types_for_a_menu_without_loro() {
    run_cuts("Holon-Editor-Cuts-Sql", false);
}

#[test]
fn the_editor_shows_the_present_row_with_loro() {
    run_mode("Holon-Editor-Present-Row-Loro", true);
}

#[test]
fn the_editor_shows_the_present_row_without_loro() {
    run_mode("Holon-Editor-Present-Row-Sql", false);
}

const PLACES: [At; 4] = [At::Start, At::InFirst, At::InRest, At::End];

fn keyword_into_a_typed_line(mark: Mark, at: At) -> Case {
    case(
        row("alpha", "beta", mark, ""),
        Before::Typed,
        Change::Keyword,
        Moment::Open,
        Action::Key(at),
    )
}

/// Another device gives a keyword to an open line without one, in which the
/// person typed before; then the person types.
fn arb_keyword_into_a_typed_line() -> impl Strategy<Value = Case> {
    (
        prop::sample::select(vec![Mark::None, Mark::Bold, Mark::Link]),
        prop::sample::select(PLACES.to_vec()),
    )
        .prop_map(|(mark, at)| keyword_into_a_typed_line(mark, at))
}

#[test]
fn a_keyword_from_outside_stays_when_a_typed_line_gets_a_letter_with_loro() {
    run_cases_with(
        false,
        "Holon-Editor-Keyword-Typed-Line-Loro",
        true,
        PLACES
            .iter()
            .map(|at| keyword_into_a_typed_line(Mark::None, *at))
            .collect(),
        arb_keyword_into_a_typed_line(),
        &[
            "typed before",
            "moment: editor open",
            "action: key at the start",
            "action: key in the first word",
            "action: key in the second word",
            "action: key at the end",
            "change: keyword",
        ],
    );
}

fn enter_case(keyword: &'static str, before: Before, at: At) -> Case {
    case(
        row("alpha", "beta", Mark::None, keyword),
        before,
        Change::Keyword,
        Moment::Open,
        Action::Key(at),
    )
}

/// The keyword changes from outside in an open line; then the person cuts the
/// line inside a word.
fn arb_enter_after_a_keyword_from_outside() -> impl Strategy<Value = Case> {
    (
        prop::sample::select(KEYWORDS.to_vec()),
        prop::sample::select(vec![Before::Typed, Before::Never]),
        prop::sample::select(vec![At::InRest, At::InFirst]),
    )
        .prop_map(|(k, b, at)| enter_case(k, b, at))
}

fn run_enter(title: &'static str, loro: bool) {
    run_cases_with(
        true,
        title,
        loro,
        KEYWORDS
            .iter()
            .flat_map(|k| [At::InRest, At::InFirst].map(|at| enter_case(k, Before::Typed, at)))
            .chain([enter_case("", Before::Never, At::InRest)])
            .collect(),
        arb_enter_after_a_keyword_from_outside(),
        &[
            "typed before",
            "first open",
            "moment: editor open",
            "change: keyword",
            "action: key in the first word",
            "action: key in the second word",
        ],
    );
}

#[test]
fn a_keyword_from_outside_enter_cuts_at_the_caret_with_loro() {
    run_enter("Holon-Editor-Enter-Loro", true);
}

#[test]
fn a_keyword_from_outside_enter_cuts_at_the_caret_without_loro() {
    run_enter("Holon-Editor-Enter-Sql", false);
}

#[gpui::test]
fn a_keyword_from_outside_ime_is_kept_when_the_composition_ends(cx: &mut gpui::TestAppContext) {
    let mut lost = Vec::new();
    for from in KEYWORDS {
        for to in KEYWORDS.into_iter().filter(|to| *to != from) {
            lost.extend(
                crate::editor_task_keyword_promotion::keyword_while_composing(cx, from, to),
            );
        }
    }
    assert!(
        lost.is_empty(),
        "[red] the write took the keyword from outside away: {lost:#?}"
    );
}
