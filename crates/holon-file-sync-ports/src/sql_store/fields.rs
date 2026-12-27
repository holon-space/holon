//! Each field that a change can name: its value in a block, its write into a
//! block, and the columns that keep it.

use std::collections::BTreeMap;
use std::collections::HashMap;

use anyhow::anyhow;
use anyhow::bail;
use holon_api::BlockWriteField;
use holon_api::ContentType;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::InlineMark;
use holon_api::MarkSpan;
use holon_api::PropertyKinds;
use holon_api::SourceLanguage;
use holon_api::Tags;
use holon_api::Value;
use holon_api::block::Block;
use turso::Value as Sql;

use super::Stmt;

/// The lists of ids that a block keeps in tables of their own, without a
/// position: (field, table, column of the block, column of the id).
const LISTS: [(&str, &str, &str, &str); 3] = [
    ("requires", "block_requires", "block_id", "required_id"),
    (
        "advice_suppressed",
        "advice_suppressed",
        "anchor_id",
        "lesson_id",
    ),
    (
        "contributes_to",
        "block_contributes_to",
        "block_id",
        "target_id",
    ),
];

fn lists(block: &Block) -> [&Vec<EntityUri>; 3] {
    [
        &block.requires,
        &block.advice_suppressed,
        &block.contributes_to,
    ]
}

fn lists_mut(block: &mut Block) -> [&mut Vec<EntityUri>; 3] {
    [
        &mut block.requires,
        &mut block.advice_suppressed,
        &mut block.contributes_to,
    ]
}

/// The index in [`LISTS`]; `None`: `field` is no list of ids.
fn list_of(field: &BlockWriteField) -> Option<usize> {
    LISTS
        .iter()
        .position(|(name, ..)| *name == field.as_str())
        .filter(|_| {
            planted_faults::fault!(
                "holon-file-sync-ports::sql-list-goes-into-the-bag",
                true,
                false
            )
        })
}

/// The lists are sets: each id once, sorted, so that two looks at one state
/// are equal.
pub(super) fn as_sets(block: &mut Block) {
    for ids in lists_mut(block) {
        ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        ids.dedup();
    }
}

/// The value of `field` as [`holon_file_sync::store_port::Expect::Field`]
/// names it, through [`normal`].
pub(super) fn field_value(block: &Block, field: &BlockWriteField) -> Option<Value> {
    let value = holon_file_sync::fields(block).remove(field.as_str());
    normal(field, value)
}

/// `None` for a value that a block reads as the field not set: `false`, no
/// tags, no marks, null, no ids; a list of ids is sorted, each id
/// once. An expected value and a stored one compare only in this form.
pub(super) fn normal(field: &BlockWriteField, mut value: Option<Value>) -> Option<Value> {
    if list_of(field).is_some()
        && let Some(Value::Array(ids)) = &mut value
        && planted_faults::fault!(
            "holon-file-sync-ports::sql-expected-list-keeps-its-order",
            true,
            false
        )
    {
        ids.sort_by(|a, b| a.as_string().cmp(&b.as_string()));
        ids.dedup();
    }
    let unset = match (field, &value) {
        (BlockWriteField::Collapsed | BlockWriteField::WidgetOnly, Some(Value::Boolean(b))) => !b,
        (BlockWriteField::Tags, Some(Value::Array(tags))) => tags.is_empty(),
        (_, Some(Value::Null)) => {
            planted_faults::fault!("holon-file-sync-ports::sql-null-is-a-value", true, false)
        }
        (BlockWriteField::Property(_), Some(Value::Array(ids))) => {
            ids.is_empty() && list_of(field).is_some()
        }
        (BlockWriteField::Marks, Some(Value::String(json))) => {
            holon_api::marks_from_json(json).is_ok_and(|m| m.is_empty())
        }
        _ => false,
    };
    if unset { None } else { value }
}

/// A read fails at a mark that ends before it starts, and drops each mark
/// without a length. Only a link then loses something: its target.
fn can_be_read(marks: &[MarkSpan]) -> anyhow::Result<()> {
    if let Some(mark) = marks.iter().find(|m| m.start > m.end)
        && planted_faults::fault!(
            "holon-file-sync-ports::sql-mark-ends-before-it-starts",
            true,
            false
        )
    {
        bail!("a mark that ends before it starts: {mark:?}");
    }
    let empty = marks
        .iter()
        .find(|m| m.start == m.end && matches!(m.mark, InlineMark::Link { .. }));
    match empty {
        Some(link)
            if planted_faults::fault!(
                "holon-file-sync-ports::sql-empty-link-goes",
                true,
                false
            ) =>
        {
            bail!("a link without a text: {link:?}")
        }
        _ => Ok(()),
    }
}

