//! The undo of a step that takes a line away or makes one (Backspace at the
//! start of a line, Enter, delete) gives the page back equal in every field,
//! and the redo gives the page after the step. Generator, fixed cases and run;
//! each block store runs them with its own engine and its own read of a page.
//!
//! The page as it was read before a step is the model of the undo, the page
//! after it that of the redo. Of the steps themselves only a join and a split
//! are judged, see [`wrote_the_texts`].

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::HashMap;

use holon_api::Block;
use holon_api::ContentType;
use holon_api::EdgeField;
use holon_api::EntityName;
use holon_api::EntityRef;
use holon_api::EntityUri;
use holon_api::InlineMark;
use holon_api::MarkSpan;
use holon_api::OpOrigin;
use holon_api::Tags;
use holon_api::UndoOutcome;
use holon_api::Value;
use holon_api::content_canonical::canonicalize_stored_content;
use holon_api::split_content_marks;
use holon_core::JoinRefused;
use holon_core::storage::types::StorageEntity;
use proptest::prelude::*;

use crate::api::backend_engine::BackendEngine;
use crate::storage::BLOCK_WRITE_TABLE;

/// A line is named by its place in the page, from 0, when the step begins.
#[derive(Clone, Debug)]
pub enum PageStep {
    /// Backspace at the start of the line.
    Join(usize),
    /// Enter before the letter `at`, or at the end of a shorter line.
    Split {
        line: usize,
        at: usize,
    },
    Delete(usize),
    Write {
        line: usize,
        field: &'static str,
        value: Value,
    },
    /// A new line inside `line`; `number` is new for each one of a case.
    Child {
        line: usize,
        number: usize,
    },
    /// `line` becomes the first line inside `under`.
    Move {
        line: usize,
        under: usize,
    },
    /// An operation that takes the line and nothing else.
    Op {
        line: usize,
        name: &'static str,
    },
    /// Bold from the first letter to the letter `to`, or to the end of a
    /// shorter line. The SQL store has no such operation and refuses it.
    Bold {
        line: usize,
        to: usize,
    },
    /// `line` points to the line `to` and to no other.
    Edge {
        line: usize,
        field: EdgeField,
        to: usize,
    },
}

impl PageStep {
    fn line(&mut self) -> &mut usize {
        match self {
            PageStep::Join(line) | PageStep::Delete(line) => line,
            PageStep::Split { line, .. }
            | PageStep::Write { line, .. }
            | PageStep::Child { line, .. }
            | PageStep::Move { line, .. }
            | PageStep::Op { line, .. }
            | PageStep::Bold { line, .. }
            | PageStep::Edge { line, .. } => line,
        }
    }

