//! Shared tree management: extract subtrees for collaboration via
//! fork-and-prune.
//!
//! The fork-and-prune algorithm:
//! 1. Reparent the subtree root to tree root (CRITICAL: must happen before
//!    parent deletion)
//! 2. Fork the global LoroDoc
//! 3. Collect all TreeIDs to keep (the subtree)
//! 4. Delete everything else from the forked doc
//! 5. Export as shallow_snapshot (optionally preserving recent history)
//! 6. Import into a fresh LoroDoc → the shared tree
//!
//! In the original (personal) tree, the extracted subtree is replaced with a
//! mount node that references the shared tree's ID.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use loro::ExportMode;
use loro::Frontiers;
use loro::LoroDoc;
use loro::LoroTree;
use loro::LoroValue;
use loro::TreeID;
use loro::TreeParentId;
use loro::ValueOrContainer;

use crate::container_registry::ROOT_CONTAINER_ID;
use crate::loro_backend::TREE_NAME;

/// The id of a shared tree. Store paths under `shares/` are built from it, and
/// a peer controls it (tickets, invites, synced mount meta), so it holds only
/// `[A-Za-z0-9_-]`: never empty, no separator, no `.`.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(try_from = "String", into = "String")]
pub struct SharedTreeId(String);

const fn is_shared_tree_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if !(b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
            return false;
        }
        i += 1;
    }
    !bytes.is_empty()
}

const _: () = assert!(is_shared_tree_id(ROOT_CONTAINER_ID));

impl SharedTreeId {
    pub fn new_random() -> Self {
        // ALLOW(identity_minting): names a replication container, not an
        // entity.
        Self(uuid::Uuid::new_v4().to_string())
    }