/// Writes `value` into `field` of `block`; fails for a value the field cannot
/// hold.
pub(super) fn set(
    block: &mut Block,
    field: &BlockWriteField,
    value: Option<&Value>,
) -> anyhow::Result<()> {
    let string = |v: &Value| match v {
        Value::String(s) => Ok(s.clone()),
        other => Err(anyhow!("{field:?} is set to {other:?}, not to a string")),
    };
    if let Some(i) = list_of(field) {
        let ids = match value {
            None => Vec::new(),
            Some(Value::Array(ids)) => ids
                .iter()
                .map(|id| EntityUri::parse(&string(id)?))
                .collect::<anyhow::Result<_>>()?,
            Some(other) => bail!("{field:?} is set to {other:?}, not to a list"),
        };
        *lists_mut(block)[i] = ids;
        as_sets(block);
        return Ok(());
    }
    let parsed = |v: &Value| field.parse_value(v.clone()).map_err(|e| anyhow!(e));
    match (field, value) {
        (BlockWriteField::Content, Some(v)) => block.content = string(v)?,
        (BlockWriteField::ContentType, Some(v)) => {
            block.content_type =
                ContentType::try_from(v.clone()).map_err(|e| anyhow!("content type {v:?}: {e}"))?
        }
        (BlockWriteField::Content | BlockWriteField::ContentType, None) => {
            bail!("{field:?} cannot be removed")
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
                    let mut marks: Vec<MarkSpan> =
                        serde_json::from_str(&json).map_err(|e| anyhow!("marks {json:?}: {e}"))?;
                    can_be_read(&marks)?;
                    holon_api::canonicalize_marks(&mut marks);
                    Ok::<_, anyhow::Error>(marks)
                })
                .transpose()?
        }
        (BlockWriteField::Collapsed | BlockWriteField::WidgetOnly, v) => {
            let on = match v.map(parsed).transpose()? {
                None => false,
                Some(Value::Boolean(b)) => b,
                Some(other) => unreachable!("{field:?} parsed to {other:?}"),
            };
            match field {
                BlockWriteField::Collapsed => block.collapsed = on,
                _ => block.widget_only = on,
            }
        }
        (BlockWriteField::BlockType, v) => {
            block.block_type = match v.map(parsed).transpose()? {
                None | Some(Value::Null) => None,
                Some(name) => Some(
                    EntityName::try_from(name.clone())
                        .map_err(|e| anyhow!("block type {name:?}: {e}"))?,
                ),
            }
        }
        (BlockWriteField::Tags, v) => {
            let tags = match v {
                None => Vec::new(),
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|t| match t {
                        Value::String(s) => Ok(s.clone()),
                        other => Err(anyhow!("a tag is {other:?}, not a string")),
                    })
                    .collect::<anyhow::Result<_>>()?,
                Some(other) => bail!("tags are set to {other:?}, not to a list"),
            };
            block.tags = Tags::from_tag_iter(tags);
        }
        (BlockWriteField::TaskState | BlockWriteField::Property(_), None) => {
            block.properties.remove(field.as_str());
        }
        (BlockWriteField::TaskState | BlockWriteField::Property(_), Some(v)) => {
            block
                .properties
                .insert(field.as_str().to_string(), parsed(v)?);
        }
    }
    Ok(())
}

/// An UPDATE of the row `id`. It names the change that wrote the row last, so
/// that a reader never ties this write to an earlier one. `changed`: the time
/// that the block gets as its last change.
pub(super) fn update(
    mut columns: Vec<(&str, Sql)>,
    id: &EntityUri,
    origin: &str,
    changed: Option<i64>,
) -> Stmt {
    if let Some(at) = changed {
        columns.push(("updated_at", Sql::Integer(at)));
    }
    let stamp = planted_faults::fault!(
        "holon-file-sync-ports::sql-origin-of-an-earlier-write-stays",
        "?2",
        "coalesce(_change_origin, ?2)"
    );
    let mut sets = format!("_change_origin = {stamp}");
    let mut values = vec![text(id.as_str()), text(origin)];
    for (name, value) in columns {
        values.push(value);
        sets.push_str(&format!(", {name} = ?{}", values.len()));
    }
    (
        // ALLOW(sole_block_writer): the store port of SqlOnly, where SQL is the
        // authority.
        format!("UPDATE block_raw SET {sets} WHERE id = ?1"),
        values,
    )
}

