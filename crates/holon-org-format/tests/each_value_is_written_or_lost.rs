//! For each block of a page, each field and each property either reads back
//! equal from the written text or stands in the loss list with its exact
//! value; a value that reads back is no loss.

use std::collections::BTreeSet;
use std::path::Path;

use holon_api::EntityUri;
use holon_api::Priority;
use holon_api::RenderLoss;
use holon_api::Tags;
use holon_api::Value;
use holon_api::block::Block;
use holon_api::types::EntityName;
use holon_api::types::Timestamp;
use holon_block_roundtrip_testing::valid_identifier;
use holon_block_roundtrip_testing::valid_tag;
use holon_block_roundtrip_testing::valid_timestamp;
use holon_org_format::AuthoredKey;
use holon_org_format::OrgBlockExt;
use holon_org_format::OrgRenderer;
use holon_org_format::org_props;
use holon_org_format::parse_org_file;
use proptest::prelude::*;

use crate::drawer_value_codec_pbt::drawer_names;
use crate::drawer_value_codec_pbt::file_key;
use crate::drawer_value_codec_pbt::header_names;
use crate::drawer_value_codec_pbt::value;

const FILE: &str = "/vault/p.org";
const PAGE: &str = "#+ID: p\n[[file:b.png]]\n* K\n:PROPERTIES:\n:ID: k\n:END:\n\
                    #+BEGIN_SRC rust :id s\nx\n#+END_SRC\n[[file:a.png]]\n";
/// A text, a source, an image and the page block of [`PAGE`].
const BLOCKS: [&str; 4] = ["k", "s", "k::img::0", "p"];
/// The names Holon itself gives a property of a block that a file can show.
const OWN: [&str; 12] = [
    "priority",
    "PRIORITY",
    "scheduled",
    "SCHEDULED",
    "deadline",
    "DEADLINE",
    "task_state",
    "TODO",
    "TAGS",
    "COLLAPSED",
    "WIDGET_ONLY",
    "_source_results",
];

#[derive(Debug, Clone)]
enum Set {
    Property(String, Value),
    Tags(Vec<String>),
    Requires(Vec<String>),
    AdviceSuppressed(Vec<String>),
    ContributesTo(Vec<String>),
    Collapsed,
    WidgetOnly,
    BlockType,
    Id(String),
    Content(String),
    SourceName(String),
    Language(String),
}

fn ids(names: &[String]) -> Vec<EntityUri> {
    names.iter().map(|n| EntityUri::block(n)).collect()
}

impl Set {
    fn on(&self, block: &mut Block) {
        match self.clone() {
            Set::Property(key, value) => block.set_property(&key, value),
            Set::Tags(tags) => block.set_tags(Tags::from(tags)),
            Set::Requires(names) => block.requires = ids(&names),
            Set::AdviceSuppressed(names) => block.advice_suppressed = ids(&names),
            Set::ContributesTo(names) => block.contributes_to = ids(&names),
            Set::Collapsed => block.collapsed = true,
            Set::WidgetOnly => block.widget_only = true,
            Set::BlockType => block.block_type = Some(EntityName::Named("person".into())),
            Set::Id(id) => block.id = EntityUri::block(&id),
            Set::Content(content) => block.content = content,
            Set::SourceName(name) => block.source_name = Some(name),
            Set::Language(name) => {
                block.source_language = Some(name.parse().expect("each name is a language"))
            }
        }
    }
}

fn read(text: &str) -> Vec<Block> {
    let parsed = parse_org_file(
        Path::new(FILE),
        text,
        &EntityUri::no_parent(),
        Path::new("/vault"),
    )
    .unwrap_or_else(|e| panic!("parse of {text:?} failed: {e:#}"));
    let mut blocks = vec![parsed.document];
    blocks.extend(parsed.blocks);
    blocks
}

fn property_text(value: &Value) -> String {
    match value {
        Value::Array(_) | Value::Object(_) => value.to_json_string().expect("a finite value"),
        _ => value.to_display_string(),
    }
}

