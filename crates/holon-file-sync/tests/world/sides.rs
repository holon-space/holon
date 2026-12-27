//! Which lines and values each side changed since the last rest, from the
//! texts that the test itself wrote. What one side alone changed stands at the
//! next rest; a conflict needs a line that both sides touched.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_api::EntityUri;
use holon_api::Value;
use holon_file_sync::notice::About;
use holon_file_sync::notice::Notice;
use holon_file_sync::types::PageId;

use super::editors::page_lines;
use super::format::Outline;
use super::format::OutlineLine;
use super::format::SHOWN;
use super::format::hidden;
use super::format::is_org;
use super::format::read_outline;
use super::format::shown_in_part;
use super::format::shown_part;
use super::org::marked;
use super::org::split_keyword;
use super::places::Places;
use super::quality::Found;
use super::quality::Quality;
use super::store::SimStore;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Field {
    /// Without the keyword of an org headline.
    Text,
    /// Of an org headline; the outline format has it as the shown field.
    Keyword,
    Shown,
    Hidden,
    Parent,
}

const FIELDS: [Field; 5] = [
    Field::Text,
    Field::Keyword,
    Field::Shown,
    Field::Hidden,
    Field::Parent,
];

/// The two sides changed the two fields, and both changes stand.
pub const KEYWORD_AND_TEXT: &str =
    "org: one side changed the keyword and the other one the text of a line";
pub const OLD_KEYWORD: &str =
    "org: an old window takes back a synced keyword of Holon that it never read (#2082)";
pub const KEYWORD_ALONE: &str = "org: a keyword that one side alone changed";
pub const KEYWORD_OF_BOTH: &str = "org: both sides set another keyword on one line";

thread_local! {
    // One case runs on one thread.
    static CHANGES: Cell<u64> = const { Cell::new(0) };
}

/// One line of a page. `None` as the parent: a line without an id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    text: String,
    shown: Option<String>,
    hidden: Option<String>,
    parent: Option<EntityUri>,
}

impl Row {
    fn get(&self, field: Field) -> Option<String> {
        let (keyword, text) = match is_org() {
            true => split_keyword(&self.text),
            false => (None, self.text.as_str()),
        };
        match field {
            Field::Text => Some(text.to_string()),
            Field::Keyword => keyword.map(str::to_string),
            Field::Shown => self.shown.clone(),
            Field::Hidden => self.hidden.clone(),
            Field::Parent => self.parent.as_ref().map(ToString::to_string),
        }
    }
}

/// The page as one side shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rows {
    /// In the order of the page.
    order: Vec<EntityUri>,
    rows: BTreeMap<EntityUri, Row>,
    /// Parents of lines without an id.
    bare_parents: BTreeSet<EntityUri>,
    pub title: Option<String>,
    /// As in [`HEADS`].
    heads: [Option<String>; 3],
}

const HEADS: [&str; 3] = [
    "the property p of the page",
    "the second key of the drawer of the page",
    "the top text of the page",
];

impl Rows {
    /// Both have the line with the same text, shown value and parent.
    pub fn same_line(&self, other: &Rows, id: &EntityUri) -> bool {
        let (Some(a), Some(b)) = (self.rows.get(id), other.rows.get(id)) else {
            return false;
        };
        (&a.text, &a.shown, &a.parent) == (&b.text, &b.shown, &b.parent)
    }

    /// The lines in the order of the page.
    pub fn in_order(&self) -> &[EntityUri] {
        &self.order
    }

    /// Text and shown field of each line.
    pub fn values(&self) -> BTreeMap<EntityUri, (String, Option<String>)> {
        let value =
            |(id, row): (&EntityUri, &Row)| (id.clone(), (row.text.clone(), row.shown.clone()));
        self.rows.iter().map(value).collect()
    }

    pub fn of_store(store: &SimStore, page: &PageId) -> Self {
        let mut rows = Rows::default();
        if !store.mem.is_live(page) {
            return rows;
        }
        let own = &store.mem.subtree(page)[0].block;
        rows.title = Some(super::format::shown_title(own));
        rows.heads = [
            super::format::page_shown(own),
            super::format::page_second(own),
            super::format::page_top(own),
        ];
        for line in page_lines(store, page) {
            let value = |key: &str| match line.block.properties.get(key) {
                Some(Value::String(v)) => Some(v.clone()),
                _ => None,
            };
            rows.order.push(line.block.id.clone());
            rows.rows.insert(
                line.block.id.clone(),
                Row {
                    text: super::format::shown_text(&line.block),
                    shown: line.block.properties.get(SHOWN).and_then(shown_part),
                    hidden: value(hidden()),
                    parent: Some(line.place.parent.clone()),
                },
            );
        }
        rows
    }

    pub fn has(&self, id: &EntityUri) -> bool {
        self.rows.contains_key(id)
    }

    /// The lines of `base` that have another value here, in what a file shows.
    pub fn other_than<'r>(&'r self, base: &'r Rows) -> impl Iterator<Item = &'r EntityUri> {
        self.order.iter().filter(|id| {
            let row = &self.rows[*id];
            base.rows.get(*id).is_some_and(|old| {
                (&old.text, &old.shown) != (&row.text, &row.shown)
                    || old.parent.is_some() && old.parent != row.parent
            })
        })
    }

    /// A line that `old` lacks, or has with another text, shown value or
    /// parent. Another order alone is no such change.
    pub fn new_to(&self, old: &Rows) -> bool {
        let retitled = self.title.is_some() && old.title.is_some() && self.title != old.title;
        retitled || self.gone_in(old).next().is_some() || self.other_than(old).next().is_some()
    }

    pub fn other_order(&self, old: &Rows) -> bool {
        self.order != old.order
    }

    pub fn other_heads(&self, old: &[Option<String>; 3]) -> bool {
        self.heads != *old
    }

    pub fn same_head(&self, other: &Rows) -> bool {
        (&self.title, &self.heads) == (&other.title, &other.heads)
    }

    pub fn heads(&self) -> &[Option<String>; 3] {
        &self.heads
    }

    /// `id` and the lines above it, up to the page.
    pub fn up_from<'r>(&'r self, id: &'r EntityUri) -> impl Iterator<Item = &'r EntityUri> {
        std::iter::successors(Some(id), |id| {
            self.rows.get(*id).and_then(|row| row.parent.as_ref())
        })
        .filter(|id| self.rows.contains_key(*id))
    }

    pub fn parents(&self) -> BTreeMap<EntityUri, Option<EntityUri>> {
        self.rows
            .iter()
            .map(|(id, row)| (id.clone(), row.parent.clone()))
            .collect()
    }

    /// The same lines in the same order, each under the same parent.
    pub fn same_places(&self, other: &Rows) -> bool {
        self.order == other.order && self.parents() == other.parents()
    }

    /// Each line stands as in `was`, and some may be gone.
    pub fn only_lacks(&self, was: &Rows) -> bool {
        self.heads == was.heads
            && self.title == was.title
            && (self.rows.iter()).all(|(id, row)| was.rows.get(id) == Some(row))
    }

    pub fn ids(&self) -> impl Iterator<Item = &EntityUri> {
        self.order.iter()
    }

    pub fn text_of(&self, id: &EntityUri) -> &str {
        &self.rows[id].text
    }

    /// The words of the text and of the shown field of a line.
    pub fn words_of(&self, id: &EntityUri) -> BTreeSet<String> {
        let row = &self.rows[id];
        super::oracle::words_of_line(&row.text, row.shown.as_deref())
    }

    /// The lines that `new` lacks.
    pub fn gone_in<'r>(&'r self, new: &'r Rows) -> impl Iterator<Item = &'r EntityUri> {
        self.order.iter().filter(|id| !new.rows.contains_key(id))
    }

    /// `None`: no outline, or an id stands two times, so nobody can tell which
    /// line is meant.
    /// `None`: no text of a page, or one id is there two times.
    pub fn of_text(text: &str, page: &PageId) -> Option<Self> {
        let outline = read_outline(text).ok()?;
        let mut ids = BTreeSet::new();
        let twice = |id: &String| !ids.insert(id.clone());
        match outline
            .lines
            .iter()
            .filter_map(|l| l.id.as_ref())
            .any(twice)
        {
            true => None,
            false => Some(Self::of_outline(outline, page)),
        }
    }

    /// The rows that the core reads from an old text: the first line with an
    /// id keeps it. `None`: no outline.
    pub fn of_old_text(text: &str, page: &PageId) -> Option<Self> {
        read_outline(text).ok().map(|o| Self::of_outline(o, page))
    }

    /// The second line with one id counts as a line without an id.
    fn of_outline(outline: Outline, page: &PageId) -> Self {
        let mut rows = Rows {
            title: outline.title,
            heads: [outline.shown, outline.second, outline.top],
            ..Rows::default()
        };
        let mut above: Vec<Option<EntityUri>> = vec![Some(page.clone())];
        for line in outline.lines {
            above.truncate(line.depth + 1);
            let parent = above[line.depth].clone();
            let id = line.id.map(|id| EntityUri::block(&id));
            let id = id.filter(|id| !rows.rows.contains_key(id));
            above.push(id.clone());
            let Some(id) = id else {
                rows.bare_parents.extend(parent);
                continue;
            };
            rows.order.push(id.clone());
            let row = Row {
                text: line.text,
                shown: line.shown,
                hidden: None,
                parent,
            };
            rows.rows.insert(id, row);
        }
        rows
    }
}

/// What one side changed since the last rest.
#[derive(Debug, Clone, Default)]
pub struct Touched {
    /// Changed, new, gone, or the old or new parent of such a line.
    pub lines: BTreeSet<EntityUri>,
    pub gone: BTreeSet<EntityUri>,
    /// The last value; `None` as the outer value: two files hold the change,
    /// and the core takes them in an order of its own.
    pub values: BTreeMap<(EntityUri, Field), Option<Option<String>>>,
    /// The number of the change that set the value last.
    when: BTreeMap<(EntityUri, Field), u64>,
    /// The value before the first change, and the one that the last change
    /// replaced, as its author saw it.
    from: BTreeMap<(EntityUri, Field), Option<String>>,
    over: BTreeMap<(EntityUri, Field), Option<String>>,
    /// Each bold word and each link in the changed texts, before and after.
    marked: BTreeSet<String>,
    pub title: Option<Option<String>>,
    /// As `values`, for the heads of the page.
    heads: [Option<Option<Option<String>>>; 3],
}

