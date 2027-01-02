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
//!
//! Beside the block stand a page and a page below it. A whole tag list that
//! leaves `Page` out is refused on a page and changes nothing; `remove_tag`
//! makes the lower page a line. A step on tags is undone whatever another
//! writer did to them since.

use std::collections::BTreeSet;
use std::collections::HashMap;

use holon_api::EntityName;
use holon_api::OpOrigin;
use holon_api::PAGE_TAG;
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
/// The empty keyword is how the state toggle, the text and an agent clear it.
const KEYWORDS: [&str; 5] = ["TODO", "DOING", "DONE", "CLOSED", ""];
/// Id, parent and title of the page below nothing and of the page below it.
pub const PAGES: [[&str; 3]; 2] = [
    ["block:top", "sentinel:no_parent", "Garden"],
    ["block:sub", "block:top", "Herbs"],
];
const TOP: usize = 0;
const SUB: usize = 1;
const LISTS: [&[&str]; 4] = [&[], &["work"], &[PAGE_TAG], &[PAGE_TAG, "work"]];

/// A write of the tags of one of the [`PAGES`].
#[derive(Clone, Debug)]
pub enum TagWrite {
    /// `set_field` of the whole list; `None` writes null.
    List(Option<&'static [&'static str]>),
    /// `create` with the id of the block that is there; `None` names no tags.
    Create(Option<&'static [&'static str]>),
    /// `update` with a new title and this list.
    Update(&'static [&'static str]),
    /// `add_tag` or `remove_tag` of `Page`.
    Mark(bool),
}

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
    /// The person or an agent writes the tags of the page with this place in
    /// [`PAGES`].
    Tags {
        page: usize,
        write: TagWrite,
        person: bool,
    },
    Undo,
    Redo,
}

fn tags() -> impl Strategy<Value = Step> {
    let list = || proptest::sample::select(&LISTS[..]);
    let page = 0..PAGES.len();
    prop_oneof![
        3 => (page.clone(), proptest::option::weighted(0.9, list()), any::<bool>())
            .prop_map(|(page, list, person)| (page, TagWrite::List(list), person)),
        3 => (page.clone(), any::<bool>(), any::<bool>())
            .prop_map(|(page, on, person)| (page, TagWrite::Mark(on), person)),
        3 => (page, proptest::option::weighted(0.7, list()))
            .prop_map(|(page, list)| (page, TagWrite::Create(list), false)),
        // The Loro store takes no `update` of tags, so only refused ones are drawn.
        1 => proptest::sample::select(&LISTS[..2])
            .prop_map(|list| (TOP, TagWrite::Update(list), false)),
    ]
    .prop_map(|(page, write, person)| Step::Tags {
        page,
        write,
        person,
    })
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
        5 => tags(),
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
    /// The tags of the page with this place in [`PAGES`].
    Tags(usize),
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
            Field::Tags(_) => "tags",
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
    titles: [String; 2],
    tags: [Value; 2],
}

impl Doc {
    pub fn new(
        parent: String,
        content: String,
        collapsed: bool,
        widget_only: bool,
        block_type: Option<String>,
        properties: &HashMap<String, Value>,
        pages: [(String, Vec<String>); 2],
    ) -> Self {
        let titles = pages.each_ref().map(|(title, _)| title.clone());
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
            titles,
            tags: pages.map(|(_, tags)| tag_list(tags)),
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
            Field::Tags(page) => &mut self.tags[page],
        }
    }

    /// Writes the field and gives the value before it. For tags a flag stands
    /// for the tag `Page` alone.
    fn put(&mut self, field: Field, after: Value) -> Value {
        let held = self.at(field);
        let (Field::Tags(_), Value::Boolean(on)) = (field, &after) else {
            return std::mem::replace(held, after);
        };
        let Value::Array(tags) = held else {
            unreachable!("tags are a list: {held:?}")
        };
        let was = tags.contains(&PAGE_TAG.into());
        tags.retain(|tag| *tag != PAGE_TAG.into());
        if *on {
            tags.push(PAGE_TAG.into());
        }
        *held = tag_list(tags.iter().filter_map(Value::as_string_owned));
        Value::Boolean(was)
    }
}