/// The property, under its name or as the typed value the name stands for.
fn property_reads_back(key: &str, value: &Value, read: &Block) -> bool {
    let text = value.as_string();
    let time = || text.and_then(|t| Timestamp::parse(t).ok());
    read.properties.get(key) == Some(value)
        || match key {
            "PRIORITY" => {
                Priority::try_from(value.clone()).is_ok_and(|p| read.priority() == Some(p))
            }
            "SCHEDULED" | org_props::SCHEDULED => {
                time().is_some_and(|t| read.scheduled() == Some(t))
            }
            "DEADLINE" | org_props::DEADLINE => time().is_some_and(|t| read.deadline() == Some(t)),
            "TODO" => read.properties.get(org_props::TASK_STATE) == Some(value),
            "TAGS" => text.is_some_and(|t| Tags::from_csv(t) == read.tags),
            _ => false,
        }
}

/// Each field and property of `stored`: its name in the store and in a file,
/// its exact text, and whether `read` has it. The pattern names every field, so
/// a new one does not compile until it is judged here.
fn judged(stored: &Block, read: &Block) -> Vec<(String, String, bool)> {
    let Block {
        id: _,
        // The place in the page.
        parent_id: _,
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
        // The times of the store row, no value of the person.
        created_at: _,
        updated_at: _,
    } = stored;
    let set = |ids: &[EntityUri]| ids.iter().cloned().collect::<BTreeSet<_>>();
    let list = |ids: &[EntityUri]| serde_json::to_string(ids).expect("ids serialize");
    let mut out: Vec<(String, String, bool)> = vec![
        ("tags".into(), tags.to_csv(), *tags == read.tags),
        (
            "requires".into(),
            list(requires),
            set(requires) == set(&read.requires),
        ),
        (
            "advice_suppressed".into(),
            list(advice_suppressed),
            set(advice_suppressed) == set(&read.advice_suppressed),
        ),
        (
            "contributes_to".into(),
            list(contributes_to),
            set(contributes_to) == set(&read.contributes_to),
        ),
        ("content".into(), content.clone(), *content == read.content),
        (
            "content_type".into(),
            format!("{content_type:?}"),
            *content_type == read.content_type,
        ),
        (
            "source_language".into(),
            source_language
                .as_ref()
                .map(|l| l.to_string())
                .unwrap_or_default(),
            *source_language == read.source_language,
        ),
        (
            "source_name".into(),
            source_name.clone().unwrap_or_default(),
            *source_name == read.source_name,
        ),
        (
            "marks".into(),
            serde_json::to_string(marks.as_deref().unwrap_or(&[])).expect("marks serialize"),
            marks.as_deref().unwrap_or(&[]) == read.marks.as_deref().unwrap_or(&[]),
        ),
        (
            "collapsed".into(),
            collapsed.to_string(),
            *collapsed == read.collapsed,
        ),
        (
            "widget_only".into(),
            widget_only.to_string(),
            *widget_only == read.widget_only,
        ),
        (
            "block_type".into(),
            block_type
                .as_ref()
                .map(|t| t.to_string())
                .unwrap_or_default(),
            *block_type == read.block_type,
        ),
    ];
    for (key, value) in properties {
        // Facts about the text of the file and the place in the page; the id is
        // judged by itself.
        let layout = (key == "ID" && value.as_string() == Some(stored.id.id()))
            || org_props::PARSER_CARRIERS.contains(&key.as_str())
            || [org_props::LEVEL, org_props::SEQUENCE].contains(&key.as_str());
        if !layout && !value.is_null() {
            let held = property_reads_back(key, value, read);
            out.push((key.clone(), property_text(value), held));
        }
    }
    out
}

