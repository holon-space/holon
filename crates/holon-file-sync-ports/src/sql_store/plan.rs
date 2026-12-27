//! Proves a change against one snapshot and turns it into statements.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ops::Bound;

use holon_api::BlockWriteField;
use holon_api::EntityUri;
use holon_api::InlineMark;
use holon_core::fractional_index::gen_key_between;
use holon_core::fractional_index::gen_n_keys;
use holon_core::fractional_index::is_minted_key;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::Expect;
use holon_file_sync::store_port::PageBelow;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoreChange;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StoreRefusal;
use holon_file_sync::store_port::StoredBlock;

use super::Stmt;
use super::fields;
use super::fields::text;
use super::is_page;
use super::reads::Asks;
use super::reads::Kind;
use super::reads::Known;
use super::reads::Node;
use super::reads::Presence;

/// Why a change gets no statements.
#[derive(Debug)]
pub(super) enum Stop {
    Answer(Box<Applied>),
    /// Rows that the store cannot read.
    Wrong(anyhow::Error),
    /// The caller broke the contract of the port.
    Contract(String),
}

impl From<anyhow::Error> for Stop {
    fn from(e: anyhow::Error) -> Self {
        Stop::Wrong(e)
    }
}

/// What a caller must never ask, whatever the store holds.
pub(super) fn contract_of(change: &StoreChange) -> Result<(), Stop> {
    let block = |id: &EntityUri, what: &str| {
        if id.is_no_parent() {
            Err(Stop::Contract(format!("{what} names the root")))
        } else {
            Ok(())
        }
    };
    let parent = |place: &Place| {
        if place.parent.is_no_parent() && place.parent != EntityUri::no_parent() {
            Err(Stop::Contract(format!(
                "{} is no block and not the root, but a place names it as the parent",
                place.parent
            )))
        } else {
            Ok(())
        }
    };
    for (_, expect) in &change.expects {
        match expect {
            Expect::Field { block: id, .. } => block(id, "an expected field")?,
            Expect::Place { block: id, .. } => block(id, "an expected place")?,
            Expect::Absent(id) => block(id, "an expected absence")?,
            Expect::Subtree { blocks, .. } => match blocks.first() {
                Some(root) => block(&root.block.id, "an expected sub-tree")?,
                None => {
                    return Err(Stop::Contract(
                        "an expected sub-tree does not hold its root".to_string(),
                    ));
                }
            },
        }
    }
    for write in &change.writes {
        match write {
            BlockWrite::Create { block: new, .. } => {
                let id = &new.block.id;
                block(id, "a create")?;
                parent(&new.place)?;
                if new.block.parent_id != new.place.parent {
                    return Err(Stop::Contract(format!("{id} is created with two parents")));
                }
            }
            BlockWrite::SetField { block: id, .. } => block(id, "a field write")?,
            BlockWrite::Move { block: id, place } => {
                block(id, "a move")?;
                parent(place)?;
                if place.after.as_ref() == Some(id) {
                    return Err(Stop::Contract(format!("{id} is placed after itself")));
                }
            }
            BlockWrite::Delete(id) => block(id, "a delete")?,
        }
    }
    Ok(())
}