/// The statements that store `field` of `block` as it is now.
pub(super) fn write(
    block: &Block,
    field: &BlockWriteField,
    origin: &str,
    changed: Option<i64>,
) -> Result<Vec<Stmt>, NoValue> {
    let column = |name: &str, value: Sql| update(vec![(name, value)], &block.id, origin, changed);
    let edges_in = |table: &str, from: &str| {
        let mut stmts = vec![
            // The ids are in no column of the row, but the row of the hydrated
            // view changes with them.
            update(Vec::new(), &block.id, origin, changed),
            (
                format!("DELETE FROM {table} WHERE {from} = ?1"),
                vec![text(block.id.as_str())],
            ),
        ];
        stmts.extend(
            edges(block)
                .into_iter()
                .filter(|(of, _)| of == table)
                .map(|(_, stmt)| stmt),
        );
        stmts
    };
    if let Some(i) = list_of(field) {
        let (_, table, from, _) = LISTS[i];
        return Ok(edges_in(table, from));
    }
    Ok(match field {
        // The column can hold marks longer than the text, which a read cuts: a
        // longer text must not bring them back.
        BlockWriteField::Content
            if planted_faults::fault!(
                "holon-file-sync-ports::sql-cut-marks-come-back",
                true,
                false
            ) =>
        {
            vec![update(
                vec![("content", text(&block.content)), ("marks", marks(block))],
                &block.id,
                origin,
                changed,
            )]
        }
        BlockWriteField::Content => vec![column("content", text(&block.content))],
        BlockWriteField::ContentType => {
            vec![column(
                "content_type",
                text(&block.content_type.to_string()),
            )]
        }
        BlockWriteField::SourceLanguage => vec![column(
            "source_language",
            opt(block.source_language.as_ref().map(|l| l.to_string())),
        )],
        BlockWriteField::SourceName => {
            vec![column("source_name", opt(block.source_name.clone()))]
        }
        BlockWriteField::Marks => {
            let mut stmts = vec![column("marks", marks(block))];
            stmts.extend(links(block));
            stmts
        }
        BlockWriteField::Collapsed => vec![column("collapsed", flag(block.collapsed))],
        BlockWriteField::WidgetOnly => vec![column("widget_only", flag(block.widget_only))],
        BlockWriteField::BlockType => vec![column("block_type", block_type(block))],
        BlockWriteField::Tags => edges_in("block_tags", "block_id"),
        BlockWriteField::TaskState | BlockWriteField::Property(_) => {
            let (properties, kinds) = properties(block)?;
            vec![update(
                vec![("properties", properties), ("property_kinds", kinds)],
                &block.id,
                origin,
                changed,
            )]
        }
    })
}

/// The row of a new block, and its edges.
pub(super) fn insert(block: &Block, sort_key: &str, origin: &str) -> Result<Vec<Stmt>, NoValue> {
    let (properties, kinds) = properties(block)?;
    can_be_read(block.marks.as_deref().unwrap_or_default()).map_err(|e| NoValue {
        field: "marks".to_string(),
        why: format!("{e:#}"),
    })?;
    let mut stmts = vec![(
        // ALLOW(sole_block_writer): the store port of SqlOnly, where SQL is the
        // authority.
        "INSERT INTO block_raw (id, parent_id, sort_key, content, content_type, \
         source_language, source_name, properties, property_kinds, marks, collapsed, \
         widget_only, block_type, created_at, updated_at, _change_origin) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)"
            .to_string(),
        vec![
            text(block.id.as_str()),
            text(block.parent_id.as_str()),
            text(sort_key),
            text(&block.content),
            text(&block.content_type.to_string()),
            opt(block.source_language.as_ref().map(|l| l.to_string())),
            opt(block.source_name.clone()),
            properties,
            kinds,
            marks(block),
            flag(block.collapsed),
            flag(block.widget_only),
            block_type(block),
            Sql::Integer(block.created_at),
            Sql::Integer(block.updated_at),
            text(origin),
        ],
    )];
    stmts.extend(edges(block).into_iter().map(|(_, stmt)| stmt));
    stmts.extend(links(block));
    Ok(stmts)
}