    /// The root container, the whole vault's global tree.
    pub fn root() -> Self {
        Self(ROOT_CONTAINER_ID.to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("shared tree id {0:?} must match [A-Za-z0-9_-]+")]
pub struct InvalidSharedTreeId(pub String);

impl TryFrom<String> for SharedTreeId {
    type Error = InvalidSharedTreeId;

    fn try_from(id: String) -> std::result::Result<Self, Self::Error> {
        if is_shared_tree_id(&id) {
            Ok(Self(id))
        } else {
            Err(InvalidSharedTreeId(id))
        }
    }
}

impl From<SharedTreeId> for String {
    fn from(id: SharedTreeId) -> Self {
        id.0
    }
}

impl std::ops::Deref for SharedTreeId {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl std::borrow::Borrow<str> for SharedTreeId {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SharedTreeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Every id [`SharedTreeId`] accepts: the full charset, any length from 1.
#[cfg(any(test, feature = "test-helpers"))]
pub fn arb_shared_tree_id() -> impl proptest::strategy::Strategy<Value = SharedTreeId> {
    use proptest::strategy::Strategy;
    "[A-Za-z0-9_-]{1,40}".prop_map(|id| SharedTreeId::try_from(id).unwrap())
}

/// Registry that maps shared_tree_id → LoroDoc for mount-node traversal.
/// LoroBackend uses this to follow mount nodes into shared trees transparently.
pub trait SharedTreeStore: Send + Sync {
    /// Look up a shared tree's LoroDoc by its shared_tree_id.
    fn get_shared_doc(&self, shared_tree_id: &str) -> Option<Arc<LoroDoc>>;

    /// List all shared tree IDs currently in the store.
    fn shared_tree_ids(&self) -> Vec<String>;

    /// True for a share whose document failed to load at boot: its mount's
    /// children are then read from the SQL cache, and writes under it refused.
    fn load_failed(&self, shared_tree_id: &str) -> bool;

    /// What takes a share off this device. `None` when no share backend is
    /// attached, so nothing can tear a share down.
    fn exit(&self) -> Option<Arc<dyn ShareExit>>;
}

/// Takes a share off this device, as a delete of its mount does: its
/// placement, workers, projected rows and local snapshot go. A recipient
/// leaves the share and every other peer keeps its copy; an owner revokes it.
#[async_trait::async_trait]
pub trait ShareExit: Send + Sync {
    async fn exit(&self, shared_tree_id: &str, root: ExitRoot) -> Result<()>;
}

/// What a [`ShareExit`] may take off this device with the share's root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitRoot {
    WithSubtree,
    /// The exit refuses, before tearing anything down, when the root has a
    /// child.
    Leaf,
}

/// Simple in-memory implementation of SharedTreeStore for testing.
pub struct InMemorySharedTreeStore {
    trees: std::collections::HashMap<String, Arc<LoroDoc>>,
}

impl Default for InMemorySharedTreeStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemorySharedTreeStore {
    pub fn new() -> Self {
        Self {
            trees: std::collections::HashMap::new(),
        }
    }

    pub fn insert(&mut self, shared_tree_id: String, doc: LoroDoc) {
        self.trees.insert(shared_tree_id, Arc::new(doc));
    }

    pub fn insert_arc(&mut self, shared_tree_id: String, doc: Arc<LoroDoc>) {
        self.trees.insert(shared_tree_id, doc);
    }
}

impl SharedTreeStore for InMemorySharedTreeStore {
    fn get_shared_doc(&self, shared_tree_id: &str) -> Option<Arc<LoroDoc>> {
        self.trees.get(shared_tree_id).cloned()
    }

    fn shared_tree_ids(&self) -> Vec<String> {
        self.trees.keys().cloned().collect()
    }

    fn load_failed(&self, _: &str) -> bool {
        false
    }

    fn exit(&self) -> Option<Arc<dyn ShareExit>> {
        None
    }
}

// Mount node metadata keys
pub(crate) const MOUNT_KIND: &str = "mount_kind";
const MOUNT_KIND_VALUE: &str = "shared_tree";
const MOUNT_SHARED_TREE_ID: &str = "shared_tree_id";
const MOUNT_SHARED_ROOT: &str = "shared_root";
/// Every meta key that decides whether, and of which share, a node is a mount.
pub(crate) const MOUNT_META_KEYS: [&str; 3] = [MOUNT_KIND, MOUNT_SHARED_TREE_ID, MOUNT_SHARED_ROOT];

// Share-property keys live canonically in `holon-api::share_props` so every
// layer (share backend, org write-back, SQL projection) agrees on one spelling.
// Re-exported here for this crate's existing `shared_tree::SHARE_ROLE_*` /
// `shared_tree::SHARED_TREE_ID_PROPERTY` call sites.
pub use holon_api::share_props::SHARE_ROLE_MOUNT;
pub use holon_api::share_props::SHARE_ROLE_PROPERTY;
pub use holon_api::share_props::SHARED_TREE_ID_PROPERTY;

/// Result of extracting a subtree for sharing.
pub struct ExtractedSubtree {
    /// The shared LoroDoc containing only the extracted subtree
    pub shared_doc: LoroDoc,
    /// TreeID of the subtree root in the shared doc (same as in the original)
    pub subtree_root: TreeID,
    /// Number of nodes in the extracted subtree
    pub node_count: usize,
    /// Size of the shared doc snapshot in bytes
    pub snapshot_size: usize,
}

/// Controls how much history to preserve in the extracted subtree.
pub enum HistoryRetention {
    /// Keep all history (including operations on now-deleted non-subtree
    /// nodes). Largest output but preserves full undo history of the
    /// subtree.
    Full,
    /// Keep history from a specific frontier forward.
    /// Use `doc.oplog_frontiers()` captured before edits you want to preserve.
    Since(Frontiers),
    /// Discard all history. Only current state is preserved.
    /// Smallest output. Use when history doesn't matter (e.g., one-time
    /// sharing).
    None,
}

/// Extract a subtree from a LoroDoc into a new independent shared LoroDoc.
///
/// The source doc is NOT modified — the caller is responsible for replacing the
/// subtree with a mount node in the source doc after extraction.
///
/// The subtree root is reparented to the tree root in the forked copy before
/// pruning, so the shared doc has the subtree as a top-level root.
pub fn extract_subtree(
    source_doc: &LoroDoc,
    subtree_root: TreeID,
    retention: HistoryRetention,
) -> Result<ExtractedSubtree> {
    let forked = source_doc.fork();
    let tree = forked.get_tree(TREE_NAME);

    // Step 1: Reparent subtree to tree root.
    // CRITICAL: LoroTree.delete() hides all descendants. If we delete the
    // parent before reparenting, the subtree becomes invisible.
    tree.mov(subtree_root, None::<TreeID>)
        .context("Failed to reparent subtree root to tree root")?;
    forked.commit();

    // Step 2: Collect all node IDs to keep (the subtree)
    let keep = collect_subtree_ids(&tree, subtree_root);
    let node_count = keep.len();

    // Step 3: Collect ALL root-level nodes and their descendants, delete
    // non-subtree ones. We iterate roots to find all top-level trees, then walk
    // each one.
    let all_roots: Vec<TreeID> = tree.roots();
    let mut to_delete: Vec<TreeID> = Vec::new();
    for root in &all_roots {
        if !keep.contains(root) {
            to_delete.push(*root);
        }
        // Also find descendants of roots that aren't in keep
        collect_non_subtree_descendants(&tree, *root, &keep, &mut to_delete);
    }

    // Name every pruned node's root containers, then empty its content, BEFORE
    // deleting any node: deleting a node also deletes its descendants'
    // containers, a deleted container rejects further ops, and `meta.delete`
    // inside `empty_child_containers` unnames the roots. All of `to_delete` is
    // still alive at this point.
    let mut pruned_roots = Vec::new();
    for node in &to_delete {
        pruned_roots.extend(crate::deleted_container_purge::subtree_roots(&tree, *node)?);
    }
    for node in &to_delete {
        let meta = tree
            .get_meta(*node)
            .with_context(|| format!("meta of pruned node {node:?}"))?;
        empty_child_containers(&meta).with_context(|| format!("pruning content of {node:?}"))?;
    }

    for node in &to_delete {
        // Nodes may already be hidden (descendant of a deleted parent),
        // but delete is idempotent for already-deleted nodes.
        let _ = tree.delete(*node);
    }
    // Emptying leaves the root containers alive with their op history; purging
    // removes them, which is what keeps a pruned sibling's style-op payloads
    // out of the shallow snapshot.
    crate::deleted_container_purge::purge_roots(&forked, &pruned_roots)?;
    forked.commit();

    // Step 4: Export based on retention policy
    let snapshot = match retention {
        HistoryRetention::Full => forked
            .export(ExportMode::Snapshot)
            .context("Failed to export full snapshot")?,
        HistoryRetention::Since(frontiers) => forked
            .export(ExportMode::shallow_snapshot(&frontiers))
            .context("Failed to export shallow snapshot")?,
        HistoryRetention::None => {
            let current_frontiers = forked.oplog_frontiers();
            forked
                .export(ExportMode::shallow_snapshot(&current_frontiers))
                .context("Failed to export state-only snapshot")?
        }
    };

    let snapshot_size = snapshot.len();

    // Step 5: Import into a fresh LoroDoc.
    let shared_doc = crate::loro_backend::styled_loro_doc();
    shared_doc.set_peer_id(rand::random::<u64>())?;
    shared_doc
        .import(&snapshot)
        .context("Failed to import snapshot into shared doc")?;

    Ok(ExtractedSubtree {
        shared_doc,
        subtree_root,
        node_count,
        snapshot_size,
    })
}

/// After extraction, compact the source doc by creating a shallow snapshot.
/// This reclaims space from the extracted subtree's history.
///
/// Returns the compacted LoroDoc (caller should replace their reference).
pub fn gc_after_extraction(source_doc: &LoroDoc) -> Result<LoroDoc> {
    source_doc.commit();
    let current_frontiers = source_doc.oplog_frontiers();
    let shallow = source_doc
        .export(ExportMode::shallow_snapshot(&current_frontiers))
        .context("Failed to export shallow snapshot for GC")?;

    let compacted = crate::loro_backend::styled_loro_doc();
    compacted.set_peer_id(rand::random::<u64>())?;
    compacted
        .import(&shallow)
        .context("Failed to import shallow snapshot for GC")?;

    Ok(compacted)
}

/// Collect all TreeIDs in the subtree rooted at `root` (inclusive).
/// Uses an iterative BFS to avoid stack overflow on deep trees.
fn collect_subtree_ids(tree: &LoroTree, root: TreeID) -> HashSet<TreeID> {
    let mut result = HashSet::new();
    let mut queue = vec![root];

    while let Some(node) = queue.pop() {
        result.insert(node);
        for child in tree.children(node).unwrap_or_default() {
            queue.push(child);
        }
    }

    result
}

/// Clear every container hanging off a tree node's `meta` map, and drop the map
/// entries that point at them.
///
/// Mergeable children live at deterministic ROOT container ids rather than
/// under their logical parent, so nothing about deleting the tree node reaches
/// them.
///
/// Deleting a text's characters keeps them out of the exported bytes; its style
/// spans are not, so `extract_subtree` follows this with
/// [`crate::deleted_container_purge::purge_roots`] — see
/// [`tests::none_retention_does_not_leak_sibling_mark_payloads_at_byte_level`].
fn empty_child_containers(meta: &loro::LoroMap) -> Result<()> {
    let keys: Vec<String> = match meta.get_value() {
        LoroValue::Map(m) => m.keys().cloned().collect(),
        other => bail!("tree node meta is not a map: {other:?}"),
    };

    for key in keys {
        // Plain values need no clearing: they live IN the meta map, which dies
        // with the tree node. Only containers outlive it.
        let Some(ValueOrContainer::Container(container)) = meta.get(&key) else {
            continue;
        };
        match container {
            loro::Container::Text(t) => {
                let len = t.len_unicode();
                if len > 0 {
                    t.delete(0, len)?;
                }
            }
            loro::Container::Map(m) => empty_child_containers(&m)?,
            loro::Container::List(l) => {
                for i in (0..l.len()).rev() {
                    l.delete(i, 1)?;
                }
            }
            loro::Container::MovableList(l) => {
                for i in (0..l.len()).rev() {
                    l.delete(i, 1)?;
                }
            }
            other => bail!("unexpected container kind under tree node meta {key:?}: {other:?}"),
        }
        meta.delete(&key)?;
    }
    Ok(())
}

/// Collect descendants of `node` that are NOT in `keep`, adding them to
/// `to_delete`. Iterative to avoid stack overflow.
fn collect_non_subtree_descendants(
    tree: &LoroTree,
    node: TreeID,
    keep: &HashSet<TreeID>,
    to_delete: &mut Vec<TreeID>,
) {
    let mut queue = vec![node];

    while let Some(current) = queue.pop() {
        for child in tree.children(current).unwrap_or_default() {
            if !keep.contains(&child) {
                to_delete.push(child);
            }
            queue.push(child);
        }
    }
}

// -- Mount node management --

/// Information about a mount node pointing to a shared tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountInfo {
    /// Unique identifier for the shared tree (used to look up the shared
    /// LoroDoc)
    pub shared_tree_id: SharedTreeId,
    /// TreeID of the root node in the shared tree
    pub shared_root: TreeID,
    /// What the mount places, as recorded on it.
    pub kind: KindRecord,
    /// Which side of the share this device is. `None` only on a mount written
    /// before the role was recorded — nothing can recover it afterwards.
    pub role: Option<MountRole>,
}

impl MountInfo {
    /// The block id a page share is known by — its page. `None` for any other
    /// mount, which is known by its own id.
    pub fn placed_page(&self) -> Option<holon_api::EntityUri> {
        match &self.kind {
            KindRecord::Recorded(ShareKind::Page { root }) => {
                Some(holon_api::EntityUri::block(root))
            }
            _ => None,
        }
    }

    /// The recorded kind, or an error naming what is wrong with the record.
    pub fn kind(&self) -> Result<&ShareKind> {
        match &self.kind {
            KindRecord::Recorded(kind) => Ok(kind),
            KindRecord::Unrecorded => bail!(
                "the mount of shared tree {} records no share kind",
                self.shared_tree_id
            ),
            KindRecord::Corrupt(why) => bail!(
                "the mount of shared tree {} records an unreadable share kind: {why}",
                self.shared_tree_id
            ),
        }
    }
}

/// A mount's share-kind record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KindRecord {
    Recorded(ShareKind),
    /// A mount written before kinds were recorded; rehydration records it
    /// (`record_share_kind`).
    Unrecorded,
    Corrupt(String),
}

/// What a share places, fixed when the share is made. Recorded in the shared
/// doc (so every peer reads the sharer's decision) and on each device's mount
/// (so every reader on that device reads one field, never the root's mutable
/// `Page` tag).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareKind {
    /// A page share: the page keeps its identity, and `root` is its bare
    /// stable id — the handle the user knows the share by.
    Page { root: String },
    /// A block share: the block hangs under a synthetic container page, which
    /// is the mount's own row.
    Block,
}

