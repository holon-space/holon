//! A person opens a line, with Enter or with a click, and types on. The answer
//! about the task words of the page comes at a drawn moment between the keys.
//! Each letter stands once, in its order and in its line, on the screen and in
//! the store, and also after the app was closed and started again.
//!
//! The person waits for the first drawing of a new line before the next key:
//! what happens to a key before it is not judged here. The line may close, and
//! open again, before the store has the last key: it shows the typed text at
//! each paint.
//!
//! The session saves typed text as the app does, without a text cell. A settle
//! waits for the answer, so nothing settles while the answer is held.

use std::cell::Cell;
use std::cell::RefCell;
use std::time::Duration;

use holon_api::EntityUri;
use holon_frontend::own_writes::last_answers;
use holon_frontend::own_writes::reads_asked;
use holon_frontend::own_writes::rows_held;
use holon_frontend::own_writes::writes_open;
use holon_frontend::reactive::BuilderServices;
use holon_gpui::bridge_hold::AnswerHold;
use holon_gpui::bridge_hold::hold_vocabulary_answers;
use holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_ID;
use holon_integration_tests::pbt::window_slice::seed::graft_displayed_text_tree;
use holon_integration_tests::test_environment::TestEnvironment;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

use crate::pbt_harness::settle::HANG_DEADLINE;
use crate::pbt_harness::settle::HeldWorkers;
use crate::pbt_harness::settle::Pump;
use crate::pbt_harness::settle::hold_tokio_workers_until_released;
use crate::pbt_harness::settle::pump_parks;
use crate::pbt_harness::settle::wait_until;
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
/// All lines of all cases stay in view.
const HEIGHT: f32 = 4000.0;
const CASES: u32 = 8;
const TEXT: &str = "alphabeta";
const PASTED: &str = "pq";
const OUTSIDE: &str = "outside";

const SITUATIONS: &[&str] = &[
    "Enter at the end",
    "Enter inside the text",
    "a click on a line",
    "a click on a task line",
    "the answer before the first key",
    "the answer between two keys",
    "the answer after the last key",
    "a second Enter",
    "a Backspace",
    "a paste",
    "the next key waits for the store",
    "the line closes before the store has the key",
    "the line opens again before the store has the key",
    "an outside change at rest",
    "an outside change while typing",
    "an outside change between letters",
    "an outside change while a letter waits at the store",
    "an Enter after a refused write",
    "an Enter while the last write is open",
    "a letter after an Enter while the last write is open",
    "an Enter at the end of a task line",
];

/// What happens to the write of the letter before a last Enter.
#[derive(Clone, Copy, Debug, PartialEq)]
enum LastWrite {
    Answered,
    Refused,
    Open,
    /// Like `Open`, and a letter follows the Enter before the release.
    OpenThenLetter,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Open {
    EnterAtEnd,
    EnterInside,
    Click,
    ClickTask,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Key {
    Letter(char),
    Enter,
    Backspace,
    Paste,
}

/// When the line closes after the last key.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Close {
    AtRest,
    BeforeTheStore,
    BeforeTheStoreThenOpen,
}

/// When another writer (a device, a program that saves the file, an agent)
/// changes the open line.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Outside {
    AtRest,
    WhileTyping,
    /// After the press of this index, while its write is on its way; more
    /// letters follow.
    BetweenLetters(usize),
    /// Like `BetweenLetters`, but the write of that press waits at the store
    /// until the outside change is in.
    HeldLetter(usize),
}

/// What the store keeps of a typed line: blanks at the end are cut.
fn kept(text: &str) -> String {
    holon_api::content_canonical::canonicalize_stored_content(text, false)
}

#[derive(Clone, Copy, Debug)]
struct Press {
    key: Key,
    /// The next key comes only when the store holds this one.
    stored: bool,
}

