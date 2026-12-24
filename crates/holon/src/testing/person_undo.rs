//! One undo takes back exactly the last step of the person, and never a change
//! that another writer made after it. The shared property: generator, model and
//! run over one block of a [`BackendEngine`]; each block store runs it with its
//! own engine and its own read of the block.
//!
//! The model is the block's two fields plus the list of the person's steps,
//! each with the value before and after it. A step whose value was changed by
//! another writer since is dropped with `StaleDropped`; the block stays as the
//! other writer left it.

use std::collections::HashMap;
use std::time::Duration;

use holon_api::EntityName;
use holon_api::OpOrigin;
use holon_api::UndoOutcome;
use holon_api::Value;
use holon_core::storage::types::StorageEntity;
use proptest::prelude::*;

use crate::api::backend_engine::BackendEngine;
use crate::storage::BLOCK_WRITE_TABLE;

/// The block that every step edits. The caller creates it with [`FIRST_TEXT`].
pub const BLOCK: &str = "block:b";
pub const FIRST_TEXT: &str = TEXTS[0];
const TEXTS: [&str; 3] = ["milk run", "phone the bank", "water"];
const KEYWORDS: [&str; 4] = ["TODO", "DOING", "DONE", "CLOSED"];

/// `UndoStack::push` joins a letter to the open word even when another writer
/// replaced the text in between, so one undo also takes back that writer's
/// text. `true` as soon as the stack compares the text; `false` leaves the
/// fixed case out and gives the model the same fault.
const OTHER_TEXT_CLOSES_THE_WORD: bool = false;

