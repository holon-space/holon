//! One document of the store, read node by node under its lock. The cost of a
//! read follows the blocks it touches, not the size of the document.

use std::cell::OnceCell;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::Entry;
use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use anyhow::Context;
use anyhow::bail;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::block::Block;
use holon_api::block::PAGE_TAG;
use holon_api::kind_envelope;
use holon_file_sync::store_port::PageBelow;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StoredBlock;
use holon_loro::CONTENT_RAW;
use holon_loro::LiveNode;
use holon_loro::LoroDocument;
use holon_loro::TREE_NAME;
use holon_loro::loro_backend::MountCache;
use holon_loro::loro_backend::MountReport;
use holon_loro::shared_tree::KindRecord;
use holon_loro::shared_tree::ShareKind;
use loro::Container;
use loro::LoroDoc;
use loro::LoroMap;
use loro::LoroTree;
use loro::LoroValue;
use loro::TreeID;
use loro::TreeParentId;
use loro::ValueOrContainer;

/// The meta key of the line that a new line was copied from.
pub(super) const MOVED_FROM: &str = "moved_from";

/// What the store holds of `block` cannot be read. The end of one page or of
/// one change, not of the whole call.
#[derive(Debug)]
pub(super) struct Unreadable {
    pub(super) block: EntityUri,
    pub(super) why: String,
}

impl fmt::Display for Unreadable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "block {} cannot be read: {}", self.block, self.why)
    }
}

impl std::error::Error for Unreadable {}

fn stored_string(meta: &LoroMap, key: &str) -> Option<String> {
    match meta.get(key) {
        Some(ValueOrContainer::Value(LoroValue::String(s))) => Some(s.to_string()),
        _ => None,
    }
}

fn string_list(meta: &LoroMap, key: &str) -> Result<Vec<String>, String> {
    match stored_string(meta, key) {
        None => Ok(Vec::new()),
        Some(json) => serde_json::from_str(&json).map_err(|e| format!("{key} is {json:?}: {e}")),
    }
}

fn property_parses(json: &str) -> Result<(), String> {
    let parsed: serde_json::Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    if kind_envelope::claims_envelope(&parsed) {
        return kind_envelope::decode(&parsed)
            .map(drop)
            .map_err(|e| e.to_string());
    }
    serde_json::from_value::<Value>(parsed)
        .map(drop)
        .map_err(|e| e.to_string())
}

/// Fails for each stored form on which `read_block_noting` panics. Some of its
/// panics come inside a lock of Loro, so they cannot be caught.
fn stored_forms(meta: &LoroMap) -> Result<(), String> {
    match stored_string(meta, "content_type").as_deref() {
        None | Some("text" | "image") => {}
        Some("source") => {
            if let Some(json) = stored_string(meta, "source_header_args") {
                serde_json::from_str::<HashMap<String, Value>>(&json)
                    .map_err(|e| format!("source_header_args is {json:?}: {e}"))?;
            }
        }
        Some(other) => return Err(format!("content_type is {other:?}")),
    }
    if let Some(json) = stored_string(meta, "properties") {
        serde_json::from_str::<HashMap<String, Value>>(&json)
            .map_err(|e| format!("properties is {json:?}: {e}"))?;
    }
    if let Some(ValueOrContainer::Container(Container::Map(map))) = meta.get("properties_map") {
        let mut entries = Vec::new();
        map.for_each(|key, value| entries.push((key.to_string(), value)));
        for (key, value) in entries {
            let ValueOrContainer::Value(LoroValue::String(json)) = value else {
                return Err(format!("property {key} is no string: {value:?}"));
            };
            property_parses(&json).map_err(|e| format!("property {key} is {json:?}: {e}"))?;
        }
    }
    string_list(meta, "tags")?;
    for key in ["requires", "advice_suppressed", "contributes_to"] {
        for entry in string_list(meta, key)? {
            EntityUri::parse_owned(entry.clone())
                .map_err(|e| format!("{key} holds {entry:?}: {e}"))?;
        }
    }
    Ok(())
}