/// What is wrong with the write of [`PAGE`] after `sets` on its block `id`.
/// `None`: the renderer refused the page by an error.
fn wrong(id: &str, sets: &[Set]) -> Option<Vec<String>> {
    let mut blocks = read(PAGE);
    let block = blocks.iter_mut().find(|b| b.id.id() == id);
    let block = block.unwrap_or_else(|| panic!("the page has the block {id}"));
    for set in sets {
        set.on(block);
    }
    let rendered =
        OrgRenderer::render_document(&blocks[0], &blocks[1..], Path::new(FILE), &blocks[0].id)
            .ok()?;
    let back = read(&rendered.text);
    let mut wrong = Vec::new();
    for stored in &blocks {
        // A block that the text does not name can still have its content there.
        let named = back.iter().find(|b| b.id == stored.id);
        let content = back
            .iter()
            .any(|b| (&b.content, b.content_type) == (&stored.content, stored.content_type));
        let unnamed = Block {
            content: if content {
                stored.content.clone()
            } else {
                String::new()
            },
            content_type: stored.content_type,
            ..Block::default()
        };
        let id = (
            "id".to_string(),
            stored.id.id().to_string(),
            named.is_some(),
        );
        for (name, text, held) in judged(stored, named.unwrap_or(&unnamed))
            .into_iter()
            .chain([id])
        {
            let of_it: Vec<&RenderLoss> = (rendered.losses.iter())
                .filter(|l| l.block == stored.id && l.field == name)
                .collect();
            let state = match (held, of_it.is_empty()) {
                (false, true) => "SILENT",
                (false, false) if of_it.iter().all(|l| l.value != text) => "WRONG VALUE",
                (true, false) => "FALSE LOSS",
                _ => continue,
            };
            wrong.push(format!(
                "{state} {}: {name} {text:?}, losses {of_it:?}",
                stored.id
            ));
        }
    }
    Some(wrong)
}

/// Each kind of block with each field, each of Holon's own names and one other
/// name, each with a text, a usable value and values that are no text.
fn fixed() -> Vec<(&'static str, Vec<Set>)> {
    let date = "<2024-01-15 Mon>";
    let word = || vec!["w".to_string()];
    let mut sets = vec![
        vec![],
        vec![Set::Tags(word())],
        vec![Set::Requires(word())],
        vec![Set::AdviceSuppressed(word())],
        vec![Set::ContributesTo(word())],
        vec![Set::Collapsed],
        vec![Set::WidgetOnly],
        // Both spellings, and the text can hold only one of the values.
        vec![
            Set::Property("priority".into(), Value::Integer(1)),
            Set::Property("PRIORITY".into(), "B".into()),
        ],
        vec![
            Set::Property("scheduled".into(), date.into()),
            Set::Property("SCHEDULED".into(), "<2024-12-31 Tue 09:30>".into()),
        ],
        vec![
            Set::Property("task_state".into(), "TODO".into()),
            Set::Property("TODO".into(), "DONE".into()),
        ],
        vec![Set::Tags(word()), Set::Property("TAGS".into(), "v".into())],
    ];
    for key in OWN.into_iter().chain(["zz"]) {
        for value in [
            Value::String("v".into()),
            Value::String("A".into()),
            Value::String("TODO".into()),
            date.into(),
            Value::Integer(1),
            Value::Boolean(true),
            Value::Array(vec!["v".into()]),
        ] {
            sets.push(vec![Set::Property(key.into(), value)]);
        }
    }
    sets.push(vec![Set::BlockType]);
    let own = [
        ("k::img::0", vec![Set::Id("other".into())]),
        ("k::img::0", vec![Set::Content("a]].png".into())]),
        // No path of an image: a file reads the line as text of the block
        // above.
        ("k::img::0", vec![Set::Content("a.txt".into())]),
        ("p::img::0", vec![Set::Content("a.txt".into())]),
        // A property that a file names like the field beside it.
        (
            "k::img::0",
            vec![
                Set::Tags(word()),
                Set::Property("\\tags".into(), "v".into()),
            ],
        ),
        ("k", vec![Set::Property("\\id".into(), "v".into())]),
        ("s", vec![Set::Property("\\id".into(), "v".into())]),
        // A line break in the tags ends the headline, so its drawer is no
        // drawer.
        ("k", vec![Set::Property("TAGS".into(), "v\n:w".into())]),
        ("s", vec![Set::SourceName(" n ".into())]),
        ("s", vec![Set::Language("c d".into())]),
    ];
    BLOCKS
        .into_iter()
        .flat_map(|id| sets.iter().map(move |s| (id, s.clone())))
        .chain(own)
        .collect()
}

