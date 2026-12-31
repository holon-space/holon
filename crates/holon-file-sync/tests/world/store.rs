//! The simulated store: the global document and, in some cases, the one of a
//! shared page; a state in memory and one on the disk, older saved states, and
//! a new peer at each start.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_api::BlockWriteField;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::block::Block;
use holon_file_sync::Event;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::EndNotKnown;
use holon_file_sync::store_port::Expect;
use holon_file_sync::store_port::LineNow;
use holon_file_sync::store_port::PageBelow;
use holon_file_sync::store_port::PageView;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoreChange;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StoreRefusal;
use holon_file_sync::store_port::StoreVersion;
use holon_file_sync::store_port::StoreView;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::store_port::Wants;
use holon_file_sync::types::ChangeNo;
use holon_file_sync::types::PageId;
use holon_file_sync::types::Reason;

use super::calls::Call;
use super::calls::Reply;
use super::disk::Fault;
use super::format::STATE;
use super::format::root;
use super::oracle::typed_words;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct StoreState {
    pub blocks: BTreeMap<EntityUri, Block>,
    /// Each parent, the page root included, with its children in order.
    pub children: BTreeMap<EntityUri, Vec<EntityUri>>,
    /// Each deleted line as it was.
    pub deleted: BTreeMap<EntityUri, StoredBlock>,
    /// The first line of each deletion that nobody took back, with all that
    /// went with it, in document order.
    pub deletions: BTreeMap<EntityUri, Vec<StoredBlock>>,
    /// Peer -> number of its last change.
    pub version: BTreeMap<u64, u64>,
    /// The pages and lines in a part of the store that is not loaded.
    pub not_loaded: BTreeSet<EntityUri>,
    /// The page with a document of its own.
    pub share: Option<PageId>,
    /// On the disk only: the lines that a second document has too, with that
    /// document. `blocks` has the copy that was saved last.
    pub in_two: BTreeMap<EntityUri, StoreDoc>,
}

/// Added to a peer in [`StoreState::version`]: its changes of the shared page.
pub const OF_THE_SHARE: u64 = 1 << 32;
/// The peer of a second device.
const DEVICE: u64 = 1 << 31;

pub fn share_doc() -> StoreDoc {
    StoreDoc::Share("s1".into())
}

fn is_of_the_share(part: &str) -> bool {
    let (peer, _) = part
        .split_once('=')
        .expect("a version that the world wrote");
    peer.parse::<u64>().expect("a peer") >= OF_THE_SHARE
}

fn parts(version: &StoreVersion) -> impl Iterator<Item = &str> {
    version.0.split(',').filter(|part| !part.is_empty())
}

fn names_the_share(version: &StoreVersion) -> bool {
    parts(version).any(is_of_the_share)
}

fn without_the_share(version: &StoreVersion) -> StoreVersion {
    StoreVersion(
        parts(version)
            .filter(|part| !is_of_the_share(part))
            .collect::<Vec<_>>()
            .join(","),
    )
}

/// The value of the field `tags` of a page without another tag.
pub fn page_tag() -> Value {
    Value::Array(vec![Value::String(holon_api::block::PAGE_TAG.into())])
}

pub fn read_field(block: &Block, field: &BlockWriteField) -> Option<Value> {
    match field {
        BlockWriteField::Content => Some(Value::String(block.content.clone())),
        BlockWriteField::Property(key) => block.properties.get(key.as_str()).cloned(),
        BlockWriteField::ContentType => Some(Value::String(block.content_type.to_string())),
        // The outline cannot make one, and no person of the world does.
        BlockWriteField::Marks => block
            .marks
            .as_deref()
            .map(|m| Value::String(holon_api::marks_to_json(m))),
        BlockWriteField::TaskState => block.properties.get(STATE).cloned(),
        BlockWriteField::Tags => {
            let tags = block.tags.iter().cloned().map(Value::String);
            Some(Value::Array(tags.collect()))
        }
        BlockWriteField::SourceLanguage | BlockWriteField::SourceName => {
            let row = block.to_storage_row().into_iter();
            let mut row = row.filter(|(_, value)| !matches!(value, Value::Null));
            row.find(|(key, _)| key.as_ref() == field.as_str())
                .map(|(_, value)| value)
        }
        other => panic!("the world store holds no field {other:?}"),
    }
}

use super::format::is_org;
use super::org::set_org_field;