/// The block of a live node that has its id.
pub(super) fn read_node(tree: &LoroTree, node: TreeID) -> Result<Block, String> {
    let meta = tree.get_meta(node).map_err(|e| e.to_string())?;
    stored_forms(&meta)?;
    let mut unreadable = Vec::new();
    let mut block = holon_loro::loro_backend::read_block_noting(tree, node, None, &mut unreadable);
    for (name, value) in &mut block.properties {
        super::fields::sort_header_values(name, value);
    }
    match unreadable.first() {
        None => Ok(block),
        Some(f) => Err(format!("{} is {:?}: {}", f.field, f.stored, f.reason)),
    }
}

/// What a live node is called by the neighbours and children around it.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Name {
    Block(EntityUri),
    /// A mount that places a page: it goes by that page.
    MountedPage(EntityUri),
    /// The mount of a block share: its own row is a page.
    BlockMount(EntityUri),
    /// The create of the node is not complete, or a mount does not say what
    /// it places.
    NotKnown,
}

impl Name {
    pub(super) fn uri(&self) -> Option<&EntityUri> {
        match self {
            Name::Block(u) | Name::MountedPage(u) | Name::BlockMount(u) => Some(u),
            Name::NotKnown => None,
        }
    }
}

/// A live mount of a document.
#[derive(Debug, Clone)]
pub(super) struct Mount {
    pub(super) node: TreeID,
    /// `None`: the mount does not say which share it places.
    pub(super) share: Option<String>,
    pub(super) page: Option<EntityUri>,
}

/// What the mounts of a document and its nodes without an id show.
#[derive(Debug, Clone)]
pub(super) struct Whole {
    /// A live node without its id: its create is not complete.
    pub(super) unsettled: bool,
    /// A mount that does not say what it places.
    pub(super) unnamed_mount: bool,
    pub(super) mounts: Vec<Mount>,
}

/// Where the global document mounts a share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MountOf {
    Live(TreeID),
    /// No live mount: the share holds no line of this store.
    NotLive,
    /// More than one live mount: which one counts is not known.
    Many,
}

/// The mounts of the global document, kept from call to call.
#[derive(Default)]
pub(super) struct Mounts {
    cache: MountCache,
    /// The shares with more than one live mount.
    duplicated: Mutex<BTreeSet<String>>,
}

/// The siblings below each parent that one view has asked for, in one document.
/// A write makes it wrong.
pub(super) type Before = HashMap<Option<TreeID>, Siblings>;

/// The nodes below one block as the document lists them, also those that no
/// file shows, and where each stands in the list.
#[derive(Clone)]
pub(super) struct Siblings {
    all: Vec<TreeID>,
    at: HashMap<TreeID, usize>,
}

pub(super) struct Reader<'a> {
    pub(super) name: StoreDoc,
    doc: &'a LoroDocument,
    /// Set for the global document only.
    mounts: Option<&'a Mounts>,
    /// What the lock of `doc` gave.
    raw: &'a LoroDoc,
    tree: LoroTree,
    /// The page of a block share: the parent of what stands at the top of its
    /// document.
    container: Option<EntityUri>,
    blocks_read: &'a AtomicUsize,
    lists_read: &'a AtomicUsize,
    blocks_proved: &'a AtomicUsize,
    whole: OnceCell<Whole>,
    /// Each share with a live mount in this global document, its first mount
    /// and the name of that one.
    live: OnceCell<Vec<(String, TreeID, Name)>>,
}

impl<'a> Reader<'a> {
    pub(super) fn new(
        name: StoreDoc,
        doc: &'a LoroDocument,
        raw: &'a LoroDoc,
        mounts: Option<&'a Mounts>,
        blocks_read: &'a AtomicUsize,
        lists_read: &'a AtomicUsize,
        blocks_proved: &'a AtomicUsize,
    ) -> Self {
        let tree = raw.get_tree(TREE_NAME);
        Self {
            name,
            doc,
            mounts,
            raw,
            tree,
            container: None,
            blocks_read,
            lists_read,
            blocks_proved,
            whole: OnceCell::new(),
            live: OnceCell::new(),
        }
    }

