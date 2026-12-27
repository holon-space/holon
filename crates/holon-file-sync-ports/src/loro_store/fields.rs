//! Each field that a change can name: its value in a block, and its write.

use std::collections::BTreeMap;

use anyhow::anyhow;
use anyhow::bail;
use holon_api::BlockContent;
use holon_api::BlockWriteField;
use holon_api::ContentType;
use holon_api::EdgeField;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::InlineMark;
use holon_api::MarkSpan;
use holon_api::SourceLanguage;
use holon_api::Tags;
use holon_api::Value;
use holon_api::block::Block;
use holon_loro::loro_backend::SOURCE_LANGUAGE;
use holon_loro::loro_backend::apply_field_changes_to_meta;
use holon_loro::loro_backend::write_content_to_meta;
use loro::LoroDoc;
use loro::LoroMap;

/// The value of `field` as [`holon_file_sync::store_port::Expect::Field`]
/// names it, through [`normal`].
pub(super) fn field_value(block: &Block, field: &BlockWriteField) -> Option<Value> {
    let value = match field {
        BlockWriteField::Content => Some(Value::String(block.content.clone())),
        BlockWriteField::ContentType => Some(Value::String(block.content_type.to_string())),
        BlockWriteField::SourceLanguage => block
            .source_language
            .as_ref()
            .map(|l| Value::String(l.to_string())),
        BlockWriteField::SourceName => block.source_name.clone().map(Value::String),
        BlockWriteField::Marks => block
            .marks
            .as_ref()
            .map(|m| Value::String(holon_api::marks_to_json(m))),
        BlockWriteField::Collapsed => Some(Value::Boolean(block.collapsed)),
        BlockWriteField::WidgetOnly => Some(Value::Boolean(block.widget_only)),
        BlockWriteField::BlockType => block.block_type.clone().map(Value::from),
        BlockWriteField::Tags | BlockWriteField::TaskState | BlockWriteField::Property(_) => {
            match edge(field) {
                Some(edge) => Some(edge.param_value(block)),
                None => block.properties.get(field.as_str()).cloned(),
            }
        }
    };
    normal(field, value)
}

/// The tags or one of the lists of blocks, when `field` names it.
pub(super) fn edge(field: &BlockWriteField) -> Option<EdgeField> {
    EdgeField::ALL
        .into_iter()
        .find(|edge| edge.column() == field.as_str())
}

/// `None` for a value that a block reads as the field not set: `false`, no
/// tags, no marks. The tags and each edge as the sets that they are. An
/// expected value and a stored one compare only in this form.
pub(super) fn normal(field: &BlockWriteField, value: Option<Value>) -> Option<Value> {
    let mut value = value?;
    sort_header_values(field.as_str(), &mut value);
    let sorts = planted_faults::fault!(
        "holon-file-sync-ports::sets-compared-in-their-order",
        edge(field).is_some(),
        false
    );
    if let Value::Array(items) = &mut value
        && sorts
    {
        items.sort_by_key(|item| item.as_string().map(str::to_string));
        items.dedup();
    }
    let unset = match (field, &value) {
        (BlockWriteField::Collapsed | BlockWriteField::WidgetOnly, Value::Boolean(b)) => !b,
        (BlockWriteField::Marks, Value::String(json)) => {
            holon_api::marks_from_json(json).is_ok_and(|m| m.is_empty())
        }
        (_, Value::Array(items)) => items.is_empty() && edge(field).is_some(),
        _ => false,
    };
    (!unset).then_some(value)
}

/// A store can hold the header values of a source line in any order.
pub(super) fn sort_header_values(name: &str, value: &mut Value) {
    planted_faults::fault!(
        "holon-file-sync-ports::header-values-in-the-stored-order",
        crate::adapters::org::sort_source_values(name, value),
        ()
    );
}

pub(super) fn is_content(field: &BlockWriteField) -> bool {
    matches!(kind(field), Kind::Content)
}

/// Writes the whole content of a block that is in the store already. Loro
/// keeps the marks and the source keys that a content does not name.
pub(super) fn write_content(doc: &LoroDoc, meta: &LoroMap, block: &Block) -> anyhow::Result<()> {
    let removes = planted_faults::fault!(
        "holon-file-sync-ports::removed-content-field-stays",
        true,
        false
    );
    let content = match block.to_block_content() {
        BlockContent::Text { raw } if removes => BlockContent::RichText {
            text: raw,
            marks: vec![],
        },
        content => content,
    };
    write_content_to_meta(doc, meta, &content)?;
    for (key, unset) in [
        (SOURCE_LANGUAGE, block.source_language.is_none()),
        ("source_name", block.source_name.is_none()),
    ] {
        if removes && unset && meta.get(key).is_some() {
            meta.delete(key)?;
        }
    }
    Ok(())
}