impl Touched {
    /// Takes one change back. What a later change set stays.
    pub fn take_back(&mut self, before: &Self, after: &Self) {
        self.lines
            .retain(|id| before.lines.contains(id) || !after.lines.contains(id));
        self.gone
            .retain(|id| before.gone.contains(id) || !after.gone.contains(id));
        for (key, value) in &after.values {
            let old = before.values.get(key);
            if old == Some(value) || self.values.get(key) != Some(value) {
                continue;
            }
            match old {
                Some(old) => self.values.insert(key.clone(), old.clone()),
                None => self.values.remove(key),
            };
            match before.when.get(key) {
                Some(when) => self.when.insert(key.clone(), *when),
                None => self.when.remove(key),
            };
            for (now, old) in [
                (&mut self.from, &before.from),
                (&mut self.over, &before.over),
            ] {
                match old.get(key) {
                    Some(value) => now.insert(key.clone(), value.clone()),
                    None => now.remove(key),
                };
            }
        }
        if before.title != after.title && self.title == after.title {
            self.title = before.title.clone();
        }
        for (i, head) in self.heads.iter_mut().enumerate() {
            if before.heads[i] != after.heads[i] && *head == after.heads[i] {
                *head = before.heads[i].clone();
            }
        }
    }

    /// `slot`: the text went into a file that came off, so a line that it lacks
    /// is not gone.
    pub fn change(&mut self, before: &Rows, after: &Rows, page: &PageId, slot: bool) {
        let now = CHANGES.get() + 1;
        CHANGES.set(now);
        if is_org() {
            let texts = before.rows.values().chain(after.rows.values());
            self.marked.extend(texts.flat_map(|row| marked(&row.text)));
        }
        let mut lines = BTreeSet::new();
        let ids: BTreeSet<_> = before.rows.keys().chain(after.rows.keys()).collect();
        for id in ids {
            let (old, new) = (before.rows.get(id), after.rows.get(id));
            if new.is_none() && slot {
                continue;
            }
            if old.is_none() || new.is_none() || old.unwrap().parent != new.unwrap().parent {
                lines.extend(
                    [old, new]
                        .into_iter()
                        .flatten()
                        .filter_map(|r| r.parent.clone()),
                );
                lines.insert(id.clone());
            }
            let Some(new) = new else {
                self.gone.insert(id.clone());
                continue;
            };
            for field in FIELDS {
                if old.is_none_or(|old| old.get(field) != new.get(field)) {
                    lines.insert(id.clone());
                    let key = (id.clone(), field);
                    let twice = slot && self.values.contains_key(&key);
                    let sticky = self.values.get(&key) == Some(&None);
                    // The check of the last save judges the words of the line.
                    let words = slot && old.is_some() && field == Field::Text;
                    let judged = !twice && !sticky && !words;
                    self.when.insert(key.clone(), now);
                    let was = old.and_then(|old| old.get(field));
                    self.from.entry(key.clone()).or_insert(was.clone());
                    self.over.insert(key.clone(), was);
                    self.values.insert(key, judged.then(|| new.get(field)));
                }
            }
        }
        // A line that took another place between the lines that stayed.
        let common = |rows: &Rows, other: &Rows| -> Vec<EntityUri> {
            let stays = |id: &&EntityUri| other.rows.contains_key(*id);
            rows.order.iter().filter(stays).cloned().collect()
        };
        for (a, b) in common(before, after).iter().zip(&common(after, before)) {
            if a != b {
                lines.extend([a.clone(), b.clone()]);
            }
        }
        lines.extend(after.bare_parents.difference(&before.bare_parents).cloned());
        lines.remove(page);
        self.lines.extend(lines);
        if before.title != after.title {
            let twice = slot && self.title.is_some();
            let sticky = self.title == Some(None);
            self.title = Some(after.title.clone().filter(|_| !twice && !sticky));
        }
        // Who deletes the page sets no property of it.
        let page_goes = planted_faults::fault!(
            "holon-file-sync::judge-who-deletes-a-page-clears-its-properties",
            after.title.is_none() && after.rows.is_empty(),
            false
        );
        for (i, head) in self.heads.iter_mut().enumerate() {
            if before.heads[i] != after.heads[i] {
                let judged = !(slot && head.is_some()) && *head != Some(None) && !page_goes;
                *head = Some(judged.then(|| after.heads[i].clone()));
            }
        }
    }
}

/// `true`: the top text at rest has the texts of both sides, in any order.
fn both_top_texts(now: Option<&str>, a: Option<&str>, b: Option<&str>) -> Result<bool, String> {
    let lines = |text: Option<&str>| -> Vec<String> {
        let mut lines: Vec<_> = text.unwrap_or("").lines().map(str::to_string).collect();
        lines.sort();
        lines
    };
    let now = lines(now);
    if a == b || now.len() < 2 {
        return Ok(false);
    }
    let mut want = [lines(a), lines(b)].concat();
    want.sort();
    want.dedup();
    if now != want {
        return Err(format!(
            "the sides set the top texts {a:?} and {b:?}, at rest: {now:?}"
        ));
    }
    Ok(true)
}

#[test]
fn two_top_texts_are_those_of_both_sides_each_one_time() {
    let (a, b) = (Some("top w5"), Some("top w4"));
    for (now, right) in [
        ("top w5\ntop w4", Some(true)),
        ("top w4\ntop w5", Some(true)),
        ("top w4", Some(false)),
        ("top w5\ntop w3", None),
        ("top w5\ntop w4\ntop w4", None),
    ] {
        assert_eq!(both_top_texts(Some(now), a, b).ok(), right, "{now}");
    }
}

/// The store at a rest without a file, beside the last text that a file showed.
#[derive(Debug, Clone)]
struct Waits {
    store: Rows,
    shown: Rows,
}

impl Waits {
    fn any(&self) -> bool {
        self.store.order != self.shown.order
            || self.title(&self.store)
            || (0..HEADS.len()).any(|i| self.head(i, &self.store))
            || (self.store.rows.keys())
                .any(|id| FIELDS.iter().any(|f| self.value(id, *f, &self.store)))
    }

    /// No file showed the value that Holon gave this line, and it stands.
    fn value(&self, id: &EntityUri, field: Field, now: &Rows) -> bool {
        let of = |rows: &Rows| rows.rows.get(id).map(|row| row.get(field));
        let waits = of(&self.store);
        field != Field::Hidden && waits != of(&self.shown) && waits == of(now)
    }

    fn title(&self, now: &Rows) -> bool {
        self.store.title != self.shown.title && self.store.title == now.title
    }

    fn head(&self, i: usize, now: &Rows) -> bool {
        self.store.heads[i] != self.shown.heads[i] && self.store.heads[i] == now.heads[i]
    }

    fn file_shows(&mut self, text: &Rows) {
        self.shown.rows.extend(text.rows.clone());
        self.shown.order.clone_from(&text.order);
        self.shown.title.clone_from(&text.title);
        self.shown.heads.clone_from(&text.heads);
    }
}

/// Both sides since the last rest.
#[derive(Debug, Clone, Default)]
pub struct Sides {
    /// What Holon changed at earlier rests and no file has got.
    waits: Option<Waits>,
    pub holon: Touched,
    pub file: Touched,
    /// The lines that a program saved over a slot text that is no outline.
    over_no_outline: BTreeSet<EntityUri>,
    /// At this rest the page is deleted in Holon.
    pub page_deleted: bool,
    /// Why this window cannot be judged line by line.
    pub not_judged: Option<&'static str>,
    /// Texts with an id two times that deleted a line.
    pub twice_deletes: u64,
    /// Lines that the text in a slot lacked, and whose value the program read
    /// and took out.
    taken_out: BTreeSet<EntityUri>,
    /// Lines with a value that the store shows in part and that a text
    /// replaces, with the text.
    pub over_part: Vec<(EntityUri, String)>,
    /// Lines that a cut took off the page file, until a whole text of the page
    /// has them again.
    cut_off: BTreeSet<EntityUri>,
    /// Lines that a save of the whole page surely deleted and that nothing
    /// else touched since, with the parent that the buffer read.
    pub sure_gone: BTreeMap<EntityUri, Option<EntityUri>>,
    /// Lines that a save into a slot has.
    pub in_slot: BTreeSet<EntityUri>,
    /// The parent that the last save into a slot gave a line.
    slot_parents: BTreeMap<EntityUri, Option<EntityUri>>,
    /// Per program: the shown values and keywords that its saves into a slot
    /// set.
    slot_shown: BTreeMap<usize, BTreeMap<(EntityUri, Field), Option<String>>>,
    /// Such values of a slot whose program then saved the page with the
    /// value of the last sync on that line, with that value.
    synced_over_slot: BTreeMap<(EntityUri, Field), (Option<String>, Option<String>)>,
    /// The synced keyword of each line whose last page save has another one
    /// that its program only read.
    old_keywords: BTreeMap<EntityUri, Option<String>>,
    pub places: Places,
}

/// Holon takes nothing in from a text that is no outline or that is blank.
pub fn refused(text: &str) -> bool {
    read_outline(text).is_err() || text.trim().is_empty()
}

pub fn ids_of(text: &str) -> BTreeSet<String> {
    read_outline(text)
        .map(|o| o.lines.into_iter().filter_map(|l| l.id).collect())
        .unwrap_or_default()
}

/// The ids that the program read and that its text lacks. A text that Holon
/// refuses takes no line away.
pub fn taken_out(read: &str, text: &str) -> BTreeSet<String> {
    match refused(text) {
        true => BTreeSet::new(),
        false => &ids_of(read) - &ids_of(text),
    }
}

#[test]
pub fn only_a_text_that_holon_takes_in_takes_a_line_out() {
    let line = |id: &str| match is_org() {
        true => format!("* {id}\n:PROPERTIES:\n:ID: {id}\n:END:\n"),
        false => format!("- {id} <<{id}>>\n"),
    };
    let both = [line("l1"), line("l2")].concat();
    let garbled = |text: &str| {
        super::editors::edit_text(text, super::editors::TextOp::Garble, 0, 0, "w9").unwrap()
    };
    let cases: [(String, &[&str]); 7] = [
        (both.clone(), &[]),
        (line("l1"), &["l2"]),
        (garbled(&both), &[]),
        (garbled(&line("l1")), &[]),
        (garbled(""), &[]),
        ("".to_string(), &[]),
        ("\n".to_string(), &[]),
    ];
    for (text, want) in cases {
        let out = taken_out(&both, &text);
        assert!(out.iter().eq(want), "{text:?}: {out:?}");
    }
}