    /// The page of `doc` in this global document, when `doc` is a block share.
    pub(super) fn container_of(&self, doc: &StoreDoc) -> anyhow::Result<Option<EntityUri>> {
        if let StoreDoc::Share(share) = doc
            && let MountOf::Live(mount) = self.mount_of(share)?
            && let Name::BlockMount(page) = self.name_of(mount)?
        {
            return Ok(Some(page));
        }
        Ok(None)
    }

    pub(super) fn set_container(&mut self, container: Option<EntityUri>) {
        self.container = container;
    }

    pub(super) fn container(&self) -> Option<&EntityUri> {
        self.container.as_ref()
    }

    pub(super) fn note_proof(&self) {
        self.blocks_proved.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn raw(&self) -> &LoroDoc {
        self.raw
    }

    pub(super) fn tree(&self) -> &LoroTree {
        &self.tree
    }

    /// The live node with this id, or the mount that places the page `id`, in
    /// the document that holds the mount.
    pub(super) fn node(&self, id: &EntityUri) -> anyhow::Result<Option<TreeID>> {
        if let Some(node) = self.block_node(id)? {
            return Ok(Some(node));
        }
        self.mounted(id)
    }

    /// The live mount that places the page `id`. The global document answers
    /// from its mount cache, each other document from [`Self::whole`].
    pub(super) fn mounted(&self, id: &EntityUri) -> anyhow::Result<Option<TreeID>> {
        if self.mounts.is_some() {
            let live = self.live()?;
            let found = live.iter().find(|(_, _, name)| name.uri() == Some(id));
            return Ok(found.map(|(_, mount, _)| *mount));
        }
        Ok(self
            .whole()?
            .mounts
            .iter()
            .find(|m| m.page.as_ref() == Some(id))
            .map(|m| m.node))
    }

    /// The live node that carries this id as a block, not as a mount.
    pub(super) fn block_node(&self, id: &EntityUri) -> anyhow::Result<Option<TreeID>> {
        let found = self.doc.find_by_stable_id(id.id())?;
        Ok(found.filter(|n| {
            matches!(
                holon_loro::shared_tree::read_mount_info(&self.tree, *n),
                Ok(None)
            )
        }))
    }

    pub(super) fn parent(&self, node: TreeID) -> Option<TreeID> {
        match self.tree.parent(node) {
            Some(TreeParentId::Node(p)) => Some(p),
            _ => None,
        }
    }

    /// Every live node that carries this id as a block, the smallest first. Two
    /// devices can make one id each for itself, as the page of a day.
    fn carriers_of(&self, stable_id: &str) -> Vec<TreeID> {
        let mut nodes = holon_loro::live_carriers(self.raw, stable_id);
        nodes.retain(|n| {
            matches!(
                holon_loro::shared_tree::read_mount_info(&self.tree, *n),
                Ok(None)
            )
        });
        nodes
    }

    /// `node` and the other carriers of its id, the smallest first.
    pub(super) fn all_of(&self, node: TreeID) -> anyhow::Result<Vec<TreeID>> {
        let carriers = match self.stable_id(node)? {
            Some(id) => self.carriers_of(&id),
            None => vec![],
        };
        // A mount is no carrier.
        Ok(if carriers.contains(&node) {
            carriers
        } else {
            vec![node]
        })
    }

    /// The node that stands for the block of `node`: the smallest, as in the
    /// rows of the app (`row_carrier` in holon-loro). The block stands where
    /// this node stands.
    pub(super) fn shown(&self, node: TreeID) -> anyhow::Result<TreeID> {
        Ok(self.all_of(node)?[0])
    }

    /// The blocks from `node` up to the top, each as the node that is shown.
    /// [`Self::children`] shows the same way down.
    fn way_up(&self, node: TreeID) -> anyhow::Result<Vec<TreeID>> {
        let mut way = vec![self.shown(node)?];
        while let Some(above) = self.parent(way[way.len() - 1]) {
            let above = self.shown(above)?;
            if way.contains(&above) {
                bail!(Unreadable {
                    block: EntityUri::block(&self.stable_id(above)?.expect("two nodes have it")),
                    why: "two live blocks have this id, one below the other".into(),
                });
            }
            way.push(above);
        }
        Ok(way)
    }

    /// The nodes directly below this one node.
    pub(super) fn nodes_below(&self, node: Option<TreeID>) -> Vec<TreeID> {
        // Loro gives `None` for a live node without children.
        self.tree.children(node).unwrap_or_default()
    }

    /// See [`crate::order_rank`].
    pub(super) fn order_rank(&self, node: TreeID) -> anyhow::Result<u8> {
        let kind = stored_string(&self.meta(node)?, "content_type");
        Ok(crate::order_rank(kind.as_deref()))
    }

    /// What stands below the block of `node`, in the order in which a file
    /// shows it: another writer can put a code block behind a headline. The
    /// live nodes of one id are one block with the children of all, as the rows
    /// of the app show it.
    pub(super) fn children(&self, node: Option<TreeID>) -> anyhow::Result<Vec<TreeID>> {
        let all = self.all_below(node)?;
        let mut children = Vec::with_capacity(all.len());
        for child in all {
            let shown = self.shown(child)?;
            if shown == child {
                children.push((self.order_rank(child)?, child));
            } else if planted_faults::fault!(
                "holon-file-sync-ports::a-block-below-its-second-node-is-not-told",
                std::iter::successors(Some(shown), |n| self.parent(*n)).any(|n| n == child),
                false
            ) {
                // No parent shows it, so its lines would count as deleted.
                bail!(Unreadable {
                    block: EntityUri::block(&self.stable_id(child)?.expect("it shares its id")),
                    why: "two live blocks have this id, one below the other".into(),
                });
            }
        }
        children.sort_by_key(|(rank, _)| *rank);
        Ok(children.into_iter().map(|(_, child)| child).collect())
    }

    /// The node before `node` in the order of [`Self::children`]: the nearest
    /// shown one of its rank, else the last shown one of the next lower rank
    /// that has one. Reads only the siblings on the way.
    fn neighbour_before(
        &self,
        siblings: &Siblings,
        node: TreeID,
    ) -> anyhow::Result<Option<TreeID>> {
        let is_shown = |n: TreeID| anyhow::Ok(self.shown(n)? == n);
        let rank = self.order_rank(node)?;
        for &n in siblings.all[..siblings.at[&node]].iter().rev() {
            if self.order_rank(n)? == rank && is_shown(n)? {
                return Ok(Some(n));
            }
        }
        if rank == 0 {
            return Ok(None);
        }
        let mut found: Option<(u8, TreeID)> = None;
        for &n in siblings.all.iter().rev() {
            let r = self.order_rank(n)?;
            if r < rank && found.is_none_or(|(best, _)| r > best) && is_shown(n)? {
                found = Some((r, n));
                if r + 1 == rank {
                    break;
                }
            }
        }
        Ok(found.map(|(_, n)| n))
    }

    /// The nodes below the block of `node`, below each live node of its id.
    fn all_below(&self, node: Option<TreeID>) -> anyhow::Result<Vec<TreeID>> {
        self.lists_read.fetch_add(1, Ordering::Relaxed);
        Ok(match node {
            None => self.nodes_below(None),
            Some(node) => {
                let nodes = planted_faults::fault!(
                    "holon-file-sync-ports::one-of-two-equal-pages-hides-the-other",
                    self.all_of(node)?,
                    vec![node]
                );
                nodes
                    .into_iter()
                    .flat_map(|n| self.nodes_below(Some(n)))
                    .collect()
            }
        })
    }

    pub(super) fn meta(&self, node: TreeID) -> anyhow::Result<LoroMap> {
        self.tree
            .get_meta(node)
            .with_context(|| format!("the meta of node {node:?} in {:?}", self.name))
    }

    pub(super) fn name_of(&self, node: TreeID) -> anyhow::Result<Name> {
        let mount = match holon_loro::shared_tree::read_mount_info(&self.tree, node) {
            Err(_) => return Ok(Name::NotKnown),
            Ok(mount) => mount,
        };
        let id = self.stable_id(node)?;
        Ok(match mount {
            None => match id {
                Some(id) => Name::Block(EntityUri::block(&id)),
                None => Name::NotKnown,
            },
            Some(info) => match (&info.kind, id) {
                (KindRecord::Recorded(ShareKind::Page { .. }), _) => {
                    Name::MountedPage(info.placed_page().expect("a page share places its page"))
                }
                (KindRecord::Recorded(ShareKind::Block), Some(id)) => {
                    Name::BlockMount(EntityUri::block(&id))
                }
                _ => Name::NotKnown,
            },
        })
    }

    /// `None`: the create of the node is not complete.
    fn stable_id(&self, node: TreeID) -> anyhow::Result<Option<String>> {
        Ok(match holon_loro::classify(&self.tree, node) {
            LiveNode::Settled(id) => Some(id),
            LiveNode::HalfBorn => None,
            LiveNode::MetaUnreadable => bail!(
                "the meta of the live node {node:?} in {:?} cannot be read under its lock",
                self.name
            ),
        })
    }

    pub(super) fn is_page(&self, node: TreeID) -> anyhow::Result<bool> {
        match string_list(&self.meta(node)?, "tags") {
            Ok(tags) => Ok(tags.iter().any(|t| t == PAGE_TAG)),
            Err(why) => {
                let id = self.stable_id(node)?.context("a page test of a new node")?;
                bail!(Unreadable {
                    block: EntityUri::block(&id),
                    why,
                })
            }
        }
    }

    /// `None`: the name of the parent or of the neighbour before is not known.
    pub(super) fn place(&self, node: TreeID) -> anyhow::Result<Option<Place>> {
        self.place_in(node, &mut Before::new())
    }

    /// [`Self::place`], listing what stands below a parent only when `before`
    /// does not have it. A sibling that cannot be read stops it only when the
    /// place needs that one.
    pub(super) fn place_in(
        &self,
        node: TreeID,
        before: &mut Before,
    ) -> anyhow::Result<Option<Place>> {
        let node = self.shown(node)?;
        let parent = self.parent(node);
        let parent_uri = match parent {
            None => self.container.clone().unwrap_or_else(EntityUri::no_parent),
            Some(p) => match self.name_of(p)?.uri() {
                Some(u) => u.clone(),
                None => return Ok(None),
            },
        };
        // Two live nodes of one id are one block with one list.
        let above = parent.map(|p| self.shown(p)).transpose()?;
        let siblings = match before.entry(above) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(new) => {
                let all = self.all_below(above)?;
                let at = all.iter().enumerate().map(|(i, n)| (*n, i)).collect();
                new.insert(Siblings { all, at })
            }
        };
        let neighbour = self.neighbour_before(siblings, node)?;
        let after = match neighbour {
            None => None,
            Some(n) => match self.name_of(n)?.uri() {
                Some(u) => Some(u.clone()),
                None => return Ok(None),
            },
        };
        Ok(Some(Place {
            parent: parent_uri,
            after,
        }))
    }

