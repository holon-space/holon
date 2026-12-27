//! One change: compare every expected value, prove every write, then write.
//! Nothing that can fail for a known reason runs after the first write,
//! because a failed batch stays committed.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;

use anyhow::Context;
use holon_api::BlockEdges;
use holon_api::EntityUri;
use holon_api::block::Block;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::Expect;
use holon_file_sync::store_port::MovedFrom;
use holon_file_sync::store_port::PageBelow;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoreChange;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StoreRefusal;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::types::ChangeNo;
use holon_loro::WriteOrigin;
use holon_loro::loro_backend::NewBlockWithProperties;
use holon_loro::loro_backend::write_new_node;
use loro::LoroDoc;
use loro::LoroMap;
use loro::LoroTree;
use loro::LoroValue;
use loro::TreeID;

use super::fields;
use super::proof;
use super::reader::MOVED_FROM;
use super::reader::Reader;
use super::reader::Unreadable;
use super::version::doc_key;
use super::view::container_now;

pub(super) fn batch(
    readers: &[Reader],
    change: &StoreChange,
    now: i64,
    hold: Option<&(dyn Fn(usize) + Send + Sync)>,
) -> anyhow::Result<Applied> {
    let reader_of = |d: &StoreDoc| {
        readers
            .iter()
            .find(|r| r.name == *d)
            .expect("each document of the change is locked")
    };
    let mine = reader_of(&change.doc);

    let late = |e: &Expect| match e {
        Expect::Field { .. } => planted_faults::fault!(
            "holon-file-sync-ports::field-checked-after-first-write",
            false,
            true
        ),
        Expect::Place { .. } => planted_faults::fault!(
            "holon-file-sync-ports::place-checked-after-first-write",
            false,
            true
        ),
        // `plan` checks the id of each Create before the first write.
        Expect::Absent(_) => false,
        Expect::Subtree { .. } => planted_faults::fault!(
            "holon-file-sync-ports::subtree-checked-after-first-write",
            false,
            true
        ),
    };
    let stale_of = |now_late: bool| -> anyhow::Result<Vec<EntityUri>> {
        let mut stale = Vec::new();
        for (d, e) in &change.expects {
            if late(e) == now_late {
                stale.extend(differing(reader_of(d), e)?);
            }
        }
        stale.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        stale.dedup();
        Ok(stale)
    };
    let prove = planted_faults::fault!("holon-file-sync-ports::proof-during-writes", true, false);
    let prepare = || -> anyhow::Result<Result<Vec<Option<Block>>, Applied>> {
        let across = planted_faults::fault!(
            "holon-file-sync-ports::a-line-of-another-document-is-only-stale",
            across(readers, mine, change)?,
            None
        );
        if let Some(refused) = across {
            return Ok(Err(Applied::Never(refused)));
        }
        let stale = stale_of(false)?;
        if !stale.is_empty() {
            return Ok(Err(Applied::Stale(stale)));
        }
        if prove && let Some(refused) = plan(readers, mine, change)? {
            return Ok(Err(refused));
        }
        Ok(proof::prove(mine, &change.writes)?.map_err(Applied::Never))
    };
    let contents = match prepare() {
        Ok(Ok(contents)) => contents,
        Ok(Err(refused)) => return Ok(refused),
        // The next look says which page has it.
        Err(e) => return Ok(Applied::Stale(vec![e.downcast::<Unreadable>()?.block])),
    };

    let tree = mine.tree();
    let mut created: HashMap<EntityUri, TreeID> = HashMap::new();
    let node = |created: &HashMap<EntityUri, TreeID>, id: &EntityUri| -> anyhow::Result<TreeID> {
        match created.get(id) {
            Some(n) => Ok(*n),
            None => mine
                .node(id)?
                .with_context(|| format!("a write needs {id}, which is not in {:?}", mine.name)),
        }
    };
    let parent_node =
        |created: &HashMap<EntityUri, TreeID>, id: &EntityUri| -> anyhow::Result<Option<TreeID>> {
            if id.is_no_parent() || Some(id) == mine.container() {
                return Ok(None);
            }
            node(created, id).map(Some)
        };
    let place_at = |created: &HashMap<EntityUri, TreeID>,
                    target: TreeID,
                    place: &Place|
     -> anyhow::Result<()> {
        match &place.after {
            None => tree.mov_to(target, parent_node(created, &place.parent)?, 0)?,
            Some(after) => {
                let after = node(created, after)?;
                let rank = mine.order_rank(target)?;
                // The first line of its kind: in the tree the others of its
                // kind can stand before `after`.
                let mut first = None;
                if mine.order_rank(after)? < rank {
                    for other in mine.nodes_below(parent_node(created, &place.parent)?) {
                        if other != target && mine.order_rank(other)? == rank {
                            first = Some(other);
                            break;
                        }
                    }
                }
                match first {
                    Some(first) => tree.mov_before(target, first)?,
                    None => tree.mov_after(target, after)?,
                }
            }
        }
        Ok(())
    };
    let changed_now = |write: &BlockWrite, meta: &LoroMap| -> anyhow::Result<()> {
        if crate::moves_the_time(change, write) {
            meta.insert("updated_at", LoroValue::from(now))?;
        }
        Ok(())
    };
    for (n, write) in change.writes.iter().enumerate() {
        if n == 1 {
            let stale = stale_of(true)?;
            if !stale.is_empty() {
                return Ok(Applied::Stale(stale));
            }
        }
        if n > 0
            && let Some(hold) = hold
        {
            hold(n);
        }
        match write {
            BlockWrite::Create { block, moved_from } => {
                let new = write_new(mine.raw(), tree, &block.block, moved_from.as_ref())?;
                place_at(&created, new, &block.place)?;
                created.insert(block.block.id.clone(), new);
            }
            BlockWrite::SetField {
                block,
                field,
                value,
            } => {
                let meta = mine.meta(node(&created, block)?)?;
                if let Some(content) = &contents[n] {
                    fields::write_content(mine.raw(), &meta, content)?;
                } else if !fields::is_content(field) {
                    fields::write(&meta, field, value.as_ref())?;
                }
                changed_now(write, &meta)?;
            }
            BlockWrite::Move { block, place } => {
                let target = node(&created, block)?;
                place_at(&created, target, place)?;
                changed_now(write, &mine.meta(target)?)?;
            }
            BlockWrite::Delete(block) => {
                // The block is gone only when no node has its id. One of them
                // can go with the other.
                keep_what_stands_elsewhere(mine, node(&created, block)?)?;
                loop {
                    let Some(n) = mine.block_node(block)? else {
                        break;
                    };
                    tree.delete(n)?;
                }
            }
        }
    }
    let raw = mine.raw();
    // Committed here, not when the lock ends, so that the count holds this
    // change and no change of another writer.
    raw.set_next_commit_origin(&WriteOrigin::BlockOps.for_current_batch().as_origin());
    raw.commit();
    Ok(Applied::Done(ChangeNo(raw.len_ops() as u64)))
}