fn tag_list(tags: impl IntoIterator<Item = String>) -> Value {
    let sorted: BTreeSet<String> = tags.into_iter().collect();
    Value::Array(sorted.into_iter().map(Value::String).collect())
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
        let before = self.doc.put(field, after.clone());
        if before != after && !matches!(field, Field::State | Field::Note | Field::Tags(_)) {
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
        let whole_list = matches!((field, &after), (Field::Tags(_), Value::Array(_)));
        if before == after && !whole_list {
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

    /// Writes the tags, or gives the words that refuse it.
    fn write_tags(&mut self, page: usize, write: &TagWrite, person: bool) -> Option<String> {
        let title = PAGES[page][2];
        let is_page =
            matches!(&self.doc.tags[page], Value::Array(tags) if tags.contains(&PAGE_TAG.into()));
        let after = match write {
            TagWrite::Create(None) => return None,
            TagWrite::Mark(false) if page == TOP => {
                return Some(format!("{title} is a page below nothing"));
            }
            TagWrite::Mark(on) => Value::Boolean(*on),
            TagWrite::List(None) if is_page => return Some(keep_the_mark(page)),
            TagWrite::List(None) => tag_list([]),
            TagWrite::List(Some(list)) | TagWrite::Create(Some(list)) | TagWrite::Update(list) => {
                if is_page && !list.contains(&PAGE_TAG) {
                    return Some(keep_the_mark(page));
                }
                tag_list(list.iter().map(|tag| tag.to_string()))
            }
        };
        if person {
            self.person_writes(Field::Tags(page), after, None);
        } else {
            self.write(Field::Tags(page), after);
        }
        None
    }

    /// Replays one side of a step on tags.
    fn replay_tags(&mut self, field: Field, value: &Value) -> Outcome {
        let was = self.doc.put(field, value.clone());
        match value {
            Value::Boolean(_) if was == *value => Outcome::NoChange,
            _ => Outcome::Applied,
        }
    }

    fn undo(&mut self) -> Outcome {
        self.word_open = false;
        let Some(own) = self.undo.pop() else {
            return Outcome::Empty;
        };
        if matches!(own.field, Field::Tags(_)) {
            let outcome = self.replay_tags(own.field, &own.before);
            self.redo.push(own);
            return outcome;
        }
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
        if matches!(own.field, Field::Tags(_)) {
            self.word_open = false;
            let outcome = self.replay_tags(own.field, &own.after);
            self.undo.push(own);
            return outcome;
        }
        if *self.doc.at(own.field) != own.before {
            return Outcome::Refused;
        }
        self.word_open = false;
        *self.doc.at(own.field) = own.after.clone();
        self.undo.push(own);
        Outcome::Applied
    }
}

/// The way out by `remove_tag` is named only where it is open.
fn keep_the_mark(page: usize) -> String {
    let title = PAGES[page][2];
    match page {
        TOP => format!("{title} is a page; keep 'Page' in its tags."),
        _ => format!(
            "{title} is a page; keep 'Page' in its tags, or use remove_tag to make it a line."
        ),
    }
}

fn agent() -> OpOrigin {
    OpOrigin::Agent {
        session_id: "s".into(),
        tool_call_id: "t".into(),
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
        None | Some("CLOSED") => "TODO",
        Some("TODO") => "DOING",
        Some("DOING") => "DONE",
        Some("DONE") => "",
        Some(other) => unreachable!("{other} is not drawn"),
    }
}

/// The state a write of `keyword` leaves: no state has one form, absent.
fn state_of(keyword: &str) -> Value {
    match keyword {
        "" => Value::REMOVED,
        keyword => keyword.into(),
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
    attempt(engine, id, op, extra, origin)
        .await
        .unwrap_or_else(|e| panic!("{op} {extra:?}: {e:#}"));
}

async fn attempt(
    engine: &BackendEngine,
    id: &str,
    op: &str,
    extra: &[(&str, Value)],
    origin: OpOrigin,
) -> anyhow::Result<()> {
    let mut params: StorageEntity = HashMap::new();
    params.insert("id".into(), Value::String(id.into()));
    for (key, value) in extra {
        params.insert((*key).into(), value.clone());
    }
    engine
        .execute_operation(&EntityName::new("block"), op, params, origin)
        .await?;
    Ok(())
}

async fn write_tags(
    engine: &BackendEngine,
    page: usize,
    write: &TagWrite,
    person: bool,
) -> anyhow::Result<()> {
    let [id, parent, title] = PAGES[page];
    let list = |list: &[&str]| Value::Array(list.iter().map(|tag| (*tag).into()).collect());
    let (op, extra) = match write {
        TagWrite::List(tags) => {
            let tags = tags.map_or(Value::Null, list);
            ("set_field", vec![("field", "tags".into()), ("value", tags)])
        }
        TagWrite::Create(tags) => {
            let there = [("parent_id", parent.into()), ("content", title.into())];
            let tags = tags.map(|tags| ("tags", list(tags)));
            ("create", there.into_iter().chain(tags).collect())
        }
        TagWrite::Update(tags) => (
            "update",
            vec![("content", "Renamed".into()), ("tags", list(tags))],
        ),
        TagWrite::Mark(on) => (
            if *on { "add_tag" } else { "remove_tag" },
            vec![("tag", PAGE_TAG.into())],
        ),
    };
    let origin = if person { OpOrigin::User } else { agent() };
    attempt(engine, id, op, &extra, origin).await
}

/// Creates the [`PAGES`], and [`BLOCK`] and the parents it moves between below
/// `root`.
pub async fn create_blocks(engine: &BackendEngine, root: &str) {
    for [id, parent, title] in PAGES {
        let params = [
            ("parent_id", parent.into()),
            ("content", title.into()),
            ("tags", Value::Array(vec![PAGE_TAG.into()])),
        ];
        write_to(engine, id, "create", &params, OpOrigin::Sync).await;
    }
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

/// The title and the tags of a block in its SQL rows.
async fn projected_page(engine: &BackendEngine, id: &str) -> (String, Vec<String>) {
    let column = async |sql: String| -> Vec<String> {
        let rows = engine.db_handle().query(&sql, HashMap::new()).await;
        rows.expect("read the page")
            .iter()
            .map(|row| row["v"].as_string_owned().expect("text"))
            .collect()
    };
    let titles = column(format!(
        "SELECT content AS v FROM {BLOCK_WRITE_TABLE} WHERE id = '{id}'"
    ))
    .await;
    let [title] = <[String; 1]>::try_from(titles).expect("one row of the page");
    let tags = column(format!(
        "SELECT tag AS v FROM block_tags WHERE block_id = '{id}'"
    ))
    .await;
    (title, tags)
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
        [
            projected_page(engine, PAGES[TOP][0]).await,
            projected_page(engine, PAGES[SUB][0]).await,
        ],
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

/// Runs `steps` on [`BLOCK`]; `read` gives the block as its store holds it,
/// `block` as the store gives it to the write of its page.
pub async fn undo_takes_back_own_steps(
    engine: &BackendEngine,
    read: impl AsyncFn() -> Doc,
    block: impl AsyncFn() -> holon_api::Block,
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
                model.person_writes(Field::State, state_of(next), None);
                None
            }
            Step::Pick(keyword) => {
                set(engine, Field::State, (*keyword).into(), OpOrigin::User).await;
                model.person_writes(Field::State, state_of(keyword), None);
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
                        set(engine, field, value.clone(), agent()).await;
                        let kept = match (field, value.as_string()) {
                            (Field::State, Some(keyword)) => state_of(keyword),
                            _ => shown(value),
                        };
                        model.write(field, kept);
                    }
                }
                None
            }
            Step::Tags {
                page,
                write,
                person,
            } => {
                let refusal = model.write_tags(*page, write, *person);
                let answer = write_tags(engine, *page, write, *person).await;
                let error = answer.err().map(|e| format!("{e:#}"));
                let agrees = match (&error, &refusal) {
                    (None, None) => true,
                    (Some(error), Some(words)) => error.contains(words.as_str()),
                    _ => false,
                };
                prop_assert!(
                    agrees,
                    "step {k} {step:?} from {before:?}: expected refusal {refusal:?}, got {error:?}"
                );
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
        let lost = state_lost_in_its_page(block().await);
        prop_assert!(
            lost.is_empty(),
            "the page after step {k} {step:?} from {before:?} is written without {lost:?}"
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

/// What the org file of a page that holds `line` would say it cannot hold of
/// the line's state.
fn state_lost_in_its_page(mut line: holon_api::Block) -> Vec<holon_api::RenderLoss> {
    use holon_api::EntityUri;
    let mut page =
        holon_api::Block::new_text(EntityUri::block("page"), EntityUri::no_parent(), "Page");
    page.set_page(true);
    line.parent_id = page.id.clone();
    let path = std::path::Path::new("Page.org");
    let rendered = holon_org_format::OrgRenderer::render_document(&page, &[line], path, &page.id)
        .expect("render the page");
    let state = holon_org_format::models::org_props::TASK_STATE;
    rendered
        .losses
        .into_iter()
        .filter(|loss| loss.field == state)
        .collect()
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
    let tags = |page, write, person| Step::Tags {
        page,
        write,
        person,
    };
    let mut examples = vec![
        (
            "a whole list without Page is no step, on both pages and by each writer".into(),
            std::iter::once(Step::Type('a'))
                .chain([TOP, SUB].into_iter().flat_map(|page| {
                    [
                        tags(page, TagWrite::List(Some(LISTS[1])), true),
                        tags(page, TagWrite::List(Some(LISTS[0])), false),
                        tags(page, TagWrite::List(None), false),
                        tags(page, TagWrite::Update(LISTS[1]), false),
                    ]
                }))
                .chain([Step::Undo])
                .collect(),
        ),
        (
            "a create on a page keeps the mark without tags and with Page only".into(),
            [TOP, SUB]
                .into_iter()
                .flat_map(|page| {
                    [None, Some(LISTS[3]), Some(LISTS[1])]
                        .map(|list| tags(page, TagWrite::Create(list), false))
                })
                .collect(),
        ),
        (
            "remove_tag makes the lower page a line, and an undo a page again".into(),
            vec![
                tags(SUB, TagWrite::Mark(false), true),
                Step::Undo,
                Step::Redo,
                tags(SUB, TagWrite::List(Some(LISTS[1])), true),
                tags(SUB, TagWrite::List(Some(LISTS[3])), true),
                Step::Undo,
                Step::Undo,
                Step::Undo,
                tags(TOP, TagWrite::Mark(false), true),
            ],
        ),
        (
            "an undo of a mark that an agent already took back changes nothing".into(),
            vec![
                tags(SUB, TagWrite::Mark(false), true),
                tags(SUB, TagWrite::Mark(true), false),
                Step::Undo,
            ],
        ),
        (
            "an agent closes the task after the click".into(),
            vec![Step::Click, agent_state("CLOSED"), Step::Undo],
        ),
        (
            "an agent closes the task after the undo".into(),
            vec![Step::Click, Step::Undo, agent_state("CLOSED"), Step::Redo],
        ),
        (
            "a click after DONE takes the state away, and undo and redo walk it".into(),
            vec![
                Step::Click,
                Step::Click,
                Step::Click,
                Step::Click,
                Step::Undo,
                Step::Redo,
                Step::Click,
                Step::Undo,
                Step::Undo,
            ],
        ),
        (
            "the empty keyword takes the state away, by the person and by an agent".into(),
            vec![
                Step::Pick("DONE"),
                Step::Pick(""),
                Step::Pick(""),
                Step::Undo,
                agent_state(""),
                Step::Undo,
                Step::Redo,
            ],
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