/// The rows of `block_links` of `block`, as its marks name them. A page name
/// resolves at the commit, against the pages there then.
fn links(block: &Block) -> Vec<Stmt> {
    let id = text(block.id.as_str());
    let mut stmts = vec![(
        "DELETE FROM block_links WHERE source_block_id = ?1".to_string(),
        vec![id.clone()],
    )];
    let insert = |resolved: &str| {
        format!(
            "INSERT OR REPLACE INTO block_links (source_block_id, target, kind, resolved_id) \
             VALUES (?1, ?2, ?3, {resolved})"
        )
    };
    for link in holon_api::derive_block_links(block.marks.as_deref().unwrap_or_default()) {
        let mut params = vec![id.clone(), text(&link.target), text(link.kind.as_str())];
        let mut segs = link.target.rsplit('/');
        let leaf = segs.next().unwrap_or_default().trim();
        let sql = match (&link.resolved, segs.next()) {
            (Some(uri), _) => {
                params.push(text(uri.as_str()));
                insert("?4")
            }
            (None, _) if leaf.is_empty() => insert("NULL"),
            (None, None) => {
                params.push(text(leaf));
                insert(
                    "(SELECT b.id FROM block_raw b JOIN block_tags t ON t.block_id = b.id \
                     AND t.tag = 'Page' WHERE b.content = ?4 ORDER BY b.id LIMIT 1)",
                )
            }
            (None, Some(hint)) => {
                params.push(text(leaf));
                params.push(text(hint.trim()));
                insert(
                    "(SELECT b.id FROM block_raw b JOIN block_tags t ON t.block_id = b.id \
                     AND t.tag = 'Page' LEFT JOIN block_raw p ON p.id = b.parent_id \
                     WHERE b.content = ?4 ORDER BY CASE WHEN p.content = ?5 THEN 0 ELSE 1 END, \
                     b.id LIMIT 1)",
                )
            }
        };
        stmts.push((sql, params));
    }
    stmts
}

/// The links by name that wait for a page with the title of `page`: the whole
/// target, or the last part of its path. An empty title satisfies none.
pub(super) fn resolve_waiting(page: &Block) -> Option<Stmt> {
    let on = !page.content.is_empty()
        && planted_faults::fault!("holon-file-sync-ports::sql-waiting-links-stay", true, false);
    on.then(|| {
        (
            "UPDATE block_links SET resolved_id = ?1 WHERE resolved_id IS NULL AND kind = 'page' \
             AND (target = ?2 OR substr(target, -length(?3)) = ?3)"
                .to_string(),
            vec![
                text(page.id.as_str()),
                text(&page.content),
                text(&format!("/{}", page.content)),
            ],
        )
    })
}

/// A deleted block links nowhere, and a link to it dangles again.
pub(super) fn unlink(id: &EntityUri) -> Vec<Stmt> {
    vec![
        (
            "DELETE FROM block_links WHERE source_block_id = ?1".to_string(),
            vec![text(id.as_str())],
        ),
        (
            "UPDATE block_links SET resolved_id = NULL WHERE resolved_id = ?1".to_string(),
            vec![text(id.as_str())],
        ),
    ]
}

/// Each row of `block` in the tables beside `block_raw`, with its table.
fn edges(block: &Block) -> Vec<(String, Stmt)> {
    let id = text(block.id.as_str());
    let mut stmts = Vec::new();
    let mut add = |table: &str, from: &str, to: &str, target: &str| {
        // A rebuild of the database keeps the rows of `advice_suppressed`, so a
        // block that comes back can find its own row there.
        let or = if table == "advice_suppressed"
            && planted_faults::fault!(
                "holon-file-sync-ports::sql-kept-advice-stops-a-create",
                true,
                false
            ) {
            " OR IGNORE"
        } else {
            ""
        };
        stmts.push((
            table.to_string(),
            (
                format!("INSERT{or} INTO {table} ({from}, {to}) VALUES (?1, ?2)"),
                vec![id.clone(), text(target)],
            ),
        ))
    };
    for tag in block.tags.to_vec() {
        add("block_tags", "block_id", "tag", &tag);
    }
    for ((_, table, from, to), ids) in LISTS.iter().zip(lists(block)) {
        for target in ids {
            add(table, from, to, target.as_str());
        }
    }
    stmts
}

