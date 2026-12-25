//! The simulated store: one global document, a state in memory and one on the
//! disk, older saved states, and a new peer at each start.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_api::BlockWriteField;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::block::Block;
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
            let tags = tags.iter().map(|t| t.as_string().expect("a tag").to_string());
            block.tags = holon_api::Tags::from_tag_iter(tags);
        }
        (BlockWriteField::Marks, None) => block.marks = None,
        (BlockWriteField::Marks, Some(Value::String(json) | Value::Json(json))) => {
            block.marks = Some(holon_api::marks_from_json(&json).expect("marks as JSON"));
        }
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
                Some(block) if block.is_page() => {
                    let (blocks, below) = self.parts(page);
                    PageView::Loaded {
                        doc: StoreDoc::Global,
                        mount: None,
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
            older_than_known: wants
                .known
                .as_ref()
                .is_some_and(|known| !self.contains(known)),
        }
    }

    fn stale_expect(&self, expect: &Expect) -> Option<EntityUri> {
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
        (!holds).then(|| id.clone())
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
    /// The changes since the last report, for the feed of the world.
    pub told: Vec<Told>,
}

impl SimStore {
    /// The end of the process: only what was saved stays, and the next start
    /// has a new peer.
    pub fn restart(&mut self, peer: u64) {
        self.mem = self.saved.clone();
        self.peer = peer;
        self.change_no = 0;
        self.saved_no = 0;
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
            no: ChangeNo(self.change_no),
            pages: vec![page],
        });
    }

    /// The store on the disk has each change of this run that `version` names.
    pub fn saved_has(&self, version: &StoreVersion) -> bool {
        let own = format!("{}=", self.peer);
        let part = version.0.split(',').find(|part| part.starts_with(&own));
        part.is_none_or(|part| self.saved.contains(&StoreVersion(part.to_string())))
    }

    /// One commit of these writes, with all checks before the first write.
    pub fn change(&mut self, expects: &[(StoreDoc, Expect)], writes: &[BlockWrite]) -> Applied {
        let stale: Vec<EntityUri> = expects
            .iter()
            .filter_map(|(_, e)| self.mem.stale_expect(e))
            .collect();
        if !stale.is_empty() {
            return Applied::Stale(stale);
        }
        let mut next = self.mem.clone();
        for write in writes {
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
        *next.version.entry(self.peer).or_default() += 1;
        self.mem = next;
        self.change_no += 1;
        self.told.push(Told {
            no: ChangeNo(self.change_no),
            pages: touched,
        });
        Applied::Done(ChangeNo(self.change_no))
    }

    fn apply(&mut self, change: &StoreChange) -> Applied {
        if let Some((doc, _)) = std::iter::once((&change.doc, ()))
            .chain(change.expects.iter().map(|(d, _)| (d, ())))
            .find(|(d, _)| **d != StoreDoc::Global)
        {
            return Applied::Never(StoreRefusal::NoSuchDocument(doc.clone()));
        }
        self.change(&change.expects, &change.writes)
    }

    fn save(&mut self) -> ChangeNo {
        if self.saved != self.mem {
            self.older
                .push(std::mem::replace(&mut self.saved, self.mem.clone()));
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
                    let applied = decide(&self.view(&wants)).map(|change| self.apply(&change));
                    if fault == Fault::After {
                        Err(unknown())
                    } else {
                        Ok(applied)
                    }
                }
            }),
            Call::Save(doc) => Reply::Save(match (fault, doc) {
                (_, doc @ (StoreDoc::Layout | StoreDoc::Share(_))) => {
                    panic!("the world has only the global document, and the core saved {doc:?}")
                }
                (Fault::None, StoreDoc::Global) => Ok(self.save()),
                (Fault::After, StoreDoc::Global) => {
                    self.save();
                    Err(Reason("the save did not answer".into()))
                }
                (_, StoreDoc::Global) => Err(Reason("the disk of the store is full".into())),
            }),
            _ => panic!("not a call of the store port"),
        }
    }
}