/// The answer when an expected value of `change` is not the one of now.
pub(super) fn stale(readers: &[Reader], change: &StoreChange) -> anyhow::Result<Option<Applied>> {
    let mut stale = Vec::new();
    for (doc, expect) in &change.expects {
        let reader = readers
            .iter()
            .find(|r| r.name == *doc)
            .expect("each document of the change is locked");
        let differing = match expect {
            // The page of a shared block stands in the global document.
            Expect::Subtree { blocks, pages }
                if reader.container() == Some(&blocks[0].block.id) =>
            {
                container_now(readers, &blocks[0].block.id)
                    .map(|now| other_blocks(now, blocks, pages))
            }
            _ => differing(reader, expect),
        };
        match differing {
            Ok(blocks) => stale.extend(blocks),
            // The next look says which page has it.
            Err(e) => stale.push(e.downcast::<Unreadable>()?.block),
        }
    }
    stale.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    stale.dedup();
    Ok((!stale.is_empty()).then_some(Applied::Stale(stale)))
}

/// A block has the children of all nodes of its id. One of these nodes can
/// stand below `deleted` while the block stands elsewhere: its children go to
/// the first node of the block.
fn keep_what_stands_elsewhere(mine: &Reader, deleted: TreeID) -> anyhow::Result<()> {
    let mut nodes = mine.all_of(deleted)?;
    let mut read = 0;
    while let Some(&node) = nodes.get(read) {
        nodes.extend(mine.nodes_below(Some(node)));
        read += 1;
    }
    let going: HashSet<TreeID> = nodes.iter().copied().collect();
    for node in nodes {
        let first = mine.shown(node)?;
        let stands_elsewhere = planted_faults::fault!(
            "holon-file-sync-ports::delete-takes-the-lines-of-an-equal-page",
            !going.contains(&first),
            false
        );
        if stands_elsewhere {
            for child in mine.nodes_below(Some(node)) {
                mine.tree().mov(child, first)?;
            }
        }
    }
    Ok(())
}