/// The lines of `read` that `new` shows with the same words and without an id.
fn lost_only_their_ids(read: &str, new: &str) -> BTreeSet<EntityUri> {
    let (Ok(read), Ok(new)) = (read_outline(read), read_outline(new)) else {
        return BTreeSet::new();
    };
    let bare = |lines: &[OutlineLine], text: &str| {
        lines
            .iter()
            .filter(|l| l.id.is_none() && l.text == text)
            .count()
    };
    let mut kept: BTreeSet<EntityUri> = BTreeSet::new();
    let mut used: BTreeMap<&str, usize> = BTreeMap::new();
    for line in &read.lines {
        let Some(id) = line.id.as_deref() else {
            continue;
        };
        let text = line.text.as_str();
        let used = used.entry(text).or_insert_with(|| bare(&read.lines, text));
        let gone = !new.lines.iter().any(|l| l.id.as_deref() == Some(id));
        if planted_faults::fault!(
            "holon-file-sync::judge-a-line-without-its-id-is-deleted",
            gone && bare(&new.lines, text) > *used,
            false
        ) {
            *used += 1;
            kept.insert(EntityUri::block(id));
        }
    }
    kept
}

#[test]
fn a_line_is_not_deleted_only_when_its_words_stand_without_an_id() {
    let of = |lines: &str| format!("#+ID: p1\n#+TITLE: page\n{lines}");
    let read = of("- w1 <<l1>>\n- w1 <<l2>>\n- w3\n");
    let one = |id: &str| BTreeSet::from([EntityUri::block(id)]);
    let cases = [
        ("- w1\n- w1 <<l2>>\n- w3\n", one("l1")),
        ("- w1\n- w3\n", one("l1")),
        ("- w2\n- w3\n", BTreeSet::new()),
        ("- w1 <<l1>>\n- w1 <<l2>>\n- w1\n", BTreeSet::new()),
        ("- w3\n", BTreeSet::new()),
    ];
    for (new, want) in cases {
        assert_eq!(lost_only_their_ids(&read, &of(new)), want, "{new}");
    }
}

/// The lines that the buffer read with their id, that its whole text of the
/// page lacks, and that the last sync has.
pub fn sure_deletions(
    read: &str,
    new: &str,
    base: Option<&str>,
    page: &PageId,
) -> BTreeMap<EntityUri, Option<EntityUri>> {
    let rows = |text: &str| Rows::of_text(text, page);
    let lost_only_its_id = lost_only_their_ids(read, new);
    let (Some(read), Some(new), Some(base)) = (rows(read), rows(new), base.and_then(rows)) else {
        return BTreeMap::new();
    };
    // A text without any line is a question to the person.
    if new.rows.is_empty() {
        return BTreeMap::new();
    }
    let sure = (read.rows.into_iter())
        .filter(|(id, _)| !new.has(id) && base.has(id))
        .filter(|(id, _)| !lost_only_its_id.contains(id));
    sure.map(|(id, row)| (id, row.parent)).collect()
}

/// A late save of the slot of a deleted page.
pub const SHOWN_IN_COPY_OF_DELETED: &str =
    "a value of a program for a page that Holon deleted is in a kept copy with its notice";

/// Nobody can say what such a save changed, so the whole text is kept.
pub const SHOWN_IN_COPY_OF_SLOT: &str =
    "a value saved over a slot text without lines is in a kept copy with its notice";

/// The value of the page save is no news, and the slot
/// value stands.
pub const SHOWN_SYNCED_OVER_SLOT: &str = "a program takes back a value of its slot and saves the page with the value of the last sync, and the slot value stands";
/// The same with the keyword of an org headline.
pub const KEYWORD_SYNCED_OVER_SLOT: &str = "org: a program takes back a keyword of its slot and saves the page with the keyword of the last sync, and the keyword of the slot stands";
/// What a run judged, no excuse.
pub const HEAD_ALONE: [&str; 3] = [
    "one side alone changes the property p of the page",
    "org: one side alone changes the second key of the drawer of the page",
    "org: one side alone changes the top text of the page",
];
/// BOTHTOPTEXTS1987.
pub const BOTH_TOP_TEXTS: &str =
    "org: both sides change the top text of the page, and both texts stand";
pub const TWO_KEYS: &str = "org: each side changes another key of the drawer, and both stand";
/// The title waits in a slot whose look hangs, with its notice.
pub const TITLE_BEHIND_A_HANG: &str = "the title of a program is in a slot whose look hangs";

pub const SLOT_PLACE_GAVE_WAY: &str =
    "a line has one place in a slot and another one in the page, and a notice says which gave way";
/// Both sides changed the line since the last text that a file had.
pub const WAITED_FOR_A_FILE: &str =
    "a program saves a page without a file, and a change of Holon that no file showed stands";

impl Sides {
    pub fn at_rest(places: Places) -> Self {
        Self {
            places,
            ..Self::default()
        }
    }

    /// The page rests as `store` without a file; the last sync is `shown`.
    pub fn without_file(mut self, store: Rows, shown: Rows) -> Self {
        self.waits = Some(Waits { store, shown });
        self
    }

    pub fn holon_waits(&self) -> bool {
        self.waits.as_ref().is_some_and(Waits::any)
    }

    /// Program `by` saved `new` into a slot whose old text was `old`.
    pub fn slot_saved(&mut self, by: usize, old: &str, new: &str, page: &PageId) {
        self.saved_later(new, page);
        let (Some(old), Some(new)) = (Rows::of_text(old, page), Rows::of_text(new, page)) else {
            return;
        };
        let below = |rows: &Rows, id| rows.rows.get(id).map(|row| row.parent.clone());
        for (id, row) in &new.rows {
            if below(&old, id).as_ref() != Some(&row.parent) {
                self.slot_parents.insert(id.clone(), row.parent.clone());
            }
        }
        let shown = self.slot_shown.entry(by).or_default();
        for (id, row) in &new.rows {
            for field in [Field::Shown, Field::Keyword] {
                let old = old.rows.get(id);
                let new = row.get(field);
                // The outline has no keyword, so none is no change.
                if old.is_none_or(|o| o.get(field) != new)
                    && (old.is_some() || new.is_some() || field == Field::Shown)
                {
                    shown.insert((id.clone(), field), new);
                }
            }
        }
    }

    /// A program that read `read` saved `new` over the page.
    pub fn old_window(&mut self, read: &str, new: &str, synced: Option<&str>, page: &PageId) {
        let rows = |text| Rows::of_old_text(text, page);
        let (Some(read), Some(new), Some(synced)) = (rows(read), rows(new), synced.and_then(rows))
        else {
            return;
        };
        for id in new.rows.keys() {
            let [now, seen, last] = [&new, &read, &synced]
                .map(|text| text.rows.get(id).map(|row| row.get(Field::Keyword)));
            let untouched = planted_faults::fault!(
                "holon-file-sync::judge-a-later-save-forgets-the-keyword-under-an-old-window",
                now == seen && now == last,
                false
            );
            if untouched {
                continue;
            }
            self.old_keywords.remove(id);
            if now == seen
                && now != last
                && let Some(last) = last
            {
                self.old_keywords.insert(id.clone(), last);
            }
        }
    }

    /// Program `by` saved `new` over the page; `synced`: the text of the last
    /// sync.
    pub fn page_saved(&mut self, by: usize, new: &str, synced: Option<&str>, page: &PageId) {
        self.saved_later(new, page);
        let Some(shown) = self.slot_shown.remove(&by) else {
            return;
        };
        let (Some(new), Some(synced)) = (
            Rows::of_text(new, page),
            synced.and_then(|s| Rows::of_text(s, page)),
        ) else {
            return;
        };
        for ((id, field), value) in shown {
            let (Some(n), Some(s)) = (new.rows.get(&id), synced.rows.get(&id)) else {
                continue;
            };
            if n.get(field) == s.get(field) {
                self.synced_over_slot
                    .insert((id, field), (value, s.get(field)));
            }
        }
    }

    /// A later save that shows another value than the last sync on a line of
    /// [`Self::synced_over_slot`] is a newer wish; a text without lines may be
    /// one on every line.
    fn saved_later(&mut self, new: &str, page: &PageId) {
        let Some(new) = Rows::of_text(new, page) else {
            self.synced_over_slot.clear();
            return;
        };
        self.synced_over_slot.retain(|(id, field), (_, synced)| {
            new.rows.get(id).is_none_or(|r| r.get(*field) == *synced)
        });
    }

