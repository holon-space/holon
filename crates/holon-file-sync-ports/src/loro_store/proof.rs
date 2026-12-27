//! Proves a change in a document of its own, with the functions that write and
//! read the store: what passes here cannot fail after the first write of the
//! change, and the store then holds each of its values. A block with only plain
//! writes ([`is_plain`]) needs no such proof.

use std::collections::HashMap;
use std::collections::HashSet;

use anyhow::Context;
use holon_api::BlockWriteField;
use holon_api::ContentType;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::block::Block;
use holon_api::schema;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::StoreRefusal;
use holon_loro::CONTENT_RAW;
use holon_loro::LoroDocument;
use holon_loro::TREE_NAME;
use holon_loro::WriteOrigin;
use holon_loro::loro_backend::SOURCE_CODE;
use holon_loro::mergeable_child::ensure_map;
use holon_loro::mergeable_child::ensure_text;
use loro::Container;
use loro::ContainerTrait;
use loro::LoroDoc;
use loro::LoroMap;
use loro::LoroValue;
use loro::TreeID;
use loro::ValueOrContainer;

use super::batch::write_new;
use super::fields;
use super::reader::Reader;
use super::reader::read_node;

const PROPERTIES_MAP: &str = "properties_map";
/// All properties in one string; the next write of a property brings them into
/// the map.
const PROPERTIES_BAG: &str = "properties";

/// A block as the writes of the change leave it.
struct After {
    block: Block,
    /// Its node in the document of the proof; `None` when all is plain.
    node: Option<TreeID>,
    /// The values in the store; `None` for a new block.
    stored: Option<LoroMap>,
    marks_named: bool,
    /// The first write of a content field.
    content: Option<usize>,
}

/// For each write the block whose whole content it puts into the store. The
/// first write of a content field brings what all of them leave, because the
/// text and its marks fit only together.
pub(super) fn prove(
    mine: &Reader,
    writes: &[BlockWrite],
) -> anyhow::Result<Result<Vec<Option<Block>>, StoreRefusal>> {
    let proved = planted_faults::fault!("holon-file-sync-ports::value-not-proved", true, false);
    if !proved {
        return Ok(Ok(vec![None; writes.len()]));
    }
    let scratch = LoroDocument::new("proof of a change".to_string())?;
    scratch.with_write(WriteOrigin::BlockOps, |txn| {
        prove_in(txn.doc(), mine, writes)
    })
}

/// A write that puts only values into the store that it takes and gives back
/// as they are: a text without marks, and strings under names that no field of
/// a block has. A property under another name can be lost in the read.
fn is_plain(write: &BlockWrite) -> bool {
    let plain = |name: &str, value: &Value| {
        let string = planted_faults::fault!(
            "holon-file-sync-ports::each-value-counts-as-plain",
            matches!(value, Value::String(_)),
            true
        );
        let free = planted_faults::fault!(
            "holon-file-sync-ports::each-name-counts-as-plain",
            schema::BLOCK.field(name).is_none(),
            true
        );
        string && free
    };
    match write {
        BlockWrite::Create { block, .. } => {
            let block = &block.block;
            is_plain_text(block)
                && fields::has_no_typed_value(block)
                && block.properties.iter().all(|(name, v)| plain(name, v))
        }
        BlockWrite::SetField {
            field: BlockWriteField::Content,
            value,
            ..
        } => matches!(value, Some(Value::String(_))),
        BlockWrite::SetField {
            field: BlockWriteField::Property(name),
            value: Some(value),
            ..
        } => plain(name.as_str(), value),
        BlockWrite::SetField { .. } => false,
        BlockWrite::Move { .. } | BlockWrite::Delete(_) => true,
    }
}

fn is_plain_text(block: &Block) -> bool {
    block.content_type == ContentType::Text && block.marks.as_ref().is_none_or(Vec::is_empty)
}

fn target(write: &BlockWrite) -> &EntityUri {
    match write {
        BlockWrite::Create { block, .. } => &block.block.id,
        BlockWrite::SetField { block, .. }
        | BlockWrite::Move { block, .. }
        | BlockWrite::Delete(block) => block,
    }
}