/// This device's side of a share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountRole {
    /// The device that shared the subtree.
    Owner,
    /// A device that accepted a ticket for it.
    Recipient,
}

impl MountRole {
    fn as_str(self) -> &'static str {
        match self {
            MountRole::Owner => "owner",
            MountRole::Recipient => "recipient",
        }
    }
}

const SHARE_RECORD_MAP: &str = "share";
const SHARE_KIND_KEY: &str = "kind";
const SHARE_ROOT_KEY: &str = "root";
const SHARE_KIND_PAGE: &str = "page";
const SHARE_KIND_BLOCK: &str = "block";
const MOUNT_ROLE: &str = "mount_role";

/// The mount meta keys a later write can change a mount's answer to "which
/// document is this mount's file" with.
pub(crate) const MOUNT_DOCUMENT_KEYS: [&str; 3] = [
    crate::loro_backend::STABLE_ID,
    SHARE_KIND_KEY,
    SHARE_ROOT_KEY,
];

fn write_kind(map: &loro::LoroMap, kind: &ShareKind) -> Result<()> {
    match kind {
        ShareKind::Page { root } => {
            map.insert(SHARE_KIND_KEY, SHARE_KIND_PAGE)?;
            map.insert(SHARE_ROOT_KEY, root.as_str())?;
        }
        ShareKind::Block => map.insert(SHARE_KIND_KEY, SHARE_KIND_BLOCK)?,
    }
    Ok(())
}

fn read_kind(get: impl Fn(&str) -> Option<ValueOrContainer>) -> Result<Option<ShareKind>> {
    let string = |key: &str| match get(key) {
        Some(ValueOrContainer::Value(LoroValue::String(s))) => Some(s.to_string()),
        _ => None,
    };
    match string(SHARE_KIND_KEY).as_deref() {
        None => Ok(None),
        Some(SHARE_KIND_BLOCK) => Ok(Some(ShareKind::Block)),
        Some(SHARE_KIND_PAGE) => {
            let root =
                string(SHARE_ROOT_KEY).context("a page share's record names no root page")?;
            Ok(Some(ShareKind::Page { root }))
        }
        Some(other) => bail!("unknown share kind {other:?}"),
    }
}

/// Record the share's kind in the shared doc itself — the sharer's decision,
/// which every recipient copies onto its own mount. Commits the shared doc.
pub fn write_share_record(shared_doc: &LoroDoc, kind: &ShareKind) -> Result<()> {
    write_kind(&shared_doc.get_map(SHARE_RECORD_MAP), kind)?;
    shared_doc.commit();
    Ok(())
}

/// The share kind the sharer recorded in the shared doc, `None` for a share
/// made before the record existed.
pub fn read_share_record(shared_doc: &LoroDoc) -> Result<Option<ShareKind>> {
    let map = shared_doc.get_map(SHARE_RECORD_MAP);
    read_kind(|key| map.get(key))
}

/// Remove the kind from a record map, as a share or mount written before
/// kinds were recorded looks.
#[cfg(test)]
pub(crate) fn erase_kind(map: &loro::LoroMap) -> Result<()> {
    map.delete(SHARE_KIND_KEY)?;
    map.delete(SHARE_ROOT_KEY)?;
    Ok(())
}

/// A shared doc as a share made before kinds were recorded carries it.
#[cfg(test)]
pub(crate) fn erase_share_record(shared_doc: &LoroDoc) -> Result<()> {
    erase_kind(&shared_doc.get_map(SHARE_RECORD_MAP))?;
    shared_doc.commit();
    Ok(())
}

/// Record on `mount` what it places and which side of the share this device is.
pub fn record_mount(
    tree: &LoroTree,
    mount: TreeID,
    kind: &ShareKind,
    role: MountRole,
) -> Result<()> {
    let meta = tree.get_meta(mount).context("mount node metadata")?;
    write_kind(&meta, kind)?;
    meta.insert(MOUNT_ROLE, role.as_str())?;
    Ok(())
}

/// A mount's meta as a mount written before roles were recorded has it.
#[cfg(test)]
pub(crate) fn erase_role(meta: &loro::LoroMap) -> Result<()> {
    Ok(meta.delete(MOUNT_ROLE)?)
}

/// Record the kind on a mount written before kinds were recorded. The role
/// stays unrecorded: nothing on this device says which side it was.
pub fn record_share_kind(tree: &LoroTree, mount: TreeID, kind: &ShareKind) -> Result<()> {
    write_kind(&tree.get_meta(mount).context("mount node metadata")?, kind)
}

/// Why `share_subtree` refuses a block: v1 forbids nested and overlapping
/// shares (ADR 0028 A7).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NestedShareRefusal {
    #[error(
        "cannot share {id}: it contains {mount}, which is already shared, and a share cannot \
         contain another share. {}",
        holon_conditions::condition_detail::UNSHARING_DELETES_GUEST_COPY
    )]
    ContainsShare { id: String, mount: String },
    #[error(
        "cannot share {id}: it is already inside shared tree {shared_tree_id}. Everyone in that \
         share sees it already; shares cannot nest."
    )]
    InsideShare { id: String, shared_tree_id: String },
}

/// A mount strictly below `root`, if any.
/// A leaf has no children entry, so `children` answers `None` for it; only
/// a `root` absent from the tree is an error.
pub fn first_mount_below(tree: &LoroTree, root: TreeID) -> Result<Option<TreeID>> {
    if !tree.contains(root) {
        bail!("first_mount_below: {root:?} is not a node of this tree");
    }
    let mut queue = vec![root];
    while let Some(node) = queue.pop() {
        for child in tree.children(node).into_iter().flatten() {
            if is_mount_node(tree, child) {
                return Ok(Some(child));
            }
            queue.push(child);
        }
    }
    Ok(None)
}

/// Every live mount in `doc`: a shared doc that holds one is a nested share
/// (ADR 0028 A7).
pub fn live_mounts(doc: &LoroDoc) -> std::collections::HashSet<TreeID> {
    let tree = doc.get_tree(TREE_NAME);
    tree.get_nodes(false)
        .into_iter()
        .filter(|n| !matches!(n.parent, TreeParentId::Deleted | TreeParentId::Unexist))
        .map(|n| n.id)
        .filter(|&node| is_mount_node(&tree, node))
        .collect()
}

/// Result of a share_subtree operation: extraction + mount replacement.
pub struct ShareResult {
    pub extracted: ExtractedSubtree,
    /// The mount node created in the source tree
    pub mount_node: TreeID,
    /// The unique shared tree ID assigned to this collaboration
    pub shared_tree_id: SharedTreeId,
}

/// Phase A of the share: the shared doc has been forked off, but the
/// source doc is still untouched. Persistence of `shared_doc` can now
/// succeed or fail without leaving the source in a partial state.
///
/// Pass to [`commit_share_prune`] once the shared snapshot is durable.
pub struct ExtractedShare {
    pub shared_doc: LoroDoc,
    /// TreeID of the root in the shared doc (== source's subtree_root).
    pub shared_root: TreeID,
    /// TreeID of the subtree root in the source doc (to be pruned).
    pub subtree_root_in_source: TreeID,
    /// Parent of the subtree in the source doc. None = was a root.
    pub parent_in_source: Option<TreeID>,
    pub shared_tree_id: SharedTreeId,
    pub node_count: usize,
    pub snapshot_size: usize,
    /// Whether the source's own copy of the shared content is unrecoverable —
    /// true for [`HistoryRetention::None`], which discards the lineage
    /// merge-back needs (see
    /// [`tests::none_retention_reintegration_fails_loudly`]).
    /// [`commit_share_prune`] purges the copy only then: under `Full`/`Since`
    /// it is the substrate `unmount(.., Some(..))` merges the collaboration
    /// back onto.
    pub source_copy_is_dead: bool,
}