/// A value of `field` that the store cannot give back as it is.
#[derive(Debug)]
pub(super) struct NoValue {
    pub field: String,
    pub why: String,
}

/// The bag as canonical JSON (keys sorted at every depth, as the writer of the
/// app does) and its kinds; no keys is SQL NULL.
fn properties(block: &Block) -> Result<(Sql, Sql), NoValue> {
    if block.properties.is_empty() {
        return Ok((Sql::Null, Sql::Null));
    }
    let by_key: BTreeMap<_, _> = block.properties.iter().collect();
    let mut bag = BTreeMap::new();
    for (key, value) in by_key {
        let json = stored_as(key, value).map_err(|e| NoValue {
            field: key.clone(),
            why: format!("{e:#}"),
        })?;
        bag.insert(key.as_str(), json);
    }
    let kinds = PropertyKinds::of(block.properties.iter().map(|(k, v)| (k.as_str(), v)));
    let bag = serde_json::to_string(&bag).expect("a map of JSON values is JSON");
    let kinds = kinds.to_column().or_else(|| {
        planted_faults::fault!(
            "holon-file-sync-ports::sql-empty-kinds-are-stored",
            None,
            Some("{}".to_string())
        )
    });
    Ok((text(&bag), opt(kinds)))
}

/// The JSON of one property; fails when a read of it gives another value.
fn stored_as(key: &str, value: &Value) -> anyhow::Result<serde_json::Value> {
    let json = sorted(value.clone().try_into_json()?);
    if planted_faults::fault!(
        "holon-file-sync-ports::sql-value-comes-back-as-another",
        false,
        true
    ) {
        return Ok(json);
    }
    let kinds = PropertyKinds::of([(key, value)]).to_column();
    let bag = serde_json::to_string(&BTreeMap::from([(key, &json)]))?;
    let read = stored_bag(Some(Value::String(bag)), kinds.map(Value::String))?;
    let same = match (value, read.get(key)) {
        // Another spelling of the same document.
        (Value::Json(a), Some(Value::Json(b))) => {
            serde_json::from_str::<serde_json::Value>(a)?
                == serde_json::from_str::<serde_json::Value>(b)?
        }
        (given, read) => read == Some(given),
    };
    if !same {
        bail!("{value:?} would be read as {:?}", read.get(key));
    }
    Ok(json)
}

/// The bag that the two columns of a row hold.
pub(super) fn stored_bag(
    properties: Option<Value>,
    kinds: Option<Value>,
) -> anyhow::Result<HashMap<String, Value>> {
    let bag = match properties {
        Some(Value::Null) => HashMap::new(),
        Some(Value::String(s)) if s.is_empty() => HashMap::new(),
        Some(Value::String(s)) => match serde_json::from_str::<serde_json::Value>(&s) {
            Ok(serde_json::Value::Object(map)) => {
                map.into_iter().map(|(k, v)| (k, Value::from(v))).collect()
            }
            _ if planted_faults::fault!(
                "holon-file-sync-ports::sql-broken-bag-is-empty",
                false,
                true
            ) =>
            {
                HashMap::new()
            }
            Ok(_) => bail!("the column properties holds {s:?}, no JSON object"),
            Err(e) => bail!("the column properties holds {s:?}: {e}"),
        },
        other => bail!("the column properties holds {other:?}, not a text"),
    };
    Ok(PropertyKinds::parse_column(kinds.as_ref())?.retype(bag)?)
}

/// serde_json keeps the order of insertion here: sort each object.
fn sorted(v: serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::Object(map) => {
            let by_key: BTreeMap<_, _> = map.into_iter().collect();
            by_key.into_iter().map(|(k, v)| (k, sorted(v))).collect()
        }
        serde_json::Value::Array(items) => items.into_iter().map(sorted).collect(),
        other => other,
    }
}

fn marks(block: &Block) -> Sql {
    opt(block.marks.as_ref().map(|m| holon_api::marks_to_json(m)))
}

fn block_type(block: &Block) -> Sql {
    opt(block.block_type.as_ref().map(|t| t.as_str().to_string()))
}

fn flag(on: bool) -> Sql {
    Sql::Integer(i64::from(on))
}

pub(super) fn text(s: &str) -> Sql {
    Sql::Text(s.to_string())
}

fn opt(s: Option<String>) -> Sql {
    s.map_or(Sql::Null, Sql::Text)
}