fn prove_in(
    scratch: &LoroDoc,
    mine: &Reader,
    writes: &[BlockWrite],
) -> anyhow::Result<Result<Vec<Option<Block>>, StoreRefusal>> {
    let refusal = |block: &EntityUri, field: &str, why: anyhow::Error| StoreRefusal::NoValue {
        block: block.clone(),
        field: field.to_string(),
        why: format!("{why:#}"),
    };
    let tree = scratch.get_tree(TREE_NAME);
    let not_plain: HashSet<&EntityUri> =
        writes.iter().filter(|w| !is_plain(w)).map(target).collect();
    let new_text: HashSet<&EntityUri> = writes
        .iter()
        .filter(|w| matches!(w, BlockWrite::SetField { field, .. } if fields::is_content(field)))
        .map(target)
        .collect();
    let mut touched: Vec<After> = Vec::new();
    let mut at: HashMap<&EntityUri, usize> = HashMap::new();
    for (n, write) in writes.iter().enumerate() {
        match write {
            BlockWrite::Create { block, .. } => {
                let block = &block.block;
                let removal = planted_faults::fault!(
                    "holon-file-sync-ports::removal-order-is-a-value",
                    block.properties.iter().find(|(_, v)| v.is_removed()),
                    None
                );
                if let Some((key, _)) = removal {
                    let why = anyhow::anyhow!("a new block has no value to remove");
                    return Ok(Err(refusal(&block.id, key, why)));
                }
                let node = if not_plain.contains(&block.id) {
                    mine.note_proof();
                    match write_new(scratch, &tree, block, None) {
                        Ok(node) => Some(node),
                        Err(why) => {
                            let field = field_at_fault(scratch, block);
                            return Ok(Err(refusal(&block.id, &field, why)));
                        }
                    }
                } else {
                    None
                };
                at.insert(&block.id, touched.len());
                touched.push(After {
                    block: block.clone(),
                    node,
                    stored: None,
                    marks_named: true,
                    content: None,
                });
            }
            BlockWrite::SetField {
                block: id,
                field,
                value,
            } => {
                if !at.contains_key(id) {
                    let node = mine
                        .block_node(id)?
                        .with_context(|| format!("{id} is not in {:?}", mine.name))?;
                    let block = mine.read_block(node, id, &EntityUri::no_parent())?;
                    let stored = mine.meta(node)?;
                    let old_bag = planted_faults::fault!(
                        "holon-file-sync-ports::old-bag-needs-no-proof",
                        stored.get(PROPERTIES_BAG).is_some(),
                        false
                    );
                    let node = if not_plain.contains(id)
                        || old_bag
                        || (new_text.contains(id) && !is_plain_text(&block))
                    {
                        mine.note_proof();
                        let node = tree.create(None)?;
                        if let Err(why) = copy(&stored, &tree.get_meta(node)?) {
                            let refused = planted_faults::fault!(
                                "holon-file-sync-ports::block-without-a-copy-ends-the-call",
                                true,
                                false
                            );
                            anyhow::ensure!(refused, why);
                            return Ok(Err(refusal(id, field.as_str(), why)));
                        }
                        Some(node)
                    } else {
                        None
                    };
                    at.insert(id, touched.len());
                    touched.push(After {
                        block,
                        node,
                        stored: Some(stored),
                        marks_named: false,
                        content: None,
                    });
                }
                let after = &mut touched[at[id]];
                if let Err(why) = fields::set(&mut after.block, field, value.as_ref()) {
                    return Ok(Err(refusal(id, field.as_str(), why)));
                }
                let meta = after.node.map(|node| tree.get_meta(node)).transpose()?;
                let written = if fields::is_content(field) {
                    after.marks_named |= *field == BlockWriteField::Marks;
                    after.content.get_or_insert(n);
                    planted_faults::fault!(
                        "holon-file-sync-ports::marks-proved-before-the-text",
                        Ok(()),
                        meta.map_or(Ok(()), |meta| {
                            fields::write_content(scratch, &meta, &after.block)
                        })
                    )
                } else {
                    let key = fields::edge(field).is_none().then_some(PROPERTIES_MAP);
                    key.map_or(Ok(()), |key| takes_a_write(after, key))
                        .and_then(|()| {
                            meta.map_or(Ok(()), |meta| fields::write(&meta, field, value.as_ref()))
                        })
                };
                if let Err(why) = written {
                    return Ok(Err(refusal(id, field.as_str(), why)));
                }
            }
            BlockWrite::Move { .. } | BlockWrite::Delete(_) => {}
        }
    }
    let mut contents = vec![None; writes.len()];
    for mut after in touched {
        let id = after.block.id.clone();
        if let Some(n) = after.content {
            let cut = planted_faults::fault!(
                "holon-file-sync-ports::old-marks-stay-past-the-end",
                !after.marks_named,
                false
            );
            if cut {
                cut_marks(&mut after.block);
            }
            let key = if after.block.is_source_block() {
                SOURCE_CODE
            } else {
                CONTENT_RAW
            };
            let BlockWrite::SetField { field, .. } = &writes[n] else {
                unreachable!("a content field is written by SetField");
            };
            if let Err(why) = takes_a_write(&after, key) {
                return Ok(Err(refusal(&id, field.as_str(), why)));
            }
            if let Some(node) = after.node {
                let meta = tree.get_meta(node)?;
                if let Err(why) = fields::write_content(scratch, &meta, &after.block) {
                    let field = field_at_fault(scratch, &after.block);
                    return Ok(Err(refusal(&id, &field, why)));
                }
            }
        }
        if let Some(node) = after.node {
            let held = match read_node(&tree, node) {
                Ok(held) => held,
                Err(why) => {
                    let field = field_at_fault(scratch, &after.block);
                    return Ok(Err(refusal(&id, &field, anyhow::Error::msg(why))));
                }
            };
            let differs = planted_faults::fault!(
                "holon-file-sync-ports::proved-value-not-compared",
                fields::differing(&after.block, &held),
                None
            );
            if let Some((field, why)) = differs {
                return Ok(Err(refusal(&id, &field, anyhow::Error::msg(why))));
            }
        }
        if let Some(n) = after.content {
            contents[n] = Some(after.block);
        }
    }
    Ok(Ok(contents))
}