/// Writes a field that is no content field.
pub(super) fn write(
    meta: &LoroMap,
    field: &BlockWriteField,
    value: Option<&Value>,
) -> anyhow::Result<()> {
    match kind(field) {
        Kind::Content => unreachable!("{field:?} is written with the whole content"),
        Kind::Edge(edge) => {
            let members = members(edge, value)?;
            if members.is_empty() {
                return Ok(meta.delete(edge.column())?);
            }
            let json = serde_json::to_string(&members)?;
            Ok(meta.insert(edge.column(), json.as_str())?)
        }
        Kind::Property => apply_field_changes_to_meta(
            meta,
            &[(
                field.as_str().to_string(),
                Value::Null,
                property(field, value)?,
            )],
        ),
    }
}

/// The properties of a new block as the store keeps them: the typed flags
/// live in the property bag.
pub(super) fn stored_properties(block: &Block) -> std::collections::HashMap<String, Value> {
    let mut properties = block.properties_map();
    for field in [
        BlockWriteField::Collapsed,
        BlockWriteField::WidgetOnly,
        BlockWriteField::BlockType,
    ] {
        if let Some(value) = field_value(block, &field) {
            properties.insert(field.as_str().to_string(), value);
        }
    }
    properties
}

enum Kind {
    Content,
    Edge(EdgeField),
    Property,
}

fn kind(field: &BlockWriteField) -> Kind {
    match field {
        BlockWriteField::Content
        | BlockWriteField::ContentType
        | BlockWriteField::SourceLanguage
        | BlockWriteField::SourceName
        | BlockWriteField::Marks => Kind::Content,
        BlockWriteField::Tags => Kind::Edge(EdgeField::Tags),
        BlockWriteField::Collapsed
        | BlockWriteField::WidgetOnly
        | BlockWriteField::BlockType
        | BlockWriteField::TaskState
        | BlockWriteField::Property(_) => planted_faults::fault!(
            "holon-file-sync-ports::edge-written-as-a-property",
            edge(field),
            None
        )
        .map_or(Kind::Property, Kind::Edge),
    }
}

/// Every value of a block by name, without those that mean "not set".
fn values(block: &Block) -> BTreeMap<String, Value> {
    let mut out: BTreeMap<String, Value> = BTreeMap::new();
    for field in [
        BlockWriteField::Content,
        BlockWriteField::ContentType,
        BlockWriteField::SourceLanguage,
        BlockWriteField::SourceName,
        BlockWriteField::Collapsed,
        BlockWriteField::WidgetOnly,
        BlockWriteField::BlockType,
    ] {
        if let Some(value) = field_value(block, &field) {
            out.insert(field.as_str().to_string(), value);
        }
    }
    for edge in EdgeField::ALL {
        if !edge.is_empty(block) {
            out.insert(edge.column().to_string(), edge.param_value(block));
        }
    }
    let marks = joined(block.marks.as_deref().unwrap_or_default());
    if !marks.is_empty() {
        let json = holon_api::marks_to_json(&marks);
        out.insert(BlockWriteField::Marks.as_str().into(), Value::String(json));
    }
    // A property under the name of a field stands before it: the store reads no
    // such property, so it must differ.
    for (name, value) in &block.properties {
        let hidden = planted_faults::fault!(
            "holon-file-sync-ports::property-hides-behind-a-field",
            false,
            out.contains_key(name)
        );
        if !hidden {
            let mut value = value.clone();
            sort_header_values(name, &mut value);
            out.insert(name.clone(), value);
        }
    }
    out
}

/// Whether `block` holds no more than its text, marks and properties.
pub(super) fn has_no_typed_value(block: &Block) -> bool {
    [
        BlockWriteField::SourceLanguage,
        BlockWriteField::SourceName,
        BlockWriteField::Collapsed,
        BlockWriteField::WidgetOnly,
        BlockWriteField::BlockType,
    ]
    .iter()
    .all(|field| normal(field, field_value(block, field)).is_none())
        && EdgeField::ALL.iter().all(|edge| edge.is_empty(block))
}

/// Marks of one kind that touch are one mark, as Loro keeps them. But a file
/// can say `[[a]][[a]]` or `x_{a}_{b}`, and as one mark that is another text.
fn joined(marks: &[MarkSpan]) -> Vec<MarkSpan> {
    let mut marks = marks.to_vec();
    holon_api::canonicalize_marks(&mut marks);
    let mut out: Vec<MarkSpan> = Vec::new();
    for m in marks {
        let joins = planted_faults::fault!(
            "holon-file-sync-ports::two-equal-links-are-one",
            !matches!(
                m.mark,
                InlineMark::Link { .. } | InlineMark::Sub | InlineMark::Super
            ),
            true
        );
        let before = out
            .iter_mut()
            .find(|b| joins && b.mark == m.mark && b.end >= m.start);
        match before {
            Some(b) => b.end = b.end.max(m.end),
            None => out.push(m),
        }
    }
    holon_api::canonicalize_marks(&mut out);
    out
}