/// Phase A (non-destructive): fork the source doc, extract the subtree
/// into a new shared `LoroDoc`, but **do not** modify the source doc.
///
/// The caller must subsequently call [`commit_share_prune`] to apply
/// the destructive half (delete subtree + create mount node). Splitting
/// these phases lets the caller persist the shared snapshot *between*
/// them: if the snapshot save fails, the caller drops the returned
/// `ExtractedShare` and the source doc is untouched — no rollback.
pub fn extract_for_share(
    source_doc: &LoroDoc,
    subtree_root: TreeID,
    parent_in_source: Option<TreeID>,
    shared_tree_id: SharedTreeId,
    retention: HistoryRetention,
) -> Result<ExtractedShare> {
    let source_copy_is_dead = matches!(retention, HistoryRetention::None);
    let extracted = extract_subtree(source_doc, subtree_root, retention)?;
    Ok(ExtractedShare {
        shared_doc: extracted.shared_doc,
        shared_root: extracted.subtree_root,
        subtree_root_in_source: subtree_root,
        parent_in_source,
        shared_tree_id,
        node_count: extracted.node_count,
        snapshot_size: extracted.snapshot_size,
        source_copy_is_dead,
    })
}

/// Phase B (destructive): delete the subtree from the source doc,
/// create a mount node at the original position, and commit the source
/// doc. Returns the new mount node's `TreeID`.
///
/// When the source's copy of the shared content is dead
/// ([`ExtractedShare::source_copy_is_dead`]) the deleted blocks' root
/// containers are purged too: the tree delete alone leaves them alive holding
/// the plaintext, which every later export of the source carries — including
/// the fork a later share of an unrelated subtree is cut from, where they are
/// no longer reachable from any node and so escape [`extract_subtree`]'s purge.
pub fn commit_share_prune(source_doc: &LoroDoc, extracted: &ExtractedShare) -> Result<TreeID> {
    let tree = source_doc.get_tree(TREE_NAME);
    // Name the roots BEFORE the delete: it cascades to descendants, and a gone
    // node no longer names its roots.
    let pruned_roots = if extracted.source_copy_is_dead {
        crate::deleted_container_purge::subtree_roots(&tree, extracted.subtree_root_in_source)?
    } else {
        Vec::new()
    };
    tree.delete(extracted.subtree_root_in_source)
        .context("Failed to delete subtree from source after extraction")?;
    crate::deleted_container_purge::purge_roots(source_doc, &pruned_roots)?;

    let mount_node = create_mount_node(
        &tree,
        extracted.parent_in_source,
        &extracted.shared_tree_id,
        extracted.shared_root,
    )?;
    // Deliberately does NOT commit. The caller owns the flush, because only it
    // knows the write scope's `WriteOrigin` — a commit here would land under
    // whatever Loro happens to have armed, which after the fork's implicit
    // commit is nothing at all.
    Ok(mount_node)
}

/// Extract a subtree and replace it with a mount node in the source doc.
///
/// This is the one-shot, back-compat helper. New callers that need to
/// persist the shared snapshot between phases should use
/// [`extract_for_share`] + [`commit_share_prune`] directly.
pub fn share_subtree(
    source_doc: &LoroDoc,
    subtree_root: TreeID,
    parent_in_source: Option<TreeID>,
    shared_tree_id: SharedTreeId,
    retention: HistoryRetention,
) -> Result<ShareResult> {
    let extracted = extract_for_share(
        source_doc,
        subtree_root,
        parent_in_source,
        shared_tree_id,
        retention,
    )?;
    let mount_node = commit_share_prune(source_doc, &extracted)?;
    // `commit_share_prune` leaves the flush to its caller; this back-compat
    // helper takes a raw doc, so it has no write scope to label the commit.
    source_doc.commit();

    // Rebuild the legacy `ShareResult` shape from the two-phase output.
    let ExtractedShare {
        shared_doc,
        shared_root,
        shared_tree_id,
        node_count,
        snapshot_size,
        ..
    } = extracted;

    Ok(ShareResult {
        extracted: ExtractedSubtree {
            shared_doc,
            subtree_root: shared_root,
            node_count,
            snapshot_size,
        },
        mount_node,
        shared_tree_id,
    })
}

/// Create a mount node in a tree that references a shared tree.
pub fn create_mount_node(
    tree: &LoroTree,
    parent: Option<TreeID>,
    shared_tree_id: &SharedTreeId,
    shared_root: TreeID,
) -> Result<TreeID> {
    debug_assert!(
        find_mount_node(tree, shared_tree_id).is_none(),
        "shared tree {shared_tree_id} already has a live mount in this doc"
    );
    let mount = tree.create(parent).context("Failed to create mount node")?;
    let meta = tree
        .get_meta(mount)
        .context("Failed to get mount node metadata")?;
    meta.insert(MOUNT_KIND, MOUNT_KIND_VALUE)?;
    meta.insert(MOUNT_SHARED_TREE_ID, shared_tree_id.as_str())?;
    meta.insert(
        MOUNT_SHARED_ROOT,
        format!("{}:{}", shared_root.peer, shared_root.counter),
    )?;
    Ok(mount)
}

/// Check if a tree node is a mount node.
pub fn is_mount_node(tree: &LoroTree, node: TreeID) -> bool {
    let meta = match tree.get_meta(node) {
        Ok(m) => m,
        Err(_) => return false,
    };
    matches!(
        meta.get(MOUNT_KIND),
        Some(ValueOrContainer::Value(LoroValue::String(s))) if s.as_ref() == MOUNT_KIND_VALUE
    )
}

/// Every mount node at or under `root` in `tree`, with its record.
pub fn mounts_in_subtree(tree: &LoroTree, root: TreeID) -> Vec<(TreeID, MountInfo)> {
    let mut mounts = Vec::new();
    let mut queue = vec![root];
    while let Some(node) = queue.pop() {
        queue.extend(tree.children(node).unwrap_or_default());
        if let Some(info) = scan_mount_info(tree, node) {
            mounts.push((node, info));
        }
    }
    mounts
}

/// The live mount node that places shared tree `shared_tree_id` in `tree`.
/// One share has at most one mount per tree: a second accept of a mounted share
/// is refused (`accept_shared_subtree`).
pub fn find_mount_node(tree: &LoroTree, shared_tree_id: &str) -> Option<TreeID> {
    tree.get_nodes(false)
        .into_iter()
        .filter(|n| !matches!(n.parent, TreeParentId::Deleted | TreeParentId::Unexist))
        .find(|n| {
            scan_mount_info(tree, n.id)
                .is_some_and(|info| info.shared_tree_id.as_str() == shared_tree_id)
        })
        .map(|n| n.id)
}

/// A mount whose recorded shared tree id does not parse. The id comes from
/// synced meta, so a peer can plant one.
#[derive(Debug, thiserror::Error)]
#[error("mount node {node:?} records an unusable shared tree id: {source}")]
pub struct UnparsableMountId {
    pub node: TreeID,
    pub source: InvalidSharedTreeId,
}

/// Give `row` the fields of a block-share mount's row: a page named after
/// `shared_tree_id`, marked as that tree's mount. The one home of the mount
/// row's content, tags and share properties.
pub fn fill_block_share_mount_row(row: &mut holon_api::Block, shared_tree_id: &str) {
    row.content = format!("Shared tree ({shared_tree_id})");
    row.content_type = holon_api::ContentType::Text;
    row.tags = holon_api::Tags::from_tag_iter([holon_api::block::PAGE_TAG.to_string()]);
    row.set_property(
        SHARE_ROLE_PROPERTY,
        holon_api::Value::String(SHARE_ROLE_MOUNT.to_string()),
    );
    row.set_property(
        SHARED_TREE_ID_PROPERTY,
        holon_api::Value::String(shared_tree_id.to_string()),
    );
}

/// Mark `row`, a block inside shared tree `shared_tree_id`, with that tree's
/// id, unless it already names one: the property every row of a share carries.
pub fn stamp_shared_row(row: &mut holon_api::Block, shared_tree_id: &str) {
    row.properties
        .entry(SHARED_TREE_ID_PROPERTY.to_string())
        .or_insert_with(|| holon_api::Value::String(shared_tree_id.to_string()));
}