/// A new node at the root, with every field of `block`.
pub(super) fn write_new(
    doc: &LoroDoc,
    tree: &LoroTree,
    block: &Block,
    moved_from: Option<&MovedFrom>,
) -> anyhow::Result<TreeID> {
    let request = NewBlockWithProperties {
        parent_id: EntityUri::no_parent(),
        id: block.id.clone(),
        content: block.to_block_content(),
        properties: fields::stored_properties(block),
        edges: BlockEdges::of(block),
    };
    let (_, node) = write_new_node(doc, tree, &request, block.created_at)?;
    let meta = tree.get_meta(node)?;
    if block.updated_at != block.created_at {
        meta.insert("updated_at", LoroValue::from(block.updated_at))?;
    }
    if let Some(m) = moved_from {
        let copied: Vec<(String, String)> = m
            .copied
            .iter()
            .map(|(line, hash)| (line.to_string(), hex(&hash.0)))
            .collect();
        let json = serde_json::json!({
            "old": m.old.to_string(),
            "doc": doc_key(&m.doc),
            "copied": copied,
        });
        meta.insert(MOVED_FROM, json.to_string().as_str())?;
    }
    Ok(node)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The blocks whose value differs from `expect`.
fn differing(r: &Reader, expect: &Expect) -> anyhow::Result<Vec<EntityUri>> {
    let differs = |same: bool, id: &EntityUri| if same { vec![] } else { vec![id.clone()] };
    Ok(match expect {
        Expect::Field {
            block,
            field,
            value,
        } => {
            let now = match r.block_node(block)? {
                None => None,
                Some(n) => match r.place(n)? {
                    None => None,
                    Some(place) => Some(fields::field_value(
                        &r.read_block(n, block, &place.parent)?,
                        field,
                    )),
                },
            };
            let value = planted_faults::fault!(
                "holon-file-sync-ports::expected-field-not-normal",
                fields::normal(field, value.clone()),
                value.clone()
            );
            differs(now == Some(value), block)
        }
        Expect::Place { block, place } => {
            let now = match r.node(block)? {
                None => None,
                Some(n) => r.place(n)?,
            };
            differs(now.as_ref() == Some(place), block)
        }
        Expect::Absent(id) => differs(r.block_node(id)?.is_none(), id),
        Expect::Subtree { blocks, pages } => {
            let root = &blocks
                .first()
                .expect("an expected sub-tree holds its root")
                .block
                .id;
            let now = match r.block_node(root)? {
                None => None,
                Some(n) => r.subtree(n)?,
            };
            other_blocks(now, blocks, pages)
        }
    })
}

/// The blocks of an expected page that are not `now` as expected.
fn other_blocks(
    now: Option<(Vec<StoredBlock>, Vec<PageBelow>)>,
    blocks: &[StoredBlock],
    pages: &[PageBelow],
) -> Vec<EntityUri> {
    let mut ids: Vec<EntityUri> = match now {
        None => blocks.iter().map(|s| s.block.id.clone()).collect(),
        Some((now, below)) => {
            let now: HashMap<_, _> = now.iter().map(|s| (&s.block.id, s)).collect();
            let was: HashMap<_, _> = blocks.iter().map(|s| (&s.block.id, s)).collect();
            let mut ids: Vec<EntityUri> = was
                .iter()
                .filter(|(id, s)| now.get(*id) != Some(*s))
                .chain(now.iter().filter(|(id, _)| !was.contains_key(*id)))
                .map(|(id, _)| (*id).clone())
                .collect();
            if below != pages {
                ids.push(blocks[0].block.id.clone());
            }
            ids
        }
    };
    ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    ids.dedup();
    ids
}

/// What the writes of a batch leave: which blocks live and where.
struct Plan<'r, 'a> {
    mine: &'r Reader<'a>,
    created: HashMap<EntityUri, EntityUri>,
    moved: HashMap<EntityUri, EntityUri>,
    deleted: BTreeSet<EntityUri>,
    /// The pages that a create or a move of this batch places.
    pages: Vec<EntityUri>,
}

impl Plan<'_, '_> {
    fn is_top(&self, id: &EntityUri) -> bool {
        id.is_no_parent() || Some(id) == self.mine.container()
    }

    /// A block of this document, not the mount of another one.
    fn is_block(&self, id: &EntityUri) -> anyhow::Result<bool> {
        Ok(self.created.contains_key(id) || self.mine.block_node(id)?.is_some())
    }

    fn parent_of(&self, id: &EntityUri) -> anyhow::Result<Option<EntityUri>> {
        if let Some(p) = self.moved.get(id).or_else(|| self.created.get(id)) {
            return Ok(Some(p.clone()));
        }
        let Some(node) = self.mine.node(id)? else {
            return Ok(None);
        };
        Ok(self.mine.place(node)?.map(|p| p.parent))
    }

    /// `id` and each block above it, below the top. The flag says whether the
    /// last one stands at the top; if not, its place is not known.
    fn chain(&self, id: &EntityUri) -> anyhow::Result<(Vec<EntityUri>, bool)> {
        let mut chain = vec![id.clone()];
        loop {
            let at = chain.last().expect("it starts with one");
            match self.parent_of(at)? {
                None => return Ok((chain, false)),
                Some(p) if self.is_top(&p) => return Ok((chain, true)),
                Some(p) => {
                    let twice = planted_faults::fault!(
                        "holon-file-sync-ports::one-id-below-itself-goes-round",
                        chain.contains(&p),
                        false
                    );
                    if twice {
                        anyhow::bail!(Unreadable {
                            block: p,
                            why: "two live blocks have this id, one below the other".into(),
                        });
                    }
                    chain.push(p);
                }
            }
        }
    }

    fn alive(&self, id: &EntityUri) -> anyhow::Result<bool> {
        if self.is_top(id) {
            return Ok(true);
        }
        let (chain, to_the_top) = self.chain(id)?;
        Ok(to_the_top && !chain.iter().any(|b| self.deleted.contains(b)))
    }

    fn below(&self, id: &EntityUri, ancestor: &EntityUri) -> anyhow::Result<bool> {
        Ok(!self.is_top(id) && self.chain(id)?.0.contains(ancestor))
    }

    /// No block comes to the top of a shared block: its mount names the one
    /// that is there, and the app deletes the share by that name alone.
    fn refused_at_the_top(&self, id: &EntityUri, place: &Place) -> anyhow::Result<Option<Applied>> {
        let top_of_shared_block = self
            .mine
            .container()
            .is_some_and(|c| *c == place.parent || place.parent.is_no_parent());
        let refused = planted_faults::fault!(
            "holon-file-sync-ports::line-beside-a-shared-block",
            top_of_shared_block,
            false
        );
        if !refused {
            return Ok(None);
        }
        let nodes = self.mine.children(None)?;
        let permitted = planted_faults::fault!(
            "holon-file-sync-ports::emptied-shared-block-takes-a-line",
            false,
            nodes.is_empty()
        );
        if permitted {
            return Ok(None);
        }
        self.refused_beside(id, nodes).map(Some)
    }

    /// A file that is gone says nothing for the others who share its page.
    fn page_of_a_share(&self, id: &EntityUri) -> anyhow::Result<bool> {
        let node = self.mine.block_node(id)?;
        let StoreDoc::Share(_) = self.mine.name else {
            return Ok(false);
        };
        planted_faults::fault!(
            "holon-file-sync-ports::a-page-goes-from-the-text-of-a-share",
            node.map_or(Ok(false), |node| self.mine.is_page(node)),
            Ok(false)
        )
    }

    fn top_of_the_share(&self, page: &EntityUri) -> anyhow::Result<EntityUri> {
        let chain = self.chain(page)?.0;
        let top = self.mine.container().or(chain.last());
        Ok(top.expect("a page is in its own chain").clone())
    }

    /// The top of a shared block goes only when no other line stands there.
    fn refused_from_the_top(&self, id: &EntityUri) -> anyhow::Result<Option<Applied>> {
        let at_the_top = self.parent_of(id)?.is_some_and(|p| self.is_top(&p));
        if self.mine.container().is_none() || !at_the_top {
            return Ok(None);
        }
        let own = self.mine.block_node(id)?;
        let mut others = Vec::new();
        for node in self.mine.children(None)? {
            let moved_below = match self.mine.name_of(node)?.uri() {
                Some(uri) => self.moved.get(uri).is_some_and(|p| !self.is_top(p)),
                None => false,
            };
            if Some(node) != own && !moved_below {
                others.push(node);
            }
        }
        let checked = planted_faults::fault!(
            "holon-file-sync-ports::top-goes-beside-another-line",
            !others.is_empty(),
            false
        );
        checked.then(|| self.refused_beside(id, others)).transpose()
    }

    /// The answer for a write of `id` at a top where `nodes` stand.
    fn refused_beside(&self, id: &EntityUri, nodes: Vec<TreeID>) -> anyhow::Result<Applied> {
        for node in nodes {
            let known = planted_faults::fault!(
                "holon-file-sync-ports::top-without-id-is-final",
                self.mine.name_of(node)?.uri().is_some(),
                true
            );
            if !known {
                return Ok(Applied::Stale(vec![id.clone()]));
            }
        }
        Ok(Applied::Never(StoreRefusal::BesideSharedBlock(id.clone())))
    }

    /// A live page that a delete of `block` would take along: one below it in
    /// the document or placed below it by this batch, and not moved away.
    fn page_below(&self, block: &EntityUri) -> anyhow::Result<Option<Applied>> {
        let mut pages = self.pages.clone();
        if let Some(n) = self.mine.block_node(block)? {
            // Fails for a block that stands below its second node.
            self.mine.children(Some(n))?;
            let nodes = self.mine.all_of(n)?;
            for child in nodes.iter().flat_map(|n| self.mine.nodes_below(Some(*n))) {
                match self.mine.pages_at_or_below(child)? {
                    Some(found) => pages.extend(found),
                    None => return Ok(Some(Applied::Stale(vec![block.clone()]))),
                }
            }
        }
        for page in pages {
            if page != *block && self.alive(&page)? && self.below(&page, block)? {
                return Ok(Some(Applied::Never(StoreRefusal::PageBelow {
                    deleted: block.clone(),
                    page,
                })));
            }
        }
        Ok(None)
    }

    /// The parent or the neighbour of `place` that is not there.
    fn missing_in(&self, place: &Place) -> anyhow::Result<Option<EntityUri>> {
        let is_block = planted_faults::fault!(
            "holon-file-sync-ports::mount-as-parent",
            self.is_top(&place.parent) || self.is_block(&place.parent)?,
            true
        );
        if !is_block || !self.alive(&place.parent)? {
            return Ok(Some(place.parent.clone()));
        }
        Ok(match &place.after {
            Some(a) if !self.alive(a)? || self.parent_of(a)?.as_ref() != Some(&place.parent) => {
                Some(a.clone())
            }
            _ => None,
        })
    }
}

/// A write to a block of another document. It comes before the expected values:
/// they name the document of the change, so there the block is only missing,
/// and the same change would be decided again for ever.
fn across(
    readers: &[Reader],
    mine: &Reader,
    change: &StoreChange,
) -> anyhow::Result<Option<StoreRefusal>> {
    for write in &change.writes {
        if let BlockWrite::SetField { block, .. }
        | BlockWrite::Move { block, .. }
        | BlockWrite::Delete(block) = write
            && mine.node(block)?.is_none()
            && let Some(refused) = in_another(readers, mine, block)?
        {
            return Ok(Some(refused));
        }
    }
    Ok(None)
}

fn in_another(
    readers: &[Reader],
    mine: &Reader,
    id: &EntityUri,
) -> anyhow::Result<Option<StoreRefusal>> {
    for r in readers.iter().filter(|r| r.name != mine.name) {
        if r.block_node(id)?.is_some() {
            return Ok(Some(StoreRefusal::AcrossDocuments { block: id.clone() }));
        }
    }
    Ok(None)
}

/// Proves each write against what the writes before it leave. `Some`: the
/// change does not land.
fn plan(
    readers: &[Reader],
    mine: &Reader,
    change: &StoreChange,
) -> anyhow::Result<Option<Applied>> {
    let missing = |id: &EntityUri| -> anyhow::Result<Applied> {
        Ok(match in_another(readers, mine, id)? {
            Some(refused) => Applied::Never(refused),
            None => Applied::Stale(vec![id.clone()]),
        })
    };
    let mut plan = Plan {
        mine,
        created: HashMap::new(),
        moved: HashMap::new(),
        deleted: BTreeSet::new(),
        pages: Vec::new(),
    };
    for write in &change.writes {
        if let BlockWrite::SetField { block, .. }
        | BlockWrite::Move { block, .. }
        | BlockWrite::Delete(block) = write
            && Some(block) == mine.container()
        {
            return Ok(Some(Applied::Never(StoreRefusal::ContainerRow(
                block.clone(),
            ))));
        }
        if let BlockWrite::SetField { block, .. } | BlockWrite::Delete(block) = write {
            let is_block = planted_faults::fault!(
                "holon-file-sync-ports::mount-as-target",
                plan.is_block(block)?,
                true
            );
            if !is_block {
                return Ok(Some(missing(block)?));
            }
        }
        match write {
            BlockWrite::Create { block, .. } => {
                let id = &block.block.id;
                if block.block.is_page() {
                    plan.pages.push(id.clone());
                }
                assert!(
                    !plan.created.contains_key(id),
                    "create of {id}, which this batch wrote"
                );
                // Another device can bring the id between the decision and this
                // write.
                let mounted = mine.name == StoreDoc::Global && mine.mounted(id)?.is_some();
                if mounted || mine.block_node(id)?.is_some() {
                    return Ok(Some(Applied::Stale(vec![id.clone()])));
                }
                if let Some(refused) = plan.refused_at_the_top(id, &block.place)? {
                    return Ok(Some(refused));
                }
                if let Some(id) = plan.missing_in(&block.place)? {
                    return Ok(Some(missing(&id)?));
                }
                plan.created.insert(id.clone(), block.place.parent.clone());
            }
            BlockWrite::SetField { block, .. } => {
                if !plan.alive(block)? {
                    return Ok(Some(missing(block)?));
                }
            }
            BlockWrite::Move { block, place } => {
                if !plan.alive(block)? {
                    return Ok(Some(missing(block)?));
                }
                assert!(
                    place.after.as_ref() != Some(block),
                    "{block} is placed after itself"
                );
                if plan.parent_of(block)?.as_ref() != mine.container()
                    && let Some(refused) = plan.refused_at_the_top(block, place)?
                {
                    return Ok(Some(refused));
                }
                if let Some(id) = plan.missing_in(place)? {
                    return Ok(Some(missing(&id)?));
                }
                if plan.below(&place.parent, block)? {
                    return Ok(Some(Applied::Never(StoreRefusal::Cycle(block.clone()))));
                }
                plan.moved.insert(block.clone(), place.parent.clone());
                match mine.node(block)? {
                    // Created in this batch: its pages are in `plan.pages`.
                    None => {}
                    Some(n) => match mine.pages_at_or_below(n)? {
                        Some(pages) => plan.pages.extend(pages),
                        None => return Ok(Some(Applied::Stale(vec![block.clone()]))),
                    },
                }
            }
            BlockWrite::Delete(block) => {
                if !plan.alive(block)? {
                    return Ok(Some(missing(block)?));
                }
                if plan.page_of_a_share(block)? {
                    return Ok(Some(Applied::Never(StoreRefusal::SharedPage {
                        page: block.clone(),
                        top: plan.top_of_the_share(block)?,
                    })));
                }
                let checked = planted_faults::fault!(
                    "holon-file-sync-ports::loro-delete-takes-the-page",
                    true,
                    false
                );
                if checked && let Some(refused) = plan.page_below(block)? {
                    return Ok(Some(refused));
                }
                if let Some(refused) = plan.refused_from_the_top(block)? {
                    return Ok(Some(refused));
                }
                plan.deleted.insert(block.clone());
            }
        }
    }
    Ok(None)
}