fn any_value() -> impl Strategy<Value = Value> {
    prop_oneof![
        4 => value().prop_map(Value::String),
        1 => valid_timestamp().prop_map(Value::String),
        1 => prop::sample::select(vec!["A", "B", "TODO", "DONE"]).prop_map(Value::from),
        1 => (-1i64..5).prop_map(Value::Integer),
        1 => any::<bool>().prop_map(Value::Boolean),
        1 => (-9i32..9).prop_map(|n| Value::Float(f64::from(n) / 2.0)),
        1 => value().prop_map(|v| Value::Array(vec![Value::String(v), Value::Integer(1)])),
        1 => value().prop_map(|v| Value::Object([("a".to_string(), Value::String(v))].into())),
        1 => Just(Value::DateTime("2026-07-04T00:00:00Z".into())),
        1 => Just(Value::Null),
    ]
}

/// A set on the block `id`. The names that a carrier gives to a typed field are
/// drawn as that field.
fn any_set(id: &'static str) -> impl Strategy<Value = Set> {
    let names = if id == "s" {
        header_names()
    } else {
        drawer_names()
    };
    let authored = prop_oneof![
        2 => file_key(),
        1 => prop::sample::select(names).prop_map(str::to_string),
    ]
    .prop_filter("an `ID` names the block itself", |k| k != "ID")
    .prop_map(|k| AuthoredKey::new(&k).property());
    let key = prop_oneof![
        1 => authored,
        1 => prop::sample::select(OWN.to_vec()).prop_map(str::to_string),
    ];
    let some_ids = || prop::collection::vec(valid_identifier(), 1..3);
    prop_oneof![
        6 => (key, any_value()).prop_map(|(k, v)| Set::Property(k, v)),
        1 => prop::collection::vec(valid_tag(), 1..3).prop_map(Set::Tags),
        1 => some_ids().prop_map(Set::Requires),
        1 => some_ids().prop_map(Set::AdviceSuppressed),
        1 => some_ids().prop_map(Set::ContributesTo),
        1 => Just(Set::Collapsed),
        1 => Just(Set::WidgetOnly),
        1 => Just(Set::BlockType),
        // A path that is one of an image, or not.
        u32::from(id == "k::img::0") => "[a-z]{1,3}[.](png|txt)".prop_map(Set::Content),
    ]
}

#[test]
fn each_value_of_a_page_is_in_the_text_or_in_the_losses() {
    let mut found = Vec::new();
    for (id, sets) in fixed() {
        match wrong(id, &sets) {
            None => found.push(format!("{id} {sets:?}: the page is refused")),
            Some(wrong) => found.extend(wrong.into_iter().map(|w| format!("{id} {sets:?}: {w}"))),
        }
    }
    assert!(
        found.is_empty(),
        "{} wrong:\n{}",
        found.len(),
        found.join("\n")
    );

    let drawn = prop::sample::select(BLOCKS.to_vec())
        .prop_flat_map(|id| (Just(id), prop::collection::vec(any_set(id), 1..5)));
    let runner = &mut proptest::test_runner::TestRunner::new(ProptestConfig::with_cases(512));
    let written = std::cell::Cell::new(0);
    runner
        .run(&drawn, |(id, sets)| {
            if let Some(wrong) = wrong(id, &sets) {
                written.set(written.get() + 1);
                prop_assert!(wrong.is_empty(), "{}", wrong.join("\n"));
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(
        written.get() > 256,
        "only {} drawn pages were written",
        written.get()
    );
}