/// Read mount info from a mount node. `Ok(None)` if the node is not a mount.
pub fn read_mount_info(
    tree: &LoroTree,
    node: TreeID,
) -> std::result::Result<Option<MountInfo>, UnparsableMountId> {
    // A deleted node has no meta.
    let Ok(meta) = tree.get_meta(node) else {
        return Ok(None);
    };

    match meta.get(MOUNT_KIND) {
        Some(ValueOrContainer::Value(LoroValue::String(s))) if s.as_ref() == MOUNT_KIND_VALUE => {}
        _ => return Ok(None),
    };

    let shared_tree_id = match meta.get(MOUNT_SHARED_TREE_ID) {
        Some(ValueOrContainer::Value(LoroValue::String(s))) => {
            SharedTreeId::try_from(s.to_string())
                .map_err(|source| UnparsableMountId { node, source })?
        }
        _ => return Ok(None),
    };

    let shared_root = match meta.get(MOUNT_SHARED_ROOT) {
        Some(ValueOrContainer::Value(LoroValue::String(s))) => match parse_tree_id_str(&s) {
            Some(root) => root,
            None => return Ok(None),
        },
        _ => return Ok(None),
    };

    let kind = match read_kind(|key| meta.get(key)) {
        Ok(Some(kind)) => KindRecord::Recorded(kind),
        Ok(None) => KindRecord::Unrecorded,
        Err(e) => KindRecord::Corrupt(format!("{e:#}")),
    };
    let role = match meta.get(MOUNT_ROLE) {
        Some(ValueOrContainer::Value(LoroValue::String(s))) => match s.as_ref() {
            "owner" => Some(MountRole::Owner),
            "recipient" => Some(MountRole::Recipient),
            _ => None,
        },
        _ => None,
    };

    Ok(Some(MountInfo {
        shared_tree_id,
        shared_root,
        kind,
        role,
    }))
}

/// [`read_mount_info`] for a scan over many nodes: a mount whose id does not
/// parse is left out with a warning; boot rehydrate discloses it as a
/// condition.
pub fn scan_mount_info(tree: &LoroTree, node: TreeID) -> Option<MountInfo> {
    read_mount_info(tree, node).unwrap_or_else(|e| {
        tracing::warn!("[share] {e}; the mount is left out");
        None
    })
}

/// Remove a mount node and optionally re-integrate the shared subtree into the
/// personal tree. If `reintegrate_doc` is Some, the shared tree's contents are
/// imported back. If None, the mount node is simply deleted (unshare without
/// keeping content).
///
/// IMPORTANT: Reintegration only works if the shared doc was extracted with
/// `HistoryRetention::Full` or `HistoryRetention::Since`. Shallow snapshots
/// (`HistoryRetention::None`) break CRDT lineage and edits won't merge back.
pub fn unmount(
    source_doc: &LoroDoc,
    mount_node: TreeID,
    reintegrate_doc: Option<&LoroDoc>,
) -> Result<()> {
    let tree = source_doc.get_tree(TREE_NAME);
    if read_mount_info(&tree, mount_node)?.is_none() {
        bail!("Node is not a mount node");
    }

    // Get the mount's parent before deleting it
    let parent = tree.parent(mount_node);
    let parent_tid = match parent {
        Some(loro::TreeParentId::Node(pid)) => Some(pid),
        _ => None,
    };

    // Name the mount's root containers BEFORE the delete: the delete cascades
    // and a gone node no longer names its roots.
    //
    // `mount_roots` is empty on every path today (mount nodes carry only plain
    // values). Should mounts ever own containers, this purge must move AFTER
    // the reintegration import below — mergeable root ids are deterministic, so
    // purging first would delete content the import brings back.
    let mount_roots = crate::deleted_container_purge::subtree_roots(&tree, mount_node)?;
    tree.delete(mount_node)
        .context("Failed to delete mount node")?;
    crate::deleted_container_purge::purge_roots(source_doc, &mount_roots)?;

    if let Some(shared_doc) = reintegrate_doc {
        // Import the shared doc's updates to merge CRDT state (text edits,
        // etc.)
        let snapshot = shared_doc
            .export(ExportMode::Snapshot)
            .context("Failed to export shared doc for reintegration")?;
        source_doc
            .import(&snapshot)
            .context("Failed to import shared doc into source")?;

        // After import, the shared tree's nodes exist in the source doc but may
        // be in "deleted" state (because share_subtree deleted them from
        // source). The CRDT merge may or may not revive them depending on
        // causal ordering. We explicitly move the shared roots to the mount's
        // former parent to ensure they're visible in the tree.
        let shared_tree = shared_doc.get_tree(TREE_NAME);
        let shared_roots = shared_tree.roots();

        let source_tree = source_doc.get_tree(TREE_NAME);
        for root in &shared_roots {
            source_tree.mov(*root, parent_tid).with_context(|| {
                format!(
                    "Failed to reintegrate shared tree root {root:?} under parent {parent_tid:?}"
                )
            })?;
        }
    }

    source_doc.commit();
    Ok(())
}

fn parse_tree_id_str(s: &str) -> Option<TreeID> {
    let (peer_str, counter_str) = s.split_once(':')?;
    let peer = peer_str.parse::<u64>().ok()?; // ALLOW(ok): boundary parse for TreeID
    let counter = counter_str.parse::<i32>().ok()?; // ALLOW(ok): boundary parse for TreeID
    Some(TreeID::new(peer, counter))
}

#[cfg(test)]
mod tests {
    use loro::LoroText;

    use super::*;

    fn sid(id: &str) -> SharedTreeId {
        SharedTreeId::try_from(id.to_owned()).unwrap()
    }

    fn set_text(tree: &LoroTree, node: TreeID, content: &str) {
        let meta = tree.get_meta(node).unwrap();
        let text: LoroText = meta.ensure_mergeable_text("content_raw").unwrap();
        text.insert(0, content).unwrap();
    }

    fn read_text(tree: &LoroTree, node: TreeID) -> String {
        let meta = tree.get_meta(node).unwrap();
        match meta.get("content_raw") {
            Some(loro::ValueOrContainer::Container(loro::Container::Text(t))) => t.to_string(),
            _ => String::new(),
        }
    }

    fn build_test_tree(doc: &LoroDoc) -> (TreeID, TreeID, TreeID, TreeID) {
        let tree = doc.get_tree(TREE_NAME);
        tree.enable_fractional_index(0);

        // doc_root
        //   +-- heading_kept
        //   |   +-- block_a
        //   +-- heading_shared    <-- extract this
        //       +-- block_b
        //       +-- block_c

        let doc_root = tree.create(None).unwrap();
        let meta = tree.get_meta(doc_root).unwrap();
        meta.insert("name", "test_doc").unwrap();

        let heading_kept = tree.create(doc_root).unwrap();
        set_text(&tree, heading_kept, "Kept heading");
        let _block_a = tree.create(heading_kept).unwrap();
        set_text(&tree, _block_a, "Block A - stays");

        let heading_shared = tree.create(doc_root).unwrap();
        set_text(&tree, heading_shared, "Shared heading");
        let block_b = tree.create(heading_shared).unwrap();
        set_text(&tree, block_b, "Block B - shared");
        let block_c = tree.create(heading_shared).unwrap();
        set_text(&tree, block_c, "Block C - shared");

        doc.commit();
        (doc_root, heading_kept, heading_shared, block_b)
    }

    #[test]
    fn extract_subtree_preserves_content() {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let (_doc_root, _kept, shared_root, block_b) = build_test_tree(&doc);

        let result = extract_subtree(&doc, shared_root, HistoryRetention::None).unwrap();

        assert_eq!(result.node_count, 3); // shared_root + block_b + block_c
        assert!(result.snapshot_size > 0);

        let shared_tree = result.shared_doc.get_tree(TREE_NAME);
        assert_eq!(read_text(&shared_tree, shared_root), "Shared heading");
        assert_eq!(read_text(&shared_tree, block_b), "Block B - shared");

        // shared_root should be a root node in the shared doc
        let roots = shared_tree.roots();
        assert!(
            roots.contains(&shared_root),
            "Subtree root should be at tree root level"
        );
    }

    #[test]
    fn extract_does_not_modify_source() {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let (doc_root, _kept, shared_root, _block_b) = build_test_tree(&doc);

        let _result = extract_subtree(&doc, shared_root, HistoryRetention::None).unwrap();

        // Source doc should be unchanged
        let tree = doc.get_tree(TREE_NAME);
        assert_eq!(tree.children_num(doc_root).unwrap_or(0), 2);
        assert_eq!(read_text(&tree, shared_root), "Shared heading");
    }

