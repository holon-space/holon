//! Where the lines of a page stand, and who put them there: at rest each line
//! stands where the side that moved it alone put it.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ops::Range;

use holon_api::EntityUri;
use holon_file_sync::types::PageId;

use super::format::read_outline;
use super::sides::Rows;

/// Where a block of neighbours goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum To {
    /// Behind another line and what is below it, at the level of that line.
    Behind,
    /// The top of the page.
    First,
    /// The end of the page, at the top level.
    Last,
    /// Behind the line above it, one level up.
    Out,
    /// Below another line, as its first child.
    Under,
}

pub const TOS: [To; 5] = [To::Behind, To::First, To::Last, To::Out, To::Under];

pub fn subtree_end(depths: &[usize], i: usize) -> usize {
    (i + 1..depths.len())
        .find(|&k| depths[k] <= depths[i])
        .unwrap_or(depths.len())
}

/// Each block of `n` neighbours under one line, with all below them.
fn blocks(depths: &[usize], n: usize) -> Vec<Range<usize>> {
    let block = |i: usize| {
        let mut end = i;
        for _ in 0..n {
            if depths.get(end) != Some(&depths[i]) {
                return None;
            }
            end = subtree_end(depths, end);
        }
        Some(i..end)
    };
    (0..depths.len()).filter_map(block).collect()
}

pub fn pick_block(depths: &[usize], n: usize, at: usize) -> Option<Range<usize>> {
    let all = blocks(depths, n);
    all.get(at % all.len().max(1)).cloned()
}

/// The block that moves, and its first place and depth among the lines that
/// stay. `None`: no such block, or no other place for it.
pub fn plan(
    depths: &[usize],
    n: usize,
    to: To,
    at: usize,
    other: usize,
) -> Option<(Range<usize>, usize, usize)> {
    let mut all = Vec::new();
    for block in blocks(depths, n) {
        let mut rest = depths.to_vec();
        rest.drain(block.clone());
        let depth = depths[block.start];
        let places: Vec<(usize, usize)> = match to {
            To::Behind => (0..rest.len())
                .map(|j| (subtree_end(&rest, j), rest[j]))
                .collect(),
            To::First => vec![(0, 0)],
            To::Last => vec![(rest.len(), 0)],
            To::Out => (0..block.start)
                .rfind(|&j| rest[j] < depth)
                .map(|j| (subtree_end(&rest, j), rest[j]))
                .into_iter()
                .collect(),
            To::Under => (0..rest.len()).map(|j| (j + 1, rest[j] + 1)).collect(),
        };
        let places: Vec<_> = places
            .into_iter()
            .filter(|place| *place != (block.start, depth))
            .collect();
        if !places.is_empty() {
            all.push((block, places));
        }
    }
    let (block, places) = all.get(at % all.len().max(1))?;
    let (place, depth) = places[other % places.len()];
    Some((block.clone(), place, depth))
}

/// The ids that a shown text had since the last rest.
type Names = BTreeMap<String, BTreeSet<EntityUri>>;

fn learn(names: &mut Names, rows: &Rows) {
    for id in rows.ids() {
        let ids = names.entry(rows.text_of(id).to_string()).or_default();
        ids.insert(id.clone());
    }
}

/// The lines of a page in their order, each with the line above it. `None` as
/// the parent: nobody can tell which line that is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Layout {
    lines: Vec<(EntityUri, Option<EntityUri>)>,
    at: BTreeMap<EntityUri, usize>,
}

impl Layout {
    fn new(lines: Vec<(EntityUri, Option<EntityUri>)>) -> Self {
        let at = lines.iter().enumerate();
        let at = at.map(|(i, (id, _))| (id.clone(), i)).collect();
        Self { lines, at }
    }

    pub fn of(rows: &Rows) -> Self {
        let parents = rows.parents();
        let line = |id: &EntityUri| (id.clone(), parents[id].clone());
        Self::new(rows.ids().map(line).collect())
    }

    /// The layout of a file text. A line without an id is the one line that
    /// had its text and that no line of the file names. Second: the lines that
    /// a line without an id could be, when there are more.
    fn of_text(text: &str, names: &Names, page: &PageId) -> (Self, BTreeSet<EntityUri>) {
        let lines = read_outline(text).map(|o| o.lines).unwrap_or_default();
        let named: BTreeSet<EntityUri> = lines
            .iter()
            .filter_map(|l| Some(EntityUri::block(l.id.as_ref()?)))
            .collect();
        let mut unknown = BTreeSet::new();
        let mut by_text = |text: &str| {
            let bare = lines.iter().filter(|l| l.id.is_none() && l.text == text);
            let could = names.get(text).into_iter().flatten();
            let could: Vec<_> = could.filter(|id| !named.contains(*id)).cloned().collect();
            if could.len() == 1 && bare.count() == 1 {
                return could.into_iter().next();
            }
            unknown.extend(could);
            None
        };
        let mut above = vec![Some(page.clone())];
        let mut layout = Vec::new();
        for line in &lines {
            above.truncate(line.depth + 1);
            let id = match &line.id {
                Some(id) => Some(EntityUri::block(id)),
                None => by_text(&line.text),
            };
            layout.extend(id.clone().map(|id| (id, above[line.depth].clone())));
            above.push(id);
        }
        (Self::new(layout), unknown)
    }

    fn parent(&self, id: &EntityUri) -> Option<&Option<EntityUri>> {
        self.at.get(id).map(|&i| &self.lines[i].1)
    }

    fn has(&self, id: &EntityUri) -> bool {
        self.at.contains_key(id)
    }

    fn at(&self, id: &EntityUri) -> usize {
        self.at[id]
    }

    /// The two lines stand under one parent, the first one before the other.
    fn before(&self, a: &EntityUri, b: &EntityUri) -> bool {
        self.beside(a, b) && self.at(a) < self.at(b)
    }

    fn beside(&self, a: &EntityUri, b: &EntityUri) -> bool {
        matches!((self.parent(a), self.parent(b)), (Some(Some(a)), Some(Some(b))) if a == b)
    }

    /// The lines below each parent, in their order.
    fn rows(&self) -> BTreeMap<&EntityUri, Vec<&EntityUri>> {
        let mut rows: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (id, parent) in &self.lines {
            if let Some(parent) = parent {
                rows.entry(parent).or_default().push(id);
            }
        }
        rows
    }

    /// The line right before this one under the same parent.
    fn neighbour_before(&self, id: &EntityUri) -> Option<&EntityUri> {
        let row = self.below(self.parent(id)?.as_ref()?, |_| true);
        let at = row.iter().position(|line| *line == id)?;
        at.checked_sub(1).map(|before| row[before])
    }

    /// The lines below `parent` that `keep` takes, in their order.
    fn below(&self, parent: &EntityUri, keep: impl Fn(&EntityUri) -> bool) -> Vec<&EntityUri> {
        let below =
            |(id, p): &&(EntityUri, Option<EntityUri>)| p.as_ref() == Some(parent) && keep(id);
        self.lines.iter().filter(below).map(|(id, _)| id).collect()
    }
}

/// The lines that one change moved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Moved {
    /// Each reading of the change moves them.
    surely: BTreeSet<EntityUri>,
    /// At least one reading does: when two lines change places, each of them
    /// can be the one that moved.
    maybe: BTreeSet<EntityUri>,
}