    /// The block of `node`, with `id` as its own id.
    pub(super) fn read_block(
        &self,
        node: TreeID,
        id: &EntityUri,
        parent: &EntityUri,
    ) -> anyhow::Result<Block> {
        self.blocks_read.fetch_add(1, Ordering::Relaxed);
        let mut block = read_node(&self.tree, node).map_err(|why| Unreadable {
            block: id.clone(),
            why,
        })?;
        assert_eq!(&block.id, id, "node {node:?} in {:?}", self.name);
        block.parent_id = parent.clone();
        Ok(block)
    }

    /// `node` and every live block below it in document order, and the pages
    /// directly below them. `None`: a node in it has no known name.
    pub(super) fn subtree(
        &self,
        node: TreeID,
    ) -> anyhow::Result<Option<(Vec<StoredBlock>, Vec<PageBelow>)>> {
        let Name::Block(id) = self.name_of(node)? else {
            return Ok(None);
        };
        let Some(place) = self.place(node)? else {
            return Ok(None);
        };
        let mut blocks = Vec::new();
        let mut below = Vec::new();
        let complete = planted_faults::fault!(
            "holon-file-sync-ports::read-the-whole-document",
            self.collect(
                node,
                id,
                place,
                &mut blocks,
                &mut below,
                &mut HashSet::new()
            )?,
            {
                for n in self.tree.get_nodes(false) {
                    if let Name::Block(id) = self.name_of(n.id)? {
                        self.read_block(n.id, &id, &EntityUri::no_parent())?;
                    }
                }
                self.collect(
                    node,
                    id,
                    place,
                    &mut blocks,
                    &mut below,
                    &mut HashSet::new(),
                )?
            }
        );
        Ok(complete.then_some((blocks, below)))
    }