    /// The file got `new` in place of `replaced`, from a buffer that read
    /// `read`.
    pub fn saved(&mut self, replaced: &str, read: &str, new: &str, page: &PageId, slot: bool) {
        // Holon refuses a page without a text, so such a save deletes no line.
        let blank = !slot && new.trim().is_empty();
        // A page without a file shows nothing, so also no title.
        if let (false, false, Some(waits)) = (slot, replaced.is_empty(), &mut self.waits)
            && let Some(text) = Rows::of_text(replaced, page)
        {
            waits.file_shows(&text);
        }
        if !blank {
            match slot {
                true => self.places.slot_did(replaced, new, page),
                false => self.places.file_did(replaced, new, page),
            }
        }
        let gone_before = blank.then(|| self.file.gone.clone());
        for line in read_outline(new).map(|o| o.lines).unwrap_or_default() {
            if let Some(id) = line.id.map(|id| EntityUri::block(&id)) {
                self.sure_gone.remove(&id);
                if slot && Rows::of_text(replaced, page).is_none() {
                    self.over_no_outline.insert(id.clone());
                }
                if slot {
                    self.in_slot.insert(id);
                }
            }
        }
        let Some(new) = Rows::of_text(new, page) else {
            self.not_judged = Some("a text that is no outline, or an id two times");
            // With an id two times it still tells which lines are gone.
            if let Some(outline) = read_outline(new).ok().filter(|_| !slot) {
                let ids: BTreeSet<_> = outline
                    .lines
                    .iter()
                    .filter_map(|l| l.id.as_deref())
                    .collect();
                for old in [read, replaced]
                    .into_iter()
                    .filter_map(|old| Rows::of_text(old, page))
                {
                    let gone = old.order.into_iter().filter(|id| !ids.contains(id.id()));
                    let before = self.file.gone.len();
                    self.file.gone.extend(gone);
                    self.twice_deletes += u64::from(self.file.gone.len() > before);
                }
            }
            return;
        };
        if !slot {
            self.cut_off.retain(|id| !new.rows.contains_key(id));
        }
        for old in [read, replaced].into_iter().skip(usize::from(slot)) {
            // A text that no person can have read as lines holds no old value.
            let old = Rows::of_old_text(old, page).unwrap_or_default();
            let values = self.file.values.clone();
            self.file.change(&old, &new, page, slot);
            if let Some(read) = Rows::of_old_text(read, page) {
                let changed = (self.file.when.iter()).filter(|(_, when)| **when == CHANGES.get());
                for (key, _) in changed {
                    let seen = read.rows.get(&key.0).and_then(|r| r.get(key.1));
                    self.file.over.insert(key.clone(), seen);
                }
            }
            if slot && !no_lines(replaced) {
                let read = Rows::of_old_text(read, page).unwrap_or_default();
                let lacks = new
                    .rows
                    .iter()
                    .filter(|(id, _)| !old.rows.contains_key(*id));
                let taken_out = lacks.filter(|(id, row)| {
                    row.shown.is_none() && read.rows.get(*id).is_some_and(|r| r.shown.is_some())
                });
                self.taken_out.extend(taken_out.map(|(id, _)| id.clone()));
                // An old text that nobody changed moves no line.
                if read == new {
                    for id in new.rows.keys().filter(|id| old.rows.contains_key(*id)) {
                        let key = (id.clone(), Field::Parent);
                        if !values.contains_key(&key) {
                            self.file.values.remove(&key);
                        }
                    }
                }
                for key in unchanged_since_read(&old, &read, &new) {
                    match values.get(&key) {
                        Some(value) => self.file.values.insert(key, value.clone()),
                        None => self.file.values.remove(&key),
                    };
                }
            }
        }
        if let Some(gone) = gone_before {
            self.file.gone = gone;
        }
    }

    /// A program typed this shown value into a line that its text shows without
    /// an id.
    pub fn typed_shown(&mut self, id: EntityUri, shown: Option<String>) {
        let value = self.file.values.entry((id, Field::Shown));
        value
            .and_modify(|v| *v = v.is_some().then(|| shown.clone()))
            .or_insert(Some(shown));
    }

    /// Known limit: the old text of the slot lacks the line, so the core cannot
    /// see that its value was taken out. The value stays in the page. The
    /// number of values that nobody judges for this reason.
    pub fn leave_out_taken(&mut self, now: &Rows) -> usize {
        let before = self.file.values.len();
        for id in &self.taken_out {
            let stays = now.rows.get(id).is_some_and(|row| row.shown.is_some());
            let field = (id.clone(), Field::Shown);
            if stays && self.file.values.get(&field) == Some(&Some(None)) {
                self.file.values.remove(&field);
            }
        }
        before - self.file.values.len()
    }

    /// A save since the last rest replaced this value, which the store shows in
    /// part, and `text` shows the line and still has another value.
    pub fn over_part_again(&self, text: &Rows, id: &EntityUri, stored: &Value) -> bool {
        let another = |row: &Row| row.shown != shown_part(stored);
        shown_in_part(stored)
            && text.rows.get(id).is_some_and(another)
            && self.over_part.iter().any(|(over, _)| over == id)
    }

    /// A save wrote `whole` into the page file, and the disk kept only `cut`.
    pub fn page_cut(&mut self, whole: &str, cut: &str, page: &PageId) {
        self.sure_gone.clear();
        let kept = Rows::of_text(cut, page).unwrap_or_default();
        let whole = Rows::of_text(whole, page).unwrap_or_default();
        let off = whole
            .order
            .into_iter()
            .filter(|id| !kept.rows.contains_key(id));
        self.cut_off.extend(off);
    }

    /// The hidden values that go with the lines that the file deleted or that
    /// a cut took off (a value that the file cannot show does
    /// not keep its line).
    pub fn hidden_gone(&self, before: &BTreeMap<EntityUri, Value>, now: &Rows) -> Vec<String> {
        let gone = self
            .file
            .gone
            .union(&self.cut_off)
            .filter(|id| !now.rows.contains_key(*id));
        gone.flat_map(|id| {
            let set = self.holon.values.get(&(id.clone(), Field::Hidden));
            let old = before
                .get(id)
                .and_then(Value::as_string)
                .map(str::to_string);
            [set.cloned().flatten().flatten(), old]
        })
        .flatten()
        .collect()
    }

    /// The file changed the shown value of this line.
    pub fn file_set_shown(&self, id: &EntityUri) -> bool {
        self.file.values.contains_key(&(id.clone(), Field::Shown))
    }

    /// A program put the line below another one in a slot, a save of the page
    /// moved it too, and the place of the slot does not stand.
    pub fn slot_place_gave_way(&self, id: &EntityUri, now: &Rows, page: &PageId) -> bool {
        let stands = now.rows.get(id).map(|row| &row.parent);
        planted_faults::fault!(
            "holon-file-sync::judge-a-place-of-a-slot-gives-way-to-one-of-the-page-with-a-notice",
            stands.is_some_and(|parent| self.slot_parents.get(id).is_some_and(|p| p != parent))
                && self.places.file_moved(id, now, page),
            false
        )
    }

    pub fn both_moved(&self, id: &EntityUri, now: &Rows, page: &PageId) -> bool {
        let key = (id.clone(), Field::Parent);
        self.holon.values.contains_key(&key) && self.file.values.contains_key(&key)
            || self.places.both_moved(id, now, page)
    }

    /// Each side changed the drawer of the page, which the store has as one
    /// value.
    fn two_keys(&self) -> bool {
        let drawer = |side: &Touched| side.heads[..2].iter().any(Option::is_some);
        is_org() && drawer(&self.holon) && drawer(&self.file)
    }

    /// Both sides touched one line.
    pub fn shared(&self) -> bool {
        !self.holon.lines.is_disjoint(&self.file.lines)
            || (self.holon.title.is_some() && self.file.title.is_some())
            || (0..3).any(|i| self.holon.heads[i].is_some() && self.file.heads[i].is_some())
            || self.two_keys()
    }

    /// The person closed the notice that these lines stay.
    pub fn told_and_closed(&mut self, lines: &BTreeSet<EntityUri>) {
        let waits = |id: &EntityUri| {
            planted_faults::fault!(
                "holon-file-sync::judge-a-closed-notice-did-not-tell-the-deletion",
                !lines.contains(id),
                true
            )
        };
        self.sure_gone.retain(|id, _| waits(id));
    }

    /// A line that a save of the page surely deleted and that Holon did not
    /// touch, nor its parent or a line below it, stands at rest in the store
    /// and in the page only with a notice about it. The number of such lines.
    pub fn check_sure_gone(
        &self,
        now: &Rows,
        file: &Rows,
        notices: &[Notice],
    ) -> Result<u64, String> {
        let mut judged = 0;
        for (id, parent) in &self.sure_gone {
            let holon = &self.holon.lines;
            let below = holon.iter().any(|l| now.up_from(l).any(|up| up == id));
            if holon.contains(id) || parent.as_ref().is_some_and(|p| holon.contains(p)) || below {
                continue;
            }
            judged += 1;
            let told = notices.iter().any(|n| {
                n.about == About::Line(id.clone())
                    || super::notices::lines_stay(n).is_some_and(|lines| lines.contains(id))
            });
            if now.has(id) && file.has(id) && !told {
                return Err(format!(
                    "a program deleted {id}, nothing else changed it, it stands at rest, and no notice says so: {notices:?}"
                ));
            }
        }
        Ok(judged)
    }

    /// Both sides set another keyword: the last one stands, or the one that
    /// lost is in a kept copy with its notice.
    fn check_keywords_of_both(
        &self,
        now: &Rows,
        copies: &[Rows],
        counted: &mut Vec<&'static str>,
    ) -> Result<(), String> {
        for (key, holon) in &self.holon.values {
            let (id, field) = key;
            let (Some(holon), Some(Some(file)), Some(row)) =
                (holon, self.file.values.get(key), now.rows.get(id))
            else {
                continue;
            };
            let gone = self.holon.gone.contains(id) || self.file.gone.contains(id);
            if *field != Field::Keyword || holon == file || gone {
                continue;
            }
            counted.push(KEYWORD_OF_BOTH);
            let stands = row.get(*field);
            let holon_last = self.holon.when[key] > self.file.when[key];
            let ((last, last_side), (first, first_side)) = match holon_last {
                true => ((holon, &self.holon), (file, &self.file)),
                false => ((file, &self.file), (holon, &self.holon)),
            };
            let kept = |value: &Option<String>| {
                let has = |c: &Rows| c.rows.get(id).is_some_and(|r| r.get(*field) == *value);
                copies.iter().any(has)
            };
            // Who sets the value back to the one before has no news.
            let no_news = |side: &Touched, value| side.from.get(key) == Some(value);
            let saw_first = last_side.over.get(key) == Some(first);
            let good = (stands == *last
                && (saw_first || no_news(first_side, first) || kept(first)))
                || (stands == *first && !saw_first && (no_news(last_side, last) || kept(last)));
            let old_window = !holon_last && self.old_keywords.get(id) == Some(first);
            if !good && old_window && stands == *last {
                counted.push(OLD_KEYWORD);
                continue;
            }
            if !good {
                return Err(format!(
                    "both sides set the keyword of {id}, first {first:?}, then {last:?} (its author saw the first one: {saw_first}); at rest it is {stands:?}, and no kept copy with its notice has the other one"
                ));
            }
        }
        Ok(())
    }