    #[test]
    fn full_history_is_larger_than_no_history() {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let (_doc_root, _kept, shared_root, _block_b) = build_test_tree(&doc);

        let full = extract_subtree(&doc, shared_root, HistoryRetention::Full).unwrap();
        let none = extract_subtree(&doc, shared_root, HistoryRetention::None).unwrap();

        println!("Full history: {} bytes", full.snapshot_size);
        println!("No history: {} bytes", none.snapshot_size);
        assert!(
            full.snapshot_size >= none.snapshot_size,
            "Full history ({}) should be >= no history ({})",
            full.snapshot_size,
            none.snapshot_size
        );

        // Pruning purges root containers on a doc whose history is then trimmed
        // away — the shape `doc_lamport_height` panics on if a frontier ever
        // references a trimmed change (task #78).
        for (label, extracted) in [("full", &full), ("none", &none)] {
            let height = crate::loro_backend::doc_lamport_height(&extracted.shared_doc);
            assert!(
                height > 0,
                "{label}: lamport height collapsed after pruning"
            );
        }
    }

    #[test]
    fn none_retention_does_not_leak_sibling_content() {
        // B1 regression (docs/Reference/SUBTREE_SHARING.md): sharing a subtree
        // with retention=None must NOT ship the content/history of pruned
        // sibling subtrees. A `Full` snapshot leaks it (the forked oplog
        // retains deleted nodes' ops); `None` (shallow snapshot at current
        // frontiers) must not.
        const SECRET: &str = "TOP-SECRET-SIBLING-CONTENT-9c1f";

        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let tree = doc.get_tree(TREE_NAME);
        tree.enable_fractional_index(0);

        let doc_root = tree.create(None).unwrap();
        let secret_sibling = tree.create(doc_root).unwrap();
        set_text(&tree, secret_sibling, SECRET);
        let shared_root = tree.create(doc_root).unwrap();
        set_text(&tree, shared_root, "Shared heading");
        let child = tree.create(shared_root).unwrap();
        set_text(&tree, child, "Block in shared subtree");
        doc.commit();

        // `None` share: the exported shared doc must not carry the sibling.
        let none = extract_subtree(&doc, shared_root, HistoryRetention::None).unwrap();
        let bytes = none.shared_doc.export(ExportMode::Snapshot).unwrap();
        assert!(
            !String::from_utf8_lossy(&bytes).contains(SECRET),
            "none-retention share leaked sibling content into the exported snapshot"
        );
        // Nor can any node in the shared doc materialize the sibling text.
        let shared_tree = none.shared_doc.get_tree(TREE_NAME);
        for node in shared_tree.get_nodes(false) {
            assert_ne!(
                read_text(&shared_tree, node.id),
                SECRET,
                "sibling node materialized in the shared doc"
            );
        }

        // Contrast: `Full` retention DOES leak it — which is exactly why the
        // op boundary (`Retention::from_param`) rejects "full". This keeps the
        // assertion above from being vacuous.
        let full = extract_subtree(&doc, shared_root, HistoryRetention::Full).unwrap();
        let full_bytes = full.shared_doc.export(ExportMode::Snapshot).unwrap();
        assert!(
            String::from_utf8_lossy(&full_bytes).contains(SECRET),
            "expected the Full-retention snapshot to leak the sibling — test is vacuous otherwise"
        );
    }

    /// The same guarantee for a link mark's payload (its url and label).
    ///
    /// Deleting a pruned node's characters keeps them out of the exported bytes
    /// (the test above). Style spans have no such lever: the payload stayed in
    /// the shallow snapshot's retained segment, and neither `unmark` nor a
    /// re-import/re-export removed it. Purging the pruned node's mergeable ROOT
    /// containers does — emptying them left them alive with their history.
    ///
    /// Byte-substring is a noisy oracle here (`mark_to_loro_value` builds a
    /// `std::collections::HashMap`, so field order — and thus which of
    /// url/label survives compression contiguously — varies per process);
    /// a hit is nonetheless proof the plaintext is present.
    #[test]
    fn none_retention_does_not_leak_sibling_mark_payloads_at_byte_level() {
        const URL: &str = "https://secret.example.invalid/PROD-LINK-SECRET-7f31";
        const LABEL: &str = "PROD-LINK-LABEL-SECRET-7f31";

        let doc = crate::loro_backend::styled_loro_doc();
        doc.set_peer_id(1).unwrap();
        let tree = doc.get_tree(TREE_NAME);
        tree.enable_fractional_index(0);

        let doc_root = tree.create(None).unwrap();
        let secret_sibling = tree.create(doc_root).unwrap();
        set_text(&tree, secret_sibling, "click here for the private doc");
        let mark = holon_api::InlineMark::Link {
            target: holon_api::EntityRef::External {
                url: URL.to_string(),
            },
            label: LABEL.to_string(),
        };
        {
            let meta = tree.get_meta(secret_sibling).unwrap();
            let text: LoroText = meta.ensure_mergeable_text("content_raw").unwrap();
            text.mark(
                0..5,
                mark.loro_key(),
                crate::loro_backend::mark_to_loro_value(&mark),
            )
            .unwrap();
        }
        let shared_root = tree.create(doc_root).unwrap();
        set_text(&tree, shared_root, "Shared heading");
        doc.commit();

        let none = extract_subtree(&doc, shared_root, HistoryRetention::None).unwrap();
        let bytes = none.shared_doc.export(ExportMode::Snapshot).unwrap();
        let rendered = String::from_utf8_lossy(&bytes);

        assert!(
            !rendered.contains(URL) && !rendered.contains(LABEL),
            "none-retention share leaked the pruned sibling's link payload into the raw bytes"
        );
    }

    /// PRIVACY RUNG for the share's destructive half. `commit_share_prune`
    /// deletes the shared subtree from the SOURCE doc, but its blocks'
    /// mergeable children are ROOT containers: the tree delete leaves them
    /// alive and unreachable, holding the plaintext in the source's state.
    ///
    /// That state is what every later export of the source reads from — most
    /// consequentially the fork a LATER share of an unrelated subtree is cut
    /// from, where the orphans are no longer reachable from any node and so
    /// escape `extract_subtree`'s own purge. The first share's plaintext then
    /// ships to the second share's recipient.
    #[test]
    fn commit_share_prune_leaves_no_pruned_plaintext_in_the_source_or_a_later_share() {
        const FIRST_SECRET: &str = "FIRST-SHARE-SECRET-4a2e";

        let doc = crate::loro_backend::styled_loro_doc();
        doc.set_peer_id(1).unwrap();
        let tree = doc.get_tree(TREE_NAME);
        tree.enable_fractional_index(0);

        let doc_root = tree.create(None).unwrap();
        let first = tree.create(doc_root).unwrap();
        set_text(&tree, first, "first subtree heading");
        let first_child = tree.create(first).unwrap();
        set_text(&tree, first_child, FIRST_SECRET);
        let second = tree.create(doc_root).unwrap();
        set_text(&tree, second, "second subtree - shared later");
        doc.commit();

        share_subtree(
            &doc,
            first,
            Some(doc_root),
            sid("share-1"),
            HistoryRetention::None,
        )
        .unwrap();

        let source_bytes = doc
            .export(ExportMode::shallow_snapshot(&doc.oplog_frontiers()))
            .unwrap();
        assert!(
            !String::from_utf8_lossy(&source_bytes).contains(FIRST_SECRET),
            "the pruned subtree's plaintext survived in the source doc's compacted state"
        );

        let later = share_subtree(
            &doc,
            second,
            Some(doc_root),
            sid("share-2"),
            HistoryRetention::None,
        )
        .unwrap();
        let later_bytes = later
            .extracted
            .shared_doc
            .export(ExportMode::Snapshot)
            .unwrap();
        assert!(
            !String::from_utf8_lossy(&later_bytes).contains(FIRST_SECRET),
            "a later share of an unrelated subtree shipped the first share's plaintext"
        );
    }