    /// As [`Self::subtree`], for everything below the container of this share.
    pub(super) fn below_container(
        &self,
        container: &EntityUri,
    ) -> anyhow::Result<Option<(Vec<StoredBlock>, Vec<PageBelow>)>> {
        let (mut blocks, mut below) = (Vec::new(), Vec::new());
        let complete = self.collect_below(
            None,
            container,
            &mut blocks,
            &mut below,
            &mut HashSet::new(),
        )?;
        Ok(complete.then_some((blocks, below)))
    }

    /// The row of the page that the mount of a block share stands for.
    pub(super) fn container_row(
        &self,
        mount: TreeID,
        id: &EntityUri,
        share: &str,
        place: Place,
    ) -> anyhow::Result<StoredBlock> {
        let block = as_container(self.read_block(mount, id, &place.parent)?, share);
        Ok(StoredBlock { block, place })
    }

    /// A block above a page: its title names a folder, so a value that cannot
    /// be read leaves only the text.
    fn read_above(
        &self,
        node: TreeID,
        id: &EntityUri,
        parent: &EntityUri,
    ) -> anyhow::Result<Block> {
        let read = self.read_block(node, id, parent);
        match planted_faults::fault!(
            "holon-file-sync-ports::damaged-folder-stops-the-page",
            read.map_err(|e| e.downcast::<Unreadable>()),
            return read
        ) {
            Ok(block) => Ok(block),
            Err(Err(e)) => Err(e),
            Err(Ok(_)) => {
                let text = match self.meta(node)?.get(CONTENT_RAW) {
                    Some(ValueOrContainer::Container(Container::Text(text))) => text.to_string(),
                    Some(ValueOrContainer::Value(LoroValue::String(text))) => text.to_string(),
                    _ => String::new(),
                };
                Ok(Block::new_text(id.clone(), parent.clone(), text))
            }
        }
    }