/// Of the lines under one parent, the ones that moved are the ones outside a
/// longest row that stands in the same order in both layouts.
pub fn moved(old: &Layout, new: &Layout) -> Moved {
    let mut moved = Moved::default();
    let mut parents = BTreeSet::new();
    for (id, parent) in &new.lines {
        match old.parent(id) {
            Some(before) if before == parent => parents.extend(parent.clone()),
            Some(_) => {
                moved.surely.insert(id.clone());
            }
            None => {}
        }
    }
    for parent in &parents {
        let stays = |id: &EntityUri| {
            let under = |l: &Layout| l.parent(id).is_some_and(|p| p.as_ref() == Some(parent));
            under(old) && under(new)
        };
        let row = new.below(parent, stays);
        let was: Vec<usize> = row.iter().map(|id| old.at(id)).collect();
        let n = row.len();
        let (mut left, mut right) = (vec![1; n], vec![1; n]);
        for i in 0..n {
            left[i] = 1
                + (0..i)
                    .filter(|&j| was[j] < was[i])
                    .map(|j| left[j])
                    .max()
                    .unwrap_or(0);
        }
        for i in (0..n).rev() {
            let behind = (i + 1..n).filter(|&j| was[j] > was[i]);
            right[i] = 1 + behind.map(|j| right[j]).max().unwrap_or(0);
        }
        let longest = left.iter().copied().max().unwrap_or(0);
        let in_a_row = |i: usize| left[i] + right[i] - 1 == longest;
        for i in 0..n {
            if !in_a_row(i) {
                moved.surely.insert(row[i].clone());
            } else if (0..n).any(|j| j != i && in_a_row(j) && left[j] == left[i]) {
                moved.maybe.insert(row[i].clone());
            }
        }
    }
    moved.maybe.extend(moved.surely.iter().cloned());
    moved
}

/// What the edits of one side say about the places since the last rest.
#[derive(Debug, Clone, Default)]
struct Hand {
    /// The lines of [`moved`], each reading taken.
    moved: BTreeSet<EntityUri>,
    gone: BTreeSet<EntityUri>,
    /// The parent of each line that got another one or is new.
    parents: BTreeMap<EntityUri, EntityUri>,
    /// The parent of each line that moved, also of one that kept it.
    moved_below: BTreeMap<EntityUri, EntityUri>,
    /// Each pair whose order changed or that came together, the smaller id
    /// first: whether that one stands before the other. `None`: this side took
    /// the two apart.
    pairs: BTreeMap<(EntityUri, EntityUri), Option<bool>>,
    /// Lines whose place in a text of this side nobody can tell.
    unknown: BTreeSet<EntityUri>,
    /// For each new line the line behind which this side put it.
    new_behind: BTreeMap<EntityUri, EntityUri>,
    /// A new line of this side, and a line that the other side had put before
    /// it when this side moved the neighbour of the new line away.
    left: BTreeSet<(EntityUri, EntityUri)>,
    /// The parent of each line before this side put it below another one.
    was_below: BTreeMap<EntityUri, EntityUri>,
}

fn pair(a: &EntityUri, b: &EntityUri) -> (EntityUri, EntityUri) {
    (a.min(b).clone(), a.max(b).clone())
}

impl Hand {
    /// This side put no line anywhere.
    fn is_empty(&self) -> bool {
        self.parents.is_empty() && self.pairs.is_empty()
    }

    /// Each line and each pair stands in `file` as this side put it.
    fn stands_in(&self, file: &Layout) -> bool {
        let below = |(id, parent): (&EntityUri, &EntityUri)| {
            file.parent(id).is_some_and(|p| p.as_ref() == Some(parent))
        };
        let in_order = |((a, b), first): (&(EntityUri, EntityUri), &Option<bool>)| match first {
            Some(true) => file.before(a, b),
            Some(false) => file.before(b, a),
            None => file.has(a) && file.has(b) && !file.beside(a, b),
        };
        self.parents.iter().all(below) && self.pairs.iter().all(in_order)
    }