    /// TRIPWIRE, not a guarantee. `commit_share_prune` purges only when the
    /// source's copy is dead, so a `Full`/`Since` share still leaves the
    /// orphaned roots behind and the leak the test above closes stays open on
    /// that path. Prod cannot reach it — `Retention::from_param` rejects "full"
    /// and "since" (see `loro_share_backend::tests::
    /// retention_full_is_refused_as_leaky`) — so nothing today makes the
    /// gap visible if someone re-enables them.
    ///
    /// If you make `Full` purge, this test flips and the deferred ruling on
    /// task #81 (privacy vs. `unmount(.., Some(..))` merge-back, which the
    /// purge's deletion ops win against) must be revisited — do not simply
    /// invert the assertion.
    #[test]
    fn full_retention_still_leaks_the_pruned_subtree_into_a_later_share() {
        const FIRST_SECRET: &str = "FULL-RETENTION-TRIPWIRE-SECRET-8c5b";

        let doc = crate::loro_backend::styled_loro_doc();
        doc.set_peer_id(1).unwrap();
        let tree = doc.get_tree(TREE_NAME);
        tree.enable_fractional_index(0);

        let doc_root = tree.create(None).unwrap();
        let first = tree.create(doc_root).unwrap();
        set_text(&tree, first, "first subtree heading");
        let first_child = tree.create(first).unwrap();
        set_text(&tree, first_child, FIRST_SECRET);
        let second = tree.create(doc_root).unwrap();
        set_text(&tree, second, "second subtree - shared later");
        doc.commit();

        share_subtree(
            &doc,
            first,
            Some(doc_root),
            sid("tripwire-share-1"),
            HistoryRetention::Full,
        )
        .unwrap();

        // The later share is the prod shape (`None`) — the only thing carrying
        // the secret into it is the unpurged orphan roots left by the `Full`
        // prune above.
        let later = share_subtree(
            &doc,
            second,
            Some(doc_root),
            sid("tripwire-share-2"),
            HistoryRetention::None,
        )
        .unwrap();
        let later_bytes = later
            .extracted
            .shared_doc
            .export(ExportMode::Snapshot)
            .unwrap();
        assert!(
            String::from_utf8_lossy(&later_bytes).contains(FIRST_SECRET),
            "the Full-retention purge gap closed — revisit the task #81 ruling before \
             inverting this assertion"
        );
    }

    /// `unmount` deletes the mount node, so whatever containers that node owns
    /// must go with it. Prod mount nodes carry only plain values today (writes
    /// to a mount are rejected — `loro_share_backend::tests::
    /// write_to_mount_node_rejects`), so the container here is written
    /// directly: this pins the call site's contract rather than a reachable
    /// leak.
    #[test]
    fn unmount_takes_the_mount_nodes_own_containers_with_it() {
        const MOUNT_SECRET: &str = "MOUNT-NODE-SECRET-b71c";

        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let (doc_root, _kept, shared_root, _block_b) = build_test_tree(&doc);

        let result = share_subtree(
            &doc,
            shared_root,
            Some(doc_root),
            sid("collab-mount-purge"),
            HistoryRetention::None,
        )
        .unwrap();

        let tree = doc.get_tree(TREE_NAME);
        set_text(&tree, result.mount_node, MOUNT_SECRET);
        doc.commit();

        unmount(&doc, result.mount_node, None).unwrap();

        let bytes = doc
            .export(ExportMode::shallow_snapshot(&doc.oplog_frontiers()))
            .unwrap();
        assert!(
            !String::from_utf8_lossy(&bytes).contains(MOUNT_SECRET),
            "the unmounted mount node's container survived in the source doc's compacted state"
        );
    }

    #[test]
    fn extract_with_edit_history() {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let (_doc_root, _kept, shared_root, block_b) = build_test_tree(&doc);

        let before_edits = doc.oplog_frontiers();

        // Make edits to build history
        let tree = doc.get_tree(TREE_NAME);
        let meta = tree.get_meta(block_b).unwrap();
        match meta.get("content_raw") {
            Some(loro::ValueOrContainer::Container(loro::Container::Text(t))) => {
                t.insert(16, " - EDITED").unwrap();
            }
            _ => panic!("expected text"),
        }
        doc.commit();

        let result =
            extract_subtree(&doc, shared_root, HistoryRetention::Since(before_edits)).unwrap();
        let shared_tree = result.shared_doc.get_tree(TREE_NAME);
        assert_eq!(
            read_text(&shared_tree, block_b),
            "Block B - shared - EDITED"
        );
    }

    #[test]
    fn gc_reduces_parent_size() {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();

        let tree = doc.get_tree(TREE_NAME);
        tree.enable_fractional_index(0);

        let root = tree.create(None).unwrap();
        // Create many blocks to have significant content
        for i in 0..100 {
            let block = tree.create(root).unwrap();
            set_text(&tree, block, &format!("Block {i}: some content for size"));
        }
        doc.commit();

        let size_before = doc.export(ExportMode::Snapshot).unwrap().len();

        // Delete half the blocks (simulating extraction)
        let children = tree.children(root).unwrap();
        for child in children.iter().skip(50) {
            tree.delete(*child).unwrap();
        }
        doc.commit();

        let compacted = gc_after_extraction(&doc).unwrap();
        let size_after = compacted.export(ExportMode::Snapshot).unwrap().len();

        println!("Before GC: {} bytes", size_before);
        println!("After GC: {} bytes", size_after);
        assert!(
            size_after < size_before,
            "GC'd doc ({size_after}) should be smaller than original ({size_before})"
        );
    }

    #[test]
    fn extracted_subtree_is_syncable() {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let (_doc_root, _kept, shared_root, block_b) = build_test_tree(&doc);

        let result = extract_subtree(&doc, shared_root, HistoryRetention::None).unwrap();

        // Peer 2 joins by importing the shared doc's snapshot
        let peer2_doc = LoroDoc::new();
        peer2_doc.set_peer_id(2).unwrap();
        let snapshot = result.shared_doc.export(ExportMode::Snapshot).unwrap();
        peer2_doc.import(&snapshot).unwrap();

        // Peer 1 edits in the shared doc
        let shared_tree = result.shared_doc.get_tree(TREE_NAME);
        let meta = shared_tree.get_meta(block_b).unwrap();
        match meta.get("content_raw") {
            Some(loro::ValueOrContainer::Container(loro::Container::Text(t))) => {
                t.insert(0, "[P1] ").unwrap();
            }
            _ => panic!("expected text"),
        }
        result.shared_doc.commit();

        // Sync to peer 2
        let vv = peer2_doc.oplog_vv();
        let update = result.shared_doc.export(ExportMode::updates(&vv)).unwrap();
        peer2_doc.import(&update).unwrap();

        let peer2_tree = peer2_doc.get_tree(TREE_NAME);
        assert_eq!(read_text(&peer2_tree, block_b), "[P1] Block B - shared");
    }

    #[test]
    fn large_tree_extraction() {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let tree = doc.get_tree(TREE_NAME);
        tree.enable_fractional_index(0);

        let root = tree.create(None).unwrap();
        let mut target = None;

        // 100 headings x 10 blocks = 1000 blocks
        for i in 0..100 {
            let heading = tree.create(root).unwrap();
            set_text(
                &tree,
                heading,
                &format!("Heading {i} with realistic content"),
            );
            if i == 50 {
                target = Some(heading);
            }
            for j in 0..10 {
                let block = tree.create(heading).unwrap();
                set_text(
                    &tree,
                    block,
                    &format!("Block {i}.{j}: Lorem ipsum dolor sit amet."),
                );
            }
        }
        doc.commit();

        let full_size = doc.export(ExportMode::Snapshot).unwrap().len();
        let result = extract_subtree(&doc, target.unwrap(), HistoryRetention::None).unwrap();

        println!(
            "Full tree (1001 nodes): {} bytes ({:.1} KB)",
            full_size,
            full_size as f64 / 1024.0
        );
        println!(
            "Extracted subtree ({} nodes): {} bytes ({:.1} KB)",
            result.node_count,
            result.snapshot_size,
            result.snapshot_size as f64 / 1024.0
        );
        println!(
            "Ratio: {:.1}x smaller",
            full_size as f64 / result.snapshot_size as f64
        );

        assert_eq!(result.node_count, 11); // 1 heading + 10 blocks
    }

    // -- Mount node tests --