    fn collect(
        &self,
        node: TreeID,
        id: EntityUri,
        place: Place,
        blocks: &mut Vec<StoredBlock>,
        below: &mut Vec<PageBelow>,
        seen: &mut HashSet<TreeID>,
    ) -> anyhow::Result<bool> {
        if !seen.insert(node) {
            bail!(Unreadable {
                block: id,
                why: "two live blocks have this id, one below the other".into(),
            });
        }
        let block = self.read_block(node, &id, &place.parent)?;
        blocks.push(StoredBlock { block, place });
        self.collect_below(Some(node), &id, blocks, below, seen)
    }

    fn collect_below(
        &self,
        node: Option<TreeID>,
        id: &EntityUri,
        blocks: &mut Vec<StoredBlock>,
        below: &mut Vec<PageBelow>,
        seen: &mut HashSet<TreeID>,
    ) -> anyhow::Result<bool> {
        let mut after: Option<EntityUri> = None;
        for child in self.children(node)? {
            let name = self.name_of(child)?;
            let child_place = Place {
                parent: id.clone(),
                after: after.clone(),
            };
            match &name {
                Name::NotKnown => return Ok(false),
                Name::MountedPage(page) | Name::BlockMount(page) => {
                    if !planted_faults::fault!(
                        "holon-file-sync-ports::subtree-hides-a-mount",
                        false,
                        true
                    ) {
                        below.push(PageBelow {
                            page: page.clone(),
                            place: child_place,
                        });
                    }
                }
                Name::Block(child_id) => {
                    if self.is_page(child)? {
                        below.push(PageBelow {
                            page: child_id.clone(),
                            place: child_place,
                        });
                    } else if !self.collect(
                        child,
                        child_id.clone(),
                        child_place,
                        blocks,
                        below,
                        seen,
                    )? {
                        return Ok(false);
                    }
                }
            }
            after = name.uri().cloned();
        }
        Ok(true)
    }