    /// What one side alone changed stands in the store at rest, or in one of
    /// the kept `copies` with its notice as a quality result. A title of the
    /// file may wait in one of the `hung` slot texts. The number of values that
    /// were judged; `excused` gets each limit that explains a value.
    pub fn check(
        &self,
        now: &Rows,
        copies: &[Rows],
        hung: &[Rows],
        quality: &mut Vec<Found>,
        excused: &mut Vec<&'static str>,
    ) -> Result<u64, String> {
        let mut judged = 0;
        let waits = self.waits.as_ref();
        self.check_keywords_of_both(now, copies, excused)?;
        for (id, row) in &now.rows {
            let key = (id.clone(), Field::Text);
            if is_org()
                && (self.holon.values.contains_key(&key) || self.file.values.contains_key(&key))
            {
                for mark in marked(&row.text) {
                    if !self.holon.marked.contains(&mark) && !self.file.marked.contains(&mark) {
                        return Err(format!(
                            "{id}: nobody made {mark:?} bold or a link: {:?}",
                            row.text
                        ));
                    }
                }
            }
        }
        for (who, own, other) in [
            ("Holon", &self.holon, &self.file),
            ("the file", &self.file, &self.holon),
        ] {
            for ((id, field), value) in &own.values {
                let conflict = other.values.contains_key(&(id.clone(), *field))
                    || other.gone.contains(id)
                    || own.gone.contains(id)
                    || (*field == Field::Parent && self.shared());
                let Some(value) = value.as_ref().filter(|_| !conflict) else {
                    continue;
                };
                if *field == Field::Parent && value.is_none() {
                    continue;
                }
                // The file cannot show it, so it says nothing about it.
                if *field == Field::Hidden && who == "the file" {
                    continue;
                }
                let Some(row) = now.rows.get(id) else {
                    let old_text = |texts: &BTreeSet<String>| match field {
                        Field::Text => value.as_ref().is_some_and(|text| texts.contains(text)),
                        Field::Parent => true,
                        _ => value.is_none(),
                    };
                    if who == "the file" && self.places.gone_before(id).is_some_and(old_text) {
                        excused.push(super::places::GONE_WITHOUT_FILE);
                        continue;
                    }
                    let copied = |c: &Rows| c.rows.get(id).is_some_and(|r| r.get(*field) == *value);
                    if self.page_deleted && who == "the file" && copies.iter().any(copied) {
                        excused.push(SHOWN_IN_COPY_OF_DELETED);
                        continue;
                    }
                    let kept = self.over_no_outline.contains(id) && copies.iter().any(copied);
                    if who == "the file"
                        && planted_faults::fault!(
                            "holon-file-sync::judge-a-save-over-a-bad-slot-text-stands-in-its-copy",
                            kept,
                            false
                        )
                    {
                        excused.push(SHOWN_IN_COPY_OF_SLOT);
                        continue;
                    }
                    return Err(format!(
                        "{field:?} of {id} was changed by {who} alone to {value:?}, nobody deleted the line, and it is gone"
                    ));
                };
                if row.get(*field) != *value {
                    if who == "the file" && waits.is_some_and(|w| w.value(id, *field, now)) {
                        excused.push(WAITED_FOR_A_FILE);
                        continue;
                    }
                    let red = format!(
                        "{field:?} of {id} was changed by {who} alone to {value:?}, at rest it is {:?}",
                        row.get(*field)
                    );
                    let copied = |c: &Rows| c.rows.get(id).is_some_and(|r| r.get(*field) == *value);
                    if who == "the file"
                        && self
                            .synced_over_slot
                            .get(&(id.clone(), *field))
                            .is_some_and(|(slot, _)| *slot == row.get(*field))
                    {
                        excused.push(match field {
                            Field::Keyword => KEYWORD_SYNCED_OVER_SLOT,
                            _ => SHOWN_SYNCED_OVER_SLOT,
                        });
                        continue;
                    }
                    if !copies.iter().any(copied) {
                        return Err(red);
                    }
                    quality.push((Quality::ValueInCopy, red));
                    continue;
                }
                judged += 1;
                if *field == Field::Keyword {
                    excused.push(KEYWORD_ALONE);
                    let text = other.values.get(&(id.clone(), Field::Text));
                    if matches!(text, Some(Some(text)) if *text == row.get(Field::Text)) {
                        excused.push(KEYWORD_AND_TEXT);
                    }
                }
            }
            for (i, name) in HEADS.iter().enumerate() {
                let (Some(Some(value)), None) = (&own.heads[i], &other.heads[i]) else {
                    continue;
                };
                if now.heads[i] == *value {
                    judged += 1;
                    excused.push(HEAD_ALONE[i]);
                    if i < 2 && self.two_keys() {
                        excused.push(TWO_KEYS);
                    }
                    continue;
                }
                if who == "the file" && waits.is_some_and(|w| w.head(i, now)) {
                    excused.push(WAITED_FOR_A_FILE);
                    continue;
                }
                let red = format!(
                    "{name} was changed by {who} alone to {value:?}, at rest it is {:?}",
                    now.heads[i]
                );
                if !copies.iter().any(|c| c.heads[i] == *value) {
                    return Err(red);
                }
                quality.push((Quality::ValueInCopy, red));
            }
            if who == "the file"
                && let (Some(Some(a)), Some(Some(b))) = (&own.heads[2], &other.heads[2])
                && both_top_texts(now.heads[2].as_deref(), a.as_deref(), b.as_deref())?
            {
                judged += 1;
                excused.push(BOTH_TOP_TEXTS);
            }
            if let (Some(Some(title)), None) = (&own.title, &other.title) {
                if now.title.as_ref() != Some(title) {
                    if who == "the file" && waits.is_some_and(|w| w.title(now)) {
                        excused.push(WAITED_FOR_A_FILE);
                        continue;
                    }
                    let red = format!(
                        "the title was changed by {who} alone to {title:?}, at rest it is {:?}",
                        now.title
                    );
                    if who == "the file" && hung.iter().any(|h| h.title.as_ref() == Some(title)) {
                        excused.push(TITLE_BEHIND_A_HANG);
                        continue;
                    }
                    if !copies.iter().any(|c| c.title.as_ref() == Some(title)) {
                        return Err(red);
                    }
                    quality.push((Quality::ValueInCopy, red));
                    continue;
                }
                judged += 1;
            }
        }
        Ok(judged)
    }
}

/// The shown values that a program typed into a line without an id that Holon
/// brought back: the page did not show the line since, so only the store knows
/// it. The line is meant only when one line of the store that the page lacks
/// has this text, and no other line of the page or without an id has it.
/// `back`: the lines that Holon brought back and the page did not show since.
pub fn typed_into_brought_back(
    saved: &str,
    read: &str,
    page: &str,
    store: &Rows,
    back: &BTreeSet<EntityUri>,
) -> Vec<(EntityUri, Option<String>)> {
    let lines = |text: &str| read_outline(text).map(|o| o.lines);
    let (Ok(saved), Ok(read), Ok(page)) = (lines(saved), lines(read), lines(page)) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in saved.iter().filter(|l| l.id.is_none()) {
        let same = |l: &&OutlineLine| l.id.is_none() && l.text == line.text;
        if saved.iter().filter(same).count() != 1
            // The core looks at the place of a line only after its text.
            || page.iter().any(|l| l.text == line.text)
            || read.iter().filter(same).any(|l| l.shown == line.shown)
        {
            continue;
        }
        let shows = |lines: &[OutlineLine], id: &EntityUri| {
            lines.iter().any(|l| l.id.as_deref() == Some(id.id()))
        };
        let mut unshown = store
            .in_order()
            .iter()
            .filter(|id| store.text_of(id) == line.text && !shows(&page, id));
        if let (Some(id), None) = (unshown.next(), unshown.next())
            && back.contains(id)
            && !shows(&saved, id)
        {
            out.push((id.clone(), line.shown.clone()));
        }
    }
    out
}

/// A line that a program changed since its last read of the file is another one
/// in the store now than in that read.
pub fn changed_since_read(read: &str, text: &str, store: &Rows, page: &PageId) -> bool {
    let rows = |text| read_outline(text).map(|outline| Rows::of_outline(outline, page));
    let (Ok(read), Ok(text)) = (rows(read), rows(text)) else {
        return false;
    };
    let mut store = store.clone();
    // No text shows it.
    store.rows.values_mut().for_each(|row| row.hidden = None);
    let mut sides = Sides::default();
    sides.file.change(&read, &text, page, false);
    sides.holon.change(&read, &store, page, false);
    sides.shared()
}

/// A notice about a place needs a slot and a page that disagree, and an end
/// where the place of the slot does not stand. One table for all inputs.
#[test]
fn a_place_of_a_slot_gives_way_only_to_another_place_of_the_page() {
    let page = super::case::page_id();
    let text = |lines: &str| format!("#+ID: p1\n#+TITLE: page\n{lines}");
    let rows = |t: &str| Rows::of_text(t, &page).unwrap();
    let row = text("- w1 <<l1>>\n- w2 <<l2>>\n");
    let below = text("- w1 <<l1>>\n  - w2 <<l2>>\n");
    let first = text("- w2 <<l2>>\n- w1 <<l1>>\n");
    for (slot, saved, rest, gave_way) in [
        (&below, &first, &first, true),
        (&below, &first, &below, false),
        (&below, &row, &row, false),
        (&row, &first, &first, false),
    ] {
        let mut sides = Sides::at_rest(Places::at_rest(&rows(&row)));
        sides.slot_saved(1, &row, slot, &page);
        sides.saved(&row, &row, saved, &page, false);
        let l2 = EntityUri::block("l2");
        let found = sides.slot_place_gave_way(&l2, &rows(rest), &page);
        assert_eq!(found, gave_way, "{slot} {saved} {rest}");
    }
}

/// Holon's value stands against an old window only while no file showed it;
/// an end with neither value is red. One line of a table for each input.
#[test]
fn only_a_change_that_no_file_showed_stands_against_an_old_window() {
    let page = super::case::page_id();
    let text = |title: &str, word: &str| format!("#+ID: p1\n#+TITLE: {title}\n- {word} <<l1>>\n");
    let rows = |t: &str| Rows::of_text(t, &page).unwrap();
    let (old, new, third) = (text("page", "w1"), text("page", "w5"), text("page", "w9"));
    let (title_new, title_third) = (text("page w5", "w1"), text("page w9", "w1"));
    for (store, synced, replaced, rest, ok, excuse) in [
        (&new, &old, "", &new, true, true),
        (&new, &old, "", &old, true, false),
        (&new, &old, "", &third, false, false),
        (&new, &new, "", &new, false, false),
        (&new, &old, new.as_str(), &new, false, false),
        (&title_new, &old, "", &title_new, true, true),
        (&title_new, &old, "", &title_third, false, false),
        (&title_new, &title_new, "", &title_new, false, false),
    ] {
        let places = Places::at_rest(&rows(store));
        let mut sides = Sides::at_rest(places).without_file(rows(store), rows(synced));
        assert_eq!(sides.holon_waits(), store != synced, "{store} {synced}");
        sides.saved(replaced, &old, &old, &page, false);
        let mut excused = Vec::new();
        let found = sides.check(&rows(rest), &[], &[], &mut Vec::new(), &mut excused);
        let case = format!("{store} {synced} {replaced:?} {rest}: {found:?}");
        assert_eq!(found.is_ok(), ok, "{case}");
        assert_eq!(excused.contains(&WAITED_FOR_A_FILE), excuse, "{case}");
    }
}