#[derive(Clone, Debug)]
struct Case {
    open: Open,
    presses: Vec<Press>,
    /// The answer comes after this many presses.
    answer: usize,
    /// The writes of the line have their answers before that answer, and
    /// with Loro the rows stay at the text before the first key until then.
    written_first: bool,
    close: Close,
    outside: Option<Outside>,
    /// A foreign row comes while the last write waits at the store.
    held: Option<Held>,
    last_write: LastWrite,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Held {
    /// The Loro document is held while the line is read after the answer of
    /// the last key.
    Document,
    /// The rows stay at the foreign row until the line was read after the
    /// answer of the last key.
    Row,
}

#[derive(Clone, Debug)]
struct Line {
    id: EntityUri,
    text: String,
    keyword: &'static str,
}

fn case(open: Open, keys: &[Key], answer: usize) -> Case {
    let press = |key| Press { key, stored: false };
    Case {
        open,
        presses: keys.iter().copied().map(press).collect(),
        answer,
        written_first: false,
        close: Close::AtRest,
        outside: None,
        held: None,
        last_write: LastWrite::Answered,
    }
}

fn fixed_cases() -> Vec<Case> {
    use Key::*;
    let mut stored_first = case(Open::ClickTask, &[Letter('v'), Letter('w')], 1);
    stored_first.presses[0].stored = true;
    let closed = |mut case: Case, close| {
        case.close = close;
        case
    };
    let outside = |mut case: Case, outside| {
        case.outside = Some(outside);
        case
    };
    vec![
        closed(
            case(Open::EnterAtEnd, &[Letter('v'), Letter('w')], 0),
            Close::BeforeTheStore,
        ),
        closed(
            case(Open::Click, &[Letter('v'), Letter('w')], 0),
            Close::BeforeTheStoreThenOpen,
        ),
        closed(
            case(Open::ClickTask, &[Letter('v'), Letter('w')], 2),
            Close::BeforeTheStore,
        ),
        case(
            Open::EnterAtEnd,
            &[Letter('v'), Letter('w'), Letter('x')],
            2,
        ),
        case(Open::EnterAtEnd, &[Letter('v'), Letter('w')], 2),
        case(Open::EnterInside, &[Letter('v'), Paste, Letter('w')], 1),
        case(Open::Click, &[Letter('v'), Backspace, Letter('w')], 1),
        case(
            Open::EnterAtEnd,
            &[Letter('v'), Enter, Letter('w'), Letter('x')],
            3,
        ),
        case(Open::EnterInside, &[Letter('v'), Letter('w')], 0),
        case(Open::ClickTask, &[Letter('v'), Letter('w')], 1),
        case(Open::ClickTask, &[Letter('v')], 1),
        stored_first,
        outside(
            case(Open::EnterAtEnd, &[Letter('v'), Letter('w')], 0),
            Outside::AtRest,
        ),
        outside(case(Open::ClickTask, &[Letter('v')], 1), Outside::AtRest),
        outside(
            case(Open::Click, &[Letter('v'), Letter('w')], 2),
            Outside::WhileTyping,
        ),
        outside(
            case(Open::ClickTask, &[Letter('v'), Letter('w')], 0),
            Outside::WhileTyping,
        ),
        outside(
            case(Open::Click, &[Letter('v'), Letter('w'), Letter('x')], 0),
            Outside::BetweenLetters(0),
        ),
        outside(
            case(Open::ClickTask, &[Letter('v'), Letter('w')], 0),
            Outside::BetweenLetters(0),
        ),
        outside(
            case(
                Open::EnterAtEnd,
                &[Letter('v'), Letter('w'), Letter('x')],
                3,
            ),
            Outside::BetweenLetters(1),
        ),
        // Enter after a blank at the end of a new line.
        outside(
            case(Open::EnterAtEnd, &[Letter(' '), Enter], 0),
            Outside::AtRest,
        ),
        // A blank at the end, the last answer, then the next letter.
        Case {
            open: Open::EnterAtEnd,
            presses: vec![
                Press {
                    key: Letter('v'),
                    stored: false,
                },
                Press {
                    key: Letter(' '),
                    stored: true,
                },
                Press {
                    key: Letter('w'),
                    stored: false,
                },
            ],
            answer: 0,
            written_first: false,
            close: Close::AtRest,
            outside: None,
            held: None,
            last_write: LastWrite::Answered,
        },
        Case {
            held: Some(Held::Document),
            ..case(Open::EnterAtEnd, &[Letter('v'), Letter('w')], 0)
        },
        Case {
            held: Some(Held::Row),
            ..case(Open::EnterAtEnd, &[Letter('v'), Letter('w')], 0)
        },
        // The store cuts the blank: the new line is empty, the old keeps
        // "word".
        case(
            Open::EnterAtEnd,
            &[
                Letter('w'),
                Letter('o'),
                Letter('r'),
                Letter('d'),
                Letter(' '),
                Enter,
            ],
            0,
        ),
        Case {
            last_write: LastWrite::Refused,
            ..case(Open::EnterAtEnd, &[Letter('v'), Letter(' '), Enter], 0)
        },
        Case {
            last_write: LastWrite::Open,
            ..case(Open::EnterAtEnd, &[Letter('v'), Letter(' '), Enter], 0)
        },
        Case {
            last_write: LastWrite::OpenThenLetter,
            ..case(
                Open::EnterAtEnd,
                &[
                    Letter('w'),
                    Letter('o'),
                    Letter('r'),
                    Letter('d'),
                    Enter,
                    Letter('n'),
                ],
                0,
            )
        },
        // The task line writes its source text; the store cuts the blank.
        case(
            Open::ClickTask,
            &[
                Letter('w'),
                Letter('o'),
                Letter('r'),
                Letter('d'),
                Letter(' '),
                Enter,
            ],
            0,
        ),
        // The row from before "z" is shown again after the answer of "z".
        Case {
            written_first: true,
            ..case(Open::EnterInside, &[Letter('z')], 1)
        },
        Case {
            written_first: true,
            ..outside(
                case(
                    Open::EnterInside,
                    &[Letter('z'), Letter('s'), Letter('s'), Letter('r')],
                    1,
                ),
                Outside::BetweenLetters(1),
            )
        },
        // Last, so that a hang here hides no other case.
        outside(
            case(
                Open::EnterAtEnd,
                &[Letter('v'), Letter('w'), Letter('x')],
                0,
            ),
            Outside::HeldLetter(0),
        ),
    ]
}

fn arb_case() -> impl Strategy<Value = Case> {
    let open = prop::sample::select(vec![
        Open::EnterAtEnd,
        Open::EnterInside,
        Open::Click,
        Open::ClickTask,
    ]);
    let key = prop_oneof![
        5 => proptest::char::range('r', 'z').prop_map(Key::Letter),
        1 => Just(Key::Letter(' ')),
        1 => Just(Key::Enter),
        1 => Just(Key::Backspace),
        1 => Just(Key::Paste),
    ];
    let press = (key, prop::bool::weighted(0.25)).prop_map(|(key, stored)| Press { key, stored });
    let close = prop_oneof![
        2 => Just(Close::AtRest),
        1 => Just(Close::BeforeTheStore),
        1 => Just(Close::BeforeTheStoreThenOpen),
    ];
    let outside = prop_oneof![
        2 => Just(None),
        1 => Just(Some(Outside::AtRest)),
        1 => Just(Some(Outside::WhileTyping)),
        1 => any::<prop::sample::Index>().prop_map(|at| Some(Outside::BetweenLetters(at.index(64)))),
    ];
    (
        open,
        proptest::collection::vec(press, 1..7),
        any::<prop::sample::Index>(),
        close,
        outside,
        any::<bool>(),
    )
        .prop_map(
            |(open, mut presses, at, close, mut outside, written_first)| {
                if let Some(Outside::BetweenLetters(after)) = &mut outside {
                    // At least one letter on each side of the outside change.
                    if presses.len() < 2 {
                        presses.push(presses[0]);
                    }
                    *after %= presses.len() - 1;
                    for (i, press) in presses.iter_mut().enumerate() {
                        press.stored = false;
                        if !matches!(press.key, Key::Letter(_)) {
                            press.key = Key::Letter(char::from(b'r' + i as u8));
                        }
                    }
                }
                (open, presses, at, close, outside, written_first)
            },
        )
        .prop_map(|(open, presses, at, close, outside, written_first)| {
            // The write of another writer waits for a tokio worker.
            let close = if outside.is_some() {
                Close::AtRest
            } else {
                close
            };
            let answer = at.index(presses.len() + 1);
            Case {
                open,
                answer,
                // Only letters before the answer: the other keys and a stored
                // key wait for a row, and a close holds the last write back.
                written_first: written_first
                    && close == Close::AtRest
                    && presses[..answer]
                        .iter()
                        .all(|p| !p.stored && matches!(p.key, Key::Letter(_))),
                presses,
                close,
                outside,
                held: None,
                last_write: LastWrite::Answered,
            }
        })
}

/// `(content, task_state)` of a stored line.
fn stored(
    runtime: &tokio::runtime::Runtime,
    app: &TestEnvironment,
    id: &EntityUri,
) -> Option<(String, String)> {
    let rows = runtime
        .block_on(app.query_sql(&format!(
            "SELECT content, json_extract(properties, '$.task_state') AS task_state FROM \
             block_raw WHERE id = '{id}'"
        )))
        .unwrap_or_else(|e| panic!("read {id}: {e:#}"));
    let row = rows.first()?;
    let field = |key: &str| {
        row.get(key)
            .and_then(|v| v.as_string())
            .unwrap_or_default()
            .to_string()
    };
    Some((field("content"), field("task_state")))
}

fn lines_are_stored(
    runtime: &tokio::runtime::Runtime,
    app: &TestEnvironment,
    lines: &[Line],
    when: &str,
) -> Result<(), String> {
    for line in lines {
        let wanted = Some((kept(&line.text), line.keyword.to_string()));
        let there = stored(runtime, app, &line.id);
        let typed = Some((line.text.clone(), line.keyword.to_string()));
        if there != wanted && there != typed {
            return Err(format!(
                "{when} the store holds {there:?} for {}, typed was {wanted:?}",
                line.id
            ));
        }
    }
    Ok(())
}

struct Walk<'a> {
    win: &'a Win<'a>,
    counts: Counts,
    next_id: Cell<u32>,
    /// The lines of the finished cases, for the check after the next start.
    typed: RefCell<Vec<Line>>,
    held_reads: Cell<usize>,
    /// Held-document cases whose read came before the hold.
    held_skipped: Cell<usize>,
    too_many_reads: RefCell<Vec<String>>,
    /// Holds the Loro projection until the answer of a `written_first` case.
    late_rows: RefCell<Option<tokio::sync::OwnedMutexGuard<()>>>,
}

