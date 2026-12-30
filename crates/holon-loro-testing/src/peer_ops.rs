//! Stable-ID-aware operations on Loro-only peers.
//!
//! @pbt kind sut-driver
//! @pbt gen NOT a generator — these are the SUT-side write primitives a
//!   PeerEdit transition drives; peer content distribution lives in
//!   `holon_pbt_core::content_generators::peer_content_strategy`.
//! `pos_codepoint`   is caller-supplied: whether insert/delete positions ever
//! hit 0 / len /   mid-multibyte-cluster boundaries depends entirely on the
//! PeerEdit   generator upstream, not this file.
//!
//! Wraps `multi_peer` helpers with UUID-based block identity so that
//! peer-created blocks carry the same stable IDs as the primary instance.

use holon_loro::STABLE_ID;
use holon_loro::multi_peer;
use loro::LoroDoc;
use loro::TreeID;

/// A lightweight block representation for peer reference state tracking.
#[derive(Debug, Clone)]
pub struct PeerBlock {
    pub stable_id: String,
    pub parent_stable_id: Option<String>,
    pub content: String,
}

/// Read the stable ID from a tree node's metadata. `None` means the node
/// carries no `STABLE_ID` key; a node whose metadata cannot be read at all is a
/// defect (both callers pre-filter deleted nodes), so that fails loud.
pub fn read_node_stable_id(doc: &LoroDoc, node: TreeID) -> Option<String> {
    let tree = doc.get_tree(multi_peer::TREE_NAME);
    let meta = tree
        .get_meta(node)
        .unwrap_or_else(|e| panic!("read_node_stable_id: metadata of live node {node:?}: {e}"));
    meta.get(STABLE_ID).and_then(|v| match v {
        loro::ValueOrContainer::Value(val) => val.as_string().map(|s| s.to_string()),
        _ => None,
    })
}

/// Find a tree node by its stable ID.
pub fn find_node_by_stable_id(doc: &LoroDoc, stable_id: &str) -> Option<TreeID> {
    let tree = doc.get_tree(multi_peer::TREE_NAME);
    for node in tree.get_nodes(false) {
        if matches!(
            node.parent,
            loro::TreeParentId::Deleted | loro::TreeParentId::Unexist
        ) {
            continue;
        }
        if let Some(sid) = read_node_stable_id(doc, node.id)
            && sid == stable_id
        {
            return Some(node.id);
        }
    }
    None
}

/// Every alive node's stable id — the candidate set a failed lookup reports.
fn alive_stable_ids(doc: &LoroDoc) -> Vec<String> {
    peer_alive_blocks(doc)
        .into_iter()
        .map(|b| b.stable_id)
        .collect()
}

/// Create a block on a peer with a specific stable ID.
/// Returns the stable ID.
///
/// `None` means a genuine root create. A `Some(parent)` that does not resolve
/// is a harness defect (an unresolved oracle-only label, or a peer fork missing
/// the node) and panics: silently demoting it to a root create would place the
/// block under the WRONG parent and diverge the SUT from the oracle without any
/// test going red.
pub fn peer_create_block(
    doc: &LoroDoc,
    parent_stable_id: Option<&str>,
    content: &str,
    stable_id: &str,
) -> String {
    let parent = parent_stable_id.map(|pid| {
        find_node_by_stable_id(doc, pid).unwrap_or_else(|| {
            panic!(
                "peer_create_block: parent {pid} not found on this peer (creating {stable_id}); \
                 alive stable ids: {:?}",
                alive_stable_ids(doc)
            )
        })
    });
    multi_peer::create_block_with_id(doc, parent, content, stable_id);
    stable_id.to_string()
}

/// Update a block on a peer by stable ID.
pub fn peer_update_block(doc: &LoroDoc, stable_id: &str, content: &str) {
    let node = find_node_by_stable_id(doc, stable_id)
        .unwrap_or_else(|| panic!("peer_update_block: block {} not found", stable_id));
    multi_peer::update_block(doc, node, content);
}