fn set_field(block: &mut Block, field: &BlockWriteField, value: Option<Value>) {
    if is_org() && set_org_field(block, field, value.as_ref()) {
        return;
    }
    match (field, value) {
        (BlockWriteField::Content, Some(Value::String(text))) => block.content = text,
        (BlockWriteField::Tags, None) => block.tags = holon_api::Tags::default(),
        (BlockWriteField::Tags, Some(Value::Array(tags))) => {
            let tags = tags
                .iter()
                .map(|t| t.as_string().expect("a tag").to_string());
            block.tags = holon_api::Tags::from_tag_iter(tags);
        }
        (BlockWriteField::Marks, None) => block.marks = None,
        (BlockWriteField::Marks, Some(Value::String(json) | Value::Json(json))) => {
            block.marks = Some(holon_api::marks_from_json(&json).expect("marks as JSON"));
        }
        (BlockWriteField::Collapsed, Some(Value::Boolean(folded))) => block.collapsed = folded,
        (BlockWriteField::TaskState, None) => _ = block.properties.remove(STATE),
        (BlockWriteField::TaskState, Some(value)) => {
            _ = block.properties.insert(STATE.into(), value)
        }
        (BlockWriteField::Property(key), Some(value)) => {
            block.properties.insert(key.as_str().to_string(), value);
        }
        (BlockWriteField::Property(key), None) => {
            block.properties.remove(key.as_str());
        }
        (field, value) => panic!("the world store cannot set {field:?} to {value:?}"),
    }
}

impl StoreState {
    pub fn doc_of(&self, id: &EntityUri) -> StoreDoc {
        let mut at = id;
        loop {
            if self.share.as_ref() == Some(at) {
                return share_doc();
            }
            let gone = || self.deleted.get(at).map(|gone| &gone.block);
            match self.blocks.get(at).or_else(gone) {
                Some(block) => at = &block.parent_id,
                None => return StoreDoc::Global,
            }
        }
    }

    /// This state after a save of `doc` alone.
    fn with_saved(&self, doc: &StoreDoc, mem: &StoreState) -> StoreState {
        if mem.share.is_none() {
            return mem.clone();
        }
        fn part<V: Clone>(
            [saved, mem]: [&BTreeMap<EntityUri, V>; 2],
            [was, is]: [&dyn Fn(&EntityUri) -> bool; 2],
        ) -> BTreeMap<EntityUri, V> {
            let kept = saved.iter().filter(|(id, _)| !was(id));
            let new = mem.iter().filter(|(id, _)| is(id));
            kept.chain(new)
                .map(|(id, v)| (id.clone(), v.clone()))
                .collect()
        }
        let of: [&dyn Fn(&EntityUri) -> bool; 2] =
            [&|id| self.doc_of(id) == *doc, &|id| mem.doc_of(id) == *doc];
        let of_doc = |peer: &u64| (*peer >= OF_THE_SHARE) == (*doc == share_doc());
        let carried = (self.blocks.keys())
            .filter(|id| mem.is_live(id) && mem.doc_of(id) == *doc)
            .map(|id| (id.clone(), self.doc_of(id)));
        let in_two = (self.in_two.clone().into_iter())
            .chain(carried)
            .filter(|(_, other)| other != doc)
            .collect();
        let kept = self.version.iter().filter(|(peer, _)| !of_doc(peer));
        let new = mem.version.iter().filter(|(peer, _)| of_doc(peer));
        StoreState {
            blocks: part([&self.blocks, &mem.blocks], of),
            children: part([&self.children, &mem.children], of),
            deleted: part([&self.deleted, &mem.deleted], of),
            deletions: part([&self.deletions, &mem.deletions], of),
            version: kept.chain(new).map(|(peer, no)| (*peer, *no)).collect(),
            not_loaded: mem.not_loaded.clone(),
            share: mem.share.clone(),
            in_two,
        }
    }