/// What a proof of `change` has to know.
pub(super) fn asks_of(change: &StoreChange) -> Asks {
    let mut asks = Asks::new();
    let mut ask = |kind: Kind, id: &EntityUri| {
        asks.insert((kind, id.clone()));
    };
    for (_, expect) in &change.expects {
        match expect {
            Expect::Field { block, .. } | Expect::Absent(block) => ask(Kind::Row, block),
            Expect::Place { block, .. } => {
                ask(Kind::Row, block);
                ask(Kind::Prev, block);
            }
            Expect::Subtree { blocks, .. } => {
                let root = &blocks
                    .first()
                    .expect("an expected sub-tree holds its root")
                    .block
                    .id;
                ask(Kind::Down, root);
                ask(Kind::Prev, root);
            }
        }
    }
    let deletes = change
        .writes
        .iter()
        .any(|w| matches!(w, BlockWrite::Delete(_)));
    for write in &change.writes {
        let mut parent = None;
        match write {
            BlockWrite::Create { block, .. } => {
                ask(Kind::Row, &block.block.id);
                parent = Some(&block.place.parent);
            }
            BlockWrite::SetField { block, field, .. } => {
                ask(Kind::Row, block);
                // A page that stops to be one goes with a deleted parent, and
                // the read of that parent ends at the page.
                if deletes && *field == BlockWriteField::Tags {
                    ask(Kind::Down, block);
                }
            }
            BlockWrite::Move { block, place } => {
                // A later `Delete` of the new parent needs all below it.
                ask(Kind::Down, block);
                parent = Some(&place.parent);
            }
            BlockWrite::Delete(block) => ask(Kind::Down, block),
        }
        if let Some(parent) = parent {
            if !parent.is_no_parent() {
                ask(Kind::Up, parent);
            }
            ask(Kind::Kids, parent);
        }
    }
    asks
}

/// `origin` stamps each row that the plan writes.
pub(super) fn plan(
    known: Known,
    change: &StoreChange,
    origin: &str,
    now: i64,
) -> Result<Vec<Stmt>, Stop> {
    let never = |doc: &StoreDoc| {
        Err(Stop::Answer(Box::new(Applied::Never(
            StoreRefusal::NoSuchDocument(doc.clone()),
        ))))
    };
    if change.doc != StoreDoc::Global {
        return never(&change.doc);
    }
    for (doc, _) in &change.expects {
        if *doc != StoreDoc::Global {
            return never(doc);
        }
    }
    for write in &change.writes {
        if let BlockWrite::Create {
            moved_from: Some(from),
            ..
        } = write
        {
            return never(&from.doc);
        }
    }
    let mut p = Planner {
        k: known,
        statements: Vec::new(),
        origin,
        rooted: HashSet::new(),
        texts: BTreeMap::new(),
    };
    let mut stale = Vec::new();
    for (_, expect) in &change.expects {
        stale.extend(p.differing(expect)?);
    }
    if !stale.is_empty() {
        return Err(stale_of(stale));
    }
    // The writes move blocks: a sibling before is known only from the lists.
    p.k.prev.clear();
    for write in &change.writes {
        p.write(write, crate::moves_the_time(change, write).then_some(now))?;
    }
    p.cut_marks()?;
    Ok(p.statements)
}

pub(super) fn stale_of(mut ids: Vec<EntityUri>) -> Stop {
    ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    ids.dedup();
    Stop::Answer(Box::new(Applied::Stale(ids)))
}

struct Planner<'a> {
    origin: &'a str,
    k: Known,
    statements: Vec<Stmt>,
    /// Blocks whose parents are proven to end at the root.
    rooted: HashSet<EntityUri>,
    /// Blocks whose content or marks this change writes; true when it names the
    /// marks.
    texts: BTreeMap<EntityUri, bool>,
}

fn no_value(block: &EntityUri, field: String, why: String) -> Stop {
    Stop::Answer(Box::new(Applied::Never(StoreRefusal::NoValue {
        block: block.clone(),
        field,
        why,
    })))
}

/// The reads of a change hold all that its plan asks for.
fn not_read(what: String) -> Stop {
    Stop::Wrong(anyhow::anyhow!("no read gave {what}"))
}