#[derive(Clone, Debug)]
pub enum Step {
    /// The person clicks the state toggle once.
    Click,
    /// The person picks a keyword, possibly the one the block already has.
    Pick(&'static str),
    /// The person types one character at the end of the text.
    Type(char),
    /// The person replaces the whole text.
    Paste(&'static str),
    /// An agent's dense edit writes a title, a state, or both.
    AgentEdit {
        title: Option<&'static str>,
        state: Option<&'static str>,
    },
    Undo,
    Redo,
}

fn step() -> impl Strategy<Value = Step> {
    let text = || proptest::sample::select(&TEXTS[..]);
    let keyword = || proptest::sample::select(&KEYWORDS[..]);
    prop_oneof![
        3 => Just(Step::Click),
        3 => keyword().prop_map(Step::Pick),
        4 => proptest::sample::select(&['a', 'b', '.'][..]).prop_map(Step::Type),
        1 => text().prop_map(Step::Paste),
        3 => (proptest::option::of(text()), proptest::option::of(keyword()))
            .prop_map(|(title, state)| Step::AgentEdit { title, state }),
        5 => Just(Step::Undo),
        2 => Just(Step::Redo),
    ]
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Field {
    Content,
    State,
}

impl Field {
    fn name(self) -> &'static str {
        match self {
            Field::Content => "content",
            Field::State => "task_state",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Doc {
    pub content: Option<String>,
    pub state: Option<String>,
}

impl Doc {
    fn at(&mut self, field: Field) -> &mut Option<String> {
        match field {
            Field::Content => &mut self.content,
            Field::State => &mut self.state,
        }
    }
}

#[derive(Clone, Debug)]
struct Own {
    field: Field,
    before: Option<String>,
    after: Option<String>,
}

struct Model {
    doc: Doc,
    undo: Vec<Own>,
    redo: Vec<Own>,
    /// The top step is a word the person still types.
    word_open: bool,
}

impl Model {
    fn person_writes(&mut self, field: Field, after: Option<String>, typed: Option<char>) {
        let before = std::mem::replace(self.doc.at(field), after.clone());
        if before == after {
            return;
        }
        self.redo.clear();
        let letter = typed.is_some_and(char::is_alphanumeric);
        match self.undo.last_mut() {
            Some(word)
                if self.word_open
                    && typed.is_some()
                    && (word.after == before || !OTHER_TEXT_CLOSES_THE_WORD) =>
            {
                word.after = after;
            }
            _ => self.undo.push(Own {
                field,
                before,
                after,
            }),
        }
        self.word_open = letter;
    }

    fn undo(&mut self) -> Outcome {
        self.word_open = false;
        let Some(own) = self.undo.pop() else {
            return Outcome::Empty;
        };
        if *self.doc.at(own.field) != own.after {
            return Outcome::Refused;
        }
        *self.doc.at(own.field) = own.before.clone();
        self.redo.push(own);
        Outcome::Applied
    }

    fn redo(&mut self) -> Outcome {
        let Some(own) = self.redo.pop() else {
            return Outcome::Empty;
        };
        if *self.doc.at(own.field) != own.before {
            return Outcome::Refused;
        }
        self.word_open = false;
        *self.doc.at(own.field) = own.after.clone();
        self.undo.push(own);
        Outcome::Applied
    }
}

#[derive(Debug, PartialEq)]
enum Outcome {
    Applied,
    Empty,
    Refused,
    NoChange,
}

impl From<UndoOutcome> for Outcome {
    fn from(outcome: UndoOutcome) -> Self {
        match outcome {
            UndoOutcome::Applied => Outcome::Applied,
            UndoOutcome::Empty => Outcome::Empty,
            UndoOutcome::StaleDropped { .. } => Outcome::Refused,
            UndoOutcome::NoChange => Outcome::NoChange,
        }
    }
}

/// The ring of a document that declares no keywords of its own.
fn next_keyword(state: Option<&str>) -> &'static str {
    match state {
        None | Some("") | Some("CLOSED") => "TODO",
        Some("TODO") => "DOING",
        Some("DOING") => "DONE",
        Some("DONE") => "",
        Some(other) => unreachable!("{other} is not drawn"),
    }
}

async fn write(engine: &BackendEngine, op: &str, extra: &[(&str, &str)], origin: OpOrigin) {
    let mut params: StorageEntity = HashMap::new();
    params.insert("id".into(), Value::String(BLOCK.into()));
    for (key, value) in extra {
        params.insert((*key).into(), Value::String((*value).into()));
    }
    engine
        .execute_operation(&EntityName::new("block"), op, params, origin)
        .await
        .unwrap_or_else(|e| panic!("{op} {extra:?}: {e:#}"));
}

async fn set(engine: &BackendEngine, field: Field, value: &str, origin: OpOrigin) {
    let params = [("field", field.name()), ("value", value)];
    write(engine, "set_field", &params, origin).await;
}

/// The block as its SQL row holds it, `None` before the row exists.
pub async fn projected(engine: &BackendEngine) -> Option<Doc> {
    let sql = format!(
        "SELECT content, json_extract(properties, '$.task_state') AS state \
         FROM {BLOCK_WRITE_TABLE} WHERE id = '{BLOCK}'"
    );
    let rows = engine
        .db_handle()
        .query(&sql, HashMap::new())
        .await
        .expect("read the block");
    let row = rows.first()?;
    let text = |key: &str| row.get(key).and_then(Value::as_string_owned);
    Some(Doc {
        content: text("content"),
        state: text("state"),
    })
}

/// A person clicks the state they see, and the screen shows the SQL row.
async fn until_the_person_sees(engine: &BackendEngine, doc: &Doc) {
    let seen = async {
        while projected(engine).await.as_ref() != Some(doc) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), seen)
        .await
        .unwrap_or_else(|_| panic!("the row never showed {doc:?}"));
}

/// Runs `steps` on [`BLOCK`]; `read` gives the block as its store holds it.
pub async fn undo_takes_back_own_steps(
    engine: &BackendEngine,
    read: impl AsyncFn() -> Doc,
    steps: &[Step],
) -> Result<(), TestCaseError> {
    let mut model = Model {
        doc: read().await,
        undo: Vec::new(),
        redo: Vec::new(),
        word_open: false,
    };
    for (k, step) in steps.iter().enumerate() {
        let before = model.doc.clone();
        let outcomes = match step {
            Step::Click => {
                until_the_person_sees(engine, &model.doc).await;
                let next = next_keyword(model.doc.state.as_deref());
                write(engine, "cycle_task_state", &[], OpOrigin::User).await;
                model.person_writes(Field::State, Some(next.into()), None);
                None
            }
            Step::Pick(keyword) => {
                set(engine, Field::State, keyword, OpOrigin::User).await;
                model.person_writes(Field::State, Some((*keyword).into()), None);
                None
            }
            Step::Type(c) => {
                let text = format!("{}{c}", model.doc.content.as_deref().expect("text"));
                set(engine, Field::Content, &text, OpOrigin::User).await;
                model.person_writes(Field::Content, Some(text), Some(*c));
                None
            }
            Step::Paste(text) => {
                set(engine, Field::Content, text, OpOrigin::User).await;
                model.person_writes(Field::Content, Some((*text).into()), None);
                None
            }
            Step::AgentEdit { title, state } => {
                for (field, value) in [(Field::Content, title), (Field::State, state)] {
                    if let Some(value) = value {
                        let agent = OpOrigin::Agent {
                            session_id: "s".into(),
                            tool_call_id: "t".into(),
                        };
                        set(engine, field, value, agent).await;
                        *model.doc.at(field) = Some((*value).into());
                    }
                }
                None
            }
            Step::Undo => Some((engine.undo().await.expect("undo"), model.undo())),
            Step::Redo => Some((engine.redo().await.expect("redo"), model.redo())),
        };
        prop_assert_eq!(
            read().await,
            model.doc.clone(),
            "block after step {} {:?} from {:?}",
            k,
            step,
            before
        );
        if let Some((actual, expected)) = outcomes {
            prop_assert_eq!(
                Outcome::from(actual),
                expected,
                "answer of step {} {:?} from {:?}",
                k,
                step,
                before
            );
        }
    }
    Ok(())
}

pub fn steps() -> impl Strategy<Value = Vec<Step>> {
    proptest::collection::vec(step(), 1..14)
}

/// The cases that every store runs before the drawn ones.
pub fn examples() -> Vec<(&'static str, Vec<Step>)> {
    let agent_state = |state| Step::AgentEdit {
        title: None,
        state: Some(state),
    };
    let mut examples = vec![
        (
            "an agent closes the task after the click",
            vec![Step::Click, agent_state("CLOSED"), Step::Undo],
        ),
        (
            "an agent closes the task after the undo",
            vec![Step::Click, Step::Undo, agent_state("CLOSED"), Step::Redo],
        ),
        (
            "a pick of the present keyword is no step",
            vec![Step::Click, Step::Pick("TODO"), Step::Undo],
        ),
        (
            "three clicks after an agent's edit are three steps",
            vec![
                agent_state("CLOSED"),
                Step::Click,
                Step::Click,
                Step::Click,
                Step::Undo,
                Step::Undo,
                Step::Undo,
                Step::Undo,
            ],
        ),
    ];
    if OTHER_TEXT_CLOSES_THE_WORD {
        examples.push((
            "an agent replaces the text inside a typed word",
            vec![
                Step::Type('a'),
                Step::AgentEdit {
                    title: Some("water"),
                    state: None,
                },
                Step::Type('b'),
                Step::Undo,
            ],
        ));
    }
    examples
}