    /// The document that a write goes to, or the refusal of one that needs two.
    #[expect(
        clippy::result_large_err,
        reason = "the refusal is the answer of the port"
    )]
    fn doc_of_write(&self, write: &BlockWrite) -> Result<StoreDoc, Applied> {
        let (block, parent) = match write {
            BlockWrite::Create { block, .. } => (None, Some(&block.place.parent)),
            BlockWrite::SetField { block, .. } | BlockWrite::Delete(block) => (Some(block), None),
            BlockWrite::Move { block, place } => (Some(block), Some(&place.parent)),
        };
        let docs: Vec<_> = [parent, block]
            .into_iter()
            .flatten()
            .map(|id| self.doc_of(id))
            .collect();
        match &docs[..] {
            [there, own] if there != own => {
                let block = block.expect("a move has a block").clone();
                Err(Applied::Never(StoreRefusal::AcrossDocuments { block }))
            }
            _ => Ok(docs[0].clone()),
        }
    }

    pub fn is_live(&self, id: &EntityUri) -> bool {
        self.blocks.contains_key(id)
    }

    pub fn place_of(&self, id: &EntityUri) -> Place {
        let parent = self.blocks[id].parent_id.clone();
        let siblings = &self.children[&parent];
        let at = siblings.iter().position(|s| s == id).unwrap();
        Place {
            after: at.checked_sub(1).map(|k| siblings[k].clone()),
            parent,
        }
    }

    /// The block and everything below it, in document order. A page below it
    /// is no part of it.
    pub fn subtree(&self, id: &EntityUri) -> Vec<StoredBlock> {
        self.parts(id).0
    }

    /// The subtree, and the pages directly below one of its blocks.
    fn parts(&self, id: &EntityUri) -> (Vec<StoredBlock>, Vec<PageBelow>) {
        let mut blocks = vec![StoredBlock {
            block: self.blocks[id].clone(),
            place: self.place_of(id),
        }];
        let mut pages = Vec::new();
        for child in self.children.get(id).into_iter().flatten() {
            if self.blocks[child].is_page() {
                pages.push(PageBelow {
                    page: child.clone(),
                    place: self.place_of(child),
                });
            } else {
                let (more, below) = self.parts(child);
                blocks.extend(more);
                pages.extend(below);
            }
        }
        (blocks, pages)
    }

    /// The blocks above, from the top.
    pub fn above(&self, id: &EntityUri) -> Vec<Block> {
        let mut above = Vec::new();
        let mut at = &self.blocks[id];
        while let Some(up) = self.blocks.get(&at.parent_id) {
            above.insert(0, up.clone());
            at = up;
        }
        above
    }

    /// The nearest page at or above the block; `None` below no page.
    pub fn page_of(&self, id: &EntityUri) -> Option<PageId> {
        let mut at = id.clone();
        loop {
            let block = self.blocks.get(&at)?;
            if block.is_page() {
                return Some(at);
            }
            at = block.parent_id.clone();
        }
    }

    /// Each page, first those below no line.
    pub fn pages(&self) -> Vec<PageId> {
        let mut pages = self.children.get(&root()).cloned().unwrap_or_default();
        let mut at = 0;
        while let Some(page) = pages.get(at) {
            let below = self.parts(page).1;
            pages.extend(below.into_iter().map(|b| b.page));
            at += 1;
        }
        pages.retain(|page| self.blocks[page].is_page());
        pages
    }

    /// Behind all pages that are below no line.
    pub fn last_place(&self) -> Place {
        Place {
            parent: root(),
            after: self.children.get(&root()).and_then(|p| p.last().cloned()),
        }
    }

    pub fn version_text(&self) -> StoreVersion {
        StoreVersion(
            self.version
                .iter()
                .map(|(p, c)| format!("{p}={c}"))
                .collect::<Vec<_>>()
                .join(","),
        )
    }

    pub fn contains(&self, known: &StoreVersion) -> bool {
        known
            .0
            .split(',')
            .filter(|part| !part.is_empty())
            .all(|part| {
                let (peer, count) = part
                    .split_once('=')
                    .expect("a version that the world wrote");
                let (peer, count): (u64, u64) = (peer.parse().unwrap(), count.parse().unwrap());
                self.version.get(&peer).is_some_and(|c| *c >= count)
            })
    }

    pub fn view(&self, wants: &Wants, last: ChangeNo) -> StoreView {
        let pages = wants
            .pages
            .iter()
            .map(|page| match self.blocks.get(page) {
                _ if self.not_loaded.contains(page) => PageView::NotLoaded,
                Some(block) if block.is_page() || self.page_of(page).is_none() => {
                    let (blocks, below) = self.parts(page);
                    PageView::Loaded {
                        doc: self.doc_of(page),
                        mount: (self.share.as_ref() == Some(page)).then(|| self.place_of(page)),
                        above: self.above(page),
                        blocks,
                        below,
                    }
                }
                _ => PageView::Absent,
            })
            .collect();
        let contains = wants
            .known
            .as_ref()
            .is_some_and(|known| self.contains(known));
        let lines = wants
            .lines
            .iter()
            .map(|wanted| {
                let line = &wanted.line;
                let now = if self.not_loaded.contains(line) {
                    LineNow::NotLoaded
                } else if self.is_live(line) {
                    let stored = Box::new(StoredBlock {
                        block: self.blocks[line].clone(),
                        place: self.place_of(line),
                    });
                    match self.page_of(line) {
                        Some(page) if wants.pages.contains(&page) => LineNow::Here(stored),
                        Some(page) => LineNow::Elsewhere {
                            page,
                            block: stored,
                        },
                        None => LineNow::NotReachable(stored),
                    }
                } else if contains && wanted.in_base {
                    LineNow::Deleted
                } else {
                    LineNow::NotHeld
                };
                (line.clone(), now)
            })
            .collect();
        StoreView {
            pages,
            lines,
            version: self.version_text(),
            holds: vec![(StoreDoc::Global, last)],
            has_shares: self.share.is_some(),
            older_than_known: wants
                .known
                .as_ref()
                .is_some_and(|known| !self.contains(known)),
        }
    }

    fn stale_expect(&self, doc: &StoreDoc, expect: &Expect) -> Option<EntityUri> {
        let (id, holds) = match expect {
            Expect::Field {
                block,
                field,
                value,
            } => (
                block,
                self.blocks
                    .get(block)
                    .is_some_and(|b| read_field(b, field) == *value),
            ),
            Expect::Place { block, place } => {
                (block, self.is_live(block) && self.place_of(block) == *place)
            }
            Expect::Absent(block) => (block, !self.is_live(block)),
            Expect::Subtree { blocks, pages } => {
                let top = &blocks
                    .first()
                    .expect("an empty subtree is expected")
                    .block
                    .id;
                let now = self.is_live(top).then(|| self.parts(top));
                (top, now.is_some_and(|(b, p)| b == *blocks && p == *pages))
            }
        };
        let elsewhere = self.is_live(id) && self.doc_of(id) != *doc;
        let holds = if elsewhere {
            matches!(expect, Expect::Absent(_))
        } else {
            holds
        };
        (!holds).then(|| id.clone())
    }

    /// Both stores of Holon give the children in the order that a file can
    /// show.
    fn blocks_before_headlines(&mut self, parent: &EntityUri) {
        let blocks = &self.blocks;
        let siblings = self.children.get_mut(parent).expect("it has a child");
        siblings.sort_by_key(|id| blocks[id].content_type.parse_order_rank());
    }

    fn insert_child(&mut self, id: &EntityUri, place: &Place) -> Result<(), EntityUri> {
        if place.parent != root() && !self.is_live(&place.parent) {
            return Err(place.parent.clone());
        }
        let siblings = self.children.entry(place.parent.clone()).or_default();
        let at = match &place.after {
            None => 0,
            Some(after) => {
                siblings
                    .iter()
                    .position(|s| s == after)
                    .ok_or_else(|| after.clone())?
                    + 1
            }
        };
        siblings.insert(at, id.clone());
        Ok(())
    }

    fn unlink(&mut self, id: &EntityUri) {
        let parent = self.blocks[id].parent_id.clone();
        self.children.get_mut(&parent).unwrap().retain(|s| s != id);
    }

    fn write(&mut self, write: &BlockWrite) -> Result<(), Box<Applied>> {
        let stale = |id: &EntityUri| Box::new(Applied::Stale(vec![id.clone()]));
        match write {
            BlockWrite::Create { block, .. } => {
                let id = &block.block.id;
                assert_eq!(
                    block.block.parent_id, block.place.parent,
                    "a create whose block names another parent"
                );
                if self.is_live(id) {
                    return Err(stale(id));
                }
                self.insert_child(id, &block.place)
                    .map_err(|missing| stale(&missing))?;
                self.deleted.remove(id);
                self.deletions.remove(id);
                self.blocks.insert(id.clone(), block.block.clone());
                self.blocks_before_headlines(&block.place.parent);
            }
            BlockWrite::SetField {
                block,
                field,
                value,
            } => {
                let target = self.blocks.get_mut(block).ok_or_else(|| stale(block))?;
                set_field(target, field, value.clone());
            }
            BlockWrite::Move { block, place } => {
                if !self.is_live(block) {
                    return Err(stale(block));
                }
                let parent = &place.parent;
                let inside = || self.above(parent).iter().any(|b| b.id == *block);
                if parent == block || self.is_live(parent) && inside() {
                    return Err(Box::new(Applied::Never(StoreRefusal::Cycle(block.clone()))));
                }
                if place.after.as_ref() == Some(block) {
                    return Err(stale(block));
                }
                self.unlink(block);
                self.insert_child(block, place)
                    .map_err(|missing| stale(&missing))?;
                self.blocks.get_mut(block).unwrap().parent_id = place.parent.clone();
                self.blocks_before_headlines(&place.parent);
            }
            BlockWrite::Delete(block) => {
                if !self.is_live(block) {
                    return Err(stale(block));
                }
                let (gone, pages) = self.parts(block);
                if let Some(below) = pages.first() {
                    let refusal = StoreRefusal::PageBelow {
                        deleted: block.clone(),
                        page: below.page.clone(),
                    };
                    return Err(Box::new(Applied::Never(refusal)));
                }
                self.unlink(block);
                self.deletions.insert(block.clone(), gone.clone());
                for line in gone {
                    self.blocks.remove(&line.block.id);
                    self.children.remove(&line.block.id);
                    self.deleted.insert(line.block.id.clone(), line);
                }
            }
        }
        Ok(())
    }
}