impl Walk<'_> {
    fn pump(&self) {
        let app = self.win.app.borrow();
        assert!(
            pump_parks(|go_on| Pump::run_until_parked(&**app, go_on)),
            "a window task wakes itself on every poll"
        );
        self.win.bounds.flush();
    }

    /// Pump until `ready`, for a state in which the answer may be held.
    fn until(&self, what: &str, ready: impl Fn() -> bool) -> Result<(), TestCaseError> {
        self.until_within(what, Duration::from_secs(20), ready)
    }

    fn until_within(
        &self,
        what: &str,
        limit: Duration,
        ready: impl Fn() -> bool,
    ) -> Result<(), TestCaseError> {
        let engine = self.win.env.reactive_engine.get().expect("reactive engine");
        let reached = wait_until(
            &**self.win.app.borrow(),
            engine.ui_watermark(),
            &mut || self.pump(),
            &mut || ready(),
            HANG_DEADLINE.at_most(limit),
        );
        prop_assert!(reached, "hang guard: {}", what);
        Ok(())
    }

    /// The line with the cursor, once its editor is drawn with the focus.
    fn ready_editor(&self, other_than: Option<&EntityUri>) -> Result<EntityUri, TestCaseError> {
        let ready = || {
            let id = self.win.focused().filter(|id| Some(id) != other_than)?;
            let els = self.win.elements();
            let has_focus = painted(&els, &id, "editable_text")?.focused == Some(true);
            has_focus.then_some(id)
        };
        // A split that fails leaves no new editor: say so soon.
        self.until_within(
            "no new editor has the focus",
            Duration::from_secs(10),
            || ready().is_some(),
        )
        .inspect_err(|_| {
            eprintln!(
                "[no new editor] focused {:?}, other than {other_than:?}",
                self.win.focused()
            )
        })?;
        Ok(ready().expect("it was ready"))
    }

    fn shown(&self, id: &EntityUri) -> Option<String> {
        text_box(&self.win.elements(), id).and_then(|el| el.displayed_text.clone())
    }

    /// The open editor shows the typed text; the keyword of a task may stand
    /// before it once the answer is there.
    fn check_editor(&self, line: &Line, answered: bool, after: &str) -> Result<(), TestCaseError> {
        let shown = self.shown(&line.id);
        let with_keyword = format!("{} {}", line.keyword, line.text);
        prop_assert!(
            shown.as_deref() == Some(line.text.as_str())
                || answered && !line.keyword.is_empty() && shown == Some(with_keyword),
            "after {} the editor shows {:?}, typed was {:?}",
            after,
            shown,
            line.text
        );
        Ok(())
    }

    fn check(&self, case: &Case) -> Result<(), TestCaseError> {
        eprintln!("[case start] {case:?}");
        // A case that failed before its answer left the projection held.
        self.late_rows.borrow_mut().take();
        let reads_before = reads_asked();
        let answers_before = last_answers();
        let win = self.win;
        let n = self.next_id.get();
        self.next_id.set(n + 1);
        let name = format!("late-{n}");
        win.runtime
            .block_on(win.env.create_block(&name, GRAFT_PAGE_ID, TEXT))
            .unwrap_or_else(|e| panic!("graft {name}: {e:#}"));
        let keyword = if case.open == Open::ClickTask {
            set_block_field(win.runtime, win.env, &name, "task_state", "TODO");
            "TODO"
        } else {
            ""
        };
        win.settle();
        let els = win.rows_painted(&[name.as_str()], None, WIDTH);
        let mut lines = vec![Line {
            id: EntityUri::block(&name),
            text: TEXT.to_string(),
            keyword,
        }];
        let mut caret = TEXT.len();

        let split_at = match case.open {
            Open::EnterAtEnd => Some(TEXT.len()),
            Open::EnterInside => Some(5),
            Open::Click | Open::ClickTask => None,
        };
        if let Some(at) = split_at {
            win.edit(&name, WIDTH);
            win.key("home");
            (0..at).for_each(|_| win.key("right"));
            win.settle();
            caret = at;
        }
        let mut hold = Some(hold_vocabulary_answers());
        if split_at.is_some() {
            self.enter(&mut lines, &mut caret)?;
        } else {
            let read = win.text_rect(&els, &name, WIDTH);
            win.click_without_settle(read.x + TEXT_PAD + 4.0, read.y + 2.0);
            self.ready_editor(None)?;
            win.key("end");
        }
        let held = hold.as_ref().expect("the hold is shut");
        self.until("no answer came to the hold", || held.engaged())?;
        self.counts.hit(match case.open {
            Open::EnterAtEnd => "Enter at the end",
            Open::EnterInside => "Enter inside the text",
            Open::Click => "a click on a line",
            Open::ClickTask => "a click on a task line",
        });

        // The answer follows its key with nothing between them, so the row
        // still has the text from before the key, unless the key waited for the
        // store.
        self.answer_at(0, case, &mut hold, &lines)?;
        if case.written_first && case.answer > 0 {
            if let Some(projector) = win.env.loro_sync_handle() {
                *self.late_rows.borrow_mut() =
                    Some(win.runtime.block_on(projector.hold_outbound()));
            }
        }
        let last = case.presses.len() - 1;
        let mut workers = None;
        let mut lettered_line = false;
        let between = match case.outside {
            Some(Outside::BetweenLetters(after) | Outside::HeldLetter(after)) => Some(after),
            _ => None,
        };
        let held = match case.outside {
            Some(Outside::HeldLetter(after)) => Some(after),
            _ => None,
        };
        let dispatch_hold = win.env.engine().dispatch_hold().clone();
        let mut late_rows = None;
        let mut later = String::new();
        eprintln!("[first key]");
        for (i, press) in case.presses.iter().enumerate() {
            // Without tokio workers the write of the last key stays on its way.
            // The first letter of a line waits for a tokio worker itself; a
            // paste does not start that wait.
            if i == last
                && case.close != Close::AtRest
                && matches!(press.key, Key::Letter(_))
                && !press.stored
                && lettered_line
            {
                workers = Some(hold_tokio_workers_until_released(win.runtime.handle()));
            }
            let before = lines.len();
            if held == Some(i) {
                dispatch_hold.hold_next("block", "set_field");
            }
            let loro_held = case.held.is_some() && i == last && win.env.loro_doc_store().is_some();
            let held_before = rows_held();
            if loro_held {
                // A foreign row comes while the last write waits at the store.
                set_block_field(
                    win.runtime,
                    win.env,
                    lines.last().expect("a line").id.id(),
                    "content",
                    OUTSIDE,
                );
                dispatch_hold.hold_next("block", "set_field");
            }
            let last_enter = case.presses.iter().rposition(|p| p.key == Key::Enter);
            let before_enter = case.last_write != LastWrite::Answered && last_enter == Some(i + 1);
            match case.last_write {
                LastWrite::Refused if before_enter => dispatch_hold.fail_next("block", "set_field"),
                LastWrite::Open | LastWrite::OpenThenLetter if before_enter => {
                    dispatch_hold.hold_next("block", "set_field")
                }
                _ => {}
            }
            if case.last_write != LastWrite::Answered && last_enter == Some(i) {
                self.enter_after_last_write(case.last_write, &mut lines, &mut caret)?;
            } else if case.last_write == LastWrite::OpenThenLetter
                && last_enter.is_some_and(|at| i > at)
            {
                // Pressed together with the Enter.
            } else {
                self.press(press.key, &mut lines, &mut caret)?;
            }
            if before_enter {
                match case.last_write {
                    LastWrite::Refused => {
                        self.until("the letter's write was refused", || {
                            dispatch_hold.take_failed("block", "set_field") == 1
                        })?;
                        self.pump();
                    }
                    _ => self.until("the letter's write waits at the store", || {
                        dispatch_hold.parked() == 1
                    })?,
                }
            }
            if loro_held {
                let line = lines.last().expect("a line");
                self.until("the foreign row never came to the store", || {
                    stored(win.runtime, win.env, &line.id).is_some_and(|(text, _)| text == OUTSIDE)
                })?;
                self.pump();
                if case.held == Some(Held::Row) {
                    self.until("the window never held the foreign row", || {
                        rows_held() > held_before
                    })?;
                    let projector = win.env.loro_sync_handle().expect("Loro has a projector");
                    late_rows = Some(win.runtime.block_on(projector.hold_outbound()));
                }
                win.runtime
                    .block_on(dispatch_hold.release(1, Duration::from_secs(10)))
                    .map_err(|e| TestCaseError::fail(format!("release: {e:#}")))?;
                // Without a paint, so that the window takes the answer only
                // while the document or the rows are held. The store merges the
                // letter into the foreign row.
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                // With the rows held only the document has the letter.
                let has_letter = || -> Result<bool, TestCaseError> {
                    Ok(match case.held {
                        Some(Held::Row) => self.authority(&line.id)?.as_deref() != Some(OUTSIDE),
                        _ => stored(win.runtime, win.env, &line.id)
                            .is_some_and(|(text, _)| text != OUTSIDE),
                    })
                };
                while !has_letter()? {
                    prop_assert!(
                        std::time::Instant::now() < deadline,
                        "the held letter never came to the store: it holds {:?}, typed {:?}",
                        stored(win.runtime, win.env, &line.id),
                        line.text
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            lettered_line =
                lines.len() == before && (lettered_line || matches!(press.key, Key::Letter(_)));
            if held == Some(i) {
                self.until("the write of the letter waits at the store", || {
                    dispatch_hold.parked() == 1
                })?;
            }
            if between == Some(i) {
                eprintln!(
                    "[probe before outside] key {i} {:?}: store {:?}",
                    press.key,
                    stored(win.runtime, win.env, &lines.last().expect("a line").id)
                        .map(|(text, _)| text)
                );
                let line = lines.last().expect("a line");
                if held == Some(i) {
                    // The outside change is admitted behind the held letter, so
                    // it waits on the letter's claim until the release.
                    let mut params: holon_api::StorageEntity = std::collections::HashMap::new();
                    params.insert("id".into(), holon_api::Value::String(line.id.to_string()));
                    params.insert("field".into(), holon_api::Value::String("content".into()));
                    params.insert("value".into(), holon_api::Value::String(OUTSIDE.into()));
                    let outside = win.env.test_ctx().execute_op("block", "set_field", params);
                    let admission = win.env.engine().admission();
                    let waiting = admission.census().waiting;
                    let release = async {
                        let deadline = std::time::Instant::now() + Duration::from_secs(10);
                        while admission.census().waiting == waiting {
                            anyhow::ensure!(
                                std::time::Instant::now() < deadline,
                                "the outside change never waited behind the held letter"
                            );
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                        eprintln!(
                            "[held order] the outside change waits behind the held letter: \
                             waiting {waiting} -> {}, parked {}",
                            admission.census().waiting,
                            dispatch_hold.parked()
                        );
                        dispatch_hold.release(1, Duration::from_secs(10)).await
                    };
                    let (outside, release) = win
                        .runtime
                        .block_on(async { tokio::join!(outside, release) });
                    release.map_err(|e| TestCaseError::fail(format!("release: {e:#}")))?;
                    outside.map_err(|e| {
                        TestCaseError::fail(format!("outside change of {}: {e:#}", line.id))
                    })?;
                    self.counts
                        .hit("an outside change while a letter waits at the store");
                } else {
                    self.outside_change(line, "an outside change between letters");
                }
            }
            match (between, press.key) {
                (Some(after), Key::Letter(c)) if i > after => later.push(c),
                _ => {}
            }
            if !press.stored {
                self.answer_at(i + 1, case, &mut hold, &lines)?;
            }
            if case.held.is_some() && i == last {
                let Key::Letter(c) = press.key else {
                    panic!("the held case ends with a letter: {case:?}")
                };
                match late_rows.take() {
                    Some(rows) => self.read_while_rows_late(c, rows, &mut lines, &mut caret)?,
                    None => self.read_while_document_held(c, &mut lines, &mut caret)?,
                }
            }
            self.pump();
            let line = lines.last().expect("a line");
            if between.is_some() {
                eprintln!(
                    "[probe store] key {i} {:?}: store {:?}, editor {:?}",
                    press.key,
                    stored(win.runtime, win.env, &line.id).map(|(text, _)| text),
                    self.shown(&line.id)
                );
            }
            if press.stored {
                self.until("a key did not come to the store", || {
                    stored(win.runtime, win.env, &line.id)
                        .is_some_and(|(text, _)| text == line.text || text == kept(&line.text))
                })?;
                self.pump();
                self.counts.hit("the next key waits for the store");
            }
            // After the outside change the typed text is no longer the line.
            if between.is_none_or(|after| i < after) {
                self.check_editor(line, hold.is_none(), &format!("key {i}"))?;
            }
            if press.stored {
                self.answer_at(i + 1, case, &mut hold, &lines)?;
            }
        }

        if let Some(workers) = workers {
            self.close_before_the_store(case, lines.last().expect("a line"), workers)?;
        }
        if case.outside == Some(Outside::WhileTyping) {
            self.outside_change(
                lines.last().expect("a line"),
                "an outside change while typing",
            );
        }
        win.settle();
        match case.outside {
            Some(Outside::BetweenLetters(_) | Outside::HeldLetter(_)) => {
                self.letters_and_outside_stand(&later, lines.last_mut().expect("a line"))?
            }
            Some(outside) => self.outside_shown(outside, lines.last_mut().expect("a line"))?,
            None => {}
        }
        self.check_editor(lines.last().expect("a line"), true, "all is at rest")?;
        win.blur();
        for line in &lines {
            let shown = self.shown(&line.id);
            prop_assert!(
                shown == Some(kept(&line.text)) || shown.as_ref() == Some(&line.text),
                "the closed {} shows {:?}, typed was {:?}",
                line.id,
                shown,
                line.text
            );
        }
        lines_are_stored(win.runtime, win.env, &lines, "after the typing")
            .map_err(TestCaseError::fail)?;
        // With Loro the stored row has no write number, so an editor that is
        // typed into before the answer shows the keyword only when it opens
        // again.
        let line = lines.last().expect("a line");
        win.edit(line.id.id(), WIDTH);
        let wanted = match line.keyword {
            "" => line.text.clone(),
            keyword => format!("{keyword} {}", line.text),
        };
        prop_assert_eq!(
            self.shown(&line.id),
            Some(wanted),
            "the typed line that is opened again"
        );
        win.blur();
        let reads = usize::try_from(reads_asked() - reads_before).expect("a count of reads");
        let answers =
            usize::try_from(last_answers() - answers_before).expect("a count of last answers");
        let outside = usize::from(case.outside.is_some()) + usize::from(case.held.is_some());
        eprintln!(
            "[reads per last answer] {reads} reads, {answers} last answers, {outside} outside changes"
        );
        if reads > answers {
            self.too_many_reads.borrow_mut().push(format!(
                "{reads} reads for {answers} last answers: {case:?}"
            ));
        }
        self.typed.borrow_mut().extend(lines);
        Ok(())
    }

    /// The last key's write is in the Loro document and the document is held
    /// when the window takes its answer: the read it asks must not hold the
    /// window, so a key typed then is drawn at once.
    fn read_while_document_held(
        &self,
        last_letter: char,
        lines: &mut Vec<Line>,
        caret: &mut usize,
    ) -> Result<(), TestCaseError> {
        let win = self.win;
        let Some(store) = win.env.loro_doc_store() else {
            return Ok(());
        };
        let doc = win
            .runtime
            .block_on(async {
                store
                    .read()
                    .await
                    .get_doc(holon_loro::DocScope::Global)
                    .await
            })
            .map_err(|e| TestCaseError::fail(format!("the global Loro document: {e:#}")))?;
        let query = win
            .env
            .reactive_engine
            .get()
            .expect("reactive engine")
            .query_engine()
            .expect("a session with SQL");
        let line = lines.last().expect("a line").clone();
        let reads = reads_asked();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let read = win
                .runtime
                .block_on(query.block_editor_source_of_authority(&line.id))
                .map_err(|e| TestCaseError::fail(format!("read {}: {e:#}", line.id)))?;
            let row = stored(win.runtime, win.env, &line.id).map(|(text, _)| text);
            let document = read.and_then(|r| r.content);
            if document == row && row.as_ref().is_some_and(|t| t.contains(last_letter)) {
                break;
            }
            prop_assert!(
                std::time::Instant::now() < deadline,
                "the last key {:?} of {} never came to the document and the row: document {:?}, row {:?}",
                last_letter,
                line.id,
                document,
                row
            );
            self.pump();
        }
        if reads_asked() != reads {
            eprintln!("[held document] the read came before the hold: not counted");
            self.held_skipped.set(self.held_skipped.get() + 1);
            return Ok(());
        }
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (end_tx, end_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            doc.with_write(holon_loro::WriteOrigin::BlockOps, |_| {
                held_tx.send(()).expect("the test waits for the hold");
                // The hold ends at the release or after 5 s, so a window that
                // waits for the read comes back and the time shows it.
                let _timed_out = end_rx.recv_timeout(Duration::from_secs(5));
                Ok(())
            })
        });
        held_rx
            .recv()
            .map_err(|e| TestCaseError::fail(format!("the hold of the document: {e}")))?;
        let start = std::time::Instant::now();
        while reads_asked() == reads && start.elapsed() < Duration::from_secs(2) {
            self.pump();
        }
        let asked_before_key = reads_asked() - reads;
        eprintln!(
            "[held document] {asked_before_key} reads asked {:?} after the hold began",
            start.elapsed()
        );
        prop_assert_eq!(
            asked_before_key,
            1,
            "no read was asked within 2 s while the document was held"
        );
        self.press(Key::Letter('y'), lines, caret)?;
        self.pump();
        let took = start.elapsed();
        let asked = reads_asked() - reads;
        let shown = self.shown(&line.id);
        let _holder_gone = end_tx.send(());
        holder
            .join()
            .expect("the holder of the document")
            .map_err(|e| TestCaseError::fail(format!("the hold of the document: {e:#}")))?;
        eprintln!(
            "[held document] {asked} reads asked while held, the window took {took:?}, shows {shown:?}"
        );
        prop_assert_eq!(asked, 1, "reads asked while the document was held");
        prop_assert!(
            took < Duration::from_millis(1500),
            "the window waited {:?} while the Loro document was held",
            took
        );
        prop_assert!(
            shown.as_ref().is_some_and(|s| s.contains('y')),
            "the key typed while the document was held is not drawn: {:?}",
            shown
        );
        self.held_reads.set(self.held_reads.get() + 1);
        win.settle();
        let line = lines.last_mut().expect("a line");
        let (text, _) = stored(win.runtime, win.env, &line.id).expect("the line is stored");
        let open = self.shown_open(line);
        let once = [last_letter, 'y']
            .iter()
            .all(|c| text.matches(*c).count() == 1);
        eprintln!("[held document] at rest the store holds {text:?}, the editor shows {open:?}");
        prop_assert!(
            open.as_deref() == Some(text.as_str()) && once,
            "after the held document the store holds {:?}, the editor shows {:?}; \
             {:?} and 'y', typed after the foreign row, each stand in it once: {}",
            text,
            open,
            last_letter,
            once
        );
        line.text = text;
        *caret = line.text.len();
        Ok(())
    }

    /// The content of `id` in whoever accepts block writes.
    fn authority(&self, id: &EntityUri) -> Result<Option<String>, TestCaseError> {
        let win = self.win;
        let query = win
            .env
            .reactive_engine
            .get()
            .expect("reactive engine")
            .query_engine()
            .expect("a session with SQL");
        let read = win
            .runtime
            .block_on(query.block_editor_source_of_authority(id))
            .map_err(|e| TestCaseError::fail(format!("read {id}: {e:#}")))?;
        Ok(read.and_then(|r| r.content))
    }

    /// The last key's write is in the Loro document, but the rows of the line
    /// still hold the foreign row when the window takes its answer: at each
    /// paint the editor shows the typed text or the store's, and the read
    /// brings the store's before any row does.
    fn read_while_rows_late(
        &self,
        last_letter: char,
        rows: tokio::sync::OwnedMutexGuard<()>,
        lines: &mut [Line],
        caret: &mut usize,
    ) -> Result<(), TestCaseError> {
        let win = self.win;
        let line = lines.last().expect("a line").clone();
        let document = self
            .authority(&line.id)?
            .expect("the line is in the document");
        let row = stored(win.runtime, win.env, &line.id).map(|(text, _)| text);
        eprintln!(
            "[late row] the document holds {document:?}, the row {row:?}, typed {:?}",
            line.text
        );
        prop_assert!(
            document.contains(last_letter) && row.as_deref() == Some(OUTSIDE),
            "the row is not late: the document holds {:?}, the row {:?}",
            document,
            row
        );
        let reads = reads_asked();
        let start = std::time::Instant::now();
        let mut paint = 0;
        loop {
            self.pump();
            paint += 1;
            let shown = self.shown_open(&line);
            prop_assert!(
                shown.as_deref() == Some(line.text.as_str())
                    || shown.as_deref() == Some(document.as_str()),
                "paint {} while the rows are late: the editor shows {:?}, typed was {:?}, the \
                 document holds {:?}",
                paint,
                shown,
                line.text,
                document
            );
            if reads_asked() > reads && shown.as_deref() == Some(document.as_str()) {
                break;
            }
            prop_assert!(
                start.elapsed() < Duration::from_secs(5),
                "the read did not bring {:?} within 5 s while the rows are late: {} reads, the \
                 editor shows {:?}",
                document,
                reads_asked() - reads,
                shown
            );
        }
        prop_assert_eq!(
            reads_asked() - reads,
            1,
            "reads asked while the rows are late"
        );
        eprintln!("[late row] paint {paint}: the read brought the document's text");
        drop(rows);
        win.settle();
        let line = lines.last_mut().expect("a line");
        let (text, _) = stored(win.runtime, win.env, &line.id).expect("the line is stored");
        let open = self.shown_open(line);
        eprintln!("[late row] at rest the store holds {text:?}, the editor shows {open:?}");
        prop_assert!(
            open.as_deref() == Some(text.as_str())
                && text == document
                && text.matches(last_letter).count() == 1,
            "after the late rows the store holds {:?} (the document held {:?}), the editor shows \
             {:?}; {:?}, typed after the foreign row, stands in it once",
            text,
            document,
            open,
            last_letter
        );
        line.text = text;
        *caret = line.text.len();
        Ok(())
    }

    /// Close `line`, and open it again, while the store does not have its last
    /// key yet; its text is judged at each paint.
    fn close_before_the_store(
        &self,
        case: &Case,
        line: &Line,
        workers: HeldWorkers,
    ) -> Result<(), TestCaseError> {
        let engine = self.win.env.reactive_engine.get().expect("reactive engine");
        let focus = engine.ui_state().focused_block_mutable();
        focus.set(None);
        self.counts
            .hit("the line closes before the store has the key");
        for paint in 0..3 {
            self.pump();
            self.check_editor(line, true, &format!("paint {paint} after the close"))?;
        }
        if case.close == Close::BeforeTheStoreThenOpen {
            focus.set(Some(line.id.clone()));
            self.counts
                .hit("the line opens again before the store has the key");
            for paint in 0..3 {
                self.pump();
                self.check_editor(line, true, &format!("paint {paint} after the open"))?;
            }
        }
        drop(workers);
        Ok(())
    }

    fn outside_change(&self, line: &Line, situation: &'static str) {
        let win = self.win;
        set_block_field(win.runtime, win.env, line.id.id(), "content", OUTSIDE);
        self.counts.hit(situation);
    }

    /// The outside change and each letter typed after it stand in the store,
    /// or the letters are kept as unsaved text; the open and the closed editor
    /// show what the store holds.
    fn letters_and_outside_stand(&self, later: &str, line: &mut Line) -> Result<(), TestCaseError> {
        let win = self.win;
        let (text, _) = stored(win.runtime, win.env, &line.id).expect("the line is stored");
        let within = |part: &str, whole: &str| {
            let mut rest = whole.chars();
            part.chars().all(|c| rest.any(|w| w == c))
        };
        let kept = win
            .env
            .session_arc()
            .unconfirmed_typed_text()
            .into_iter()
            .any(|unsaved| unsaved.block == line.id.as_str() && within(later, &unsaved.value));
        let open = self.shown_open(line);
        let outside_stands = within(OUTSIDE, &text);
        let letters_stand = within(later.trim_end(), &text) || kept;
        let open_shows_it = open.as_deref() == Some(text.as_str());
        prop_assert!(
            outside_stands && letters_stand && open_shows_it,
            "letters {:?} typed after an outside change: the store holds {:?} (outside change \
             stands: {}; letters stand or are kept: {}), the open editor shows {:?} (ok: {})",
            later,
            text,
            outside_stands,
            letters_stand,
            open,
            open_shows_it
        );
        win.blur();
        let closed = self.shown(&line.id);
        prop_assert_eq!(
            closed.as_deref(),
            Some(text.as_str()),
            "the closed {}",
            line.id
        );
        line.text = text;
        Ok(())
    }

    /// The open line shows what the store holds, without the keyword of a task.
    fn shown_open(&self, line: &Line) -> Option<String> {
        let shown = self.shown(&line.id)?;
        let keyword = format!("{} ", line.keyword);
        Some(match shown.strip_prefix(keyword.as_str()) {
            Some(rest) if !line.keyword.is_empty() => rest.to_string(),
            _ => shown,
        })
    }

    /// At rest the open editor shows the outside change, the next letter
    /// stands in the text the person sees, and the closed editor shows what
    /// the store holds.
    fn outside_shown(&self, outside: Outside, line: &mut Line) -> Result<(), TestCaseError> {
        let win = self.win;
        if outside == Outside::AtRest {
            self.outside_change(line, "an outside change at rest");
            win.settle();
        }
        let (text, _) = stored(win.runtime, win.env, &line.id).expect("the line is stored");
        prop_assert!(
            outside == Outside::WhileTyping || text == OUTSIDE,
            "the store holds {:?} after an outside change at rest",
            text
        );
        let text = if outside == Outside::AtRest {
            let seen = self.shown_open(line);
            win.key("q");
            win.settle();
            let after = self.shown_open(line);
            let (now, _) = stored(win.runtime, win.env, &line.id).expect("the line is stored");
            let open_shows_it = seen.as_deref() == Some(OUTSIDE);
            let letter_where_seen = after.as_deref() == Some(now.as_str())
                && seen.as_deref().is_some_and(|seen| {
                    (0..=seen.len())
                        .filter(|at| seen.is_char_boundary(*at))
                        .any(|at| format!("{}q{}", &seen[..at], &seen[at..]) == now)
                });
            prop_assert!(
                open_shows_it && letter_where_seen,
                "after an outside change at rest the open editor shows {:?} (ok: {}); \
                 after the letter q it shows {:?}, the store holds {:?} (ok: {})",
                seen,
                open_shows_it,
                after,
                now,
                letter_where_seen
            );
            now
        } else {
            text
        };
        win.blur();
        let closed = self.shown(&line.id);
        prop_assert!(
            closed.as_deref() == Some(text.as_str()),
            "an outside change {:?}: the store holds {:?}, the closed editor shows {:?}",
            outside,
            text,
            closed
        );
        line.text = text;
        Ok(())
    }

    /// Open the hold if the answer comes after `keys` keys.
    fn answer_at(
        &self,
        keys: usize,
        case: &Case,
        hold: &mut Option<AnswerHold>,
        lines: &[Line],
    ) -> Result<(), TestCaseError> {
        if keys != case.answer {
            return Ok(());
        }
        if case.written_first && keys > 0 {
            self.until("the writes of the line never had their answers", || {
                writes_open() == 0
            })?;
        }
        hold.take().expect("one answer").open();
        self.pump();
        self.counts.hit(match keys {
            0 => "the answer before the first key",
            _ if keys == case.presses.len() => "the answer after the last key",
            _ => "the answer between two keys",
        });
        // After an outside change the typed text is no longer the line.
        let checked = if matches!(case.outside, Some(Outside::BetweenLetters(after) | Outside::HeldLetter(after)) if keys > after)
        {
            Ok(())
        } else {
            let line = lines.last().expect("a line");
            self.check_editor(line, true, &format!("the answer after {keys} keys"))
        };
        self.late_rows.borrow_mut().take();
        checked
    }

    /// Enter cuts the last line at the caret; the caret goes to the new line.
    fn enter(&self, lines: &mut Vec<Line>, caret: &mut usize) -> Result<(), TestCaseError> {
        self.win.key("enter");
        self.entered(lines, caret)
    }

    /// The line cut by an Enter pressed before.
    fn entered(&self, lines: &mut Vec<Line>, caret: &mut usize) -> Result<(), TestCaseError> {
        let old = lines.last().expect("a line");
        if kept(&old.text).is_empty() && self.win.env.loro_doc_store().is_none() {
            return self.entered_on_a_blank_line(lines, caret);
        }
        let old = lines.last_mut().expect("a line");
        let tail = old.text.split_off(*caret);
        let id = self.ready_editor(Some(&old.id))?;
        lines.push(Line {
            id,
            text: tail,
            keyword: "",
        });
        *caret = 0;
        Ok(())
    }

    /// The store cut the blanks of the line, so the split is at position 0: it
    /// keeps the line where the cursor is and opens one empty line above it.
    fn entered_on_a_blank_line(
        &self,
        lines: &mut Vec<Line>,
        caret: &mut usize,
    ) -> Result<(), TestCaseError> {
        let win = self.win;
        let old = lines.last().expect("a line").id.clone();
        let before = lines.len().checked_sub(2).map(|at| lines[at].id.clone());
        let known: Vec<EntityUri> = lines.iter().map(|l| l.id.clone()).collect();
        let above = |id: &EntityUri| -> Option<(EntityUri, String)> {
            let mut boxes: Vec<_> = win
                .elements()
                .into_iter()
                .filter(|e| e.widget_type == "editable_text" || e.widget_type == "rendered_text")
                .filter_map(|e| Some((e.y, e.entity_id?, e.displayed_text.unwrap_or_default())))
                .collect();
            boxes.sort_by(|a, b| a.0.total_cmp(&b.0));
            let at = boxes.iter().position(|(_, e, _)| e == id)?;
            let (_, e, text) = boxes.get(at.checked_sub(1)?)?.clone();
            Some((e, text))
        };
        let minted = || above(&old).filter(|(id, _)| !known.contains(id));
        self.until("no new line stands directly above the line", || {
            minted().is_some()
        })?;
        let (new, text) = minted().expect("it stands");
        let above_new = above(&new).map(|(id, _)| id);
        let focus = win.focused();
        let has_focus = painted(&win.elements(), &old, "editable_text").and_then(|e| e.focused);
        eprintln!(
            "[blank enter] {old}: above it {new} shows {text:?}, above that {above_new:?}, focus {focus:?}"
        );
        prop_assert_eq!(text, "", "the new line above {} is not empty", old);
        prop_assert_eq!(
            above_new,
            before,
            "more than one new line stands above {}",
            old
        );
        prop_assert!(
            focus.as_ref() == Some(&old) && has_focus == Some(true),
            "the cursor left {} after an Enter on a blank line: focus {:?}",
            old,
            focus
        );
        // The open editor keeps the typed blanks; the store cuts them.
        let typed = format!("{}z", lines.last().expect("a line").text);
        win.key("z");
        self.until(
            "the letter after the Enter is not in the lower line",
            || {
                stored(win.runtime, win.env, &old).is_some_and(|(text, _)| text == kept(&typed))
                    && stored(win.runtime, win.env, &new).is_some_and(|(text, _)| text.is_empty())
            },
        )?;
        let line = lines.last_mut().expect("a line");
        line.text = typed;
        *caret = line.text.len();
        self.check_editor(line, true, "the letter after an Enter on a blank line")?;
        // The blank and the caret stay after any read and a pause: the next
        // letter lands at the end of the typed text.
        let reads = reads_asked();
        win.settle();
        std::thread::sleep(Duration::from_millis(300));
        win.settle();
        self.check_editor(line, true, "a pause after an Enter on a blank line")?;
        let paused = reads_asked() - reads;
        let typed = format!("{}q", line.text);
        win.key("q");
        self.until(
            "the letter after the pause is not in the lower line",
            || stored(win.runtime, win.env, &old).is_some_and(|(text, _)| text == kept(&typed)),
        )?;
        win.settle();
        eprintln!(
            "[blank enter] {} reads in the pause, then the editor shows {:?}",
            paused,
            self.shown(&old)
        );
        line.text = typed;
        *caret = line.text.len();
        self.check_editor(line, true, "the letter after the pause")?;
        let at = lines.len() - 1;
        lines.insert(
            at,
            Line {
                id: new,
                text: String::new(),
                keyword: "",
            },
        );
        Ok(())
    }

    /// Enter after a letter whose write was refused (no split: the typed text
    /// stays) or still waits at the store (the split comes with its answer).
    fn enter_after_last_write(
        &self,
        last_write: LastWrite,
        lines: &mut Vec<Line>,
        caret: &mut usize,
    ) -> Result<(), TestCaseError> {
        let win = self.win;
        win.key("enter");
        if last_write == LastWrite::OpenThenLetter {
            return self.letter_after_enter(lines, caret);
        }
        self.pump();
        let line = lines.last().expect("a line");
        self.check_editor(line, true, "an Enter before its line is stored")?;
        prop_assert_eq!(
            win.focused(),
            Some(line.id.clone()),
            "the Enter split before the last write of its line was accepted"
        );
        match last_write {
            LastWrite::Refused => {
                self.counts.hit("an Enter after a refused write");
                Ok(())
            }
            LastWrite::Open => {
                win.runtime
                    .block_on(
                        win.env
                            .engine()
                            .dispatch_hold()
                            .release(1, Duration::from_secs(10)),
                    )
                    .map_err(|e| TestCaseError::fail(format!("release: {e:#}")))?;
                self.counts.hit("an Enter while the last write is open");
                self.entered(lines, caret)
            }
            LastWrite::OpenThenLetter | LastWrite::Answered => {
                unreachable!("{last_write:?} takes another way")
            }
        }
    }

    /// "n" follows an Enter at once while the write before the Enter waits at
    /// the store: after the release both lines stand and "n" is in one.
    fn letter_after_enter(
        &self,
        lines: &mut Vec<Line>,
        caret: &mut usize,
    ) -> Result<(), TestCaseError> {
        let win = self.win;
        win.key("n");
        win.runtime
            .block_on(
                win.env
                    .engine()
                    .dispatch_hold()
                    .release(1, Duration::from_secs(10)),
            )
            .map_err(|e| TestCaseError::fail(format!("release: {e:#}")))?;
        let old = lines.last().expect("a line").id.clone();
        let new = self.ready_editor(Some(&old))?;
        let texts = || [&old, &new].map(|id| stored(win.runtime, win.env, id).map(|(t, _)| t));
        self.until("the letter after the Enter never came to the store", || {
            texts().iter().flatten().any(|text| text.contains('n'))
        })?;
        win.settle();
        let [old_text, new_text] = texts();
        eprintln!("[enter then letter] old {old_text:?} new {new_text:?}");
        let old_text = old_text.expect("the old line is stored");
        let new_text = new_text
            .ok_or_else(|| TestCaseError::fail("the Enter made no new line in the store"))?;
        prop_assert_eq!(
            old_text.matches('n').count() + new_text.matches('n').count(),
            1,
            "\"n\" stands in exactly one line"
        );
        self.counts
            .hit("a letter after an Enter while the last write is open");
        lines.last_mut().expect("a line").text = old_text;
        *caret = new_text.len();
        lines.push(Line {
            id: new,
            text: new_text,
            keyword: "",
        });
        Ok(())
    }

    fn press(
        &self,
        key: Key,
        lines: &mut Vec<Line>,
        caret: &mut usize,
    ) -> Result<(), TestCaseError> {
        let line = lines.last_mut().expect("a line");
        match key {
            // At the start of a line these two join it with the line above or
            // open a line above it: no key goes into an editor that waits.
            Key::Enter | Key::Backspace if *caret == 0 => return Ok(()),
            // What a cut does with a keyword is the subject of
            // `editor_present_row_windowed_enter`.
            Key::Enter if !line.keyword.is_empty() && *caret < line.text.len() => return Ok(()),
            Key::Enter => {
                if !line.keyword.is_empty() {
                    self.counts.hit("an Enter at the end of a task line");
                }
                self.counts.hit("a second Enter");
                return self.enter(lines, caret);
            }
            Key::Letter(' ') => {
                self.win.key("space");
                line.text.insert(*caret, ' ');
                *caret += 1;
            }
            Key::Letter(c) => {
                self.win.key(&c.to_string());
                line.text.insert(*caret, c);
                *caret += 1;
            }
            Key::Paste => {
                self.win.app.borrow_mut().update(|cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(PASTED.into()))
                });
                self.win.key("secondary-v");
                line.text.insert_str(*caret, PASTED);
                *caret += PASTED.len();
                self.counts.hit("a paste");
            }
            Key::Backspace => {
                self.win.key("backspace");
                *caret -= 1;
                line.text.remove(*caret);
                self.counts.hit("a Backspace");
            }
        }
        Ok(())
    }
}