    #[test]
    fn share_subtree_replaces_with_mount() {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let (doc_root, _kept, shared_root, block_b) = build_test_tree(&doc);

        let result = share_subtree(
            &doc,
            shared_root,
            Some(doc_root),
            sid("collab-123"),
            HistoryRetention::None,
        )
        .unwrap();

        let tree = doc.get_tree(TREE_NAME);

        // Original subtree should be gone, replaced by mount node
        // doc_root should now have: heading_kept + mount_node
        assert_eq!(tree.children_num(doc_root).unwrap_or(0), 2);

        // The mount node should be detectable
        assert!(is_mount_node(&tree, result.mount_node));

        // The mount node should reference the shared tree
        let info = read_mount_info(&tree, result.mount_node).unwrap().unwrap();
        assert_eq!(info.shared_tree_id.as_str(), "collab-123");
        assert_eq!(info.shared_root, shared_root);

        // The shared doc should have the subtree content
        let shared_tree = result.extracted.shared_doc.get_tree(TREE_NAME);
        assert_eq!(read_text(&shared_tree, block_b), "Block B - shared");
    }

    #[test]
    fn non_mount_node_is_not_detected_as_mount() {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let (doc_root, _kept, _shared_root, _block_b) = build_test_tree(&doc);

        let tree = doc.get_tree(TREE_NAME);
        assert!(!is_mount_node(&tree, doc_root));
        assert!(read_mount_info(&tree, doc_root).unwrap().is_none());
    }

    #[test]
    fn mount_node_round_trip() {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let tree = doc.get_tree(TREE_NAME);
        tree.enable_fractional_index(0);

        let root = tree.create(None).unwrap();
        let shared_root_id = TreeID::new(42, 7);
        let mount =
            create_mount_node(&tree, Some(root), &sid("my-share-id"), shared_root_id).unwrap();
        doc.commit();

        // Snapshot and restore
        let snapshot = doc.export(ExportMode::Snapshot).unwrap();
        let restored = LoroDoc::new();
        restored.import(&snapshot).unwrap();
        let restored_tree = restored.get_tree(TREE_NAME);

        assert!(is_mount_node(&restored_tree, mount));
        let info = read_mount_info(&restored_tree, mount).unwrap().unwrap();
        assert_eq!(info.shared_tree_id.as_str(), "my-share-id");
        assert_eq!(info.shared_root, shared_root_id);
    }

    #[test]
    fn unmount_removes_mount_node() {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let (doc_root, _kept, shared_root, _block_b) = build_test_tree(&doc);

        let result = share_subtree(
            &doc,
            shared_root,
            Some(doc_root),
            sid("collab-456"),
            HistoryRetention::None,
        )
        .unwrap();

        let tree = doc.get_tree(TREE_NAME);
        assert_eq!(tree.children_num(doc_root).unwrap_or(0), 2); // kept + mount

        // Unmount without reintegration
        unmount(&doc, result.mount_node, None).unwrap();

        assert_eq!(tree.children_num(doc_root).unwrap_or(0), 1); // only kept remains
    }

    #[test]
    fn unmount_with_reintegration() {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let (doc_root, _kept, shared_root, block_b) = build_test_tree(&doc);

        let result = share_subtree(
            &doc,
            shared_root,
            Some(doc_root),
            sid("collab-789"),
            HistoryRetention::Full,
        )
        .unwrap();

        // Edit the shared doc (simulating collaboration)
        let shared_tree = result.extracted.shared_doc.get_tree(TREE_NAME);
        let meta = shared_tree.get_meta(block_b).unwrap();
        match meta.get("content_raw") {
            Some(loro::ValueOrContainer::Container(loro::Container::Text(t))) => {
                t.insert(0, "[COLLAB] ").unwrap();
            }
            _ => panic!("expected text"),
        }
        result.extracted.shared_doc.commit();

        // Unmount WITH reintegration
        unmount(&doc, result.mount_node, Some(&result.extracted.shared_doc)).unwrap();

        let tree = doc.get_tree(TREE_NAME);
        // The shared content should be back in the personal tree
        assert_eq!(read_text(&tree, block_b), "[COLLAB] Block B - shared");
    }

    /// H5 (BlockEventStorm) validation — pins the documented claim that a
    /// `HistoryRetention::None` share "cannot merge back" (see `unmount` doc
    /// comment ~L434-436: shallow snapshots break CRDT lineage).
    ///
    /// This is a CHARACTERIZATION test. It pins TWO facts:
    ///   1. Reintegration of a `None`-retention share is LOUD, not silent —
    ///      `unmount(.., Some(shared_doc))` returns `Err` (the failure is
    ///      disclosed, satisfying the "fail loud, never fake" contract) rather
    ///      than silently returning `Ok` while diverging.
    ///   2. The collaborative edit does NOT merge back into the personal tree
    ///      (block_b keeps its pre-share text) — i.e. merge-back is genuinely
    ///      impossible by design, as documented.
    ///
    /// Contrast with `unmount_with_reintegration`, which uses
    /// `HistoryRetention::Full` and succeeds because CRDT lineage is preserved.
    #[test]
    fn none_retention_reintegration_fails_loudly() {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let (doc_root, _kept, shared_root, block_b) = build_test_tree(&doc);

        let result = share_subtree(
            &doc,
            shared_root,
            Some(doc_root),
            sid("collab-none"),
            HistoryRetention::None,
        )
        .unwrap();

        // Simulate collaboration on the shared (shallow) doc.
        let shared_tree = result.extracted.shared_doc.get_tree(TREE_NAME);
        let meta = shared_tree.get_meta(block_b).unwrap();
        match meta.get("content_raw") {
            Some(loro::ValueOrContainer::Container(loro::Container::Text(t))) => {
                t.insert(0, "[COLLAB] ").unwrap();
            }
            _ => panic!("expected text"),
        }
        result.extracted.shared_doc.commit();

        // Fact 1: reintegration fails LOUDLY — no silent Ok-with-divergence.
        let unmount_res = unmount(&doc, result.mount_node, Some(&result.extracted.shared_doc));
        let err = unmount_res
            .expect_err("None-retention reintegration must fail loudly, not silently diverge");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("reintegrate") && msg.contains("deleted or does not exist"),
            "error should disclose the broken-lineage reintegration failure, got: {msg}"
        );

        // Fact 2: the collab edit did NOT merge back — divergence is real, and
        // it is surfaced via the error above rather than hidden.
        let tree = doc.get_tree(TREE_NAME);
        assert!(
            !read_text(&tree, block_b).contains("[COLLAB]"),
            "shallow-snapshot edits must not merge back into the personal tree"
        );
    }

    /// H5 (BlockEventStorm) validation — pins the documented claim that
    /// `share_subtree` applies NO encryption to the shared payload (the audit
    /// confirmed zero encryption call-sites; the auth surface is ticket +
    /// iroh-endpoint based, out of band from the CRDT payload).
    ///
    /// Natural proof: an anonymous `LoroDoc` created with NO key material of
    /// any kind can import the exported snapshot and read the block content
    /// back in plaintext. If `share_subtree` encrypted the payload this
    /// import-and-read would be impossible without a key. There is no key
    /// parameter anywhere on the share path — that absence is the point.
    #[test]
    fn share_subtree_payload_is_plaintext_not_encrypted() {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let (doc_root, _kept, shared_root, block_b) = build_test_tree(&doc);

        let result = share_subtree(
            &doc,
            shared_root,
            Some(doc_root),
            sid("collab-plain"),
            HistoryRetention::None,
        )
        .unwrap();

        let snapshot = result
            .extracted
            .shared_doc
            .export(ExportMode::Snapshot)
            .unwrap();

        // A fresh doc with zero credentials imports and reads the content.
        let anonymous = LoroDoc::new();
        anonymous
            .import(&snapshot)
            .expect("plaintext snapshot must import without any decryption key");
        let anon_tree = anonymous.get_tree(TREE_NAME);
        assert_eq!(
            read_text(&anon_tree, block_b),
            "Block B - shared",
            "shared payload must be readable in plaintext by any peer (no encryption)"
        );
    }

    #[test]
    fn unmount_on_non_mount_fails() {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let (doc_root, _kept, _shared_root, _block_b) = build_test_tree(&doc);

        let result = unmount(&doc, doc_root, None);
        assert!(result.is_err());
    }
}