/// What the store tells after a change.
#[derive(Debug, Clone, PartialEq)]
pub struct Told {
    pub doc: StoreDoc,
    pub from_device: bool,
    pub no: ChangeNo,
    pub pages: Vec<PageId>,
}

/// Nobody can read a value of this line.
#[derive(Debug, Clone)]
pub struct Damage {
    pub block: EntityUri,
    /// The lines of the page read as deleted in the meantime.
    pub lines_gone: bool,
}

pub const DAMAGE: &str = "the bytes of a value are cut";

#[derive(Debug, Clone, Default)]
pub struct SimStore {
    pub damage: Option<Damage>,
    pub mem: StoreState,
    pub saved: StoreState,
    /// Each state that was on the disk before, oldest first.
    pub older: Vec<StoreState>,
    pub peer: u64,
    pub change_no: u64,
    pub saved_no: u64,
    /// The number of the last change of the shared page.
    pub share_no: u64,
    /// The next change of a person comes from a second device.
    pub device: bool,
    /// The changes of the second device, also those that a stop lost.
    pub device_no: u64,
    /// Two devices made this page, and both are in the store.
    pub twice: Option<PageId>,
    /// A page that was shared after the last sync is not loaded: as in the Loro
    /// port, it can hold each line that is not found.
    pub new_share_away: bool,
    /// The changes since the last report, for the feed of the world.
    pub told: Vec<Told>,
    /// The words that the last change of the core took out of each line, and of
    /// the lines of each page.
    pub took: BTreeMap<EntityUri, BTreeSet<String>>,
    /// The text that this device had in the pages of the share as it left.
    pub left_with_the_share: String,
    /// The share left in this run.
    pub has_left: bool,
    /// So many tries to leave the share fail before one ends well.
    pub exits_that_fail: usize,
    /// Each try to leave the share gets a refusal.
    pub top_is_refused: bool,
    /// The changes that were refused because a page is shared.
    pub refused_for_the_share: usize,
    /// No try to leave the share ends.
    pub exit_hangs: bool,
}