fn run(title: &'static str, loro: bool) {
    let Booted {
        mut app,
        runtime,
        mut env,
        rebind,
        window,
        bounds,
    } = boot(title, loro);
    let engine = env.reactive_engine.get().expect("reactive engine");
    assert!(
        !engine.cell_registry_wired(),
        "the session types as the app does, without a text cell"
    );
    runtime
        .block_on(graft_displayed_text_tree(&env))
        .expect("graft the main-panel tree");
    let part = if loro { "with Loro" } else { "without Loro" };
    let typed = {
        let win = Win {
            app: RefCell::new(&mut app),
            window,
            bounds: &bounds,
            runtime: &runtime,
            env: &env,
        };
        win.resize(WIDTH, HEIGHT);
        let walk = Walk {
            win: &win,
            counts: Counts::new(SITUATIONS),
            next_id: Cell::new(0),
            typed: RefCell::new(Vec::new()),
            held_reads: Cell::new(0),
            held_skipped: Cell::new(0),
            too_many_reads: RefCell::new(Vec::new()),
            late_rows: RefCell::new(None),
        };
        // A job may run the fixed cases alone first.
        let cases = std::env::var("LATE_ANSWER_CASES").map_or(CASES, |n| {
            n.parse()
                .expect("LATE_ANSWER_CASES is a number of drawn cases")
        });
        // A long draw runs in parts, the fixed cases in one of them.
        let fixed = match std::env::var("LATE_ANSWER_FIXED").as_deref() {
            Ok("0") => Vec::new(),
            _ => fixed_cases(),
        };
        let with_fixed = !fixed.is_empty();
        run_part(part, fixed, arb_case(), cases, &walk.counts, |c| {
            walk.check(c)
        });
        eprintln!(
            "[held document] {part}: {} reads while the document was held, {} cases not counted",
            walk.held_reads.get(),
            walk.held_skipped.get()
        );
        assert!(
            !loro || !with_fixed || walk.held_reads.get() > 0,
            "vacuity: no read was asked while the Loro document was held"
        );
        let too_many = walk.too_many_reads.into_inner();
        assert!(
            too_many.is_empty(),
            "more reads than last answers: {too_many:#?}"
        );
        walk.typed.into_inner()
    };
    assert!(!typed.is_empty(), "vacuity: no line was typed");

    drop(rebind);
    app.update(|cx| cx.shutdown());
    app.run_until_parked();
    std::mem::forget(app);
    runtime.block_on(async {
        env.stop_app().await.expect("the app closes");
        env.start_app(true).await.expect("the app starts again");
    });
    let after = lines_are_stored(&runtime, &env, &typed, "after the next start");
    std::mem::forget(env);
    after.unwrap_or_else(|e| panic!("{part}: {e}"));
    eprintln!("[restart] {part}: {} lines are as typed", typed.len());
}

#[test]
fn letters_typed_around_a_late_answer_stay_with_loro() {
    run("Holon-Late-Answer-Loro", true);
}

#[test]
fn letters_typed_around_a_late_answer_stay_without_loro() {
    run("Holon-Late-Answer-Sql", false);
}
