//! One undo takes back exactly the last step of the person, and never a change
//! that another writer made after it. The shared property: generator, model and
//! run over one block of a [`BackendEngine`]; each block store runs it with its
//! own engine and its own read of the block.
//!
//! The model is the block's parent, text, state and one property plus the list
//! of the person's steps, each with the value before and after it. A step whose
//! value was changed by another writer since is dropped with `StaleDropped`;
//! the block stays as the other writer left it.
//!
//! The history has one row for each write that changes a column, and none for a
//! property or for an undo.

use std::collections::HashMap;

use holon_api::EntityName;
use holon_api::OpOrigin;
use holon_api::UndoOutcome;
use holon_api::Value;
use holon_core::storage::types::StorageEntity;
use proptest::prelude::*;

use crate::api::backend_engine::BackendEngine;
use crate::storage::BLOCK_WRITE_TABLE;

/// The block that every step edits.
pub const BLOCK: &str = "block:b";
const PARENTS: [&str; 2] = ["block:p1", "block:p2"];
const TEXTS: [&str; 3] = ["milk run", "phone the bank", "water"];
const KINDS: [Option<&str>; 3] = [None, Some("person"), Some("recipe")];
const KEYWORDS: [&str; 4] = ["TODO", "DOING", "DONE", "CLOSED"];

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
    /// The person gives the property a value of any kind, or removes it.
    Note(Value),
    /// The person moves the block, possibly to the parent it already has.
    Move(&'static str),
    /// The person folds the line, or unfolds it, possibly as it already is.
    Fold(bool),
    /// The person makes the line a widget without text, or a line again.
    Widget(bool),
    /// The person gives the line a type, or takes the type away.
    Kind(Option<&'static str>),
    /// An agent's edit writes a parent, a title, a state, the property, the
    /// fold, or several of them.
    AgentEdit {
        parent: Option<&'static str>,
        title: Option<&'static str>,
        state: Option<&'static str>,
        note: Option<Value>,
        fold: Option<bool>,
    },
    Undo,
    Redo,
}

fn note() -> impl Strategy<Value = Value> {
    prop_oneof![
        3 => proptest::sample::select(notes()),
        1 => any::<i64>().prop_map(Value::Integer),
        1 => (proptest::num::f64::NORMAL | proptest::num::f64::ZERO).prop_map(Value::Float),
        1 => "\\PC{0,8}".prop_map(Value::String),
    ]
}

/// One value of each kind that a property holds, and `REMOVED` for no property.
fn notes() -> Vec<Value> {
    vec![
        Value::REMOVED,
        Value::Null,
        Value::Boolean(true),
        Value::Boolean(false),
        Value::Integer(3),
        Value::Float(2.0),
        Value::Float(2.5),
        Value::String(String::new()),
        Value::String("3".into()),
        Value::String("it's \"so\"\nand so".into()),
        Value::DateTime("2026-12-24T08:00:00+01:00".into()),
        Value::Json(r#"{ "b": 1, "a": [2.0, null] }"#.into()),
        Value::Array(vec![Value::Integer(1), Value::Float(4.0), Value::Null]),
        Value::Object(HashMap::from([
            ("a".into(), Value::Boolean(true)),
            ("b".into(), Value::Array(vec![Value::String("x".into())])),
        ])),
    ]
}

/// The value without the difference in spelling that a store may drop: a JSON
/// document has no blanks between its parts.
fn shown(value: Value) -> Value {
    match value {
        Value::Json(text) => Value::Array(vec![
            Value::String("a JSON document".into()),
            shown(Value::from_json_value(
                serde_json::from_str(&text).expect("a JSON document"),
            )),
        ]),
        Value::Array(items) => Value::Array(items.into_iter().map(shown).collect()),
        Value::Object(map) => Value::Object(map.into_iter().map(|(k, v)| (k, shown(v))).collect()),
        other => other,
    }
}

fn step() -> impl Strategy<Value = Step> {
    let text = || proptest::sample::select(&TEXTS[..]);
    let keyword = || proptest::sample::select(&KEYWORDS[..]);
    let parent = || proptest::sample::select(&PARENTS[..]);
    prop_oneof![
        3 => Just(Step::Click),
        3 => keyword().prop_map(Step::Pick),
        4 => proptest::sample::select(&['a', 'b', '.'][..]).prop_map(Step::Type),
        1 => text().prop_map(Step::Paste),
        4 => note().prop_map(Step::Note),
        3 => parent().prop_map(Step::Move),
        4 => any::<bool>().prop_map(Step::Fold),
        2 => any::<bool>().prop_map(Step::Widget),
        2 => proptest::sample::select(&KINDS[..]).prop_map(Step::Kind),
        3 => (
            proptest::option::of(parent()),
            proptest::option::of(text()),
            proptest::option::of(keyword()),
            proptest::option::of(note()),
            proptest::option::of(any::<bool>()),
        )
            .prop_map(|(parent, title, state, note, fold)| Step::AgentEdit {
                parent,
                title,
                state,
                note,
                fold,
            }),
        5 => Just(Step::Undo),
        2 => Just(Step::Redo),
    ]
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Field {
    Parent,
    Content,
    State,
    Note,
    Collapsed,
    WidgetOnly,
    BlockType,
}

impl Field {
    fn name(self) -> &'static str {
        match self {
            Field::Parent => "parent_id",
            Field::Content => "content",
            Field::State => "task_state",
            Field::Note => "Probe",
            Field::Collapsed => "collapsed",
            Field::WidgetOnly => "widget_only",
            Field::BlockType => "block_type",
        }
    }
}

/// `Value::REMOVED` stands for a property that the block does not have.
#[derive(Clone, Debug, PartialEq)]
pub struct Doc {
    parent: Value,
    content: Value,
    state: Value,
    note: Value,
    collapsed: Value,
    widget_only: Value,
    block_type: Value,
}

impl Doc {
    pub fn new(
        parent: String,
        content: String,
        collapsed: bool,
        widget_only: bool,
        block_type: Option<String>,
        properties: &HashMap<String, Value>,
    ) -> Self {
        let property = |field: Field| {
            let value = properties.get(field.name()).cloned();
            shown(value.unwrap_or(Value::REMOVED))
        };
        Self {
            parent: Value::String(parent),
            content: Value::String(content),
            state: property(Field::State),
            note: property(Field::Note),
            collapsed: Value::Boolean(collapsed),
            widget_only: Value::Boolean(widget_only),
            block_type: block_type.map_or(Value::Null, Value::String),
        }
    }

    fn at(&mut self, field: Field) -> &mut Value {
        match field {
            Field::Parent => &mut self.parent,
            Field::Content => &mut self.content,
            Field::State => &mut self.state,
            Field::Note => &mut self.note,
            Field::Collapsed => &mut self.collapsed,
            Field::WidgetOnly => &mut self.widget_only,
            Field::BlockType => &mut self.block_type,
        }
    }
}

#[derive(Clone, Debug)]
struct Own {
    field: Field,
    before: Value,
    after: Value,
}

struct Model {
    doc: Doc,
    undo: Vec<Own>,
    redo: Vec<Own>,
    /// Field, old and new value of each write that changed a column.
    history: Vec<[String; 3]>,
    /// The top step is a word the person still types.
    word_open: bool,
}

impl Model {
    /// Writes the field and gives the value before it.
    fn write(&mut self, field: Field, after: Value) -> Value {
        let before = std::mem::replace(self.doc.at(field), after.clone());
        if before != after && !matches!(field, Field::State | Field::Note) {
            let text = |value: &Value| match value {
                Value::Boolean(flag) => flag.to_string(),
                Value::Null => "null".into(),
                value => value.as_string_owned().expect("a column of text"),
            };
            self.history
                .push([field.name().into(), text(&before), text(&after)]);
        }
        before
    }

    fn person_writes(&mut self, field: Field, after: Value, typed: Option<char>) {
        let after = shown(after);
        let before = self.write(field, after.clone());
        if before == after {
            return;
        }
        self.redo.clear();
        let letter = typed.is_some_and(char::is_alphanumeric);
        match self.undo.last_mut() {
            Some(word) if self.word_open && typed.is_some() && word.after == before => {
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

async fn write(engine: &BackendEngine, op: &str, extra: &[(&str, Value)], origin: OpOrigin) {
    write_to(engine, BLOCK, op, extra, origin).await;
}

async fn write_to(
    engine: &BackendEngine,
    id: &str,
    op: &str,
    extra: &[(&str, Value)],
    origin: OpOrigin,
) {
    let mut params: StorageEntity = HashMap::new();
    params.insert("id".into(), Value::String(id.into()));
    for (key, value) in extra {
        params.insert((*key).into(), value.clone());
    }
    engine
        .execute_operation(&EntityName::new("block"), op, params, origin)
        .await
        .unwrap_or_else(|e| panic!("{op} {extra:?}: {e:#}"));
}

/// Creates [`BLOCK`] and the parents it moves between below `root`.
pub async fn create_blocks(engine: &BackendEngine, root: &str) {
    for (id, parent, text) in [
        (PARENTS[0], root, "one"),
        (PARENTS[1], root, "two"),
        (BLOCK, PARENTS[0], TEXTS[0]),
    ] {
        let params = [("parent_id", parent.into()), ("content", text.into())];
        write_to(engine, id, "create", &params, OpOrigin::Sync).await;
    }
}

async fn set(engine: &BackendEngine, field: Field, value: Value, origin: OpOrigin) {
    if field == Field::Parent {
        return write(engine, "move_block", &[(field.name(), value)], origin).await;
    }
    let params = [("field", field.name().into()), ("value", value)];
    write(engine, "set_field", &params, origin).await;
}

/// The block as its SQL row holds it, `None` before the row exists.
pub async fn projected(engine: &BackendEngine) -> Option<Doc> {
    let sql = format!(
        "SELECT parent_id, content, collapsed, widget_only, block_type, properties, property_kinds FROM {BLOCK_WRITE_TABLE} \
         WHERE id = '{BLOCK}'"
    );
    let rows = engine
        .db_handle()
        .query(&sql, HashMap::new())
        .await
        .expect("read the block");
    let row = rows.first()?;
    let text = |column: &str| row.get(column).and_then(Value::as_string_owned);
    let flag = |column: &str| match row.get(column) {
        Some(Value::Integer(flag @ (0 | 1))) => *flag == 1,
        other => panic!("{column} is no flag: {other:?}"),
    };
    let Some(Value::Object(properties)) = row.get("properties") else {
        panic!("the row's properties are no object: {row:?}");
    };
    Some(Doc::new(
        text("parent_id").expect("a parent"),
        text("content").expect("text"),
        flag("collapsed"),
        flag("widget_only"),
        text("block_type"),
        properties,
    ))
}

/// Field, old and new value of each history row of [`BLOCK`], without its
/// creation and its order between its siblings.
async fn history(engine: &BackendEngine) -> Vec<[String; 3]> {
    let sql = format!(
        "SELECT field, old_value, new_value FROM block_history WHERE block_id = '{BLOCK}' \
         AND field NOT IN ('id', 'sort_key', 'after_block_id') ORDER BY seq"
    );
    let rows = engine.db_handle().query(&sql, HashMap::new()).await;
    rows.expect("read the history")
        .iter()
        .map(|row| {
            ["field", "old_value", "new_value"].map(|column| {
                let value = row.get(column).and_then(Value::as_string_owned);
                value.unwrap_or_else(|| panic!("{column} is no text: {row:?}"))
            })
        })
        .collect()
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
        history: Vec::new(),
        word_open: false,
    };
    for (k, step) in steps.iter().enumerate() {
        let before = model.doc.clone();
        let outcomes = match step {
            Step::Click => {
                let next = next_keyword(model.doc.state.as_string());
                write(engine, "cycle_task_state", &[], OpOrigin::User).await;
                model.person_writes(Field::State, next.into(), None);
                None
            }
            Step::Pick(keyword) => {
                set(engine, Field::State, (*keyword).into(), OpOrigin::User).await;
                model.person_writes(Field::State, (*keyword).into(), None);
                None
            }
            Step::Type(c) => {
                let text = format!("{}{c}", model.doc.content.as_string().expect("text"));
                set(engine, Field::Content, text.clone().into(), OpOrigin::User).await;
                model.person_writes(Field::Content, text.into(), Some(*c));
                None
            }
            Step::Paste(text) => {
                set(engine, Field::Content, (*text).into(), OpOrigin::User).await;
                model.person_writes(Field::Content, (*text).into(), None);
                None
            }
            Step::Note(value) => {
                set(engine, Field::Note, value.clone(), OpOrigin::User).await;
                model.person_writes(Field::Note, value.clone(), None);
                None
            }
            Step::Move(parent) => {
                set(engine, Field::Parent, (*parent).into(), OpOrigin::User).await;
                model.person_writes(Field::Parent, (*parent).into(), None);
                None
            }
            Step::Fold(fold) => {
                set(engine, Field::Collapsed, (*fold).into(), OpOrigin::User).await;
                model.person_writes(Field::Collapsed, (*fold).into(), None);
                None
            }
            Step::Widget(only) => {
                set(engine, Field::WidgetOnly, (*only).into(), OpOrigin::User).await;
                model.person_writes(Field::WidgetOnly, (*only).into(), None);
                None
            }
            Step::Kind(kind) => {
                let kind = kind.map_or(Value::Null, Value::from);
                set(engine, Field::BlockType, kind.clone(), OpOrigin::User).await;
                model.person_writes(Field::BlockType, kind, None);
                None
            }
            Step::AgentEdit {
                parent,
                title,
                state,
                note,
                fold,
            } => {
                for (field, value) in [
                    (Field::Parent, parent.map(Value::from)),
                    (Field::Content, title.map(Value::from)),
                    (Field::State, state.map(Value::from)),
                    (Field::Note, note.clone()),
                    (Field::Collapsed, fold.map(Value::from)),
                ] {
                    if let Some(value) = value {
                        let agent = OpOrigin::Agent {
                            session_id: "s".into(),
                            tool_call_id: "t".into(),
                        };
                        set(engine, field, value.clone(), agent).await;
                        model.write(field, shown(value));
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
    prop_assert_eq!(history(engine).await, model.history, "history");
    Ok(())
}

pub fn steps() -> impl Strategy<Value = Vec<Step>> {
    proptest::collection::vec(step(), 1..14)
}

/// The cases that every store runs before the drawn ones.
pub fn examples() -> Vec<(String, Vec<Step>)> {
    let agent_state = |state| Step::AgentEdit {
        parent: None,
        title: None,
        state: Some(state),
        note: None,
        fold: None,
    };
    let mut examples = vec![
        (
            "an agent closes the task after the click".into(),
            vec![Step::Click, agent_state("CLOSED"), Step::Undo],
        ),
        (
            "an agent closes the task after the undo".into(),
            vec![Step::Click, Step::Undo, agent_state("CLOSED"), Step::Redo],
        ),
        (
            "a pick of the present keyword is no step".into(),
            vec![Step::Click, Step::Pick("TODO"), Step::Undo],
        ),
        (
            "a write of the present text or parent leaves no history row".into(),
            vec![Step::Paste(TEXTS[0]), Step::Move(PARENTS[0])],
        ),
        (
            "three clicks after an agent's edit are three steps".into(),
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
    examples.push((
        "a move is undone at once".into(),
        (0..5)
            .flat_map(|_| [Step::Move(PARENTS[1]), Step::Undo, Step::Redo, Step::Undo])
            .collect(),
    ));
    let there_and_back = || {
        std::iter::repeat_n(Step::Undo, 4)
            .chain(std::iter::repeat_n(Step::Redo, 4))
            .chain(std::iter::repeat_n(Step::Undo, 4))
    };
    for [on, off] in [
        [Step::Fold(true), Step::Fold(false)],
        [Step::Widget(true), Step::Widget(false)],
        [Step::Kind(KINDS[1]), Step::Kind(None)],
    ] {
        examples.push((
            format!("{on:?}, {off:?} and again after a letter, there and back"),
            [Step::Type('a'), on.clone(), off, on]
                .into_iter()
                .chain(there_and_back())
                .collect(),
        ));
    }
    let agent_fold = |fold| Step::AgentEdit {
        parent: None,
        title: None,
        state: None,
        note: None,
        fold: Some(fold),
    };
    examples.push((
        "an agent unfolds the line that the person folded".into(),
        vec![
            Step::Type('a'),
            Step::Fold(true),
            agent_fold(false),
            Step::Undo,
            Step::Undo,
        ],
    ));
    examples.push((
        "2.0 over 2 is a step".into(),
        vec![
            Step::Note(Value::Integer(2)),
            Step::Note(Value::Float(2.0)),
            Step::Undo,
            Step::Redo,
            Step::Undo,
            Step::Undo,
        ],
    ));
    for value in notes() {
        for writes in [
            ["first".into(), value.clone()],
            [value.clone(), "last".into()],
        ] {
            let name = format!("the property gets {writes:?}");
            let there_and_back = [Step::Undo, Step::Redo, Step::Undo, Step::Undo];
            let steps = writes.map(Step::Note).into_iter().chain(there_and_back);
            examples.push((name, steps.collect()));
        }
    }
    examples.push((
        "an agent replaces the text inside a typed word".into(),
        vec![
            Step::Type('a'),
            Step::AgentEdit {
                parent: None,
                title: Some("water"),
                state: None,
                note: None,
                fold: None,
            },
            Step::Type('b'),
            Step::Undo,
        ],
    ));
    examples
}