/// Holon clears the property p of the page (`own`) or deletes the page, and at
/// rest the old value is back. Only the own act is a red. The whole input
/// space, so no random cases.
#[test]
fn only_an_own_act_on_a_property_of_the_page_is_judged() {
    let page = super::case::page_id();
    let rows = |t: &str| Rows::of_text(t, &page).unwrap();
    let old = rows("#+ID: p1\n#+TITLE: page\n#+P: w4\n- w1 <<l1>>\n");
    let cleared = rows("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n");
    assert_ne!(old.heads, cleared.heads);
    for (own, deletes) in [(true, false), (false, true), (true, true)] {
        let mut sides = Sides::at_rest(Places::at_rest(&old));
        let mut now = &old;
        if own {
            sides.holon.change(now, &cleared, &page, false);
            now = &cleared;
        }
        if deletes {
            sides.holon.change(now, &Rows::default(), &page, false);
        }
        let own_act = matches!(sides.holon.heads[0], Some(Some(_)));
        assert_eq!(own_act, own, "own {own}, deletes {deletes}");
    }
}

/// An old window saves without the keyword of the last sync; a later save
/// leaves the keyword alone (`None`) or a person sets it there. Only the first
/// one keeps the memory of the old window.
#[test]
fn only_a_save_that_sets_the_keyword_ends_the_memory_of_an_old_window() {
    let page = super::case::page_id();
    let text =
        |word: &str| format!("#+ID: p1\n#+TITLE: page\n* {word}\n:PROPERTIES:\n:ID: l1\n:END:\n");
    let id = EntityUri::block("l1");
    let (none, closed, doing) = (text("w1"), text("CLOSED w1"), text("DOING w1"));
    super::format::use_org(true);
    for (read, new, stays) in [(&none, &none, true), (&none, &doing, false)] {
        let mut sides = Sides::default();
        sides.old_window(&none, &none, Some(&closed), &page);
        assert!(sides.old_keywords.contains_key(&id));
        sides.old_window(read, new, Some(&none), &page);
        assert_eq!(sides.old_keywords.contains_key(&id), stays, "{new}");
    }
    super::format::use_org(false);
}

/// A red of [`Sides::check`] for a wrong end of each kind; the same end with a
/// kept copy that has the value is a quality result.
#[test]
fn a_change_of_one_side_that_does_not_stand_is_red() {
    let page = super::case::page_id();
    let text = |a: &str, b: &str| format!("#+ID: p1\n#+TITLE: page\n- {a} <<l1>>\n- {b} <<l2>>\n");
    let rows = |t: &str| Rows::of_text(t, &page).unwrap();
    let base = text("w1", "w2");
    let mut sides = Sides::default();
    sides.saved(&base, &base, &text("w3", "w2"), &page, false);
    sides
        .holon
        .change(&rows(&base), &rows(&text("w1", "w4")), &page, false);
    assert!(!sides.shared());
    let check = |now: &str, copies: &[&str]| {
        let copies: Vec<Rows> = copies.iter().map(|c| rows(c)).collect();
        let mut quality = Vec::new();
        let judged = sides.check(&rows(now), &copies, &[], &mut quality, &mut Vec::new());
        judged.map(|n| (n, quality.len()))
    };
    assert_eq!(check(&text("w3", "w4"), &[]), Ok((2, 0)));
    for (now, copy) in [
        (text("w1", "w4"), text("w3", "w9")),
        (text("w3", "w2"), text("w9", "w4")),
    ] {
        assert!(check(&now, &[]).is_err());
        assert!(check(&now, &[&text("w9", "w9")]).is_err());
        assert_eq!(check(&now, &[&copy]), Ok((1, 1)));
    }
    let titled = "#+ID: p1\n#+TITLE: other\n- w1 <<l1>>\n- w2 <<l2>>\n";
    let mut title = Sides::default();
    title.saved(&base, &base, titled, &page, false);
    let mut quality = Vec::new();
    let mut excused = Vec::new();
    assert!(
        title
            .check(&rows(&base), &[], &[], &mut quality, &mut excused)
            .is_err()
    );
    assert!(
        title
            .check(
                &rows(&base),
                &[rows(&base)],
                &[],
                &mut quality,
                &mut excused
            )
            .is_err()
    );
    assert_eq!(
        title.check(
            &rows(&base),
            &[rows(titled)],
            &[],
            &mut quality,
            &mut excused
        ),
        Ok(0)
    );
    assert_eq!(quality.len(), 1);
    assert!(check("#+ID: p1\n#+TITLE: page\n- w3 <<l1>>\n", &[]).is_err());
    let under = "#+ID: p1\n#+TITLE: page\n- w3 <<l1>>\n  - w4 <<l2>>\n";
    let mut moved = Sides::default();
    moved.saved(&base, &base, under, &page, false);
    assert!(
        moved
            .check(&rows(&base), &[], &[], &mut Vec::new(), &mut Vec::new())
            .is_err()
    );
    moved.holon = sides.holon.clone();
    assert!(moved.shared());
}

/// A deletion is sure only from a buffer that read the line with its id one
/// time, a whole text of the page, and a known last sync with the line; it
/// stays sure until another text has the line, a cut, or a touch of Holon on
/// the line, its parent or a line below it. A sure deletion that stands at
/// rest needs a notice about the line.
#[test]
fn a_sure_deletion_that_stands_at_rest_needs_a_notice() {
    let page = super::case::page_id();
    let head = "#+ID: p1\n#+TITLE: page\n";
    let all = format!("{head}- w1 <<l1>>\n- w2 <<l2>>\n  - w3 <<l3>>\n");
    let without_l2 = format!("{head}- w1 <<l1>>\n");
    let twice = format!("{head}- w1 <<l1>>\n- w2 <<l1>>\n");
    let l2 = EntityUri::block("l2");
    let ids = |read: &str, new: &str, base: Option<&str>| -> Vec<String> {
        let sure = sure_deletions(read, new, base, &page);
        sure.keys().map(|id| id.id().to_string()).collect()
    };
    assert_eq!(ids(&all, &without_l2, Some(&all)), ["l2", "l3"]);
    assert!(ids(&without_l2, &without_l2, Some(&all)).is_empty());
    assert!(ids(&all, &twice, Some(&all)).is_empty());
    assert!(ids(&twice, &without_l2, Some(&all)).is_empty());
    assert!(ids(&all, &without_l2, None).is_empty());
    assert!(ids(&all, head, Some(&all)).is_empty());
    assert_eq!(
        ids(&all, &without_l2, Some(&format!("{head}- w2 <<l2>>\n"))),
        ["l2"]
    );

    let rows = |t: &str| Rows::of_text(t, &page).unwrap();
    let note = Notice {
        about: About::Line(l2.clone()),
        what: holon_file_sync::notice::What::Overruled(holon_file_sync::record::Overruled::Life),
        question: None,
    };
    let mut sure_gone = sure_deletions(&all, &without_l2, Some(&all), &page);
    sure_gone.remove(&EntityUri::block("l3"));
    let sides = Sides {
        sure_gone,
        ..Sides::default()
    };
    let back = rows(&all);
    assert!(sides.check_sure_gone(&back, &back, &[]).is_err());
    assert_eq!(sides.check_sure_gone(&back, &rows(&without_l2), &[]), Ok(1));
    assert_eq!(sides.check_sure_gone(&rows(&without_l2), &back, &[]), Ok(1));
    assert_eq!(sides.check_sure_gone(&back, &back, &[note]), Ok(1));
    for touched in ["l1", "l2", "l3"] {
        let mut holon = sides.clone();
        holon.holon.lines.insert(EntityUri::block(touched));
        let judged = holon.check_sure_gone(&back, &back, &[]);
        assert_eq!(judged.is_err(), touched == "l1", "{touched}");
    }
    let mut parent = sides.clone();
    parent
        .sure_gone
        .insert(l2.clone(), Some(EntityUri::block("l1")));
    parent.holon.lines.insert(EntityUri::block("l1"));
    assert_eq!(parent.check_sure_gone(&back, &back, &[]), Ok(0));
    let mut again = sides.clone();
    again.saved(&without_l2, &without_l2, &all, &page, true);
    assert_eq!(again.check_sure_gone(&back, &back, &[]), Ok(0));
    assert!(again.in_slot.contains(&l2));
    for closed in ["l1", "l2"] {
        let mut told = sides.clone();
        told.told_and_closed(&BTreeSet::from([EntityUri::block(closed)]));
        let judged = told.check_sure_gone(&back, &back, &[]);
        assert_eq!(judged.is_err(), closed == "l1", "{closed}");
    }
    let mut cut = sides.clone();
    cut.page_cut(&all, &without_l2, &page);
    assert_eq!(cut.check_sure_gone(&back, &back, &[]), Ok(0));
}

/// The core cannot compare the lines of this text: it is no outline, or an id
/// stands two times.
pub fn no_lines(text: &str) -> bool {
    Rows::of_text(text, &super::case::page_id()).is_none()
}

/// The values of the lines that the text in the slot, `old`, lacks and that a
/// program saves as it read them: nobody changed them.
fn unchanged_since_read(old: &Rows, read: &Rows, new: &Rows) -> Vec<(EntityUri, Field)> {
    let lacks = new
        .rows
        .iter()
        .filter(|(id, _)| !old.rows.contains_key(*id));
    lacks
        .flat_map(|(id, row)| {
            let read = read.rows.get(id);
            let same = move |f: &Field| read.is_some_and(|read| read.get(*f) == row.get(*f));
            FIELDS.into_iter().filter(same).map(|f| (id.clone(), f))
        })
        .collect()
}