impl SimStore {
    /// The end of the process: only what was saved stays, and the next start
    /// has a new peer.
    pub fn restart(&mut self, peer: u64) {
        self.mem = self.saved.clone();
        self.peer = peer;
        self.change_no = 0;
        self.saved_no = 0;
        self.share_no = 0;
        self.has_left = false;
    }

    /// From here on this page has a document of its own.
    pub fn shares(&mut self, page: &PageId) {
        for state in [&mut self.mem, &mut self.saved] {
            state.share = Some(page.clone());
            state.version.insert(OF_THE_SHARE, 1);
        }
    }

    /// At a stop now, one of the two documents loses a change and the other one
    /// does not.
    pub fn one_document_is_saved(&self) -> bool {
        let lost = [StoreDoc::Global, share_doc()]
            .map(|doc| self.saved.with_saved(&doc, &self.mem) != self.saved);
        self.mem.share.is_some() && lost[0] != lost[1]
    }

    /// The store on the disk goes back to an older saved state.
    pub fn go_back(&mut self, steps_back: usize) {
        let at = self.older.len().saturating_sub(steps_back);
        if at < self.older.len() {
            self.saved = self.older[at].clone();
            self.older.truncate(at);
        }
    }

    fn view(&self, wants: &Wants) -> StoreView {
        let mut view = self.mem.view(wants, ChangeNo(self.change_no));
        // As the port: only the documents of the pages that the view found, or
        // those of the record when its page is gone.
        let of_a_page =
            |page: &PageView| matches!(page, PageView::Loaded { doc, .. } if *doc == share_doc());
        let of_the_known = || {
            matches!(view.pages.first(), Some(PageView::Absent))
                && !view.older_than_known
                && (wants.known.iter()).any(names_the_share)
        };
        if view.pages.iter().any(of_a_page) || of_the_known() {
            view.holds.push((share_doc(), ChangeNo(self.share_no)));
        } else {
            view.version = without_the_share(&view.version);
        }
        if self.new_share_away && wants.known.is_some() && !view.older_than_known {
            for now in view.lines.values_mut() {
                if matches!(now, LineNow::NotHeld | LineNow::Deleted) {
                    *now = LineNow::NotLoaded;
                }
            }
        }
        for (page, seen) in wants.pages.iter().zip(&mut view.pages) {
            if self.twice.as_ref() == Some(page) {
                *seen = PageView::OrderNotKnown;
            }
        }
        if let Some(damage) = &self.damage
            && let Some(page) = self.damaged_page()
        {
            for (_, seen) in wants
                .pages
                .iter()
                .zip(&mut view.pages)
                .filter(|(want, _)| **want == page)
            {
                *seen = PageView::Damaged {
                    block: damage.block.clone(),
                    why: DAMAGE.into(),
                };
            }
            for (_, now) in view.lines.iter_mut().filter(|(line, _)| {
                damage.lines_gone && self.mem.page_of(line).as_ref() == Some(&page)
            }) {
                *now = LineNow::Deleted;
            }
        }
        view
    }

