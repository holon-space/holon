//! The nodes behind one row.
//!
//! Two devices that make the same id apart leave several live nodes for it in
//! one tree. The person sees one row per id: its [`row_carrier`], under the id
//! that node hangs below. Listing and removing rows must reach the other nodes
//! of the id too.

use std::collections::HashSet;

use anyhow::Result;
use loro::LoroDoc;
use loro::LoroTree;
use loro::TreeID;

use crate::loro_backend::TREE_NAME;
use crate::loro_backend::node_deleted_now;
use crate::loro_backend::row_carrier;
use crate::settled_read::LiveNode;
use crate::settled_read::classify;
use crate::settled_read::get_node_parent;
use crate::shared_tree::MountInfo;
use crate::shared_tree::is_mount_node;
use crate::shared_tree::scan_mount_info;
use crate::stable_id_index::live_carriers;

/// `node`, then every other live node of its id, ascending.
fn nodes_of_same_id(doc: &LoroDoc, tree: &LoroTree, node: TreeID) -> Vec<TreeID> {
    let mut nodes = vec![node];
    if let LiveNode::Settled(sid) = classify(tree, node) {
        nodes.extend(
            live_carriers(doc, &sid)
                .into_iter()
                .filter(|&other| other != node),
        );
    }
    nodes
}

/// The node that is the row of `node`'s id. A mount and a node that carries no
/// id yet have no second node to stand for them.
fn row_of(doc: &LoroDoc, tree: &LoroTree, node: TreeID) -> TreeID {
    if is_mount_node(tree, node) {
        return node;
    }
    row_carrier(tree, nodes_of_same_id(doc, tree, node)).expect("`node` itself is no mount")
}

/// The children of `nodes`, all nodes of one id, node by node in ascending
/// order: the one sibling order that a reader sees. A block placed after its
/// sibling joins that sibling's node, so it stands right behind it here.
pub(crate) fn children_of_all(tree: &LoroTree, mut nodes: Vec<TreeID>) -> Vec<TreeID> {
    nodes.sort();
    nodes
        .into_iter()
        .flat_map(|node| tree.children(node).unwrap_or_default())
        .collect()
}

/// [`children_of_all`] for the id of `parent`. `None` lists the top of the
/// tree.
pub(crate) fn sibling_nodes(doc: &LoroDoc, parent: Option<TreeID>) -> Vec<TreeID> {
    let tree = doc.get_tree(TREE_NAME);
    match parent {
        None => tree.roots(),
        Some(parent) => children_of_all(&tree, nodes_of_same_id(doc, &tree, parent)),
    }
}

/// [`sibling_nodes`] without the nodes whose row stands elsewhere.
pub(crate) fn child_rows(doc: &LoroDoc, parent: Option<TreeID>) -> Vec<TreeID> {
    let tree = doc.get_tree(TREE_NAME);
    sibling_nodes(doc, parent)
        .into_iter()
        .filter(|&node| row_of(doc, &tree, node) == node)
        .collect()
}

/// What deleting a row does to the tree.
struct Removal {
    /// Every node of the row and of the rows below it, parents before children.
    nodes: Vec<TreeID>,
    /// Nodes below those whose row stands outside the deleted one. What hangs
    /// below them shows there, so they stay, at the top of the tree.
    kept: Vec<TreeID>,
}

impl Removal {
    fn plan(doc: &LoroDoc, tree: &LoroTree, node: TreeID) -> Self {
        let mut nodes = Vec::new();
        let mut kept = Vec::new();
        if !node_deleted_now(tree, node) {
            nodes = nodes_of_same_id(doc, tree, node);
        }
        let mut seen: HashSet<TreeID> = nodes.iter().copied().collect();
        let mut next = 0;
        while next < nodes.len() {
            for child in tree.children(nodes[next]).unwrap_or_default() {
                if row_of(doc, tree, child) != child {
                    kept.push(child);
                    continue;
                }
                nodes.extend(
                    nodes_of_same_id(doc, tree, child)
                        .into_iter()
                        .filter(|&node| seen.insert(node)),
                );
            }
            next += 1;
        }
        kept.retain(|node| !seen.contains(node));
        Self { nodes, kept }
    }
}

/// Delete the rows of `rows` with everything that shows below them. Returns
/// whether anything was still there. The caller commits.
pub(crate) fn delete_rows(doc: &LoroDoc, rows: &[TreeID]) -> Result<bool> {
    let tree = doc.get_tree(TREE_NAME);
    let mut deleted = false;
    for &row in rows {
        let removal = Removal::plan(doc, &tree, row);
        // A block's mergeable children are ROOT containers, which a tree
        // delete leaves alive, and a deleted node no longer names them.
        let mut roots = Vec::new();
        for &node in &removal.nodes {
            roots.extend(crate::deleted_container_purge::mergeable_roots_under(
                &tree.get_meta(node)?,
            )?);
        }
        // An undo makes the nodes anew, the last deleted one first, and the
        // smallest node of an id is its row: so a row goes after its twins, and
        // a twin must not go with the node that it hangs below.
        let twins = removal
            .nodes
            .iter()
            .copied()
            .filter(|&node| row_of(doc, &tree, node) != node);
        let to_top: Vec<TreeID> = removal.kept.iter().copied().chain(twins).collect();
        // Any other place could lie below the node itself.
        for node in to_top {
            tree.mov(node, None)?;
        }
        let gone: HashSet<TreeID> = removal.nodes.iter().copied().collect();
        for &node in removal.nodes.iter().rev() {
            let goes_with_parent =
                get_node_parent(&tree, node).is_some_and(|parent| gone.contains(&parent));
            if !goes_with_parent {
                tree.delete(node)?;
            }
        }
        deleted |= !removal.nodes.is_empty();
        crate::deleted_container_purge::purge_roots(doc, &roots)?;
    }
    Ok(deleted)
}

/// Every mount that [`delete_rows`] of `row` would remove.
pub(crate) fn mounts_deleted_with(doc: &LoroDoc, row: TreeID) -> Vec<(TreeID, MountInfo)> {
    let tree = doc.get_tree(TREE_NAME);
    Removal::plan(doc, &tree, row)
        .nodes
        .into_iter()
        .filter_map(|node| Some((node, scan_mount_info(&tree, node)?)))
        .collect()
}