    /// The pages at or below `node` that are not below another of them: a
    /// page or a mount. Also those below a node that is not the first of its
    /// id: a deletion takes nodes. `None`: a node on the way has no known name.
    pub(super) fn pages_at_or_below(&self, node: TreeID) -> anyhow::Result<Option<Vec<EntityUri>>> {
        let mut out = Vec::new();
        let mut stack = vec![node];
        let mut seen = HashSet::new();
        while let Some(n) = stack.pop() {
            if !seen.insert(n) {
                continue;
            }
            match self.name_of(n)? {
                Name::NotKnown => return Ok(None),
                Name::MountedPage(p) | Name::BlockMount(p) => out.push(p),
                Name::Block(id) if self.is_page(n)? => out.push(id),
                Name::Block(_) => {
                    for n in self.all_of(n)? {
                        stack.extend(self.nodes_below(Some(n)));
                    }
                }
            }
        }
        Ok(Some(out))
    }

    /// The row of the container `mount` for the pages below it.
    pub(super) fn container_above(
        &self,
        mount: TreeID,
        id: &EntityUri,
        share: &str,
        parent: &EntityUri,
    ) -> anyhow::Result<Block> {
        Ok(as_container(self.read_above(mount, id, parent)?, share))
    }

    /// The blocks above `node`, from the top, which stands below `top`.
    /// `None`: one has no known name.
    pub(super) fn above(
        &self,
        node: TreeID,
        top: &EntityUri,
    ) -> anyhow::Result<Option<Vec<Block>>> {
        let mut out = Vec::new();
        let mut parent = top.clone();
        for n in self.way_up(node)?.into_iter().skip(1).rev() {
            let Name::Block(id) = self.name_of(n)? else {
                return Ok(None);
            };
            out.push(self.read_above(n, &id, &parent)?);
            parent = id;
        }
        Ok(Some(out))
    }

    /// The page that shows `node`, the nearest at or above it: its name, or
    /// `None` when there is none. `Err(())` inside: a node on the way has no
    /// known name.
    pub(super) fn page_of(&self, node: TreeID) -> anyhow::Result<Result<Option<EntityUri>, ()>> {
        for n in self.way_up(node)? {
            match self.name_of(n)? {
                Name::NotKnown => return Ok(Err(())),
                Name::MountedPage(p) | Name::BlockMount(p) => return Ok(Ok(Some(p))),
                Name::Block(id) => {
                    if self.is_page(n)? {
                        return Ok(Ok(Some(id)));
                    }
                }
            }
        }
        Ok(Ok(None))
    }