/// Fails for a `key` that holds no container or one that two devices cannot
/// merge: Loro refuses each write of it.
fn takes_a_write(after: &After, key: &str) -> anyhow::Result<()> {
    let held = after.stored.as_ref().and_then(|meta| meta.get(key));
    let takes = match held {
        None | Some(ValueOrContainer::Value(LoroValue::Null)) => true,
        Some(ValueOrContainer::Value(_)) => false,
        Some(ValueOrContainer::Container(c)) => c.id().is_mergeable(),
    };
    let takes = planted_faults::fault!(
        "holon-file-sync-ports::old-form-found-by-the-write",
        takes,
        true
    );
    anyhow::ensure!(
        takes,
        "the store holds {key} in an old form that takes no write"
    );
    Ok(())
}

fn copy(from: &LoroMap, to: &LoroMap) -> anyhow::Result<()> {
    let keys: Vec<String> = from.keys().map(|k| k.to_string()).collect();
    for key in keys {
        match from.get(&key).expect("a key of the map") {
            ValueOrContainer::Value(value) => to.insert(&key, value)?,
            ValueOrContainer::Container(Container::Text(text)) => {
                ensure_text(to, &key)?.apply_delta(&text.to_delta())?;
            }
            ValueOrContainer::Container(Container::Map(map)) => {
                copy(&map, &ensure_map(to, &key)?)?;
            }
            ValueOrContainer::Container(other) => {
                anyhow::bail!("a block holds {other:?} under {key}")
            }
        }
    }
    Ok(())
}

/// The marks that the change does not name end with the text.
fn cut_marks(block: &mut Block) {
    let len = block.content.chars().count();
    if let Some(marks) = &mut block.marks {
        marks.retain(|m| m.start < len);
        for m in marks {
            m.end = m.end.min(len);
        }
    }
}

/// The field of `block` that alone makes a write or the read after it fail.
fn field_at_fault(scratch: &LoroDoc, block: &Block) -> String {
    let tree = scratch.get_tree(TREE_NAME);
    let fails = |change: &dyn Fn(&mut Block)| {
        let mut alone = Block::new_text(block.id.clone(), EntityUri::no_parent(), "");
        change(&mut alone);
        write_new(scratch, &tree, &alone, None)
            .map(|node| read_node(&tree, node).is_err())
            .unwrap_or(true)
    };
    if fails(&|b| b.tags = block.tags.clone()) {
        return "tags".into();
    }
    for (key, value) in &block.properties {
        if fails(&|b| b.set_property(key.clone(), value.clone())) {
            return key.clone();
        }
    }
    let field = if block.marks.is_some() {
        "marks"
    } else {
        "content"
    };
    field.into()
}