/// The slot has the line under another one, and a late text puts it back.
#[test]
fn only_a_changed_text_moves_a_line_in_a_slot() {
    let page = super::case::page_id();
    let text = |under: &str, word: &str| {
        format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n{under}- {word} <<l2>>\n")
    };
    let key = (EntityUri::block("l2"), Field::Parent);
    let (below, beside) = (text("  ", "w2"), text("", "w2"));
    for (read, new, moves) in [
        (&beside, &beside, false),
        (&below, &beside, true),
        (&beside, &text("", "w4"), true),
    ] {
        let mut sides = Sides::default();
        sides.saved(&below, read, new, &page, true);
        assert_eq!(sides.file.values.contains_key(&key), moves, "{read} {new}");
        let mut again = Sides::default();
        again.saved(&beside, &beside, &below, &page, true);
        again.saved(&below, read, new, &page, true);
        assert!(again.file.values.contains_key(&key));
    }
}

/// The text in the slot and the read text each lack the line, or have it
/// without a value or with one of two; the saved text has it.
#[test]
fn a_slot_changes_a_value_of_a_new_line_only_when_the_program_did() {
    let page = super::case::page_id();
    let key = (EntityUri::block("l2"), Field::Shown);
    let value = |form| [None, Some("w4"), Some("w5")][form - 1];
    let text = |form: usize| {
        let line = match form {
            0 => String::new(),
            _ => value(form).map_or("- w2 <<l2>>\n".into(), |v| {
                format!("- w2 :p=!{v}: <<l2>>\n")
            }),
        };
        format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n{line}")
    };
    for form in 0..48 {
        let (old, read, new) = (form / 12, form / 3 % 4, form % 3 + 1);
        for slot in [true, false] {
            let mut sides = Sides::default();
            sides.saved(&text(old), &text(read), &text(new), &page, slot);
            let changed = match (slot, old) {
                (true, 0) => read != new,
                (true, _) => old != new,
                (false, _) => old != new || read != new,
            };
            let forms = format!("slot {slot}, old {old}, read {read}, new {new}");
            assert_eq!(sides.file.values.contains_key(&key), changed, "{forms}");
            // A value stands at rest: only the one that the program read and
            // took out of a new line is not judged.
            let unseen = slot && old == 0 && read > 1 && new == 1;
            let now = Rows::of_text(&text(2), &page).unwrap();
            assert_eq!(sides.leave_out_taken(&now), usize::from(unseen), "{forms}");
        }
    }
}

/// One text that changes a value of a line is judged, from the page and from a
/// slot. Two slots that change one value are not: nobody can tell which one
/// stands. The words of a line that a slot had are never judged here.
#[test]
fn a_change_of_one_slot_is_judged_and_of_two_slots_or_of_the_words_is_not() {
    let page = super::case::page_id();
    for bits in 0..16 {
        let [slot, two, stands, words] = [1, 2, 4, 8].map(|b| bits & b != 0);
        let rows = |word: &str| {
            let line = match words {
                true => format!("- {word} :p=!w9: <<l1>>"),
                false => format!("- w9 :p=!{word}: <<l1>>"),
            };
            let text = format!("#+ID: p1\n#+TITLE: page\n{line}\n- w2 <<l2>>\n");
            Rows::of_text(&text, &page).unwrap()
        };
        let mut sides = Sides::default();
        sides.file.change(&rows("w1"), &rows("w3"), &page, slot);
        if two {
            sides.file.change(&rows("w1"), &rows("w4"), &page, slot);
        }
        let last = if two { "w4" } else { "w3" };
        let field = if words { Field::Text } else { Field::Shown };
        let key = (EntityUri::block("l1"), field);
        let judged = !(slot && (two || words));
        // Without a judgement it still counts as a change of the file.
        assert_eq!(sides.file.values[&key].is_some(), judged, "{bits}");
        let found = sides.check(
            &rows(if stands { last } else { "w1" }),
            &[],
            &[],
            &mut Vec::new(),
            &mut Vec::new(),
        );
        assert_eq!(found.is_ok(), stands || !judged, "{bits}: {found:?}");
    }
}

/// Holon brought the line `id` back with the `value` of the last sync, and only
/// the file changed it. The number of the last of the `saves` that took it off
/// the page, and if its program had read it. A save: the page before it, what
/// its program had read, and what it wrote.
pub fn value_taken_by(
    id: &EntityUri,
    value: &str,
    saves: &[(u64, [Rows; 3])],
    base: &Rows,
    page: &Rows,
) -> Option<(u64, bool)> {
    let has = |rows: &Rows| rows.rows.get(id).map(|r| r.shown.as_deref() == Some(value));
    if (has(base), has(page)) != (Some(true), Some(false)) {
        return None;
    }
    let takes =
        |[before, _, wrote]: &[Rows; 3]| (has(before), has(wrote)) == (Some(true), Some(false));
    let (by, last) = saves.iter().rfind(|(_, texts)| takes(texts))?;
    // The second half of a save has only the read text of its first half.
    let same = |texts: &&[Rows; 3]| texts[0] == last[0] && texts[2] == last[2];
    let mut same = saves.iter().map(|(_, texts)| texts).filter(same);
    Some((*by, same.any(|[_, read, _]| has(read) == Some(true))))
}

/// Each of the five texts lacks the line, or has it without a value, with this
/// one or with another one: these 1024 forms are the whole input space of one
/// save.
#[test]
fn a_value_goes_from_a_brought_back_line_only_when_a_program_took_it_away() {
    let id = EntityUri::block("l2");
    let rows = |form: usize| {
        let mut rows = Rows::default();
        if form > 0 {
            let row = Row {
                text: "w2".into(),
                shown: [None, Some("w4".to_string()), Some("w5".to_string())][form - 1].clone(),
                hidden: None,
                parent: None,
            };
            rows.rows.insert(id.clone(), row);
        }
        rows
    };
    for form in 0..1024 {
        let forms = [256, 64, 16, 4, 1].map(|unit| form / unit % 4);
        let [before, read, wrote, base, page] = forms.map(rows);
        let wanted = matches!(forms, [2, _, 1 | 3, 2, 1 | 3]).then_some((7, forms[1] == 2));
        let by = value_taken_by(&id, "w4", &[(7, [before, read, wrote])], &base, &page);
        assert_eq!(by, wanted, "before, read, wrote, base, page: {forms:?}");
    }
    // 1: without a value, 2: with this one, 3: with another one.
    let by = |saves: &[(u64, [usize; 3])]| {
        let saves: Vec<_> = saves.iter().map(|(by, s)| (*by, s.map(rows))).collect();
        value_taken_by(&id, "w4", &saves, &rows(2), &rows(1))
    };
    let (knew, never_read) = ([2, 2, 1], [2, 1, 1]);
    assert_eq!(by(&[]), None);
    assert_eq!(by(&[(1, knew), (2, [1, 1, 1])]), Some((1, true)));
    assert_eq!(
        by(&[(1, knew), (2, never_read)]),
        Some((2, true)),
        "two halves"
    );
    assert_eq!(
        by(&[(1, [2, 2, 3]), (2, [3, 3, 2]), (3, never_read)]),
        Some((3, false))
    );
}

#[test]
fn a_hidden_value_goes_only_with_a_line_that_the_file_took_away() {
    let page = super::case::page_id();
    let text = |lines: &str| format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n{lines}");
    let (with, without) = (text("- w2 <<l2>>\n"), text(""));
    let now = Rows::of_text(&with, &page).unwrap();
    let before = BTreeMap::from([(EntityUri::block("l2"), Value::String("w9".into()))]);
    let mut sides = Sides::default();
    // The file still has the line.
    assert!(sides.hidden_gone(&before, &now).is_empty());
    sides.saved(&with, &with, &without, &page, false);
    // It is gone in the file, and lives in the store.
    assert!(sides.hidden_gone(&before, &now).is_empty());
    let now = Rows::of_text(&without, &page).unwrap();
    assert_eq!(sides.hidden_gone(&before, &now), ["w9"]);
}

/// Holon keeps the lines under a blank page and asks. A line that goes all the
/// same is a loss, until a text with lines takes it out.
#[test]
pub fn a_blank_page_takes_no_line_and_no_hidden_value_away() {
    let page = super::case::page_id();
    let text = |lines: &str| format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n{lines}");
    let (with, without) = (text("- w2 <<l2>>\n"), text(""));
    let start = Rows::of_text(&with, &page).unwrap();
    let lost = Rows::of_text(&without, &page).unwrap();
    let before = BTreeMap::from([(EntityUri::block("l2"), Value::String("w9".into()))]);
    for blank in ["", "\n", " \n\n"] {
        for read in [&with, blank] {
            let mut sides = Sides::at_rest(Places::at_rest(&start));
            sides.saved(&with, read, blank, &page, false);
            assert!(sides.hidden_gone(&before, &lost).is_empty(), "{blank:?}");
            assert!(sides.places.check(&start, &page).is_ok(), "{blank:?}");
            assert!(sides.places.check(&lost, &page).is_err(), "{blank:?}");
            // Over the blank text the core compares with the last sync.
            sides.saved(&with, &with, &without, &page, false);
            assert_eq!(sides.hidden_gone(&before, &lost), ["w9"], "{blank:?}");
            assert!(sides.places.check(&lost, &page).is_ok(), "{blank:?}");
        }
    }
}

/// Holon deleted a line while the page had no file, and an old window saves it.
/// Example: unchanged and edited are the whole input space.
#[test]
fn a_line_that_holon_deleted_without_a_file_stays_away_only_with_its_old_text() {
    let page = super::case::page_id();
    let text = |lines: &str| format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n{lines}");
    let rows = |text: &str| Rows::of_text(text, &page).unwrap();
    let (all, left) = (rows(&text("- w2 <<l2>>\n")), rows(&text("")));
    let mut before = Places::at_rest(&all);
    before.holon_did(&all, &left);
    for (saved, good) in [("- w2 <<l2>>\n", true), ("- w2 w9 <<l2>>\n", false)] {
        let mut sides = Sides::at_rest(Places::at_rest(&left).without_file(&before, &left, &page));
        sides.file.change(&left, &rows(&text(saved)), &page, false);
        let mut excused = Vec::new();
        let judged = sides.check(&left, &[], &[], &mut Vec::new(), &mut excused);
        assert_eq!(judged.is_ok(), good, "{saved}: {judged:?}");
        if good {
            assert!(excused.contains(&super::places::GONE_WITHOUT_FILE));
        }
    }
}