    /// Each mount and each node without an id, read once for each call of the
    /// port that needs them.
    pub(super) fn whole(&self) -> anyhow::Result<&Whole> {
        if let Some(whole) = self.whole.get() {
            return Ok(whole);
        }
        let mut unsettled = false;
        let mut unnamed_mount = false;
        let mut mounts = Vec::new();
        for node in holon_loro::irregular_nodes(self.raw) {
            self.blocks_read.fetch_add(1, Ordering::Relaxed);
            match holon_loro::shared_tree::read_mount_info(&self.tree, node) {
                Err(_) => {
                    unnamed_mount = true;
                    mounts.push(Mount {
                        node,
                        share: None,
                        page: None,
                    });
                }
                Ok(Some(info)) => {
                    let named = matches!(info.kind, KindRecord::Recorded(_));
                    unnamed_mount |= !named;
                    let page = self.name_of(node)?.uri().cloned();
                    mounts.push(Mount {
                        node,
                        share: Some(info.shared_tree_id.to_string()),
                        page,
                    });
                }
                Ok(None) => unsettled |= self.stable_id(node)?.is_none(),
            }
        }
        Ok(self.whole.get_or_init(|| Whole {
            unsettled,
            unnamed_mount,
            mounts,
        }))
    }

    fn mounts(&self) -> &Mounts {
        self.mounts.expect("only the global document holds mounts")
    }

    fn note(&self, id: &str, report: MountReport<'_>) {
        let mut duplicated = self.mounts().duplicated.lock().expect("no panic holds it");
        match report {
            MountReport::Duplicated { .. } => duplicated.insert(id.to_string()),
            MountReport::Resolved { .. } => duplicated.remove(id),
        };
    }

    fn live(&self) -> anyhow::Result<&[(String, TreeID, Name)]> {
        if let Some(live) = self.live.get() {
            return Ok(live);
        }
        let ids = holon_loro::loro_backend::live_share_ids(
            self.raw,
            &self.mounts().cache,
            |id, report| self.note(id, report),
        );
        let mut live = Vec::new();
        for share in ids {
            let mount = self
                .mount_node(&share)?
                .with_context(|| format!("the live share {share} has no mount"))?;
            let name = self.name_of(mount)?;
            live.push((share, mount, name));
        }
        Ok(self.live.get_or_init(|| live))
    }

    /// The ids of the shares with a live mount.
    pub(super) fn live_shares(&self) -> anyhow::Result<BTreeSet<String>> {
        Ok(self.live()?.iter().map(|(id, _, _)| id.clone()).collect())
    }

    /// The first live mount of `share`. For a share without one this reads
    /// every live node.
    fn mount_node(&self, share: &str) -> anyhow::Result<Option<TreeID>> {
        let mount = holon_loro::loro_backend::mount_node_of(
            self.raw,
            &self.mounts().cache,
            share,
            |id, r| self.note(id, r),
        )?;
        if mount.is_none() {
            let walked = self.tree.get_nodes(false).len();
            self.blocks_read.fetch_add(walked, Ordering::Relaxed);
        }
        Ok(mount)
    }

    /// The live mount of `share`.
    pub(super) fn mount_of(&self, share: &str) -> anyhow::Result<MountOf> {
        let live = self.live()?.iter().find(|(id, _, _)| id == share);
        let node = planted_faults::fault!(
            "holon-file-sync-ports::walk-for-a-share-without-mount",
            live.map(|(_, mount, _)| *mount),
            self.mount_node(share)?
        );
        let duplicated = planted_faults::fault!(
            "holon-file-sync-ports::two-mounts-count-as-one",
            self.mounts()
                .duplicated
                .lock()
                .expect("no panic holds it")
                .contains(share),
            false
        );
        Ok(match (duplicated, node) {
            (true, _) => MountOf::Many,
            (false, Some(node)) => MountOf::Live(node),
            (false, None) => MountOf::NotLive,
        })
    }
}

fn as_container(mut row: Block, share: &str) -> Block {
    let updated_at = row.updated_at;
    holon_loro::shared_tree::fill_block_share_mount_row(&mut row, share);
    // The fill sets the time of the look.
    row.updated_at = updated_at;
    row
}
