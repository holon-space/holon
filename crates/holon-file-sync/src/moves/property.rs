//! A person cuts, copies and pastes lines between three files, edits in Holon
//! too, and the files are read in any order. A small executor carries out what
//! [`fates`] and [`around_moves`] decide and does the rules of one file; it
//! decides nothing about more than one file.
//!
//! Not drawn: a page below a line, a stop inside the write of a
//! file, two documents, and which of two equal lines of one text holds the id.

use std::cell::RefCell;
use std::panic::AssertUnwindSafe;
use std::sync::Mutex;

use holon_api::BlockWriteField;
use holon_api::Value;
use holon_api::block::Block;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::RngSeed;
use proptest::test_runner::TestRunner;

use super::forgotten_by_own_row;
use super::marks_of_a_refused_change_go;
use super::*;
use crate::record::version_of_row;
use crate::store_port::MovedFrom;
use crate::store_port::StoreVersion;

const A: usize = 0;
const B: usize = 1;
const C: usize = 2;
const N: usize = 3;
const NAMES: [&str; N] = ["A", "B", "C"];

fn id(name: &str) -> LineId {
    EntityUri::block(name)
}

#[derive(Debug, Clone, PartialEq)]
struct Line {
    id: LineId,
    parent: LineId,
    text: String,
}

/// The lines of a page in document order.
#[derive(Debug, Clone, PartialEq)]
struct Doc {
    page: LineId,
    lines: Vec<Line>,
}

impl Doc {
    /// Each line as "name" or "name<parent"; its text is its name.
    fn new(page: &str, lines: &str) -> Self {
        let lines = lines
            .split_whitespace()
            .map(|line| {
                let (name, parent) = line.split_once('<').unwrap_or((line, page));
                Line {
                    id: id(name),
                    parent: id(parent),
                    text: name.to_string(),
                }
            })
            .collect();
        Self {
            page: id(page),
            lines,
        }
    }

    /// The line and each one above it: a cut takes them along as one section.
    fn above(&self, id: &LineId) -> Vec<LineId> {
        std::iter::successors(Some(id), |id| self.get(id).map(|l| &l.parent))
            .cloned()
            .collect()
    }

    fn at(&self, id: &LineId) -> Option<usize> {
        self.lines.iter().position(|l| l.id == *id)
    }

    fn get(&self, id: &LineId) -> Option<&Line> {
        self.lines.iter().find(|l| l.id == *id)
    }

    fn holds(&self, id: &LineId) -> bool {
        *id == self.page || self.get(id).is_some()
    }

    /// The index after the line and all below it.
    fn end(&self, from: usize) -> usize {
        let mut within = BTreeSet::from([&self.lines[from].id]);
        let below = self.lines[from + 1..]
            .iter()
            .take_while(|l| within.contains(&l.parent) && within.insert(&l.id))
            .count();
        from + 1 + below
    }

    fn section(&self, id: &LineId) -> &[Line] {
        let from = self.at(id).expect("the line is on the page");
        &self.lines[from..self.end(from)]
    }

    fn cut(&mut self, id: &LineId) -> Vec<Line> {
        let from = self.at(id).expect("the line is on the page");
        let end = self.end(from);
        self.lines.drain(from..end).collect()
    }

    /// Only this line goes; the lines below it come up.
    fn cut_alone(&mut self, id: &LineId) -> Line {
        let from = self.at(id).expect("the line is on the page");
        let line = self.lines.remove(from);
        for l in &mut self.lines {
            if l.parent == line.id {
                l.parent = line.parent.clone();
            }
        }
        line
    }

    /// `lines`: a line and all below it.
    fn put(&mut self, mut lines: Vec<Line>, place: &Place) -> Result<(), String> {
        let missing = |id: &LineId| format!("{id} is not on page {}", self.page);
        if !self.holds(&place.parent) {
            return Err(missing(&place.parent));
        }
        let at = match &place.after {
            Some(after) => {
                let at = self.at(after).ok_or_else(|| missing(after))?;
                if self.lines[at].parent != place.parent {
                    return Err(format!("{after} is not below {}", place.parent));
                }
                self.end(at)
            }
            None => self.at(&place.parent).map_or(0, |at| at + 1),
        };
        lines[0].parent = place.parent.clone();
        self.lines.splice(at..at, lines);
        Ok(())
    }

    /// Parent and the nearest line before it below that parent that `common`
    /// holds.
    fn places(&self, common: &dyn Fn(&LineId) -> bool) -> BTreeMap<LineId, Place> {
        let mut last: BTreeMap<&LineId, &LineId> = BTreeMap::new();
        let mut out = BTreeMap::new();
        for l in &self.lines {
            let place = Place {
                parent: l.parent.clone(),
                after: last.get(&l.parent).map(|id| (*id).clone()),
            };
            out.insert(l.id.clone(), place);
            if common(&l.id) {
                last.insert(&l.parent, &l.id);
            }
        }
        out
    }

    fn place(&self, id: &LineId) -> Place {
        self.places(&|_| true)[id].clone()
    }

    fn stored(&self) -> Vec<StoredBlock> {
        let places = self.places(&|_| true);
        let page = Place {
            parent: id("root"),
            after: None,
        };
        std::iter::once(stored(&self.page, page, "a page"))
            .chain(
                self.lines
                    .iter()
                    .map(|l| stored(&l.id, places[&l.id].clone(), &l.text)),
            )
            .collect()
    }

    fn show(&self) -> String {
        let mut depth = BTreeMap::from([(&self.page, 0)]);
        let mut out = String::new();
        for l in &self.lines {
            let at = depth[&l.parent];
            depth.insert(&l.id, at + 1);
            let name = l.id.id();
            let text = if l.text == name { "" } else { &l.text };
            out += &format!(" {}{name}:{text}", ">".repeat(at));
        }
        out
    }
}