/// Delete a block on a peer by stable ID.
pub fn peer_delete_block(doc: &LoroDoc, stable_id: &str) {
    let node = find_node_by_stable_id(doc, stable_id)
        .unwrap_or_else(|| panic!("peer_delete_block: block {} not found", stable_id));
    multi_peer::delete_block(doc, node);
}

/// Read all alive blocks from a peer's LoroDoc with their stable IDs.
pub fn peer_alive_blocks(doc: &LoroDoc) -> Vec<PeerBlock> {
    let tree = doc.get_tree(multi_peer::TREE_NAME);
    let mut blocks = Vec::new();
    for node in tree.get_nodes(false) {
        if matches!(
            node.parent,
            loro::TreeParentId::Deleted | loro::TreeParentId::Unexist
        ) {
            continue;
        }
        let Some(stable_id) = read_node_stable_id(doc, node.id) else {
            continue;
        };
        let parent_stable_id = match node.parent {
            loro::TreeParentId::Node(pid) => read_node_stable_id(doc, pid),
            _ => None,
        };
        let content = multi_peer::read_text(&tree, node.id);
        blocks.push(PeerBlock {
            stable_id,
            parent_stable_id,
            content,
        });
    }
    blocks
}

/// Insert text into a block's LoroText container on a peer.
// legacy-convert migration pending — task #12
#[allow(deprecated)]
pub fn peer_insert_text(doc: &LoroDoc, stable_id: &str, pos_codepoint: usize, text: &str) {
    let node = find_node_by_stable_id(doc, stable_id)
        .unwrap_or_else(|| panic!("peer_insert_text: block {} not found", stable_id));
    let tree = doc.get_tree(multi_peer::TREE_NAME);
    let meta = tree.get_meta(node).unwrap();
    let field = multi_peer::content_field_for(&meta);
    let text_container: loro::LoroText = meta.ensure_mergeable_text(field).unwrap();
    text_container.insert(pos_codepoint, text).unwrap();
    doc.commit();
}

/// The editor cell's write of a typed change: the changed span as one char
/// delete and one char insert.
pub fn peer_type_text(doc: &LoroDoc, stable_id: &str, want: &str) {
    let node = find_node_by_stable_id(doc, stable_id)
        .unwrap_or_else(|| panic!("peer_type_text: block {} not found", stable_id));
    let have: Vec<char> = multi_peer::read_text(&doc.get_tree(multi_peer::TREE_NAME), node)
        .chars()
        .collect();
    let want: Vec<char> = want.chars().collect();
    let start = have.iter().zip(&want).take_while(|(a, b)| a == b).count();
    let end = have[start..]
        .iter()
        .rev()
        .zip(want[start..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let deleted = have.len() - start - end;
    if deleted > 0 {
        peer_delete_text(doc, stable_id, start, deleted);
    }
    let inserted: String = want[start..want.len() - end].iter().collect();
    if !inserted.is_empty() {
        peer_insert_text(doc, stable_id, start, &inserted);
    }
}

/// Delete text from a block's LoroText container on a peer.
// legacy-convert migration pending — task #12
#[allow(deprecated)]
pub fn peer_delete_text(
    doc: &LoroDoc,
    stable_id: &str,
    pos_codepoint: usize,
    len_codepoint: usize,
) {
    let node = find_node_by_stable_id(doc, stable_id)
        .unwrap_or_else(|| panic!("peer_delete_text: block {} not found", stable_id));
    let tree = doc.get_tree(multi_peer::TREE_NAME);
    let meta = tree.get_meta(node).unwrap();
    let field = multi_peer::content_field_for(&meta);
    let text_container: loro::LoroText = meta.ensure_mergeable_text(field).unwrap();
    text_container.delete(pos_codepoint, len_codepoint).unwrap();
    doc.commit();
}