/// The first field that `held` holds in another way than `wanted`.
pub(super) fn differing(wanted: &Block, held: &Block) -> Option<(String, String)> {
    let (wanted, held) = (values(wanted), values(held));
    let field = wanted
        .keys()
        .chain(held.keys())
        .find(|field| wanted.get(*field) != held.get(*field))?;
    let why = format!(
        "wanted {:?}, the store would hold {:?}",
        wanted.get(field),
        held.get(field)
    );
    Some((field.clone(), why))
}

/// Sets a field of `block`, which is not in the store.
pub(super) fn set(
    block: &mut Block,
    field: &BlockWriteField,
    value: Option<&Value>,
) -> anyhow::Result<()> {
    let string = |v: &Value| match v {
        Value::String(s) => Ok(s.clone()),
        other => Err(anyhow!("{field:?} is set to {other:?}, not to a string")),
    };
    match (field, value) {
        (BlockWriteField::Content, Some(v)) => block.content = string(v)?,
        (BlockWriteField::ContentType, Some(v)) => {
            block.content_type =
                ContentType::try_from(v.clone()).map_err(|e| anyhow!("content type {v:?}: {e}"))?
        }
        (BlockWriteField::SourceLanguage, v) => {
            block.source_language = v
                .map(|v| {
                    SourceLanguage::try_from(v.clone())
                        .map_err(|e| anyhow!("source language {v:?}: {e}"))
                })
                .transpose()?
        }
        (BlockWriteField::SourceName, v) => block.source_name = v.map(string).transpose()?,
        (BlockWriteField::Marks, v) => {
            block.marks = v
                .map(|v| {
                    let json = string(v)?;
                    holon_api::marks_from_json(&json).map_err(|e| anyhow!("marks {json:?}: {e}"))
                })
                .transpose()?
        }
        (BlockWriteField::Content | BlockWriteField::ContentType, None) => {
            bail!("{field:?} cannot be removed")
        }
        (BlockWriteField::Collapsed, v) => {
            block.collapsed = property(field, v)? == Value::Boolean(true)
        }
        (BlockWriteField::WidgetOnly, v) => {
            block.widget_only = property(field, v)? == Value::Boolean(true)
        }
        (BlockWriteField::BlockType, v) => {
            block.block_type = match property(field, v)? {
                Value::Removed(_) | Value::Null => None,
                name => Some(EntityName::try_from(name).map_err(|e| anyhow!("{e}"))?),
            }
        }
        (BlockWriteField::Tags | BlockWriteField::TaskState | BlockWriteField::Property(_), v) => {
            if let Some(edge) = edge(field) {
                let members = members(edge, v)?;
                match edge.targets_mut(block) {
                    Some(targets) => {
                        *targets = members
                            .into_iter()
                            .map(EntityUri::parse_owned)
                            .collect::<anyhow::Result<_>>()?
                    }
                    None => block.tags = members.into(),
                }
                return Ok(());
            }
            let key = field.as_str().to_string();
            match property(field, v)? {
                Value::Removed(_) => block.properties.remove(&key),
                value => block.properties.insert(key, value),
            };
        }
    }
    Ok(())
}

/// The members that `value` names, each one once.
fn members(edge: EdgeField, value: Option<&Value>) -> anyhow::Result<Vec<String>> {
    let items = match value {
        None => return Ok(vec![]),
        Some(Value::Array(items)) => items,
        Some(other) => bail!("{} is set to {other:?}, not to a list", edge.column()),
    };
    let mut members: Vec<String> = Vec::new();
    for item in items {
        let Value::String(member) = item else {
            bail!("{} holds {item:?}, not a string", edge.column());
        };
        if edge == EdgeField::Tags
            && let Some(c) = Tags::unrepresentable_char(member)
        {
            bail!("tag {member:?} holds {c:?}");
        }
        if !members.contains(member) {
            members.push(member.clone());
        }
    }
    Ok(members)
}

/// The new value in the property bag; [`Value::REMOVED`] removes the key.
fn property(field: &BlockWriteField, value: Option<&Value>) -> anyhow::Result<Value> {
    match value {
        None => Ok(Value::REMOVED),
        Some(v) => field.parse_value(v.clone()).map_err(|e| anyhow!(e)),
    }
}
