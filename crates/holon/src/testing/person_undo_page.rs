//! The undo of a step that takes a line away or makes one (Backspace at the
//! start of a line, Enter, delete) gives the page back equal in every field,
//! and the redo gives the page after the step. Generator, fixed cases and run;
//! each block store runs them with its own engine and its own read of a page.
//!
//! The page as it was read before a step is the model: nothing here says what a
//! step does, only that undo and redo lead to pages that were there.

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
use holon_core::JoinRefused;
use holon_core::storage::types::StorageEntity;
use proptest::prelude::*;

use crate::api::backend_engine::BackendEngine;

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
    /// A new line inside `line`.
    Child(usize),
    /// `line` becomes the first line inside `under`.
    Move {
        line: usize,
        under: usize,
    },
}

#[derive(Clone, Debug)]
pub enum Expect {
    /// Each undo and each redo gives the page from before or after its step.
    ThereAndBack,
    /// Another writer does this after the steps; the undo then writes nothing
    /// and says so.
    KeepsForeign(PageStep),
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

/// The step that a test is about.
#[derive(Clone, Copy, Debug)]
pub enum Kind {
    Delete,
    Join,
    Split,
    /// A join of a line of text and a line of another kind.
    RefusedJoin,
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

async fn set(engine: &BackendEngine, id: &EntityUri, field: &str, value: Value, origin: OpOrigin) {
    let write = params(vec![
        ("id", id.to_string().into()),
        ("field", field.into()),
        ("value", value),
    ]);
    op(engine, "set_field", write, origin).await;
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
        op(engine, "create", create, OpOrigin::Sync).await;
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
    let page = read(root).await;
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
            assert_eq!(fields(stored), fields(&expected), "copy {copy} as drawn");
        }
    }
    page
}

async fn take(engine: &BackendEngine, page: &Page, step: &PageStep, origin: OpOrigin) {
    let at = |line: usize| &page[0][line + 1];
    let id = |line: usize| ("id", Value::from(at(line).id.to_string()));
    match step {
        PageStep::Join(line) => join(engine, page, *line).await.expect("a join"),
        PageStep::Split { line, at: letter } => {
            let content = &at(*line).content;
            let byte = content
                .char_indices()
                .nth(*letter)
                .map_or(content.len(), |(byte, _)| byte);
            let split = params(vec![id(*line), ("position", (byte as i64).into())]);
            op(engine, "split_block", split, origin).await
        }
        PageStep::Delete(line) => op(engine, "delete", params(vec![id(*line)]), origin).await,
        PageStep::Write { line, field, value } => {
            set(engine, &at(*line).id, field, value.clone(), origin).await
        }
        PageStep::Child(line) => {
            let parent = &at(*line).id;
            let create = params(vec![
                ("id", format!("{parent}-child").into()),
                ("parent_id", parent.to_string().into()),
                ("content", "a line of another writer".into()),
            ]);
            op(engine, "create", create, origin).await
        }
        PageStep::Move { line, under } => {
            let under = Value::from(at(*under).id.to_string());
            let to = params(vec![id(*line), ("parent_id", under)]);
            op(engine, "move_block", to, origin).await
        }
    }
}

fn same(expected: &Page, actual: &Page, when: String) -> Result<(), TestCaseError> {
    let differences = differences(expected, actual);
    if differences.is_empty() {
        return Ok(());
    }
    Err(TestCaseError::fail(format!(
        "{when}\n    {}",
        differences.join("\n    ")
    )))
}

/// Runs `case` on a new page below `above`. `number` is new for each case of an
/// engine; `read` gives the page with its root line first.
pub async fn undo_gives_the_page_back(
    engine: &BackendEngine,
    above: &str,
    number: usize,
    read: impl AsyncFn(&EntityUri) -> Page,
    case: &Case,
) -> Result<(), TestCaseError> {
    let root = EntityUri::block(&format!("page{number}"));
    let mut pages = vec![write_page(engine, above, &root, &case.lines, &read).await];
    for step in &case.steps {
        take(engine, pages.last().expect("a page"), step, OpOrigin::User).await;
        pages.push(read(&root).await);
    }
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
        Expect::KeepsForeign(foreign) => {
            let agent = OpOrigin::Agent {
                session_id: "s".into(),
                tool_call_id: "t".into(),
            };
            take(engine, last, foreign, agent).await;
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
        Expect::ThereAndBack => {}
    }
    for (k, step) in case.steps.iter().enumerate() {
        prop_assert!(
            !differences(&pages[k], &pages[k + 1]).is_empty(),
            "step {k} {step:?} writes nothing"
        );
    }
    for (k, step) in case.steps.iter().enumerate().rev() {
        let outcome = engine.undo().await;
        same(
            &pages[k],
            &read(&root).await,
            format!("undo of step {k} {step:?} answered {outcome:?}"),
        )?;
        prop_assert!(matches!(outcome, Ok(UndoOutcome::Applied)), "{outcome:?}");
    }
    for (k, step) in case.steps.iter().enumerate() {
        let outcome = engine.redo().await;
        same(
            &pages[k + 1],
            &read(&root).await,
            format!("redo of step {k} {step:?} answered {outcome:?}"),
        )?;
        prop_assert!(matches!(outcome, Ok(UndoOutcome::Applied)), "{outcome:?}");
    }
    Ok(())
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

fn text() -> impl Strategy<Value = String> {
    prop_oneof![
        1 => Just(String::new()),
        6 => "[a-zä]([a-zä ]{0,6}[a-zä])?",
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
    ]);
    let deadline = proptest::option::of(Just("<2026-12-30 Wed>"));
    (
        text(),
        mark,
        [edges(), edges(), edges()],
        proptest::collection::vec(proptest::sample::select(vec!["urgent", "home"]), 0..3),
        (state, deadline, free),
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
                let (state, deadline, free) = bag;
                let properties = [
                    ("task_state", state.map(Value::from)),
                    ("DEADLINE", deadline.map(Value::from)),
                    ("Probe", free),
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

/// One step of `kind` on a drawn page of three lines.
pub fn cases(kind: Kind) -> BoxedStrategy<Case> {
    let case = |lines, step, expect| Case {
        name: "drawn".into(),
        lines,
        steps: vec![step],
        expect,
    };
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
        let foreign = proptest::option::of((0..4_usize, 0..3_usize));
        return (lines(), 0..3_usize, 0..9_usize, foreign)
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
                        2 => PageStep::Child(new),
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
        Kind::Split | Kind::RefusedJoin => unreachable!("drawn above"),
    });
    (lines(), step)
        .prop_map(move |(lines, step)| case(lines, step, Expect::ThereAndBack))
        .boxed()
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
    match kind {
        Kind::RefusedJoin => refused_joins(),
        Kind::Delete => vec![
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
        Kind::Split => vec![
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
                KeepsForeign(PageStep::Child(2)),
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
        ],
    }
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
    (0..3_usize, any::<bool>(), 1..5_usize, [text(), text()]).prop_map(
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