    pub fn damaged_page(&self) -> Option<PageId> {
        self.damage
            .as_ref()
            .and_then(|damage| self.mem.page_of(&damage.block))
    }

    /// A change of another device damages a line of the page, or repairs it.
    pub fn set_damage(&mut self, page: PageId, damage: Option<Damage>) {
        self.damage = damage;
        *self.mem.version.entry(self.peer).or_default() += 1;
        self.change_no += 1;
        self.told.push(Told {
            doc: StoreDoc::Global,
            from_device: false,
            no: ChangeNo(self.change_no),
            pages: vec![page],
        });
    }

    /// The store on the disk has each change of this run that `version` names.
    pub fn saved_has(&self, version: &StoreVersion) -> bool {
        [self.peer, OF_THE_SHARE + self.peer].iter().all(|peer| {
            let own = format!("{peer}=");
            let part = version.0.split(',').find(|part| part.starts_with(&own));
            part.is_none_or(|part| self.saved.contains(&StoreVersion(part.to_string())))
        })
    }

    /// One commit of these writes, with all checks before the first write.
    pub fn change(&mut self, expects: &[(StoreDoc, Expect)], writes: &[BlockWrite]) -> Applied {
        let stale: Vec<EntityUri> = expects
            .iter()
            .filter_map(|(doc, e)| self.mem.stale_expect(doc, e))
            .collect();
        if !stale.is_empty() {
            return Applied::Stale(stale);
        }
        let mut next = self.mem.clone();
        let mut docs = BTreeSet::new();
        for write in writes {
            match next.doc_of_write(write) {
                Ok(doc) => _ = docs.insert(doc),
                Err(refused) => return refused,
            }
            if let Err(end) = next.write(write) {
                return *end;
            }
        }
        let last = ChangeNo(self.change_no);
        let touched: Vec<PageId> = self
            .mem
            .pages()
            .into_iter()
            .chain(next.pages())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|page| {
                let one = Wants {
                    pages: vec![page.clone()],
                    ..Wants::default()
                };
                self.mem.view(&one, last).pages != next.view(&one, last).pages
            })
            .collect();
        if docs.is_empty() {
            docs.insert(StoreDoc::Global);
        }
        let from_device = std::mem::take(&mut self.device);
        let mut landed = last;
        for doc in &docs {
            let (part, no) = match doc {
                StoreDoc::Global => (0, &mut self.change_no),
                _ => (OF_THE_SHARE, &mut self.share_no),
            };
            *no += 1;
            landed = ChangeNo(*no);
            if from_device {
                self.device_no += 1;
                next.version.insert(part + DEVICE, self.device_no);
            } else {
                *next.version.entry(part + self.peer).or_default() += 1;
            }
            let pages = touched
                .iter()
                .filter(|page| docs.len() == 1 || next.doc_of(page) == *doc);
            self.told.push(Told {
                doc: doc.clone(),
                from_device,
                no: landed,
                pages: pages.cloned().collect(),
            });
        }
        self.mem = next;
        Applied::Done(landed)
    }

    /// The change takes the top page of the share away from this device.
    pub fn exits(&self, change: &StoreChange) -> bool {
        let top = self.mem.share.as_ref().filter(|top| self.mem.is_live(top));
        top.is_some_and(|top| change.writes.contains(&BlockWrite::Delete(top.clone())))
    }

    /// As the app: only a loaded document says how far it is, and the pages of
    /// another one come with the global document.
    pub fn heard(&self, told: &Told) -> Event {
        let (doc, no) = match told.doc == share_doc() && self.has_left {
            true => (StoreDoc::Global, ChangeNo(self.change_no)),
            false => (told.doc.clone(), told.no),
        };
        Event::StoreChanged {
            doc,
            no,
            pages: told.pages.clone(),
            from_device: told.from_device,
        }
    }

    fn exit_fails(&mut self, change: &StoreChange) -> bool {
        let fails = self.exits(change) && self.exits_that_fail > 0;
        self.exits_that_fail -= usize::from(fails);
        fails
    }

    /// As the Loro port: the top page of a share leaves this device with all
    /// pages below it, and no other page of the share goes.
    fn of_the_share(&mut self, change: &StoreChange) -> Option<Applied> {
        let top = self.mem.share.clone()?;
        let mut pages = self.mem.pages();
        pages.retain(|page| self.mem.doc_of(page) == share_doc());
        let delete = |page: &PageId| BlockWrite::Delete(page.clone());
        if self.exits(change) && self.top_is_refused {
            return Some(Applied::Never(StoreRefusal::NoSuchDocument(
                change.doc.clone(),
            )));
        }
        if self.exits(change) {
            let mut writes: Vec<_> = pages.iter().rev().map(delete).collect();
            let folders = change.writes.iter().filter(|write| {
                matches!(write, BlockWrite::Delete(id) if self.mem.doc_of(id) != share_doc())
            });
            writes.extend(folders.cloned());
            let texts = |page: &PageId| -> String {
                let lines = self.mem.subtree(page).into_iter();
                lines.map(|line| line.block.content + "\n").collect()
            };
            let left = pages.iter().map(texts).collect();
            let applied = self.change(&change.expects, &writes);
            if !matches!(applied, Applied::Done(_)) {
                return Some(applied);
            }
            self.left_with_the_share = left;
            self.has_left = true;
            // The Loro port ends the share and saves the store before it
            // answers.
            self.mem.share = None;
            self.save(&StoreDoc::Global);
            return Some(Applied::Done(ChangeNo(0)));
        }
        let page = pages
            .into_iter()
            .find(|page| change.writes.contains(&delete(page)))?;
        self.refused_for_the_share += 1;
        Some(Applied::Never(StoreRefusal::SharedPage { page, top }))
    }

    fn apply(&mut self, change: &StoreChange) -> Applied {
        if let Some((doc, _)) = std::iter::once((&change.doc, ()))
            .chain(change.expects.iter().map(|(d, _)| (d, ())))
            .find(|(d, _)| {
                **d != StoreDoc::Global && (**d != share_doc() || self.mem.share.is_none())
            })
        {
            return Applied::Never(StoreRefusal::NoSuchDocument(doc.clone()));
        }
        let before = self.mem.clone();
        if let Some(applied) = self.of_the_share(change) {
            self.count_took(&before, &change.writes);
            return applied;
        }
        let mut lines = change.writes.iter().map(|write| match write {
            BlockWrite::Create { block, .. } => &block.place.parent,
            BlockWrite::SetField { block, .. } | BlockWrite::Delete(block) => block,
            BlockWrite::Move { block, .. } => block,
        });
        let other = |id: &&EntityUri| self.mem.is_live(id) && self.mem.doc_of(id) != change.doc;
        if let Some(block) = lines.find(other) {
            let block = block.clone();
            return Applied::Never(StoreRefusal::AcrossDocuments { block });
        }
        // The Loro port looks only in the document of the change: the id would
        // stand two times.
        for write in &change.writes {
            if let BlockWrite::Create { block, .. } = write {
                let id = &block.block.id;
                assert!(!other(&id), "a create of {id}, which another document has");
            }
        }
        let device = std::mem::take(&mut self.device);
        let applied = self.change(&change.expects, &change.writes);
        self.device = device;
        self.count_took(&before, &change.writes);
        applied
    }

    fn count_took(&mut self, before: &StoreState, writes: &[BlockWrite]) {
        let words = |of: &StoreState, id: &EntityUri| -> BTreeSet<String> {
            let line = of.blocks.get(id);
            line.map_or(BTreeSet::new(), |b| {
                typed_words(&b.content).into_iter().collect()
            })
        };
        let mut took: BTreeMap<EntityUri, BTreeSet<String>> = BTreeMap::new();
        for write in writes {
            let (BlockWrite::SetField { block: id, .. }
            | BlockWrite::Delete(id)
            | BlockWrite::Move { block: id, .. }) = write
            else {
                continue;
            };
            let went = &words(before, id) - &words(&self.mem, id);
            let page = before.page_of(id);
            for of in std::iter::once(id.clone()).chain(page) {
                took.entry(of).or_default().extend(went.iter().cloned());
            }
        }
        self.took.extend(took);
    }

    pub fn has_word(&self, word: &str) -> bool {
        (self.mem.blocks.values()).any(|b| typed_words(&b.content).iter().any(|w| w == word))
    }

    /// The change was decided on the view of this moment, so each value that it
    /// expects is there. Else each next try ends the same way.
    fn decided(&mut self, change: &StoreChange) -> Result<Applied, String> {
        let wrong: Vec<_> = (change.expects.iter())
            .filter_map(|(doc, e)| Some((e, self.mem.stale_expect(doc, e)?)))
            .map(|(e, id)| {
                let place = self.mem.is_live(&id).then(|| self.mem.place_of(&id));
                format!(
                    "{e:?}, and the store has {:?} at {place:?}",
                    self.mem.blocks.get(&id)
                )
            })
            .collect();
        let applied = self.apply(change);
        let may_be_stale = planted_faults::fault!(
            "holon-file-sync::judge-a-change-that-was-decided-under-the-lock-may-be-stale",
            false,
            true
        );
        if matches!(applied, Applied::Stale(_)) && !may_be_stale {
            return Err(format!(
                "a take-in ends stale without news: {applied:?}, expects {wrong:?}"
            ));
        }
        Ok(applied)
    }

    fn save(&mut self, doc: &StoreDoc) -> ChangeNo {
        let next = self.saved.with_saved(doc, &self.mem);
        assert!(
            next.in_two.is_empty(),
            "the disk has one id in two documents: {:?}",
            next.in_two
        );
        if self.saved != next {
            self.older.push(std::mem::replace(&mut self.saved, next));
        }
        if *doc != StoreDoc::Global {
            return ChangeNo(self.share_no);
        }
        self.saved_no = self.change_no;
        ChangeNo(self.saved_no)
    }

    /// Ends one store call of the core.
    pub fn answer(&mut self, call: Call, fault: Fault) -> Reply {
        // The store refuses the change for a reason that the world does not
        // know.
        let never =
            |change: &StoreChange| Applied::Never(StoreRefusal::NoSuchDocument(change.doc.clone()));
        let unknown = || EndNotKnown("the store did not answer".into());
        match call {
            Call::View(wants) => Reply::View(match fault {
                Fault::None => Ok(self.view(&wants)),
                _ => Err(unknown()),
            }),
            Call::Apply(change) => Reply::Apply(match fault {
                Fault::None if self.exit_fails(&change) => Err(unknown()),
                Fault::None => Ok(self.apply(&change)),
                Fault::After => {
                    let _ = self.apply(&change);
                    Err(unknown())
                }
                Fault::Never => Ok(never(&change)),
                Fault::Before | Fault::Hang | Fault::Late => Err(unknown()),
            }),
            Call::ApplyDecided(wants, decide) => Reply::ApplyDecided(match fault {
                Fault::Before | Fault::Hang | Fault::Late => Err(unknown()),
                Fault::Never => Ok(decide(&self.view(&wants)).map(|change| never(&change))),
                Fault::None | Fault::After => {
                    let change = decide(&self.view(&wants));
                    if change
                        .as_ref()
                        .is_some_and(|change| self.exit_fails(change))
                    {
                        return Reply::ApplyDecided(Err(unknown()));
                    }
                    let applied = change.map(|change| {
                        let applied = self.decided(&change);
                        applied.unwrap_or_else(|stale| panic!("{stale}"))
                    });
                    if fault == Fault::After {
                        Err(unknown())
                    } else {
                        Ok(applied)
                    }
                }
            }),
            Call::Save(doc) => Reply::Save(match (fault, doc) {
                (_, doc) if doc == share_doc() && self.has_left => Ok(ChangeNo(self.share_no)),
                (_, doc) if doc != StoreDoc::Global && self.mem.share.is_none() => {
                    panic!("the world has only the global document, and the core saved {doc:?}")
                }
                (Fault::None, doc) => Ok(self.save(&doc)),
                (Fault::After, doc) => {
                    self.save(&doc);
                    Err(Reason("the save did not answer".into()))
                }
                (_, _) => Err(Reason("the disk of the store is full".into())),
            }),
            _ => panic!("not a call of the store port"),
        }
    }
}

#[test]
fn only_a_change_that_was_decided_before_can_be_stale() {
    let mut store = super::last_save::store_of_lines("a", &["w1", "w2"]);
    let line = store
        .mem
        .blocks
        .values()
        .find(|b| b.content == "w2")
        .expect("the second line")
        .id
        .clone();
    let real = store.mem.place_of(&line);
    let wrong = Place {
        after: None,
        ..real.clone()
    };
    assert_ne!(real, wrong);
    let change = |place: &Place| StoreChange {
        doc: StoreDoc::Global,
        expects: vec![(
            StoreDoc::Global,
            Expect::Place {
                block: line.clone(),
                place: place.clone(),
            },
        )],
        writes: Vec::new(),
    };
    assert_eq!(
        store.apply(&change(&wrong)),
        Applied::Stale(vec![line.clone()])
    );
    let told = store
        .decided(&change(&wrong))
        .expect_err("nothing changed since the view");
    assert!(
        told.contains("Place {") && told.contains(&format!("{line:?}")),
        "{told}"
    );
    assert!(matches!(
        store.decided(&change(&real)),
        Ok(Applied::Done(_))
    ));
}