/// In a random case nearly always one line fits, so the texts where the store
/// does not say which line is meant are called directly.
#[test]
fn a_value_goes_to_a_brought_back_line_only_when_no_other_line_can_be_meant() {
    let text = |lines: &str| format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n{lines}");
    let l3 = EntityUri::block("l3");
    let typed = "- w3 :p=w7:\n";
    for (what, saved, page, store, back, found) in [
        ("one line fits", typed, "", "- w3 <<l3>>\n", true, true),
        (
            "another line is at its place",
            typed,
            "- w5 <<u5>>\n",
            "- w5 <<u5>>\n- w3 <<l3>>\n",
            true,
            true,
        ),
        (
            "Holon did not bring it back",
            typed,
            "",
            "- w3 <<l3>>\n",
            false,
            false,
        ),
        (
            "two lines of the store",
            typed,
            "",
            "- w3 <<l3>>\n- w3 <<l4>>\n",
            true,
            false,
        ),
        (
            "the page has the line",
            typed,
            "- w3 <<l3>>\n",
            "- w3 <<l3>>\n",
            true,
            false,
        ),
        (
            "the page has another one",
            typed,
            "- w3 <<l4>>\n",
            "- w3 <<l3>>\n- w3 <<l4>>\n",
            true,
            false,
        ),
        (
            "two lines of the text",
            "- w3 :p=w7:\n- w3\n",
            "",
            "- w3 <<l3>>\n",
            true,
            false,
        ),
        (
            "nobody typed the value",
            "- w3\n",
            "",
            "- w3 <<l3>>\n",
            true,
            false,
        ),
    ] {
        let store = Rows::of_text(&text(store), &super::case::page_id()).unwrap();
        let back = BTreeSet::from_iter(back.then(|| l3.clone()));
        let want = Vec::from_iter(found.then(|| (l3.clone(), Some("w7".to_string()))));
        let got =
            typed_into_brought_back(&text(saved), &text("- w3\n"), &text(page), &store, &back);
        assert_eq!(got, want, "{what}");
    }
}

/// Each line that a cut takes off the page file and no whole save brings back
/// excuses its hidden value, and no other line does.
#[test]
fn a_hidden_value_goes_with_a_line_that_a_cut_took_away() {
    let page = super::case::page_id();
    let lines = ["- w1 <<l1>>\n", "  - w2 <<l2>>\n", "- w3 <<L3>>\n"];
    let text = |n: usize| format!("#+ID: p1\n#+TITLE: page\n{}", lines[..n].concat());
    let whole = text(3);
    let core_deleted_all = Rows::of_text(&text(0), &page).unwrap();
    for kept in 0..=3 {
        for on in 0..3 {
            for back in [false, true] {
                let id = EntityUri::block(["l1", "l2", "L3"][on]);
                let before = BTreeMap::from([(id, Value::String("w9".into()))]);
                let mut sides = Sides::default();
                sides.saved(&whole, &whole, &whole, &page, false);
                sides.page_cut(&whole, &text(kept), &page);
                if back {
                    sides.saved(&text(kept), &text(kept), &whole, &page, false);
                }
                let excused = !sides.hidden_gone(&before, &core_deleted_all).is_empty();
                assert_eq!(
                    excused,
                    on >= kept && !back,
                    "kept {kept}, on {on}, back {back}"
                );
            }
        }
    }
}

/// A title of the file that the page lacks at rest is excused only by a hung
/// slot text with this title, and never for a title of Holon.
#[test]
fn a_title_waits_only_in_a_hung_slot_that_has_it() {
    let page = super::case::page_id();
    let text = |title: &str| format!("#+ID: p1\n#+TITLE: {title}\n- w1 <<l1>>\n");
    let rows = |t: &str| Rows::of_text(t, &page).unwrap();
    let base = text("page");
    for bits in 0..8 {
        let [holon, hung, same] = [1, 2, 4].map(|b| bits & b != 0);
        let mut sides = Sides::default();
        match holon {
            true => sides
                .holon
                .change(&rows(&base), &rows(&text("page w9")), &page, false),
            false => sides.saved(&base, &base, &text("page w9"), &page, true),
        }
        let slot = rows(&text(if same { "page w9" } else { "page w8" }));
        let hung: Vec<Rows> = hung.then_some(slot).into_iter().collect();
        let mut excused = Vec::new();
        let found = sides.check(&rows(&base), &[], &hung, &mut Vec::new(), &mut excused);
        let ok = !holon && !hung.is_empty() && same;
        assert_eq!(found.is_ok(), ok, "{bits}: {found:?}");
        assert_eq!(excused == [TITLE_BEHIND_A_HANG], ok, "{bits}");
    }
}

/// A slot value of a program stands over its later
/// save of the page only when that save shows the value of the last sync on
/// the line, and the value at rest is the one of the slot. Another line of the
/// page save may differ from the last sync.
#[test]
fn a_slot_value_stands_over_a_page_save_only_with_the_synced_text() {
    let page = super::case::page_id();
    let text = |task: &str| format!("#+ID: p1\n#+TITLE: page\n- w1{task} <<l1>>\n- w2 <<l2>>\n");
    let rows = |t: &str| Rows::of_text(t, &page).unwrap();
    let (base, tasked) = (text(""), text(" :p=!w4:"));
    for bits in 0..16 {
        let [synced, same, slot_first, other_value] = [1, 2, 4, 8].map(|b| bits & b != 0);
        let mut sides = Sides::default();
        sides.file.change(&rows(&base), &rows(&tasked), &page, true);
        sides
            .file
            .change(&rows(&tasked), &rows(&base), &page, false);
        let by = if same { 2 } else { 1 };
        let last_sync = if synced {
            base.clone()
        } else {
            text(" :p=!w5:")
        };
        if slot_first {
            sides.slot_saved(2, &base, &tasked, &page);
        }
        // The page save moves l2 under l1, which the last sync lacks.
        let saved = base.replace("- w2", "  - w2");
        sides.page_saved(by, &saved, Some(&last_sync), &page);
        if !slot_first {
            sides.slot_saved(2, &base, &tasked, &page);
        }
        let now = if other_value {
            text(" :p=!w5:")
        } else {
            tasked.clone()
        };
        let mut excused = Vec::new();
        let found = sides.check(&rows(&now), &[], &[], &mut Vec::new(), &mut excused);
        let ok = synced && same && slot_first && !other_value;
        let excused_after = |later: &str, by: usize, slot: bool| {
            let mut sides = sides.clone();
            match slot {
                true => sides.slot_saved(by, &base, later, &page),
                false => sides.page_saved(by, later, Some(&last_sync), &page),
            }
            let found = sides.check(&rows(&now), &[], &[], &mut Vec::new(), &mut Vec::new());
            found.is_ok()
        };
        // The slot save of program 2 that no page save of program 2 followed.
        let slot_open = !(same && slot_first);
        // A later save with another value is the last wish; one with the value
        // of the last sync is no news, and as a page save of program 2 after
        // its open slot save it is the order of the known limit itself.
        for by in [0, 2] {
            for slot in [false, true] {
                assert!(!excused_after(&text(" :p=!w6:"), by, slot), "{bits} {by}");
                assert!(!excused_after("no page", by, slot), "{bits} {by}");
                let starts = by == 2 && !slot && slot_open && !other_value;
                let want = ok || starts;
                assert_eq!(
                    excused_after(&last_sync, by, slot),
                    want,
                    "{bits} {by} {slot}"
                );
            }
        }
        assert_eq!(found.is_ok(), ok, "{bits}: {found:?}");
        assert_eq!(excused == [SHOWN_SYNCED_OVER_SLOT], ok, "{bits}");
        let stands = sides.check(&rows(&base), &[], &[], &mut Vec::new(), &mut Vec::new());
        assert!(stands.is_ok(), "{bits}: {stands:?}");
    }
}

/// The old text of a slot has one id two times, and the first line keeps it.
/// A late save of the value of the first line changes nothing; the value of
/// the second line or another value is a change of the file.
#[test]
fn a_late_save_over_an_id_two_times_is_read_from_the_first_line() {
    let page = super::case::page_id();
    let text = |values: &[&str]| {
        let lines: String = values
            .iter()
            .map(|v| format!("- w1 :p=!{v}: <<l1>>\n"))
            .collect();
        format!("#+ID: p1\n#+TITLE: page\n{lines}- w2 <<l2>>\n")
    };
    let (slot, read) = (text(&["v1", "v4"]), text(&["v1"]));
    let now = Rows::of_text(&text(&["v5"]), &page).unwrap();
    for (late, red) in [("v1", false), ("v4", true), ("v9", true)] {
        let mut sides = Sides::default();
        sides.saved(&slot, &read, &text(&[late]), &page, true);
        let judged = sides.check(&now, &[], &[], &mut Vec::new(), &mut Vec::new());
        assert_eq!(judged.is_err(), red, "late {late}: {judged:?}");
    }
}

/// The kept copy is the end of a late save only for a page that Holon deleted,
/// and only with the value of the program.
#[test]
fn a_value_for_a_deleted_page_stands_only_in_a_kept_copy() {
    let page = super::case::page_id();
    let text = |word: &str| format!("#+ID: p1\n#+TITLE: page\n- {word} <<l1>>\n- w2 <<l2>>\n");
    let rows = |t: &str| Rows::of_text(t, &page).unwrap();
    let base = text("w1");
    let none = rows("#+ID: p1\n#+TITLE: page\n- w2 <<l2>>\n");
    for form in 0..8 {
        let [deleted, by_file, same] = [1, 2, 4].map(|bit| form & bit != 0);
        let mut sides = Sides {
            page_deleted: deleted,
            ..Sides::default()
        };
        match by_file {
            true => sides.saved(&base, &base, &text("w3"), &page, false),
            false => (sides.holon).change(&rows(&base), &rows(&text("w3")), &page, false),
        }
        let check = |copies: &[Rows]| {
            let mut excused = Vec::new();
            let judged = sides.check(&none, copies, &[], &mut Vec::new(), &mut excused);
            judged.map(|_| excused)
        };
        let copy = rows(&text(if same { "w3" } else { "w9" }));
        let end = check(&[copy]);
        match deleted && by_file && same {
            true => assert_eq!(end, Ok(vec![SHOWN_IN_COPY_OF_DELETED])),
            false => assert!(end.is_err(), "{form}: {end:?}"),
        }
        assert!(check(&[]).is_err(), "{form}");
    }
}
