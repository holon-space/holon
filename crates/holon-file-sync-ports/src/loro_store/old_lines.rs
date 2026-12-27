//! What a line that moved to another document still holds in its old one,
//! also when it is deleted there.

use std::collections::HashMap;
use std::collections::HashSet;

use holon_api::EntityUri;
use holon_file_sync::store_port::OldLine;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoredBlock;
use holon_loro::STABLE_ID;
use loro::LoroValue;
use loro::TreeID;
use loro::TreeParentId;
use loro::ValueOrContainer;

use super::reader::Reader;

/// Those of `ids` that a node of this document has, also a deleted one.
pub(super) fn known_ids(r: &Reader, ids: &HashSet<EntityUri>) -> HashSet<EntityUri> {
    let mut known = HashSet::new();
    for n in r.tree().get_nodes(true) {
        if let Ok(meta) = r.tree().get_meta(n.id)
            && let Some(ValueOrContainer::Value(LoroValue::String(id))) = meta.get(STABLE_ID)
        {
            let id = EntityUri::block(&id);
            if ids.contains(&id) {
                known.insert(id);
            }
        }
    }
    known
}

pub(super) fn old_line(r: &Reader, old: &EntityUri) -> anyhow::Result<OldLine> {
    // Deleted nodes too: the stable-id index knows only live ones.
    let nodes = r.tree().get_nodes(true);
    let mut ids: HashMap<TreeID, EntityUri> = HashMap::new();
    let mut kids: HashMap<TreeParentId, Vec<(usize, TreeID)>> = HashMap::new();
    for n in &nodes {
        if let Ok(meta) = r.tree().get_meta(n.id)
            && let Some(ValueOrContainer::Value(LoroValue::String(id))) = meta.get(STABLE_ID)
        {
            ids.insert(n.id, EntityUri::block(&id));
        }
        kids.entry(n.parent).or_default().push((n.index, n.id));
    }
    let mut carriers: Vec<TreeID> = ids
        .iter()
        .filter(|(_, id)| *id == old)
        .map(|(n, _)| *n)
        .collect();
    if carriers.is_empty() {
        return Ok(OldLine {
            old: old.clone(),
            line: None,
            below: Vec::new(),
            alive: false,
        });
    }
    // A line that was put back or that two devices made has more than one
    // node: the first live one is the line, the others go below it.
    let mut live = Vec::new();
    for n in &carriers {
        if !r.tree().is_node_deleted(n)? {
            live.push(*n);
        }
    }
    live.sort();
    carriers.sort();
    let root = live.first().copied().unwrap_or(carriers[0]);
    let alive = !live.is_empty();
    let parent_of = |node: TreeID| -> anyhow::Result<EntityUri> {
        Ok(match r.parent(node) {
            // Loro keeps no parent for a deleted root of a sub-tree.
            None if r.tree().is_node_deleted(&node)? => super::lost_parent(),
            _ => {
                r.place(node)?
                    .ok_or_else(|| {
                        anyhow::anyhow!("the place of {old} in {:?} has no known name", r.name)
                    })?
                    .parent
            }
        })
    };
    let line = r.read_block(root, old, &parent_of(root)?)?;
    let mut below = Vec::new();
    let mut stack = vec![(root, old.clone(), None::<Place>)];
    for other in carriers.iter().filter(|n| **n != root) {
        stack.push((
            *other,
            old.clone(),
            Some(Place {
                parent: parent_of(*other)?,
                after: None,
            }),
        ));
    }
    stack.reverse();
    let mut seen = HashSet::new();
    while let Some((node, id, place)) = stack.pop() {
        if !seen.insert(node) {
            continue;
        }
        if let Some(place) = place {
            below.push(StoredBlock {
                block: r.read_block(node, &id, &place.parent)?,
                place,
            });
        }
        let Some(mut children) = kids.remove(&TreeParentId::Node(node)) else {
            continue;
        };
        children.sort();
        let mut after = None;
        let mut level = Vec::new();
        for (_, child) in children {
            let child_id = ids
                .get(&child)
                .ok_or_else(|| anyhow::anyhow!("a node below {id} has no id: {child:?}"))?
                .clone();
            level.push((
                child,
                child_id.clone(),
                Some(Place {
                    parent: id.clone(),
                    after: after.replace(child_id),
                }),
            ));
        }
        stack.extend(level.into_iter().rev());
    }
    Ok(OldLine {
        old: old.clone(),
        line: Some(line),
        below,
        alive,
    })
}