    fn name(&self) -> &'static str {
        match self {
            PageStep::Join(_) => "join",
            PageStep::Split { .. } => "split",
            PageStep::Delete(_) => "delete",
            PageStep::Write { field, .. } => field,
            PageStep::Child { .. } => "new line inside",
            PageStep::Move { .. } => "move into another line",
            PageStep::Op { name, .. } => name,
            PageStep::Bold { .. } => "bold",
            PageStep::Edge { field, .. } => field.column(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum Expect {
    /// Each undo and each redo gives the page from before or after its step,
    /// also an undo that follows a redo.
    ThereAndBack,
    /// Another writer does this after the steps; the undo then writes nothing
    /// and says so.
    KeepsForeign(PageStep),
    /// Another writer does this after the steps; the undo still gives the page
    /// from before the last step.
    TakesForeignAlong(PageStep),
    /// Another writer deletes this line after the steps; the undo gives the
    /// page from before the last step without it.
    BackWithout(usize),
    /// The steps are a property and a last one. Another writer does this after
    /// them, or after the undo of the last one; the undo, or the redo, of the
    /// last step then writes nothing, says so and leaves the list, so the next
    /// undo takes the property back.
    Refused { foreign: PageStep, redo: bool },
    /// As [`Expect::ThereAndBack`] for the steps that write. A line is counted
    /// modulo the lines that are there; a refused step leaves the page as it is
    /// and no undo step; a step that has no undo is not taken. An outdent of a
    /// page out of a line that is no page comes last: its undo is refused.
    WalksBack,
    /// As [`Expect::ThereAndBack`]; between the last step and its undo, a join
    /// of this line is refused with [`JoinRefused`], writes nothing and leaves
    /// no undo step.
    JoinRefused(usize),
}

#[derive(Clone, Debug)]
pub struct Case {
    pub name: String,
    /// Siblings. An edge names a line of the case by [`line_uri`].
    pub lines: Vec<Block>,
    pub steps: Vec<PageStep>,
    pub expect: Expect,
}

/// The edges that point to a line.
const REFERENCES: [EdgeField; 3] = [
    EdgeField::Requires,
    EdgeField::AdviceSuppressed,
    EdgeField::ContributesTo,
];

/// The step that a test is about.
#[derive(Clone, Copy, Debug)]
pub enum Kind {
    Delete,
    Join,
    Split,
    /// A join of a line of text and a line of another kind.
    RefusedJoin,
    /// Up to eight steps of any kind on a page with lines of any kind.
    Steps,
}

/// What the cases of a test reached.
#[derive(Default)]
pub struct Counts(RefCell<BTreeMap<String, usize>>);

impl Counts {
    fn add(&self, what: String) {
        *self.0.borrow_mut().entry(what).or_default() += 1;
    }

    /// Prints the counts. In a [`Kind::Steps`] test, each field of a line that
    /// a step can take away was in a line that came back.
    pub fn report(&self, store: &str, kind: Kind) {
        let counts = self.0.borrow();
        for (what, count) in counts.iter() {
            println!("{store}: {kind:?} {count:5} {what}");
        }
        let Kind::Steps = kind else { return };
        let expected = |step: &'static str, never: &'static [&'static str]| {
            let fields = fields(&plain("")).into_keys();
            fields
                .filter(move |field| !PLACE.contains(field) && !never.contains(field))
                .map(move |field| came_back(step, field))
        };
        let missing: Vec<String> = expected("delete", &[])
            .chain(expected(
                "join",
                &[
                    "content_type",
                    "source_language",
                    "source_name",
                    "block_type",
                ],
            ))
            .chain(
                [
                    "both lines of a join hold tags",
                    "a join into the line it is in",
                    "a join into a deeper line",
                    "a split inside a mark",
                    "join: a text with a blank at its end from a file",
                    "split: a text with a blank at its end from a file",
                ]
                .map(String::from),
            )
            .filter(|what| !counts.contains_key(what))
            .collect();
        assert!(missing.is_empty(), "{store}: never reached: {missing:?}");
    }
}

fn came_back(step: &str, field: &str) -> String {
    format!("{step}: a line with {field} came back")
}

/// Each copy of the page that the store keeps, the write authority's first;
/// lines level by level, siblings in their order.
pub type Page = Vec<Vec<Block>>;
type Fields = BTreeMap<&'static str, String>;

fn line_uri(index: usize) -> EntityUri {
    EntityUri::block(&format!("line-{index}"))
}

fn in_key_order(object: &HashMap<String, Value>) -> String {
    let sorted: BTreeMap<_, _> = object
        .iter()
        .map(|(key, value)| match value {
            Value::Object(inner) => (key, in_key_order(inner)),
            other => (key, format!("{other:?}")),
        })
        .collect();
    format!("{sorted:?}")
}

/// Everything a line holds, `updated_at` excepted.
fn fields(block: &Block) -> Fields {
    let Block {
        id,
        parent_id,
        tags,
        requires,
        advice_suppressed,
        contributes_to,
        content,
        content_type,
        source_language,
        source_name,
        properties,
        marks,
        collapsed,
        widget_only,
        block_type,
        created_at,
        updated_at: _,
    } = block;
    BTreeMap::from([
        ("id", id.to_string()),
        ("parent_id", parent_id.to_string()),
        ("tags", format!("{tags:?}")),
        ("requires", format!("{requires:?}")),
        ("advice_suppressed", format!("{advice_suppressed:?}")),
        ("contributes_to", format!("{contributes_to:?}")),
        ("content", format!("{content:?}")),
        ("content_type", content_type.to_string()),
        ("source_language", format!("{source_language:?}")),
        ("source_name", format!("{source_name:?}")),
        ("properties", in_key_order(properties)),
        ("marks", format!("{marks:?}")),
        ("collapsed", collapsed.to_string()),
        ("widget_only", widget_only.to_string()),
        ("block_type", format!("{block_type:?}")),
        ("created_at", created_at.to_string()),
    ])
}

/// The fields that name a line and its place; every line holds them.
const PLACE: [&str; 3] = ["id", "parent_id", "created_at"];

/// The fields in which a line holds something.
fn held(line: &Block) -> Vec<&'static str> {
    let empty = fields(&plain(""));
    let held = fields(line).into_iter();
    held.filter(|(field, value)| !PLACE.contains(field) && empty[field] != *value)
        .map(|(field, _)| field)
        .collect()
}

/// Counts what `step` took from the page `before`, which gave the page `after`.
fn count_step(counts: &Counts, step: &PageStep, before: &[Block], after: &[Block]) {
    let name = step.name();
    counts.add(format!("{name}: undone and redone"));
    let mut step = step.clone();
    let line = &before[*step.line() + 1];
    let now = |id: &EntityUri| after.iter().find(|line| line.id == *id);
    if let PageStep::Split { at, .. } = step {
        let at = at.min(line.content.chars().count());
        let marks = line.marks.iter().flatten();
        if marks
            .into_iter()
            .any(|mark| mark.start < at && at < mark.end)
        {
            counts.add("a split inside a mark".into());
        }
    }
    if !matches!(step, PageStep::Join(_) | PageStep::Delete(_)) {
        return;
    }
    // A join into an empty line above can leave the other line.
    let Some(gone) = before.iter().find(|line| now(&line.id).is_none()) else {
        return;
    };
    for field in held(gone) {
        counts.add(came_back(name, field));
    }
    if let PageStep::Join(_) = step {
        let changed = |line: &&Block| now(&line.id).is_some_and(|now| now.content != line.content);
        let Some(above) = before.iter().find(changed) else {
            return;
        };
        for field in held(above) {
            if held(gone).contains(&field) {
                counts.add(format!("both lines of a join hold {field}"));
            }
        }
        if above.id == gone.parent_id {
            counts.add("a join into the line it is in".into());
        } else if above.parent_id != gone.parent_id {
            counts.add("a join into a deeper line".into());
        }
    }
}

/// Counts a text with a blank at its end that `step` rewrote or removed.
fn count_blanks(counts: &Counts, step: &PageStep, before: &Page, after: &Page) {
    let [before, after] = [&before[0], &after[0]];
    let stays = |line: &&Block| {
        after
            .iter()
            .any(|a| a.id == line.id && a.content == line.content)
    };
    let mut gone = before.iter().filter(|line| !stays(line));
    if gone.any(|line| in_a_row(line) != line.content) {
        counts.add(format!(
            "{}: a text with a blank at its end from a file",
            step.name()
        ));
    }
}

/// What differs, one line of text each; empty when the pages are equal.
fn differences(expected: &Page, actual: &Page) -> Vec<String> {
    assert_eq!(expected.len(), actual.len(), "copies of the page");
    let mut found = Vec::new();
    for (copy, (expected, actual)) in expected.iter().zip(actual).enumerate() {
        let ids = |page: &[Block]| page.iter().map(|b| b.id.to_string()).collect::<Vec<_>>();
        if ids(expected) != ids(actual) {
            found.push(format!(
                "copy {copy}: lines {:?} are {:?}",
                ids(expected),
                ids(actual)
            ));
            continue;
        }
        for (expected, actual) in expected.iter().zip(actual) {
            let actual_fields = fields(actual);
            for (name, value) in fields(expected) {
                if actual_fields[name] != value {
                    found.push(format!(
                        "copy {copy}: {} {name}: {value} is {}",
                        expected.id, actual_fields[name]
                    ));
                }
            }
        }
    }
    found
}

async fn try_op(
    engine: &BackendEngine,
    name: &str,
    params: StorageEntity,
    origin: OpOrigin,
) -> anyhow::Result<()> {
    engine
        .execute_operation(&EntityName::new("block"), name, params, origin)
        .await?;
    Ok(())
}

async fn op(engine: &BackendEngine, name: &str, params: StorageEntity, origin: OpOrigin) {
    let shown = format!("{name} {params:?}");
    try_op(engine, name, params, origin)
        .await
        .unwrap_or_else(|e| panic!("{shown}: {e:#}"));
}

/// Backspace at the start of `line`.
async fn join(engine: &BackendEngine, page: &Page, line: usize) -> anyhow::Result<()> {
    let id = page[0][line + 1].id.to_string();
    let join = params(vec![("id", id.into()), ("position", 0_i64.into())]);
    try_op(engine, "join_block", join, OpOrigin::User).await
}

fn params(pairs: Vec<(&str, Value)>) -> StorageEntity {
    pairs.into_iter().map(|(k, v)| (k.into(), v)).collect()
}

fn field_write(id: &EntityUri, field: &str, value: Value) -> StorageEntity {
    params(vec![
        ("id", id.to_string().into()),
        ("field", field.into()),
        ("value", value),
    ])
}

async fn set(engine: &BackendEngine, id: &EntityUri, field: &str, value: Value, origin: OpOrigin) {
    op(engine, "set_field", field_write(id, field, value), origin).await;
}

/// Writes the lines below a new block `root` and gives the page.
pub async fn write_page(
    engine: &BackendEngine,
    above: &str,
    root: &EntityUri,
    lines: &[Block],
    read: &impl AsyncFn(&EntityUri) -> Page,
) -> Page {
    let own = |uri: &EntityUri| {
        EntityUri::parse(
            &uri.as_str()
                .replace("line-", &format!("{}-line-", root.id())),
        )
        .expect("the uri of a line")
    };
    let create = params(vec![
        ("id", root.to_string().into()),
        ("parent_id", above.into()),
        ("content", "the line above".into()),
    ]);
    op(engine, "create", create, OpOrigin::Sync).await;
    let mut drawn = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let mut line = line.clone();
        line.id = own(&line_uri(index));
        line.parent_id = root.clone();
        for edges in [
            &mut line.requires,
            &mut line.advice_suppressed,
            &mut line.contributes_to,
        ] {
            edges.iter_mut().for_each(|target| *target = own(target));
        }
        let mut create = params(vec![
            ("id", line.id.to_string().into()),
            ("parent_id", root.to_string().into()),
            ("content", line.content.clone().into()),
            ("content_type", line.content_type.to_string().into()),
        ]);
        if index > 0 {
            let after = own(&line_uri(index - 1));
            create.insert("after_block_id".into(), after.to_string().into());
        }
        if let Some(language) = &line.source_language {
            create.insert("source_language".into(), language.to_string().into());
        }
        if let Some(name) = &line.source_name {
            create.insert("source_name".into(), name.clone().into());
        }
        if let Some(marks) = &line.marks {
            create.insert("marks".into(), holon_api::marks_to_json(marks).into());
        }
        for (key, value) in &line.properties {
            create.insert(key.as_str().into(), value.clone());
        }
        // The text alone would make the line a task. A person gets such a line
        // when they cycle the state away.
        let cycled_away = holon_org_format::could_converge(&line.content)
            && !line.properties.contains_key("task_state");
        if cycled_away {
            create.insert("task_state".into(), "DONE".into());
        }
        op(engine, "create", create, OpOrigin::Sync).await;
        if cycled_away {
            set(engine, &line.id, "task_state", "".into(), OpOrigin::Sync).await;
        }
        drawn.push(line);
    }
    for line in &drawn {
        for edge in EdgeField::ALL {
            if !edge.is_empty(line) {
                let targets = edge.param_value(line);
                set(engine, &line.id, edge.column(), targets, OpOrigin::Sync).await;
            }
        }
        for (field, on) in [
            ("collapsed", line.collapsed),
            ("widget_only", line.widget_only),
        ] {
            if on {
                set(engine, &line.id, field, true.into(), OpOrigin::Sync).await;
            }
        }
        if let Some(name) = &line.block_type {
            let name = Value::from(name.clone());
            set(engine, &line.id, "block_type", name, OpOrigin::Sync).await;
        }
    }
    let mut page = read(root).await;
    let rows_only = page.len() == 1;
    if rows_only {
        for line in drawn.iter().filter(|line| in_a_row(line) != line.content) {
            // The operations cut such a text, the file sync writes it as it is.
            let sql = format!("UPDATE {BLOCK_WRITE_TABLE} SET content = ?1 WHERE id = ?2");
            let values = [line.content.as_str(), line.id.as_str()].map(|v| v.to_string().into());
            let written = engine.db_handle().execute(&sql, values.to_vec()).await;
            assert_eq!(written.expect("the text of a file"), 1, "{}", line.id);
        }
        page = read(root).await;
    }
    for (copy, stored) in page.iter().enumerate() {
        assert_eq!(stored.len(), drawn.len() + 1, "copy {copy}: {stored:?}");
        for (line, stored) in drawn.iter().zip(&stored[1..]) {
            let mut expected = line.clone();
            for (key, value) in &line.properties {
                assert_eq!(stored.properties.get(key), Some(value), "{key}: {stored:?}");
            }
            // The store adds the kind of the task state.
            expected.properties = stored.properties.clone();
            expected.created_at = stored.created_at;
            if copy > 0 {
                expected.content = in_a_row(line);
            }
            assert_eq!(fields(stored), fields(&expected), "copy {copy} as drawn");
        }
    }
    page
}

async fn take(
    engine: &BackendEngine,
    page: &Page,
    step: &PageStep,
    origin: OpOrigin,
) -> anyhow::Result<()> {
    let at = |line: usize| &page[0][line + 1];
    let id = |line: usize| ("id", Value::from(at(line).id.to_string()));
    match step {
        PageStep::Join(line) => join(engine, page, *line).await,
        PageStep::Split { line, at: letter } => {
            let content = &at(*line).content;
            let byte = content
                .char_indices()
                .nth(*letter)
                .map_or(content.len(), |(byte, _)| byte);
            let split = params(vec![id(*line), ("position", (byte as i64).into())]);
            try_op(engine, "split_block", split, origin).await
        }
        PageStep::Delete(line) => try_op(engine, "delete", params(vec![id(*line)]), origin).await,
        PageStep::Write { line, field, value } => {
            let write = field_write(&at(*line).id, field, value.clone());
            try_op(engine, "set_field", write, origin).await
        }
        PageStep::Edge { line, field, to } => {
            let targets = Value::Array(vec![at(*to).id.to_string().into()]);
            let write = field_write(&at(*line).id, field.column(), targets);
            try_op(engine, "set_field", write, origin).await
        }
        PageStep::Child { line, number } => {
            let parent = &at(*line).id;
            let create = params(vec![
                ("id", format!("{parent}-child{number}").into()),
                ("parent_id", parent.to_string().into()),
                ("content", "a line of another writer".into()),
            ]);
            try_op(engine, "create", create, origin).await
        }
        PageStep::Move { line, under } => {
            let under = Value::from(at(*under).id.to_string());
            let to = params(vec![id(*line), ("parent_id", under)]);
            try_op(engine, "move_block", to, origin).await
        }
        PageStep::Op { line, name } => try_op(engine, name, params(vec![id(*line)]), origin).await,
        PageStep::Bold { line, to } => {
            let letters = at(*line).content.chars().count();
            let bold = serde_json::to_string(&InlineMark::Bold).expect("a mark");
            let mark = params(vec![
                id(*line),
                ("range_start", 0_i64.into()),
                ("range_end", (letters.min(*to) as i64).into()),
                ("mark_json", bold.into()),
            ]);
            try_op(engine, "apply_mark", mark, origin).await
        }
    }
}

/// The text of `line` as an operation leaves it in a row: without the blanks at
/// its end. The Loro document keeps them.
fn in_a_row(line: &Block) -> String {
    canonicalize_stored_content(&line.content, line.content_type == ContentType::Source)
}

/// The only redo that is refused: in a store without Loro, of a step on a text
/// with blanks at its end, which only a file brings there. The undo wrote the
/// text without them. A join would then put the two texts together without
/// them, so the redo looks for the text with them. Gives the cause that it
/// answers.
fn refused_redo(step: &PageStep, page: &Page) -> Option<String> {
    let [rows] = &page[..] else { return None };
    let line = match step {
        PageStep::Join(line) => &rows[line_above(rows, line + 1)],
        PageStep::Write {
            line,
            field: "content",
            ..
        } => &rows[line + 1],
        _ => return None,
    };
    let [expected, found] = [line.content.clone(), in_a_row(line)].map(Value::from);
    (expected != found).then(|| {
        let found = Some(found);
        let id = &line.id;
        format!("state changed under undo: {id}.content expected {expected:?} but found {found:?}")
    })
}

/// The page after the redo of step `k` when the redo of an older step was
/// refused and left `page`; `None` when step `k` is no write of a property of a
/// line that the older steps left as it was.
fn redone_alone(step: &PageStep, page: &Page, pages: &[Page], k: usize) -> Option<Page> {
    let PageStep::Write { line, field, .. } = step else {
        return None;
    };
    if *field == "content" {
        return None;
    }
    let mut expected = page.clone();
    for (copy, lines) in expected.iter_mut().enumerate() {
        let before = &pages[k][copy][line + 1];
        let now = lines.iter_mut().find(|now| now.id == before.id)?;
        if fields(now) != fields(before) {
            return None;
        }
        *now = pages[k + 1][copy][line + 1].clone();
    }
    Some(expected)
}

/// The undo of step `k` writes a text that the step wrote, or removed with its
/// line, into the row again. This cuts blanks that only a file can put there,
/// so no page from before the step comes back with them.
fn cut_what_the_undo_writes(pages: &mut [Page], k: usize) {
    let after = pages[k + 1].last().expect("the rows").clone();
    for page in &mut pages[..=k] {
        for line in page.last_mut().expect("the rows") {
            let now = after.iter().find(|now| now.id == line.id);
            if now.is_none_or(|now| now.content != line.content) {
                line.content = in_a_row(line);
            }
        }
    }
}

pub fn same(expected: &Page, actual: &Page, when: String) -> Result<(), TestCaseError> {
    let differences = differences(expected, actual);
    if differences.is_empty() {
        return Ok(());
    }
    Err(TestCaseError::fail(format!(
        "{when}\n    {}",
        differences.join("\n    ")
    )))
}

/// The line that shows directly above line `at` of `page`.
fn line_above(page: &[Block], at: usize) -> usize {
    let last_in = |parent: &EntityUri, lines: &[Block]| {
        let line = lines.iter().rposition(|line| line.parent_id == *parent);
        line.filter(|line| *line != 0)
    };
    let parent = &page[at].parent_id;
    let Some(mut above) = last_in(parent, &page[..at]) else {
        let above = page.iter().position(|line| line.id == *parent);
        return above.expect("the line that holds the line");
    };
    while let Some(inner) = last_in(&page[above].id, page).filter(|_| !page[above].collapsed) {
        above = inner;
    }
    above
}

fn state(line: &Block) -> Option<String> {
    let state = line.properties.get("task_state")?.as_string_owned()?;
    // A state that was cycled away is stored as an empty word.
    (!state.is_empty()).then_some(state)
}

/// Whether the undo of `step` writes, field by field, a text with a task word
/// in front into a line without a state. The engine makes such a line a task
/// (`converge_block_write`), so the undo does not give the page back.
fn undo_makes_a_task(step: &PageStep, page: &[Block]) -> bool {
    let (line, text) = match *step {
        PageStep::Write {
            line,
            field: "content",
            ..
        } => (&page[line + 1], page[line + 1].content.clone()),
        PageStep::Split { line, at } => {
            let line = &page[line + 1];
            // A split at the start leaves the whole text in the line.
            let kept = if at == 0 { usize::MAX } else { at };
            (line, line.content.chars().take(kept).collect())
        }
        PageStep::Join(line) => {
            let above = &page[line_above(page, line + 1)];
            (
                above,
                format!("{}{}", above.content, page[line + 1].content),
            )
        }
        _ => return false,
    };
    let words = holon_org_format::TaskKeywordVocabulary::default();
    state(line).is_none() && holon_org_format::keyword_headed(&text, &words).is_some()
}

fn makes_a_task(step: &PageStep) -> String {
    format!(
        "{}: the undo writes a task word into a line without a state, which makes it a task, not taken",
        step.name()
    )
}

/// `line` with one half of a split text, or with a joined text. A text that
/// begins with a task keyword makes a line without a state a task: `written`,
/// the line in the store, then names the state.
fn half(line: Block, text: &str, marks: Vec<MarkSpan>, written: &Block) -> Block {
    if let (None, Some(keyword)) = (state(&line), state(written)) {
        let text = text.strip_prefix(&keyword).unwrap_or(text).trim_start();
        return Block {
            content: text.into(),
            marks: written.marks.clone(),
            properties: written.properties.clone(),
            ..line
        };
    }
    Block {
        content: text.into(),
        marks: (!marks.is_empty()).then_some(marks),
        ..line
    }
}

/// A join leaves both texts, in their order, in the line above. A split shares
/// the text between the line and a new one beside it; only blanks at the cut
/// go, and in a row the blanks at the end of each text written. Every other
/// line and field stays. Any other step passes.
pub fn wrote_the_texts(step: &PageStep, before: &Page, after: &Page) -> Result<(), TestCaseError> {
    let mut expected = before.clone();
    let rows = before.len() - 1;
    for (copy, (page, after)) in expected.iter_mut().zip(after).enumerate() {
        let write = |lines: &mut [Block]| {
            for line in lines.iter_mut().filter(|_| copy == rows) {
                line.content = in_a_row(line);
            }
        };
        match *step {
            PageStep::Join(line) => {
                let above = line_above(page, line + 1);
                let target = page[above].clone();
                let Some(written) = after.iter().find(|line| line.id == target.id) else {
                    return Err(TestCaseError::fail(format!("{step:?} removed its target")));
                };
                let text = format!(
                    "{}{}",
                    before[0][above].content,
                    before[0][line + 1].content
                );
                let marks = target.marks.clone().unwrap_or_default();
                page[above] = half(target, &text, marks, written);
                write(&mut page[above..=above]);
                page.remove(line + 1);
            }
            PageStep::Split { line, at } => {
                let made = after.iter().find(|a| page.iter().all(|b| b.id != a.id));
                let Some(made) = made else {
                    return Err(TestCaseError::fail(format!("{step:?} made no line")));
                };
                let old = page[line + 1].clone();
                let kept = after.iter().find(|line| line.id == old.id);
                let Some(kept) = kept else {
                    return Err(TestCaseError::fail(format!("{step:?} removed its line")));
                };
                let text = before[0][line + 1].content.clone();
                let mut letters = text.char_indices().map(|(byte, _)| byte);
                let cut = letters.nth(at).unwrap_or(text.len());
                let (left, right) = text.split_at(cut);
                let (left, right) = (left.trim_end(), right.trim_start());
                let marks = old.marks.as_deref().unwrap_or_default();
                let marks = split_content_marks(&text, marks, cut);
                let (left_marks, right_marks) = (marks.left.marks, marks.right.marks);
                let new = Block {
                    id: made.id.clone(),
                    parent_id: old.parent_id.clone(),
                    created_at: made.created_at,
                    ..plain("")
                };
                let halves = match cut {
                    0 => [
                        half(new, left, left_marks, made),
                        half(old, right, right_marks, kept),
                    ],
                    _ => [
                        half(old, left, left_marks, kept),
                        half(new, right, right_marks, made),
                    ],
                };
                page.splice(line + 1..=line + 1, halves);
                write(&mut page[line + 1..=line + 2]);
            }
            _ => {}
        }
    }
    match step {
        PageStep::Join(_) | PageStep::Split { .. } => {
            same(&expected, after, format!("{step:?} wrote another page"))
        }
        _ => Ok(()),
    }
}

/// The undo of an outdent that takes the page `line` out of a line that is no
/// page is refused with this cause, because no move may put a page there. The
/// page stays outdented.
async fn outdent_of_a_page_stays(
    engine: &BackendEngine,
    page: &Page,
    read: &impl AsyncFn() -> Page,
    line: &EntityUri,
) -> Result<(), TestCaseError> {
    let at = page[0].iter().position(|other| other.id == *line);
    let outdent = PageStep::Op {
        line: at.expect("the page") - 1,
        name: "outdent",
    };
    let taken = take(engine, page, &outdent, OpOrigin::User).await;
    taken.unwrap_or_else(|e| panic!("the outdent of a page: {e:#}"));
    let after = read().await;
    prop_assert!(!differences(page, &after).is_empty(), "the outdent");
    let outcome = engine.undo().await;
    same(
        &after,
        &read().await,
        format!("undo of the outdent of a page answered {outcome:?}"),
    )?;
    prop_assert!(
        matches!(&outcome, Ok(UndoOutcome::StaleDropped { reason })
            if reason.contains("refusing to reparent page block")),
        "undo of the outdent of a page answered {outcome:?}"
    );
    Ok(())
}

/// Takes `steps` as [`Expect::WalksBack`] says. Gives the steps that wrote and
/// the page whose outdent comes last, and adds the page after each step to
/// `pages`.
async fn walk(
    engine: &BackendEngine,
    pages: &mut Vec<Page>,
    read: &impl AsyncFn() -> Page,
    steps: &[PageStep],
    counts: &Counts,
) -> Result<(Vec<PageStep>, Option<EntityUri>), TestCaseError> {
    let mut taken: Vec<PageStep> = Vec::new();
    let mut outdented = None;
    let mut typed_in = None;
    for step in steps {
        let page = pages.last().expect("a page");
        let lines = page[0].len() - 1;
        if lines == 0 {
            break;
        }
        let mut step = step.clone();
        *step.line() %= lines;
        if let PageStep::Move { under, .. } = &mut step {
            *under %= lines;
        }
        let name = step.name();
        let line = &page[0][*step.line() + 1].id;
        let lines_below = page[0].iter().any(|other| other.parent_id == *line);
        if lines_below && matches!(step, PageStep::Join(_) | PageStep::Delete(_)) {
            counts.add(format!(
                "{name} of a line with lines below: no undo, not taken"
            ));
            continue;
        }
        if let PageStep::Bold { to, .. } = step {
            let line = &page[0][*step.line() + 1];
            let to = to.min(line.content.chars().count());
            let bold = |span: &MarkSpan| span.mark == InlineMark::Bold && span.end >= to;
            if to == 0 || line.marks.iter().flatten().any(|m| m.start == 0 && bold(m)) {
                counts.add(
                    "bold of no letter or of bold letters: an undo step without a write, not taken"
                        .into(),
                );
                continue;
            }
        }
        if let PageStep::Write {
            line,
            field: "tags",
            value: Value::Array(tags),
        } = &step
        {
            let held = &page[0][line + 1].tags;
            let holds = |tag: &Value| held.contains(tag.as_string().expect("a tag"));
            if tags.len() == held.iter().count() && tags.iter().all(holds) {
                counts.add(
                    "tags that the line holds: an undo step without a write, not taken".into(),
                );
                continue;
            }
        }
        if let PageStep::Write {
            line,
            field: "content",
            value: Value::String(text),
        } = &step
            && page[0][line + 1].content_type == ContentType::Source
            && text.contains("[[")
        {
            counts.add(
                "a text with a link into a source block: Loro refuses it after the text is written, not taken"
                    .into(),
            );
            continue;
        }
        if undo_makes_a_task(&step, &page[0]) {
            counts.add(makes_a_task(&step));
            continue;
        }
        if name == "outdent" {
            let [root, line] = [&page[0][0], &page[0][*step.line() + 1]];
            // To the top no page can go: there the outdent itself is refused.
            let goes = root.parent_id != EntityUri::no_parent();
            if goes && line.is_page() && line.parent_id == root.id {
                counts.add("outdent of a page out of a line: its undo is refused".into());
                outdented = Some(line.id.clone());
                continue;
            }
        }
        // Two texts written into one line in a row can be one undo step.
        let typed = (name == "content").then(|| line.clone());
        if typed.is_some() && typed == typed_in {
            continue;
        }
        let outcome = take(engine, page, &step, OpOrigin::User).await;
        let after = read().await;
        if let Err(e) = outcome {
            counts.add(format!("{name}: refused"));
            same(
                page,
                &after,
                format!("{step:?} after {taken:?} was refused with {e:#}"),
            )?;
            continue;
        }
        if differences(page, &after).is_empty() {
            if let PageStep::Bold { line, .. } = &step
                && page[0][line + 1].content_type == ContentType::Image
            {
                // A picture has no text to mark, but the bold leaves an undo
                // step.
                let outcome = engine.undo().await;
                same(
                    page,
                    &read().await,
                    format!("undo of {step:?} on a picture answered {outcome:?}"),
                )?;
                prop_assert!(matches!(outcome, Ok(UndoOutcome::Applied)), "{outcome:?}");
                counts.add("bold on a picture: an undo step without a write, taken back".into());
                continue;
            }
            counts.add(format!("{name}: writes nothing"));
            continue;
        }
        wrote_the_texts(&step, page, &after)?;
        typed_in = typed;
        taken.push(step);
        pages.push(after);
    }
    Ok((taken, outdented))
}

/// The redo of step `k` was refused. The steps behind it can still be redone,
/// and then they and the steps before it can be undone.
async fn steps_beside_a_refused_redo(
    engine: &BackendEngine,
    pages: &[Page],
    steps: &[PageStep],
    k: usize,
    read: &impl AsyncFn(&EntityUri) -> Page,
    root: &EntityUri,
    counts: &Counts,
) -> Result<(), TestCaseError> {
    let mut left = pages[..=k].to_vec();
    for (behind, step) in steps.iter().enumerate().skip(k + 1) {
        let page = left.last().expect("a page");
        let Some(expected) = redone_alone(step, page, pages, behind) else {
            break;
        };
        let outcome = engine.redo().await;
        let when = format!("redo of {step:?} behind a refused one answered {outcome:?}");
        same(&expected, &read(root).await, when)?;
        prop_assert!(matches!(outcome, Ok(UndoOutcome::Applied)), "{outcome:?}");
        counts.add("a step behind a refused redo: redone".into());
        left.push(expected);
    }
    left.pop();
    for page in left.iter().rev() {
        let outcome = engine.undo().await;
        let when = format!("an undo after a refused redo answered {outcome:?}");
        same(page, &read(root).await, when)?;
        prop_assert!(matches!(outcome, Ok(UndoOutcome::Applied)), "{outcome:?}");
        counts.add("a step beside a refused redo: undone".into());
    }
    Ok(())
}

/// Runs `case` on a new page below `above`. `number` is new for each case of an
/// engine; `read` gives the page with its root line first.
pub async fn undo_gives_the_page_back(
    engine: &BackendEngine,
    above: &str,
    number: usize,
    read: impl AsyncFn(&EntityUri) -> Page,
    case: &Case,
    counts: &Counts,
) -> Result<(), TestCaseError> {
    let root = EntityUri::block(&format!("page{number}"));
    let mut pages = vec![write_page(engine, above, &root, &case.lines, &read).await];
    let (steps, outdented) = if let Expect::WalksBack = case.expect {
        walk(
            engine,
            &mut pages,
            &async || read(&root).await,
            &case.steps,
            counts,
        )
        .await?
    } else {
        for step in &case.steps {
            let page = pages.last().expect("a page");
            if matches!(case.expect, Expect::ThereAndBack) && undo_makes_a_task(step, &page[0]) {
                counts.add(makes_a_task(step));
                return Ok(());
            }
            let taken = take(engine, page, step, OpOrigin::User).await;
            taken.unwrap_or_else(|e| panic!("{step:?}: {e:#}"));
            let after = read(&root).await;
            wrote_the_texts(step, page, &after)?;
            pages.push(after);
        }
        (case.steps.clone(), None)
    };
    let last = pages.last().expect("a page");
    match &case.expect {
        Expect::JoinRefused(line) => {
            let outcome = join(engine, last, *line).await;
            let after = read(&root).await;
            same(last, &after, format!("a join that answered {outcome:?}"))?;
            prop_assert!(
                outcome.as_ref().is_err_and(|e| e.is::<JoinRefused>()),
                "a join that must be refused answered {outcome:?}"
            );
        }
        Expect::TakesForeignAlong(foreign) => {
            let taken = take(engine, last, foreign, agent()).await;
            taken.unwrap_or_else(|e| panic!("{foreign:?}: {e:#}"));
            let written = read(&root).await;
            prop_assert!(!differences(last, &written).is_empty(), "the agent's step");
            let outcome = engine.undo().await;
            let before = &pages[steps.len() - 1];
            same(
                before,
                &read(&root).await,
                format!("undo answered {outcome:?}"),
            )?;
            prop_assert!(matches!(outcome, Ok(UndoOutcome::Applied)), "{outcome:?}");
            return Ok(());
        }
        Expect::BackWithout(line) => {
            let gone = last[0][line + 1].id.clone();
            let taken = take(engine, last, &PageStep::Delete(*line), agent()).await;
            taken.unwrap_or_else(|e| panic!("the agent's delete: {e:#}"));
            let outcome = engine.undo().await;
            let mut left = pages[steps.len() - 1].clone();
            left.iter_mut()
                .for_each(|copy| copy.retain(|line| line.id != gone));
            same(
                &left,
                &read(&root).await,
                format!("undo answered {outcome:?}"),
            )?;
            prop_assert!(matches!(outcome, Ok(UndoOutcome::Applied)), "{outcome:?}");
            return Ok(());
        }
        Expect::KeepsForeign(foreign) => {
            let taken = take(engine, last, foreign, agent()).await;
            taken.unwrap_or_else(|e| panic!("{foreign:?}: {e:#}"));
            let written = read(&root).await;
            prop_assert!(!differences(last, &written).is_empty(), "the agent's step");
            let outcome = engine.undo().await;
            same(
                &written,
                &read(&root).await,
                format!("undo after another writer answered {outcome:?}"),
            )?;
            prop_assert!(
                matches!(outcome, Ok(UndoOutcome::StaleDropped { .. })),
                "undo after another writer answered {outcome:?}"
            );
            return Ok(());
        }
        Expect::Refused { foreign, redo } => {
            let mut page = last;
            if *redo {
                let outcome = engine.undo().await;
                prop_assert!(matches!(outcome, Ok(UndoOutcome::Applied)), "{outcome:?}");
                page = &pages[steps.len() - 1];
            }
            let taken = take(engine, page, foreign, agent()).await;
            taken.unwrap_or_else(|e| panic!("{foreign:?}: {e:#}"));
            let written = read(&root).await;
            prop_assert!(!differences(page, &written).is_empty(), "the agent's step");
            let outcome = match redo {
                true => engine.redo().await,
                false => engine.undo().await,
            };
            same(
                &written,
                &read(&root).await,
                format!("a press after another writer answered {outcome:?}"),
            )?;
            prop_assert!(
                matches!(outcome, Ok(UndoOutcome::StaleDropped { .. })),
                "a press after another writer answered {outcome:?}"
            );
            if *redo {
                let outcome = engine.redo().await;
                prop_assert!(matches!(outcome, Ok(UndoOutcome::Empty)), "{outcome:?}");
            }
            let mut older = written;
            for (copy, first) in older.iter_mut().zip(&pages[0]) {
                for line in copy {
                    let before = first.iter().find(|before| before.id == line.id);
                    line.properties = before.expect("a line of the case").properties.clone();
                }
            }
            let outcome = engine.undo().await;
            same(
                &older,
                &read(&root).await,
                format!("the next undo answered {outcome:?}"),
            )?;
            prop_assert!(matches!(outcome, Ok(UndoOutcome::Applied)), "{outcome:?}");
            return Ok(());
        }
        Expect::ThereAndBack | Expect::WalksBack => {}
    }
    for (k, step) in steps.iter().enumerate() {
        prop_assert!(
            !differences(&pages[k], &pages[k + 1]).is_empty(),
            "step {k} {step:?} writes nothing"
        );
    }
    let undo_all = async |pages: &mut Vec<Page>, when: &str| {
        for (k, step) in steps.iter().enumerate().rev() {
            let outcome = engine.undo().await;
            cut_what_the_undo_writes(pages, k);
            same(
                &pages[k],
                &read(&root).await,
                format!("undo of step {k} {step:?} {when} answered {outcome:?}"),
            )?;
            prop_assert!(matches!(outcome, Ok(UndoOutcome::Applied)), "{outcome:?}");
        }
        Ok(())
    };
    if let Expect::WalksBack | Expect::ThereAndBack = case.expect {
        for (k, step) in steps.iter().enumerate() {
            count_blanks(counts, step, &pages[k], &pages[k + 1]);
        }
    }
    let refused = (0..steps.len()).find_map(|k| Some((k, refused_redo(&steps[k], &pages[k])?)));
    undo_all(&mut pages, "after the steps").await?;
    for (k, step) in steps.iter().enumerate() {
        let outcome = engine.redo().await;
        let actual = read(&root).await;
        if let Some((_, cause)) = refused.as_ref().filter(|(refused, _)| *refused == k) {
            same(
                &pages[k],
                &actual,
                format!("redo of step {k} {step:?} answered {outcome:?}"),
            )?;
            prop_assert!(
                matches!(&outcome, Ok(UndoOutcome::StaleDropped { reason }) if reason == cause),
                "{outcome:?}, not {cause:?}"
            );
            counts.add(format!(
                "{}: the redo misses a blank of a file at the end of a text and is refused",
                step.name()
            ));
            return steps_beside_a_refused_redo(engine, &pages, &steps, k, &read, &root, counts)
                .await;
        }
        same(
            &pages[k + 1],
            &actual,
            format!("redo of step {k} {step:?} answered {outcome:?}"),
        )?;
        prop_assert!(matches!(outcome, Ok(UndoOutcome::Applied)), "{outcome:?}");
        if let Expect::WalksBack = case.expect {
            count_step(counts, step, &pages[k][0], &pages[k + 1][0]);
        }
    }
    undo_all(&mut pages, "after the redo").await?;
    match outdented {
        Some(line) => {
            outdent_of_a_page_stays(engine, &pages[0], &async || read(&root).await, &line).await
        }
        None => Ok(()),
    }
}

fn agent() -> OpOrigin {
    OpOrigin::Agent {
        session_id: "s".into(),
        tool_call_id: "t".into(),
    }
}

/// Each field is written out, so a new field of a line does not compile here.
fn plain(content: &str) -> Block {
    Block {
        id: EntityUri::no_parent(),
        parent_id: EntityUri::no_parent(),
        tags: Tags::from(Vec::new()),
        requires: Vec::new(),
        advice_suppressed: Vec::new(),
        contributes_to: Vec::new(),
        content: content.into(),
        content_type: ContentType::Text,
        source_language: None,
        source_name: None,
        properties: HashMap::new(),
        marks: None,
        collapsed: false,
        widget_only: false,
        block_type: None,
        created_at: 0,
        updated_at: 0,
    }
}

/// A text of a line, also one that starts with a task word.
fn text() -> impl Strategy<Value = String> {
    prop_oneof![7 => prose(), 1 => "(TODO|DOING|DONE) [a-zä]{1,3}"]
}

/// A text that does not start with a task word.
fn prose() -> impl Strategy<Value = String> {
    prop_oneof![
        1 => Just(String::new()),
        6 => "[a-zä😀]([a-zä😀 ]{0,6}[a-zä😀])?",
        // A split before the keyword makes a task.
        1 => "[a-zä]{1,3} TODO [a-zä]{1,3}",
    ]
}

fn link(target: &str, label: String) -> InlineMark {
    let target = EntityRef::Scheme { raw: target.into() };
    InlineMark::Link { target, label }
}

/// A line of text with a drawn value in each field that a person can give it.
fn line() -> impl Strategy<Value = Block> {
    let mark = proptest::option::of((any::<bool>(), any::<[proptest::sample::Index; 2]>()));
    let edges = || proptest::collection::vec((0..3_usize).prop_map(line_uri), 0..2);
    let state = proptest::option::of(proptest::sample::select(vec!["TODO", "DOING", "DONE"]));
    let free = proptest::option::of(prop_oneof![
        "[a-z ]{1,6}".prop_map(Value::from),
        any::<i32>().prop_map(|n| Value::Integer(n.into())),
        any::<bool>().prop_map(Value::from),
        Just(Value::from("")),
    ]);
    let key = proptest::sample::select(vec!["Probe", "my_probe"]);
    let deadline = proptest::option::of(Just("<2026-12-30 Wed>"));
    let priority = proptest::option::of(1..=3_i64);
    (
        text(),
        mark,
        [edges(), edges(), edges()],
        proptest::collection::vec(proptest::sample::select(vec!["urgent", "home"]), 0..3),
        (state, deadline, priority, (key, free)),
        any::<[bool; 2]>(),
    )
        .prop_map(
            |(content, mark, [requires, advice_suppressed, contributes_to], tags, bag, flags)| {
                let letters: Vec<char> = content.chars().collect();
                let marks = mark.filter(|_| !letters.is_empty()).map(|(bold, ends)| {
                    let mut ends = ends.map(|end| end.index(letters.len()));
                    ends.sort();
                    let [start, end] = [ends[0], ends[1] + 1];
                    let mark = match bold {
                        true => InlineMark::Bold,
                        false => link("t-widget:aa", letters[start..end].iter().collect()),
                    };
                    vec![MarkSpan { start, end, mark }]
                });
                let (state, deadline, priority, (key, free)) = bag;
                let properties = [
                    ("task_state", state.map(Value::from)),
                    ("DEADLINE", deadline.map(Value::from)),
                    ("priority", priority.map(Value::from)),
                    (key, free),
                ];
                Block {
                    tags: tags.into_iter().map(String::from).collect(),
                    requires,
                    advice_suppressed,
                    contributes_to,
                    properties: properties
                        .into_iter()
                        .filter_map(|(key, value)| Some((key.into(), value?)))
                        .collect(),
                    marks,
                    collapsed: flags[0],
                    widget_only: flags[1],
                    ..plain(&content)
                }
            },
        )
}

/// Three drawn lines.
fn lines() -> impl Strategy<Value = Vec<Block>> {
    proptest::collection::vec(line(), 3).prop_map(|mut lines| {
        for (index, line) in lines.iter_mut().enumerate() {
            for edges in [
                &mut line.requires,
                &mut line.advice_suppressed,
                &mut line.contributes_to,
            ] {
                edges.retain(|target| *target != line_uri(index));
            }
        }
        lines
    })
}

/// Three drawn lines, of which some have a text below the title, as from a
/// file: each of its lines can end in blanks.
fn lines_of_a_file() -> impl Strategy<Value = Vec<Block>> {
    let below = proptest::option::weighted(0.4, "(\n[a-zä]{1,3} {0,2}){1,2}");
    (lines(), proptest::collection::vec(below, 3)).prop_map(|(mut lines, below)| {
        for (line, below) in lines.iter_mut().zip(below) {
            line.content += &below.unwrap_or_default();
        }
        lines
    })
}

fn any_step() -> impl Strategy<Value = PageStep> {
    let line = || 0..8_usize;
    let text = prop_oneof![3 => text(), 1 => Just("[[t-widget:aa]]".into())];
    let tags = proptest::sample::subsequence(vec!["urgent", "home"], 0..=2).prop_map(|tags| {
        let tags = tags.into_iter().map(|tag| Value::from(tag.to_string()));
        Value::Array(tags.collect())
    });
    let probe = proptest::sample::select(vec![Value::from(""), 7_i64.into(), true.into()]);
    let write = prop_oneof![
        2 => text.prop_map(|text| ("content", Value::from(text))),
        1 => tags.prop_map(|tags| ("tags", tags)),
        1 => Just(("DEADLINE", Value::from("<2026-12-31 Thu>"))),
        1 => probe.prop_map(|value| ("Probe", value)),
    ];
    let ops = vec![
        "cycle_task_state",
        "indent",
        "outdent",
        "move_up",
        "move_down",
    ];
    let op = (line(), proptest::sample::select(ops));
    prop_oneof![
        3 => line().prop_map(PageStep::Join),
        3 => (line(), 0..9_usize).prop_map(|(line, at)| PageStep::Split { line, at }),
        2 => line().prop_map(PageStep::Delete),
        3 => (line(), write).prop_map(|(line, (field, value))| PageStep::Write { line, field, value }),
        4 => op.prop_map(|(line, name)| PageStep::Op { line, name }),
        1 => (line(), 1..5_usize).prop_map(|(line, to)| PageStep::Bold { line, to }),
        1 => line().prop_map(|line| PageStep::Child { line, number: 0 }),
        1 => (line(), line()).prop_map(|(line, under)| PageStep::Move { line, under }),
    ]
}

fn walks() -> impl Strategy<Value = Case> {
    let other = proptest::option::weighted(0.25, proptest::sample::select(other_kinds().to_vec()));
    let steps = proptest::collection::vec(any_step(), 1..=8);
    (lines_of_a_file(), other, 0..3_usize, steps).prop_map(|(mut lines, other, at, mut steps)| {
        if let Some((_, other)) = other {
            lines[at] = other;
        }
        for (index, step) in steps.iter_mut().enumerate() {
            if let PageStep::Child { number, .. } = step {
                *number = index;
            }
        }
        Case {
            name: "drawn".into(),
            lines,
            steps,
            expect: Expect::WalksBack,
        }
    })
}

/// One step of `kind`, or a walk, on a drawn page of three lines.
pub fn cases(kind: Kind) -> BoxedStrategy<Case> {
    let case = |lines, step, expect| Case {
        name: "drawn".into(),
        lines,
        steps: vec![step],
        expect,
    };
    if let Kind::Steps = kind {
        return walks().boxed();
    }
    if let Kind::RefusedJoin = kind {
        let other = proptest::sample::select(other_kinds().to_vec());
        return (lines(), other, 1..3_usize, any::<bool>())
            .prop_map(move |(mut lines, (_, other), joined, above)| {
                let (other_line, text_line) = match above {
                    true => (joined - 1, joined),
                    false => (joined, joined - 1),
                };
                lines[other_line] = other;
                let write = PageStep::Write {
                    line: text_line,
                    field: "Note",
                    value: "written before the join".into(),
                };
                case(lines, write, Expect::JoinRefused(joined))
            })
            .boxed();
    }
    if let Kind::Split = kind {
        let foreign = proptest::option::of((0..11_usize, 0..3_usize));
        return (lines_of_a_file(), 0..3_usize, 0..12_usize, foreign)
            .prop_map(move |(lines, line, at, foreign)| {
                let new = match at == 0 || lines[line].content.is_empty() {
                    true => line,
                    false => line + 1,
                };
                let write = |field, value| PageStep::Write {
                    line: new,
                    field,
                    value,
                };
                let expect = match foreign {
                    None => Expect::ThereAndBack,
                    Some((what, other)) => Expect::KeepsForeign(match what {
                        0 => write("content", "the agent's text".into()),
                        1 => write("Probe", 8_i64.into()),
                        2 => write("tags", Value::Array(vec!["agent".into()])),
                        3 => write("collapsed", true.into()),
                        4 => PageStep::Child {
                            line: new,
                            number: 0,
                        },
                        5 => write("widget_only", true.into()),
                        6 => write("block_type", EntityName::new("person").into()),
                        7..=9 => PageStep::Edge {
                            line: new,
                            field: REFERENCES[what - 7],
                            to: (new + 1 + other) % 4,
                        },
                        _ => PageStep::Move {
                            line: new,
                            under: (new + 1 + other) % 4,
                        },
                    }),
                };
                case(lines, PageStep::Split { line, at }, expect)
            })
            .boxed();
    }
    let step = (0..3_usize).prop_map(move |line| match kind {
        Kind::Delete => PageStep::Delete(line),
        Kind::Join => PageStep::Join(line),
        Kind::Split | Kind::RefusedJoin | Kind::Steps => unreachable!("drawn above"),
    });
    let alone = (lines_of_a_file(), step)
        .prop_map(move |(lines, step)| case(lines, step, Expect::ThereAndBack));
    if let Kind::Join = kind {
        let between = lines_of_a_file().prop_map(|lines| Case {
            name: "drawn".into(),
            lines,
            steps: join_between_two_steps(),
            expect: Expect::ThereAndBack,
        });
        return prop_oneof![2 => alone, 1 => between].boxed();
    }
    alone.boxed()
}

/// A join of the second of three lines between two writes of the third.
fn join_between_two_steps() -> Vec<PageStep> {
    let write = |line, value: &str| PageStep::Write {
        line,
        field: "Note",
        value: value.into(),
    };
    vec![write(2, "before"), PageStep::Join(1), write(1, "behind")]
}

/// A task with a tag, a date, a link, bold words, an edge and a property.
fn full(content: &str) -> Block {
    let letters: Vec<char> = content.chars().collect();
    let [bold, linked] = [(0, 2), (3, 5)];
    Block {
        tags: Tags::from(vec!["urgent".to_string()]),
        requires: vec![line_uri(0)],
        properties: HashMap::from([
            ("task_state".into(), "TODO".into()),
            ("DEADLINE".into(), "<2026-12-30 Wed>".into()),
            ("priority".into(), Value::Integer(2)),
            ("Probe".into(), Value::Integer(7)),
        ]),
        marks: Some(vec![
            MarkSpan {
                start: bold.0,
                end: bold.1,
                mark: InlineMark::Bold,
            },
            MarkSpan {
                start: linked.0,
                end: linked.1,
                mark: link("t-widget:aa", letters[linked.0..linked.1].iter().collect()),
            },
        ]),
        ..plain(content)
    }
}

/// The cases that every store runs before the drawn ones.
pub fn examples(kind: Kind) -> Vec<Case> {
    let case = |name: &str, lines: Vec<Block>, steps: Vec<PageStep>, expect: Expect| Case {
        name: name.into(),
        lines,
        steps,
        expect,
    };
    let page = || {
        let points_to_the_task = Block {
            requires: vec![line_uri(1)],
            ..plain("third")
        };
        let first = Block {
            requires: Vec::new(),
            ..full("ab cd first")
        };
        vec![first, full("äb cd task"), points_to_the_task]
    };
    let folded = || Block {
        collapsed: true,
        widget_only: true,
        ..plain("folded")
    };
    let write = |line, field, value| PageStep::Write { line, field, value };
    use Expect::*;
    let mut cases = match kind {
        Kind::RefusedJoin => refused_joins(),
        Kind::Steps => {
            let whole = |content: &str| Block {
                advice_suppressed: vec![line_uri(0)],
                contributes_to: vec![line_uri(0)],
                collapsed: true,
                widget_only: true,
                ..full(content)
            };
            let source = Block {
                content_type: ContentType::Source,
                source_language: Some("python".parse().expect("a language")),
                source_name: Some("a name".into()),
                block_type: Some(EntityName::new("person")),
                ..plain("print(1)")
            };
            let op = |line, name| PageStep::Op { line, name };
            let [.., (_, a_page)] = other_kinds();
            vec![
                case(
                    "the outdent of a page out of a line, between two steps",
                    vec![plain("one"), a_page],
                    vec![
                        write(0, "content", "typed".into()),
                        op(1, "outdent"),
                        op(0, "cycle_task_state"),
                    ],
                    WalksBack,
                ),
                case(
                    "a new line inside a line",
                    vec![plain("one")],
                    vec![PageStep::Child { line: 0, number: 0 }],
                    WalksBack,
                ),
                case(
                    "bold on a picture between two steps that write",
                    vec![
                        plain("one"),
                        Block {
                            content_type: ContentType::Image,
                            ..plain("a.png")
                        },
                    ],
                    vec![
                        write(0, "DEADLINE", "<2026-12-31 Thu>".into()),
                        PageStep::Bold { line: 1, to: 2 },
                        write(0, "Note", "after the bold".into()),
                    ],
                    WalksBack,
                ),
                case(
                    "a line with every field goes by Backspace and by delete",
                    vec![
                        Block {
                            tags: Tags::from(vec!["home".to_string()]),
                            ..plain("one")
                        },
                        whole("ab cd two 😀"),
                        whole("ab cd three"),
                        source.clone(),
                    ],
                    vec![PageStep::Join(1), PageStep::Delete(1), PageStep::Delete(1)],
                    WalksBack,
                ),
                case(
                    "Enter in a source block",
                    vec![source],
                    vec![PageStep::Split { line: 0, at: 5 }],
                    WalksBack,
                ),
                case(
                    "a line split off goes, then the line below it by Backspace",
                    vec![plain("one"), plain("two"), plain("three")],
                    vec![
                        PageStep::Split { line: 1, at: 1 },
                        PageStep::Delete(2),
                        PageStep::Join(2),
                    ],
                    WalksBack,
                ),
                case(
                    "Backspace joins into a deeper line, then into the line it is in",
                    vec![plain("one"), plain("two"), plain("three")],
                    vec![op(1, "indent"), PageStep::Join(1), PageStep::Join(1)],
                    WalksBack,
                ),
                case(
                    "a task with a tag and a property goes by Backspace into its parent",
                    vec![
                        plain("Above"),
                        Block {
                            tags: Tags::from(vec!["kept".to_string()]),
                            properties: HashMap::from([
                                ("task_state".into(), "TODO".into()),
                                ("effort".into(), "large".into()),
                            ]),
                            ..plain("the line")
                        },
                    ],
                    vec![op(1, "indent"), PageStep::Join(1)],
                    WalksBack,
                ),
                case(
                    "Enter in a link, a new text, a date and a state, then moves",
                    page(),
                    vec![
                        PageStep::Split { line: 1, at: 4 },
                        write(2, "content", "typed".into()),
                        write(2, "DEADLINE", "<2026-12-31 Thu>".into()),
                        op(2, "cycle_task_state"),
                        op(2, "move_up"),
                        op(1, "indent"),
                        op(3, "outdent"),
                    ],
                    WalksBack,
                ),
            ]
        }
        Kind::Delete => vec![
            case(
                "another writer deletes the line above",
                vec![plain("one"), plain("two"), plain("three"), plain("four")],
                vec![PageStep::Delete(2)],
                BackWithout(1),
            ),
            case(
                "another writer deletes the line below",
                vec![plain("one"), plain("two"), plain("three"), plain("four")],
                vec![PageStep::Delete(1)],
                BackWithout(1),
            ),
            case("a task", page(), vec![PageStep::Delete(1)], ThereAndBack),
            case(
                "a folded line",
                vec![plain("one"), folded()],
                vec![PageStep::Delete(1)],
                ThereAndBack,
            ),
            case(
                "a line that stands for a person",
                vec![Block {
                    block_type: Some(EntityName::new("person")),
                    ..plain("Ada")
                }],
                vec![PageStep::Delete(0)],
                ThereAndBack,
            ),
        ],
        Kind::Join => vec![
            case(
                "another writer moves the line above away",
                vec![plain("one"), plain("two"), plain("three")],
                vec![write(2, "Probe", 7_i64.into()), PageStep::Join(1)],
                Refused {
                    foreign: PageStep::Move { line: 0, under: 1 },
                    redo: false,
                },
            ),
            case("two tasks", page(), vec![PageStep::Join(1)], ThereAndBack),
            case(
                "a task into the line it is in",
                vec![Block {
                    requires: Vec::new(),
                    ..full("ab cd task")
                }],
                vec![PageStep::Join(0)],
                ThereAndBack,
            ),
            case(
                "a task with a property",
                vec![
                    plain("one"),
                    Block {
                        marks: None,
                        requires: Vec::new(),
                        ..full("ab cd task")
                    },
                ],
                vec![PageStep::Join(1)],
                ThereAndBack,
            ),
            case(
                "a folded line",
                vec![plain("one"), folded()],
                vec![PageStep::Join(1)],
                ThereAndBack,
            ),
            case(
                "another writer changes the text above",
                page(),
                vec![PageStep::Join(1)],
                KeepsForeign(write(0, "content", "the agent's text".into())),
            ),
        ],
        Kind::Split => [
            ("widget_only", write(2, "widget_only", true.into())),
            (
                "block_type",
                write(2, "block_type", EntityName::new("person").into()),
            ),
        ]
        .into_iter()
        .chain(REFERENCES.map(|field| {
            let edge = PageStep::Edge {
                line: 2,
                field,
                to: 0,
            };
            (field.column(), edge)
        }))
        .map(|(field, foreign)| {
            case(
                &format!("another writer writes the {field} of the new line"),
                page(),
                vec![PageStep::Split { line: 1, at: 4 }],
                KeepsForeign(foreign),
            )
        })
        .chain([
            case(
                "another writer moves the first half away before the redo",
                vec![plain("one"), plain("two"), plain("three")],
                vec![
                    write(2, "Probe", 7_i64.into()),
                    PageStep::Split { line: 1, at: 1 },
                ],
                Refused {
                    foreign: PageStep::Move { line: 1, under: 0 },
                    redo: true,
                },
            ),
            case(
                "in a link of a task",
                page(),
                vec![PageStep::Split { line: 1, at: 4 }],
                ThereAndBack,
            ),
            case(
                "a link typed into the empty first half, then split (#2517)",
                vec![plain("c1")],
                vec![
                    PageStep::Split { line: 0, at: 0 },
                    write(0, "content", "[[t-widget:aa]]".into()),
                    PageStep::Split { line: 0, at: 2 },
                ],
                ThereAndBack,
            ),
            case(
                "the new line becomes a task",
                vec![plain("one TODO two")],
                vec![PageStep::Split { line: 0, at: 3 }],
                ThereAndBack,
            ),
            case(
                "the new line becomes a task with a link",
                vec![Block {
                    marks: Some(vec![MarkSpan {
                        start: 9,
                        end: 12,
                        mark: link("t-widget:aa", "two".into()),
                    }]),
                    ..plain("one TODO two")
                }],
                vec![PageStep::Split { line: 0, at: 3 }],
                ThereAndBack,
            ),
            case(
                "another writer changes the new line",
                page(),
                vec![PageStep::Split { line: 1, at: 4 }],
                KeepsForeign(write(2, "content", "the agent's text".into())),
            ),
            case(
                "another writer gives the new line a property",
                page(),
                vec![PageStep::Split { line: 1, at: 4 }],
                KeepsForeign(write(2, "Probe", 7_i64.into())),
            ),
            case(
                "another writer puts a line into the new line",
                page(),
                vec![PageStep::Split { line: 1, at: 4 }],
                KeepsForeign(PageStep::Child { line: 2, number: 0 }),
            ),
            case(
                "another writer moves the new line into the line above the split",
                page(),
                vec![PageStep::Split { line: 1, at: 4 }],
                KeepsForeign(PageStep::Move { line: 2, under: 0 }),
            ),
            case(
                "another writer moves the new line into its first half",
                page(),
                vec![PageStep::Split { line: 1, at: 4 }],
                KeepsForeign(PageStep::Move { line: 2, under: 1 }),
            ),
            case(
                "another writer moves the new line below the next one",
                page(),
                vec![PageStep::Split { line: 1, at: 4 }],
                TakesForeignAlong(PageStep::Op {
                    line: 2,
                    name: "move_down",
                }),
            ),
        ])
        .collect(),
    };
    cases.extend(task_word_examples(kind));
    cases.extend(file_examples(kind));
    cases
}

/// Lines with blanks at the ends of their text, which only a file brings into a
/// store without Loro.
fn file_examples(kind: Kind) -> Vec<Case> {
    let lines = || {
        vec![
            plain("one\nupper "),
            plain("title\nwords \nlast "),
            plain("three"),
        ]
    };
    let source = Block {
        content_type: ContentType::Source,
        source_language: Some("python".parse().expect("a language")),
        ..plain("  if a: \n    b ")
    };
    let split = PageStep::Split { line: 1, at: 3 };
    let case = |name: &str, lines, steps, expect| Case {
        name: format!("from a file: {name}"),
        lines,
        steps,
        expect,
    };
    use Expect::*;
    match kind {
        Kind::Delete => vec![case(
            "a line",
            lines(),
            vec![PageStep::Delete(1)],
            ThereAndBack,
        )],
        Kind::Join => vec![
            case("two texts", lines(), vec![PageStep::Join(1)], ThereAndBack),
            case(
                "two texts between two steps",
                lines(),
                join_between_two_steps(),
                ThereAndBack,
            ),
            case(
                "a text below a text without a blank",
                vec![plain("one"), plain("title\nwords \nlast ")],
                vec![PageStep::Join(1)],
                ThereAndBack,
            ),
        ],
        Kind::Split => vec![
            case("in the title", lines(), vec![split], ThereAndBack),
            case(
                "in a source block",
                vec![source],
                vec![PageStep::Split { line: 0, at: 8 }],
                ThereAndBack,
            ),
        ],
        Kind::Steps => vec![
            case(
                "Enter, then Backspace in the new line",
                lines(),
                vec![split, PageStep::Join(2)],
                WalksBack,
            ),
            case(
                "a typed text",
                lines(),
                vec![PageStep::Write {
                    line: 1,
                    field: "content",
                    value: "typed".into(),
                }],
                WalksBack,
            ),
        ],
        Kind::RefusedJoin => Vec::new(),
    }
}

/// A text with a task word in front, in lines of any state.
fn task_word_examples(kind: Kind) -> Vec<Case> {
    let split = |at| PageStep::Split { line: 1, at };
    let steps = match kind {
        Kind::Delete => vec![PageStep::Delete(1)],
        // Into a line of text, and with a line of text.
        Kind::Join => vec![PageStep::Join(1), PageStep::Join(2)],
        // In the task word, behind it and in the rest.
        Kind::Split => vec![split(0), split(2), split(5), split(8)],
        Kind::Steps => vec![PageStep::Write {
            line: 0,
            field: "content",
            value: "TODO pasted".into(),
        }],
        Kind::RefusedJoin => Vec::new(),
    };
    let states = [None, Some("TODO"), Some("DOING")];
    let cases = states.into_iter().flat_map(|state| {
        let mut task = full("TODO ab cd");
        task.properties.remove("task_state");
        if let Some(state) = state {
            task.properties.insert("task_state".into(), state.into());
        }
        steps.iter().map(move |step| Case {
            name: format!("{step:?}, a task word in front, state {state:?}"),
            lines: match step {
                PageStep::Write { .. } => vec![Block {
                    requires: Vec::new(),
                    content: "ab cd".into(),
                    ..task.clone()
                }],
                _ => vec![plain("one"), task.clone(), plain("three")],
            },
            steps: vec![step.clone()],
            expect: Expect::ThereAndBack,
        })
    });
    cases.collect()
}

fn writes_to_the_new_line(field: &str, foreign: PageStep) -> Case {
    Case {
        name: format!("another writer writes the {field} of the new line"),
        lines: vec![plain("one two")],
        steps: vec![PageStep::Split { line: 0, at: 3 }],
        expect: Expect::KeepsForeign(foreign),
    }
}

/// Another writer writes a field of the new line that only the SQL store
/// changes by a write of one field.
pub fn sql_field_examples() -> Vec<Case> {
    let bold = holon_api::marks_to_json(&[MarkSpan {
        start: 0,
        end: 2,
        mark: InlineMark::Bold,
    }]);
    [
        ("content_type", "source".into()),
        ("source_language", "python".into()),
        ("source_name", "a name".into()),
        ("marks", bold.into()),
    ]
    .map(|(field, value)| {
        let line = 1;
        writes_to_the_new_line(field, PageStep::Write { line, field, value })
    })
    .into()
}

/// The same with the operation that only the Loro store has.
pub fn loro_field_examples() -> Vec<Case> {
    vec![writes_to_the_new_line(
        "marks",
        PageStep::Bold { line: 1, to: 2 },
    )]
}

/// A line of each kind that Backspace does not join.
fn other_kinds() -> [(&'static str, Block); 4] {
    let typed = Block {
        block_type: Some(EntityName::new("person")),
        ..plain("Ada")
    };
    let picture = Block {
        content_type: ContentType::Image,
        ..plain("a.png")
    };
    let source = Block {
        content_type: ContentType::Source,
        source_language: Some("python".parse().expect("a language")),
        ..plain("print(1)")
    };
    let page = Block {
        tags: Tags::from(vec!["Page".to_string()]),
        ..plain("A page")
    };
    [
        ("a typed line", typed),
        ("a picture", picture),
        ("a source block", source),
        ("a page", page),
    ]
}

/// A line of another kind above or below a line of text.
fn refused_joins() -> Vec<Case> {
    other_kinds()
        .into_iter()
        .flat_map(|(name, other)| {
            [
                (format!("{name} above"), vec![other.clone(), plain("text")]),
                (format!("{name} below"), vec![plain("text"), other]),
            ]
        })
        .map(|(name, lines)| Case {
            name,
            lines,
            steps: Vec::new(),
            expect: Expect::JoinRefused(1),
        })
        .collect()
}

/// Backspace at the start of a line that has lines below it.
#[derive(Clone, Debug)]
pub struct JoinWithLinesBelow {
    /// Lines below the upper line.
    pub above: usize,
    /// The upper line hides its lines and takes the text; unfolded, the last
    /// line below it does.
    pub folded: bool,
    /// Lines below the line that is joined.
    pub below: usize,
    pub texts: [String; 2],
}

/// The page of a [`JoinWithLinesBelow`].
pub struct JoinPage {
    /// The line that takes the text.
    pub target: EntityUri,
    pub joined: EntityUri,
    pub below: Vec<EntityUri>,
    pub before: Page,
    pub after: Page,
}

pub fn joins_with_lines_below() -> impl Strategy<Value = JoinWithLinesBelow> {
    (0..3_usize, any::<bool>(), 1..5_usize, [prose(), prose()]).prop_map(
        |(above, folded, below, texts)| JoinWithLinesBelow {
            above,
            folded,
            below,
            texts,
        },
    )
}

impl JoinWithLinesBelow {
    /// `number` is new for each case of an engine.
    pub async fn write(
        &self,
        engine: &BackendEngine,
        above: &str,
        number: usize,
        read: impl AsyncFn(&EntityUri) -> Page,
    ) -> JoinPage {
        let root = EntityUri::block(&format!("joinpage{number}"));
        let upper = Block {
            collapsed: self.folded,
            ..plain(&self.texts[0])
        };
        let lines = [upper, plain(&self.texts[1])];
        let page = write_page(engine, above, &root, &lines, &read).await;
        for (parent, count) in [(&page[0][1].id, self.above), (&page[0][2].id, self.below)] {
            let id = |n: usize| Value::from(format!("{parent}-{n}"));
            for n in 0..count {
                let mut create = params(vec![
                    ("id", id(n)),
                    ("parent_id", parent.to_string().into()),
                    ("content", format!("inside {n}").into()),
                ]);
                if n > 0 {
                    create.insert("after_block_id".into(), id(n - 1));
                }
                op(engine, "create", create, OpOrigin::Sync).await;
            }
        }
        let before = read(&root).await;
        let target_at = match self.folded || self.above == 0 {
            true => 1,
            false => 2 + self.above,
        };
        let line = |at: usize| before[0][at].id.clone();
        let (target, joined) = (line(target_at), line(2));
        let mut after = before.clone();
        for copy in &mut after {
            assert_eq!(copy.len(), 3 + self.above + self.below, "{copy:?}");
            let text = copy[2].content.clone();
            copy[target_at].content += &text;
            for moved in &mut copy[3 + self.above..] {
                moved.parent_id = target.clone();
            }
            copy.remove(2);
        }
        JoinPage {
            below: (3 + self.above..before[0].len()).map(line).collect(),
            target,
            joined,
            before,
            after,
        }
    }
}

impl JoinPage {
    pub async fn join(&self, engine: &BackendEngine) -> anyhow::Result<()> {
        let joined = self.joined.to_string();
        let join = params(vec![("id", joined.into()), ("position", 0_i64.into())]);
        try_op(engine, "join_block", join, OpOrigin::User).await
    }

    pub fn is_as_before(&self, actual: &Page) -> Result<(), TestCaseError> {
        same(&self.before, actual, "a join that was refused".into())
    }

    pub fn is_joined(&self, actual: &Page) -> Result<(), TestCaseError> {
        same(&self.after, actual, "a join".into())
    }
}

/// Enter inside the text of the second of three lines, so that the split writes
/// both the text that stays and the new line.
#[derive(Clone, Debug)]
pub struct SplitInsideAText {
    lines: Vec<Block>,
    at: usize,
}

/// The page of a [`SplitInsideAText`].
pub struct SplitPage {
    pub line: EntityUri,
    pub before: Page,
    split: PageStep,
}

pub fn splits_inside_a_text() -> impl Strategy<Value = SplitInsideAText> {
    let text = "[a-zä😀]{2,6}";
    (lines(), text, any::<proptest::sample::Index>()).prop_map(|(mut lines, text, at)| {
        let at = 1 + at.index(text.chars().count() - 1);
        lines[1].marks = None;
        lines[1].content = text;
        SplitInsideAText { lines, at }
    })
}

impl SplitInsideAText {
    /// `number` is new for each case of an engine.
    pub async fn write(
        &self,
        engine: &BackendEngine,
        above: &str,
        number: usize,
        read: impl AsyncFn(&EntityUri) -> Page,
    ) -> SplitPage {
        let root = EntityUri::block(&format!("splitpage{number}"));
        let before = write_page(engine, above, &root, &self.lines, &read).await;
        SplitPage {
            line: before[0][2].id.clone(),
            before,
            split: PageStep::Split {
                line: 1,
                at: self.at,
            },
        }
    }
}

impl SplitPage {
    pub async fn split(&self, engine: &BackendEngine) -> anyhow::Result<()> {
        take(engine, &self.before, &self.split, OpOrigin::User).await
    }

    pub fn is_as_before(&self, actual: &Page) -> Result<(), TestCaseError> {
        same(&self.before, actual, "a split that is not there".into())
    }

    pub fn is_split(&self, actual: &Page) -> Result<(), TestCaseError> {
        wrote_the_texts(&self.split, &self.before, actual)
    }
}

/// A page that a window shows, and one step that a key takes in it.
pub fn key_cases() -> impl Strategy<Value = Case> {
    let shown = (lines(), prose()).prop_map(|(mut lines, tail)| {
        for line in &mut lines {
            line.collapsed = false;
            line.widget_only = false;
            // shortcut: no task word in front of a text; the editor reads such
            // a text as the source of a task, which no window case models yet.
            if holon_org_format::could_converge(&line.content) {
                line.content = line.content.to_lowercase();
                line.marks = None;
            }
        }
        // The caret steps by letters, and a mark can have signs of its own.
        lines[1].content += &tail;
        (lines, tail.chars().count())
    });
    (shown, any::<bool>(), any::<proptest::sample::Index>()).prop_map(
        |((mut lines, tail), backspace, left)| {
            let step = match backspace {
                true => PageStep::Join(1),
                false => {
                    with_marks_the_editor_reads(&mut lines[1]);
                    PageStep::Split {
                        line: 1,
                        at: lines[1].content.chars().count() - left.index(tail + 1),
                    }
                }
            };
            key_case("drawn", lines, step)
        },
    )
}

/// Leaves out the marks with which Enter goes wrong before a split starts:
/// - A link: a click in a short line opens the link menu, which takes Enter.
/// - Bold on a part of a word: the editor shows `*a*b`, reads it back as no
///   bold, and Enter cuts two signs too late.
fn with_marks_the_editor_reads(line: &mut Block) {
    let letters: Vec<char> = line.content.chars().collect();
    let blank = |at: usize| letters.get(at).is_none_or(|letter| *letter == ' ');
    if let Some(marks) = &mut line.marks {
        marks.retain(|m| {
            let word_before = m.start > 0 && !blank(m.start - 1);
            m.mark == InlineMark::Bold
                && !word_before
                && !blank(m.start)
                && !blank(m.end - 1)
                && blank(m.end)
        });
    }
    line.marks.take_if(|marks| marks.is_empty());
}

fn key_case(name: &str, lines: Vec<Block>, step: PageStep) -> Case {
    Case {
        name: name.into(),
        lines,
        steps: vec![step],
        expect: Expect::ThereAndBack,
    }
}

/// Backspace whose redo a store without Loro refuses.
pub fn join_below_a_blank_of_a_file() -> Case {
    let lines = vec![plain("one\nupper "), plain("two"), plain("three")];
    key_case(
        "Backspace below a blank of a file",
        lines,
        PageStep::Join(1),
    )
}

/// Each key in a task that holds something in each field that a window shows,
/// and Enter in lines that hold less.
pub fn key_examples() -> [Case; 4] {
    let page = |line| vec![plain("one"), line, plain("three")];
    let task = || full("ab cd two 😀");
    let split = |at| PageStep::Split { line: 1, at };
    let without_marks = Block {
        marks: None,
        ..task()
    };
    [
        key_case("Enter in a line", page(plain("two")), split(1)),
        key_case(
            "Enter in a task without marks",
            page(without_marks),
            split(8),
        ),
        key_case(
            "Backspace at the start of a task",
            page(task()),
            PageStep::Join(1),
        ),
        // Long enough that the click does not open the link menu, see
        // `with_marks_the_editor_reads`.
        key_case(
            "Enter in a task with a link",
            page(full("ab cd and a long line of text two 😀")),
            split(32),
        ),
    ]
}