fn stored(id: &LineId, place: Place, text: &str) -> StoredBlock {
    StoredBlock {
        block: Block {
            created_at: 0,
            updated_at: 0,
            ..Block::new_text(id.clone(), place.parent.clone(), text)
        },
        place,
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Store {
    pages: [Doc; N],
    deleted: BTreeSet<LineId>,
}

impl Store {
    fn page_of(&self, id: &LineId) -> Option<usize> {
        self.pages.iter().position(|p| p.holds(id))
    }

    fn line(&self, id: &LineId) -> Option<&Line> {
        self.pages.iter().find_map(|p| p.get(id))
    }

    fn ids(&self) -> Vec<LineId> {
        (self.pages.iter().flat_map(|p| &p.lines))
            .map(|l| l.id.clone())
            .collect()
    }

    fn put(&mut self, lines: Vec<Line>, place: &Place) -> Result<(), String> {
        let page = self
            .page_of(&place.parent)
            .ok_or_else(|| format!("{} is nowhere", place.parent))?;
        self.pages[page].put(lines, place)
    }

    /// `Err`: the store answers `Stale`.
    fn apply(&mut self, write: &BlockWrite) -> Result<(), String> {
        let page_of = |id: &LineId| (self.page_of(id)).ok_or_else(|| format!("{id} is nowhere"));
        match write {
            BlockWrite::Create { block, moved_from } => {
                let None::<&MovedFrom> = moved_from.as_ref() else {
                    panic!("there is one document");
                };
                let id = &block.block.id;
                if page_of(id).is_ok() {
                    return Err(format!("{id} is there already"));
                }
                let line = Line {
                    id: id.clone(),
                    parent: block.place.parent.clone(),
                    text: block.block.content.clone(),
                };
                self.deleted.remove(id);
                self.put(vec![line], &block.place)
            }
            BlockWrite::SetField {
                block,
                field: BlockWriteField::Content,
                value: Some(Value::String(text)),
            } => {
                let page = page_of(block)?;
                let at = self.pages[page].at(block).expect("a line");
                self.pages[page].lines[at].text = text.clone();
                Ok(())
            }
            BlockWrite::SetField { .. } => panic!("only the text is drawn: {write:?}"),
            BlockWrite::Move { block, place } => {
                let page = page_of(block)?;
                let lines = self.pages[page].cut(block);
                self.put(lines, place)
            }
            BlockWrite::Delete(block) => {
                let page = page_of(block)?;
                let gone = self.pages[page].cut(block);
                self.deleted.extend(gone.into_iter().map(|l| l.id));
                Ok(())
            }
        }
    }

    fn meets(&self, expect: &Expect) -> bool {
        match expect {
            Expect::Field {
                block,
                field: BlockWriteField::Tags,
                value,
            } => self.line(block).is_some() && *value == Some(Value::Array(Vec::new())),
            Expect::Field { block, value, .. } => {
                (self.line(block)).is_some_and(|l| *value == Some(Value::String(l.text.clone())))
            }
            Expect::Place { block, place } => self
                .page_of(block)
                .is_some_and(|page| self.pages[page].place(block) == *place),
            Expect::Absent(id) => self.page_of(id).is_none(),
            Expect::Subtree { blocks, pages } => {
                assert!(pages.is_empty(), "no page stands below a line");
                self.page_of(&blocks[0].block.id).is_some_and(|page| {
                    section(&self.pages[page].stored(), &blocks[0].block.id) == *blocks
                })
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct File {
    text: Doc,
    refused: bool,
    base: Doc,
    marks: Marks,
    waited: Duration,
    /// The last sync is a save of the person: Holon wrote nothing since.
    saved: bool,
    /// The store can hold a take-in that was stopped before the save of this
    /// record.
    tried: bool,
    /// The last sync and the marks of the record that went with the file, until
    /// Holon writes or takes in a file of the page.
    row: Option<(Doc, Marks)>,
    /// The version of the store for `row` is not known, so no line counts as
    /// deleted in Holon.
    no_version: bool,
    /// The person made a new file of the page since. Its take-in uses `row`.
    there: bool,
}

impl File {
    /// The last sync that the next take-in of this file uses.
    fn last(&self) -> (&Doc, &Marks) {
        match &self.row {
            Some((base, marks)) if self.there => (base, marks),
            _ => (&self.base, &self.marks),
        }
    }

    /// The lines of the last sync, and those that left it and wait.
    fn synced(&self) -> impl Iterator<Item = (&LineId, &String)> {
        let (base, marks) = self.last();
        let waits = marks.iter().filter_map(|(id, mark)| match mark {
            LineMark::Waits { was: Some(was), .. } => Some((id, &was.block.content)),
            _ => None,
        });
        (base.lines.iter().map(|l| (&l.id, &l.text))).chain(waits)
    }

    fn in_last_sync(&self, id: &LineId) -> bool {
        let (base, marks) = self.last();
        base.holds(id) && !marks.contains_key(id)
    }

    fn had(&self, id: &LineId) -> bool {
        self.synced().any(|(had, _)| had == id)
    }
}

/// All that the core reads.
#[derive(Debug, Clone, PartialEq)]
struct State {
    store: Store,
    files: [File; N],
    slots: Vec<(Doc, BTreeSet<LineId>)>,
    kept: BTreeSet<String>,
    /// The old texts that a note names.
    noted: BTreeSet<String>,
    /// The lines that stay although the person cut them, each with a note.
    stays: BTreeSet<LineId>,
}

/// What the person did and knows. No decision reads it.
#[derive(Debug, Clone, Default)]
struct Person {
    clip: Vec<Line>,
    made: usize,
    typed: BTreeSet<String>,
    /// Another text took its place.
    old: BTreeSet<String>,
    /// These ones by the side that wrote it: Holon, or the person in a file. A
    /// text of the start counts as written by both.
    own_old: BTreeSet<String>,
    /// Of each text that was typed after the start: in Holon?
    by_holon: BTreeMap<String, bool>,
    /// The text of each line when the person last cut it.
    cut: BTreeMap<LineId, String>,
    /// The person took it away, and no file showed it then.
    gone: BTreeSet<String>,
    /// A take-in that the store took saw the text in a file.
    read: BTreeSet<String>,
    /// One that the store refused saw it: its question shows the text.
    only_looked: BTreeSet<String>,
    /// Gone with a deletion in Holon, although the person had pasted the line
    /// at its place of the last sync: no program can see that paste.
    unseen: BTreeSet<String>,
    /// Gone with a change of the line in another place, although the person had
    /// pasted it back into a file of its last sync.
    pasted_back: BTreeSet<String>,
    /// Deleted in Holon, and not pasted since.
    deleted: BTreeSet<LineId>,
    /// Holon deleted it, and the store lacks it since: a file that still shows
    /// it as at its last sync is only not written yet.
    taken_off: BTreeSet<LineId>,
    /// Pasted into this file, and not synced there as far as the person knows.
    pasted: BTreeSet<(usize, LineId)>,
    /// An old file that the person put back has them, and they had gone to
    /// another file since: it looks like a paste of them.
    restored: BTreeSet<LineId>,
    /// The parent that Holon gave the line, while the person placed it in no
    /// file.
    put: BTreeMap<LineId, LineId>,
    used_holon: bool,
    /// The lines that a stopped take-in brought into the store, by its file.
    brought: BTreeSet<(usize, LineId)>,
    /// The lines that it changed, by each file of whose last sync they are. The
    /// record of that file does not know.
    unmarked: BTreeSet<(usize, LineId)>,
    /// The person cut one of these from that file: it looks like a line of
    /// Holon, and comes back.
    comes_back: BTreeSet<LineId>,
    stopped: bool,
    /// Copies that waited and are cut, taken in when the file of their page
    /// had them from Holon already.
    cut_beside_new: BTreeSet<LineId>,
    /// Lines that Holon placed, with the one above them in the last sync, when
    /// a take-in found that one on another page: they look like lines that
    /// stayed behind.
    left_behind: BTreeMap<LineId, LineId>,
    /// Two files showed one line.
    doubled: bool,
    pastes: BTreeMap<LineId, usize>,
    /// These files went with their records, and Holon wrote none since.
    without_record: BTreeSet<usize>,
    /// The last sync of the lines of each file that went, until the page has a
    /// new file of the person or one that shows the line. Nobody knows if the
    /// file still showed them.
    went: BTreeMap<(usize, LineId), String>,
    /// The old texts of `went` that a take-in kept beside an edited paste.
    kept_of_gone: BTreeSet<String>,
    /// The lines of such a page, until Holon wrote them into a file.
    unwritten: BTreeSet<LineId>,
    /// Holon changed them, or the line above or directly below them.
    in_holon: BTreeSet<LineId>,
    /// They stood above or below a line that Holon changed: one cut takes all.
    around_holon: BTreeSet<LineId>,
    /// Holon moved them, alone or with a line above them.
    moved: BTreeSet<LineId>,
}

#[derive(Debug, Clone, Copy)]
enum Pick {
    Nth(usize),
    Named(&'static str),
    /// As `Named`; nothing where the line is not.
    IfThere(&'static str),
}
use Pick::Named;
use Pick::Nth;

impl Pick {
    fn of(self, ids: &[LineId]) -> Option<LineId> {
        match self {
            Nth(_) if ids.is_empty() => None,
            Nth(n) => Some(ids[n % ids.len()].clone()),
            Named(name) => {
                assert!(ids.contains(&id(name)), "{name} is not in {ids:?}");
                Some(id(name))
            }
            Pick::IfThere(name) => Some(id(name)).filter(|line| ids.contains(line)),
        }
    }
}

/// Behind a line, or first below it; first on the page for its name.
#[derive(Debug, Clone, Copy)]
struct Spot {
    at: Pick,
    below: bool,
}

impl Spot {
    fn of(self, page: &Doc) -> Place {
        let ids: Vec<LineId> = std::iter::once(page.page.clone())
            .chain(page.lines.iter().map(|l| l.id.clone()))
            .collect();
        let at = self.at.of(&ids).expect("a page has its own id");
        match page.get(&at) {
            Some(line) if !self.below => Place {
                parent: line.parent.clone(),
                after: Some(at),
            },
            _ => Place {
                parent: at,
                after: None,
            },
        }
    }
}

/// How the pasted lines stand to each other.
#[derive(Debug, Clone, Copy)]
enum Shape {
    AsCut,
    Beside,
    BesideTurned,
    /// Each line below the one before it, the last one first.
    ChainTurned,
}

#[derive(Debug, Clone, Copy)]
enum Holon {
    Edit(Pick),
    /// The line gets one more word.
    Append(Pick),
    Move(Pick, usize, Spot),
    Delete(Pick),
    Add(usize, Spot),
}

#[derive(Debug, Clone, Copy)]
enum Until {
    Saved,
    /// Holon stops between the store change and the save of the records.
    Stopped,
    /// Between the decision and the store change.
    Beside(Holon),
}

#[derive(Debug, Clone, Copy)]
enum Step {
    Edit(usize, Pick),
    /// The line gets one more word. Only [`run_switch`] uses it.
    Append(usize, Pick),
    /// Git shows the files of the other branch. Only [`run_switch`] uses it.
    Switch,
    New(usize, Spot),
    Cut(usize, Pick),
    CutAlone(usize, Pick),
    Copy(usize, Pick),
    CopyAlone(usize, Pick),
    Paste(usize, Spot, Shape),
    Holon(Holon),
    Refuse(usize),
    Good(usize),
    Time,
    Take(usize, Until),
    Write(usize),
    /// The person removes the file, and its record goes too.
    Gone(usize),
    /// The person puts the text of the last sync back at the path.
    Restore(usize),
}

#[derive(Debug, Clone)]
struct World {
    now: State,
    person: Person,
    fates: BTreeMap<&'static str, usize>,
    /// The lines with a note about their place or their life, and how many.
    told: BTreeMap<LineId, usize>,
    /// Of these notes, the ones that Holon's place of the line stood.
    place_stood: BTreeMap<LineId, usize>,
    /// The line that each line with a new id is a copy of.
    copies: BTreeMap<LineId, LineId>,
    /// The texts of the files on the other branch.
    branch: [Doc; N],
}

fn name_of(fate: &Fate<'_>) -> &'static str {
    match fate {
        Fate::OwnFile { .. } => "OwnFile",
        Fate::MovedHere => "MovedHere",
        Fate::CopyWaits { .. } => "CopyWaits",
        Fate::WaitsForUnread { .. } => "WaitsForUnread",
        Fate::HolonMoved => "HolonMoved",
        Fate::PageBelowIt => "PageBelowIt",
        Fate::NotDeleted { .. } => "NotDeleted",
        Fate::PutBack => "PutBack",
        Fate::OwnLine { .. } => "OwnLine",
        Fate::CopyIsLine => "CopyIsLine",
    }
}

const FATES: [&str; 9] = [
    "OwnFile",
    "MovedHere",
    "CopyWaits",
    "WaitsForUnread",
    "HolonMoved",
    "NotDeleted",
    "PutBack",
    "OwnLine",
    "CopyIsLine",
];

/// Whose text stands.
enum Stands {
    Store,
    File,
    StoreKeepFile,
    FileKeepStore,
}

/// `tried`: a text that equals the base can be one that the person brought
/// back.
fn merge(file: &str, base: Option<&str>, store: &str, tried: bool) -> Stands {
    if tried && base == Some(file) {
        Stands::StoreKeepFile
    } else if file == store || base == Some(file) {
        Stands::Store
    } else if base == Some(store) {
        Stands::File
    } else {
        Stands::FileKeepStore
    }
}

impl World {
    /// All is synced.
    fn new(start: &[&str; N]) -> Self {
        let pages = [A, B, C].map(|f| Doc::new(NAMES[f], start[f]));
        let typed = (pages.iter().flat_map(|p| &p.lines))
            .map(|l| l.text.clone())
            .collect();
        Self {
            branch: pages.clone(),
            now: State {
                files: pages.clone().map(|page| File {
                    text: page.clone(),
                    refused: false,
                    base: page,
                    marks: Marks::new(),
                    waited: Duration::ZERO,
                    saved: false,
                    tried: false,
                    no_version: false,
                    row: None,
                    there: true,
                }),
                store: Store {
                    pages,
                    deleted: BTreeSet::new(),
                },
                slots: Vec::new(),
                kept: BTreeSet::new(),
                noted: BTreeSet::new(),
                stays: BTreeSet::new(),
            },
            person: Person {
                typed,
                ..Person::default()
            },
            fates: BTreeMap::new(),
            told: BTreeMap::new(),
            place_stood: BTreeMap::new(),
            copies: BTreeMap::new(),
        }
    }

    fn show(&self) -> String {
        let mut out = String::new();
        for (f, file) in self.now.files.iter().enumerate() {
            let marks: Vec<String> = (file.marks.iter())
                .map(|(id, mark)| match mark {
                    LineMark::Copy => format!("{} copy", id.id()),
                    LineMark::Waits {
                        was,
                        left,
                        with_file,
                        ..
                    } => {
                        let went = if *with_file {
                            " went with its file"
                        } else {
                            ""
                        };
                        format!(
                            "{} waits was {} left {left:?}{went}",
                            id.id(),
                            was.is_some()
                        )
                    }
                    other => panic!("no such mark is made here: {other:?}"),
                })
                .collect();
            out += &format!(
                "    {}: store[{} ] file[{} ]{} base[{} ] marks {marks:?}\n",
                NAMES[f],
                self.now.store.pages[f].show(),
                file.text.show(),
                if file.refused { " REFUSED" } else { "" },
                file.base.show(),
            );
        }
        let State { kept, noted, .. } = &self.now;
        format!(
            "{out}    kept {kept:?} noted {noted:?}
"
        )
    }

    fn name(&mut self, kind: &str) -> String {
        self.person.made += 1;
        let name = format!("{kind}{}", self.person.made);
        self.person.typed.insert(name.clone());
        let in_holon = matches!(kind, "h" | "a");
        self.person.by_holon.insert(name.clone(), in_holon);
        name
    }

    fn replaced(&mut self, old: String, in_holon: bool) {
        let writer = self.person.by_holon.get(&old);
        if writer.is_none_or(|by_holon| *by_holon == in_holon) {
            self.person.own_old.insert(old.clone());
        }
        self.person.old.insert(old);
    }

    fn shown_somewhere(&self, text: &str) -> bool {
        (self.now.files.iter()).any(|f| f.text.lines.iter().any(|l| l.text == text))
    }

    /// The person saved another text of the file.
    fn saved(&mut self, f: usize, before: &Doc) {
        let after = self.now.files[f].text.clone();
        for line in &before.lines {
            if !self.shown_somewhere(&line.text) {
                self.person.gone.insert(line.text.clone());
            }
            match after.get(&line.id) {
                Some(now) if now.parent == line.parent => {}
                Some(_) => drop(self.person.put.remove(&line.id)),
                None => {
                    (self.person.cut).insert(line.id.clone(), line.text.clone());
                    let line_here = (f, line.id.clone());
                    // A take-in can have given the paste an id of its own.
                    let pasted = Some(self.original(&line.id).clone())
                        .filter(|id| !after.holds(id))
                        .unwrap_or(line.id.clone());
                    if self.person.pasted.remove(&(f, pasted.clone()))
                        && self.now.store.line(&pasted).is_none()
                        // A cut in one file ends no line that another one shows.
                        && !self.now.files.iter().any(|g| {
                            g.text.holds(&pasted)
                                && !(self.person.taken_off.contains(&pasted)
                                    && g.in_last_sync(&pasted))
                        })
                    {
                        self.person.deleted.insert(pasted);
                        self.person.gone.insert(line.text.clone());
                    }
                    if self.person.brought.contains(&line_here)
                        || self.person.unmarked.contains(&line_here)
                    {
                        let made = (self.copies.iter())
                            .filter(|(own, of)| {
                                **of == line.id
                                    && self.person.brought.contains(&(f, (*own).clone()))
                            })
                            .map(|(own, _)| own.clone());
                        self.person.comes_back.extend(made);
                        self.person.comes_back.insert(line.id.clone());
                    }
                    if self.holds_brought(f, &line.id, &after) {
                        self.person.comes_back.insert(line.id.clone());
                    }
                    self.person.put.remove(&line.id);
                }
            }
        }
        // The lines above one that comes back stay with it, also when it goes
        // to another file later.
        let store = &self.now.store;
        let above: Vec<LineId> = (before.lines.iter())
            .filter(|l| !after.holds(&l.id) && self.person.comes_back.contains(&l.id))
            .filter_map(|l| Some(store.pages[store.page_of(&l.id)?].above(&l.id)))
            .flatten()
            .filter(|id| before.holds(id) && !after.holds(id))
            .collect();
        self.person.comes_back.extend(above);
        self.forget_cut_parents();
    }

    /// A line that a stopped take-in brought or changed stands below this one
    /// in the store, as one that Holon put there, and stays in the file.
    fn holds_brought(&self, f: usize, id: &LineId, after: &Doc) -> bool {
        let page = &self.now.store.pages[f];
        page.holds(id)
            && (page.section(id).iter()).any(|l| {
                l.id != *id
                    && after.holds(&l.id)
                    && [&self.person.brought, &self.person.unmarked]
                        .iter()
                        .any(|lines| lines.contains(&(f, l.id.clone())))
            })
    }

    fn forget_cut_parents(&mut self) {
        let mut put = std::mem::take(&mut self.person.put);
        put.retain(|_, parent| !self.leaves(parent));
        self.person.put = put;
    }

    /// The person cut the line, or one above it that takes it along.
    fn leaves(&self, id: &LineId) -> bool {
        let Some(page) = self.now.store.page_of(id) else {
            return true;
        };
        let (doc, file) = (&self.now.store.pages[page], &self.now.files[page]);
        match doc.get(id) {
            None => false,
            Some(_) if file.text.holds(id) => false,
            Some(_) if file.last().0.holds(id) || file.last().1.contains_key(id) => true,
            Some(line) => self.leaves(&line.parent),
        }
    }

    /// The lines that come back after a stop, and those above them, which stay
    /// for them.
    fn come_back(&self) -> BTreeSet<LineId> {
        let back = &self.person.comes_back;
        (self.now.store.pages.iter())
            .flat_map(|page| back.iter().flat_map(|id| page.above(id)))
            .chain(back.iter().cloned())
            .collect()
    }

    /// The lines of a page whose file went with its record, by the file of the
    /// page where they are now: it does not show them, and nobody can see that
    /// the person took them away. Not a line that the record of another file
    /// still has to move or delete; a copy that waited is no such record.
    fn unseen_lines(&self) -> Vec<(usize, Line)> {
        let State { store, files, .. } = &self.now;
        let person = &self.person;
        (store.pages.iter().enumerate())
            .flat_map(|(f, page)| page.lines.iter().map(move |l| (f, l.clone())))
            .filter(|(f, l)| person.without_record.contains(f) || person.unwritten.contains(&l.id))
            .filter(|(f, l)| {
                let file = &files[*f];
                // Holon left it out of the file that it wrote.
                let left_out = person.unwritten.contains(&l.id)
                    && file.row.is_none()
                    && !file.in_last_sync(&l.id);
                !file.text.holds(&l.id) && (left_out || !file.had(&l.id))
            })
            .filter(|(f, l)| {
                (files.iter().enumerate()).all(|(g, file)| match file.last().1.get(&l.id) {
                    Some(
                        LineMark::Copy | LineMark::CutCopy | LineMark::Waits { was: None, .. },
                    ) => true,
                    Some(LineMark::Waits { was: Some(_), .. }) => g == *f || file.text.holds(&l.id),
                    Some(LineMark::ReadOnly | LineMark::NotOut) | None => {
                        !file.last().0.holds(&l.id)
                    }
                })
            })
            .collect()
    }

    /// The same world, where such a file shows these lines.
    fn as_seen(&self) -> World {
        let mut seen = self.clone();
        for (f, line) in self.unseen_lines() {
            seen.now.files[f].text.lines.push(line);
        }
        seen
    }

    /// A paste on the page of the line is the line itself, and one back into a
    /// file of its last sync is no copy.
    fn has_copy(&self, id: &LineId) -> bool {
        let page = self.now.store.page_of(id);
        (0..N).any(|f| Some(f) != page && self.pasted_new(f, id))
    }

    /// The person pasted the line into this file, and its last sync lacks it.
    fn pasted_new(&self, f: usize, id: &LineId) -> bool {
        self.person.pasted.contains(&(f, id.clone())) && !self.now.files[f].in_last_sync(id)
    }

    /// The file of its page shows an untouched paste, and another file the line
    /// with an edit that no take-in saw.
    fn beside_its_edited_original(&self, id: &LineId) -> bool {
        let State { store, files, .. } = &self.now;
        let Some(page) = store.page_of(id) else {
            return false;
        };
        let held = &store.line(id).unwrap().text;
        let untouched = (files[page].text.get(id)).is_some_and(|l| l.text == *held);
        let edited = files.iter().enumerate().any(|(f, file)| {
            let texts = file.text.get(id).zip(file.base.get(id));
            f != page
                && file.in_last_sync(id)
                && texts.is_some_and(|(now, was)| now.text != was.text)
        });
        untouched && !files[page].in_last_sync(id) && edited
    }

    /// The line has a paste in a file that is not the one of its page, and none
    /// of these is a copy.
    fn only_pasted_back(&self, id: &LineId) -> bool {
        let page = self.now.store.page_of(id);
        let pasted = |f| Some(f) != page && self.person.pasted.contains(&(f, id.clone()));
        (0..N).any(pasted) && !self.has_copy(id)
    }

    /// The person pasted the line into another file, whose last sync has it.
    fn pasted_unseen(&self, f: usize, id: &LineId) -> bool {
        (0..N).any(|g| {
            g != f
                && self.person.pasted.contains(&(g, id.clone()))
                && self.now.files[g].in_last_sync(id)
        })
    }

    /// The store lacks the line, and no other file has this text of it as a
    /// paste or as an edit.
    fn last_copy(&self, f: usize, id: &LineId, text: &str) -> bool {
        let has = |doc: &Doc| doc.get(id).is_some_and(|l| l.text == text);
        let news = |g: usize| {
            let file = &self.now.files[g];
            has(&file.text) && (self.pasted_new(g, id) || !has(file.last().0))
        };
        self.now.store.line(id).is_none() && !(0..N).any(|g| g != f && news(g))
    }

    fn step(&mut self, step: Step) {
        let ids = |doc: &Doc| -> Vec<LineId> { doc.lines.iter().map(|l| l.id.clone()).collect() };
        match step {
            Step::Edit(f, line) => {
                let before = self.now.files[f].text.clone();
                let Some(id) = line.of(&ids(&before)) else {
                    return;
                };
                let at = before.at(&id).expect("it was picked there");
                self.now.files[f].text.lines[at].text = self.name("t");
                let old = before.lines[at].text.clone();
                // Two files show one line, and neither shows a copy; or this is
                // the file of its page.
                let one_line = !self.has_copy(&id)
                    || self.now.store.page_of(&id) == Some(f)
                    || self.last_copy(f, &id, &old);
                if self.last_copy(f, &id, &old) && self.pasted_unseen(f, &id) {
                    self.person.unseen.insert(old.clone());
                }
                if one_line {
                    if self.only_pasted_back(&id) {
                        self.person.pasted_back.insert(old.clone());
                    }
                    self.person.gone.insert(old.clone());
                }
                self.replaced(old, false);
                self.saved(f, &before);
            }
            Step::Append(f, line) => {
                let word = self.name("t");
                let text = &mut self.now.files[f].text;
                if let Some(id) = line.of(&ids(text)) {
                    let at = text.at(&id).expect("it was picked there");
                    text.lines[at].text += &format!(" {word}");
                }
            }
            Step::Switch => {
                for (file, other) in self.now.files.iter_mut().zip(&mut self.branch) {
                    std::mem::swap(&mut file.text, other);
                }
            }
            Step::New(f, spot) => {
                let name = self.name("n");
                let text = &mut self.now.files[f].text;
                let place = spot.of(text);
                let line = Line {
                    id: id(&name),
                    parent: place.parent.clone(),
                    text: name,
                };
                text.put(vec![line], &place).unwrap();
                if !std::mem::replace(&mut self.now.files[f].there, true) {
                    self.new_file(f);
                }
            }
            Step::Cut(f, line)
            | Step::CutAlone(f, line)
            | Step::Copy(f, line)
            | Step::CopyAlone(f, line) => {
                let before = self.now.files[f].text.clone();
                let Some(id) = line.of(&ids(&before)) else {
                    return;
                };
                let mut after = before.clone();
                self.person.clip = match step {
                    Step::CutAlone(..) | Step::CopyAlone(..) => vec![after.cut_alone(&id)],
                    _ => after.cut(&id),
                };
                if matches!(step, Step::Cut(..) | Step::CutAlone(..)) {
                    self.now.files[f].text = after;
                    self.saved(f, &before);
                }
            }
            Step::Paste(f, spot, shape) => self.paste(f, spot, shape),
            Step::Holon(what) => self.holon(what),
            Step::Refuse(f) => self.now.files[f].refused = true,
            Step::Good(f) => self.now.files[f].refused = false,
            Step::Time => {
                for file in &mut self.now.files {
                    file.waited += COPY_WAITS;
                }
            }
            Step::Take(f, end) => self.take(f, end),
            Step::Write(f) => self.write(f),
            Step::Restore(f) => {
                if self.now.files[f].there {
                    return;
                }
                let (old, _) = self.now.files[f].row.clone().expect("the file went");
                self.now.files[f].there = true;
                self.now.files[f].text = old.clone();
                for line in &old.lines {
                    if !self.now.files[f].in_last_sync(&line.id) {
                        self.person.restored.insert(line.id.clone());
                    }
                    self.appears(f, line.id.clone(), line);
                }
                self.new_file(f);
            }
            Step::Gone(f) => {
                let before = self.now.files[f].text.clone();
                let person = self.person.clone();
                let ended = &self.now.files[f];
                // The mark of a first take-in names only its file, and the next
                // new file can have another path.
                let certain = !ended.no_version && (ended.row.is_some() || !ended.tried);
                let version = Some(StoreVersion(String::new()));
                let no_version = version_of_row(version, certain).is_none();
                let row = (ended.row.clone())
                    .unwrap_or_else(|| (ended.base.clone(), ended.marks.clone()));
                // Holon moved such a line to its page, no take-in that was
                // stopped, and no file showed it there yet.
                let moved_on: Vec<LineId> = (before.lines.iter().map(|l| &l.id))
                    .filter(|id| {
                        let on = self.now.store.page_of(id);
                        let others = (0..N).filter(|g| *g != f);
                        ended.in_last_sync(id)
                            && !person.unmarked.contains(&(f, (*id).clone()))
                            && on.is_some_and(|on| {
                                let file = &self.now.files[on];
                                // `Copy`: it left that file for the paste.
                                on != f
                                    && (!file.base.holds(id)
                                        || file.marks.get(id) == Some(&LineMark::Copy))
                            })
                            && !{ others }.any(|g| self.now.files[g].text.holds(id))
                    })
                    .cloned()
                    .collect();
                let empty = Doc {
                    page: before.page.clone(),
                    lines: Vec::new(),
                };
                let last = row
                    .0
                    .lines
                    .iter()
                    .map(|l| ((f, l.id.clone()), l.text.clone()));
                self.person.went.extend(last);
                self.now.files[f].text = empty.clone();
                self.saved(f, &before);
                self.now.files[f] = File {
                    text: empty.clone(),
                    refused: false,
                    base: empty,
                    marks: Marks::new(),
                    waited: Duration::ZERO,
                    saved: false,
                    tried: false,
                    no_version,
                    row: Some(row),
                    there: false,
                };
                self.person.without_record.insert(f);
                self.person.unwritten.extend(moved_on);
                let unwritten: BTreeSet<LineId> = self
                    .unseen_lines()
                    .into_iter()
                    .map(|(_, line)| line.id)
                    .collect();
                self.person.unwritten.extend(unwritten.clone());
                self.person.brought.retain(|(of, _)| *of != f);
                self.person.unmarked.retain(|(of, _)| *of != f);
                // Nobody can see that the person took these lines away. One
                // that a stopped take-in brought is no such line while the
                // record of another file has it.
                self.person.comes_back.retain(|id| !unwritten.contains(id));
                self.person.comes_back.extend(person.comes_back);
                for (_, line) in self.unseen_lines() {
                    if !person.gone.contains(&line.text) {
                        self.person.gone.remove(&line.text);
                    }
                    if let Some(up) = person.put.get(&line.id) {
                        self.person.put.insert(line.id, up.clone());
                    }
                }
                *self.fates.entry(GONE).or_default() += 1;
            }
        }
    }

    /// A new file of a page lacks the lines of the last sync that it does not
    /// show: the person took them away.
    fn new_file(&mut self, f: usize) {
        let (base, marks) = self.now.files[f].row.as_ref().expect("the file went");
        let mut before = base.clone();
        before
            .lines
            .retain(|l| marks.get(&l.id) != Some(&LineMark::Copy));
        // A take-in saw that the person cut such a line from the old file.
        let cut: Vec<Line> = planted_faults::fault!(
            "holon-file-sync::judge-a-cut-that-a-take-in-saw-ends-with-the-file",
            (marks.iter())
                .filter_map(|(id, mark)| match mark {
                    LineMark::Waits {
                        was: Some(was),
                        left: None,
                        with_file: false,
                        ..
                    } => Some(Line {
                        id: id.clone(),
                        parent: was.place.parent.clone(),
                        text: was.block.content.clone(),
                    }),
                    _ => None,
                })
                .collect(),
            Vec::new()
        );
        let on_page = |id: &LineId| self.now.store.page_of(id) == Some(f);
        let seen = (before.lines.iter().map(|l| &l.id))
            .filter(|id| !marks.contains_key(*id))
            .chain(cut.iter().map(|l| &l.id))
            .filter(|id| on_page(id));
        for id in seen {
            self.person.unwritten.remove(id);
        }
        before.lines.retain(|l| cut.iter().all(|c| c.id != l.id));
        before.lines.extend(cut);
        self.saved(f, &before);
    }

    fn paste(&mut self, f: usize, spot: Spot, shape: Shape) {
        let mut lines = self.person.clip.clone();
        if lines.is_empty() {
            return;
        }
        let new_file = !std::mem::replace(&mut self.now.files[f].there, true);
        let text = &self.now.files[f].text;
        let place = spot.of(text);
        if matches!(shape, Shape::BesideTurned | Shape::ChainTurned) {
            lines.reverse();
        }
        // A second line with one id in a text gets an id of its own.
        let new: BTreeMap<LineId, LineId> = lines
            .iter()
            .map(|l| {
                let free = (1..)
                    .map(|n| match n {
                        1 => l.id.clone(),
                        n => id(&format!("{}-{n}", l.id.id())),
                    })
                    .find(|id| {
                        !text.holds(id) && (*id == l.id || lines.iter().all(|o| o.id != *id))
                    })
                    .expect("a text has an end");
                (l.id.clone(), free)
            })
            .collect();
        let mut last = place.after.clone();
        let mut above: Option<LineId> = None;
        for l in lines {
            let text = &self.now.files[f].text;
            let own = new[&l.id].clone();
            let place = match (shape, &above) {
                (Shape::AsCut, Some(_)) if new.contains_key(&l.parent) => {
                    let parent = new[&l.parent].clone();
                    let after = (text.lines.iter().rev())
                        .find(|o| o.parent == parent)
                        .map(|o| o.id.clone());
                    Place { parent, after }
                }
                (Shape::ChainTurned, Some(up)) => Place {
                    parent: up.clone(),
                    after: None,
                },
                _ => Place {
                    parent: place.parent.clone(),
                    after: last.replace(own.clone()),
                },
            };
            let line = Line {
                id: own.clone(),
                parent: place.parent.clone(),
                text: l.text.clone(),
            };
            self.now.files[f].text.put(vec![line], &place).unwrap();
            above = Some(own.clone());
            self.appears(f, own, &l);
        }
        if new_file {
            self.new_file(f);
        }
    }

    /// The person put a line that was somewhere before into this file.
    fn appears(&mut self, f: usize, own: LineId, was: &Line) {
        // The file is as it was at the last sync: nobody can see the paste.
        let unseen = self.now.files[f].in_last_sync(&own);
        if !(unseen && self.person.deleted.contains(&own)) {
            if !self.person.old.contains(&was.text) {
                self.person.gone.remove(&was.text);
            }
            self.person.deleted.remove(&own);
        }
        self.person.put.remove(&own);
        *self.person.pastes.entry(was.id.clone()).or_default() += 1;
        self.person.doubled |= (0..N).any(|g| g != f && self.now.files[g].text.get(&own).is_some());
        self.person.pasted.insert((f, own));
    }

    /// Its neighbours are the ones in the store and in each file. `all`: the
    /// lines below it too.
    fn changed_in_holon(&mut self, id: &LineId, all: bool) {
        let State { store, files, .. } = &self.now;
        let page = &store.pages[store.page_of(id).expect("picked")];
        let lines = page.section(id);
        let lines = if all { lines } else { &lines[..1] };
        let docs = files.iter().flat_map(|f| [&f.text, &f.base]);
        for doc in docs.chain([page]) {
            for l in &doc.lines {
                for changed in lines {
                    if l.id == changed.id || l.parent == changed.id {
                        self.person.in_holon.insert(l.id.clone());
                    }
                    if l.id == changed.id {
                        self.person.in_holon.insert(l.parent.clone());
                        let below = doc.section(&l.id).iter().map(|l| l.id.clone());
                        self.person.around_holon.extend(below);
                        self.person.around_holon.extend(doc.above(&l.parent));
                    }
                }
            }
        }
    }

    fn holon(&mut self, what: Holon) {
        self.person.used_holon = true;
        let ids = self.now.store.ids();
        if let Holon::Edit(line) | Holon::Move(line, ..) | Holon::Delete(line) = what
            && let Some(id) = line.of(&ids)
        {
            let below = matches!(what, Holon::Delete(_));
            self.changed_in_holon(&id, below);
        }
        match what {
            Holon::Edit(line) => {
                let Some(id) = line.of(&ids) else { return };
                let text = self.name("h");
                let old = self.now.store.line(&id).expect("picked").text.clone();
                self.replaced(old.clone(), true);
                self.person.gone.insert(old);
                let write = set_text(&id, &text);
                self.now.store.apply(&write).unwrap();
            }
            Holon::Append(line) => {
                let Some(id) = line.of(&ids) else { return };
                let word = self.name("h");
                let text = format!("{} {word}", self.now.store.line(&id).expect("picked").text);
                self.now.store.apply(&set_text(&id, &text)).unwrap();
            }
            Holon::Move(line, page, spot) => {
                let Some(id) = line.of(&ids) else { return };
                let store = &mut self.now.store;
                let from = store.page_of(&id).expect("picked");
                let old_parent = store.line(&id).expect("picked").parent.clone();
                let lines = store.pages[from].cut(&id);
                let place = spot.of(&store.pages[page]);
                (self.person.moved).extend(lines.iter().map(|l| l.id.clone()));
                store.pages[page].put(lines, &place).unwrap();
                self.person.in_holon.insert(place.parent.clone());
                (self.person.around_holon).extend(store.pages[page].above(&place.parent));
                for l in store.pages[page].section(&id) {
                    self.person.pasted.remove(&(from, l.id.clone()));
                }
                if !self.has_copy(&id) {
                    let mut gone = Vec::new();
                    // An edit of a pasted copy says nothing about the line.
                    for (_, file) in (self.now.files.iter().enumerate())
                        .filter(|(f, _)| !self.pasted_new(*f, &id))
                    {
                        let [now, was] = [&file.text, file.last().0].map(|doc| doc.get(&id));
                        let was = was.map(|l| l.text.clone());
                        let edited = now.is_some_and(|l| Some(&l.text) != was.as_ref());
                        gone.extend(was.filter(|_| edited));
                    }
                    if self.only_pasted_back(&id) {
                        self.person.pasted_back.extend(gone.clone());
                    }
                    self.person.gone.extend(gone);
                }
                let placed_in_a_file = self.now.files.iter().any(|file| {
                    file.text.get(&id).is_some_and(|l| {
                        file.last().1.contains_key(&id)
                            || file.last().0.get(&id).is_none_or(|b| b.parent != l.parent)
                    })
                });
                if placed_in_a_file || old_parent == place.parent {
                    self.person.put.remove(&id);
                } else {
                    self.person.left_behind.remove(&id);
                    self.person.put.insert(id, place.parent);
                }
                self.forget_cut_parents();
            }
            Holon::Delete(line) => {
                let Some(id) = line.of(&ids) else { return };
                let page = self.now.store.page_of(&id).expect("picked");
                for l in self.now.store.pages[page].section(&id).to_vec() {
                    let copy = |f| f != page && self.pasted_new(f, &l.id);
                    if !(0..N).any(copy) {
                        if self.pasted_unseen(page, &l.id) {
                            self.person.unseen.insert(l.text.clone());
                        }
                        if self.only_pasted_back(&l.id) {
                            self.person.pasted_back.insert(l.text.clone());
                        }
                        self.person.deleted.insert(l.id.clone());
                    }
                    self.person.gone.insert(l.text);
                    self.person.taken_off.insert(l.id.clone());
                    self.person.put.retain(|id, up| *id != l.id && *up != l.id);
                }
                self.now.store.apply(&BlockWrite::Delete(id)).unwrap();
            }
            Holon::Add(page, spot) => {
                let name = self.name("a");
                let to = &self.now.store.pages[page];
                let place = spot.of(to);
                self.person.in_holon.insert(place.parent.clone());
                (self.person.around_holon).extend(to.above(&place.parent));
                let block = Box::new(stored(&id(&name), place, &name));
                let moved_from = None;
                let write = BlockWrite::Create { block, moved_from };
                self.now.store.apply(&write).unwrap();
            }
        }
    }

    fn take(&mut self, f: usize, end: Until) {
        if self.now.files[f].refused || self.no_file(f) {
            return;
        }
        let mut was = self.now.clone();
        if let Some((base, marks)) = was.files[f].row.take() {
            was.files[f].base = base;
            was.files[f].marks = marks;
        }
        let was = was;
        for id in self.person.put.keys() {
            let up = was.files[f].base.get(id).map(|l| l.parent.clone());
            let up = up.filter(|up| was.store.page_of(up) != Some(f));
            if was.store.page_of(id) == Some(f) {
                (self.person.left_behind).extend(up.map(|up| (id.clone(), up)));
            }
        }
        let looked = was.files.iter().filter(|file| !file.refused);
        let looked = looked.flat_map(|file| &file.text.lines);
        let looked = looked.map(|l| l.text.clone());
        let file = &was.files[f];
        let pages = was.store.pages.each_ref().map(Doc::stored);
        let keys = NAMES.map(|name| FileKey::parse(&format!("{name}.org")).unwrap());
        let texts = was.files.each_ref().map(|file| file.text.stored());
        let bases = (was.files.each_ref()).map(|file| last_sync(&file.base.stored(), &file.marks));
        let slots: Vec<_> = (was.slots.iter())
            .map(|(old, copies)| (old.stored(), copies))
            .collect();
        let slots: Vec<SlotText<'_>> = (slots.iter())
            .map(|(old, copies)| SlotText {
                text: Side::new(old),
                copies,
                cut: const { &BTreeSet::new() },
            })
            .collect();
        let names = was.files.each_ref().map(|file| -> BTreeSet<LineId> {
            (file.text.lines.iter().chain(&file.base.lines))
                .map(|l| l.id.clone())
                .chain(file.marks.keys().cloned())
                .collect()
        });
        let none: Vec<StoredBlock> = Vec::new();
        let text = Side::new(&texts[f]);
        let mut copies = Vec::new();
        for line in text.lines() {
            for own in own_ids(&keys[f], &text, line) {
                let free = was.store.page_of(&own).is_none();
                copies.push(own);
                if free {
                    break;
                }
            }
        }
        let asked = (file.text.lines.iter().chain(&file.base.lines))
            .map(|l| &l.id)
            .chain(file.marks.keys())
            .chain(&copies);
        let view = StoreView {
            pages: (pages.iter())
                .map(|blocks| PageView::Loaded {
                    doc: StoreDoc::Global,
                    mount: None,
                    above: Vec::new(),
                    blocks: blocks.clone(),
                    below: Vec::new(),
                })
                .collect(),
            lines: asked
                .map(|id| {
                    let now = match was.store.page_of(id) {
                        Some(page) => {
                            let side = Side::new(&pages[page]);
                            let block = Box::new(side.by_id[id].clone());
                            if page == f {
                                LineNow::Here(block)
                            } else {
                                let page = was.store.pages[page].page.clone();
                                LineNow::Elsewhere { page, block }
                            }
                        }
                        None if !file.no_version
                            && (file.base.holds(id) || file.marks.contains_key(id))
                            && was.store.deleted.contains(id) =>
                        {
                            LineNow::Deleted
                        }
                        None => LineNow::NotHeld,
                    };
                    (id.clone(), now)
                })
                .collect(),
            version: StoreVersion(String::new()),
            holds: Vec::new(),
            has_shares: false,
            older_than_known: false,
        };
        let mut others: Vec<usize> = (0..N).filter(|g| *g != f).collect();
        // The files that show a line of this one come last.
        others.sort_by_key(|g| {
            (was.files[*g].text.lines.iter()).any(|l| file.text.get(&l.id).is_some())
        });
        let nothing = BTreeSet::new();
        let whole_bases = was.files.each_ref().map(|file| file.base.stored());
        let holders: Vec<Holder<'_>> = (others.into_iter())
            .map(|g| Holder {
                file: &keys[g],
                page: &was.files[g].text.page,
                now: if was.files[g].refused {
                    HolderNow::Unread(&names[g])
                } else if was.files[g].row.is_some() && !was.files[g].there {
                    HolderNow::Text(Side::new(&none))
                } else {
                    HolderNow::Text(Side::new(&texts[g]))
                },
                base: Side::new(&bases[g]),
                whole_base: &whole_bases[g],
                open: Side::new(&none),
                taken_out: &nothing,
                silent: false,
                marks: &was.files[g].marks,
                in_doubt: was.files[g].tried,
                by_user: was.files[g].saved && !was.files[g].tried,
                sync: SyncNow::InStore,
            })
            .collect();
        let of_rows: Vec<(usize, &Marks, Vec<StoredBlock>)> = (was.files.iter().enumerate())
            .filter(|(g, _)| *g != f)
            .filter_map(|(g, file)| {
                let (base, marks) = file.row.as_ref()?;
                Some((g, marks, last_sync(&base.stored(), marks)))
            })
            .collect();
        let rows: Vec<Holder<'_>> = (of_rows.iter())
            .map(|(g, marks, base)| {
                Holder::without_file(&keys[*g], &was.files[*g].text.page, base, marks)
            })
            .collect();
        let between = Between {
            moved_off: &[],
            whole_base: &whole_bases[f],
            shown_store: &|_| None,
            is_layout: &|_| false,
            stays: &|_| false,
            cut_under_write: &|_, _| false,
            file: &keys[f],
            page: &file.text.page,
            text: Side::new(&texts[f]),
            base: Side::new(&bases[f]),
            open: Side::new(&none),
            marks: &file.marks,
            in_doubt: file.tried,
            stopped: file.tried,
            by_user: file.saved && !file.tried,
            holders: &holders,
            rows: &rows,
            slots: &slots,
            view: &view,
            hidden: &BTreeMap::new(),
            written: &[],
            waited: file.waited,
        };
        let fates = fates(&between);
        let put_back = (fates.iter()).filter(|(_, fate)| **fate == Fate::PutBack);
        let put_back: Vec<LineId> = put_back.map(|(id, _)| id.clone()).collect();
        for fate in fates.values() {
            *self.fates.entry(name_of(fate)).or_default() += 1;
        }
        let around = around_moves(&between, &fates);
        let job = Job {
            f,
            was: &was,
            between: &between,
            fates: &fates,
            sim: was.store.clone(),
            writes: Vec::new(),
            expects: Vec::new(),
            kept: BTreeSet::new(),
            noted: BTreeSet::new(),
            stays: BTreeSet::new(),
            renamed: BTreeMap::new(),
        }
        .run(&around);
        let deleted: BTreeSet<LineId> = (job.sim.deleted.difference(&was.store.deleted))
            .cloned()
            .collect();
        let of = |key: &FileKey| keys.iter().position(|k| k == key).expect("a file");
        let unmarked = self.now.files.clone();
        for (key, ids) in forgotten(&view, &deleted, &holders) {
            let marks = ids.into_iter().map(|id| (id, LineMark::Copy));
            self.now.files[of(key)].marks.extend(marks);
        }
        let forget_rows = planted_faults::fault!(
            "holon-file-sync::a-page-without-a-file-does-not-hear-that-its-line-was-deleted",
            forgotten(&view, &deleted, &rows),
            BTreeMap::new()
        );
        for (key, ids) in forget_rows {
            let (_, marks) = self.now.files[of(key)].row.as_mut().expect("it was there");
            marks.extend(ids.into_iter().map(|id| (id, LineMark::Copy)));
        }
        if let Some((_, marks)) = &mut self.now.files[f].row {
            let own = Holder::without_file(&keys[f], &file.text.page, &bases[f], &file.marks);
            let own = forgotten_by_own_row(&view, &deleted, &own);
            marks.extend((own.into_values().flatten()).map(|id| (id, LineMark::Copy)));
        }
        let told_others = told_others(&between, &holders, &fates, &around.along);
        // Each row has the key of its own file here.
        let rows_learn: Vec<(usize, Marks)> = planted_faults::fault!(
            "holon-file-sync::a-page-without-a-file-does-not-hear-that-its-line-went-to-another-file",
            (rows.iter())
                .flat_map(|row| {
                    let row = std::slice::from_ref(row);
                    super::told_others(&between, row, &fates, &around.along)
                })
                .map(|(key, marks)| (of(key), marks))
                .collect(),
            Vec::new()
        );
        for (g, marks) in &rows_learn {
            let (_, of_row) = self.now.files[*g].row.as_mut().expect("it was there");
            let went = marks.iter().filter(|(_, mark)| **mark == LineMark::Copy);
            of_row.extend(planted_faults::fault!(
                "holon-file-sync::a-page-without-a-file-hears-of-a-line-that-went-only-after-the-store-change",
                went.map(|(id, mark)| (id.clone(), mark.clone())).collect(),
                Marks::new()
            ));
        }
        let place_stood: Vec<LineId> = (around.notes.iter())
            .filter(|note| {
                let what = Overruled::Place;
                matches!(note, LineNote::Overruled { what: of, .. } if *of == what)
            })
            .map(line_of)
            .collect();
        let told: Vec<LineId> = around.notes.iter().map(line_of).chain(put_back).collect();
        let change = store_change(&view, around, job.writes, job.expects);
        if let Until::Beside(what) = end {
            self.holon(what);
        }
        let mut store = self.now.store.clone();
        let stale = !(change.expects.iter()).all(|(_, expect)| store.meets(expect));
        let applied = change.writes.iter().try_for_each(|w| store.apply(w));
        if let Until::Beside(_) = end {
            if stale || applied.is_err() {
                if marks_of_a_refused_change_go() {
                    self.now.files = unmarked;
                }
                self.person.only_looked.extend(looked);
                return;
            }
        } else {
            assert!(
                !stale,
                "the core expects what the store never had: {change:?}"
            );
            applied.unwrap_or_else(|e| panic!("{e}: {change:?}"));
            assert_eq!(store, job.sim, "the order of the writes: {change:?}");
        }
        self.person.read.extend(looked);
        self.now.store = store;
        let now = &self.now.store;
        (self.person.taken_off).retain(|id| now.line(id).is_none());
        let of_gone = |kept: &&String| {
            (self.person.went.iter()).any(|((_, id), was)| {
                was == *kept && file.text.get(id).is_some_and(|now| now.text != *was)
            })
        };
        let of_gone: Vec<String> = job.kept.iter().filter(of_gone).cloned().collect();
        self.person.kept_of_gone.extend(of_gone);
        self.now.kept.extend(job.kept);
        self.now.noted.extend(job.noted);
        self.now.stays.extend(job.stays);
        for id in told {
            *self.told.entry(id).or_default() += 1;
        }
        for id in place_stood {
            *self.place_stood.entry(id).or_default() += 1;
        }
        (self.copies).extend(
            job.renamed
                .iter()
                .map(|(id, own)| (own.clone(), id.clone())),
        );
        if let Until::Stopped = end {
            self.person.stopped = true;
            for (key, marks) in &told_others {
                let lines = marks.keys().map(|id| (of(key), id.clone()));
                self.person.unmarked.extend(lines);
            }
            for (g, marks) in &rows_learn {
                let left = marks.iter().filter(|(_, mark)| **mark != LineMark::Copy);
                let lines = left.map(|(id, _)| (*g, id.clone()));
                self.person.unmarked.extend(lines);
            }
            for (g, file) in was.files.iter().enumerate() {
                let changed = |id: &LineId| {
                    let seen = |store: &Store| store.line(id).cloned();
                    seen(&was.store) != seen(&self.now.store)
                };
                let base = file.row.as_ref().map_or(&file.base, |(base, _)| base);
                // Its row is marked before the store change.
                let went = |id: &LineId| {
                    (rows_learn.iter())
                        .any(|(of, marks)| *of == g && marks.get(id) == Some(&LineMark::Copy))
                };
                let lines = (base.lines.iter()).filter(|l| changed(&l.id) && !went(&l.id));
                self.person
                    .unmarked
                    .extend(lines.map(|l| (g, l.id.clone())));
            }
            self.now.files[f].tried = true;
            let arrived =
                |id: &LineId| !file.in_last_sync(id) && self.now.store.page_of(id) == Some(f);
            let new =
                (file.text.lines.iter()).filter(|l| !file.base.holds(&l.id) || arrived(&l.id));
            let copies = job.renamed.iter().flat_map(|(id, own)| [id, own]);
            let brought = new.map(|l| &l.id).chain(copies);
            self.person
                .brought
                .extend(brought.map(|id| (f, id.clone())));
            return;
        }
        for (key, marks) in told_others {
            self.now.files[of(key)].marks.extend(marks);
        }
        for (g, marks) in rows_learn {
            let (_, of_row) = self.now.files[g].row.as_mut().expect("it was there");
            of_row.extend(marks);
        }
        let cut_beside_new = file.marks.iter().filter(|(id, mark)| {
            let new = |page: usize| page != f && was.files[page].text.holds(id);
            matches!(mark, LineMark::Waits { was: None, .. })
                && !file.text.holds(id)
                && (was.store.page_of(id))
                    .is_some_and(|page| new(page) && was.files[page].in_last_sync(id))
        });
        (self.person.cut_beside_new).extend(cut_beside_new.map(|(id, _)| id.clone()));
        let mut new = file.text.clone();
        for l in &mut new.lines {
            for id in [&mut l.id, &mut l.parent] {
                if let Some(own) = job.renamed.get(id) {
                    *id = own.clone();
                }
            }
        }
        let marks: Marks = fates
            .iter()
            .filter(|(id, _)| !job.renamed.contains_key(*id))
            .filter_map(|(id, fate)| Some((id.clone(), fate.mark(file.marks.get(id))?)))
            .collect();
        if new != file.text {
            let old = (file.text.clone(), waiting_copies(&marks));
            self.now.slots.push(old);
        }
        let file = &mut self.now.files[f];
        file.saved = new == file.text && (file.saved || new != file.base);
        file.text = new.clone();
        file.base = new;
        file.marks = marks;
        file.waited = Duration::ZERO;
        file.tried = false;
        file.no_version = false;
        let new_file = file.row.take().is_some();
        let shown = file.text.clone();
        self.person.brought.retain(|(of, _)| *of != f);
        self.person.unmarked.retain(|(of, _)| *of != f);
        (self.person.went).retain(|(of, id), _| *of != f || !new_file && !shown.holds(id));
    }

    /// Then no take-in runs: Holon writes the page into a new file.
    fn no_file(&self, f: usize) -> bool {
        !self.now.files[f].there
    }

    fn gone_to_pastes(&self, f: usize) -> Marks {
        let State { store, files, .. } = &self.now;
        let key = FileKey::parse("other.org").unwrap();
        let texts = files.each_ref().map(|file| file.text.stored());
        let names = (files.each_ref()).map(|file| file.marks.keys().cloned().collect());
        let holders: Vec<Holder<'_>> = (0..N)
            .filter(|g| *g != f)
            .map(|g| Holder {
                file: &key,
                page: &files[g].text.page,
                now: if files[g].refused {
                    HolderNow::Unread(&names[g])
                } else {
                    HolderNow::Text(Side::new(&texts[g]))
                },
                base: Side::new(&[]),
                whole_base: &[],
                open: Side::new(&[]),
                taken_out: const { &BTreeSet::new() },
                silent: false,
                marks: &files[g].marks,
                in_doubt: files[g].tried,
                by_user: files[g].saved && !files[g].tried,
                sync: SyncNow::InStore,
            })
            .collect();
        let (base, marks) = files[f].row.as_ref().expect("a file that went");
        let base = last_sync(&base.stored(), marks);
        gone_to_pastes(&store.pages[f].stored(), &Side::new(&base), marks, &holders)
    }

    /// The page goes into its file, when no save of the file waits.
    fn write(&mut self, f: usize) {
        if !self.now.files[f].refused && self.no_file(f) {
            self.now.files[f].marks = self.gone_to_pastes(f);
        }
        let State { store, files, .. } = &self.now;
        let file = &files[f];
        let page = &store.pages[f];
        let undecided = file
            .marks
            .keys()
            .any(|id| file.text.get(id).is_some() && store.page_of(id).is_none_or(|p| p == f));
        let moved_back = file.marks.iter().any(|(id, mark)| {
            *mark == LineMark::Copy
                && file.text.holds(id)
                && (store.page_of(id)).is_some_and(|on| {
                    let (base, marks) = (files[on].base.stored(), &files[on].marks);
                    on != f
                        && !files[on].refused
                        && !files[on].text.holds(id)
                        && synced(&Side::new(&base), marks, id).is_some()
                })
        });
        // The net takes a file in first after a take-in that was stopped.
        if file.refused || file.tried || file.text != file.base || undecided || moved_back {
            return;
        }
        let (blocks, text) = (page.stored(), file.text.stored());
        let shown = without_waiting(&blocks, &Side::new(&text), &file.marks);
        let mut new = Doc {
            page: page.page.clone(),
            lines: (shown[1..].iter())
                .map(|l| Line {
                    id: l.block.id.clone(),
                    parent: l.place.parent.clone(),
                    text: l.block.content.clone(),
                })
                .collect(),
        };
        for l in &file.text.lines {
            let Some(on) = store.page_of(&l.id).filter(|p| *p != f) else {
                continue;
            };
            let other = &files[on];
            let arrived = other.text.get(&l.id).is_some()
                && other.base.get(&l.id).is_some()
                && !other.marks.contains_key(&l.id);
            if arrived && !file.marks.contains_key(&l.id) {
                continue;
            }
            let mut parent = &l.parent;
            while !new.holds(parent) {
                parent = &file.text.get(parent).expect("a line above").parent;
            }
            let after = (file.text.lines.iter())
                .take_while(|o| o.id != l.id)
                .filter(|o| new.get(&o.id).is_some_and(|n| n.parent == *parent))
                .last()
                .map(|o| o.id.clone());
            let parent = parent.clone();
            new.put(vec![l.clone()], &Place { parent, after }).unwrap();
        }
        let marks = (file.marks.iter())
            .filter(|(id, mark)| {
                **mark != LineMark::Copy && (new.get(id).is_some() || page.holds(id))
            })
            .map(|(id, mark)| (id.clone(), mark.clone()))
            .collect();
        if new != file.text {
            let old = std::mem::replace(&mut self.now.files[f].text, new.clone());
            let copies = waiting_copies(&self.now.files[f].marks);
            self.now.slots.push((old, copies));
            self.now.files[f].saved = false;
        }
        let page = &self.now.store.pages[f];
        let written = |id: &LineId| new.holds(id) && page.holds(id);
        self.person.unwritten.retain(|id| !written(id));
        if self.no_file(f) {
            *self.fates.entry(WRITTEN_AGAIN).or_default() += 1;
        }
        let file = &mut self.now.files[f];
        file.base = new;
        file.marks = marks;
        file.row = None;
        file.no_version = false;
        file.there = true;
        self.person.without_record.remove(&f);
        // Holon left the others out, so the person saw none of them go.
        let shown = file.text.clone();
        (self.person.went).retain(|(of, id), _| *of != f || !shown.holds(id));
    }

    /// The line that this one is, or a copy of.
    fn original<'a>(&'a self, id: &'a LineId) -> &'a LineId {
        std::iter::successors(Some(id), |id| self.copies.get(*id))
            .last()
            .expect("the line itself")
    }

    fn end(&self) -> End {
        let lines = |f: usize| {
            let page = &self.now.store.pages[f];
            page.lines.iter().map(move |l| Stand {
                line: self.original(&l.id).clone(),
                page: f,
                copy: self.copies.contains_key(&l.id),
                text: l.text.clone(),
                parent: self.original(&l.parent).clone(),
            })
        };
        End {
            lines: (0..N).flat_map(lines).collect(),
            kept: self.now.kept.clone(),
            told: self.now.kept.union(&self.now.noted).cloned().collect(),
            place_stood: self.place_stood.clone(),
        }
    }

    /// Until nothing changes, also after a time.
    fn settle(&mut self, order: [usize; N], log: &mut String) -> Result<(), String> {
        for file in &mut self.now.files {
            file.refused = false;
        }
        let mut time_passed = false;
        for _ in 0..20 {
            let mut before = self.now.clone();
            // A take-in counts the time from zero again.
            before
                .files
                .iter_mut()
                .for_each(|f| f.waited = Duration::ZERO);
            for f in order {
                self.take(f, Until::Saved);
                self.write(f);
                *log += &format!("  settle {}\n{}", NAMES[f], self.show());
            }
            if self.now != before {
                time_passed = false;
            } else if time_passed {
                return Ok(());
            } else {
                self.step(Step::Time);
                time_passed = true;
            }
        }
        Err("it does not end".to_string())
    }

    /// The line stands below `parent` in a last sync, without the lines above
    /// it that the person cut: there Holon moved nothing. `left`: without those
    /// that are on another page now too.
    fn stood_below(&self, id: &LineId, parent: &LineId, left: bool) -> bool {
        self.now.files.iter().enumerate().any(|(f, file)| {
            let went = |id: &LineId| {
                !file.text.holds(id)
                    || left && self.now.store.page_of(id).is_some_and(|page| page != f)
            };
            let up = |id: &LineId| match file.last().1.get(id) {
                Some(LineMark::Waits { was: Some(was), .. }) => Some(&was.place.parent),
                _ => file.last().0.get(id).map(|l| &l.parent),
            };
            std::iter::successors(up(id), |cut| went(cut).then(|| up(cut)).flatten()).last()
                == Some(parent)
        })
    }

    /// A note names the line, or the one that Holon moved it with.
    fn told_of(&self, id: &LineId, begin: &World) -> bool {
        if self.now.stays.contains(id) || self.told.contains_key(id) {
            return true;
        }
        let Some(line) = begin.now.store.line(id) else {
            return false;
        };
        let went_along = begin.now.files.iter().any(|f| {
            let was = match f.last().1.get(id) {
                Some(LineMark::Waits { was: Some(was), .. }) => Some(&was.place.parent),
                _ => f.last().0.get(id).map(|l| &l.parent),
            };
            was == Some(&line.parent)
        });
        went_along && self.told_of(&line.parent, begin)
    }

    /// The person cut the line and the one above it from the file of its page,
    /// a take-in saw that, and Holon changed neither its word nor what it
    /// stands below: it goes, also when Holon moved the line above it.
    fn goes_with_the_cut(&self, id: &LineId) -> bool {
        let State { store, files, .. } = &self.now;
        let (Some(page), Some(held)) = (store.page_of(id), store.line(id)) else {
            return false;
        };
        let cut = |id: &LineId| match files[page].last().1.get(id) {
            Some(LineMark::Waits {
                was: Some(was),
                with_file: false,
                ..
            }) => Some(was),
            _ => None,
        };
        !files.iter().any(|f| f.text.holds(id))
            && cut(&held.parent).is_some()
            && cut(id).is_some_and(|was| {
                was.place.parent == held.parent && was.block.content == held.text
            })
    }

    /// What each read order must do. `begin`: the world before the last
    /// take-ins. Gives the exceptions that it needed.
    fn check(&self, begin: &World, took: bool) -> Result<BTreeSet<&'static str>, String> {
        // Where a file has lines of its own beside these, their places are
        // free.
        let unseen: BTreeSet<(usize, LineId)> = (begin.unseen_lines().into_iter())
            .filter(|(f, _)| !begin.now.files[*f].text.lines.is_empty())
            .map(|(f, line)| (f, line.id))
            .collect();
        let (at_start, begin) = (begin, &begin.as_seen());
        let State {
            store,
            files,
            kept,
            noted,
            stays,
            ..
        } = &self.now;
        let person = &self.person;
        let mut used = BTreeSet::new();
        for text in &person.typed {
            let stands = (store.pages.iter()).any(|p| p.lines.iter().any(|l| l.text == *text));
            let told = person.old.contains(text) && noted.contains(text);
            let copy_edited = begin.now.files.iter().enumerate().any(|(f, file)| {
                let was = file.last().0.lines.iter().find(|l| l.text == *text);
                was.is_some_and(|was| {
                    begin.person.unmarked.contains(&(f, was.id.clone()))
                        && store.line(&was.id).is_some_and(|l| {
                            let now = match file.text.get(&was.id) {
                                Some(now) => Some(&now.text),
                                None => begin.person.cut.get(&was.id),
                            };
                            // An edit of the person, also when it was cut
                            // since.
                            now == Some(&l.text) && person.by_holon.get(&l.text) == Some(&false)
                        })
                })
            });
            // The paste was one more copy until the person cut the line in the
            // file of its page. Now it is the line, which the person edited in
            // an older file: that text wins. A line that went with its whole
            // file was not cut: the paste can be a copy, and the old text
            // stays.
            let edited_line = (begin.now.files.iter()).any(|file| {
                (file.last().0.lines.iter().filter(|l| l.text == *text)).any(|was| {
                    let now = file.text.get(&was.id).map(|l| &l.text);
                    begin.person.cut.contains_key(&was.id)
                        && !begin.person.went.keys().any(|(_, id)| *id == was.id)
                        && begin.person.pasted.iter().any(|(_, line)| *line == was.id)
                        && now.is_some_and(|now| person.by_holon.get(now) == Some(&false))
                        && store.line(&was.id).map(|l| &l.text) == now
                })
            });
            if !stands && !kept.contains(text) && !told && person.unseen.contains(text) {
                used.insert(UNSEEN_PASTE);
            }
            let gone = person.gone.contains(text) && person.pasted_back.contains(text);
            if !stands && !kept.contains(text) && !told && gone {
                used.insert(PASTED_BACK);
            }
            if !stands && !kept.contains(text) && !person.gone.contains(text) && !told {
                if copy_edited {
                    used.insert(TEXT_AFTER_STOP);
                    continue;
                }
                if edited_line {
                    used.insert(TEXT_OF_PASTE);
                    continue;
                }
                return Err(format!("LOST: the text {text}"));
            }
        }
        for line in begin.now.files.iter().flat_map(|f| &f.text.lines) {
            if store.line(&line.id).is_none() && !person.deleted.contains(&line.id) {
                if at_start.goes_with_the_cut(&line.id) {
                    used.insert(BELOW_A_MOVED_CUT);
                    continue;
                }
                return Err(format!("LOST: the line {}", line.id.id()));
            }
        }
        for line in store.pages.iter().flat_map(|p| &p.lines) {
            let id = self.original(&line.id);
            let shown = |text: &str| begin.shown_somewhere(text);
            let held = begin.now.store.line(id);
            let in_a_file = (begin.now.files.iter()).any(|f| f.text.get(id).is_some());
            if held.is_none() && !in_a_file {
                return Err(format!("NEW: nobody had the line {}", id.id()));
            }
            let page = held.map(|_| &begin.now.files[begin.now.store.page_of(id).unwrap()]);
            let no_file = (at_start.now.files.iter()).all(|f| f.text.get(id).is_none());
            let cut = no_file && at_start.now.files.iter().any(|f| f.had(id));
            if cut && !self.told_of(id, begin) {
                let page_of = |world: &World, id: &LineId| world.now.store.page_of(id);
                let up = |world: &World| world.now.store.line(id).map(|l| l.parent.clone());
                // An unseen line of a page without a file goes with the one
                // above it.
                let along = at_start.unseen_lines().iter().any(|(_, l)| l.id == *id)
                    && up(self) == up(begin)
                    && up(self).is_some_and(|up| page_of(self, &up) == page_of(self, id));
                let stays = in_a_file && (page_of(self, id) == page_of(begin, id) || along);
                used.insert(if stays {
                    STANDS_AGAIN
                } else if person.comes_back.contains(id) {
                    CUT_AFTER_STOP
                } else if person.cut_beside_new.contains(id) {
                    CUT_BESIDE_NEW
                } else {
                    return Err(format!("BACK: the line {} without a note", id.id()));
                });
            }
            let edited = page.is_some_and(|f| {
                !f.tried
                    && !f.last().1.contains_key(id)
                    && f.last().0.get(id).is_some_and(|b| b.text == line.text)
                    && f.text.get(id).is_some_and(|l| l.text != line.text)
            });
            let known = held.is_some_and(|l| l.text == line.text);
            if !shown(&line.text) && (!known || edited) {
                return Err(format!("BACK: the text {}", line.text));
            }
        }
        for (f, file) in files.iter().enumerate() {
            if file.text != store.pages[f] {
                return Err(format!("APART: file and page {} at rest", NAMES[f]));
            }
            if !file.marks.is_empty() {
                return Err(format!("WAITS: a mark in {} at rest", NAMES[f]));
            }
        }
        for (id, parent) in &person.put {
            let now = store.line(id).map(|l| &l.parent);
            let page = |store: &Store, id| store.page_of(id);
            // The person took the line above it to another file.
            let stays = page(store, id) == page(&begin.now.store, id);
            let left_now = stays && page(store, parent) != page(&begin.now.store, parent);
            if now == Some(parent) || left_now || begin.stood_below(id, parent, false) {
                continue;
            }
            if stays && page(store, parent) != page(store, id)
                || now.is_none() && begin.stood_below(id, parent, true)
            {
                used.insert(LEFT_BEFORE);
                continue;
            }
            if stays && now.is_some() && person.left_behind.get(id) == now {
                used.insert(BACK_BELOW);
                continue;
            }
            let to = begin.now.store.page_of(id);
            let on = page(store, id);
            if on != to && on.is_some_and(|on| begin.now.lost_beside(id) == Some(on)) {
                continue;
            }
            if begin.now.back_at_its_place(id) {
                used.insert(BACK_AT_ITS_PLACE);
                continue;
            }
            if !begin.person.unmarked.iter().any(|(_, line)| line == id) {
                return Err(format!(
                    "UNDONE: Holon put {} below {}, and it is below {now:?}",
                    id.id(),
                    parent.id()
                ));
            }
            used.insert(MOVE_AFTER_STOP);
        }
        for l in begin.now.store.pages.iter().flat_map(|p| &p.lines) {
            let back = begin.now.lost_beside(&l.id);
            if back.is_none() || person.pasted.iter().any(|(_, line)| *line == l.id) {
                continue;
            }
            // Holon put it below this line, and there it is still.
            let went_along = store.line(&l.id).is_some_and(|now| now.parent == l.parent);
            if store.page_of(&l.id) == back && !went_along {
                if !self.told_of(&l.id, begin) {
                    return Err(format!("SILENT: {} goes back without a note", l.id.id()));
                }
                used.insert(BACK_TO_OTHER_FILE);
            }
            let notes = |world: &World| world.told.get(&l.id).copied().unwrap_or(0);
            if notes(self) > notes(begin) + 1 {
                return Err(format!("NOTES: more than one for {}", l.id.id()));
            }
        }
        let notes = kept.len() + noted.len() + stays.len() + self.told.len();
        if notes > 0 && notes == kept.len() && kept.is_subset(&person.kept_of_gone) {
            used.insert(KEPT_OF_GONE);
        } else if !person.used_holon && !person.doubled && !person.stopped && notes > 0 {
            return Err(format!(
                "NEEDLESS: kept {kept:?} noted {noted:?} stays {stays:?} told {:?}",
                self.told
            ));
        }
        // A line that went to the file that shows it is no unseen one of the
        // page that it left.
        let mut shown = begin.now.files.each_ref().map(|f| f.text.clone());
        for (f, line) in at_start.unseen_lines() {
            let went = store
                .page_of(&line.id)
                .is_some_and(|to| to != f && at_start.now.files[to].text.holds(&line.id));
            if went {
                shown[f].cut_alone(&line.id);
            }
        }
        let twice = (0..N)
            .any(|f| (shown[f].lines.iter()).any(|l| (f + 1..N).any(|g| shown[g].holds(&l.id))));
        if !person.used_holon && !twice {
            let back = begin.come_back();
            // An unseen line went to another page with the one above it.
            let along: BTreeSet<LineId> = (at_start.unseen_lines().into_iter())
                .filter(|(f, line)| {
                    let on = |store: &Store| store.page_of(&line.parent);
                    let now = store.line(&line.id).map(|l| &l.parent);
                    on(store) != Some(*f)
                        && now == Some(&line.parent)
                        && on(store) == store.page_of(&line.id)
                })
                .map(|(_, line)| line.id)
                .collect();
            // The last sync of the file has the line still, so the paste looks
            // like a line that Holon moved to the page without a file.
            let looks_moved: BTreeSet<LineId> = (begin.person.unmarked.iter())
                .filter(|(f, id)| {
                    let on = begin.now.store.page_of(id);
                    begin.now.files[*f].text.holds(id)
                        && on.is_some_and(|on| {
                            on != *f && at_start.person.without_record.contains(&on)
                        })
                        && store.page_of(id) == on
                })
                .map(|(_, id)| id.clone())
                .collect();
            if !looks_moved.is_empty() {
                used.insert(PASTE_AFTER_STOP);
            }
            for (f, (page, file)) in store.pages.iter().zip(&shown).enumerate() {
                let ids = |doc: &Doc, after_stop: bool| -> BTreeSet<LineId> {
                    (doc.lines.iter().map(|l| &l.id))
                        .filter(|id| after_stop || !back.contains(self.original(id)))
                        .filter(|id| !along.contains(*id) && !looks_moved.contains(*id))
                        .cloned()
                        .collect()
                };
                if ids(page, false) != ids(file, false) {
                    return Err(format!("OTHER LINES than in the file: {}", page.page.id()));
                }
                // It stands somewhere, as each line of a file does.
                if ids(page, true) != ids(file, true) {
                    used.insert(CUT_AFTER_STOP);
                }
                let shape = |doc: &Doc| -> Vec<(LineId, LineId)> {
                    (doc.lines.iter())
                        .filter(|l| !unseen.contains(&(f, l.id.clone())))
                        .filter(|l| !along.contains(&l.id) && !looks_moved.contains(&l.id))
                        .map(|l| (l.id.clone(), l.parent.clone()))
                        .collect()
                };
                if !took && shape(page) != shape(file) {
                    return Err(format!("OTHER PLACES than in the file: {}", page.page.id()));
                }
            }
        }
        Ok(used)
    }
}

impl State {
    /// Holon put the line where the last sync of a stopped take-in has it.
    fn back_at_its_place(&self, id: &LineId) -> bool {
        let place = |doc: &Doc| doc.get(id).map(|_| doc.place(id));
        self.store.page_of(id).is_some_and(|f| {
            let file = &self.files[f];
            file.tried
                && file.marks.get(id) == Some(&LineMark::Copy)
                && place(&file.base) == place(&self.store.pages[f])
        })
    }

    /// The file of the page of the line had it at its last sync, also as a copy
    /// that waited, and lacks it now; this other one has it since its last
    /// sync.
    fn lost_beside(&self, id: &LineId) -> Option<usize> {
        let page = self.store.page_of(id)?;
        let shows = |f: usize| self.files[f].text.holds(id);
        let cut = self.files[page].had(id)
            && self.files[page].last().1.get(id) != Some(&LineMark::Copy)
            && !shows(page);
        let known = |f: &usize| self.files[*f].in_last_sync(id) && shows(*f);
        cut.then(|| (0..N).find(known))?
    }
}

impl World {
    fn two_moves(&self) -> BTreeSet<LineId> {
        let State { store, files, .. } = &self.now;
        let acted = |id: &LineId| {
            (files.iter()).any(|f| f.text.holds(id) != (f.in_last_sync(id) || f.had(id)))
        };
        (self.person.moved.iter())
            .filter(|id| {
                let Some(page) = store.page_of(id) else {
                    return false;
                };
                let docs = files.iter().map(|f| &f.text).chain([&store.pages[page]]);
                !files[page].in_last_sync(id)
                    && (acted(id) || docs.flat_map(|doc| doc.above(id)).any(|up| acted(&up)))
            })
            .cloned()
            .collect()
    }

    fn known(&self, ends: &[End]) -> Begin {
        let page_gone = (self.unseen_lines().into_iter().map(|(_, line)| line.id))
            .filter(|id| {
                let mut shown = self.now.files.iter().filter(|f| f.text.holds(id));
                shown.clone().next().is_some()
                    && shown.all(|f| !f.had(id) || f.last().1.get(id) == Some(&LineMark::Copy))
            })
            .collect();
        let seen = self.as_seen();
        let State { store, files, .. } = &seen.now;
        let person = &seen.person;
        let unmarked = person.unmarked.iter().map(|(_, line)| line);
        let pasted_again: BTreeSet<LineId> = (person.pastes.iter())
            .filter(|(_, n)| **n > 1)
            .map(|(line, _)| line.clone())
            .collect();
        let only_looked =
            |text: &String| person.only_looked.contains(text) && !person.read.contains(text);
        let lines = store.pages.iter().flat_map(|p| &p.lines);
        let above_holon =
            (store.pages.iter()).flat_map(|p| person.in_holon.iter().flat_map(|id| p.above(id)));
        Begin {
            old: person.own_old.clone(),
            only_looked: (person.cut.iter())
                .filter(|(_, text)| only_looked(text))
                .map(|(id, _)| id.clone())
                .collect(),
            replaced: person.old.difference(&person.own_old).cloned().collect(),
            page_gone,
            free: (seen.come_back().into_iter())
                .chain(unmarked.cloned())
                .collect(),
            double: &pasted_again | &person.in_holon,
            pasted_again,
            double_around: (person.around_holon.iter().cloned())
                .chain(above_holon)
                .collect(),
            below_cut: (store.pages.iter())
                .flat_map(|page| {
                    let cut = |id: &LineId| files.iter().any(|f| f.had(id) && !f.text.holds(id));
                    (page.lines.iter())
                        .filter(move |l| page.above(&l.parent).iter().any(cut))
                        .map(|l| l.id.clone())
                })
                .collect(),
            below_pasted: (store.pages.iter().zip(&self.now.files))
                .flat_map(|(page, own)| {
                    let pasted = |id: &LineId| {
                        person.cut.contains_key(id)
                            && !own.text.holds(id)
                            && self.now.files.iter().any(|f| f.text.holds(id))
                    };
                    (page.lines.iter())
                        .filter(|l| person.in_holon.contains(&l.id))
                        .filter(move |l| page.above(&l.parent).iter().any(pasted))
                        .map(|l| l.id.clone())
                })
                .collect(),
            child_of_pasted: (store.pages.iter().zip(&self.now.files))
                .flat_map(|(page, own)| {
                    let shown = |id: &LineId| self.now.files.iter().any(|f| f.text.holds(id));
                    let pasted = move |id: &LineId| !own.text.holds(id) && shown(id);
                    (page.lines.iter())
                        .filter(move |l| !shown(&l.id))
                        .filter(move |l| page.above(&l.parent).iter().any(pasted))
                        .map(|l| l.id.clone())
                })
                .collect(),
            cut: (files.iter().flat_map(File::synced))
                .filter(|(id, _)| files.iter().all(|f| f.text.get(id).is_none()))
                .map(|(id, _)| {
                    let text = &person.cut[id];
                    let synced = (files.iter().flat_map(File::synced)).any(|l| l == (id, text));
                    let read = person.read.contains(text);
                    (id.clone(), (read && !synced).then(|| text.clone()))
                })
                .collect(),
            parents: lines.map(|l| (l.id.clone(), l.parent.clone())).collect(),
            everywhere: (ends.iter())
                .map(|end| end.lines.iter().map(|s| s.text.clone()).collect())
                .reduce(|all: BTreeSet<String>, end| &all & &end)
                .unwrap_or_default(),
            two_moves: self.two_moves(),
        }
    }
}

fn line_of(note: &LineNote) -> LineId {
    match note {
        LineNote::PutBack { line, .. } | LineNote::Overruled { line, .. } => line.clone(),
        LineNote::OldTitle { .. } => panic!("no file has a new name"),
        LineNote::Lacking { .. } => panic!("a move names one line"),
        LineNote::MovedTo { .. } => panic!("there is one document"),
    }
}

fn set_text(id: &LineId, text: &str) -> BlockWrite {
    BlockWrite::SetField {
        block: id.clone(),
        field: BlockWriteField::Content,
        value: Some(Value::String(text.to_string())),
    }
}

/// The part of a take-in that the rules of one file give.
struct Job<'a> {
    f: usize,
    was: &'a State,
    between: &'a Between<'a>,
    fates: &'a BTreeMap<LineId, Fate<'a>>,
    /// The store after the writes so far.
    sim: Store,
    writes: Vec<BlockWrite>,
    expects: Vec<Expect>,
    kept: BTreeSet<String>,
    noted: BTreeSet<String>,
    stays: BTreeSet<LineId>,
    renamed: BTreeMap<LineId, LineId>,
}

impl Job<'_> {
    fn write(&mut self, write: BlockWrite) {
        (self.sim.apply(&write)).unwrap_or_else(|e| panic!("{e}: {write:?}"));
        self.writes.push(write);
    }

    fn run(mut self, around: &Around) -> Self {
        for write in &around.before {
            (self.sim.apply(write)).unwrap_or_else(|e| panic!("{e}: {around:?}"));
        }
        let (was, f) = (self.was, self.f);
        let File {
            text,
            tried,
            no_version,
            ..
        } = &was.files[f];
        let page = &was.store.pages[f];
        let marks: Marks = (self.fates.iter())
            .filter(|(_, fate)| !matches!(fate, Fate::OwnLine { .. }))
            .filter_map(|(id, fate)| Some((id.clone(), fate.mark(self.between.marks.get(id))?)))
            .collect();
        let blocks = page.stored();
        // A line that waits is on its way out.
        let shown = without_waiting(&blocks, &self.between.text, &marks);
        let shown = Side::new(&shown);
        let stored_page = Side::new(&blocks);
        let out: BTreeSet<&LineId> = (page.lines.iter().map(|l| &l.id))
            .filter(|id| !shown.has(id))
            .collect();
        let old = in_store(&self.between.base, self.between.marks, self.fates);
        let old = without(&Side::new(&old), &out);
        let old = Side::new(&old);
        let copied = copied(self.between);
        let mut last: BTreeMap<LineId, LineId> = BTreeMap::new();
        for l in &text.lines {
            let id = &l.id;
            let stored_line = self.between.text.by_id[id];
            let own_base = synced(&self.between.base, self.between.marks, id);
            let place = {
                let mut parent = &l.parent;
                loop {
                    let own = self.renamed.get(parent).unwrap_or(parent);
                    if self.sim.pages[f].holds(own) {
                        let (parent, after) = (own.clone(), last.get(own).cloned());
                        break Place { parent, after };
                    }
                    parent = &text.get(parent).expect("a line above").parent;
                }
            };
            let fate = self.fates.get(id);
            let base_line = match fate {
                None => self.between.base.by_id.get(id).copied(),
                Some(Fate::OwnFile { base }) => *base,
                Some(Fate::CopyWaits { .. } | Fate::WaitsForUnread { .. }) => continue,
                Some(Fate::OwnLine { id: own }) if was.store.line(own).is_some() => {
                    // A take-in that was stopped made it.
                    let held = was.store.line(own).expect("checked above");
                    if held.text != l.text {
                        self.kept.insert(l.text.clone());
                    }
                    last.insert(held.parent.clone(), own.clone());
                    self.renamed.insert(id.clone(), own.clone());
                    continue;
                }
                Some(Fate::OwnLine { id: own }) => {
                    let block = Box::new(stored(own, place.clone(), &l.text));
                    self.expects.push(Expect::Absent(own.clone()));
                    let moved_from = None;
                    self.write(BlockWrite::Create { block, moved_from });
                    last.insert(place.parent, own.clone());
                    self.renamed.insert(id.clone(), own.clone());
                    continue;
                }
                Some(Fate::HolonMoved) => own_base,
                Some(Fate::MovedHere | Fate::CopyIsLine) => None,
                Some(Fate::PageBelowIt) => panic!("no page here stands below a line"),
                Some(fate @ (Fate::NotDeleted { .. } | Fate::PutBack)) => {
                    panic!("{fate:?} for a line that the file shows")
                }
            };
            let Some(held) = was.store.line(id) else {
                if *tried || *no_version || base_line.is_none_or(|b| b.block.content != l.text) {
                    let block = Box::new(stored(id, place.clone(), &l.text));
                    self.expects.push(Expect::Absent(id.clone()));
                    let moved_from = None;
                    self.write(BlockWrite::Create { block, moved_from });
                    last.insert(place.parent, id.clone());
                }
                continue;
            };
            let came = matches!(fate, Some(Fate::MovedHere | Fate::CopyIsLine));
            let block = stored(id, place.clone(), &held.text);
            let stands = if came {
                match pasted(stored_line, Some(&block), &copied) {
                    Pasted::Same(_) => Stands::Store,
                    Pasted::Old(_)
                        if old_text(self.between, self.fates, stored_line, &block)
                            == OldText::Kept =>
                    {
                        Stands::StoreKeepFile
                    }
                    Pasted::Old(_) => {
                        self.noted.insert(l.text.clone());
                        Stands::Store
                    }
                    Pasted::Edited(_)
                        if fate != Some(&Fate::CopyIsLine)
                            && (was.store.page_of(id)).is_some_and(|f| {
                                holon_moved_it_before_the_paste(
                                    self.between,
                                    id,
                                    &was.files[f].text.page,
                                )
                            })
                            && !has_all_of(stored_line, &block, self.between.is_layout) =>
                    {
                        Stands::FileKeepStore
                    }
                    Pasted::Edited(_) => Stands::File,
                    Pasted::BothChanged => Stands::StoreKeepFile,
                    Pasted::NoBase => Stands::FileKeepStore,
                }
            } else if fate == Some(&Fate::HolonMoved)
                && from_before_a_write(self.between, stored_line, &block)
            {
                if has_all_of(&block, stored_line, self.between.is_layout) {
                    self.noted.insert(l.text.clone());
                    Stands::Store
                } else {
                    Stands::StoreKeepFile
                }
            } else {
                let by_a_stop = fate == Some(&Fate::HolonMoved)
                    && from_a_stopped_take_in(self.between, &places(self.between.view), id);
                let base = match by_a_stop {
                    true => Some(held.text.as_str()),
                    false => base_line.map(|b| b.block.content.as_str()),
                };
                let stands = merge(&l.text, base, &held.text, *tried);
                if matches!(stands, Stands::File)
                    && fate == Some(&Fate::HolonMoved)
                    && moved_on(self.between, id)
                    && !has_all_of(stored_line, &block, self.between.is_layout)
                {
                    Stands::FileKeepStore
                } else {
                    stands
                }
            };
            let other_text = l.text != held.text;
            match stands {
                Stands::StoreKeepFile if other_text => drop(self.kept.insert(l.text.clone())),
                Stands::FileKeepStore if other_text => drop(self.kept.insert(held.text.clone())),
                _ => {}
            }
            if other_text && matches!(stands, Stands::File | Stands::FileKeepStore) {
                self.expects.push(Expect::Field {
                    block: id.clone(),
                    field: BlockWriteField::Content,
                    value: Some(Value::String(held.text.clone())),
                });
                self.write(set_text(id, &l.text));
            }
            if fate == Some(&Fate::HolonMoved) {
                if around.along.contains(id) {
                    let parent = self.sim.line(id).expect("it goes along").parent.clone();
                    last.insert(parent, id.clone());
                }
                continue;
            }
            // Holon put it on this page, so its place stands.
            let moves = if fate == Some(&Fate::CopyIsLine) {
                false
            } else if fate == Some(&Fate::MovedHere)
                || out.contains(&stored_page.by_id[id].place.parent)
                    && (own_base.is_none()
                        || taken_off(stored_line, own_base, stored_page.by_id[id]))
            {
                true
            } else if !changed_places(&self.between.text, &shown).contains(id) {
                false
            } else if base_line.is_some() && old.has(id) {
                changed_places(&self.between.text, &old).contains(id)
                    && !changed_places(&shown, &old).contains(id)
            } else {
                true
            };
            let sim_page = self.sim.page_of(id).expect("no arrival is deleted");
            let ring = (self.sim.pages[sim_page].section(id).iter()).any(|b| b.id == place.parent);
            if moves && !ring && self.sim.pages[sim_page].place(id) != place {
                if fate != Some(&Fate::MovedHere) {
                    self.expects.push(Expect::Place {
                        block: id.clone(),
                        place: page.place(id),
                    });
                }
                let block = id.clone();
                self.write(BlockWrite::Move { block, place });
            }
            // What stands below a line that waits comes up when that one goes.
            let up = |id: &LineId| self.sim.line(id).expect("it is there").parent.clone();
            let (mut at, mut parent) = (id.clone(), up(id));
            while marks.contains_key(&parent) && !text.holds(&parent) {
                let above = up(&parent);
                at = std::mem::replace(&mut parent, above);
            }
            last.insert(parent, at);
        }
        for fate in self.fates.values() {
            if let Fate::NotDeleted {
                in_doubt: true,
                was,
                ..
            } = fate
            {
                self.kept.insert(was.block.content.clone());
            }
        }
        self.delete_missing();
        for write in &around.after {
            (self.sim.apply(write)).unwrap_or_else(|e| panic!("{e}: {around:?}"));
        }
        self
    }

    fn delete_missing(&mut self) {
        let text = &self.was.files[self.f].text;
        let base = in_store(&self.between.base, self.between.marks, self.fates);
        let base = Side::new(&base);
        let unchanged = |id: &LineId| match self.fates.get(id) {
            Some(Fate::OwnFile { base: Some(was) }) if !text.holds(id) => {
                let parent = &base.by_id.get(id).unwrap_or(was).place.parent;
                (self.was.store.line(id))
                    .is_some_and(|s| s.text == was.block.content && s.parent == *parent)
            }
            _ => false,
        };
        let page = &self.sim.pages[self.f];
        let gone: Vec<LineId> = (page.lines.iter())
            .filter(|l| page.section(&l.id).iter().all(|b| unchanged(&b.id)))
            .map(|l| l.id.clone())
            .collect();
        let old = self.was.store.pages[self.f].stored();
        let cut = (self.fates.iter())
            .filter(|(id, fate)| matches!(fate, Fate::OwnFile { base: Some(_) }) && !text.holds(id))
            .map(|(id, _)| id);
        let stays = cut.filter(|id| page.holds(id) && !gone.contains(id));
        self.stays.extend(stays.cloned());
        for id in &gone {
            if self.sim.line(id).is_none() {
                continue;
            }
            self.expects.push(Expect::Subtree {
                blocks: section(&old, id),
                pages: Vec::new(),
            });
            self.write(BlockWrite::Delete(id.clone()));
        }
    }
}

/// A line of the store at rest.
#[derive(Debug, Clone, PartialEq)]
struct Stand {
    /// For a copy with an id of its own: the line that it was copied from.
    line: LineId,
    page: usize,
    copy: bool,
    text: String,
    parent: LineId,
}

/// The store at the end of one read order, page by page.
#[derive(Debug, Clone, PartialEq)]
struct End {
    lines: Vec<Stand>,
    kept: BTreeSet<String>,
    /// The texts that a kept copy or a note has.
    told: BTreeSet<String>,
    place_stood: BTreeMap<LineId, usize>,
}

/// What both orders begin with.
#[derive(Debug, Default)]
struct Begin {
    /// Texts that the side that wrote them replaced.
    old: BTreeSet<String>,
    /// Another file shows them, and the file of their page went with its
    /// record.
    page_gone: BTreeSet<LineId>,
    /// The other side put another text in their place.
    replaced: BTreeSet<String>,
    /// The lines that a stopped take-in changed.
    free: BTreeSet<LineId>,
    /// The lines that one order can have one time more.
    double: BTreeSet<LineId>,
    /// These too, for a change of Holon further up or down in the section.
    double_around: BTreeSet<LineId>,
    /// They stand in the store below a line that the person cut from a file.
    below_cut: BTreeSet<LineId>,
    /// Holon put them below a line that the person cut, and only other files
    /// than the one of its page show that line.
    below_pasted: BTreeSet<LineId>,
    /// CHILDOFPASTEDPARENT1987: they stand in the store below a line that only
    /// another file shows, and no file shows them.
    child_of_pasted: BTreeSet<LineId>,
    /// The person cut them, and no file shows them. With the text at the cut
    /// when a take-in saw it and no last sync has it.
    cut: BTreeMap<LineId, Option<String>>,
    /// Of these, the ones whose text only a refused take-in saw.
    only_looked: BTreeSet<LineId>,
    /// The parent of each line in the store.
    parents: BTreeMap<LineId, LineId>,
    /// The person pasted them more than once.
    pasted_again: BTreeSet<LineId>,
    /// The texts that stand in the files in each read order.
    everywhere: BTreeSet<String>,
    /// No file has the move of Holon yet, and no take-in saw that the person
    /// cut or pasted the line or one above it.
    two_moves: BTreeSet<LineId>,
}

const PLACES: &str = "orders: another place in the page";
const HOLDER: &str = "orders: another file has the line, and the first one its copy";
const ONE_MORE: &str = "orders: one more copy";
const STANDS_AGAIN: &str =
    "a line that went to another file stands there again, after that file went with its record";
const ONE_MORE_GONE: &str =
    "orders: a paste is the line, or one more copy, when the file of the page went with its record";
const ONE_MORE_AROUND: &str =
    "orders: one more copy, and Holon changed another line of the section";
const ONE_MORE_OLD: &str = "orders: one more copy, with the text that the other side replaced";
const ALONG: &str = "orders: a line that Holon put below a cut line goes with it or stays";
/// Open question: with which of the two does the line of Holon go?
const ALONG_PASTED: &str = "open question: a line that Holon put below a cut line, which another file shows, goes with it or stays";
const CHILD_OF_PASTED: &str =
    "orders: a line that no file shows with its pasted parent goes with it or stays";
const OTHER_TEXT: &str = "orders: another text, and nobody misses the one that is gone";
const OLDER_TEXT: &str = "orders: the older text, and the newer one in a kept copy";
const TEXT_IN_PASTE: &str = "orders: another text, and a second paste has the one that is gone";
const CUT_LINE: &str = "orders: a cut line is gone, or back with its note";
const CUT_LINE_LOOKED: &str =
    "orders: a cut line is gone, or back with its note, and only a refused take-in saw its text";
const AFTER_STOP: &str = "after a stop: the orders end differently";
const CUT_AFTER_STOP: &str = "after a stop: a cut line comes back";
const CUT_AFTER_STOP_TWICE: &str = "after a stop: a cut line comes back, beside its paste";
const TWICE_TOLD: &str =
    "a second paste stands beside its line, which Holon moved to it, with one note";
const EDIT_AFTER_STOP_TWICE: &str =
    "after a stop: an edited line that Holon moved stands one time more, beside its paste";
/// MOVEDBACKAFTERASTOP1987.
const BACK_AT_ITS_PLACE: &str =
    "after a stop: Holon moves a line back to exactly its old place, and that is undone";
const MOVE_AFTER_STOP: &str = "after a stop: a move of Holon is undone";
const BACK_TO_OTHER_FILE: &str =
    "a line goes back with a note: its file had it cut, an older one shows it";
const TEXT_AFTER_STOP: &str = "after a stop: an edit of a pasted copy goes onto the line";
const TEXT_OF_PASTE: &str =
    "a paste became the line, and an edit of the line in an older file goes onto it";
const UNSEEN_PASTE: &str = "a line pasted at its old place goes with a deletion in Holon";
const PASTED_BACK: &str = "a line pasted back at its old file changes with the line itself";
const LEFT_BEFORE: &str = "a place of Holon ended when the line above went to another file before";
const PASTE_AFTER_STOP: &str =
    "after a stop: a line pasted back at its old file stays on the page whose file went";
const CUT_BESIDE_NEW: &str =
    "a copy that waited is cut, and the new file of its line has it from Holon";
const BACK_BELOW: &str = "a place of Holon ended when the line above came back to the page";
const EDITED_ORIGINAL: &str =
    "a paste stands beside its line, which Holon moved to it and the person edited in its old file";
const KEPT_OF_GONE: &str = "a file went, and the old text of its edited paste is in a kept copy";
const TWO_MOVES: &str = "orders: a line stands where Holon moved it, or where the person pasted it";
const CASES: &str = "cases";
const WRITTEN_AGAIN: &str = "Holon writes a file again that went with its record";
const BELOW_A_MOVED_CUT: &str =
    "a cut line goes, and the one above it stays because Holon moved it";
const RESTORED_TWICE: &str =
    "an old file is back, and its line that went to another file stands two times";
const GONE: &str = "a file goes with its record";

impl End {
    fn of(&self, line: &LineId) -> Vec<&Stand> {
        self.lines.iter().filter(|s| s.line == *line).collect()
    }

    /// The lines that are the same number of times on this page of both.
    fn beside<'a>(&'a self, other: &End, page: usize) -> Vec<&'a Stand> {
        let count = |end: &End, line: &LineId| {
            let on_page = |s: &&Stand| s.page == page && s.line == *line;
            end.lines.iter().filter(on_page).count()
        };
        (self.lines.iter())
            .filter(|s| s.page == page && count(self, &s.line) == count(other, &s.line))
            .collect()
    }
}

/// `few` without the ones that `many` has too.
fn missing_in<T: PartialEq>(few: impl Iterator<Item = T>, many: impl Iterator<Item = T>) -> Vec<T> {
    let mut many: Vec<T> = many.collect();
    few.filter(|one| match many.iter().position(|o| o == one) {
        Some(at) => {
            many.swap_remove(at);
            false
        }
        None => true,
    })
    .collect()
}

/// In what two read orders differ; `Err`: in more than the read order may
/// decide.
fn differ(a: &End, b: &End, begin: &Begin) -> Result<BTreeSet<&'static str>, String> {
    let mut out = BTreeSet::new();
    let lines: BTreeSet<&LineId> = a.lines.iter().chain(&b.lines).map(|s| &s.line).collect();
    // Their id can be in another file.
    let mut swapped: BTreeSet<&LineId> = BTreeSet::new();
    let mut elsewhere: Vec<&LineId> = Vec::new();
    for line in lines {
        let (mut few, mut many) = (a.of(line), b.of(line));
        let (mut short, mut long) = (a, b);
        if few.len() > many.len() {
            std::mem::swap(&mut few, &mut many);
            std::mem::swap(&mut short, &mut long);
        }
        let seen = |stands: &[&Stand]| -> Vec<(usize, bool, String)> {
            let mut seen: Vec<_> = (stands.iter())
                .map(|s| (s.page, s.copy, s.text.clone()))
                .collect();
            seen.sort();
            seen
        };
        if seen(&few) == seen(&many) {
            continue;
        }
        if begin.free.contains(line) {
            out.insert(AFTER_STOP);
            swapped.insert(line);
            continue;
        }
        let cut = (begin.cut.get(line))
            .is_some_and(|text| text.as_ref().is_none_or(|text| short.kept.contains(text)));
        if few.is_empty() && many.len() == 1 && cut {
            out.insert(CUT_LINE);
            if begin.only_looked.contains(line) {
                out.insert(CUT_LINE_LOOKED);
            }
            swapped.insert(line);
            continue;
        }
        let more = many.len() - few.len();
        let page_gone = begin.page_gone.contains(line);
        let double = begin.double.contains(line) || page_gone;
        let around = begin.double_around.contains(line);
        if few.is_empty() || more > usize::from(double || around) {
            let (few, many) = (few.len(), many.len());
            return Err(format!(
                "ORDER: {} stands {few} times or {many} times",
                line.id()
            ));
        }
        let texts =
            |stands: &[&Stand]| -> Vec<String> { stands.iter().map(|s| s.text.clone()).collect() };
        let (texts_few, texts_many) = (texts(&few), texts(&many));
        let lacks = |end: &End, texts: &[String], others: &[String]| {
            missing_in(others.iter(), texts.iter())
                .into_iter()
                .all(|t| texts.contains(t) || begin.old.contains(t) || end.told.contains(t))
        };
        // A second paste of the line has an id of its own, and can have the
        // text.
        let pasted = |texts: &[String], others: &[String]| {
            begin.pasted_again.contains(line)
                && (missing_in(others.iter(), texts.iter()).into_iter())
                    .all(|t| begin.everywhere.contains(t))
        };
        let same_texts = missing_in(texts_few.iter(), texts_many.iter()).is_empty();
        // The other side replaced the text that this order lacks, and the order
        // that has it keeps a copy of the newer one.
        let newer = |mine: &[String], others: &[String], other: &End| {
            more == 0
                && (missing_in(others.iter(), mine.iter()).into_iter())
                    .all(|t| begin.replaced.contains(t))
                && (missing_in(mine.iter(), others.iter()).into_iter())
                    .all(|t| other.told.contains(t))
        };
        let older_text =
            newer(&texts_few, &texts_many, long) || newer(&texts_many, &texts_few, short);
        let untold =
            !lacks(short, &texts_few, &texts_many) && !newer(&texts_few, &texts_many, long);
        // The line itself has the newest text in both orders.
        let older_copy = untold
            && more > 0
            && same_texts
            && (missing_in(texts_many.iter(), texts_few.iter()).into_iter())
                .all(|t| begin.replaced.contains(t));
        if untold && !older_copy
            || !lacks(long, &texts_many, &texts_few) && !newer(&texts_many, &texts_few, short)
        {
            if !pasted(&texts_few, &texts_many) || !pasted(&texts_many, &texts_few) {
                return Err(format!(
                    "ORDER: other texts of {}: {texts_few:?} and {texts_many:?}",
                    line.id()
                ));
            }
            out.insert(TEXT_IN_PASTE);
        }
        let pages = |stands: &[&Stand]| -> Vec<usize> { stands.iter().map(|s| s.page).collect() };
        if missing_in(pages(&few).into_iter(), pages(&many).into_iter()).is_empty() {
            out.insert(match few.len() == many.len() {
                true if same_texts => HOLDER,
                true if older_text => OLDER_TEXT,
                true => OTHER_TEXT,
                false if older_copy => ONE_MORE_OLD,
                false if page_gone => ONE_MORE_GONE,
                false if double => ONE_MORE,
                false => ONE_MORE_AROUND,
            });
            swapped.insert(line);
        } else if many.len() == 1 && same_texts && begin.below_cut.contains(line) {
            out.insert(ALONG);
            swapped.insert(line);
        } else if many.len() == 1 && same_texts && begin.below_pasted.contains(line) {
            out.insert(ALONG_PASTED);
            swapped.insert(line);
        } else if many.len() == 1
            && same_texts
            && planted_faults::fault!(
                "holon-file-sync::judge-a-child-of-a-pasted-parent-has-only-one-end",
                begin.child_of_pasted.contains(line),
                false
            )
        {
            out.insert(CHILD_OF_PASTED);
            swapped.insert(line);
        } else if many.len() == 1
            && same_texts
            && !planted_faults::fault!(
                "holon-file-sync::judge-a-line-that-both-sides-moved-has-only-one-end",
                begin.two_moves.contains(line),
                false
            )
        {
            elsewhere.push(line);
        } else if begin.two_moves.contains(line) {
            out.insert(TWO_MOVES);
            swapped.insert(line);
        } else {
            return Err(format!("ORDER: {} stands in other files", line.id()));
        }
    }
    // What the store has below a line goes with it or stays.
    while !elsewhere.is_empty() {
        let (along, rest): (Vec<&LineId>, Vec<&LineId>) = (elsewhere.into_iter())
            .partition(|line| (begin.parents.get(*line)).is_some_and(|up| swapped.contains(up)));
        if along.is_empty() {
            return Err(format!("ORDER: {} stands in another file", rest[0].id()));
        }
        out.insert(HOLDER);
        swapped.extend(along);
        elsewhere = rest;
    }
    for page in 0..N {
        let places = |end: &End, other: &End| -> Vec<(LineId, LineId)> {
            (end.beside(other, page).iter())
                .map(|s| (s.line.clone(), s.parent.clone()))
                .collect()
        };
        if places(a, b) != places(b, a) {
            out.insert(PLACES);
        }
    }
    Ok(out)
}

/// No order has a line more often than the files showed it, if not another one
/// has it less often. Gives the exceptions that it needed.
fn nothing_twice(begin: &World, ends: &[End]) -> Result<BTreeSet<&'static str>, String> {
    let begin = &begin.as_seen();
    let mut used = BTreeSet::new();
    let back = begin.come_back();
    for line in ends[0].lines.iter().map(|s| &s.line) {
        let files = &begin.now.files;
        let shown = files.iter().filter(|f| f.text.get(line).is_some()).count();
        if ends.iter().any(|end| end.of(line).len() > 1) && begin.beside_its_edited_original(line) {
            used.insert(EDITED_ORIGINAL);
        }
        let least = ends.iter().map(|end| end.of(line).len()).min();
        let least = least.expect("there is an order");
        if least <= shown.max(1) {
            if least > 1 && begin.person.restored.contains(line) {
                used.insert(RESTORED_TWICE);
            }
            continue;
        }
        // The one that was cut is not back in its file yet. It stands beside
        // its paste, both as the person saw them.
        let store = &begin.now.store;
        let cut = begin.person.cut.contains_key(line)
            && begin.person.pastes.contains_key(line)
            && (store.page_of(line)).is_some_and(|page| !files[page].text.holds(line));
        let seen =
            |text: &String| begin.shown_somewhere(text) || begin.person.cut.get(line) == Some(text);
        let as_seen = ends
            .iter()
            .all(|end| end.of(line).iter().all(|s| seen(&s.text)));
        // The record of its old file does not know the edit that the store has,
        // so the line there looks like a paste.
        let edit_unmarked = begin.person.unmarked.iter().any(|(f, of)| {
            of == line
                && store.page_of(line) != Some(*f)
                && (files[*f].last().0.get(line)).is_some_and(|was| {
                    // Also when the person cut it since.
                    let now = match files[*f].text.get(line) {
                        Some(now) => Some(&now.text),
                        None => begin.person.cut.get(line),
                    };
                    now.is_some_and(|now| *now != was.text)
                        && store.line(line).map(|held| &held.text) == now
                })
        });
        if edit_unmarked && least == shown + 1 && as_seen {
            used.insert(EDIT_AFTER_STOP_TWICE);
            continue;
        }
        let one_note = |end: &End| end.place_stood.get(line) == Some(&1);
        // The line itself can have an edit of Holon that no file showed yet.
        let held = |text: &String| store.line(line).is_some_and(|l| l.text == *text);
        let as_known =
            (ends.iter().flat_map(|end| end.of(line))).all(|s| seen(&s.text) || held(&s.text));
        if least == shown + 1 && as_known && ends.iter().all(one_note) {
            used.insert(TWICE_TOLD);
            continue;
        }
        if !back.contains(line) || !cut || least > shown + 1 || !as_seen {
            return Err(format!("TWICE: {} in each read order", line.id()));
        }
        used.insert(CUT_AFTER_STOP_TWICE);
    }
    Ok(used)
}

type Case = ([&'static str; N], Vec<Step>);

/// All read orders from the state after the steps.
fn run(
    (start, steps): &Case,
    log: &mut String,
) -> (BTreeMap<&'static str, usize>, Result<(), String>) {
    let mut world = World::new(start);
    *log += &world.show();
    for step in steps {
        *log += &format!("  {step:?}\n");
        world.step(*step);
        *log += &world.show();
    }
    let took = steps.iter().any(|s| matches!(s, Step::Take(..)));
    all_orders(&world, took, log)
}

fn all_orders(
    world: &World,
    took: bool,
    log: &mut String,
) -> (BTreeMap<&'static str, usize>, Result<(), String>) {
    let mut begin = world.clone();
    begin.copies.clear();
    begin.fates.clear();
    // Only a step reads a file while another one is refused.
    let mut fates = world.fates.clone();
    fates.insert(CASES, 1);
    let mut used = BTreeSet::new();
    let mut ends: Vec<End> = Vec::new();
    let mut result = Ok(());
    for order in [
        [A, B, C],
        [B, A, C],
        [A, C, B],
        [B, C, A],
        [C, A, B],
        [C, B, A],
    ] {
        *log += &format!("  --- read order {:?}\n", order.map(|f| NAMES[f]));
        let mut world = begin.clone();
        let checked = (world.settle(order, log)).and_then(|()| world.check(&begin, took));
        for (name, n) in &world.fates {
            *fates.entry(*name).or_default() += n;
        }
        match checked {
            Ok(more) => used.extend(more),
            Err(e) => {
                result = Err(format!("{e} (read order {:?})", order.map(|f| NAMES[f])));
                break;
            }
        }
        let end = world.end();
        if !ends.contains(&end) {
            ends.push(end);
        }
    }
    let known = begin.known(&ends);
    let result = result.and_then(|()| {
        used.extend(nothing_twice(&begin, &ends)?);
        for (n, one) in ends.iter().enumerate() {
            for other in &ends[..n] {
                used.extend(differ(other, one, &known)?);
            }
        }
        Ok(())
    });
    for name in used {
        *fates.entry(name).or_default() += 1;
    }
    (fates, result)
}

thread_local! {
    /// The last panic of a case, while one runs.
    static PANIC: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn run_caught(
    case: &Case,
    log: &mut String,
) -> (BTreeMap<&'static str, usize>, Result<(), String>) {
    PANIC.set(Some(String::new()));
    let done = std::panic::catch_unwind(AssertUnwindSafe(|| run(case, log)));
    let panic = PANIC.take().expect("set above");
    done.unwrap_or_else(|_| (BTreeMap::new(), Err(format!("PANIC: {panic}"))))
}

fn file() -> impl Strategy<Value = usize> {
    prop_oneof![3 => Just(A), 3 => Just(B), 1 => Just(C)]
}

fn two_files() -> impl Strategy<Value = (usize, usize)> {
    (file(), file()).prop_map(|(f, g)| (f, if f == g { (f + 1) % N } else { g }))
}

fn pick() -> impl Strategy<Value = Pick> {
    (0..12_usize).prop_map(Nth)
}

fn spot() -> impl Strategy<Value = Spot> {
    (pick(), any::<bool>()).prop_map(|(at, below)| Spot { at, below })
}

fn shape() -> impl Strategy<Value = Shape> {
    prop::sample::select(vec![
        Shape::AsCut,
        Shape::Beside,
        Shape::BesideTurned,
        Shape::ChainTurned,
    ])
}

fn in_holon() -> impl Strategy<Value = Holon> {
    prop_oneof![
        3 => pick().prop_map(Holon::Edit),
        3 => (pick(), file(), spot()).prop_map(|(l, f, s)| Holon::Move(l, f, s)),
        1 => pick().prop_map(Holon::Delete),
        2 => (file(), spot()).prop_map(|(f, s)| Holon::Add(f, s)),
    ]
}

fn take() -> impl Strategy<Value = Step> {
    let end = prop_oneof![
        6 => Just(Until::Saved),
        2 => Just(Until::Stopped),
        1 => in_holon().prop_map(Until::Beside),
    ];
    (file(), end).prop_map(|(f, end)| Step::Take(f, end))
}

/// `gone`: a file can go with its record.
fn some_steps(gone: bool) -> impl Strategy<Value = Vec<Step>> {
    let holon = || in_holon().prop_map(Step::Holon);
    let one = prop_oneof![
        2 => (file(), pick()).prop_map(|(f, l)| Step::Edit(f, l)),
        1 => (file(), spot()).prop_map(|(f, s)| Step::New(f, s)),
        1 => (file(), pick()).prop_map(|(f, l)| Step::Cut(f, l)),
        1 => (file(), pick()).prop_map(|(f, l)| Step::CutAlone(f, l)),
        2 => (file(), spot(), shape()).prop_map(|(f, s, h)| Step::Paste(f, s, h)),
        4 => holon(),
        1 => file().prop_map(Step::Refuse),
        1 => file().prop_map(Step::Good),
        1 => Just(Step::Time),
        5 => take(),
        3 => file().prop_map(Step::Write),
        1 => file().prop_map(move |f| if gone { Step::Gone(f) } else { Step::Write(f) }),
        1 => file().prop_map(Step::Restore),
    ];
    let between = || prop::collection::vec(prop_oneof![2 => take(), 1 => holon()], 0..3);
    let line = || (two_files(), pick(), any::<bool>());
    let paste = || (spot(), shape());
    let cut_first =
        (line(), between(), paste()).prop_map(|(((f, g), l, alone), between, (s, h))| {
            let cut = if alone {
                Step::CutAlone(f, l)
            } else {
                Step::Cut(f, l)
            };
            [vec![cut], between, vec![Step::Paste(g, s, h)]].concat()
        });
    let paste_first =
        (line(), between(), paste()).prop_map(|(((f, g), l, alone), between, (s, h))| {
            let [copy, cut] = if alone {
                [Step::CopyAlone(f, l), Step::CutAlone(f, l)]
            } else {
                [Step::Copy(f, l), Step::Cut(f, l)]
            };
            [vec![copy, Step::Paste(g, s, h)], between, vec![cut]].concat()
        });
    let copy = (line(), paste())
        .prop_map(|(((f, g), l, _), (s, h))| vec![Step::Copy(f, l), Step::Paste(g, s, h)]);
    prop_oneof![
        6 => one.prop_map(|step| vec![step]),
        2 => cut_first,
        2 => paste_first,
        1 => copy,
        1 => file().prop_map(move |f| match gone {
            true => vec![Step::Gone(f), Step::Write(f)],
            false => vec![Step::Write(f)],
        }),
    ]
}

const START: [&str; N] = ["d c<d x<d e", "y z<y", "w"];

fn drawn(gone: bool) -> impl Strategy<Value = Case> {
    prop::collection::vec(some_steps(gone), 1..7).prop_map(|steps| (START, steps.concat()))
}

const FIRST: Spot = Spot {
    at: Nth(0),
    below: false,
};

fn after(at: &'static str) -> Spot {
    Spot {
        at: Named(at),
        below: false,
    }
}

fn first() -> Spot {
    Spot {
        at: Nth(0),
        below: false,
    }
}

fn below(at: &'static str) -> Spot {
    Spot {
        at: Named(at),
        below: true,
    }
}

/// Holon types into a line that the person cut, the take-in of the cut stops,
/// and Holon or a second stop puts the line on the page of its paste.
fn typed_in_holon_before_a_stop() -> [(&'static str, Vec<Step>); 3] {
    let spot = |at, below| Spot { at: Nth(at), below };
    let edit = |at| Step::Holon(Holon::Edit(Nth(at)));
    let add = |f, at| Step::Holon(Holon::Add(f, spot(at, true)));
    let stopped = Step::Take(A, Until::Stopped);
    [
        (
            "Holon moves the line above",
            vec![
                Step::Cut(A, Nth(9)),
                edit(1),
                Step::Paste(B, spot(9, true), Shape::AsCut),
                stopped,
                Step::Take(A, Until::Beside(Holon::Move(Nth(0), B, spot(10, false)))),
            ],
        ),
        (
            "Holon moves the line",
            vec![
                add(A, 1),
                stopped,
                Step::CutAlone(A, Nth(0)),
                edit(8),
                add(C, 11),
                Step::Paste(C, spot(10, false), Shape::BesideTurned),
                Step::Take(A, Until::Beside(Holon::Move(Nth(9), C, spot(8, true)))),
            ],
        ),
        (
            "the take-in of the paste stops too",
            vec![
                Step::Copy(A, Nth(6)),
                Step::Paste(B, spot(6, true), Shape::Beside),
                Step::Cut(A, Nth(6)),
                edit(9),
                stopped,
                Step::Take(A, Until::Saved),
                Step::Take(B, Until::Stopped),
            ],
        ),
    ]
}

// Not drawn: the cases that the property of all steps found.
#[test]
fn a_word_typed_in_holon_before_a_stopped_take_in_stays() {
    for (name, steps) in typed_in_holon_before_a_stop() {
        let mut log = String::new();
        let (_, result) = run_caught(&(START, steps), &mut log);
        assert_eq!(result, Ok(()), "{name}\n{log}");
    }
}

/// A stopped take-in brings a line that no last sync has, Holon types into it,
/// and the person carries it to another file with its older text.
fn typed_into_a_line_of_a_stopped_take_in() -> [(&'static str, Vec<Step>); 4] {
    let line = Named("n1");
    let carried = |last: Vec<Step>| {
        let begin = vec![
            Step::New(A, after("e")),
            Step::Take(A, Until::Stopped),
            Step::Holon(Holon::Edit(line)),
            Step::CutAlone(A, line),
            Step::Paste(B, after("y"), Shape::AsCut),
        ];
        [begin, last].concat()
    };
    let take_a = Step::Take(A, Until::Saved);
    let holon_moves = Until::Beside(Holon::Move(line, B, after("y")));
    [
        (
            "the paste comes in",
            carried(vec![take_a, Step::Take(B, Until::Saved)]),
        ),
        (
            "Holon moves the line",
            carried(vec![Step::Take(A, holon_moves)]),
        ),
        (
            "the take-in of the paste stops too",
            carried(vec![take_a, Step::Take(B, Until::Stopped)]),
        ),
        (
            "the person types into the paste",
            carried(vec![Step::Edit(B, line), take_a]),
        ),
    ]
}

// Not drawn: one order, with each of its ends.
#[test]
fn a_word_typed_in_holon_into_a_line_of_a_stopped_take_in_stays() {
    for (name, steps) in typed_into_a_line_of_a_stopped_take_in() {
        let mut log = String::new();
        let (_, result) = run_caught(&(START, steps), &mut log);
        assert_eq!(result, Ok(()), "{name}\n{log}");
    }
}

fn fixed() -> Vec<(String, Case)> {
    let mut out = Vec::new();
    let mut add = |name: String, steps: Vec<Step>| out.push((name, (START, steps)));
    for (name, steps) in typed_into_a_line_of_a_stopped_take_in() {
        add(
            format!("a word typed into a line of a stopped take-in: {name}"),
            steps,
        );
    }
    for (name, steps) in typed_in_holon_before_a_stop() {
        add(
            format!("a word typed in Holon before a stopped take-in: {name}"),
            steps,
        );
    }
    let take = |f| Step::Take(f, Until::Saved);
    add(
        "the file of a pasted parent goes with the child that no file shows".into(),
        vec![
            Step::CopyAlone(B, Named("y")),
            Step::Paste(C, after("w"), Shape::AsCut),
            take(C),
            Step::Gone(B),
        ],
    );
    // The file of a page is gone, and its row is all that is left; its line
    // went to another file.
    let went = |end| {
        vec![
            Step::Copy(A, Named("x")),
            Step::Gone(A),
            Step::Paste(B, after("z"), Shape::AsCut),
            Step::Take(B, end),
        ]
    };
    let pasted_back = [
        Step::Copy(B, Named("x")),
        Step::Paste(A, FIRST, Shape::AsCut),
    ];
    for (stop, first, second) in [
        ("", Until::Saved, Until::Saved),
        (
            ", a stop after the first take-in",
            Until::Stopped,
            Until::Saved,
        ),
        (
            ", a stop after the take-in of the new file",
            Until::Saved,
            Until::Stopped,
        ),
    ] {
        let begin = [&went(first)[..], &pasted_back].concat();
        let cut = Step::Cut(B, Named("x"));
        add(
            format!("a line goes back into a new file of its page{stop}"),
            [&begin[..], &[Step::Take(A, second), cut]].concat(),
        );
        add(
            format!("the same, and the cut is read first{stop}"),
            [&begin[..], &[cut, take(B), Step::Take(A, second)]].concat(),
        );
    }
    // Holon moved the line to another page, and the person cut it there.
    for (stop, end) in [
        ("", Until::Saved),
        (", a stop after the take-in of the cut", Until::Stopped),
    ] {
        add(
            format!("a line of a page without a file is deleted, and pasted into a new one{stop}"),
            vec![
                Step::Gone(A),
                Step::Holon(Holon::Move(Named("e"), B, after("z"))),
                Step::Write(B),
                Step::Cut(B, Named("e")),
                Step::Take(B, end),
                Step::Paste(A, FIRST, Shape::AsCut),
            ],
        );
    }
    // The marks are saved before the store change. One whose end nobody knows
    // landed as the stop or not as a refused one.
    for (how, end) in [
        ("lands", Until::Saved),
        ("lands before a stop", Until::Stopped),
        ("is refused", Until::Beside(Holon::Edit(Named("e")))),
        (
            "is refused, for Holon moved it back",
            Until::Beside(Holon::Move(Named("e"), A, after("d"))),
        ),
    ] {
        for (whose, leaves) in [
            ("of a page without a file", Step::Gone(A)),
            ("that Holon moved from a file", Step::Cut(A, Named("e"))),
        ] {
            for (then, last) in [
                ("", None),
                (
                    ", then pasted there",
                    Some(Step::Paste(A, FIRST, Shape::AsCut)),
                ),
            ] {
                let begin = [
                    Step::Holon(Holon::Move(Named("e"), B, after("z"))),
                    leaves,
                    Step::Write(B),
                    Step::Cut(B, Named("e")),
                    Step::Take(B, end),
                ];
                add(
                    format!("the delete of a line {whose} {how}{then}"),
                    begin.into_iter().chain(last).collect(),
                );
            }
        }
    }
    add(
        "an old file of a page is back, and its line went to another file".to_string(),
        [&went(Until::Saved)[..], &[Step::Restore(A)]].concat(),
    );
    for shape in [
        Shape::AsCut,
        Shape::Beside,
        Shape::BesideTurned,
        Shape::ChainTurned,
    ] {
        let paste = Step::Paste(B, after("y"), shape);
        add(
            format!("a section is pasted {shape:?}, then cut"),
            vec![
                Step::Copy(A, Named("d")),
                paste,
                take(B),
                Step::Cut(A, Named("d")),
            ],
        );
        add(
            format!("a section is cut, then pasted {shape:?}"),
            vec![Step::Cut(A, Named("d")), take(A), paste],
        );
    }
    add(
        "Holon adds a line below the pasted one, and the person puts it beside".to_string(),
        vec![
            Step::CopyAlone(A, Named("e")),
            Step::Paste(B, after("y"), Shape::AsCut),
            Step::Holon(Holon::Add(A, below("e"))),
            take(A),
            Step::Write(A),
            Step::Cut(A, Named("a1")),
            Step::Paste(B, after("e"), Shape::AsCut),
            take(B),
            Step::CutAlone(A, Named("e")),
        ],
    );
    add(
        "a line is pasted into a file that is refused, and cut".to_string(),
        vec![
            Step::Refuse(B),
            Step::Copy(A, Named("e")),
            Step::Paste(B, after("y"), Shape::AsCut),
            Step::Cut(A, Named("e")),
            take(A),
            Step::Write(A),
            Step::Holon(Holon::Edit(Named("y"))),
            Step::Good(B),
        ],
    );
    add(
        "a stop between the store change of a move and the save of its record".to_string(),
        vec![
            Step::Cut(A, Named("d")),
            Step::Paste(B, below("y"), Shape::AsCut),
            Step::Take(B, Until::Stopped),
            take(A),
        ],
    );
    add(
        "a stop after a copy became a line of its own".to_string(),
        vec![
            Step::Copy(A, Named("d")),
            Step::Paste(B, below("y"), Shape::AsCut),
            take(B),
            Step::Time,
            Step::Take(B, Until::Stopped),
        ],
    );
    add(
        "a line is cut from two files, and a stopped take-in put it below another cut line"
            .to_string(),
        vec![
            Step::Copy(A, Named("c")),
            Step::Paste(B, after("z"), Shape::AsCut),
            Step::Cut(A, Named("c")),
            Step::Take(B, Until::Stopped),
            Step::Cut(B, Named("y")),
        ],
    );
    add(
        "an edit of a line in its old file, and Holon moved it onto the page of its copy"
            .to_string(),
        vec![
            Step::Copy(B, Named("y")),
            Step::Paste(A, after("e"), Shape::AsCut),
            Step::Edit(B, Named("z")),
            take(A),
            Step::Holon(Holon::Move(Named("y"), A, after("e"))),
            take(B),
        ],
    );
    add(
        "Holon takes a line that waits off the line above it, which goes".to_string(),
        vec![
            Step::CutAlone(B, Named("z")),
            Step::Cut(B, Named("y")),
            Step::Paste(A, after("e"), Shape::AsCut),
            take(B),
            Step::Holon(Holon::Move(
                Named("z"),
                B,
                Spot {
                    at: Nth(0),
                    below: false,
                },
            )),
        ],
    );
    add(
        "the parent goes to the other file, and one of its lines below another one".to_string(),
        vec![
            Step::CutAlone(A, Named("d")),
            Step::Paste(B, after("z"), Shape::AsCut),
            Step::Cut(A, Named("e")),
            Step::Paste(A, below("c"), Shape::AsCut),
        ],
    );
    add(
        "a line is cut above one that a stopped take-in brought, and a copy is elsewhere"
            .to_string(),
        vec![
            Step::Copy(B, Named("z")),
            Step::Paste(A, after("e"), Shape::AsCut),
            Step::Cut(A, Named("d")),
            Step::Paste(B, below("y"), Shape::AsCut),
            Step::Take(B, Until::Stopped),
            Step::Cut(B, Named("z")),
            Step::CutAlone(B, Named("y")),
        ],
    );
    add(
        // Lost without a notice: the text y of the paste in C, which the edited
        // one replaces.
        "a cut line is pasted into two files, and the take-in of the edited paste stops".into(),
        vec![
            Step::Copy(B, Named("y")),
            Step::Paste(A, after("d"), Shape::BesideTurned),
            Step::Cut(B, Named("y")),
            Step::Paste(C, first(), Shape::BesideTurned),
            Step::Edit(A, Named("y")),
            Step::Take(A, Until::Stopped),
        ],
    );
    for (name, second) in [
        ("", vec![]),
        (
            ", and a second paste",
            vec![Step::Paste(C, first(), Shape::BesideTurned)],
        ),
    ] {
        let waits = [
            Step::Copy(B, Named("y")),
            Step::Paste(A, after("d"), Shape::BesideTurned),
            take(A),
            Step::Cut(B, Named("y")),
        ];
        let moves = [Step::Holon(Holon::Move(Named("y"), A, after("e"))), take(B)];
        add(
            format!("Holon moves a line onto its waiting copy before the cut is read{name}"),
            [&waits[..], &second, &moves].concat(),
        );
    }
    add(
        "a line that waits, and Holon moves the line above it with it".to_string(),
        vec![
            Step::CutAlone(B, Named("z")),
            Step::Cut(B, Named("y")),
            Step::Paste(C, after("w"), Shape::AsCut),
            take(B),
            Step::Holon(Holon::Move(Named("y"), A, after("e"))),
        ],
    );
    add(
        "a line that Holon put below two lines that wait".to_string(),
        vec![
            Step::Copy(B, Named("y")),
            Step::Paste(C, after("w"), Shape::BesideTurned),
            Step::Holon(Holon::Move(Named("d"), B, below("z"))),
            Step::Cut(B, Named("y")),
            take(B),
            Step::Paste(A, after("e"), Shape::AsCut),
        ],
    );
    add(
        "a parent goes to the other file without its child".to_string(),
        vec![
            Step::CutAlone(A, Named("d")),
            Step::Paste(B, after("y"), Shape::AsCut),
            take(A),
        ],
    );
    add(
        "a pasted copy stays beside its original".to_string(),
        vec![
            Step::Copy(A, Named("d")),
            Step::Paste(B, after("y"), Shape::AsCut),
            take(B),
            Step::Time,
        ],
    );
    add(
        "Holon deletes the original of a pasted copy".to_string(),
        vec![
            Step::Copy(A, Named("e")),
            Step::Paste(B, after("y"), Shape::AsCut),
            take(B),
            Step::Holon(Holon::Delete(Named("e"))),
        ],
    );
    add(
        "Holon moves a line back before its old file is read".to_string(),
        vec![
            Step::Cut(A, Named("e")),
            Step::Paste(B, after("y"), Shape::AsCut),
            take(B),
            Step::Holon(Holon::Move(Named("e"), A, after("d"))),
        ],
    );
    add(
        "a moved line is edited and copied back before its old file is read".to_string(),
        vec![
            Step::Cut(A, Named("e")),
            Step::Paste(B, after("y"), Shape::AsCut),
            take(B),
            Step::Edit(B, Named("e")),
            Step::Copy(B, Named("e")),
            Step::Paste(A, after("d"), Shape::AsCut),
        ],
    );
    add(
        "Holon edits a line and moves it onto its waiting copy".to_string(),
        vec![
            Step::Copy(A, Named("e")),
            Step::Paste(B, after("y"), Shape::AsCut),
            take(B),
            Step::Cut(A, Named("e")),
            Step::Holon(Holon::Edit(Named("e"))),
            Step::Holon(Holon::Move(Named("e"), B, after("y"))),
        ],
    );
    add(
        "a child that came off a moved line is cut before its file is read".to_string(),
        vec![
            Step::CutAlone(A, Named("d")),
            Step::Paste(B, after("y"), Shape::AsCut),
            take(B),
            Step::Cut(A, Named("c")),
        ],
    );
    add(
        "Holon puts a line below one that goes to the other file".to_string(),
        vec![
            Step::Holon(Holon::Move(Named("c"), A, below("e"))),
            Step::Cut(A, Named("e")),
            Step::Paste(B, after("y"), Shape::AsCut),
        ],
    );
    add(
        "Holon deletes a line, and its pasted copy is edited".to_string(),
        vec![
            Step::Holon(Holon::Delete(Named("c"))),
            Step::Copy(A, Named("c")),
            Step::Paste(B, after("y"), Shape::AsCut),
            Step::Edit(B, Named("c")),
        ],
    );
    add(
        "two files have a copy of a line of the other one, and Holon deletes both".to_string(),
        vec![
            Step::Copy(A, Named("c")),
            Step::Paste(B, after("y"), Shape::AsCut),
            Step::Copy(B, Named("z")),
            Step::Paste(A, after("e"), Shape::AsCut),
            Step::Holon(Holon::Delete(Named("c"))),
            Step::Holon(Holon::Delete(Named("z"))),
        ],
    );
    add(
        "a line waits for its paste while the line above it goes to another file".to_string(),
        vec![
            Step::Cut(B, Named("z")),
            Step::Paste(C, after("w"), Shape::AsCut),
            Step::Cut(B, Named("y")),
            take(B),
            Step::Paste(A, after("d"), Shape::AsCut),
            take(A),
            Step::Cut(C, Named("z")),
            take(B),
            Step::Paste(A, after("d"), Shape::AsCut),
        ],
    );
    for (name, line, from, to) in [
        (
            "a line that Holon moved is cut from its old file",
            "w",
            C,
            A,
        ),
        (
            "a section that Holon moved is cut from its old file",
            "d",
            A,
            B,
        ),
    ] {
        let spot = Spot {
            at: Nth(0),
            below: false,
        };
        add(
            name.to_string(),
            vec![
                Step::Holon(Holon::Move(Named(line), to, spot)),
                Step::Cut(from, Named(line)),
            ],
        );
    }
    for (name, steps) in (edited_copies().into_iter())
        .chain(texts_in_doubt())
        .chain(found())
    {
        add(name.to_string(), steps);
    }
    out
}

/// A take-in stops after its paste came into the store. Holon edits the line;
/// the person cuts it, and pastes the text from before that edit.
fn texts_in_doubt() -> Vec<(&'static str, Vec<Step>)> {
    let top = Spot {
        at: Nth(0),
        below: false,
    };
    let edited = vec![
        Step::CopyAlone(B, Named("y")),
        Step::Paste(A, after("e"), Shape::AsCut),
        Step::Take(A, Until::Saved),
        Step::CutAlone(B, Named("y")),
        Step::Take(B, Until::Saved),
        Step::Take(A, Until::Stopped),
        Step::Holon(Holon::Edit(Named("y"))),
        Step::Copy(A, Named("y")),
        Step::Paste(B, top, Shape::AsCut),
        Step::Take(B, Until::Saved),
    ];
    let cut = [&edited[..], &[Step::Cut(A, Named("y"))]].concat();
    let and_edited = [&cut[..], &[Step::Edit(B, Named("y"))]].concat();
    vec![
        (
            "a line that a stopped take-in brought is edited in Holon, and its old text goes on",
            cut,
        ),
        ("the same, and the person edits the paste too", and_edited),
    ]
}

/// The person edits a copy, and Holon moves the line to it. In the last case
/// the person cuts the line too.
fn edited_copies() -> Vec<(&'static str, Vec<Step>)> {
    let top = Spot {
        at: Nth(0),
        below: false,
    };
    let copy = [
        Step::Copy(A, Named("d")),
        Step::Paste(B, after("y"), Shape::AsCut),
        Step::Take(B, Until::Saved),
    ];
    let to_b = Step::Holon(Holon::Move(Named("d"), B, after("z")));
    let with = |steps: &[Step]| [&copy[..], steps].concat();
    vec![
        (
            "a child of a copy is edited, and Holon moves the section to it",
            with(&[
                Step::Edit(B, Named("c")),
                Step::Cut(A, Named("x")),
                to_b,
                Step::Paste(B, after("d"), Shape::AsCut),
            ]),
        ),
        (
            "a copy is edited, and Holon moves the line to it",
            with(&[Step::Edit(B, Named("d")), to_b]),
        ),
        (
            "a copy is edited, and Holon moves the line to it and writes its old file",
            with(&[
                Step::Edit(B, Named("d")),
                to_b,
                Step::Take(A, Until::Saved),
                Step::Write(A),
            ]),
        ),
        (
            "two pastes, one edited and back in the old file, and Holon moves the line to the other",
            vec![
                Step::Copy(B, Named("y")),
                Step::Paste(C, top, Shape::AsCut),
                Step::Edit(C, Named("z")),
                Step::Copy(B, Named("y")),
                Step::Paste(A, top, Shape::AsCut),
                Step::Cut(B, Named("y")),
                Step::Copy(C, Named("y")),
                Step::Paste(B, top, Shape::AsCut),
                Step::Holon(Holon::Move(Named("y"), A, top)),
                Step::Cut(C, Named("y")),
            ],
        ),
        (
            "a copy is edited, the line is cut, and Holon moves it to the copy",
            with(&[Step::Edit(B, Named("d")), Step::Cut(A, Named("d")), to_b]),
        ),
    ]
}

/// `z` of B is copied into C, a take-in reads it there, and then these.
fn went_below_a_paste(then: Vec<Step>) -> Vec<Step> {
    let copied = [
        Step::Copy(B, Named("z")),
        Step::Paste(C, after("w"), Shape::AsCut),
        Step::Take(C, Until::Saved),
    ];
    copied.into_iter().chain(then).collect()
}

fn edited_in_old_file() -> [Step; 6] {
    [
        Step::Holon(Holon::Move(Named("c"), B, below("z"))),
        Step::Write(B),
        Step::CopyAlone(B, Named("c")),
        Step::Paste(C, after("w"), Shape::AsCut),
        Step::Edit(A, Named("c")),
        Step::Cut(B, Named("z")),
    ]
}

/// `first`: the end of the take-in that brings the edit.
fn copied_after_stop(first: Until) -> [Step; 6] {
    [
        Step::Edit(B, Named("z")),
        Step::Holon(Holon::Move(Named("y"), C, FIRST)),
        Step::Take(B, first),
        Step::CopyAlone(B, Named("z")),
        Step::Paste(C, below("w"), Shape::AsCut),
        Step::Take(C, Until::Stopped),
    ]
}

fn pasted_back_after_stop() -> [Step; 6] {
    [
        Step::CutAlone(1, Named("z")),
        Step::Paste(2, first(), Shape::AsCut),
        Step::Take(2, Until::Stopped),
        Step::Paste(1, after("y"), Shape::AsCut),
        Step::Take(2, Until::Saved),
        Step::Gone(2),
    ]
}

fn below_a_line_that_goes() -> [Step; 6] {
    [
        Step::CutAlone(1, Named("z")),
        Step::Paste(2, first(), Shape::AsCut),
        Step::CutAlone(1, Named("y")),
        Step::Paste(0, after("c"), Shape::AsCut),
        Step::Gone(1),
        Step::Holon(Holon::Move(Named("x"), 1, below("z"))),
    ]
}

/// Cases that a random run found, as it drew them.
/// Holon moves `y`, and then the line above it, after the person cut `y` and
/// the line below it. `then`: before the file goes that showed them last.
fn cut_below_a_moved_line(then: &[Step]) -> Vec<Step> {
    let mut steps = vec![
        Step::CutAlone(B, Named("z")),
        Step::Cut(B, Named("y")),
        Step::Take(B, Until::Beside(Holon::Move(Named("y"), A, below("x")))),
        Step::Write(A),
        Step::Holon(Holon::Move(Named("d"), B, first())),
        Step::Take(B, Until::Saved),
    ];
    steps.extend(then);
    steps.push(Step::Gone(A));
    steps
}

/// The file of a line goes, Holon writes both files, and the file with the
/// copy goes.
fn both_files_of_a_copy_go() -> [Step; 7] {
    [
        Step::Copy(A, Named("x")),
        Step::Paste(B, after("z"), Shape::AsCut),
        Step::Take(B, Until::Saved),
        Step::Gone(A),
        Step::Write(A),
        Step::Write(B),
        Step::Gone(B),
    ]
}

/// A take-in sees that a line went to another file. Then both files go.
fn both_files_of_a_seen_cut_go() -> [Step; 5] {
    [
        Step::CutAlone(B, Named("z")),
        Step::Paste(A, after("x"), Shape::AsCut),
        Step::Take(B, Until::Saved),
        Step::Gone(B),
        Step::Gone(A),
    ]
}

/// Holon edits the line and moves it from the second file back to the first.
fn pasted_twice_then_cut() -> [Step; 9] {
    let spot = |at, below| Spot { at: Nth(at), below };
    [
        Step::Cut(A, Nth(1)),
        Step::Take(B, Until::Beside(Holon::Delete(Nth(5)))),
        Step::Paste(B, spot(5, true), Shape::ChainTurned),
        Step::Take(B, Until::Saved),
        Step::Paste(A, spot(1, false), Shape::BesideTurned),
        Step::Holon(Holon::Edit(Nth(4))),
        Step::Cut(B, Nth(3)),
        Step::Take(A, Until::Beside(Holon::Move(Nth(4), A, spot(4, false)))),
        Step::Take(B, Until::Saved),
    ]
}

fn found() -> Vec<(&'static str, Vec<Step>)> {
    let spot = |nth, below| Spot {
        at: Nth(nth),
        below,
    };
    let move_to = |line, page, at| Step::Holon(Holon::Move(Nth(line), page, at));
    vec![
        (
            // Lost without a notice: the text z, which the person typed over in
            // C.
            "the person edits the copy of a line that Holon moved, and cuts the line from its old file",
            vec![
                Step::Copy(B, Named("z")),
                Step::Paste(C, first(), Shape::AsCut),
                Step::Holon(Holon::Move(Named("y"), A, below("x"))),
                Step::Write(A),
                Step::Edit(C, Named("z")),
                Step::CutAlone(B, Named("z")),
            ],
        ),
        (
            // Lost without a notice: the word h1, which the person typed in
            // Holon.
            "an older paste of a line waits, and its newer text with a word of Holon is cut and pasted into a third file",
            vec![
                Step::Cut(B, Nth(7)),
                move_to(4, A, spot(6, true)),
                Step::Cut(B, Nth(5)),
                Step::Take(A, Until::Beside(Holon::Edit(Nth(8)))),
                Step::Paste(C, spot(5, true), Shape::Beside),
                Step::Write(A),
                Step::Cut(A, Nth(1)),
                move_to(7, B, spot(1, false)),
                Step::Paste(B, spot(5, false), Shape::AsCut),
            ],
        ),
        (
            "a line is pasted a second time into its old file, and cut from the new one while Holon moves it back",
            pasted_twice_then_cut().to_vec(),
        ),
        (
            "a take-in saw the cut of a line, its paste goes with its file, and a new file of the page lacks it",
            [
                &both_files_of_a_seen_cut_go()[..],
                &[
                    Step::CopyAlone(C, Named("w")),
                    Step::Paste(B, first(), Shape::AsCut),
                ],
            ]
            .concat(),
        ),
        (
            "a take-in stops, then the person moves a line to another file and Holon moves it back",
            vec![
                Step::Take(A, Until::Stopped),
                Step::CutAlone(A, Named("x")),
                Step::Paste(B, after("z"), Shape::AsCut),
                Step::Take(B, Until::Saved),
                Step::Holon(Holon::Move(
                    Named("x"),
                    A,
                    Spot {
                        at: Named("e"),
                        below: true,
                    },
                )),
            ],
        ),
        (
            "a take-in stops, then the person moves a line to another file and Holon moves it back to its old place",
            vec![
                Step::Take(A, Until::Stopped),
                Step::CutAlone(A, Named("x")),
                Step::Paste(B, after("z"), Shape::AsCut),
                Step::Take(B, Until::Saved),
                Step::Holon(Holon::Move(Named("x"), A, after("c"))),
            ],
        ),
        (
            "the person cuts a line and the one below it, and Holon moves only the upper one",
            cut_below_a_moved_line(&[]),
        ),
        (
            "an edited copy is cut from a file that Holon wrote, and pasted into a third one",
            vec![
                Step::Copy(A, Named("e")),
                Step::Paste(B, after("y"), Shape::AsCut),
                Step::Edit(B, Named("e")),
                Step::Take(B, Until::Saved),
                Step::Holon(Holon::Edit(Named("z"))),
                Step::Write(B),
                Step::CutAlone(A, Named("e")),
                Step::Cut(B, Named("e")),
                Step::Paste(C, after("w"), Shape::AsCut),
            ],
        ),
        (
            "the file of a line goes, Holon writes both files, and the one with the copy goes",
            both_files_of_a_copy_go().to_vec(),
        ),
        (
            "a stop took a new file in without a line, and the next new file of the page shows it",
            vec![
                Step::Copy(B, Named("y")),
                Step::Gone(B),
                Step::Paste(B, first(), Shape::AsCut),
                Step::Cut(B, Named("z")),
                Step::Take(B, Until::Stopped),
                Step::Gone(B),
                Step::Paste(B, first(), Shape::AsCut),
            ],
        ),
        (
            "a stop took a cut in, the file goes for a new one with one of the lines, and its other paste is cut",
            vec![
                Step::Cut(B, Nth(4)),
                Step::Take(B, Until::Stopped),
                Step::Paste(
                    C,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::ChainTurned,
                ),
                Step::Gone(B),
                Step::CopyAlone(C, Nth(1)),
                Step::Paste(
                    B,
                    Spot {
                        at: Nth(5),
                        below: false,
                    },
                    Shape::Beside,
                ),
                Step::CutAlone(C, Nth(1)),
            ],
        ),
        (
            "a line and the one above it are cut alone, one is pasted, and the store refuses the take-in of the paste",
            vec![
                Step::CutAlone(A, Nth(4)),
                Step::Paste(
                    B,
                    Spot {
                        at: Nth(7),
                        below: true,
                    },
                    Shape::ChainTurned,
                ),
                Step::CutAlone(A, Nth(3)),
                Step::Take(B, Until::Beside(Holon::Edit(Nth(0)))),
            ],
        ),
        (
            "the same, and Holon put a line below another one of the file",
            vec![
                Step::CutAlone(A, Nth(0)),
                Step::Holon(Holon::Move(
                    Nth(5),
                    A,
                    Spot {
                        at: Nth(3),
                        below: true,
                    },
                )),
                Step::Paste(
                    B,
                    Spot {
                        at: Nth(9),
                        below: true,
                    },
                    Shape::BesideTurned,
                ),
                Step::CutAlone(A, Nth(3)),
                Step::Take(
                    B,
                    Until::Beside(Holon::Add(
                        A,
                        Spot {
                            at: Nth(9),
                            below: true,
                        },
                    )),
                ),
            ],
        ),
        (
            "a file goes, Holon moves its line below another one, and that one is cut and pasted twice",
            vec![
                Step::Gone(B),
                Step::Holon(Holon::Move(
                    Nth(5),
                    C,
                    Spot {
                        at: Nth(1),
                        below: true,
                    },
                )),
                Step::CutAlone(C, Nth(0)),
                Step::Paste(
                    A,
                    Spot {
                        at: Nth(2),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Paste(
                    B,
                    Spot {
                        at: Nth(3),
                        below: true,
                    },
                    Shape::AsCut,
                ),
            ],
        ),
        (
            "a file goes, Holon moves its section below another line, and that one is pasted twice and cut",
            vec![
                Step::Gone(A),
                Step::Holon(Holon::Move(
                    Nth(7),
                    B,
                    Spot {
                        at: Nth(2),
                        below: true,
                    },
                )),
                Step::Copy(B, Nth(3)),
                Step::Paste(
                    C,
                    Spot {
                        at: Nth(4),
                        below: false,
                    },
                    Shape::Beside,
                ),
                Step::Paste(
                    A,
                    Spot {
                        at: Nth(11),
                        below: true,
                    },
                    Shape::AsCut,
                ),
                Step::CutAlone(B, Nth(5)),
            ],
        ),
        (
            "a copied section waits in no record, its file goes, Holon moves it, and it is pasted again",
            vec![
                Step::Copy(A, Nth(0)),
                Step::Paste(
                    B,
                    Spot {
                        at: Nth(4),
                        below: true,
                    },
                    Shape::ChainTurned,
                ),
                Step::Gone(A),
                Step::Holon(Holon::Move(
                    Nth(7),
                    C,
                    Spot {
                        at: Nth(10),
                        below: false,
                    },
                )),
                Step::Paste(
                    A,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::ChainTurned,
                ),
            ],
        ),
        (
            "Holon moves a line below another one that the person cut and pasted, and its copy has a new text",
            vec![
                Step::Copy(B, Nth(4)),
                Step::Paste(
                    A,
                    Spot {
                        at: Nth(4),
                        below: true,
                    },
                    Shape::Beside,
                ),
                Step::Cut(B, Nth(4)),
                Step::Copy(A, Nth(1)),
                Step::Paste(
                    B,
                    Spot {
                        at: Nth(10),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Take(B, Until::Saved),
                Step::Edit(B, Nth(8)),
                Step::Holon(Holon::Move(
                    Nth(1),
                    B,
                    Spot {
                        at: Nth(4),
                        below: true,
                    },
                )),
            ],
        ),
        (
            "the store refuses a take-in that deletes a line, for Holon moved it, and a program cuts another one",
            vec![
                Step::CutAlone(B, Nth(5)),
                Step::Cut(B, Nth(0)),
                Step::Paste(A, FIRST, Shape::AsCut),
                Step::Copy(A, Nth(1)),
                Step::Paste(B, FIRST, Shape::AsCut),
                Step::Holon(Holon::Move(
                    Nth(7),
                    B,
                    Spot {
                        at: Nth(2),
                        below: false,
                    },
                )),
                Step::Take(
                    A,
                    Until::Beside(Holon::Move(
                        Nth(2),
                        A,
                        Spot {
                            at: Nth(0),
                            below: false,
                        },
                    )),
                ),
                Step::Cut(A, Nth(1)),
            ],
        ),
        (
            "a line goes without the one below it, it is pasted two times, and its old file comes back",
            vec![
                Step::CutAlone(B, Nth(0)),
                Step::Paste(C, FIRST, Shape::AsCut),
                Step::Gone(B),
                Step::Take(C, Until::Beside(Holon::Add(A, FIRST))),
                Step::Paste(A, FIRST, Shape::AsCut),
                Step::Restore(B),
            ],
        ),
        (
            "a paste that waits gets a new text, and the file of its line goes",
            went_below_a_paste(vec![Step::Edit(C, Named("z")), Step::Gone(B)]),
        ),
        (
            "the same, and a program saves the file that Holon wrote without the line",
            went_below_a_paste(vec![
                Step::Edit(C, Named("z")),
                Step::Gone(B),
                Step::Write(B),
                Step::Edit(B, Named("y")),
                Step::Take(B, Until::Saved),
            ]),
        ),
        (
            "Holon wrote a file without a line that a paste waits for, and the paste is cut",
            went_below_a_paste(vec![
                Step::Gone(B),
                Step::Write(B),
                Step::Cut(C, Named("z")),
            ]),
        ),
        (
            "Holon wrote a file without two lines that a paste waits for, and the lower one is cut",
            vec![
                Step::Copy(B, Named("y")),
                Step::Paste(C, FIRST, Shape::AsCut),
                Step::Take(C, Until::Saved),
                Step::Gone(B),
                Step::Write(B),
                Step::Cut(C, Named("z")),
            ],
        ),
        (
            "a pasted line is cut after Holon moved the line to it, and the old file goes",
            vec![
                Step::Copy(A, Named("c")),
                Step::Paste(B, below("z"), Shape::AsCut),
                Step::Holon(Holon::Move(Named("e"), A, first())),
                Step::Take(B, Until::Saved),
                Step::Holon(Holon::Move(Named("c"), B, below("z"))),
                Step::Cut(B, Named("z")),
                Step::Gone(A),
            ],
        ),
        (
            "a paste becomes the line, which has an edit in an older file",
            edited_in_old_file().to_vec(),
        ),
        (
            "a stopped take-in brought an edit of a line that Holon moved, and the line is copied",
            copied_after_stop(Until::Stopped).to_vec(),
        ),
        (
            "a stopped take-in brought an edit of a line that Holon moved, and the line is copied, then cut",
            [
                &copied_after_stop(Until::Stopped)[..],
                &[Step::CutAlone(B, Named("z"))],
            ]
            .concat(),
        ),
        (
            "a pasted line goes back to its old page below another one, and the file of its paste goes",
            vec![
                Step::CutAlone(A, Named("x")),
                Step::Paste(B, below("z"), Shape::AsCut),
                Step::Take(B, Until::Saved),
                Step::Holon(Holon::Move(Named("z"), A, below("c"))),
                Step::Gone(B),
            ],
        ),
        (
            "a copied section that waits is cut, and the file of its lines goes",
            vec![
                Step::Copy(A, Named("d")),
                Step::Paste(B, below("z"), Shape::AsCut),
                Step::Take(B, Until::Saved),
                Step::Cut(B, Named("d")),
                Step::Gone(A),
            ],
        ),
        (
            "a line is cut without the one below it, that one stays in the file, and the file goes",
            vec![
                Step::Holon(Holon::Delete(Named("c"))),
                Step::Write(A),
                Step::CopyAlone(A, Named("d")),
                Step::Paste(B, FIRST, Shape::AsCut),
                Step::CutAlone(A, Named("d")),
                Step::Gone(A),
            ],
        ),
        (
            "the store refuses a take-in that deletes a line, and the line is pasted into another file",
            vec![
                Step::CutAlone(B, Named("y")),
                Step::Paste(C, below("w"), Shape::AsCut),
                Step::Cut(B, Named("z")),
                Step::Take(C, Until::Beside(Holon::Add(B, FIRST))),
                Step::Paste(A, FIRST, Shape::AsCut),
            ],
        ),
        (
            "Holon moves a line below another one, its old file goes for a new one, and the other one is cut",
            vec![
                Step::Copy(B, Named("y")),
                Step::Paste(C, FIRST, Shape::AsCut),
                Step::Holon(Holon::Move(Named("d"), B, below("y"))),
                Step::Cut(B, Named("y")),
                Step::Gone(A),
                Step::New(A, FIRST),
            ],
        ),
        (
            "a stopped take-in brought a line, Holon edited it, its old text went on, and the file is gone with its record",
            vec![
                Step::CopyAlone(B, Named("y")),
                Step::Paste(A, after("e"), Shape::AsCut),
                Step::Take(A, Until::Saved),
                Step::CutAlone(B, Named("y")),
                Step::Take(B, Until::Saved),
                Step::Take(A, Until::Stopped),
                Step::Holon(Holon::Edit(Named("y"))),
                Step::Copy(A, Named("y")),
                Step::Paste(B, FIRST, Shape::AsCut),
                Step::Take(B, Until::Saved),
                Step::Gone(A),
            ],
        ),
        (
            "the same, and the cut was read before the file went",
            vec![
                Step::CopyAlone(B, Named("y")),
                Step::Paste(A, after("e"), Shape::AsCut),
                Step::Take(A, Until::Saved),
                Step::CutAlone(B, Named("y")),
                Step::Take(B, Until::Saved),
                Step::Take(A, Until::Stopped),
                Step::Holon(Holon::Edit(Named("y"))),
                Step::Copy(A, Named("y")),
                Step::Paste(B, FIRST, Shape::AsCut),
                Step::Take(B, Until::Saved),
                Step::Cut(A, Named("y")),
                Step::Take(A, Until::Saved),
                Step::Gone(A),
            ],
        ),
        (
            "a stop brought a line, and its new file went",
            vec![
                Step::Copy(B, Nth(0)),
                Step::Paste(A, FIRST, Shape::AsCut),
                Step::Cut(B, Nth(0)),
                Step::Cut(A, Nth(1)),
                Step::Take(A, Until::Stopped),
                Step::Paste(B, FIRST, Shape::AsCut),
                Step::Gone(A),
            ],
        ),
        (
            "the file of a copied line goes, and its paste has a new text",
            vec![
                Step::Copy(A, Nth(0)),
                Step::Paste(B, FIRST, Shape::AsCut),
                Step::Edit(B, Nth(0)),
                Step::Gone(A),
            ],
        ),
        (
            "a line goes without those below it, its old file goes, and a new one lacks them",
            vec![
                Step::CutAlone(B, Named("y")),
                Step::Paste(A, FIRST, Shape::AsCut),
                Step::Gone(B),
                Step::Copy(C, Nth(0)),
                Step::Paste(B, FIRST, Shape::AsCut),
            ],
        ),
        (
            "a line goes without those below it, and they stand in a new file of the page",
            vec![
                Step::CutAlone(B, Named("y")),
                Step::Paste(A, FIRST, Shape::AsCut),
                Step::Copy(B, Named("z")),
                Step::Gone(B),
                Step::Paste(B, FIRST, Shape::AsCut),
            ],
        ),
        (
            "a line goes without those below it, and its old file still has them",
            vec![
                Step::CutAlone(B, Named("y")),
                Step::Paste(A, FIRST, Shape::AsCut),
            ],
        ),
        (
            "a cut line gets a new text in its paste, and its old file goes",
            vec![
                Step::Cut(A, Nth(0)),
                Step::Paste(B, FIRST, Shape::AsCut),
                Step::Edit(B, Nth(0)),
                Step::Gone(A),
            ],
        ),
        (
            "a new file is emptied after a stop, and its line is in another file",
            vec![
                Step::Gone(B),
                Step::Cut(A, Nth(1)),
                Step::Paste(B, FIRST, Shape::AsCut),
                Step::Take(B, Until::Stopped),
                Step::Cut(B, Nth(0)),
                Step::Paste(A, FIRST, Shape::AsCut),
            ],
        ),
        (
            "a new line of a new file goes to another file after a stop",
            vec![
                Step::Gone(B),
                Step::New(B, FIRST),
                Step::Take(B, Until::Stopped),
                Step::Cut(B, Nth(0)),
                Step::Paste(A, FIRST, Shape::AsCut),
            ],
        ),
        (
            "a line below a moved one stays in the page that the line above it left",
            vec![
                Step::CopyAlone(1, Nth(0)),
                Step::Paste(
                    2,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::CutAlone(1, Nth(0)),
                Step::Holon(Holon::Move(
                    Nth(4),
                    0,
                    Spot {
                        at: Nth(7),
                        below: false,
                    },
                )),
                Step::Cut(0, Nth(4)),
                Step::Take(
                    0,
                    Until::Beside(Holon::Add(
                        0,
                        Spot {
                            at: Nth(3),
                            below: true,
                        },
                    )),
                ),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
            ],
        ),
        (
            "a line is edited and cut before a read, and Holon put a line below it",
            vec![
                Step::Edit(1, Nth(2)),
                Step::Cut(0, Nth(5)),
                Step::Paste(
                    2,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Holon(Holon::Move(
                    Nth(8),
                    1,
                    Spot {
                        at: Nth(2),
                        below: false,
                    },
                )),
                Step::Cut(1, Nth(6)),
            ],
        ),
        (
            "a line that Holon placed stays when the line above it goes to another file",
            vec![
                Step::CopyAlone(1, Nth(0)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(1),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::CutAlone(1, Nth(0)),
                Step::Cut(0, Nth(6)),
                Step::Holon(Holon::Edit(Nth(1))),
                Step::Take(0, Until::Saved),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::CutAlone(0, Nth(4)),
                Step::Take(0, Until::Saved),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(0, Nth(0)),
                Step::Holon(Holon::Move(
                    Nth(10),
                    0,
                    Spot {
                        at: Nth(2),
                        below: true,
                    },
                )),
                Step::Take(1, Until::Saved),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
            ],
        ),
        (
            "a stopped take-in made a copy, and its line is cut",
            vec![
                Step::Copy(2, Nth(0)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Take(0, Until::Saved),
                Step::Time,
                Step::Copy(0, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Take(0, Until::Stopped),
                Step::Cut(0, Nth(0)),
                Step::Cut(1, Nth(3)),
                Step::Paste(
                    2,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
            ],
        ),
        (
            "a waiting copy is cut, and Holon makes it the line of that page",
            vec![
                Step::CutAlone(0, Nth(0)),
                Step::Holon(Holon::Add(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                )),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(2),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Copy(1, Nth(2)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Take(1, Until::Beside(Holon::Edit(Nth(0)))),
                Step::Cut(1, Nth(2)),
                Step::Take(
                    2,
                    Until::Beside(Holon::Move(
                        Nth(0),
                        1,
                        Spot {
                            at: Nth(3),
                            below: true,
                        },
                    )),
                ),
            ],
        ),
        (
            "Holon deletes a pasted line below one that it moved",
            vec![
                Step::CopyAlone(0, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(2),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::CutAlone(0, Nth(0)),
                Step::Copy(0, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Take(1, Until::Saved),
                Step::Cut(0, Nth(0)),
                Step::Holon(Holon::Move(
                    Nth(3),
                    0,
                    Spot {
                        at: Nth(3),
                        below: false,
                    },
                )),
                Step::Holon(Holon::Delete(Nth(5))),
            ],
        ),
        (
            "a line is cut above one that a stopped take-in brought, and pasted elsewhere",
            vec![
                Step::Cut(2, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(8),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(1, Nth(1)),
                Step::Take(1, Until::Stopped),
                Step::Cut(1, Nth(2)),
                Step::Take(1, Until::Saved),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
            ],
        ),
        (
            "Holon deletes a line that is pasted at its old place and in another file",
            vec![
                Step::Cut(1, Nth(2)),
                Step::Holon(Holon::Delete(Nth(4))),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(2),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Copy(0, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Edit(0, Nth(8)),
            ],
        ),
        (
            "Holon moves a section below a line that is cut, and a line of it stays or goes along",
            vec![
                Step::Copy(1, Nth(7)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(1),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Holon(Holon::Move(
                    Nth(4),
                    2,
                    Spot {
                        at: Nth(5),
                        below: false,
                    },
                )),
                Step::Cut(1, Nth(7)),
                Step::Holon(Holon::Move(
                    Nth(0),
                    2,
                    Spot {
                        at: Nth(11),
                        below: true,
                    },
                )),
                Step::CopyAlone(0, Nth(5)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::CutAlone(0, Nth(5)),
            ],
        ),
        (
            "a stopped take-in brought a line that goes back to its old place, and Holon deletes it",
            vec![
                Step::Cut(0, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::ChainTurned,
                ),
                Step::Take(1, Until::Stopped),
                Step::Cut(1, Nth(5)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Holon(Holon::Delete(Nth(8))),
            ],
        ),
        (
            "a line of a pasted section is cut while it waits, and its section comes from there",
            vec![
                Step::Holon(Holon::Move(
                    Nth(0),
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                )),
                Step::Copy(0, Nth(9)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(1),
                        below: true,
                    },
                    Shape::AsCut,
                ),
                Step::Take(1, Until::Beside(Holon::Edit(Nth(0)))),
                Step::Cut(0, Nth(9)),
                Step::Copy(0, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Holon(Holon::Move(
                    Nth(11),
                    0,
                    Spot {
                        at: Nth(6),
                        below: false,
                    },
                )),
                Step::Cut(0, Nth(0)),
                Step::Cut(0, Nth(0)),
                Step::Take(0, Until::Saved),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
            ],
        ),
        (
            "a second copy below two waiting copies is cut with them",
            vec![
                Step::Copy(0, Nth(5)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(3),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(0, Nth(1)),
                Step::Holon(Holon::Move(
                    Nth(4),
                    0,
                    Spot {
                        at: Nth(3),
                        below: false,
                    },
                )),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(3),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Take(1, Until::Saved),
                Step::Cut(1, Nth(5)),
                Step::Take(1, Until::Saved),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
            ],
        ),
        (
            "a line below a waiting copy is cut with it",
            vec![
                Step::Copy(0, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(1),
                        below: true,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(0, Nth(0)),
                Step::Copy(1, Nth(0)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(5),
                        below: true,
                    },
                    Shape::AsCut,
                ),
                Step::Take(0, Until::Saved),
                Step::Cut(1, Nth(0)),
                Step::Cut(0, Nth(6)),
                Step::Take(0, Until::Saved),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
            ],
        ),
        (
            "two lines come off a cut line, and one goes below a line that is not there yet",
            vec![
                Step::Cut(0, Nth(5)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(1),
                        below: true,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(1, Nth(3)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(10),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::CutAlone(0, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
            ],
        ),
        (
            "a line that holon put below a line goes with it into another file",
            vec![
                Step::CopyAlone(0, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(1),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::CutAlone(0, Nth(0)),
                Step::Copy(0, Nth(2)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(9),
                        below: true,
                    },
                    Shape::AsCut,
                ),
                Step::Take(
                    1,
                    Until::Beside(Holon::Move(
                        Nth(3),
                        1,
                        Spot {
                            at: Nth(1),
                            below: true,
                        },
                    )),
                ),
                Step::Cut(1, Nth(4)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
            ],
        ),
        (
            "a line that holon moved is cut, put back and edited",
            vec![
                Step::Copy(0, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Holon(Holon::Move(
                    Nth(7),
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                )),
                Step::Cut(0, Nth(0)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(1),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Edit(0, Nth(1)),
            ],
        ),
        (
            "holon edits a line that is cut from its old file and pasted into another one",
            vec![
                Step::New(
                    0,
                    Spot {
                        at: Nth(2),
                        below: false,
                    },
                ),
                Step::Cut(1, Nth(2)),
                Step::Copy(0, Nth(2)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Take(1, Until::Saved),
                Step::Holon(Holon::Move(
                    Nth(10),
                    2,
                    Spot {
                        at: Nth(1),
                        below: false,
                    },
                )),
                Step::Cut(0, Nth(2)),
                Step::Cut(1, Nth(0)),
                Step::Holon(Holon::Delete(Nth(1))),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Holon(Holon::Edit(Nth(4))),
            ],
        ),
        (
            "a copy below a waiting copy is cut with it",
            vec![
                Step::Copy(0, Nth(1)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Copy(0, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(10),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Take(1, Until::Saved),
                Step::Cut(0, Nth(0)),
                Step::Cut(1, Nth(3)),
                Step::Take(1, Until::Saved),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
            ],
        ),
        (
            "a line that holon moved onto its copy is pasted back and edited",
            vec![
                Step::Copy(1, Nth(0)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(2),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(1, Nth(0)),
                Step::Holon(Holon::Move(
                    Nth(4),
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                )),
                Step::Copy(0, Nth(2)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Edit(1, Nth(0)),
            ],
        ),
        (
            "a line that waits goes along with the one above it",
            vec![
                Step::Cut(0, Nth(1)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(0, Nth(3)),
                Step::Take(0, Until::Saved),
                Step::Cut(0, Nth(0)),
                Step::Holon(Holon::Move(
                    Nth(0),
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                )),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
            ],
        ),
        (
            "holon added a line below a section that is pasted into another file",
            vec![
                Step::CutAlone(0, Nth(0)),
                Step::Holon(Holon::Add(
                    1,
                    Spot {
                        at: Nth(2),
                        below: true,
                    },
                )),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(1, Nth(2)),
                Step::Copy(1, Nth(1)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(6),
                        below: true,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(1, Nth(1)),
                Step::Cut(1, Nth(0)),
                Step::Take(0, Until::Saved),
                Step::Paste(
                    2,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(1, Nth(0)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(2),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(0, Nth(11)),
                Step::Take(0, Until::Saved),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
            ],
        ),
        (
            "holon deletes a line and its copy in the same file is edited",
            vec![
                Step::Copy(0, Nth(4)),
                Step::Paste(
                    2,
                    Spot {
                        at: Nth(1),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(2, Nth(1)),
                Step::Holon(Holon::Delete(Nth(7))),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(1),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Edit(0, Nth(3)),
            ],
        ),
        (
            "holon moves a line that is cut from both files that showed it",
            vec![
                Step::Copy(0, Nth(4)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(2),
                        below: false,
                    },
                    Shape::ChainTurned,
                ),
                Step::Take(1, Until::Saved),
                Step::Cut(0, Nth(4)),
                Step::Cut(1, Nth(3)),
                Step::Edit(0, Nth(0)),
                Step::Holon(Holon::Move(
                    Nth(8),
                    1,
                    Spot {
                        at: Nth(4),
                        below: true,
                    },
                )),
            ],
        ),
        (
            "holon edits and moves a cut line whose copy waits",
            vec![
                Step::Edit(0, Nth(4)),
                Step::Copy(0, Nth(4)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Take(0, Until::Saved),
                Step::Holon(Holon::Edit(Nth(7))),
                Step::Cut(0, Nth(4)),
                Step::Cut(1, Nth(1)),
                Step::Take(
                    0,
                    Until::Beside(Holon::Add(
                        0,
                        Spot {
                            at: Nth(1),
                            below: false,
                        },
                    )),
                ),
                Step::Holon(Holon::Move(
                    Nth(8),
                    2,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                )),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
            ],
        ),
        (
            "a copy waits over a write of its file, and its edited original is cut",
            vec![
                Step::Edit(1, Nth(0)),
                Step::Copy(1, Nth(8)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Take(0, Until::Beside(Holon::Edit(Nth(0)))),
                Step::Cut(1, Nth(8)),
                Step::Write(0),
            ],
        ),
        (
            "a second paste has the newer text of a line",
            vec![
                Step::Holon(Holon::Edit(Nth(2))),
                Step::Cut(0, Nth(10)),
                Step::Take(0, Until::Saved),
                Step::Paste(
                    2,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Write(0),
                Step::Cut(0, Nth(2)),
                Step::Paste(
                    2,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Copy(0, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Holon(Holon::Move(
                    Nth(0),
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                )),
                Step::Cut(0, Nth(0)),
            ],
        ),
        (
            "a line above one that a stopped take-in brought is cut",
            vec![
                Step::Copy(1, Nth(2)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(1),
                        below: true,
                    },
                    Shape::AsCut,
                ),
                Step::Take(0, Until::Saved),
                Step::Cut(1, Nth(2)),
                Step::CopyAlone(0, Nth(1)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Take(0, Until::Stopped),
                Step::CutAlone(0, Nth(1)),
                Step::CutAlone(0, Nth(5)),
                Step::Take(0, Until::Saved),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
            ],
        ),
        (
            "holon deletes a line whose own copy is cut",
            vec![
                Step::Copy(1, Nth(2)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::CutAlone(0, Nth(2)),
                Step::Take(0, Until::Saved),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(1),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Time,
                Step::Copy(0, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(1),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Take(1, Until::Saved),
                Step::Take(0, Until::Beside(Holon::Delete(Nth(3)))),
                Step::Cut(0, Nth(0)),
            ],
        ),
        (
            "holon moves a cut line away and back",
            vec![
                Step::Cut(1, Nth(1)),
                Step::Paste(
                    2,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(0, Nth(0)),
                Step::Holon(Holon::Move(
                    Nth(11),
                    2,
                    Spot {
                        at: Nth(2),
                        below: false,
                    },
                )),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(1),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(1, Nth(0)),
                Step::Edit(0, Nth(0)),
                Step::Copy(0, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Holon(Holon::Move(
                    Nth(4),
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                )),
                Step::Take(1, Until::Saved),
                Step::Cut(0, Nth(0)),
            ],
        ),
        (
            "a second paste of a line that holon deleted is edited",
            vec![
                Step::Holon(Holon::Delete(Nth(4))),
                Step::Copy(1, Nth(0)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(5),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(0, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(9),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Edit(1, Nth(0)),
            ],
        ),
        (
            "a take-in stops after an edit of a line that is pasted with its old text",
            vec![
                Step::Copy(0, Nth(1)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Holon(Holon::Delete(Nth(4))),
                Step::Cut(0, Nth(1)),
                Step::Copy(1, Nth(4)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Edit(1, Nth(1)),
                Step::Copy(1, Nth(4)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Take(1, Until::Stopped),
                Step::Cut(1, Nth(4)),
            ],
        ),
        (
            "the last waiting copy of a line that holon moved is cut",
            vec![
                Step::Cut(1, Nth(0)),
                Step::Paste(
                    2,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Copy(0, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Holon(Holon::Delete(Nth(1))),
                Step::Take(
                    1,
                    Until::Beside(Holon::Move(
                        Nth(0),
                        2,
                        Spot {
                            at: Nth(0),
                            below: false,
                        },
                    )),
                ),
                Step::Cut(0, Nth(0)),
                Step::Take(0, Until::Saved),
                Step::Cut(1, Nth(5)),
            ],
        ),
        (
            "holon moves the line above a cut line to another file",
            vec![
                Step::CopyAlone(0, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(9),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::CutAlone(0, Nth(0)),
                Step::Cut(0, Nth(3)),
                Step::Holon(Holon::Move(
                    Nth(8),
                    0,
                    Spot {
                        at: Nth(1),
                        below: false,
                    },
                )),
                Step::Cut(1, Nth(9)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Holon(Holon::Move(
                    Nth(7),
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                )),
            ],
        ),
        (
            "take-in and write joined, read orders differ 1",
            vec![
                Step::Copy(1, Nth(6)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(1, Nth(6)),
                Step::Paste(
                    2,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Holon(Holon::Move(
                    Nth(0),
                    1,
                    Spot {
                        at: Nth(2),
                        below: false,
                    },
                )),
            ],
        ),
        (
            "take-in and write joined, read orders differ 2",
            vec![
                Step::Holon(Holon::Edit(Nth(4))),
                Step::Cut(1, Nth(8)),
                Step::Take(1, Until::Saved),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Holon(Holon::Edit(Nth(0))),
            ],
        ),
        (
            "take-in and write joined, read orders differ 3",
            vec![
                Step::Cut(0, Nth(6)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(1),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Copy(1, Nth(3)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Holon(Holon::Edit(Nth(2))),
                Step::Cut(1, Nth(3)),
                Step::Cut(1, Nth(0)),
                Step::Holon(Holon::Move(
                    Nth(0),
                    0,
                    Spot {
                        at: Nth(5),
                        below: false,
                    },
                )),
                Step::Paste(
                    2,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Take(
                    0,
                    Until::Beside(Holon::Move(
                        Nth(1),
                        1,
                        Spot {
                            at: Nth(0),
                            below: false,
                        },
                    )),
                ),
            ],
        ),
        (
            "take-in and write joined, read orders differ 4",
            vec![
                Step::CutAlone(1, Nth(0)),
                Step::Take(1, Until::Saved),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(1),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Copy(0, Nth(0)),
                Step::Paste(
                    2,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Holon(Holon::Edit(Nth(8))),
                Step::Cut(0, Nth(0)),
                Step::Take(0, Until::Saved),
                Step::Holon(Holon::Move(
                    Nth(1),
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                )),
            ],
        ),
        (
            "take-in and write joined, read orders differ 5",
            vec![
                Step::Copy(1, Nth(0)),
                Step::Paste(
                    2,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(1, Nth(0)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Holon(Holon::Move(
                    Nth(0),
                    1,
                    Spot {
                        at: Nth(1),
                        below: true,
                    },
                )),
            ],
        ),
        (
            "take-in and write joined, read orders differ 6",
            vec![
                Step::Copy(0, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(9),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(0, Nth(0)),
                Step::CutAlone(1, Nth(0)),
                Step::Take(1, Until::Stopped),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Copy(1, Nth(4)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(1, Nth(4)),
            ],
        ),
        (
            "a paste on the new page of a moved line, and an edit in its old file",
            vec![
                Step::CopyAlone(0, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Take(
                    0,
                    Until::Beside(Holon::Move(
                        Nth(0),
                        1,
                        Spot {
                            at: Nth(0),
                            below: false,
                        },
                    )),
                ),
                Step::CutAlone(0, Nth(0)),
                Step::Copy(0, Nth(9)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Edit(0, Nth(9)),
            ],
        ),
        (
            "take-in and write joined, read orders differ 8",
            vec![
                Step::Holon(Holon::Edit(Nth(1))),
                Step::Cut(0, Nth(4)),
                Step::Take(0, Until::Saved),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
            ],
        ),
        (
            "holon puts a line below its page while the line above it is on another page",
            vec![
                Step::Cut(1, Nth(0)),
                Step::Holon(Holon::Move(
                    Nth(0),
                    1,
                    Spot {
                        at: Nth(1),
                        below: true,
                    },
                )),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(2),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Holon(Holon::Move(
                    Nth(11),
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                )),
                Step::Cut(1, Nth(0)),
                Step::Take(0, Until::Saved),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
            ],
        ),
        (
            "a line is cut above one that a stopped take-in moved",
            vec![
                Step::CutAlone(0, Nth(4)),
                Step::Paste(
                    2,
                    Spot {
                        at: Nth(1),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(2, Nth(1)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(3),
                        below: true,
                    },
                    Shape::AsCut,
                ),
                Step::Copy(0, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Take(0, Until::Stopped),
                Step::Cut(0, Nth(0)),
                Step::CutAlone(0, Nth(7)),
            ],
        ),
        (
            "a stopped take-in made a line of a copy, and its original has news",
            vec![
                Step::Cut(2, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Copy(0, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::CutAlone(1, Nth(0)),
                Step::Take(1, Until::Saved),
                Step::Paste(
                    2,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Time,
                Step::Cut(1, Nth(0)),
                Step::Take(1, Until::Stopped),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::CutAlone(0, Nth(1)),
            ],
        ),
        (
            "a line that holon edited and moved is cut from its new file, pasted into its old one, and a third file has a copy",
            vec![
                Step::Copy(0, Nth(0)),
                Step::Paste(
                    2,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Take(0, Until::Beside(Holon::Edit(Nth(1)))),
                Step::Cut(0, Nth(0)),
                Step::Holon(Holon::Move(
                    Nth(8),
                    1,
                    Spot {
                        at: Nth(1),
                        below: true,
                    },
                )),
                Step::Write(1),
                Step::Cut(1, Nth(3)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
            ],
        ),
        (
            "holon puts a line below its page, and then the line above it on another page",
            vec![
                Step::Holon(Holon::Move(
                    Nth(1),
                    0,
                    Spot {
                        at: Nth(4),
                        below: false,
                    },
                )),
                Step::Cut(1, Nth(0)),
                Step::Take(
                    0,
                    Until::Beside(Holon::Move(
                        Nth(8),
                        1,
                        Spot {
                            at: Nth(1),
                            below: true,
                        },
                    )),
                ),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(5),
                        below: false,
                    },
                    Shape::AsCut,
                ),
            ],
        ),
        (
            "a section is cut with lines that a stopped take-in brought below it, and these go to another file",
            vec![
                Step::Copy(0, Nth(1)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(5),
                        below: true,
                    },
                    Shape::AsCut,
                ),
                Step::Copy(2, Nth(0)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(2, Nth(0)),
                Step::Copy(2, Nth(0)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(2),
                        below: true,
                    },
                    Shape::AsCut,
                ),
                Step::Take(1, Until::Stopped),
                Step::Cut(2, Nth(0)),
                Step::Cut(1, Nth(4)),
                Step::Take(1, Until::Saved),
                Step::Take(0, Until::Saved),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
            ],
        ),
        (
            "a copy with a new text that waited is cut, and its line is pasted into its old file over the old text",
            vec![
                Step::Edit(0, Nth(1)),
                Step::Copy(0, Nth(1)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(2),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Take(
                    1,
                    Until::Beside(Holon::Move(
                        Nth(0),
                        1,
                        Spot {
                            at: Nth(0),
                            below: false,
                        },
                    )),
                ),
                Step::Cut(0, Nth(1)),
                Step::Copy(1, Nth(5)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(1, Nth(5)),
            ],
        ),
        (
            "a copy with a new text that waited is cut, and its line goes to a third file",
            vec![
                Step::Edit(0, Named("c")),
                Step::Copy(0, Named("c")),
                Step::Paste(1, after("z"), Shape::AsCut),
                Step::Take(
                    1,
                    Until::Beside(Holon::Move(
                        Named("d"),
                        1,
                        Spot {
                            at: Nth(0),
                            below: false,
                        },
                    )),
                ),
                Step::Cut(1, Named("c")),
                Step::Take(1, Until::Saved),
                Step::Cut(0, Named("c")),
                Step::Paste(2, after("w"), Shape::AsCut),
            ],
        ),
        (
            "a copy with a new text that waited is cut, and comes back into the same file",
            vec![
                Step::Edit(0, Named("c")),
                Step::Copy(0, Named("c")),
                Step::Paste(1, after("z"), Shape::AsCut),
                Step::Take(
                    1,
                    Until::Beside(Holon::Move(
                        Named("d"),
                        1,
                        Spot {
                            at: Nth(0),
                            below: false,
                        },
                    )),
                ),
                Step::Cut(1, Named("c")),
                Step::Take(1, Until::Saved),
                Step::Cut(0, Named("c")),
                Step::Paste(1, after("z"), Shape::AsCut),
            ],
        ),
        (
            "a copy with a new text that waited is cut, holon edits the line, and it goes to a third file",
            vec![
                Step::Edit(0, Named("c")),
                Step::Copy(0, Named("c")),
                Step::Paste(1, after("z"), Shape::AsCut),
                Step::Take(
                    1,
                    Until::Beside(Holon::Move(
                        Named("d"),
                        1,
                        Spot {
                            at: Nth(0),
                            below: false,
                        },
                    )),
                ),
                Step::Cut(1, Named("c")),
                Step::Take(1, Until::Saved),
                Step::Cut(0, Named("c")),
                Step::Holon(Holon::Edit(Named("c"))),
                Step::Paste(2, after("w"), Shape::AsCut),
            ],
        ),
        (
            "a section with a new text that waited is cut, only a line below it stays, and the first line goes to a third file",
            vec![
                Step::Edit(0, Named("d")),
                Step::Copy(0, Named("d")),
                Step::Paste(1, after("y"), Shape::AsCut),
                Step::Take(
                    1,
                    Until::Beside(Holon::Move(
                        Named("d"),
                        1,
                        Spot {
                            at: Nth(0),
                            below: false,
                        },
                    )),
                ),
                Step::Cut(1, Named("d")),
                Step::CutAlone(0, Named("d")),
                Step::Take(1, Until::Saved),
                Step::Paste(2, after("w"), Shape::AsCut),
            ],
        ),
        (
            "a waiting copy gets a new text, goes to a third file too and is cut, and its old file still shows the old text",
            vec![
                Step::Copy(0, Named("c")),
                Step::Paste(1, after("z"), Shape::AsCut),
                Step::Edit(1, Named("c")),
                Step::Copy(1, Named("c")),
                Step::Paste(2, after("w"), Shape::AsCut),
                Step::Take(
                    1,
                    Until::Beside(Holon::Move(
                        Named("d"),
                        1,
                        Spot {
                            at: Nth(0),
                            below: false,
                        },
                    )),
                ),
                Step::Take(0, Until::Saved),
                Step::Write(0),
                Step::Cut(1, Named("c")),
                Step::Take(1, Until::Saved),
            ],
        ),
        (
            "a line is cut from its new file while an older file still shows it, and a second paste of it gets a new text",
            vec![
                Step::Copy(2, Nth(0)),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(6),
                        below: true,
                    },
                    Shape::AsCut,
                ),
                Step::Copy(0, Nth(11)),
                Step::Paste(
                    1,
                    Spot {
                        at: Nth(1),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Holon(Holon::Move(
                    Nth(6),
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                )),
                Step::Take(0, Until::Saved),
                Step::Cut(0, Nth(11)),
                Step::Edit(1, Nth(2)),
            ],
        ),
        (
            "a waiting copy with a new text is cut, and the old file is gone with its record",
            vec![
                Step::Edit(0, Named("c")),
                Step::Copy(0, Named("c")),
                Step::Paste(1, after("z"), Shape::AsCut),
                Step::Paste(2, after("w"), Shape::AsCut),
                Step::Take(
                    1,
                    Until::Beside(Holon::Move(
                        Named("d"),
                        1,
                        Spot {
                            at: Nth(0),
                            below: false,
                        },
                    )),
                ),
                Step::Gone(0),
                Step::Cut(1, Named("c")),
                Step::Take(1, Until::Saved),
            ],
        ),
        (
            "Holon edits a line whose old text waits in a paste, and its file is gone with its record",
            vec![
                Step::Holon(Holon::Edit(Named("e"))),
                Step::Copy(0, Named("e")),
                Step::Paste(1, FIRST, Shape::AsCut),
                Step::Take(1, Until::Saved),
                Step::Cut(0, Named("e")),
                Step::Gone(0),
            ],
        ),
        (
            "the same, and the file was read after the cut",
            vec![
                Step::Holon(Holon::Edit(Named("e"))),
                Step::Copy(0, Named("e")),
                Step::Paste(1, FIRST, Shape::AsCut),
                Step::Take(1, Until::Saved),
                Step::Cut(0, Named("e")),
                Step::Take(0, Until::Saved),
                Step::Gone(0),
            ],
        ),
        (
            "the same, and a new text comes to the page",
            vec![
                Step::Holon(Holon::Edit(Named("e"))),
                Step::Copy(0, Named("e")),
                Step::Paste(1, FIRST, Shape::AsCut),
                Step::Take(1, Until::Saved),
                Step::Cut(0, Named("e")),
                Step::Gone(0),
                Step::Copy(2, Named("w")),
                Step::Paste(0, FIRST, Shape::AsCut),
            ],
        ),
        (
            "a paste gets a new text before it is read, and the file of its line is gone with its record",
            vec![
                Step::Holon(Holon::Edit(Named("e"))),
                Step::Copy(0, Named("e")),
                Step::Paste(1, FIRST, Shape::AsCut),
                Step::Edit(1, Named("e")),
                Step::Take(1, Until::Saved),
                Step::Cut(0, Named("e")),
                Step::Gone(0),
            ],
        ),
        (
            "a paste gets a new text, and Holon edits its line after the file is gone with its record",
            vec![
                Step::Copy(0, Named("e")),
                Step::Paste(1, FIRST, Shape::AsCut),
                Step::Edit(1, Named("e")),
                Step::Take(1, Until::Saved),
                Step::Gone(0),
                Step::Holon(Holon::Edit(Named("e"))),
            ],
        ),
        (
            "a line of a page without a file goes along with the one above it",
            vec![
                Step::Cut(0, Named("c")),
                Step::Paste(
                    1,
                    Spot {
                        at: Named("y"),
                        below: true,
                    },
                    Shape::AsCut,
                ),
                Step::CopyAlone(1, Named("y")),
                Step::Paste(0, FIRST, Shape::AsCut),
                Step::Take(1, Until::Saved),
                Step::CutAlone(1, Named("y")),
                Step::Gone(1),
            ],
        ),
        (
            "a file is gone with its record: its lines come back",
            vec![Step::Gone(0)],
        ),
        (
            "a paste waits, and the file of its line is gone with its record",
            vec![
                Step::Copy(2, Named("w")),
                Step::Paste(0, FIRST, Shape::AsCut),
                Step::Take(0, Until::Saved),
                Step::Gone(2),
            ],
        ),
        (
            "a paste waits, the file of its line is gone with its record, and a new text comes there",
            vec![
                Step::Copy(2, Named("w")),
                Step::Paste(0, FIRST, Shape::AsCut),
                Step::Take(0, Until::Saved),
                Step::Gone(2),
                Step::Copy(1, Named("z")),
                Step::Paste(2, FIRST, Shape::AsCut),
            ],
        ),
        (
            "a paste of two lines waits, and the file of these lines is gone with its record",
            vec![
                Step::Copy(1, Named("y")),
                Step::Paste(0, FIRST, Shape::AsCut),
                Step::Take(0, Until::Saved),
                Step::Gone(1),
            ],
        ),
        (
            "a paste that waits cannot be read, and the file of its line is gone with its record",
            vec![
                Step::Copy(2, Named("w")),
                Step::Paste(0, FIRST, Shape::AsCut),
                Step::Take(0, Until::Saved),
                Step::Gone(2),
                Step::Refuse(0),
                Step::Take(2, Until::Saved),
            ],
        ),
        (
            "a paste waits and is cut, and the file of its line is gone with its record",
            vec![
                Step::Copy(0, Named("e")),
                Step::Paste(1, FIRST, Shape::AsCut),
                Step::Take(1, Until::Saved),
                Step::Cut(1, Named("e")),
                Step::Gone(0),
            ],
        ),
        (
            "a line is pasted without those below it, and its old file is gone with its record",
            vec![
                Step::CopyAlone(0, Named("d")),
                Step::Paste(1, after("z"), Shape::AsCut),
                Step::Gone(0),
                Step::Take(1, Until::Saved),
            ],
        ),
        (
            "a line went to another file, and that file is gone with its record",
            vec![
                Step::Cut(0, Named("d")),
                Step::Paste(1, after("z"), Shape::AsCut),
                Step::Take(1, Until::Saved),
                Step::Take(0, Until::Saved),
                Step::Gone(1),
            ],
        ),
        (
            "all lines of a file are cut and its record stays: they are deleted",
            vec![Step::Cut(0, Named("d")), Step::Cut(0, Named("e"))],
        ),
        (
            "a file is gone with its record, and a line of it is pasted into another file",
            vec![
                Step::Copy(0, Named("d")),
                Step::Gone(0),
                Step::Paste(1, after("z"), Shape::AsCut),
            ],
        ),
        (
            "an untouched paste, and Holon edits its line and moves it onto the page of the paste",
            vec![
                Step::Copy(0, Named("x")),
                Step::Paste(1, after("y"), Shape::AsCut),
                Step::Take(1, Until::Saved),
                Step::Cut(0, Named("x")),
                Step::Holon(Holon::Edit(Named("x"))),
                Step::Take(0, Until::Beside(Holon::Move(Named("x"), 1, below("z")))),
                Step::Write(0),
            ],
        ),
        (
            "after a stop a line is pasted back, and the file that it had gone to goes",
            pasted_back_after_stop().to_vec(),
        ),
        (
            "Holon puts x below z, z goes to one file and then the line above z to another",
            below_a_line_that_goes().to_vec(),
        ),
        (
            "open question: w goes with d and c into C, or stays in B",
            vec![
                Step::Holon(Holon::Move(Named("w"), 0, below("x"))),
                Step::Cut(0, Named("d")),
                Step::Holon(Holon::Move(
                    Named("d"),
                    1,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                )),
                Step::Paste(
                    2,
                    Spot {
                        at: Nth(2),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Cut(2, Named("x")),
                Step::Take(0, Until::Saved),
                Step::Paste(
                    0,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                    Shape::AsCut,
                ),
            ],
        ),
    ]
}
// found: end

/// The lines of the pages as "name", "name<parent", "name=text"; "name'" is a
/// copy of the line with an id of its own.
fn end(pages: [&str; N]) -> End {
    let stand = |page: usize, line: &str| {
        let (line, text) = line.split_once('=').unwrap_or((line, ""));
        let (line, parent) = line.split_once('<').unwrap_or((line, NAMES[page]));
        let name = line.trim_end_matches('\'');
        Stand {
            line: id(name),
            page,
            copy: line != name,
            text: if text.is_empty() { name } else { text }.to_string(),
            parent: id(parent),
        }
    };
    let on = |page: usize| pages[page].split_whitespace().map(move |l| stand(page, l));
    End {
        lines: (0..N).flat_map(on).collect(),
        kept: BTreeSet::from(["k".to_string()]),
        told: BTreeSet::from(["k".to_string(), "m".to_string()]),
        place_stood: BTreeMap::new(),
    }
}

/// Each difference that the read order may decide, and beside it the ones that
/// are red: no drawn case ends in most of these.
#[test]
fn only_the_named_differences_of_two_read_orders_are_good() {
    let begin = Begin {
        old: BTreeSet::from(["e0".to_string()]),
        page_gone: BTreeSet::from([id("v")]),
        replaced: BTreeSet::from(["e1".to_string()]),
        free: BTreeSet::from([id("s")]),
        double: BTreeSet::from([id("e")]),
        double_around: BTreeSet::from([id("f")]),
        below_cut: BTreeSet::from([id("g")]),
        below_pasted: BTreeSet::from([id("q")]),
        child_of_pasted: BTreeSet::from([id("t")]),
        cut: ["z", "z1=k", "z2=m"]
            .map(|line| match line.split_once('=') {
                Some((line, text)) => (id(line), Some(text.to_string())),
                None => (id(line), None),
            })
            .into(),
        only_looked: BTreeSet::from([id("z")]),
        parents: BTreeMap::from([(id("a"), id("e")), (id("b"), id("a"))]),
        pasted_again: BTreeSet::from([id("e")]),
        everywhere: BTreeSet::from(["h1".to_string(), "h2".to_string()]),
        two_moves: BTreeSet::from([id("u")]),
    };
    for (one, other, good) in [
        (["d c", "", ""], ["d c", "", ""], Some(vec![])),
        (["d c", "", ""], ["c d", "", ""], Some(vec![PLACES])),
        (["d c", "", ""], ["d c<d", "", ""], Some(vec![PLACES])),
        (["d c", "", ""], ["d", "c", ""], None),
        (["d c", "", ""], ["d c=c2", "", ""], None),
        (["d c", "", ""], ["d", "", ""], None),
        (["d c", "", ""], ["d c n", "", ""], None),
        (["e", "e'", ""], ["e'", "e", ""], Some(vec![HOLDER])),
        (["e", "e'", ""], ["", "e", "e'"], None),
        (["e", "e'", ""], ["e'=e2", "e", ""], None),
        (["e=h", "e'", ""], ["e'", "e=h", ""], Some(vec![HOLDER])),
        (["e a<e", "e'", ""], ["e'", "e a<e", ""], Some(vec![HOLDER])),
        (
            ["e a<e b<a", "e'", ""],
            ["e'", "e a<e b<a", ""],
            Some(vec![HOLDER]),
        ),
        (["e n<e", "e'", ""], ["e'", "e n<e", ""], None),
        (
            ["e a<e", "e'", ""],
            ["a e'", "e", ""],
            Some(vec![HOLDER, PLACES]),
        ),
        (["e a=e0<e", "e'", ""], ["a=k e'", "e", ""], None),
        (["e=e0", "", ""], ["e=k", "", ""], Some(vec![OTHER_TEXT])),
        (["e=e1", "", ""], ["e=k", "", ""], Some(vec![OLDER_TEXT])),
        (["e=e1", "", ""], ["e=h", "", ""], None),
        (["e=e0", "", ""], ["", "e=k", ""], None),
        (["e=h", "", ""], ["e=k", "", ""], None),
        (["d a<d", "", ""], ["d", "a", ""], None),
        (
            ["d z", "", ""],
            ["d", "", ""],
            Some(vec![CUT_LINE, CUT_LINE_LOOKED]),
        ),
        (["d z1", "", ""], ["d", "", ""], Some(vec![CUT_LINE])),
        (["d z2", "", ""], ["d", "", ""], None),
        (["d z", "z'", ""], ["d", "", ""], None),
        (["d z", "", ""], ["d", "z", ""], None),
        (["e", "", ""], ["e", "e'", ""], Some(vec![ONE_MORE])),
        (["", "e", ""], ["e", "e'", ""], Some(vec![ONE_MORE])),
        (["f", "", ""], ["f", "f'", ""], Some(vec![ONE_MORE_AROUND])),
        (["f", "", ""], ["f", "f' f'", ""], None),
        (["r", "", ""], ["r", "r'", ""], None),
        (["r", "", ""], ["", "", ""], None),
        (["g", "", ""], ["", "g", ""], Some(vec![ALONG])),
        (["g", "", ""], ["", "g=h", ""], None),
        (["g", "", ""], ["", "", ""], None),
        (["q", "", ""], ["", "q", ""], Some(vec![ALONG_PASTED])),
        (["t", "", ""], ["", "t", ""], Some(vec![CHILD_OF_PASTED])),
        (["t", "", ""], ["", "t=h", ""], None),
        (["t", "", ""], ["", "", ""], None),
        (["t", "", ""], ["t", "t'", ""], None),
        (["v", "", ""], ["v", "v'", ""], Some(vec![ONE_MORE_GONE])),
        (["", "v", ""], ["v", "v'", ""], Some(vec![ONE_MORE_GONE])),
        (["v", "", ""], ["v", "v'", "v'"], None),
        (["v", "", ""], ["", "", ""], None),
        (["q", "", ""], ["", "q=h", ""], None),
        (["q", "", ""], ["", "", ""], None),
        (["", "", "e"], ["e", "e'", ""], None),
        (["u'", "", "u"], ["u", "u'", ""], Some(vec![TWO_MOVES])),
        (["u", "", ""], ["", "u", ""], Some(vec![TWO_MOVES])),
        (["u", "", ""], ["", "u=h", ""], None),
        (["u", "", ""], ["", "", ""], None),
        (["u'", "", "u=h"], ["u", "u'", ""], None),
        (["u'", "", "u"], ["u", "", ""], None),
        (["d", "", ""], ["d", "d'", ""], None),
        (["e", "", ""], ["e", "e'", "e'"], None),
        (["e=h", "", ""], ["e=h", "e'=e0", ""], Some(vec![ONE_MORE])),
        (["e=h", "", ""], ["e=h", "e'=k", ""], Some(vec![ONE_MORE])),
        (["e=h", "", ""], ["e=h", "e'=e2", ""], None),
        (
            ["e=h", "", ""],
            ["e=h", "e'=e1", ""],
            Some(vec![ONE_MORE_OLD]),
        ),
        (["e=e1", "", ""], ["e=h", "e'=e1", ""], None),
        (
            ["e=e1", "", ""],
            ["e=h1", "e'=e1", ""],
            Some(vec![ONE_MORE, TEXT_IN_PASTE]),
        ),
        (["e=e1", "", ""], ["e=h", "", ""], None),
        (["d=h1", "", ""], ["d=h2", "", ""], None),
        (["d=h", "", ""], ["d=h", "d'=e1", ""], None),
        (["e=e0", "", ""], ["e=h", "e'=h", ""], None),
        (["s", "", ""], ["", "s", ""], Some(vec![AFTER_STOP])),
        (["s e", "", ""], ["", "s e", ""], None),
    ] {
        for (one, other) in [(one, other), (other, one)] {
            let got = differ(&end(one), &end(other), &begin);
            let wanted = good.as_ref().map(|kinds| kinds.iter().copied().collect());
            assert_eq!(got.clone().ok(), wanted, "{one:?} {other:?}: {got:?}");
        }
    }
}

/// Each rule for one read order sees a world that breaks only this rule.
#[test]
fn a_world_that_breaks_one_rule_is_red() {
    type Break = fn(&mut World);
    fn everywhere(world: &mut World, change: impl Fn(&mut Doc)) {
        for f in 0..N {
            change(&mut world.now.store.pages[f]);
            change(&mut world.now.files[f].text);
        }
    }
    fn drop_line(world: &mut World, name: &str) {
        everywhere(world, |doc| {
            if doc.get(&id(name)).is_some() {
                doc.cut(&id(name));
            }
        });
    }
    fn add_line(world: &mut World, name: &str, text: &str) {
        let line = Line {
            id: id(name),
            parent: id("C"),
            text: text.to_string(),
        };
        everywhere(world, |doc| {
            if doc.page == id("C") {
                doc.lines.push(line.clone());
            }
        });
    }
    let steps = [
        Step::Edit(A, Named("e")),
        Step::Cut(B, Named("z")),
        Step::Cut(A, Named("x")),
        Step::Paste(B, after("y"), Shape::AsCut),
    ];
    let holon = [Step::Holon(Holon::Move(Named("c"), A, below("e")))];
    let parent_moved_too = [
        Step::Holon(Holon::Move(Named("c"), A, after("e"))),
        Step::Holon(Holon::Move(Named("d"), B, after("y"))),
    ];
    let cut_and_moved = [
        Step::Holon(Holon::Move(Named("d"), B, after("y"))),
        Step::Cut(A, Named("d")),
    ];
    fn lose_e(world: &mut World) {
        world.now.kept.clear();
        world.now.noted.clear();
        everywhere(world, |doc| {
            (doc.lines.iter_mut().filter(|l| l.text == "e")).for_each(|l| l.text = "w".into())
        });
    }
    let copy = [
        Step::Copy(A, Named("e")),
        Step::Paste(B, after("y"), Shape::AsCut),
    ];
    let edited = [Step::Edit(B, Named("e"))];
    let not_deleted = [&copy[..], &edited].concat();
    let deleted = [Step::Holon(Holon::Delete(Named("e")))];
    let second = [Step::Paste(C, after("w"), Shape::AsCut)];
    let pasted_too = [&deleted[..], &copy, &second, &edited].concat();
    let gone = [Step::Gone(A)];
    let cut_then_gone = [
        Step::Cut(A, Named("e")),
        Step::Paste(B, after("y"), Shape::AsCut),
        Step::Gone(A),
    ];
    let cut_and_edited = [&cut_then_gone[..2], &edited].concat();
    let all_cut = [Step::Cut(A, Named("d")), Step::Cut(A, Named("e"))];
    let moved_and_gone = [
        Step::Cut(A, Named("d")),
        Step::Paste(B, after("y"), Shape::AsCut),
        Step::Take(B, Until::Saved),
        Step::Gone(B),
    ];
    // The record of A knows a cut that no take-in saw.
    let cut_and_gone = [&cut_and_moved[..], &[Step::Gone(B)]].concat();
    let holon_moved_on = [
        Step::Holon(Holon::Move(Named("c"), B, below("z"))),
        Step::Gone(A),
    ];
    let edited_in_old_file = edited_in_old_file();
    let below_moved =
        cut_below_a_moved_line(&[Step::Holon(Holon::Move(Named("z"), B, after("d")))]);
    let below_typed = cut_below_a_moved_line(&[Step::Holon(Holon::Edit(Named("z")))]);
    // Then the person saw the line in the file of its page, and cut it.
    let back_and_cut = [
        &both_files_of_a_copy_go()[..],
        &[
            Step::Take(A, Until::Saved),
            Step::Write(A),
            Step::CutAlone(A, Named("x")),
        ],
    ]
    .concat();
    let seen_cut = both_files_of_a_seen_cut_go();
    let breaks: [(&[Step], &str, Break); 30] = [
        // No new file of the person lacks the line.
        (&seen_cut, "LOST: the text z", |w| drop_line(w, "z")),
        (&below_moved, "LOST: the line z", |w| drop_line(w, "z")),
        (&below_typed, "LOST: the line z", |w| {
            let typed = w.now.store.line(&id("z")).map(|l| l.text.clone());
            w.now.kept.extend(typed);
            drop_line(w, "z");
        }),
        (&back_and_cut, "BACK: the line x", |w| {
            w.told.clear();
            w.now.stays.clear();
            add_line(w, "x", "x");
        }),
        // Without the edit nothing took the place of the old text.
        (&edited_in_old_file, "LOST: the text c", |w| {
            w.now.noted.clear();
            w.now.kept.clear();
            everywhere(w, |doc| {
                (doc.lines.iter_mut().filter(|l| l.text == "t1")).for_each(|l| l.text = "w".into())
            });
        }),
        (&holon_moved_on, "LOST: the text c", |w| {
            everywhere(w, |doc| {
                (doc.lines.iter_mut().filter(|l| l.text == "c")).for_each(|l| l.text = "w".into())
            });
        }),
        (&cut_and_gone, "BACK: the line", |w| w.told.clear()),
        (&moved_and_gone, "BACK: the line d", |w| {
            for file in [false, true] {
                let docs = if file {
                    let [a, b, _] = &mut w.now.files;
                    [&mut a.text, &mut b.text]
                } else {
                    let [a, b, _] = &mut w.now.store.pages;
                    [a, b]
                };
                let [a, b] = docs;
                let lines = b.cut(&id("d"));
                let at = Place {
                    parent: id("A"),
                    after: None,
                };
                a.put(lines, &at).unwrap();
            }
        }),
        (&gone, "LOST: the line e", |w| {
            w.now.kept.insert("e".to_string());
            drop_line(w, "e");
        }),
        (&gone, "OTHER LINES", |w| {
            drop_line(w, "e");
            add_line(w, "e", "e");
        }),
        (&all_cut, "BACK: the line e", |w| add_line(w, "e", "e")),
        (&not_deleted, "LOST: the text e", lose_e),
        (&pasted_too, "LOST: the text e", lose_e),
        (&cut_and_moved, "BACK: the line", |w| w.told.clear()),
        (&steps, "LOST: the line", |w| {
            drop_line(w, "e");
            w.now.kept.insert("t1".to_string());
        }),
        (&steps, "LOST: the text", |w| {
            everywhere(w, |doc| {
                (doc.lines.iter_mut().filter(|l| l.text == "t1")).for_each(|l| l.text = "w".into())
            });
        }),
        (&steps, "BACK: the line", |w| add_line(w, "z", "z")),
        (&steps, "BACK: the text", |w| {
            w.now.kept.insert("t1".to_string());
            everywhere(w, |doc| {
                (doc.lines.iter_mut().filter(|l| l.text == "t1")).for_each(|l| l.text = "e".into())
            });
        }),
        (&steps, "NEW", |w| add_line(w, "q", "w")),
        (&steps, "APART", |w| {
            w.now.files[A].text.cut(&id("e"));
        }),
        (&steps, "WAITS", |w| {
            w.now.files[A].marks.insert(id("e"), LineMark::Copy);
        }),
        (&holon, "UNDONE", |w| {
            everywhere(w, |doc| {
                (doc.lines.iter_mut().filter(|l| l.id == id("c"))).for_each(|l| l.parent = id("A"))
            });
        }),
        (&parent_moved_too, "UNDONE", |w| {
            everywhere(w, |doc| {
                (doc.lines.iter_mut().filter(|l| l.id == id("c"))).for_each(|l| l.parent = id("e"))
            });
        }),
        (&steps, "NEEDLESS", |w| {
            w.now.kept.insert("w".to_string());
        }),
        (&cut_then_gone, "NEEDLESS", |w| {
            w.now.kept.insert("e".to_string());
        }),
        (&cut_and_edited, "NEEDLESS", |w| {
            w.now.kept.insert("e".to_string());
        }),
        (&steps, "NEEDLESS", |w| {
            w.now.noted.insert("e".to_string());
        }),
        (&steps, "NEEDLESS", |w| {
            w.told.insert(id("x"), 1);
        }),
        (&steps, "OTHER LINES", |w| {
            let x = w.now.store.pages[B].cut(&id("x"));
            w.now.files[B].text.cut(&id("x"));
            w.now.store.pages[C].lines.extend(x.clone());
            w.now.files[C].text.lines.extend(x);
        }),
        (&steps, "OTHER PLACES", |w| {
            everywhere(w, |doc| {
                if doc.page == id("B") {
                    doc.lines.reverse();
                }
            });
        }),
    ];
    // Only a line that no file showed, or that Holon changed since, goes along
    // with the one above it, and only to a place below that one.
    let moves_y = [
        Step::CutAlone(B, Named("y")),
        Step::Paste(C, first(), Shape::AsCut),
    ];
    // z stood below y on a page whose file went: it stays on that page.
    let and_gone = [
        moves_y[0],
        Step::Paste(A, first(), Shape::AsCut),
        Step::Gone(B),
    ];
    let along: [(&[Step], &str, Break); 2] = [
        (&and_gone[..], "OTHER LINES", |w: &mut World| {
            let z = w.now.store.pages[B].cut(&id("z"));
            w.now.files[B].text.cut(&id("z"));
            let on_top = Place {
                parent: id("A"),
                after: None,
            };
            for doc in [&mut w.now.store.pages[A], &mut w.now.files[A].text] {
                doc.put(z.clone(), &on_top).unwrap();
            }
        }),
        (&moves_y[..], "OTHER LINES", |w: &mut World| {
            for doc in [&mut w.now.store.pages[B], &mut w.now.files[B].text] {
                doc.cut(&id("z"));
            }
            for doc in [&mut w.now.store.pages[C], &mut w.now.files[C].text] {
                let below_y = Place {
                    parent: id("y"),
                    after: None,
                };
                let z = Line {
                    id: id("z"),
                    parent: id("y"),
                    text: "z".to_string(),
                };
                doc.put(vec![z], &below_y).unwrap();
            }
        }),
    ];
    for (steps, rule, change) in breaks.into_iter().chain(along) {
        let mut begin = World::new(&START);
        steps.iter().for_each(|step| begin.step(*step));
        let mut world = begin.clone();
        world.settle([A, B, C], &mut String::new()).unwrap();
        world.check(&begin, false).unwrap();
        nothing_twice(&begin, &[world.end()]).unwrap();
        change(&mut world);
        let red = world.check(&begin, false).expect_err(rule);
        assert!(red.starts_with(rule), "{rule}: {red}");
    }

    // One more copy is good only when file and record went, and no take-in had
    // read the paste.
    let copied = [
        Step::Copy(A, Named("d")),
        Step::Paste(B, after("y"), Shape::AsCut),
    ];
    let only_file = [Step::Cut(A, Named("d")), Step::Cut(A, Named("e"))];
    let read_before = [Step::Take(B, Until::Saved), Step::Gone(A)];
    for (then, good) in [
        (&gone[..], true),
        (&only_file, false),
        (&read_before, false),
    ] {
        let mut begin = World::new(&START);
        copied.iter().chain(then).for_each(|step| begin.step(*step));
        let [once, twice] = [["", "d", ""], ["d", "d'", ""]].map(end);
        let got = differ(&once, &twice, &begin.known(&[once.clone(), twice.clone()]));
        match got {
            Ok(used) => assert!(good && used.contains(ONE_MORE_GONE), "{then:?}: {used:?}"),
            Err(red) => assert!(!good && red.starts_with("ORDER"), "{then:?}: {red}"),
        }
    }

    // Two places are good only when Holon moved the line, and no take-in had
    // read the paste.
    let to_c = Step::Holon(Holon::Move(Named("d"), C, after("w")));
    let read = Step::Take(B, Until::Saved);
    for (then, good) in [
        (&[to_c][..], true),
        (&[], false),
        (&[read, Step::Time, read, to_c], false),
    ] {
        let mut begin = World::new(&START);
        copied.iter().chain(then).for_each(|step| begin.step(*step));
        let [one, other] = [["d'", "", "d"], ["d", "d'", ""]].map(end);
        let got = differ(&one, &other, &begin.known(&[one.clone(), other.clone()]));
        match got {
            Ok(used) => assert!(good && used.contains(TWO_MOVES), "{then:?}: {used:?}"),
            Err(red) => assert!(!good && red.starts_with("ORDER"), "{then:?}: {red}"),
        }
    }
    let moved = [
        Step::Cut(A, Named("d")),
        Step::Paste(B, after("y"), Shape::AsCut),
    ];
    let read_a = Step::Take(A, Until::Saved);
    for (then, good) in [
        (&[to_c][..], true),
        (&[], false),
        (&[read, read_a, to_c], false),
    ] {
        let mut begin = World::new(&START);
        moved.iter().chain(then).for_each(|step| begin.step(*step));
        let [one, other] = [["", "d", ""], ["", "", "d"]].map(end);
        let got = differ(&one, &other, &begin.known(&[one.clone(), other.clone()]));
        match got {
            Ok(used) => assert!(good && used.contains(TWO_MOVES), "{then:?}: {used:?}"),
            Err(red) => assert!(!good && red.starts_with("ORDER"), "{then:?}: {red}"),
        }
    }

    let begin = World::new(&START);
    let [once, twice] = [["e", "", ""], ["e", "e'", ""]].map(end);
    nothing_twice(&begin, &[once, twice.clone()]).unwrap();
    nothing_twice(&begin, &[twice]).expect_err("two lines, and nobody copied one");

    let mut begin = World::new(&START);
    begin.step(Step::Copy(A, Named("x")));
    begin.step(Step::Gone(A));
    begin.step(Step::Paste(B, after("z"), Shape::AsCut));
    let row_not_marked = {
        let mut begin = begin.clone();
        begin.step(Step::Restore(A));
        begin
    };
    begin.step(Step::Take(B, Until::Saved));
    begin.step(Step::Restore(A));
    let two = [end(["x'", "x", ""])];
    assert!((nothing_twice(&begin, &two).unwrap()).contains(RESTORED_TWICE));
    let used = nothing_twice(&row_not_marked, &two).unwrap();
    assert!(!used.contains(RESTORED_TWICE), "{used:?}");
    begin.step(Step::Cut(B, Named("x")));
    nothing_twice(&begin, &two).expect_err("one file shows the line");

    // A line that a stopped take-in brought comes back below `e`; nobody cut
    // `e`.
    let mut begin = World::new(&START);
    begin.step(Step::New(A, below("e")));
    begin.step(Step::Take(A, Until::Stopped));
    begin.step(Step::Cut(A, Named("n1")));
    assert!(begin.come_back().contains(&id("e")));
    nothing_twice(&begin, &[end(["e n1<e", "e'", ""])]).expect_err("nobody cut the line");

    // One line more, and only when the take-in of the edit was stopped.
    let [stopped, saved] = [Until::Stopped, Until::Saved].map(|first| {
        let mut begin = World::new(&START);
        (copied_after_stop(first).iter()).for_each(|step| begin.step(*step));
        begin
    });
    let mut world = stopped.clone();
    world.settle([A, B, C], &mut String::new()).unwrap();
    let mut end = world.end();
    let used = nothing_twice(&stopped, &[end.clone()]).unwrap();
    assert!(used.contains(EDIT_AFTER_STOP_TWICE), "{used:?}");
    nothing_twice(&saved, &[end.clone()]).expect_err("the record knows the edit");
    let again = end.of(&id("z"))[0].clone();
    end.lines.push(again);
    nothing_twice(&stopped, &[end]).expect_err("two lines more");

    // A paste beside its line needs one note, in each order.
    let mut begin = World::new(&START);
    (pasted_twice_then_cut().iter()).for_each(|step| begin.step(*step));
    let mut world = begin.clone();
    world.settle([A, B, C], &mut String::new()).unwrap();
    let told = world.end();
    let used = nothing_twice(&begin, std::slice::from_ref(&told)).unwrap();
    assert!(used.contains(TWICE_TOLD), "{used:?}");
    for notes in [0, 2] {
        let mut other = told.clone();
        other.place_stood.insert(id("c"), notes);
        nothing_twice(&begin, &[told.clone(), other]).expect_err("not one note");
    }

    let after_steps = |steps: [Step; 6]| {
        let mut begin = World::new(&START);
        steps.into_iter().for_each(|step| begin.step(step));
        begin
    };
    // A paste back is unseen only when no record knows that the line had gone.
    let mut begin = after_steps(pasted_back_after_stop());
    let mut world = begin.clone();
    world.settle([A, B, C], &mut String::new()).unwrap();
    let used = world.check(&begin, true).unwrap();
    assert!(used.contains(PASTE_AFTER_STOP), "{used:?}");
    begin.person.unmarked.clear();
    let red = world.check(&begin, true).unwrap_err();
    assert!(red.starts_with("OTHER LINES"), "{red}");

    // No take-in read that y was cut, so its paste takes only itself: x stays.
    let begin = after_steps(below_a_line_that_goes());
    let mut world = begin.clone();
    world.settle([C, A, B], &mut String::new()).unwrap();
    world.check(&begin, true).unwrap();
    assert_eq!(world.now.store.page_of(&id("x")), Some(B));

    // After a stop a text may go for an edit of the person, not for one of
    // Holon.
    for in_holon in [false, true] {
        let mut begin = World::new(&START);
        begin.step(Step::Edit(A, Named("e")));
        begin.step(Step::Take(A, Until::Stopped));
        begin.person.gone.remove("e");
        begin.person.by_holon.insert("t1".to_string(), in_holon);
        let mut world = begin.clone();
        world.settle([A, B, C], &mut String::new()).unwrap();
        match world.check(&begin, true) {
            Ok(used) => assert!(!in_holon && used.contains(TEXT_AFTER_STOP), "{used:?}"),
            Err(red) => assert!(in_holon && red == "LOST: the text e", "{red}"),
        }
    }
}

/// The records are the same when the person cuts the line before Holon moves it
/// to that file and after it, so both have one note.
#[test]
fn a_line_that_goes_back_to_its_old_file_has_one_note() {
    let top = Spot {
        at: Nth(0),
        below: false,
    };
    let to = |page| Step::Holon(Holon::Move(Named("x"), page, top));
    let cut = Step::Cut(A, Named("x"));
    let take = Step::Take(B, Until::Saved);
    for steps in [
        vec![to(B), take, Step::Write(B), cut, to(A)],
        vec![to(B), take, Step::Write(B), to(A), cut],
        vec![to(B), Step::Write(B), Step::Cut(B, Named("x"))],
    ] {
        let mut log = String::new();
        let (seen, result) = run(&(START, steps), &mut log);
        assert!(result.is_ok(), "{result:?}\n{log}");
        assert!(seen.contains_key(BACK_TO_OTHER_FILE), "{log}");
    }
}

/// The person edits, and cuts lines and pastes them one time; Holon changes
/// nothing: each line stands one time, in its file, in each read order.
#[test]
fn a_line_that_only_the_person_moves_stands_once_in_its_file() {
    let read = prop_oneof![
        file().prop_map(|f| Step::Take(f, Until::Saved)),
        file().prop_map(Step::Write),
        Just(Step::Time),
    ];
    let read = || prop::collection::vec(read.clone(), 0..3);
    let edit = prop_oneof![
        (file(), pick()).prop_map(|(f, l)| Step::Edit(f, l)),
        (file(), spot()).prop_map(|(f, s)| Step::New(f, s)),
    ];
    let moved = (two_files(), pick(), any::<bool>(), read(), spot(), shape()).prop_map(
        |((f, g), line, alone, between, spot, shape)| {
            let cut = if alone { Step::CutAlone } else { Step::Cut };
            [
                vec![cut(f, line)],
                between,
                vec![Step::Paste(g, spot, shape)],
            ]
            .concat()
        },
    );
    let part = prop_oneof![
        3 => moved,
        1 => edit.prop_map(|step| vec![step]),
        1 => read(),
    ];
    let cases = prop::collection::vec(part, 1..6).prop_map(|parts| parts.concat());
    let mut config = Config::default();
    config.cases *= 8;
    config.failure_persistence = None;
    config.rng_seed = RngSeed::Fixed(seed());
    let check = |steps: Vec<Step>| {
        let mut world = World::new(&START);
        for step in &steps {
            if let Step::Cut(..) | Step::CutAlone(..) = step {
                world.person.clip.clear();
            }
            world.step(*step);
        }
        let took = steps.iter().any(|s| matches!(s, Step::Take(..)));
        let mut log = world.show();
        let (seen, result) = all_orders(&world, took, &mut log);
        prop_assert!(result.is_ok(), "{result:?}\n{log}");
        for kind in [
            HOLDER,
            ONE_MORE,
            ONE_MORE_AROUND,
            ONE_MORE_GONE,
            ONE_MORE_OLD,
            ALONG,
            ALONG_PASTED,
            CHILD_OF_PASTED,
            OTHER_TEXT,
            OLDER_TEXT,
            TEXT_IN_PASTE,
            CUT_LINE,
            AFTER_STOP,
            CUT_AFTER_STOP,
            CUT_AFTER_STOP_TWICE,
        ] {
            prop_assert!(!seen.contains_key(kind), "{kind}\n{log}");
        }
        Ok(())
    };
    // Moved away and back again before Holon writes the first file.
    let (cut, paste) = (
        |f| Step::Cut(f, Named("w")),
        |f| Step::Paste(f, FIRST, Shape::AsCut),
    );
    let take = Step::Take(B, Until::Saved);
    for before in [vec![], vec![take]] {
        let back = vec![cut(C), paste(B), take, cut(B), paste(C)];
        let steps = [back, before, vec![Step::Write(C)]].concat();
        check(steps).unwrap_or_else(|e| panic!("{e}"));
    }
    let red = TestRunner::new(config).run(&cases, check);
    red.unwrap_or_else(|e| panic!("{e}"));
}

/// `RANDOM_SEED=<number>` gives the cases of that seed again, `new` other ones.
pub(crate) fn seed() -> u64 {
    match std::env::var("RANDOM_SEED").as_deref() {
        Err(_) => 1,
        Ok("new") => std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64,
        Ok(seed) => (seed.parse()).unwrap_or_else(|e| panic!("RANDOM_SEED={seed}: {e}")),
    }
}

const SIZES: [(usize, &str); 3] = [
    (3, "up to 3 steps"),
    (6, "4 to 6 steps"),
    (usize::MAX, "more steps"),
];

const RUNNERS: u64 = 8;
/// Of each runner, for each case that `PROPTEST_CASES` asks for.
const FACTOR: u32 = 20;

#[test]
#[ignore = "known red: Keep each text when copies of one line stand in several files"]
fn a_line_in_more_than_one_file_is_never_lost_or_doubled() {
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let quiet = PANIC.with_borrow_mut(|panic| {
            panic
                .as_mut()
                .map(|text| *text = info.to_string())
                .is_some()
        });
        if !quiet {
            before(info);
        }
    }));
    // Of the random cases, by the number of their steps.
    let counts: [Mutex<BTreeMap<&str, usize>>; 3] = Default::default();
    let count = |steps: usize, more: BTreeMap<&'static str, usize>| {
        let mut counts = counts[SIZES.iter().filter(|(to, _)| steps > *to).count()]
            .lock()
            .unwrap();
        for (name, n) in more {
            *counts.entry(name).or_default() += n;
        }
    };
    let mut reds = 0;
    let mut of_fixed = BTreeSet::new();
    let mut shown = BTreeMap::from(
        [
            ALONG_PASTED,
            CHILD_OF_PASTED,
            ONE_MORE_GONE,
            PASTE_AFTER_STOP,
            STANDS_AGAIN,
            BELOW_A_MOVED_CUT,
            RESTORED_TWICE,
            KEPT_OF_GONE,
            TWO_MOVES,
            TEXT_OF_PASTE,
            EDIT_AFTER_STOP_TWICE,
            TWICE_TOLD,
        ]
        .map(|n| (n, 0)),
    );
    for (name, case) in fixed() {
        let mut log = String::new();
        let (seen, result) = run_caught(&case, &mut log);
        for (class, n) in &mut shown {
            *n += usize::from(seen.contains_key(class));
        }
        of_fixed.extend(seen.into_keys());
        if let Err(e) = result {
            reds += 1;
            println!("RED fixed \"{name}\": {e}\n{log}");
        }
    }
    for (class, n) in &shown {
        println!("SHOWN by {n} fixed cases: {class}");
    }
    let seed = seed();
    println!("SEEDS {seed} and {} more", RUNNERS - 1);
    let cases = Config::default().cases;
    let red_of = |case: &Case| run_caught(case, &mut String::new()).1.err();
    let found: Mutex<BTreeMap<String, (usize, Case)>> = Mutex::default();
    std::thread::scope(|scope| {
        for at in 0..RUNNERS {
            let (red_of, found, count) = (&red_of, &found, &count);
            scope.spawn(move || {
                let config = Config {
                    cases: if cases == 1 { 1 } else { cases * FACTOR },
                    failure_persistence: None,
                    rng_seed: RngSeed::Fixed(seed.wrapping_add(at)),
                    ..Config::default()
                };
                let done = TestRunner::new(config).run(&drawn(at % 2 == 0), |mut case| {
                    let (seen, result) = run_caught(&case, &mut String::new());
                    count(case.1.len(), seen);
                    let Err(why) = result else {
                        return Ok(());
                    };
                    let kind = kind_of(&why);
                    let mut at = 0;
                    while at < case.1.len() {
                        let mut less = case.clone();
                        less.1.remove(at);
                        if red_of(&less).is_some_and(|why| kind_of(&why) == kind) {
                            (case, at) = (less, 0);
                        } else {
                            at += 1;
                        }
                    }
                    let class = format!("{kind} | {}", kinds(&case.1));
                    let mut found = found.lock().unwrap();
                    let one = found.entry(class).or_insert_with(|| (0, case.clone()));
                    one.0 += 1;
                    if case.1.len() < one.1.1.len() {
                        one.1 = case;
                    }
                    Ok(())
                });
                done.unwrap();
            });
        }
    });
    let mut found: Vec<_> = found.into_inner().unwrap().into_iter().collect();
    let weight = |class: &str| {
        let first = ["LOST", "TWICE"].iter().position(|c| class.starts_with(c));
        first.unwrap_or(2)
    };
    found.sort_by_key(|(class, (n, case))| (weight(class), case.1.len(), std::cmp::Reverse(*n)));
    reds += found.len();
    for (class, (n, _)) in &found {
        println!("CLASS {n} times: {class}");
    }
    for (class, (_, case)) in found.iter().take(10) {
        let mut log = String::new();
        let why = run_caught(case, &mut log).1.unwrap_err();
        println!("RED random: {why}\nof {class}\n{log}");
    }
    let mut fates: BTreeMap<&str, usize> = BTreeMap::new();
    let show = |of: &str, counts: &BTreeMap<&str, usize>| {
        let n = |name: &str| counts.get(name).copied().unwrap_or(0);
        for name in [
            PLACES,
            HOLDER,
            ONE_MORE,
            ONE_MORE_AROUND,
            ONE_MORE_GONE,
            ONE_MORE_OLD,
            ALONG,
            ALONG_PASTED,
            CHILD_OF_PASTED,
            OTHER_TEXT,
            OLDER_TEXT,
            TEXT_IN_PASTE,
            CUT_LINE,
            CUT_LINE_LOOKED,
            BACK_TO_OTHER_FILE,
            CUT_AFTER_STOP,
            CUT_AFTER_STOP_TWICE,
            EDIT_AFTER_STOP_TWICE,
            TWICE_TOLD,
            TEXT_AFTER_STOP,
            TEXT_OF_PASTE,
            MOVE_AFTER_STOP,
            BACK_AT_ITS_PLACE,
            AFTER_STOP,
            UNSEEN_PASTE,
            PASTED_BACK,
            LEFT_BEFORE,
            PASTE_AFTER_STOP,
            CUT_BESIDE_NEW,
            STANDS_AGAIN,
            BELOW_A_MOVED_CUT,
            RESTORED_TWICE,
            BACK_BELOW,
            EDITED_ORIGINAL,
            KEPT_OF_GONE,
            TWO_MOVES,
        ] {
            let share = 100.0 * n(name) as f64 / n(CASES) as f64;
            println!("SHARE {of}, {} cases, {name}: {share:.2} of 100", n(CASES));
        }
    };
    for (counts, (_, of)) in counts.into_iter().zip(SIZES) {
        let counts = counts.into_inner().unwrap();
        show(of, &counts);
        for (name, n) in counts {
            *fates.entry(name).or_default() += n;
        }
    }
    show("all", &fates);
    println!("FATES {fates:?}");
    assert_eq!(reds, 0, "the cases above are red");
    for (class, n) in shown {
        assert!(n > 0, "no fixed case shows it any more: {class}");
    }
    if cases > 1 {
        for name in FATES.into_iter().chain([GONE, WRITTEN_AGAIN]) {
            assert!(fates.contains_key(name), "{name} never came up");
        }
    }
    assert!(
        of_fixed.contains(BACK_AT_ITS_PLACE),
        "no fixed case shows it any more"
    );
    assert!(
        of_fixed.contains(EDITED_ORIGINAL),
        "no fixed case has this limit"
    );
}

fn words(text: &str) -> BTreeSet<&str> {
    text.split_whitespace().collect()
}

const DISK_STANDS: &str = "the text of the disk stands";
const STORE_AND_COPY: &str = "the store stands, with a kept copy";
/// The line stands with each word before the last take-ins already.
const NO_LOSS: &str = "no word goes";
const ONLY_NOTICE: &str = "the store has each word, with a notice";
/// #2082: nobody knows if the person took the word off.
const OLDER_ON_ITS_PAGE: &str =
    "the file of the page of a line lacks a word that its last sync had";
const SWITCH_ENDS: [&str; 3] = [DISK_STANDS, STORE_AND_COPY, ONLY_NOTICE];

/// What the oracle of a git switch knows of the steps.
#[derive(Default)]
struct Seen {
    /// Each word that a file showed.
    on_disk: BTreeSet<String>,
    switched: bool,
    /// A take-in was stopped, or the person did something in Holon since the
    /// first switch.
    unsure: bool,
}

impl World {
    /// The store, a kept copy or a notice has the word.
    fn has_word(&self, word: &str) -> bool {
        let State {
            store, kept, noted, ..
        } = &self.now;
        (store.pages.iter().flat_map(|p| &p.lines).map(|l| &l.text))
            .chain(kept)
            .chain(noted)
            .any(|text| words(text).contains(word))
    }

    /// The page of the line has a file that shows it without this word of the
    /// last sync there.
    fn taken_off_on_its_page(&self, id: &LineId, word: &str) -> bool {
        planted_faults::fault!(
            "holon-file-sync::judge-an-older-text-on-the-page-of-its-line-is-no-limit",
            self.now.store.page_of(id).is_some_and(|at| {
                let file = &self.now.files[at];
                let lacks = |l: &Line| l.id == *id && !words(&l.text).contains(word);
                file.text.lines.iter().any(lacks)
                    && file
                        .base
                        .get(id)
                        .is_some_and(|was| words(&was.text).contains(word))
            }),
            false
        )
    }

    fn disk_words(&self) -> BTreeSet<String> {
        (self.now.files.iter().flat_map(|f| &f.text.lines))
            .flat_map(|l| words(&l.text))
            .map(str::to_string)
            .collect()
    }

    fn switch_step(&mut self, step: Step, seen: &mut Seen) -> Result<(), String> {
        let before = self.disk_words();
        self.step(step);
        let after = self.disk_words();
        if let Step::Take(..) | Step::Write(_) = step
            && let Some(word) = (before.difference(&after)).find(|w| !self.has_word(w))
        {
            return Err(format!("LOST: Holon wrote over the word {word}"));
        }
        seen.on_disk.extend(after);
        seen.switched |= matches!(step, Step::Switch);
        seen.unsure |= matches!(step, Step::Take(_, Until::Stopped))
            || seen.switched && matches!(step, Step::Holon(_));
        Ok(())
    }

    /// In this world nobody takes a word away but by a cut or a git switch.
    /// `begin`: the world before the last take-ins. `first`: the file that is
    /// read first. When it is the one that lost the line, its next record does
    /// not say who wrote the older text, and a kept copy is allowed.
    fn check_switch(
        &self,
        begin: &World,
        seen: &Seen,
        first: usize,
    ) -> Result<BTreeSet<&'static str>, String> {
        let mut ends = BTreeSet::new();
        let files = begin.now.files.iter().enumerate();
        let lines = files.flat_map(|(at, f)| f.text.lines.iter().map(move |l| (at, l)));
        for (at, shown) in lines {
            let (id, text) = (&shown.id, &shown.text);
            let now: Vec<&str> = (self.now.store.pages.iter().flat_map(|p| &p.lines))
                .filter(|l| self.original(&l.id) == self.original(id))
                .map(|l| l.text.as_str())
                .collect();
            let held = begin.now.store.line(id).map(|l| l.text.as_str());
            let whole = now.iter().any(|now| words(now).is_superset(&words(text)));
            let differs = held.is_some_and(|held| held != text);
            let stands = now.contains(&text.as_str());
            let in_copy = (self.now.kept.iter()).any(|kept| words(kept).is_superset(&words(text)));
            if differs && stands {
                ends.insert(DISK_STANDS);
            } else if in_copy {
                ends.insert(STORE_AND_COPY);
            } else if !whole
                && (words(text).into_iter())
                    .all(|w| self.has_word(w) || begin.taken_off_on_its_page(id, w))
            {
                ends.insert(OLDER_ON_ITS_PAGE);
            } else if !whole {
                return Err(format!("LOST: a word of \"{text}\", now {now:?}"));
            } else if self.now.noted.contains(text) {
                ends.insert(ONLY_NOTICE);
            }
            let later = held.is_some_and(|held| words(text).is_superset(&words(held)));
            let one_file = begin.now.files.iter().filter(|f| f.text.holds(id)).count() == 1;
            let shows_it = begin.now.files[first].text.holds(id);
            // SWITCHBACK1987 (i): only a last sync proves that a file brought
            // the text of the store.
            let from_a_file = planted_faults::fault!(
                "holon-file-sync::judge-a-text-that-no-last-sync-has-gives-way-to-the-disk",
                (begin.now.files.iter().filter_map(|f| f.base.get(id)))
                    .any(|l| Some(l.text.as_str()) == held),
                true
            );
            // OLDORNEW1987: a line that changes its page can go to a copy.
            let copy_is_enough = in_copy
                && planted_faults::fault!(
                    "holon-file-sync::judge-a-line-that-stays-on-its-page-gives-way-with-a-copy",
                    begin.now.store.page_of(id) != Some(at),
                    true
                );
            if seen.switched
                && !copy_is_enough
                && !seen.unsure
                && one_file
                && later
                && !stands
                && shows_it
                && from_a_file
            {
                return Err(format!(
                    "OLD: nobody used Holon since the switch, \"{text}\" is now {now:?}"
                ));
            }
        }
        let typed = begin.now.store.pages.iter().flat_map(|p| &p.lines);
        for word in typed.flat_map(|l| words(&l.text)) {
            if !seen.on_disk.contains(word) && !self.has_word(word) {
                return Err(format!("LOST: the word {word}, which no file showed"));
            }
        }
        Ok(ends)
    }
}

fn run_switch(steps: &[Step], log: &mut String) -> Result<BTreeMap<&'static str, usize>, String> {
    let mut world = World::new(&START);
    let mut seen = Seen::default();
    for step in steps {
        *log += &format!("  {step:?}\n");
        world.switch_step(*step, &mut seen)?;
        *log += &world.show();
    }
    let mut ends: BTreeMap<&'static str, usize> = BTreeMap::new();
    for order in [[A, B, C], [B, A, C], [C, B, A]] {
        *log += &format!("  --- read order {:?}\n", order.map(|f| NAMES[f]));
        let mut end = world.clone();
        end.settle(order, log)?;
        for name in end.check_switch(&world, &seen, order[0])? {
            *ends.entry(name).or_default() += 1;
        }
    }
    Ok(ends)
}

/// One line gets words on both sides and goes to another file, then git shows
/// the other branch and perhaps comes back.
fn with_switches() -> impl Strategy<Value = Vec<Step>> {
    let line = prop::sample::select(vec!["x", "d", "z", "w"]).prop_map(Pick::IfThere);
    line.prop_flat_map(|line| {
        let at = move || prop_oneof![4 => Just(line), 1 => pick()];
        let synced = || {
            let end = prop_oneof![5 => Just(Until::Saved), 1 => Just(Until::Stopped)];
            prop_oneof![
                3 => (file(), end).prop_map(|(f, end)| vec![Step::Take(f, end)]),
                1 => file().prop_map(|f| vec![Step::Write(f)]),
                2 => Just([A, B, C].map(|f| Step::Take(f, Until::Saved)).to_vec()),
                2 => Just([A, B, C].map(Step::Write).to_vec()),
            ]
        };
        let one = move || {
            prop_oneof![
                3 => (file(), at()).prop_map(|(f, l)| vec![Step::Append(f, l)]),
                2 => at().prop_map(|l| vec![Step::Holon(Holon::Append(l))]),
                2 => (at(), file(), spot())
                    .prop_map(|(l, f, s)| vec![Step::Holon(Holon::Move(l, f, s))]),
                2 => (two_files(), at(), spot()).prop_map(|((f, g), l, s)| {
                    vec![Step::CutAlone(f, l), Step::Paste(g, s, Shape::AsCut)]
                }),
                6 => synced(),
            ]
        };
        let some = move |most| prop::collection::vec(one(), 0..most).prop_map(|s| s.concat());
        (some(8), some(4), any::<bool>(), some(3)).prop_map(|(first, between, back, last)| {
            let back = if back { vec![Step::Switch] } else { Vec::new() };
            [first, vec![Step::Switch], between, back, last].concat()
        })
    })
}

/// Fixed cases, each with an end that one read order has.
fn switches() -> Vec<(&'static str, Vec<Step>)> {
    // The take-in of the older text puts it over a word that went along with
    // the line, and stops. The marks of that file are the only proof.
    let went_with_a_word = [
        Step::Append(C, Named("w")),
        Step::CutAlone(C, Named("w")),
        Step::Paste(B, after("y"), Shape::AsCut),
        Step::Take(B, Until::Saved),
        Step::Switch,
        Step::Take(C, Until::Stopped),
        Step::Switch,
    ];
    let and_moved_on = [
        Step::CutAlone(B, Named("w")),
        Step::Paste(A, after("x"), Shape::AsCut),
    ];
    let x = Named("x");
    let [take_a, take_b] = [A, B].map(|f| Step::Take(f, Until::Saved));
    let [write_a, write_b] = [A, B].map(Step::Write);
    let to_b = Step::Holon(Holon::Move(x, B, after("z")));
    let moved = [Step::Append(A, x), take_a, to_b, write_b, write_a];
    let there = [Step::Switch, take_a, take_b];
    let in_holon = |l| Step::Holon(Holon::Append(Named(l)));
    let w_behind = |page, nth| {
        let at = Nth(nth);
        Step::Holon(Holon::Move(Named("w"), page, Spot { at, below: false }))
    };
    // The older text comes before the take-in of the file that lost the line.
    let stopped = [
        Step::Append(A, x),
        Step::CutAlone(A, x),
        Step::Paste(B, after("z"), Shape::AsCut),
        take_b,
        Step::Switch,
        Step::Take(A, Until::Stopped),
    ];
    let w_to = |page, nth| {
        let at = Nth(nth);
        Step::Holon(Holon::Move(Named("w"), page, Spot { at, below: true }))
    };
    vec![
        (NO_LOSS, went_with_a_word.to_vec()),
        // The old file never had the word of Holon, so no slot of it has a
        // text.
        (
            NO_LOSS,
            vec![
                Step::CutAlone(A, x),
                Step::Paste(
                    C,
                    Spot {
                        at: Nth(6),
                        below: false,
                    },
                    Shape::AsCut,
                ),
                Step::Take(C, Until::Saved),
                in_holon("x"),
                Step::Write(C),
                Step::Holon(Holon::Move(
                    x,
                    B,
                    Spot {
                        at: Nth(0),
                        below: false,
                    },
                )),
                Step::Switch,
                write_b,
            ],
        ),
        (NO_LOSS, [&went_with_a_word[..], &and_moved_on].concat()),
        // The old file of a line shows it as before the first move, and the
        // line is on a third page before Holon reads that.
        (
            ONLY_NOTICE,
            vec![
                w_behind(A, 4),
                in_holon("w"),
                write_a,
                Step::Write(C),
                Step::Switch,
                w_behind(B, 6),
                write_b,
            ],
        ),
        (
            DISK_STANDS,
            vec![
                w_behind(A, 4),
                in_holon("w"),
                write_a,
                Step::Write(C),
                Step::Switch,
                Step::Append(C, Named("w")),
                w_behind(B, 6),
                write_b,
            ],
        ),
        (DISK_STANDS, [&moved[..], &there, &[Step::Switch]].concat()),
        (
            STORE_AND_COPY,
            [&moved[..], &there, &[in_holon("x"), Step::Switch]].concat(),
        ),
        (
            ONLY_NOTICE,
            vec![
                in_holon("d"),
                write_a,
                Step::Append(A, x),
                take_a,
                Step::CutAlone(A, x),
                Step::Paste(B, after("z"), Shape::AsCut),
                take_b,
                take_a,
                Step::Switch,
            ],
        ),
        // The old file shows the line without the word that Holon wrote there.
        (
            STORE_AND_COPY,
            vec![in_holon("x"), write_a, Step::Switch, to_b, write_b],
        ),
        (
            ONLY_NOTICE,
            [&stopped[..], &[in_holon("x"), Step::Switch]].concat(),
        ),
        // Holon moves the line back to its first page.
        (
            OLDER_ON_ITS_PAGE,
            vec![
                in_holon("x"),
                write_a,
                to_b,
                Step::Switch,
                write_b,
                Step::Holon(Holon::Move(x, A, after("c"))),
            ],
        ),
        // A take-in stops while the other branch is on the disk, and git
        // switches back: the page of the line, or its file, is read first.
        (
            NO_LOSS,
            vec![
                Step::Append(A, x),
                Step::CutAlone(A, x),
                Step::Paste(
                    B,
                    Spot {
                        at: Named("y"),
                        below: true,
                    },
                    Shape::AsCut,
                ),
                take_b,
                Step::Switch,
                Step::Take(A, Until::Stopped),
                Step::Switch,
            ],
        ),
        (
            DISK_STANDS,
            vec![
                Step::Append(A, x),
                take_a,
                Step::Switch,
                Step::CutAlone(A, x),
                Step::Paste(B, after("z"), Shape::AsCut),
                Step::Take(B, Until::Stopped),
                Step::Switch,
            ],
        ),
        // The person sees the line with its word on its old page, and a notice.
        (
            NO_LOSS,
            vec![
                Step::CutAlone(A, x),
                Step::Paste(B, after("z"), Shape::AsCut),
                Step::Append(B, x),
                take_a,
                take_b,
                Step::Switch,
                Step::Take(A, Until::Stopped),
                Step::Switch,
            ],
        ),
        // In one read order the person sees the line with its word two times.
        (
            NO_LOSS,
            vec![
                Step::Append(C, Named("w")),
                Step::CutAlone(C, Named("w")),
                Step::Paste(B, after("y"), Shape::AsCut),
                Step::Take(C, Until::Saved),
                take_b,
                Step::Switch,
                Step::Take(C, Until::Stopped),
                Step::Switch,
                Step::CutAlone(B, Named("w")),
                Step::Paste(A, after("x"), Shape::AsCut),
            ],
        ),
        (
            DISK_STANDS,
            vec![
                to_b,
                Step::Append(A, x),
                take_a,
                write_b,
                Step::Switch,
                Step::Take(A, Until::Stopped),
                Step::Switch,
                Step::CutAlone(A, x),
            ],
        ),
        (
            STORE_AND_COPY,
            vec![
                Step::Append(A, x),
                Step::Holon(Holon::Move(
                    x,
                    C,
                    Spot {
                        at: Named("w"),
                        below: false,
                    },
                )),
                take_a,
                Step::Switch,
                Step::Take(A, Until::Stopped),
                Step::Write(C),
                Step::Switch,
            ],
        ),
        // The old text of its first file took the word off, and that file has
        // no record of it any more when the switch back shows the word again.
        (
            STORE_AND_COPY,
            vec![
                in_holon("w"),
                Step::Write(C),
                w_to(B, 9),
                Step::Switch,
                write_b,
                Step::Take(C, Until::Saved),
                Step::Write(C),
                Step::Switch,
            ],
        ),
        (
            DISK_STANDS,
            vec![
                in_holon("w"),
                Step::Write(C),
                Step::Switch,
                w_to(A, 2),
                write_a,
                Step::Take(C, Until::Saved),
                Step::Switch,
            ],
        ),
    ]
}

fn run_switch_caught(steps: &[Step]) -> (Result<BTreeMap<&'static str, usize>, String>, String) {
    let mut log = String::new();
    let done = std::panic::catch_unwind(AssertUnwindSafe(|| run_switch(steps, &mut log)));
    (
        done.unwrap_or_else(|_| Err("PANIC: see above".to_string())),
        log,
    )
}

/// The fixed cases of the property below.
#[test]
fn each_known_git_switch_ends_without_a_loss() {
    let run = run_switch_caught;
    let mut reds = 0;
    for (end, steps) in switches() {
        match run(&steps) {
            (Ok(ends), _) if end == NO_LOSS || ends.contains_key(end) => {}
            (result, log) => {
                reds += 1;
                println!("RED fixed \"{end}\": {result:?}\n{log}");
            }
        }
    }
    assert_eq!(reds, 0, "the cases above are red");
}

/// After a stopped take-in no order gives a line twice, or one that the person
/// cut.
// Not drawn: the cases that the property of all steps found.
#[test]
fn an_act_after_a_stopped_take_in_is_one_of_the_person() {
    let spot = |at, below| Spot { at: Nth(at), below };
    let cases = [
        vec![
            Step::Copy(B, Nth(10)),
            Step::Paste(A, spot(3, true), Shape::AsCut),
            Step::Take(A, Until::Saved),
            Step::Gone(B),
            Step::Take(A, Until::Stopped),
            Step::Edit(A, Nth(4)),
            Step::Restore(B),
        ],
        vec![
            Step::CopyAlone(B, Nth(10)),
            Step::Paste(C, spot(3, false), Shape::ChainTurned),
            Step::CutAlone(B, Nth(10)),
            Step::Cut(B, Nth(8)),
            Step::Paste(A, spot(11, false), Shape::Beside),
            Step::Take(C, Until::Stopped),
            Step::Cut(A, Nth(3)),
        ],
    ];
    for steps in cases {
        let mut log = String::new();
        let (_, result) = run_caught(&(START, steps), &mut log);
        assert_eq!(result, Ok(()), "{log}");
    }
}

/// The newer text of a line can be a save of the person: only here a file has
/// lines whose text comes back after that.
#[test]
fn a_git_switch_takes_no_word_away_without_a_copy_or_a_notice() {
    let run = run_switch_caught;
    let mut reds = 0;
    // Without its copy the same end is a loss.
    let cases = switches();
    let (_, steps) = (cases.iter())
        .find(|(end, steps)| *end == STORE_AND_COPY && steps.len() == 5)
        .unwrap();
    let (mut begin, mut seen) = (World::new(&START), Seen::default());
    (steps.iter()).for_each(|step| begin.switch_step(*step, &mut seen).unwrap());
    let mut world = begin.clone();
    world.settle([A, B, C], &mut String::new()).unwrap();
    assert!(world.check_switch(&begin, &seen, A).is_ok());
    world.now.kept.clear();
    let red = world
        .check_switch(&begin, &seen, A)
        .expect_err("no copy has the word");
    assert!(red.starts_with("LOST: a word"), "{red}");
    // The text of the old file has each word of the store: no copy, no notice.
    let mut world = World::new(&START);
    world.step(Step::Holon(Holon::Move(Named("x"), B, after("z"))));
    world.step(Step::Append(A, Named("x")));
    world.settle([A, B, C], &mut String::new()).unwrap();
    assert!(
        world.now.store.pages[B]
            .lines
            .iter()
            .any(|l| l.text == "x t1"),
        "{}",
        world.show()
    );
    assert!(
        world.now.kept.is_empty() && world.now.noted.is_empty(),
        "{}",
        world.show()
    );
    // Holon wrote the word into its new file after the switch, and the older
    // text of the old file takes it off again.
    let d = Named("d");
    let steps = [
        Step::Holon(Holon::Append(d)),
        Step::Write(A),
        Step::Holon(Holon::Move(d, B, after("z"))),
        Step::Switch,
        Step::Write(B),
        Step::Take(A, Until::Saved),
    ];
    let (mut world, mut seen) = (World::new(&START), Seen::default());
    (steps.iter()).for_each(|step| world.switch_step(*step, &mut seen).unwrap());
    let ends = |mut world: World| world.switch_step(Step::Write(B), &mut Seen::default());
    assert_eq!(ends(world.clone()), Ok(()));
    world.now.kept.clear();
    let red = ends(world).expect_err("no copy has the word");
    assert!(red.starts_with("LOST: Holon wrote over the word"), "{red}");
    // A kept copy is enough only for a line that changes its page.
    let there_and_back = |last: &[Step]| {
        let first = [
            Step::Append(A, Named("x")),
            Step::Take(A, Until::Saved),
            Step::Switch,
        ];
        let back = [Step::Take(A, Until::Saved), Step::Switch];
        let (mut begin, mut seen) = (World::new(&START), Seen::default());
        ([&first[..], &back, last].concat().iter())
            .for_each(|step| begin.switch_step(*step, &mut seen).unwrap());
        let mut world = begin.clone();
        world.now.kept.insert("x t1".to_string());
        world.check_switch(&begin, &seen, if last.is_empty() { A } else { B })
    };
    let cut = [
        Step::CutAlone(A, Named("x")),
        Step::Paste(B, after("z"), Shape::AsCut),
    ];
    assert!(there_and_back(&cut).is_ok());
    let red = there_and_back(&[]).expect_err("the line stays on its page");
    assert!(red.starts_with("OLD: "), "{red}");
    let seed = seed();
    println!("SEED {seed}");
    let counts: RefCell<BTreeMap<&str, usize>> = RefCell::default();
    let found: RefCell<BTreeMap<String, (usize, Vec<Step>)>> = RefCell::default();
    let config = Config {
        cases: Config::default().cases * FACTOR,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(seed),
        ..Config::default()
    };
    let done = TestRunner::new(config).run(&with_switches(), |mut steps| {
        let why = match run(&steps).0 {
            Ok(ends) => {
                for (name, n) in ends {
                    *counts.borrow_mut().entry(name).or_default() += n;
                }
                return Ok(());
            }
            Err(why) => kind_of(&why),
        };
        let mut found = found.borrow_mut();
        let one = found
            .entry(why.clone())
            .or_insert_with(|| (0, steps.clone()));
        one.0 += 1;
        // Each class is made small a few times: a fault can redden each case.
        let mut at = if one.0 <= 5 { 0 } else { steps.len() };
        while at < steps.len() {
            let mut less = steps.clone();
            less.remove(at);
            if run(&less).0.is_err_and(|e| kind_of(&e) == why) {
                (steps, at) = (less, 0);
            } else {
                at += 1;
            }
        }
        if steps.len() < one.1.len() {
            one.1 = steps;
        }
        Ok(())
    });
    done.unwrap();
    for (class, (n, steps)) in found.into_inner() {
        reds += 1;
        let (why, log) = run(&steps);
        println!("RED random, {n} times {class}: {why:?}\n{log}");
    }
    let counts = counts.into_inner();
    println!("ENDS {counts:?}");
    assert_eq!(reds, 0, "the cases above are red");
    if Config::default().cases > 1 {
        for end in SWITCH_ENDS {
            assert!(counts.contains_key(end), "no drawn case ends so: {end}");
        }
    }
}

/// The first words of a red, without the names of lines and texts.
fn kind_of(why: &str) -> String {
    let named = |word: &&str| {
        why.starts_with("PANIC") || word.len() > 2 && !word.contains(|c: char| c.is_ascii_digit())
    };
    let words = why.split_whitespace().filter(named).take(4);
    words.collect::<Vec<_>>().join(" ")
}

fn kinds(steps: &[Step]) -> String {
    let mut files: Vec<usize> = Vec::new();
    let mut name = |f: usize| {
        let at = files.iter().position(|o| *o == f).unwrap_or_else(|| {
            files.push(f);
            files.len() - 1
        });
        at + 1
    };
    let mut one = |step: &Step| match step {
        Step::Edit(f, _) => format!("edit {}", name(*f)),
        Step::Append(f, _) => format!("append {}", name(*f)),
        Step::Switch => "switch".to_string(),
        Step::New(f, _) => format!("new {}", name(*f)),
        Step::Cut(f, _) => format!("cut {}", name(*f)),
        Step::CutAlone(f, _) => format!("cut-alone {}", name(*f)),
        Step::Copy(f, _) => format!("copy {}", name(*f)),
        Step::CopyAlone(f, _) => format!("copy-alone {}", name(*f)),
        Step::Paste(f, ..) => format!("paste {}", name(*f)),
        Step::Holon(Holon::Edit(_)) => "HOLON edit".to_string(),
        Step::Holon(Holon::Append(_)) => "HOLON append".to_string(),
        Step::Holon(Holon::Move(_, f, _)) => format!("HOLON move to {}", name(*f)),
        Step::Holon(Holon::Delete(_)) => "HOLON delete".to_string(),
        Step::Holon(Holon::Add(f, _)) => format!("HOLON add {}", name(*f)),
        Step::Refuse(f) => format!("refuse {}", name(*f)),
        Step::Good(f) => format!("good {}", name(*f)),
        Step::Time => "time".to_string(),
        Step::Take(f, Until::Saved) => format!("take {}", name(*f)),
        Step::Take(f, Until::Stopped) => format!("take-stopped {}", name(*f)),
        Step::Take(f, Until::Beside(_)) => format!("take-beside {}", name(*f)),
        Step::Write(f) => format!("write {}", name(*f)),
        Step::Gone(f) => format!("gone {}", name(*f)),
        Step::Restore(f) => format!("restore {}", name(*f)),
    };
    steps.iter().map(&mut one).collect::<Vec<_>>().join(", ")
}

/// The cases in which one order has one more copy, each without the steps that
/// it does not need, by their kinds of steps.
#[test]
#[ignore = "prints counts"]
fn shapes_of_one_more_copy() {
    let has = |case: &Case| {
        let (seen, result) = run(case, &mut String::new());
        result.is_ok() && seen.contains_key(ONE_MORE)
    };
    let found: Mutex<BTreeMap<String, (usize, Case)>> = Mutex::default();
    let seed = seed();
    std::thread::scope(|scope| {
        for at in 0..RUNNERS {
            let (has, found) = (&has, &found);
            scope.spawn(move || {
                let config = Config {
                    cases: 20_000 / RUNNERS as u32,
                    failure_persistence: None,
                    rng_seed: RngSeed::Fixed(seed.wrapping_add(at)),
                    ..Config::default()
                };
                let done = TestRunner::new(config).run(&drawn(false), |mut case| {
                    if !has(&case) {
                        return Ok(());
                    }
                    let mut at = 0;
                    while at < case.1.len() {
                        let mut less = case.clone();
                        less.1.remove(at);
                        if has(&less) {
                            (case, at) = (less, 0);
                        } else {
                            at += 1;
                        }
                    }
                    let mut found = found.lock().unwrap();
                    found.entry(kinds(&case.1)).or_insert((0, case)).0 += 1;
                    Ok(())
                });
                done.unwrap();
            });
        }
    });
    let mut found: Vec<_> = found.into_inner().unwrap().into_iter().collect();
    found.sort_by_key(|(_, (n, case))| (std::cmp::Reverse(*n), case.1.len()));
    let all: usize = found.iter().map(|(_, (n, _))| n).sum();
    println!(
        "SHAPES seed {seed}: {all} of 20000 cases, {} shapes",
        found.len()
    );
    for (kinds, (n, case)) in &found {
        println!("SHAPE {n} times, {} steps: {kinds}", case.1.len());
    }
    let short = found.iter().filter(|(_, (_, case))| case.1.len() <= 3);
    for (kinds, (_, case)) in found.iter().take(3).chain(short) {
        let mut log = String::new();
        run(case, &mut log).1.unwrap();
        println!("SMALLEST of {kinds}\n{log}");
    }
}

/// A page of 2,000 lines, one of them cut and pasted into another file, which
/// has 2,000 too.
#[test]
#[ignore = "a measurement: it prints"]
fn time_of_one_decision_for_a_long_page() {
    const LINES: usize = 2_000;
    let long = |name: &str| -> String {
        (0..LINES)
            .map(|n| {
                format!(
                    "{name}{n}{} ",
                    if n % 4 == 3 {
                        format!("<{name}{}", n - 1)
                    } else {
                        String::new()
                    }
                )
            })
            .collect()
    };
    let pages = [Doc::new("A", &long("a")), Doc::new("B", &long("b"))];
    for (what, alone) in [
        ("a line without lines below it", false),
        ("a line whose child stays", true),
    ] {
        let moved = id(if alone { "a1002" } else { "a1001" });
        let mut texts = pages.clone();
        let cut = if alone {
            vec![texts[A].cut_alone(&moved)]
        } else {
            texts[A].cut(&moved)
        };
        let place = Place {
            parent: id("B"),
            after: Some(id("b1000")),
        };
        texts[B].put(cut, &place).unwrap();
        let keys = [A, B].map(|f| FileKey::parse(&format!("{}.org", NAMES[f])).unwrap());
        let (bases, texts) = (
            pages.each_ref().map(Doc::stored),
            texts.each_ref().map(Doc::stored),
        );
        let view = StoreView {
            pages: (bases.iter())
                .map(|blocks| PageView::Loaded {
                    doc: StoreDoc::Global,
                    mount: None,
                    above: Vec::new(),
                    blocks: blocks.clone(),
                    below: Vec::new(),
                })
                .collect(),
            lines: (keys.iter().zip(&texts))
                .flat_map(|(key, text)| {
                    let text = Side::new(text);
                    let first = |line| own_ids(key, &text, line).next().expect("it has no end");
                    text.lines().map(first).collect::<Vec<_>>()
                })
                .map(|id| (id, LineNow::NotHeld))
                .collect(),
            version: StoreVersion(String::new()),
            holds: Vec::new(),
            has_shares: false,
            older_than_known: false,
        };
        let marks = Marks::new();
        let nothing = BTreeSet::new();
        for (f, other) in [(B, A), (A, B)] {
            let decide = || {
                let start = std::time::Instant::now();
                let synced = bases.each_ref().map(|base| last_sync(base, &marks));
                let holders = [Holder {
                    file: &keys[other],
                    page: &pages[other].page,
                    now: HolderNow::Text(Side::new(&texts[other])),
                    base: Side::new(&synced[other]),
                    whole_base: &bases[other],
                    open: Side::new(&[]),
                    taken_out: &nothing,
                    silent: false,
                    marks: &marks,
                    in_doubt: false,
                    by_user: false,
                    sync: SyncNow::InStore,
                }];
                let between = Between {
                    moved_off: &[],
                    whole_base: &bases[f],
                    shown_store: &|_| None,
                    is_layout: &|_| false,
                    file: &keys[f],
                    page: &pages[f].page,
                    text: Side::new(&texts[f]),
                    base: Side::new(&synced[f]),
                    open: Side::new(&[]),
                    marks: &marks,
                    in_doubt: false,
                    stopped: false,
                    by_user: false,
                    holders: &holders,
                    rows: &[],
                    slots: &[],
                    view: &view,
                    hidden: &BTreeMap::new(),
                    written: &[],
                    waited: Duration::ZERO,
                    stays: &|_| false,
                    cut_under_write: &|_, _| false,
                };
                let fates = fates(&between);
                let around = around_moves(&between, &fates);
                let told = told_others(&between, &holders, &fates, &around.along);
                let write = BlockWrite::Move {
                    block: moved.clone(),
                    place: place.clone(),
                };
                let arrivals = Vec::from_iter((f == B).then_some(write));
                let change = store_change(&view, around, arrivals, Vec::new());
                let time = start.elapsed();
                assert_eq!(told.len(), usize::from(f == B), "{told:?}");
                assert_eq!(
                    change.writes.len(),
                    if f == A { 0 } else { 1 + usize::from(alone) }
                );
                time
            };
            let mut times: Vec<Duration> = (0..21).map(|_| decide()).collect();
            times.sort();
            println!(
                "TIME {what}, take-in of {}: {:?}, at most {:?}",
                NAMES[f], times[10], times[20]
            );
            holon_api::duration_budget::DurationBudget::small(
                "one decision for a long page",
                Duration::from_millis(20),
            )
            .check(times[10])
            .unwrap_or_else(|e| panic!("{e}: {times:?}"));
        }
    }
}

/// Assures that an edited copy in a slot goes over its line only when a person
/// cut that line. Not drawn: these are all kinds of the one file that names it.
#[test]
fn a_line_that_only_holon_took_out_stands_beside_its_copy_in_a_slot() {
    let id = EntityUri::block("l");
    let (home, page) = (EntityUri::block("p"), EntityUri::block("q"));
    let place = Place {
        parent: home.clone(),
        after: None,
    };
    let line = [stored(&id, place, "w")];
    let file = FileKey::parse("a.org").expect("in the vault");
    let marks = Marks::new();
    let (nothing, this) = (BTreeSet::new(), BTreeSet::from([id.clone()]));
    let stands = |base: &[StoredBlock], taken_out, at| {
        let holder = Holder {
            in_doubt: false,
            file: &file,
            page: at,
            now: HolderNow::Text(Side::new(&[])),
            base: Side::new(base),
            whole_base: &[],
            open: Side::new(&[]),
            taken_out,
            silent: false,
            marks: &marks,
            by_user: false,
            sync: SyncNow::InStore,
        };
        original_stands(&[holder], &id, Some(&home))
    };
    assert!(stands(&[], &this, &home), "Holon wrote its file without it");
    assert!(!stands(&line, &nothing, &home), "a person cut it");
    assert!(!stands(&line, &this, &home), "a person cut it after that");
    assert!(
        !stands(&[], &this, &page),
        "it was taken out of another file"
    );
}
