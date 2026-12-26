//! Copies lines with all lines below them from one document into another.

use std::collections::HashSet;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use holon_api::EntityUri;
use holon_api::InlineMark;
use holon_api::identity_minting::MintedId;
use loro::Container;
use loro::LoroDoc;
use loro::LoroMap;
use loro::LoroValue;
use loro::TextDelta;
use loro::TreeID;
use loro::TreeParentId;
use loro::ValueOrContainer;

use crate::loro_backend::PROPERTIES_MAP;
use crate::loro_backend::STABLE_ID;
use crate::loro_backend::TREE_NAME;
use crate::loro_document::WriteTxn;
use crate::shared_tree::SHARED_TREE_ID_PROPERTY;

/// A value of a line's `meta`, read out of its document.
enum CopiedValue {
    Plain(LoroValue),
    Text(Vec<TextDelta>),
    Map(Vec<(String, CopiedValue)>),
    List(Vec<LoroValue>),
    MovableList(Vec<LoroValue>),
}

struct CopiedLine {
    /// Index of its parent among the copied lines; `None` for the root.
    parent: Option<usize>,
    id: String,
    meta: Vec<(String, CopiedValue)>,
}

/// Copies the first of `roots` and all lines below it to position `index` under
/// `parent` of `target`, and returns its copy. The other roots become its last
/// children, in their order. Every key of a line's `meta` travels, except the
/// mark of a share. A line whose id an earlier line has gets a new id. Any
/// problem of the source, and an id that `target` holds already, is an error
/// before the first write.
pub fn copy_subtrees(
    source: &LoroDoc,
    roots: &[TreeID],
    target: &WriteTxn,
    parent: TreeParentId,
    index: usize,
) -> Result<Option<TreeID>> {
    let lines = read_lines(source, roots)?;
    // ALLOW(loro_doc_escape): the document of an open write batch, not a handle
    // that leaves its lock.
    let target = target.doc();
    for line in &lines {
        if crate::stable_id_index::lookup(target, &line.id).is_some() {
            bail!(
                "block {} is already in the document that takes the copy",
                EntityUri::block(&line.id)
            );
        }
    }

    let tree = target.get_tree(TREE_NAME);
    let mut nodes: Vec<TreeID> = Vec::with_capacity(lines.len());
    for line in lines {
        let node = match line.parent {
            None => tree.create_at(parent, index)?,
            Some(parent) => tree.create(nodes[parent])?,
        };
        crate::stable_id_index::write_stable_id(target, node, &line.id)?;
        write_map(&tree.get_meta(node)?, line.meta)
            .with_context(|| format!("copy block {}", line.id))?;
        nodes.push(node);
    }
    Ok(nodes.first().copied())
}

/// The lines of the subtrees, each parent before its children and siblings in
/// their order.
fn read_lines(source: &LoroDoc, roots: &[TreeID]) -> Result<Vec<CopiedLine>> {
    let tree = source.get_tree(TREE_NAME);
    let mut nodes: Vec<_> = roots
        .first()
        .map(|root| (None, *root))
        .into_iter()
        .collect();
    let mut lines: Vec<CopiedLine> = Vec::new();
    let mut ids = HashSet::new();
    while let Some(&(parent, node)) = nodes.get(lines.len()) {
        let meta = tree.get_meta(node)?;
        let mut id = crate::settled_read::read_stable_id(&meta)
            .with_context(|| format!("node {node:?} has no readable id"))?;
        let mut values = read_map(&meta).with_context(|| format!("read block {id}"))?;
        values.retain(|(key, _)| key != STABLE_ID);
        for (key, value) in &mut values {
            if let (PROPERTIES_MAP, CopiedValue::Map(properties)) = (key.as_str(), value) {
                properties.retain(|(name, _)| name != SHARED_TREE_ID_PROPERTY);
            }
        }
        if !ids.insert(id.clone()) {
            id = MintedId::random().as_entity_uri().id().to_string();
        }
        let own = Some(lines.len());
        nodes.extend(
            tree.children(node)
                .unwrap_or_default()
                .into_iter()
                .map(|child| (own, child)),
        );
        if lines.is_empty() {
            nodes.extend(roots[1..].iter().map(|root| (own, *root)));
        }
        lines.push(CopiedLine {
            parent,
            id,
            meta: values,
        });
    }
    Ok(lines)
}

fn read_map(map: &LoroMap) -> Result<Vec<(String, CopiedValue)>> {
    map.keys()
        .map(|key| {
            let value = match map.get(&key).context("a key that the map names")? {
                ValueOrContainer::Value(value) => CopiedValue::Plain(value),
                ValueOrContainer::Container(Container::Text(text)) => {
                    let delta = text.to_delta();
                    refuse_unknown_marks(&delta).with_context(|| format!("text {key:?}"))?;
                    CopiedValue::Text(delta)
                }
                ValueOrContainer::Container(Container::Map(map)) => {
                    CopiedValue::Map(read_map(&map)?)
                }
                ValueOrContainer::Container(Container::List(list)) => {
                    CopiedValue::List(read_items(&key, list.len(), |i| list.get(i))?)
                }
                ValueOrContainer::Container(Container::MovableList(list)) => {
                    CopiedValue::MovableList(read_items(&key, list.len(), |i| list.get(i))?)
                }
                ValueOrContainer::Container(other) => {
                    bail!("{key:?} is a container of an unknown kind: {other:?}")
                }
            };
            Ok((key.to_string(), value))
        })
        .collect()
}

/// A document refuses a mark that its style configuration does not name, and
/// it does so in the middle of the write.
fn refuse_unknown_marks(delta: &[TextDelta]) -> Result<()> {
    for part in delta {
        let TextDelta::Insert {
            attributes: Some(attributes),
            ..
        } = part
        else {
            continue;
        };
        if let Some(unknown) = attributes
            .keys()
            .find(|key| !InlineMark::all_loro_keys().contains(&key.as_str()))
        {
            bail!("the mark {unknown:?} is unknown to this version of Holon");
        }
    }
    Ok(())
}

fn read_items(
    key: &str,
    len: usize,
    get: impl Fn(usize) -> Option<ValueOrContainer>,
) -> Result<Vec<LoroValue>> {
    (0..len)
        .map(|i| match get(i) {
            Some(ValueOrContainer::Value(value)) => Ok(value),
            other => bail!("item {i} of the list {key:?} is not a plain value: {other:?}"),
        })
        .collect()
}

fn write_map(map: &LoroMap, values: Vec<(String, CopiedValue)>) -> Result<()> {
    for (key, value) in values {
        match value {
            CopiedValue::Plain(value) => map.insert(&key, value)?,
            CopiedValue::Text(delta) => {
                crate::mergeable_child::ensure_text(map, &key)?.apply_delta(&delta)?
            }
            CopiedValue::Map(values) => {
                write_map(&crate::mergeable_child::ensure_map(map, &key)?, values)?
            }
            CopiedValue::List(items) => {
                let list = map.insert_container(&key, loro::LoroList::new())?;
                for item in items {
                    list.push(item)?;
                }
            }
            CopiedValue::MovableList(items) => {
                let list = map.insert_container(&key, loro::LoroMovableList::new())?;
                for item in items {
                    list.push(item)?;
                }
            }
        }
    }
    Ok(())
}