    fn change(&mut self, old: &Layout, new: &Layout) {
        let moved = moved(old, new);
        // The older edit went into another file (a slot), so `old` lacks it.
        for id in &moved.surely {
            if let Some(Some(parent)) = new.parent(id)
                && let Some(older) = self.parents.get_mut(id)
                && planted_faults::fault!(
                    "holon-file-sync::judge-the-later-move-of-a-line-tells-its-parent",
                    true,
                    false
                )
            {
                older.clone_from(parent);
            }
        }
        for (id, _) in new.lines.iter().filter(|(id, _)| !old.has(id)) {
            if let Some(before) = new.neighbour_before(id) {
                self.new_behind.insert(id.clone(), before.clone());
            }
        }
        for id in moved.maybe {
            if let Some(Some(parent)) = new.parent(&id) {
                self.moved_below.insert(id.clone(), parent.clone());
            }
            self.moved.insert(id);
        }
        for (id, parent) in old.lines.iter().chain(&new.lines) {
            if parent.is_none() {
                self.unknown.insert(id.clone());
            }
        }
        let gone = old.lines.iter().filter(|(id, _)| !new.has(id));
        self.gone.extend(gone.map(|(id, _)| id.clone()));
        for (id, parent) in &new.lines {
            if let Some(Some(was)) = old.parent(id)
                && parent.as_ref().is_some_and(|parent| parent != was)
            {
                self.was_below.entry(id.clone()).or_insert(was.clone());
            }
            self.gone.remove(id);
            if let Some(parent) = parent
                && old.parent(id) != Some(&Some(parent.clone()))
            {
                self.parents.insert(id.clone(), parent.clone());
            }
        }
        for row in new.rows().into_values() {
            for (i, a) in row.iter().enumerate() {
                for b in row[i + 1..].iter().filter(|b| !old.before(a, b)) {
                    self.pairs.insert(pair(a, b), Some(a < b));
                }
            }
        }
        for row in old.rows().into_values() {
            for (i, a) in row.iter().enumerate() {
                let apart = |b: &&&EntityUri| new.has(a) && new.has(b) && !new.beside(a, b);
                for b in row[i + 1..].iter().filter(apart) {
                    self.pairs.insert(pair(a, b), None);
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
enum Did {
    Holon(Layout, Layout),
    /// The page file got the second text in place of the first one.
    File(String, String),
    /// The same with a slot: the page no longer shows the first text.
    Slot(String, String),
}

/// The page at the last rest, and each edit of its places since then.
#[derive(Debug, Clone, Default)]
pub struct Places {
    start: Option<Layout>,
    did: Vec<Did>,
    names: Names,
    /// Holon deleted the page: the number of edits before that, and the texts
    /// of all files then.
    deleted: Option<(usize, Vec<String>)>,
    /// Lines that a person typed over without their ids in a page whose record
    /// ended with its file or that a write had off its path: the typed text can
    /// stand in a new line.
    pub typed_over: BTreeSet<EntityUri>,
    /// Lines that Holon deleted from a live page while no file could show it:
    /// an old window that saves one of them unchanged does not bring it back.
    /// With the texts that each one had.
    gone_without_file: BTreeMap<EntityUri, BTreeSet<String>>,
    /// The lines in the told kept copies of a page that Holon deleted.
    pub in_copy_of_deleted: BTreeSet<EntityUri>,
    /// Each kept copy that a notice names.
    pub told_copies: Vec<Layout>,
    /// Why nobody can say where the lines belong.
    pub not_judged: Option<&'static str>,
}

pub const NOBODY: &str = "places judged at rest: nobody moved a line";
pub const HOLON_ALONE: &str = "places judged at rest: only Holon moved lines";
pub const FILE_ALONE: &str = "places judged at rest: only the file moved lines";
pub const BOTH: &str = "places judged at rest: both sides moved lines";
pub const PAIRS: &str = "places: pairs of lines judged";
pub const PAIRS_OF_BOTH: &str = "places: pairs of lines judged, both sides moved lines";
pub const IN_A_RING: &str = "places: pairs left out, in a ring of wishes";
pub const BESIDE_A_RING: &str = "places: pairs judged beside a ring of wishes";
pub const UNKNOWN_LINE: &str =
    "places: lines left out, nobody can tell which line a text without ids means";
pub const IN_COPY_OF_DELETED: &str =
    "places: lines of a program for a page that Holon deleted, in a kept copy with its notice";
pub const GONE_WITHOUT_FILE: &str =
    "places: lines of an old window left out, Holon deleted them while the page had no file";
pub const UNDER_EACH_OTHER: &str = "places: lines left out, each side puts one below the other";
pub const TWO_PARENTS: &str = "places: lines left out, two sides put them below two lines";
pub const PARENT_GONE: &str = "places: lines left out, the line above them went";
pub const MOVED_IN_ITS_ROW: &str =
    "places: a line that the file puts below another line stands in the row where Holon moved it";
pub const BACK_AT_ITS_NEIGHBOUR: &str = "places: a line that the file deleted is back behind its old neighbour, and the file moved the other line";
pub const NEW_AT_ITS_NEIGHBOUR: &str =
    "places: a new line of Holon is behind its neighbour, and the file moved the other line";
pub const NEIGHBOUR_LEFT: &str = "places: a new line of Holon stood behind its neighbour, the file moved the other line, and Holon moved the neighbour away";
pub const ORDER_IN_TOLD_COPY: &str =
    "places: the order of a file text that stands whole in a kept copy with its notice";
pub const DELETED_AFTER_ITS_MOVE: &str =
    "places: a line that the file moved and then deleted is back at another place";

pub const BACK_BEFORE_ITS_MOVE: &str =
    "places: a line that one side put below another one and then deleted is back where it was";

/// For each node the nodes that it leads to.
fn reach(next: &[Vec<usize>]) -> Vec<Vec<bool>> {
    let from = |start: usize| {
        let mut seen = vec![false; next.len()];
        let mut open = next[start].clone();
        while let Some(i) = open.pop() {
            if !std::mem::replace(&mut seen[i], true) {
                open.extend(&next[i]);
            }
        }
        seen
    };
    (0..next.len()).map(from).collect()
}

impl Places {
    /// The page at a rest that was judged.
    pub fn at_rest(rows: &Rows) -> Self {
        let mut names = Names::new();
        learn(&mut names, rows);
        Self {
            start: Some(Layout::of(rows)),
            names,
            ..Self::default()
        }
    }

    /// This page at a rest without its file, after `before`.
    pub fn without_file(mut self, before: &Self, now: &Rows, page: &PageId) -> Self {
        let mut names = before.names.clone();
        learn(&mut names, now);
        if planted_faults::fault!(
            "holon-file-sync::judge-a-page-without-its-file-keeps-the-texts-of-its-lines",
            true,
            false
        ) {
            self.names.clone_from(&names);
        }
        self.gone_without_file.clone_from(&before.gone_without_file);
        for id in before.hands(&names, page).0.gone {
            let texts = names.iter().filter(|(_, ids)| ids.contains(&id));
            let texts = texts.map(|(text, _)| text.clone()).collect();
            self.gone_without_file.insert(id, texts);
        }
        self.gone_without_file.retain(|id, _| !now.has(id));
        self
    }

    /// Each line stands where it stood at the last rest.
    pub fn stands_as_at_rest(&self, now: &Rows) -> bool {
        self.start.as_ref() == Some(&Layout::of(now))
    }

    /// The texts that this line had when Holon deleted it without a file.
    pub fn gone_before(&self, id: &EntityUri) -> Option<&BTreeSet<String>> {
        planted_faults::fault!(
            "holon-file-sync::judge-an-old-window-brings-a-line-back-that-no-file-showed-gone",
            self.gone_without_file.get(id),
            None
        )
    }

    pub fn holon_did(&mut self, old: &Rows, new: &Rows) {
        learn(&mut self.names, old);
        learn(&mut self.names, new);
        let (old, new) = (Layout::of(old), Layout::of(new));
        self.start.get_or_insert_with(|| old.clone());
        if old != new {
            self.did.push(Did::Holon(old, new));
        }
    }

    /// The page file got `new` in place of `replaced`.
    pub fn file_did(&mut self, replaced: &str, new: &str, page: &PageId) {
        for text in [replaced, new] {
            if Rows::of_text(text, page).is_none() {
                self.not_judged.get_or_insert("a text without lines");
                return;
            }
            for line in read_outline(text).expect("an outline").lines {
                if let Some(id) = line.id {
                    let ids = self.names.entry(line.text).or_default();
                    ids.insert(EntityUri::block(&id));
                }
            }
        }
        if self.start.is_none() {
            self.start = Some(Layout::of_text(replaced, &self.names, page).0);
        }
        let step = Did::File(replaced.to_string(), new.to_string());
        self.did.push(step);
    }

    /// A slot got `new` in place of `replaced`.
    pub fn slot_did(&mut self, replaced: &str, new: &str, page: &PageId) {
        let before = self.did.len();
        self.file_did(replaced, new, page);
        for did in &mut self.did[before..] {
            *did = Did::Slot(replaced.to_string(), new.to_string());
        }
    }

    /// The user deletes the page in Holon. `texts`: of all files at this
    /// moment.
    pub fn page_deleted<'a>(&mut self, texts: impl Iterator<Item = &'a str>) {
        self.deleted = Some((self.did.len(), texts.map(String::from).collect()));
    }

    /// Without the edits of Holon that stood in no file when Holon deleted the
    /// page. `None`: there is no such edit.
    pub fn without_unwritten(&self, now: &Rows, page: &PageId) -> Option<Self> {
        let (before, texts) = self.deleted.as_ref()?;
        let mut names = self.names.clone();
        learn(&mut names, now);
        let files: Vec<Layout> = (texts.iter())
            .map(|text| Layout::of_text(text, &names, page).0)
            .collect();
        let unwritten = |(at, did): (usize, &Did)| match did {
            Did::Holon(old, new) if at < *before => {
                let mut hand = Hand::default();
                hand.change(old, new);
                !hand.is_empty() && !files.iter().any(|file| hand.stands_in(file))
            }
            _ => false,
        };
        let stays: Vec<bool> = (self.did.iter().enumerate())
            .map(|did| !unwritten(did))
            .collect();
        if stays.iter().all(|stays| *stays) {
            return None;
        }
        let mut less = self.clone();
        let mut stays = stays.into_iter();
        less.did
            .retain(|_| stays.next().expect("one for each edit"));
        Some(less)
    }

    /// What Holon and what the file did.
    fn hands(&self, names: &Names, page: &PageId) -> (Hand, Hand) {
        let (mut holon, mut file) = (Hand::default(), Hand::default());
        for did in &self.did {
            match did {
                Did::Holon(old, new) => {
                    let went = moved(old, new).maybe;
                    for (id, anchor) in &holon.new_behind {
                        if went.contains(anchor) && old.neighbour_before(id) == Some(anchor) {
                            let placed = file.moved.iter().chain(file.parents.keys());
                            let before = placed.filter(|line| old.before(line, id));
                            holon
                                .left
                                .extend(before.map(|line| (id.clone(), line.clone())));
                        }
                    }
                    holon.change(old, new);
                }
                Did::File(old, new) => {
                    let [old, new] = [old, new].map(|text| Layout::of_text(text, names, page));
                    file.unknown.extend(old.1.into_iter().chain(new.1));
                    file.change(&old.0, &new.0);
                }
                Did::Slot(old, new) => {
                    let line = |text: &str, id: &EntityUri| {
                        let lines = read_outline(text).map(|o| o.lines).unwrap_or_default();
                        lines.into_iter().find(|l| match &l.id {
                            Some(named) => EntityUri::block(named) == *id,
                            None => names.get(&l.text).is_some_and(|ids| ids.contains(id)),
                        })
                    };
                    let [was, is] = [old, new].map(|text| Layout::of_text(text, names, page));
                    let mut stay = file.gone.clone();
                    stay.retain(|id| {
                        was.0.has(id)
                            && was.0.parent(id) == is.0.parent(id)
                            && line(old, id) == line(new, id)
                    });
                    file.unknown.extend(was.1.into_iter().chain(is.1));
                    file.change(&was.0, &is.0);
                    if planted_faults::fault!(
                        "holon-file-sync::judge-a-slot-save-leaves-an-unchanged-line-deleted",
                        true,
                        false
                    ) {
                        file.gone.extend(stay);
                    }
                }
            }
        }
        (holon, file)
    }

    pub fn file_moved(&self, id: &EntityUri, now: &Rows, page: &PageId) -> bool {
        let mut names = self.names.clone();
        learn(&mut names, now);
        self.hands(&names, page).1.moved.contains(id)
    }

    pub fn both_moved(&self, id: &EntityUri, now: &Rows, page: &PageId) -> bool {
        let mut names = self.names.clone();
        learn(&mut names, now);
        let (holon, file) = self.hands(&names, page);
        holon.moved.contains(id) && file.moved.contains(id)
    }

    /// Each line stands below the line where its side put it, and each pair in
    /// the order of the side that changed it, or in the old one. The counts of
    /// what this judged and left out, or the first line that stands wrong.
    pub fn check(&self, now: &Rows, page: &PageId) -> Result<BTreeMap<&'static str, u64>, String> {
        let mut counts = BTreeMap::new();
        let Some(start) = &self.start else {
            return Ok(counts);
        };
        let mut names = self.names.clone();
        learn(&mut names, now);
        let (holon, file) = self.hands(&names, page);
        let rest = Layout::of(now);
        let known = |id: &EntityUri| !holon.unknown.contains(id) && !file.unknown.contains(id);
        let had = start.lines.iter().map(|(id, _)| (id, "the last rest"));
        let new = [("Holon", &holon), ("the file", &file)]
            .into_iter()
            .flat_map(|(who, hand)| hand.parents.keys().map(move |id| (id, who)));
        let gone_before = |id: &EntityUri| self.gone_before(id).is_some();
        let old = (file.parents.keys()).filter(|id| gone_before(id) && !rest.has(id));
        counts.insert(GONE_WITHOUT_FILE, old.count() as u64);
        let in_copy = |id: &EntityUri| {
            let there = self.in_copy_of_deleted.contains(id);
            file.parents.contains_key(id)
                && !rest.has(id)
                && planted_faults::fault!(
                    "holon-file-sync::judge-a-line-for-a-deleted-page-stands-in-its-copy",
                    there,
                    false
                )
        };
        let copied = file.parents.keys().filter(|id| in_copy(id)).count();
        counts.insert(IN_COPY_OF_DELETED, copied as u64);
        let lost = had.chain(new).find(|(id, _)| {
            let gone = holon.gone.contains(*id)
                || gone_before(id)
                || in_copy(id)
                || file.gone.contains(*id)
                || self.typed_over.contains(*id);
            known(id) && !gone && !rest.has(id)
        });
        if let Some((id, who)) = lost {
            let id = id.id();
            return Err(format!("{who} had {id}, nobody deleted it, and it is gone"));
        }
        let unknown = rest.lines.iter().filter(|(id, _)| !known(id)).count();
        counts.insert(UNKNOWN_LINE, unknown as u64);
        self.check_parents(&rest, &holon, &file, known, page, &mut counts)?;
        let mut texts = Vec::from_iter(self.did.iter().filter_map(|did| match did {
            Did::File(_, new) => Some((true, Layout::of_text(new, &names, page).0)),
            Did::Slot(_, new) => Some((false, Layout::of_text(new, &names, page).0)),
            Did::Holon(..) => None,
        }));
        texts.reverse();
        let in_copy = |first: &EntityUri, second: &EntityUri| {
            let newest = texts.iter().find(|(_, text)| text.before(first, second));
            newest.is_some_and(|(is_file, text)| *is_file && self.told_copies.contains(text))
        };
        self.check_order(&rest, &holon, &file, known, in_copy, &mut counts)?;
        let both = !holon.moved.is_empty() && !file.moved.is_empty();
        if both {
            counts.insert(PAIRS_OF_BOTH, counts[PAIRS]);
        }
        let who = match (holon.moved.is_empty(), file.moved.is_empty()) {
            (true, true) => NOBODY,
            (false, true) => HOLON_ALONE,
            (true, false) => FILE_ALONE,
            (false, false) => BOTH,
        };
        counts.insert(who, 1);
        Ok(counts)
    }

    fn check_parents(
        &self,
        rest: &Layout,
        holon: &Hand,
        file: &Hand,
        known: impl Fn(&EntityUri) -> bool,
        page: &PageId,
        counts: &mut BTreeMap<&'static str, u64>,
    ) -> Result<(), String> {
        let wished = |id: &EntityUri| -> BTreeSet<EntityUri> {
            let by_side = [holon, file].map(|hand| hand.parents.get(id).cloned());
            let mut by_side: BTreeSet<_> = by_side.into_iter().flatten().collect();
            if by_side.is_empty() {
                let old = self.start.as_ref().and_then(|start| start.parent(id));
                by_side.extend(old.cloned().flatten());
            }
            by_side
        };
        let wishes: Vec<_> = rest.lines.iter().map(|(id, _)| wished(id)).collect();
        let next = |wish: &BTreeSet<EntityUri>| {
            let up = wish.iter().filter_map(|p| rest.at.get(p).copied());
            up.collect()
        };
        let reach = reach(&wishes.iter().map(next).collect::<Vec<Vec<usize>>>());
        for (i, (id, there)) in rest.lines.iter().enumerate().filter(|(_, l)| known(&l.0)) {
            if reach[i][i] {
                *counts.entry(UNDER_EACH_OTHER).or_default() += 1;
                continue;
            }
            if wishes[i].len() > 1 {
                let there_is = |p: &EntityUri| rest.has(p) || p == page;
                let below_a_third = planted_faults::fault!(
                    "holon-file-sync::judge-a-line-that-two-sides-moved-stands-anywhere",
                    wishes[i].iter().all(there_is)
                        && !there.as_ref().is_some_and(|p| wishes[i].contains(p)),
                    false
                );
                if below_a_third {
                    return Err(format!(
                        "Holon and the file put {} below {:?}, and at rest it stands below {there:?}",
                        id.id(),
                        wishes[i]
                    ));
                }
                *counts.entry(TWO_PARENTS).or_default() += 1;
                continue;
            }
            let Some(parent) = wishes[i].first().filter(|p| rest.has(p) || *p == page) else {
                *counts.entry(PARENT_GONE).or_default() += 1;
                continue;
            };
            let in_holons_row = there.is_some()
                && !holon.parents.contains_key(id)
                && holon.moved_below.get(id) == there.as_ref();
            let in_holons_row = planted_faults::fault!(
                "holon-file-sync::judge-a-move-of-holon-in-a-row-is-no-place",
                in_holons_row,
                false
            );
            if there.as_ref() != Some(parent) && in_holons_row {
                *counts.entry(MOVED_IN_ITS_ROW).or_default() += 1;
                continue;
            }
            let before_its_move = |hand: &Hand| {
                hand.gone.contains(id)
                    && hand.parents.contains_key(id)
                    && hand.was_below.get(id) == there.as_ref()
            };
            if there.as_ref() != Some(parent)
                && planted_faults::fault!(
                    "holon-file-sync::judge-a-line-deleted-after-its-move-is-back-where-it-was",
                    there.is_some() && [holon, file].into_iter().any(before_its_move),
                    false
                )
            {
                *counts.entry(BACK_BEFORE_ITS_MOVE).or_default() += 1;
                continue;
            }
            if there.as_ref() != Some(parent) {
                let who = match (
                    holon.parents.contains_key(id),
                    file.parents.contains_key(id),
                ) {
                    (true, true) => "both sides",
                    (true, false) => "Holon",
                    (false, true) => "the file",
                    (false, false) => "the last rest",
                };
                return Err(format!(
                    "{who} put {} below {}, and at rest it stands below {:?}",
                    id.id(),
                    parent.id(),
                    there.as_ref().map(|p| p.id())
                ));
            }
        }
        Ok(())
    }

    /// Whether `a` belongs before `b`, by whose wish; both orders when the
    /// two sides want different ones; none when nobody wants one.
    fn order(
        &self,
        a: &EntityUri,
        b: &EntityUri,
        holon: &Hand,
        file: &Hand,
    ) -> Vec<(bool, &'static str)> {
        let key = pair(a, b);
        let side = |hand: &Hand| hand.pairs.get(&key).copied();
        let turned = |smaller_first: bool| smaller_first == (*a < *b);
        match (side(holon), side(file)) {
            (Some(None), _) | (_, Some(None)) => Vec::new(),
            (None, None) => {
                let start = self.start.as_ref().expect("a start");
                let beside = start.beside(a, b);
                let old = beside.then(|| (start.before(a, b), "the last rest"));
                old.into_iter().collect()
            }
            (Some(Some(h)), Some(Some(f))) if h != f => {
                vec![(turned(h), "Holon"), (turned(f), "the file")]
            }
            (Some(Some(h)), None) => vec![(turned(h), "Holon")],
            (None, Some(Some(f))) => vec![(turned(f), "the file")],
            (Some(Some(h)), Some(Some(_))) => vec![(turned(h), "both sides")],
        }
    }

    /// The file moved one of the two lines and deleted the other one, which is
    /// back behind the line that stood before it.
    fn back_at_its_neighbour(
        &self,
        a: &EntityUri,
        b: &EntityUri,
        rest: &Layout,
        file: &Hand,
    ) -> bool {
        let start = self.start.as_ref().expect("a start");
        let back = |moved: &EntityUri, back: &EntityUri| {
            let before = rest.neighbour_before(back);
            file.moved.contains(moved)
                && file.gone.contains(back)
                && before.is_some()
                && before == start.neighbour_before(back)
        };
        planted_faults::fault!(
            "holon-file-sync::judge-a-line-that-is-back-keeps-its-order-to-a-moved-one",
            back(a, b) || back(b, a),
            false
        )
    }

    /// Holon put one of the two lines behind another line, where it stands but
    /// for lines that the file put there, and the file moved the other one.
    fn new_at_its_neighbour(
        &self,
        a: &EntityUri,
        b: &EntityUri,
        rest: &Layout,
        holon: &Hand,
        file: &Hand,
    ) -> bool {
        // A line that was cut and pasted in two saves has only its new parent.
        let placed = |id: &EntityUri| {
            file.moved.contains(id)
                || planted_faults::fault!(
                    "holon-file-sync::judge-a-line-that-the-file-cut-and-pasted-was-moved",
                    file.parents.contains_key(id),
                    false
                )
        };
        let stands = |new: &EntityUri| {
            let Some(anchor) = holon.new_behind.get(new) else {
                return false;
            };
            let mut before = rest.neighbour_before(new);
            while let Some(id) = before.filter(|id| *id != anchor) {
                if !placed(id) {
                    return false;
                }
                before = rest.neighbour_before(id);
            }
            before.is_some()
        };
        planted_faults::fault!(
            "holon-file-sync::judge-a-new-line-keeps-its-place-behind-its-neighbour",
            placed(a) && stands(b) || placed(b) && stands(a),
            false
        )
    }

    fn check_order(
        &self,
        rest: &Layout,
        holon: &Hand,
        file: &Hand,
        known: impl Fn(&EntityUri) -> bool,
        in_copy: impl Fn(&EntityUri, &EntityUri) -> bool,
        counts: &mut BTreeMap<&'static str, u64>,
    ) -> Result<(), String> {
        let (mut judged, mut in_a_ring, mut beside, mut back) = (0, 0, 0, 0);
        let (mut new, mut deleted) = (0, 0);
        let (mut left, mut copied) = (0, 0);
        for (parent, row) in rest.rows() {
            let row: Vec<&EntityUri> = row.into_iter().filter(|id| known(id)).collect();
            let mut next = vec![Vec::new(); row.len()];
            let mut pairs = Vec::new();
            for i in 0..row.len() {
                for j in i + 1..row.len() {
                    let wishes = self.order(row[i], row[j], holon, file);
                    if matches!(wishes[..], [(false, "the last rest")])
                        && self.back_at_its_neighbour(row[i], row[j], rest, file)
                    {
                        back += 1;
                        continue;
                    }
                    if matches!(wishes[..], [(false, "Holon")])
                        && self.new_at_its_neighbour(row[i], row[j], rest, holon, file)
                    {
                        new += 1;
                        continue;
                    }
                    if matches!(wishes[..], [(false, "Holon")])
                        && planted_faults::fault!(
                            "holon-file-sync::judge-a-new-line-has-no-place-after-its-neighbour-left",
                            holon.left.contains(&(row[j].clone(), row[i].clone())),
                            false
                        )
                    {
                        left += 1;
                        continue;
                    }
                    if matches!(wishes[..], [(false, "the file")])
                        && planted_faults::fault!(
                            "holon-file-sync::judge-the-order-of-a-text-stands-in-its-told-copy",
                            in_copy(row[j], row[i]),
                            false
                        )
                    {
                        copied += 1;
                        continue;
                    }
                    let gone = file.gone.contains(row[i]) || file.gone.contains(row[j]);
                    if matches!(wishes[..], [(false, "the file")])
                        && planted_faults::fault!(
                            "holon-file-sync::judge-a-line-that-the-file-deleted-has-no-place-there",
                            gone,
                            false
                        )
                    {
                        deleted += 1;
                        continue;
                    }
                    for (as_it_stands, _) in &wishes {
                        let (from, to) = if *as_it_stands { (i, j) } else { (j, i) };
                        next[from].push(to);
                    }
                    pairs.extend(wishes.first().map(|wish| (i, j, *wish)));
                }
            }
            let reach = reach(&next);
            let ring = |i: usize, j: usize| reach[i][j] && reach[j][i];
            let rings = pairs.iter().filter(|(i, j, _)| ring(*i, *j)).count() as u64;
            in_a_ring += rings;
            judged += pairs.len() as u64 - rings;
            if rings > 0 {
                beside += pairs.len() as u64 - rings;
            }
            let wrong = |(i, j, wish): &&(usize, usize, (bool, _))| !wish.0 && !ring(*i, *j);
            if let Some((i, j, (_, who))) = pairs.iter().find(wrong) {
                let names: Vec<_> = row.iter().map(|id| id.id()).collect();
                return Err(format!(
                    "{who} put {} before {}, and at rest the row below {} is [{}]",
                    row[*j].id(),
                    row[*i].id(),
                    parent.id(),
                    names.join(" ")
                ));
            }
        }
        for (what, n) in [
            (PAIRS, judged),
            (IN_A_RING, in_a_ring),
            (BESIDE_A_RING, beside),
            (BACK_AT_ITS_NEIGHBOUR, back),
            (NEW_AT_ITS_NEIGHBOUR, new),
            (NEIGHBOUR_LEFT, left),
            (ORDER_IN_TOLD_COPY, copied),
            (DELETED_AFTER_ITS_MOVE, deleted),
        ] {
            counts.insert(what, n);
        }
        Ok(())
    }
}

#[cfg(test)]
fn page_of(lines: &str) -> String {
    let mut text = "#+ID: p1\n#+TITLE: page\n".to_string();
    for line in lines.split_whitespace() {
        let name = line.trim_start_matches('.');
        let depth = line.len() - name.len();
        text += &format!("{}- {name} <<{name}>>\n", "  ".repeat(depth));
    }
    text
}

/// All orders of four lines under one parent, from the file and from Holon:
/// each other order at rest is red, also the one that comes when a line counts
/// as moved because of the line before it.
#[test]
fn a_row_in_another_order_than_the_side_that_moved_is_red() {
    super::format::use_org(false);
    let page = super::case::page_id();
    let rows = |lines: &str| Rows::of_text(&page_of(lines), &page).unwrap();
    let mut orders = Vec::new();
    for at in 0..256 {
        let order = [at / 64, at / 16 % 4, at / 4 % 4, at % 4];
        if BTreeSet::from(order).len() == 4 {
            orders.push(order.map(|i| ["a", "b", "c", "d"][i]).join(" "));
        }
    }
    assert_eq!(orders.len(), 24);
    for wanted in &orders {
        let (mut file, mut holon) = (Places::default(), Places::default());
        file.file_did(&page_of("a b c d"), &page_of(wanted), &page);
        holon.holon_did(&rows("a b c d"), &rows(wanted));
        for at_rest in &orders {
            for places in [&file, &holon] {
                let green = places.check(&rows(at_rest), &page).is_ok();
                assert_eq!(green, at_rest == wanted, "{wanted}, {at_rest}");
            }
        }
    }
}

/// The file puts `a` below `b`: at rest it can stand under the page only when
/// Holon moved this line in its row, and below no third line.
#[test]
fn a_line_that_the_file_puts_below_another_stands_in_its_row_only_after_a_move_of_holon() {
    super::format::use_org(false);
    let page = super::case::page_id();
    let rows = |lines: &str| Rows::of_text(&page_of(lines), &page).unwrap();
    let end = |holon: &str, at_rest: &str| {
        let mut places = Places::default();
        places.holon_did(&rows("a b c d"), &rows(holon));
        places.file_did(&page_of("a b c d"), &page_of("b .a c d"), &page);
        places.check(&rows(at_rest), &page)
    };
    let counts = end("b c d a", "b c d a").unwrap();
    assert_eq!(counts.get(MOVED_IN_ITS_ROW), Some(&1));
    assert!(end("b c d a", "b c .a d").is_err());
    assert!(end("a d b c", "a d b c").is_err());
}

/// One side puts `a` below `b` and then deletes it: when it is back it stands
/// where it was, and nowhere else. A line that was not deleted stays below `b`.
#[test]
fn a_line_that_was_put_below_another_and_deleted_is_back_where_it_was() {
    super::format::use_org(false);
    let page = super::case::page_id();
    let rows = |lines: &str| Rows::of_text(&page_of(lines), &page).unwrap();
    let moved = ["a b c d", "b .a c d", "b c d"];
    for steps in [&moved[..], &moved[..2]] {
        let (mut file, mut holon) = (Places::default(), Places::default());
        for two in steps.windows(2) {
            file.file_did(&page_of(two[0]), &page_of(two[1]), &page);
            holon.holon_did(&rows(two[0]), &rows(two[1]));
        }
        for places in [&file, &holon] {
            let back = places.check(&rows("a b c d"), &page);
            assert_eq!(back.is_ok(), steps.len() == 3, "{back:?}");
            if let Ok(counts) = back {
                assert_eq!(counts.get(BACK_BEFORE_ITS_MOVE), Some(&1));
            }
            assert!(places.check(&rows("b c .a d"), &page).is_err());
        }
    }
}

/// The file changes the order of `a` and `b` and deletes `c`, which comes back:
/// it can stand before the moved `a` only behind its old neighbour `b`.
#[test]
fn a_line_that_is_back_stands_before_a_moved_one_only_behind_its_old_neighbour() {
    super::format::use_org(false);
    let page = super::case::page_id();
    let rows = |lines: &str| Rows::of_text(&page_of(lines), &page).unwrap();
    let end = |file: &str, at_rest: &str| {
        let mut places = Places::default();
        places.file_did(&page_of("a b c d"), &page_of(file), &page);
        places.check(&rows(at_rest), &page)
    };
    let counts = end("b a", "b c a").unwrap();
    assert_eq!(counts.get(BACK_AT_ITS_NEIGHBOUR), Some(&1));
    assert_eq!(end("b a", "b a c").unwrap()[BACK_AT_ITS_NEIGHBOUR], 0);
    assert!(end("b a", "c b a").is_err());
    assert!(end("b a c", "b c a").is_err());
}

/// Each edit is told at another moment, so the store or the file of an edit
/// can have the edit of the other side already.
#[test]
fn each_pair_outside_a_ring_stands_as_the_side_that_changed_it_has_it() {
    super::format::use_org(false);
    let page = super::case::page_id();
    let rows = |lines: &str| Rows::of_text(&page_of(lines), &page).unwrap();
    // Start, Holon, the file; then at rest: right, or wrong.
    for (start, holon, file, right, wrong) in [
        (
            "a b c d",
            "d a b c",
            "b c a d",
            vec!["d b c a"],
            vec!["b c a d", "d a b c", "d b .c a", "b d c a", "a b c d"],
        ),
        // The file moves e behind b, Holon moves b to the end.
        (
            "a b c d e",
            "a c d e b",
            "a b e c d",
            vec!["a e c d b"],
            vec!["a c d b e", "a c d e b", "a b e c d"],
        ),
        // Three wishes for a, b and c are a ring; d and e are beside it.
        (
            "a b c d e",
            "a c b d e",
            "b a c e d",
            vec!["a b c e d", "c b a e d", "b c a e d"],
            vec!["a b c d e", "b a c d e", "a b e c d", "e a b c d"],
        ),
        // Holon moves a below c, the file moves b before a.
        (
            "a b c",
            "b c .a",
            "b a c",
            vec!["b c .a"],
            vec!["b a c", "a b c", "c b .a"],
        ),
        // The file moves a below b, Holon moves b below a.
        (
            "a b c",
            "a .b c",
            "b .a c",
            vec!["a .b c", "b .a c", "a b c"],
            vec!["a .b .c"],
        ),
        // Each side puts d below another line.
        (
            "a b c d",
            "a .d b c",
            "a b .d c",
            vec!["a .d b c", "a b .d c"],
            vec!["a b c .d", "a b c d"],
        ),
        // Both take a line to the end.
        (
            "a b c",
            "a c b",
            "b c a",
            vec!["c b a"],
            vec!["c a b", "a b c"],
        ),
        // Nobody edits.
        (
            "a .b c",
            "a .b c",
            "a .b c",
            vec!["a .b c"],
            vec!["c a .b", "a b c"],
        ),
    ] {
        let mut places = Places::at_rest(&rows(start));
        places.holon_did(&rows(start), &rows(holon));
        places.file_did(&page_of(start), &page_of(file), &page);
        for (ends, green) in [(right, true), (wrong, false)] {
            for at_rest in ends {
                let end = places.check(&rows(at_rest), &page);
                assert_eq!(
                    end.is_ok(),
                    green,
                    "{start}: Holon {holon}, file {file}, rest {at_rest}: {end:?}"
                );
            }
        }
    }
}

/// A text without ids: the line is known by the text that it had, and a text
/// that stands twice tells nothing.
#[test]
fn a_line_without_an_id_is_known_by_its_text() {
    super::format::use_org(false);
    let page = super::case::page_id();
    let rows = |lines: &str| Rows::of_text(&page_of(lines), &page).unwrap();
    let bare = |lines: &str| {
        let text = page_of(lines);
        let line = |l: &str| l.split(" <<").next().unwrap().to_string() + "\n";
        text.lines().map(line).collect::<String>()
    };
    let mut places = Places::at_rest(&rows("a b c"));
    places.file_did(&page_of("a b c"), &bare("b a c"), &page);
    assert!(places.check(&rows("b a c"), &page).is_ok());
    assert!(places.check(&rows("a b c"), &page).is_err());
    // Only the line that was typed over may go.
    let mut places = Places::at_rest(&rows("a b c"));
    assert!(places.check(&rows("a c"), &page).is_err());
    places.typed_over = rows("b").ids().cloned().collect();
    assert!(places.check(&rows("a c"), &page).is_ok());
    assert!(places.check(&rows("a b"), &page).is_err());
    let mut places = Places::at_rest(&rows("a b c"));
    places.file_did(&page_of("a b c"), &bare("b a c a"), &page);
    let counts = places.check(&rows("a b c"), &page).unwrap();
    assert_eq!((counts[UNKNOWN_LINE], counts[PAIRS]), (1, 1));
}

/// Assures the set of moved lines: a pair that changes places has two
/// readings, a line that goes over two others has one.
#[test]
fn a_moved_line_is_outside_the_longest_row() {
    super::format::use_org(false);
    let page = super::case::page_id();
    let layout = |lines: &str| Layout::of(&Rows::of_text(&page_of(lines), &page).unwrap());
    for (old, new, surely, maybe) in [
        ("a b c", "a b c", "", ""),
        ("a b", "b a", "", "a b"),
        ("a b c", "b c a", "a", "a"),
        ("a b c d", "c d a b", "", "a b c d"),
        ("a b c d e", "c d e a b", "a b", "a b"),
        ("a .b c", "a b c", "b", "b"),
        ("a b", "a x b", "", ""),
        ("a b c", "a c", "", ""),
    ] {
        let set = |ids: &str| ids.split_whitespace().map(EntityUri::block).collect();
        let expected = Moved {
            surely: set(surely),
            maybe: set(maybe),
        };
        assert_eq!(
            moved(&layout(old), &layout(new)),
            expected,
            "{old} -> {new}"
        );
    }
}

/// Holon moves a line, and the page is deleted: only the edits that no file had
/// go, and only the ones before the deletion.
#[test]
fn only_places_of_holon_that_no_file_had_go_with_the_page() {
    super::format::use_org(false);
    let page = super::case::page_id();
    let rows = |lines: &str| Rows::of_text(&page_of(lines), &page).unwrap();
    for (holon, files, goes) in [
        ("b a c", vec!["a b c"], true),
        ("b a c", vec![], true),
        ("b a c", vec!["b a c"], false),
        ("b a c", vec!["a b c", "b a c"], false),
        ("a .b c", vec!["a b c"], true),
        ("a .b c", vec!["a .b c"], false),
        // It takes a and b apart.
        ("a x b c", vec!["a b c"], true),
        ("a x b c", vec!["a x b c"], false),
        // No place changed.
        ("a b c", vec![], false),
        // It only deletes a line.
        ("a b", vec![], false),
    ] {
        let texts: Vec<String> = files.iter().map(|text| page_of(text)).collect();
        let texts = || texts.iter().map(String::as_str);
        let base = rows("a b c");
        let mut before = Places::at_rest(&base);
        before.holon_did(&base, &rows(holon));
        let mut after = Places::at_rest(&base);
        before.page_deleted(texts());
        after.page_deleted(texts());
        after.holon_did(&base, &rows(holon));
        let case = format!("{holon}, files {files:?}");
        let less = before.without_unwritten(&base, &page);
        assert_eq!(less.is_some(), goes, "{case}");
        if let Some(less) = less {
            assert!(before.check(&base, &page).is_err(), "{case}");
            assert!(less.check(&base, &page).is_ok(), "{case}");
        }
        assert!(after.without_unwritten(&base, &page).is_none(), "{case}");
    }
    let base = rows("a .b c");
    let mut under = Places::at_rest(&base);
    under.holon_did(&base, &rows("a c .b"));
    under.page_deleted([page_of("a .b c").as_str()].into_iter());
    assert!(under.without_unwritten(&base, &page).is_some());
    let base = rows("a b c d");
    let mut both = Places::at_rest(&base);
    assert!(both.without_unwritten(&base, &page).is_none());
    both.holon_did(&base, &rows("b a c d"));
    both.file_did(&page_of("a b c d"), &page_of("a b d c"), &page);
    both.page_deleted([page_of("a b d c").as_str()].into_iter());
    let less = both.without_unwritten(&base, &page).unwrap();
    assert!(less.check(&rows("a b d c"), &page).is_ok());
    assert!(less.check(&base, &page).is_err());
}

/// The page has no file at a rest, and an old window saves its text later: a
/// line that Holon had deleted before that rest may stay away, each other line
/// of the window may not.
#[test]
fn only_a_line_that_holon_deleted_without_a_file_may_stay_away_after_an_old_save() {
    let page = super::case::page_id();
    let rows = |text: &str| Rows::of_text(&page_of(text), &page).unwrap();
    for (deleted_before, at_rest, good) in [("c", "a b", true), ("b", "a b", false)] {
        let all = rows("a b c");
        let left: Vec<&str> = ["a", "b", "c"]
            .into_iter()
            .filter(|line| *line != deleted_before)
            .collect();
        let left = rows(&left.join(" "));
        let mut before = Places::at_rest(&all);
        before.holon_did(&all, &left);
        let mut now = Places::at_rest(&left).without_file(&before, &left, &page);
        now.file_did("", &page_of("a b c"), &page);
        let judged = now.check(&rows(at_rest), &page);
        assert_eq!(judged.is_ok(), good, "{deleted_before}: {judged:?}");
        if let Ok(counts) = judged {
            assert_eq!(counts[GONE_WITHOUT_FILE], 1);
        }
    }
}

/// A new line of Holon keeps no order to a line that the file moved, only
/// behind its own neighbour; a line that the file moved and deleted has no
/// place, only when the file deleted it.
#[test]
fn a_new_or_a_deleted_line_leaves_only_its_own_pairs_out() {
    super::format::use_org(false);
    let page = super::case::page_id();
    let rows = |lines: &str| Rows::of_text(&page_of(lines), &page).unwrap();
    for (holon, files, at_rest, good) in [
        ("a b n c", vec!["b a c"], "b n a c", true),
        ("a b n c", vec!["b a c"], "b a n c", true),
        ("a b n c", vec!["b a c"], "b a c n", false),
        ("a b n c", vec!["a b c"], "b n a c", false),
        ("a b n c", vec!["b c", "b c a"], "b n c a", true),
        ("a b n c", vec!["b c", "b a c"], "b n a c", true),
        ("a b n c", vec!["b c", "b c a"], "n b c a", false),
        ("a b c", vec!["b a c", "b c"], "a b c", true),
        ("a b c", vec!["b a c"], "a b c", false),
    ] {
        let mut places = Places::at_rest(&rows("a b c"));
        places.holon_did(&rows("a b c"), &rows(holon));
        let mut old = "a b c";
        for new in files {
            places.file_did(&page_of(old), &page_of(new), &page);
            old = new;
        }
        let judged = places.check(&rows(at_rest), &page);
        assert_eq!(
            judged.is_ok(),
            good,
            "{holon}, {old}, {at_rest}: {judged:?}"
        );
    }
}

/// An edit that went into a slot puts a line below another one, and a later
/// save of the page moves this line in its row: the later place counts.
#[test]
fn a_later_move_in_the_page_counts_over_an_older_one_in_a_slot() {
    super::format::use_org(false);
    let page = super::case::page_id();
    let rows = |lines: &str| Rows::of_text(&page_of(lines), &page).unwrap();
    for (then, at_rest, good) in [
        ("a b c", "a b c", true),
        ("a b c", "b c .a", false),
        ("b c a", "b c .a", true),
        ("b c a", "b c a", false),
    ] {
        let mut places = Places::at_rest(&rows("b c a"));
        places.file_did(&page_of("b c a"), &page_of("b c .a"), &page);
        places.file_did(&page_of("b c a"), &page_of(then), &page);
        let judged = places.check(&rows(at_rest), &page);
        assert_eq!(judged.is_ok(), good, "{then}, {at_rest}: {judged:?}");
    }
}

/// A slot save that leaves a deleted line as it was brings nothing back; one
/// that changes the line does.
#[test]
fn a_slot_save_brings_a_deleted_line_back_only_with_a_change() {
    let page = super::case::page_id();
    let text = |lines: &str| format!("#+ID: p1\n#+TITLE: page\n- a <<a>>\n{lines}");
    let rows = |t: &str| Rows::of_text(t, &page).unwrap();
    let (old, gone) = (text("- b <<b>>\n- c <<c>>\n"), text("- c <<c>>\n"));
    for (late, slot, red) in [
        ("- b <<b>>\n- c2 <<c>>\n", true, false),
        ("- b2 <<b>>\n- c <<c>>\n", true, true),
        ("- b <<b>>\n- c2 <<c>>\n", false, true),
    ] {
        let mut places = Places::at_rest(&rows(&old));
        places.file_did(&old, &gone, &page);
        match slot {
            true => places.slot_did(&old, &text(late), &page),
            false => places.file_did(&old, &text(late), &page),
        }
        let judged = places.check(&rows(&gone), &page);
        assert_eq!(judged.is_err(), red, "{late} {slot}: {judged:?}");
    }
}

/// A line that only the file put there may end in the kept copy of the deleted
/// page, a line that no copy has may not.
#[test]
fn a_line_for_a_deleted_page_is_in_its_copy_or_lost() {
    let page = super::case::page_id();
    let text = |lines: &str| format!("#+ID: p1\n#+TITLE: page\n{lines}");
    let old = text("- a <<a>>\n");
    let rows = |t: &str| Rows::of_text(t, &page).unwrap();
    for copied in [true, false] {
        let mut places = Places::at_rest(&rows(&old));
        places.holon_did(&rows(&old), &Rows::default());
        places.file_did(&old, &text("- b <<b>>\n- a <<a>>\n"), &page);
        if copied {
            places.in_copy_of_deleted = rows(&text("- b <<b>>\n- a <<a>>\n"))
                .ids()
                .cloned()
                .collect();
        }
        let judged = places.check(&Rows::default(), &page);
        assert_eq!(judged.is_ok(), copied, "{judged:?}");
    }
}

/// Holon puts `n` behind `a`, the file moves `a` behind `b`, and Holon moves
/// `a` away: only the pair of `n` and `b` that was decided before is left out.
#[test]
fn a_new_line_has_no_place_only_after_its_neighbour_left() {
    super::format::use_org(false);
    let page = super::case::page_id();
    let rows = |lines: &str| Rows::of_text(&page_of(lines), &page).unwrap();
    for (taken_in, end, at_rest, left) in [
        ("b a n c", "b n c a", "b n c a", Some(1)),
        // Holon left the neighbour where it was: the three wishes are a ring.
        ("b a n c", "b a n c", "b n a c", Some(0)),
        // The new line was not behind the line that the file moved.
        ("a n b c", "n b c a", "b n c a", None),
        // Another pair of the new line.
        ("b a n c", "b n c a", "b c n a", None),
    ] {
        let mut places = Places::at_rest(&rows("a b c"));
        places.holon_did(&rows("a b c"), &rows("a n b c"));
        places.file_did(&page_of("a b c"), &page_of("b a c"), &page);
        places.holon_did(&rows(taken_in), &rows(end));
        let judged = places.check(&rows(at_rest), &page);
        let count = judged.as_ref().ok().map(|counts| counts[NEIGHBOUR_LEFT]);
        assert_eq!(count, left, "{taken_in}, {end}, {at_rest}: {judged:?}");
    }
}

/// The order of a file text is left out only when a kept copy with a notice
/// has this text whole, and it is the newest text with this order.
#[test]
fn an_order_of_the_file_is_only_in_a_told_copy_of_the_whole_text() {
    super::format::use_org(false);
    let page = super::case::page_id();
    let rows = |lines: &str| Rows::of_text(&page_of(lines), &page).unwrap();
    for (files, copies, pairs) in [
        (vec!["b a c"], vec!["b a c"], Some(1)),
        (vec!["b a c"], vec![], None),
        (vec!["b a c"], vec!["b a"], None),
        (vec!["b a c"], vec!["a b c"], None),
        (vec!["b a c", "b a c d"], vec!["b a c"], None),
    ] {
        let mut places = Places::at_rest(&rows("a b c"));
        let mut old = "a b c";
        for new in &files {
            places.file_did(&page_of(old), &page_of(new), &page);
            old = new;
        }
        places.told_copies = copies.iter().map(|text| Layout::of(&rows(text))).collect();
        let at_rest = if old.contains('d') {
            "a b c d"
        } else {
            "a b c"
        };
        let judged = places.check(&rows(at_rest), &page);
        let count = judged
            .as_ref()
            .ok()
            .map(|counts| counts[ORDER_IN_TOLD_COPY]);
        assert_eq!(count, pairs, "{files:?}, {copies:?}: {judged:?}");
    }
}