impl Planner<'_> {
    fn here(&self, id: &EntityUri) -> Result<bool, Stop> {
        match self.k.presence(id) {
            Presence::Here => Ok(true),
            Presence::Gone => Ok(false),
            Presence::NotRead => Err(not_read(format!("whether {id} is there"))),
        }
    }

    fn children(
        &self,
        id: &EntityUri,
    ) -> Result<impl DoubleEndedIterator<Item = &EntityUri>, Stop> {
        Ok(self.k.children(id)?.into_iter())
    }

    /// Fails when `id` is above itself: a walk below it would have no end.
    fn no_circle(&self, id: &EntityUri) -> Result<(), Stop> {
        let mut at = id;
        for _ in 0..=self.k.nodes.len() {
            match self.k.nodes.get(at) {
                Some(node) if node.parent == *id => {
                    return Err(Stop::Wrong(anyhow::anyhow!(
                        "the parents of {id} form a circle"
                    )));
                }
                Some(node) => at = &node.parent,
                None => break,
            }
        }
        Ok(())
    }

    /// The sub-tree of `id`; each block of it can be read.
    fn subtree(&self, id: &EntityUri) -> Result<Vec<EntityUri>, Stop> {
        let mut out = vec![id.clone()];
        let mut at = 0;
        while at < out.len() {
            if !planted_faults::fault!(
                "holon-file-sync-ports::sql-delete-takes-an-unreadable-row",
                false,
                true
            ) {
                self.k.block(&out[at])?;
            }
            let below: Vec<EntityUri> = self.children(&out[at])?.cloned().collect();
            out.extend(below);
            at += 1;
        }
        Ok(out)
    }

    /// The blocks of the sub-tree of `id` and the pages directly below them,
    /// both in document order; the content of such a page is in neither.
    fn parts(&self, id: &EntityUri) -> Result<(Vec<EntityUri>, Vec<EntityUri>), Stop> {
        self.no_circle(id)?;
        let (mut blocks, mut pages) = (vec![id.clone()], Vec::new());
        let mut stack: Vec<&EntityUri> = self.children(id)?.rev().collect();
        while let Some(at) = stack.pop() {
            if self.k.is_page(at)? {
                pages.push(at.clone());
                continue;
            }
            stack.extend(self.children(at)?.rev());
            blocks.push(at.clone());
        }
        Ok((blocks, pages))
    }

    fn differing(&self, expect: &Expect) -> Result<Vec<EntityUri>, Stop> {
        let differs = |same: bool, id: &EntityUri| if same { vec![] } else { vec![id.clone()] };
        Ok(match expect {
            Expect::Field {
                block,
                field,
                value,
            } => {
                let now = if self.here(block)? {
                    Some(fields::field_value(self.k.block(block)?, field))
                } else {
                    None
                };
                let value = fields::normal(field, value.clone());
                differs(now == Some(value), block)
            }
            Expect::Place { block, place } => {
                let now = if self.here(block)? {
                    Some(self.k.place(block)?)
                } else {
                    None
                };
                differs(now.as_ref() == Some(place), block)
            }
            Expect::Absent(id) => differs(!self.here(id)?, id),
            Expect::Subtree {
                blocks: expected,
                pages,
            } => {
                let root = &expected
                    .first()
                    .expect("an expected sub-tree holds its root")
                    .block
                    .id;
                if !self.here(root)? {
                    return Ok(vec![root.clone()]);
                }
                let expected: Vec<StoredBlock> = expected
                    .iter()
                    .cloned()
                    .map(|mut e| {
                        if planted_faults::fault!(
                            "holon-file-sync-ports::sql-expected-tree-keeps-its-order",
                            true,
                            false
                        ) {
                            fields::as_sets(&mut e.block);
                        }
                        e
                    })
                    .collect();
                let (ids, pages_now) = self.parts(root)?;
                let pages_now = pages_now
                    .into_iter()
                    .map(|page| {
                        let place = self.k.place(&page)?;
                        Ok(PageBelow { page, place })
                    })
                    .collect::<Result<Vec<_>, Stop>>()?;
                let now = ids
                    .iter()
                    .map(|id| Ok((id, self.k.stored(id)?)))
                    .collect::<Result<HashMap<_, _>, Stop>>()?;
                let known: HashSet<&EntityUri> = expected.iter().map(|e| &e.block.id).collect();
                let mut ids: Vec<EntityUri> = expected
                    .iter()
                    .filter(|e| now.get(&e.block.id) != Some(*e))
                    .map(|e| e.block.id.clone())
                    .chain(ids.iter().filter(|id| !known.contains(id)).cloned())
                    .collect();
                if pages_now != *pages {
                    ids.push(root.clone());
                }
                ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
                ids.dedup();
                ids
            }
        })
    }

    /// The parent or the neighbour of `place` that is not there.
    fn missing_in(&self, place: &Place) -> Result<Option<EntityUri>, Stop> {
        if !self.here(&place.parent)? {
            return Ok(Some(place.parent.clone()));
        }
        if let Some(after) = &place.after
            && self
                .k
                .nodes
                .get(after)
                .is_none_or(|node| node.parent != place.parent)
        {
            return Ok(Some(after.clone()));
        }
        Ok(None)
    }

    /// Fails when the parents of `parent` do not end at the root.
    fn root_above(&mut self, parent: &EntityUri) -> Result<(), Stop> {
        if !self.rooted.contains(parent) {
            self.k.chain(parent)?;
            self.rooted.insert(parent.clone());
        }
        Ok(())
    }

    /// A new sort key for a block put at `place`, between the two siblings
    /// there. All siblings get new keys when these two leave no room: they have
    /// one key, or a key that the generator did not mint. A sibling whose key
    /// cannot be read has no known side, so only new keys for all refuse it.
    fn slot(&mut self, block: &EntityUri, rank: u8, place: &Place) -> Result<String, Stop> {
        if planted_faults::fault!(
            "holon-file-sync-ports::sql-damaged-key-stops-a-create",
            false,
            true
        ) {
            self.k.by_key(&place.parent)?;
        }
        let list = self
            .k
            .kids
            .get(&place.parent)
            .ok_or_else(|| not_read(format!("all children of {}", place.parent)))?;
        let mut before = place
            .after
            .as_ref()
            .map(|a| (self.k.nodes[a].key.clone(), a.clone()));
        if let Some((_, after)) = &before
            && self.k.nodes[after].rank < rank
        {
            // The first line of its kind: by their keys the others of its kind
            // can stand before `after`.
            let others = || {
                list.iter()
                    .filter(|(_, id)| id != block && !self.k.no_key.contains(id))
            };
            if let Some(first) = others().position(|(_, id)| self.k.nodes[id].rank == rank) {
                before = others().take(first).last().cloned();
            }
        }
        let from = before.clone().map_or(Bound::Unbounded, Bound::Excluded);
        let next = list
            .range((from, Bound::Unbounded))
            .map(|(key, id)| (key.as_str(), id))
            .find(|(_, id)| *id != block && !self.k.no_key.contains(*id))
            .map(|(key, _)| key);
        let prev = before.as_ref().map(|(key, _)| key.as_str());
        let key_err = |e: anyhow::Error| Stop::Wrong(e.context("no order key"));
        let room = prev.is_none_or(is_minted_key)
            && next.is_none_or(is_minted_key)
            && (prev.is_none() || prev != next);
        if planted_faults::fault!(
            "holon-file-sync-ports::sql-each-place-keys-all-anew",
            room,
            false
        ) {
            // ALLOW(order_minting): SqlOnly, where this port owns the order of
            // the sibling set.
            return gen_key_between(prev, next).map_err(key_err);
        }
        let list = self.k.by_key(&place.parent)?;
        let siblings: Vec<(String, EntityUri)> =
            list.iter().filter(|(_, id)| id != block).cloned().collect();
        let at = before.map_or(0, |before| siblings.partition_point(|s| *s <= before));
        let mut keys = gen_n_keys(siblings.len() + 1).map_err(key_err)?;
        let own = keys.remove(at);
        let list = self
            .k
            .kids
            .get_mut(&place.parent)
            .expect("its children were just read");
        for (sibling, key) in siblings.into_iter().zip(keys) {
            if sibling.0 == key {
                continue;
            }
            let id = sibling.1.clone();
            // The sibling only makes room: it did not change.
            self.statements.push(fields::update(
                vec![("sort_key", text(&key))],
                &id,
                self.origin,
                None,
            ));
            list.remove(&sibling);
            list.insert((key.clone(), id.clone()));
            self.k.nodes.get_mut(&id).expect("a sibling has a node").key = key;
        }
        Ok(own)
    }

    /// Puts `id` with `key` into the child list of `parent`.
    fn put(&mut self, id: &EntityUri, parent: &EntityUri, key: String, rank: u8) {
        self.unlist(id);
        self.k
            .kids
            .get_mut(parent)
            .expect("checked by missing_in")
            .insert((key.clone(), id.clone()));
        let parent = parent.clone();
        if let Some(block) = self.k.blocks.get_mut(id) {
            block.parent_id = parent.clone();
        }
        self.k.nodes.insert(id.clone(), Node { parent, key, rank });
    }

    /// Takes `id` out of the child list that holds it.
    fn unlist(&mut self, id: &EntityUri) {
        if let Some(node) = self.k.nodes.get(id)
            && let Some(list) = self.k.kids.get_mut(&node.parent)
        {
            list.remove(&(node.key.clone(), id.clone()));
        }
    }

    /// Cuts the marks of each written text to its last content. At the end,
    /// because a change can write marks before the longer text they belong to.
    fn cut_marks(&mut self) -> Result<(), Stop> {
        if planted_faults::fault!(
            "holon-file-sync-ports::sql-cut-marks-come-back",
            false,
            true
        ) {
            return Ok(());
        }
        for (id, names_marks) in std::mem::take(&mut self.texts) {
            let Some(block) = self.k.blocks.get_mut(&id) else {
                continue;
            };
            let Some(mut marks) = block.marks.clone() else {
                continue;
            };
            let len = block.content.chars().count();
            let mut links = marks
                .iter()
                .filter(|m| matches!(m.mark, InlineMark::Link { .. }));
            if names_marks
                && let Some(link) = links.find(|m| m.start >= len)
                && planted_faults::fault!(
                    "holon-file-sync-ports::sql-link-behind-the-text-goes",
                    true,
                    false
                )
            {
                let why = format!("a link behind the end of the text: {link:?}");
                return Err(no_value(&id, "marks".to_string(), why));
            }
            holon_api::canonicalize_marks_against(&block.content, &mut marks, id.as_str());
            let marks = Some(marks);
            // A write of the marks has written the links too.
            let old_links = !names_marks
                && self.k.lost_a_link.contains(&id)
                && planted_faults::fault!(
                    "holon-file-sync-ports::sql-link-stays-without-its-mark",
                    true,
                    false
                );
            if block.marks != marks || old_links {
                block.marks = marks;
                let write = fields::write(block, &BlockWriteField::Marks, self.origin, None);
                self.statements
                    .extend(write.map_err(|e| no_value(&id, e.field, e.why))?);
            }
        }
        Ok(())
    }

    fn write(&mut self, write: &BlockWrite, changed: Option<i64>) -> Result<(), Stop> {
        match write {
            BlockWrite::Create { block, .. } => {
                let id = &block.block.id;
                if self.here(id)? {
                    return Err(stale_of(vec![id.clone()]));
                }
                if let Some(missing) = self.missing_in(&block.place)? {
                    return Err(stale_of(vec![missing]));
                }
                self.root_above(&block.place.parent)?;
                let mut new = block.block.clone();
                if planted_faults::fault!(
                    "holon-file-sync-ports::sql-id-twice-stops-a-create",
                    true,
                    false
                ) {
                    fields::as_sets(&mut new);
                }
                let rank = new.content_type.parse_order_rank();
                let key = self.slot(id, rank, &block.place)?;
                self.statements.extend(
                    fields::insert(&new, &key, self.origin)
                        .map_err(|e| no_value(id, e.field, e.why))?,
                );
                if is_page(&new) {
                    self.statements.extend(fields::resolve_waiting(&new));
                }
                self.k.gone.remove(id);
                self.k.kids.insert(id.clone(), Default::default());
                self.k.blocks.insert(id.clone(), new);
                self.put(id, &block.place.parent, key, rank);
                self.rooted.insert(id.clone());
                if planted_faults::fault!(
                    "holon-file-sync-ports::sql-marks-of-a-create-stay-as-given",
                    true,
                    false
                ) {
                    self.texts.insert(id.clone(), true);
                }
            }
            BlockWrite::SetField {
                block,
                field,
                value,
            } => {
                if !self.here(block)? {
                    return Err(stale_of(vec![block.clone()]));
                }
                let was = self.k.block(block)?.clone();
                let mut now = was.clone();
                fields::set(&mut now, field, value.as_ref())
                    .map_err(|e| no_value(block, field.as_str().to_string(), format!("{e:#}")))?;
                self.statements.extend(
                    fields::write(&now, field, self.origin, changed)
                        .map_err(|e| no_value(block, e.field, e.why))?,
                );
                if matches!(field, BlockWriteField::Content | BlockWriteField::Marks) {
                    *self.texts.entry(block.clone()).or_default() |=
                        *field == BlockWriteField::Marks;
                }
                if is_page(&now) && (now.content != was.content || !is_page(&was)) {
                    self.statements.extend(fields::resolve_waiting(&now));
                }
                let node = self.k.nodes.get_mut(block);
                node.expect("a block has a node").rank = now.content_type.parse_order_rank();
                self.k.blocks.insert(block.clone(), now);
            }
            BlockWrite::Move { block, place } => {
                if !self.here(block)? {
                    return Err(stale_of(vec![block.clone()]));
                }
                if let Some(missing) = self.missing_in(place)? {
                    return Err(stale_of(vec![missing]));
                }
                self.k.block(block)?;
                self.no_circle(block)?;
                let above = self.k.chain(&place.parent)?;
                if place.parent == *block || above.contains(&block) {
                    return Err(Stop::Answer(Box::new(Applied::Never(StoreRefusal::Cycle(
                        block.clone(),
                    )))));
                }
                let rank = self.k.nodes[block].rank;
                let key = self.slot(block, rank, place)?;
                self.statements.push(fields::update(
                    vec![
                        ("parent_id", text(place.parent.as_str())),
                        ("sort_key", text(&key)),
                    ],
                    block,
                    self.origin,
                    changed,
                ));
                self.put(block, &place.parent, key, rank);
            }
            BlockWrite::Delete(block) => {
                if !self.here(block)? {
                    return Err(stale_of(vec![block.clone()]));
                }
                let (_, pages) = self.parts(block)?;
                if let Some(page) = pages.first()
                    && !planted_faults::fault!(
                        "holon-file-sync-ports::sql-delete-takes-the-page",
                        false,
                        true
                    )
                {
                    return Err(Stop::Answer(Box::new(Applied::Never(
                        StoreRefusal::PageBelow {
                            deleted: block.clone(),
                            page: page.clone(),
                        },
                    ))));
                }
                let ids = self.subtree(block)?;
                self.unlist(block);
                for id in ids {
                    self.statements.push((
                        // ALLOW(sole_block_writer): the store port of SqlOnly,
                        // where SQL is the authority.
                        "DELETE FROM block_raw WHERE id = ?1".to_string(),
                        vec![text(id.as_str())],
                    ));
                    self.statements.extend(fields::unlink(&id));
                    self.k.nodes.remove(&id);
                    self.k.blocks.remove(&id);
                    self.k.kids.remove(&id);
                    self.k.gone.insert(id);
                }
            }
        }
        Ok(())
    }
}
