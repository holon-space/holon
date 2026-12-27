//! O9: of two saves of one line in different files the one in the page stands
//! at rest, or the later one of two slots. The text of the other one is in a
//! kept copy. A line that the page deletes and a slot edits stands with the
//! text of the slot.
//!
//! When Holon changed the line after the program of the last save had opened
//! the page, each word typed in a program stands in the line or is in a kept
//! copy, but for a word that both sides had when the old window saved over it.
//! Whether the edit in Holon stands is not judged here.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_api::Block;
use holon_api::EntityUri;
use holon_file_sync::notice::About;
use holon_file_sync::notice::Notice;
use holon_file_sync::notice::What;
use holon_file_sync::types::FileKey;

use super::case::page_id;
use super::disk::SimDisk;
use super::editors::Buffer;
use super::editors::buffer;
use super::editors::page_lines;
use super::format::OutlineLine;
use super::format::read_outline;
use super::format::root;
use super::oracle::Ledger;
use super::oracle::Saver;
use super::oracle::Side;
use super::oracle::Why;
use super::oracle::words_in;
use super::quality::Found;
use super::quality::Quality;
use super::quality::in_copies;
use super::sides::Rows;
use super::store::SimStore;

/// The file that a program wrote into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Into {
    Page,
    Slot { inode: u64 },
}

#[derive(Debug, Clone)]
struct Save {
    into: Into,
    program: usize,
    /// The words of the line that this program read and changed.
    read: BTreeSet<String>,
    /// The words that it typed into the line. `None`: it took the line away.
    typed: Option<BTreeSet<String>>,
    /// The words of the line when this program opened the page.
    opened: BTreeSet<String>,
    /// The words of the line in the saved text.
    holds: BTreeSet<String>,
    /// Holon changed the line after that.
    over_holon: bool,
    /// The words of the line in the page that this save, or a save of the page
    /// before it, went over and that its program never read.
    over: BTreeSet<String>,
    /// The part of `over` that Holon had too before this save.
    over_in_both: BTreeSet<String>,
    /// The part of `over` that this line had in the last sync and in the store.
    over_in_step: BTreeSet<String>,
    /// The words of Holon in the page that this save, or a save of the page
    /// before it, took out and that its program had read.
    took: BTreeSet<String>,
    at: u64,
}

impl Save {
    /// The slot that got the same words before.
    fn slot_before<'s>(&self, older: &'s [Save]) -> Option<&'s Save> {
        let same = |s: &&Save| s.into != Into::Page && s.typed == self.typed && s.at < self.at;
        older.iter().find(same)
    }

    /// The word stood in the page, and this program saved over it and never
    /// read it (#2082). A slot only has such words from a second half.
    fn wrote_over(&self, word: &String) -> bool {
        self.over.contains(word)
    }

    /// A save of `program` after `at` without `word`: the program took the
    /// word back.
    fn took_back(&self, program: usize, at: u64, word: &String) -> bool {
        self.program == program && self.at > at && !self.holds.contains(word)
    }
}

/// A line that a program shows without its id.
#[derive(Debug, Clone)]
struct Bare {
    into: Into,
    program: usize,
    opened: BTreeSet<String>,
    typed: BTreeSet<String>,
    at: u64,
    /// The lines that Holon changed after the program opened the page.
    holon_since: BTreeSet<EntityUri>,
}

/// The words that this save of an old window takes out of the page unread, with
/// their lines: the page and the last sync have the word in a line with an id,
/// and so does the store. The window lacks this id and never showed the word,
/// so it was opened before a write of Holon gave the line its id. The core sees
/// one changed line, as after an edit by a person (OLDWINDOWNOID1987).
fn old_window_over(buf: &Buffer, here: &str, in_step: &InStep) -> BTreeSet<(EntityUri, String)> {
    let lines = |text: &str| read_outline(text).map(|o| o.lines).unwrap_or_default();
    let window = [&buf.opened, &buf.read, &buf.text].map(|text| lines(text));
    let has_id = |id: &String| window.iter().flatten().any(|l| l.id.as_ref() == Some(id));
    let shown = [&buf.opened, &buf.read, &buf.text].map(|text| words_in(text));
    let mut out = BTreeSet::new();
    for line in lines(here) {
        let Some(id) = line.id.filter(|id| !has_id(id)) else {
            continue;
        };
        let id = EntityUri::block(&id);
        let taken_in = in_step.get(&id).cloned().unwrap_or_default();
        let gone = (words_in(&line.text).into_iter())
            .filter(|w| taken_in.contains(w) && shown.iter().all(|s| !s.contains(w)));
        out.extend(gone.map(|w| (id.clone(), w)));
    }
    out
}

impl Bare {
    /// This save as one of the line `id`.
    fn of_line(&self, id: &EntityUri) -> Save {
        Save {
            into: self.into,
            program: self.program,
            read: self.opened.clone(),
            typed: Some(self.typed.clone()),
            opened: self.opened.clone(),
            holds: self.typed.clone(),
            over_holon: self.holon_since.contains(id),
            over: BTreeSet::new(),
            over_in_both: BTreeSet::new(),
            over_in_step: BTreeSet::new(),
            took: BTreeSet::new(),
            at: self.at,
        }
    }
}

/// How often a limit explains the word that stands.
#[derive(Debug, Default)]
pub struct Used {
    /// A typed word of another program stands, not the word that this
    /// one took back.
    pub undone: u64,
    /// The page showed the word of a slot, and a later save of the page has
    /// its line without the word (#2082).
    pub under_the_page: u64,
    /// The later slot text went into a copy beside a refused text.
    pub refused: u64,
    /// The page showed the line without its id, so its word stands in a
    /// new line.
    pub new_line: u64,
    /// The same, and a person typed over the word there in Holon.
    pub typed_over: u64,
    /// Another program saved its word again without a change after the
    /// last typed word, and the typed one stands.
    pub typed_last: u64,
    /// The same, and the word that was saved again stands.
    pub written_last: u64,
    /// A word that was saved again went from the page before, and no copy
    /// has it.
    pub over_in_step: u64,
    /// The later word is in a kept copy with its notice, not in the store.
    pub quality: Vec<Found>,
}

/// A line without its id is the line at its place in the page.
/// `texts`: a program at its open, at its last save and now.
pub fn ids_by_place(texts: &mut [Vec<OutlineLine>; 3], page: &mut [OutlineLine]) {
    if texts.iter().any(|t| t.len() != page.len()) {
        return;
    }
    for (place, there) in page.iter_mut().enumerate() {
        let known = |t: &Vec<OutlineLine>| t.iter().any(|l| l.id == there.id);
        if !texts.iter().any(known) {
            texts
                .iter_mut()
                .filter(|t| t[place].id.is_none())
                .for_each(|t| t[place].id = there.id.clone());
        }
        if there.id.is_none() && texts.iter().all(|t| t[place].id == texts[0][place].id) {
            there.id = texts[0][place].id.clone();
        }
    }
}

/// The parent of a line, and the nearest line with an id before it.
fn place_of(
    lines: &[OutlineLine],
    at: usize,
) -> (Option<(Option<String>, String)>, Option<String>) {
    let mut before = lines[..at].iter().rev();
    let parent = before.clone().find(|l| l.depth < lines[at].depth);
    (
        parent.map(|l| (l.id.clone(), l.text.clone())),
        before.find_map(|l| l.id.clone()),
    )
}

/// A line without an id whose words are new since the open of its program.
struct NewLine {
    words: BTreeSet<String>,
    /// The nearest line above it, at a lower depth, that has an id.
    below: Option<EntityUri>,
    new_above: usize,
}

fn new_lines(text: &str, opened: &str) -> Vec<NewLine> {
    let opened = words_in(opened);
    let lines = read_outline(text).map(|o| o.lines).unwrap_or_default();
    let mut out: Vec<NewLine> = Vec::new();
    let mut parents: Vec<&OutlineLine> = Vec::new();
    for line in &lines {
        parents.retain(|p| p.depth < line.depth);
        let words = words_in(&line.text);
        if line.id.is_none() && !words.is_empty() && words.is_disjoint(&opened) {
            let below = parents.iter().rev().find_map(|p| p.id.as_deref());
            out.push(NewLine {
                words,
                below: below.map(EntityUri::block),
                new_above: out.len(),
            });
        }
        parents.push(line);
    }
    out
}

/// A program saved its typed words again without a change of the line.
#[derive(Debug, Clone)]
struct Again {
    typed: BTreeSet<String>,
    at: u64,
}

/// For each line and program the last save without a change of the line.
type Rewritten = BTreeMap<String, BTreeMap<usize, Again>>;

/// The saves of the programs since the last rest, for each line with an id.
#[derive(Debug, Clone, Default)]
pub struct LastSaves(
    BTreeMap<String, Vec<Save>>,
    Vec<Bare>,
    u64,
    Vec<Written>,
    Rewritten,
    BTreeMap<u64, BTreeSet<String>>,
);

/// For each line the words that the last sync and the store both have in it.
type InStep = BTreeMap<EntityUri, BTreeSet<String>>;

/// `synced`: each text that can be the last sync.
pub fn in_step(synced: &[String], store: &SimStore) -> InStep {
    let synced: Vec<Rows> = synced
        .iter()
        .filter_map(|text| Rows::of_text(text, &page_id()))
        .collect();
    if synced.is_empty() {
        return InStep::new();
    }
    let now = Rows::of_store(store, &page_id());
    let words = |id: &EntityUri| {
        let mut words = words_in(now.text_of(id));
        words.retain(|w| {
            let has = |rows: &Rows| rows.has(id) && words_in(rows.text_of(id)).contains(w);
            synced.iter().all(has)
        });
        words
    };
    now.ids().map(|id| (id.clone(), words(id))).collect()
}

/// What a program wrote, as the record got it.
#[derive(Debug, Clone)]
struct Written {
    at: u64,
    into: Into,
    buf: Buffer,
    here: String,
    unwritten: String,
    in_store: BTreeSet<String>,
    in_step: InStep,
}

impl LastSaves {
    /// `here`: the text of this file before the save. A program can save its
    /// last text again into a file that shows another one. `unwritten`: the
    /// text of a program that emptied the page and has not written yet, or the
    /// text that the core compares with the second half of a save in a slot.
    /// `in_store`: the words of the page in the store before the save.
    pub fn saved(
        &mut self,
        into: Into,
        buf: &Buffer,
        here: &str,
        unwritten: &str,
        in_store: &BTreeSet<String>,
    ) {
        self.saved_in_step(into, buf, here, unwritten, in_store, &InStep::new());
    }

    /// `in_step`: the same words for each line, when the last sync has them
    /// too.
    pub fn saved_in_step(
        &mut self,
        into: Into,
        buf: &Buffer,
        here: &str,
        unwritten: &str,
        in_store: &BTreeSet<String>,
        in_step: &InStep,
    ) {
        self.2 += 1;
        let one = Written {
            at: self.2,
            into,
            buf: buf.clone(),
            here: here.to_string(),
            unwritten: unwritten.to_string(),
            in_store: in_store.clone(),
            in_step: in_step.clone(),
        };
        self.add(&one);
        self.3.push(one);
    }

    fn add(&mut self, one: &Written) {
        let Written {
            at,
            into,
            buf,
            here,
            unwritten,
            in_store,
            in_step,
        } = one;
        let (at, into) = (*at, *into);
        self.saved_bare(at, into, buf);
        let in_order = |text: &str| read_outline(text).map(|o| o.lines).unwrap_or_default();
        let mut texts = [&buf.opened, &buf.read, &buf.text].map(|text| in_order(text));
        let mut page = in_order(here);
        if into == Into::Page {
            ids_by_place(&mut texts, &mut page);
        }
        let by_id = |lines: Vec<OutlineLine>| -> BTreeMap<String, String> {
            let line = |l: OutlineLine| Some((l.id?, l.text));
            lines.into_iter().filter_map(line).collect()
        };
        let [opened, read, new] = texts.map(by_id);
        let (here, unwritten) = (by_id(page), by_id(in_order(unwritten)));
        // A program pastes a line that it had cut from the page before.
        let was_cut = |id: &String| {
            let mut saves = self.0.get(id).into_iter().flatten();
            saves.any(|s| (s.into, s.program) == (Into::Page, buf.program) && s.typed.is_none())
        };
        let pasted = opened.iter().filter(|(id, _)| {
            into == Into::Page
                && !read.contains_key(*id)
                && new.contains_key(*id)
                && here.contains_key(*id)
                && was_cut(id)
        });
        let mut pasted: Vec<_> = pasted.map(|(id, old)| (id.clone(), old.clone())).collect();
        if !planted_faults::fault!(
            "holon-file-sync::judge-a-pasted-line-is-saved-again",
            true,
            false
        ) {
            pasted.clear();
        }
        for (id, old) in read.into_iter().chain(pasted) {
            let now = new.get(&id);
            let mut read = words_in(&old);
            if now == Some(&old) {
                let another = |text: &&String| **text != old;
                let other = here
                    .get(&id)
                    .filter(another)
                    .or_else(|| unwritten.get(&id).filter(another));
                let Some(there) = other.map(|text| words_in(text)) else {
                    let at_open = opened.get(&id).map(|text| words_in(text));
                    let at_open = at_open.unwrap_or_default();
                    let typed = (self.0.get(&id).into_iter().flatten())
                        .filter(|s| s.program == buf.program)
                        .flat_map(|s| s.typed.iter().flatten())
                        .filter(|w| read.contains(*w) && !at_open.contains(*w));
                    let typed: BTreeSet<String> = typed.cloned().collect();
                    let shown = into == Into::Page && here.contains_key(&id);
                    if !typed.is_empty() && !shown {
                        let again = Again { typed, at };
                        self.4.entry(id).or_default().insert(buf.program, again);
                    }
                    continue;
                };
                let first = opened
                    .get(&id)
                    .map(|text| words_in(text))
                    .unwrap_or_default();
                let of_a_program = |s: &Save| s.typed.iter().flatten().any(|w| there.contains(w));
                // Its old text counts only when it goes over the word of a
                // program.
                let of_a_bare_line =
                    |b: &Bare| b.into != Into::Page && !b.typed.is_disjoint(&there);
                let over_a_program = self.0.get(&id).into_iter().flatten().any(of_a_program)
                    || self.1.iter().any(of_a_bare_line);
                if first == read && !(into == Into::Page && over_a_program) {
                    continue;
                }
                read = first;
                if into == Into::Page {
                    read.extend(there);
                }
            }
            let typed = now.map(|text| words_in(text).difference(&read).cloned().collect());
            let opened = opened
                .get(&id)
                .map(|text| words_in(text))
                .unwrap_or_default();
            let holds = now.map(|text| words_in(text)).unwrap_or_default();
            let there: BTreeSet<String> = match into {
                Into::Page => here.get(&id).map(|text| words_in(text)).unwrap_or_default(),
                Into::Slot { .. } => unwritten
                    .get(&id)
                    .map(|text| words_in(text))
                    .unwrap_or_default(),
            };
            let known: BTreeSet<String> = words_in(&old).union(&opened).cloned().collect();
            let mut over: BTreeSet<String> = there.difference(&known).cloned().collect();
            let mut over_in_both: BTreeSet<String> = over.intersection(in_store).cloned().collect();
            let synced = in_step.get(&EntityUri::block(&id));
            let mut over_in_step = over.clone();
            over_in_step.retain(|w| synced.is_some_and(|words| words.contains(w)));
            let mut took: BTreeSet<String> = (there.intersection(in_store))
                .filter(|w| into == Into::Page && known.contains(*w) && !holds.contains(*w))
                .cloned()
                .collect();
            let over_holon = buf.holon_since.contains(&EntityUri::block(&id));
            let saves = self.0.entry(id).or_default();
            if let Some(before) = saves.iter().find(|s| s.into == into) {
                // Nobody typed these words again since that save went over
                // them.
                let later = saves.iter().filter(|s| s.at > before.at);
                let again: BTreeSet<_> = later.flat_map(|s| s.typed.iter().flatten()).collect();
                let gone =
                    |w: &&String| !known.contains(*w) && !holds.contains(*w) && !again.contains(w);
                over.extend(before.over.iter().filter(gone).cloned());
                over_in_both.extend(before.over_in_both.iter().filter(gone).cloned());
                over_in_step.extend(before.over_in_step.iter().filter(gone).cloned());
                // A person took these words out: no save of the page after it
                // has to keep them.
                over.extend(before.took.iter().filter(gone).cloned());
                over_in_both.extend(before.took.iter().filter(gone).cloned());
                let out = |w: &&String| !holds.contains(*w) && !again.contains(w);
                took.extend(before.took.iter().filter(out).cloned());
            }
            saves.retain(|s| s.into != into);
            saves.push(Save {
                into,
                program: buf.program,
                read,
                typed,
                opened,
                holds,
                over_holon,
                over,
                over_in_both,
                over_in_step,
                took,
                at,
            });
        }
    }

    /// The words that Holon typed over before the last save. Typed in that
    /// save, such a word is the later choice.
    pub fn typed_over_before(&mut self, words: BTreeSet<String>) {
        self.5.insert(self.2, words);
    }

    fn chosen_after_holon(&self, at: u64, word: &String) -> bool {
        self.5.get(&at).is_some_and(|words| words.contains(word))
    }

    /// The number of the last save.
    pub fn last(&self) -> u64 {
        self.2
    }

    /// This save never came into the page: the record of the others alone.
    pub fn forget(&mut self, save: u64) {
        let place = self.3.iter().position(|w| w.at == save).unwrap();
        let gone = self.3.remove(place);
        for later in &mut self.3[place..] {
            if later.unwritten == gone.buf.text {
                later.unwritten.clear();
            }
        }
        self.0.clear();
        self.1.clear();
        self.4.clear();
        for one in self.3.clone() {
            self.add(&one);
        }
    }

    /// The lines without an id that this save changed. They keep their place
    /// while the program neither adds nor removes a line.
    fn saved_bare(&mut self, at: u64, into: Into, buf: &Buffer) {
        let lines = |text: &str| read_outline(text).map(|o| o.lines).unwrap_or_default();
        let (opened, read, new) = (lines(&buf.opened), lines(&buf.read), lines(&buf.text));
        if opened.len() != new.len() || read.len() != new.len() {
            return;
        }
        let bare = |line: &OutlineLine| line.id.is_none();
        for ((first, old), now) in opened.iter().zip(&read).zip(&new) {
            if !(bare(first) && bare(old) && bare(now)) || old.text == now.text {
                continue;
            }
            let first = words_in(&first.text);
            let once = opened
                .iter()
                .filter(|l| !words_in(&l.text).is_disjoint(&first))
                .count()
                == 1;
            let typed: BTreeSet<String> = words_in(&now.text)
                .difference(&words_in(&old.text))
                .cloned()
                .collect();
            if !once || typed.is_empty() {
                continue;
            }
            self.1.retain(|b| b.into != into || b.opened != first);
            self.1.push(Bare {
                into,
                program: buf.program,
                opened: first,
                typed,
                at,
                holon_since: buf.holon_since.clone(),
            });
        }
    }

    /// The last save of a page that showed the word took it from line `id` as
    /// [`old_window_over`] says. It was a save of the window with the line
    /// `bare`, perhaps of a text that it had saved into a slot before. No
    /// program saved the word after that.
    fn went_under_old_window(&self, bare: &Bare, id: &EntityUri, word: &str) -> bool {
        let shows = |w: &&Written| w.into == Into::Page && words_in(&w.here).contains(word);
        let Some(last) = self.3.iter().rfind(shows) else {
            return false;
        };
        let lines = read_outline(&last.buf.opened).map(|o| o.lines);
        let has_line = |l: &OutlineLine| l.id.is_none() && words_in(&l.text) == bare.opened;
        let gone = (id.clone(), word.to_string());
        last.buf.program == bare.program
            && lines.unwrap_or_default().iter().any(has_line)
            && old_window_over(&last.buf, &last.here, &last.in_step).contains(&gone)
            && (self.3.iter())
                .filter(|w| w.at > last.at)
                .all(|w| !words_in(&w.buf.text).contains(word))
    }

    /// The words of a line without its id that a program saved into a slot
    /// before, and now saves into the page.
    pub fn bare_in_slot_too(&self, buf: &Buffer) -> BTreeSet<String> {
        let lines = read_outline(&buf.text).map(|o| o.lines).unwrap_or_default();
        let bare = |typed: &BTreeSet<String>| {
            lines
                .iter()
                .any(|l| l.id.is_none() && typed.is_subset(&words_in(&l.text)))
        };
        let slots = self
            .1
            .iter()
            .filter(|b| b.into == Into::Slot { inode: buf.inode } && bare(&b.typed));
        slots.flat_map(|b| b.typed.iter().cloned()).collect()
    }

    /// The words of the new lines that a program saved into its slot, and that
    /// it now saves into the page at another place.
    pub fn new_line_moved(&self, buf: &Buffer) -> BTreeSet<String> {
        let own = Into::Slot { inode: buf.inode };
        let Some(slot) = self.3.iter().rev().find(|w| w.into == own) else {
            return BTreeSet::new();
        };
        let opened = words_in(&buf.opened);
        let new_lines = |text: &str| -> Vec<(BTreeSet<String>, _)> {
            let lines = read_outline(text).map(|o| o.lines).unwrap_or_default();
            let new = |l: &OutlineLine| l.id.is_none() && words_in(&l.text).is_disjoint(&opened);
            (0..lines.len())
                .filter(|&at| new(&lines[at]))
                .map(|at| (words_in(&lines[at].text), place_of(&lines, at)))
                .collect()
        };
        let page = new_lines(&buf.text);
        let moved = |(words, place): &(BTreeSet<String>, _)| {
            page.iter().any(|(w, p)| words.is_subset(w) && p != place)
        };
        new_lines(&slot.buf.text)
            .into_iter()
            .filter(moved)
            .flat_map(|(words, _)| words)
            .collect()
    }

    /// The new lines of each save into the page, beside those that its program
    /// saved into its slot before. With the number of the page save.
    fn new_in_both(&self) -> impl Iterator<Item = (u64, Vec<NewLine>, Vec<NewLine>)> {
        self.3.iter().enumerate().filter_map(|(at, page)| {
            let own = Into::Slot {
                inode: page.buf.inode,
            };
            let slot = self.3[..at].iter().rev().find(|w| w.into == own)?;
            let new = |w: &Written| new_lines(&w.buf.text, &page.buf.opened);
            (page.into == Into::Page).then(|| (page.at, new(slot), new(page)))
        })
    }

    /// The words that a new line has in the slot of a program and in the page,
    /// where one of the two texts has more words.
    pub fn new_line_of_two_lengths(&self) -> BTreeSet<(u64, String)> {
        let mut out = BTreeSet::new();
        for (save, slot, page) in self.new_in_both() {
            for (s, p) in slot.iter().flat_map(|s| page.iter().map(move |p| (s, p))) {
                let (s, p) = (&s.words, &p.words);
                if s != p && (s.is_subset(p) || p.is_subset(s)) {
                    out.extend((s & p).into_iter().map(|word| (save, word)));
                }
            }
        }
        out
    }

    /// The words of the new lines that a program saved into its slot and into
    /// the page, there below another number of new lines, where the line above
    /// them with an id is not in the store.
    pub fn new_line_below_a_deleted(&self, now: &Rows) -> BTreeSet<(u64, String)> {
        let mut out = BTreeSet::new();
        for (save, slot, page) in self.new_in_both() {
            for (s, p) in slot.iter().flat_map(|s| page.iter().map(move |p| (s, p))) {
                let deleted = p.below.as_ref().is_some_and(|id| !now.has(id));
                if s.words == p.words && s.new_above != p.new_above && deleted {
                    out.extend(s.words.iter().map(|word| (save, word.clone())));
                }
            }
        }
        out
    }

    /// The words that a program saved into its slot with the id of their line,
    /// and now shows in the page on a line without one.
    pub fn id_only_in_slot(&self, buf: &Buffer) -> BTreeSet<String> {
        let lines = read_outline(&buf.text).map(|o| o.lines).unwrap_or_default();
        let bare = |typed: &BTreeSet<String>| {
            lines
                .iter()
                .any(|l| l.id.is_none() && typed.is_subset(&words_in(&l.text)))
        };
        let own = Into::Slot { inode: buf.inode };
        self.0
            .iter()
            .filter(|(id, _)| !lines.iter().any(|l| l.id.as_ref() == Some(*id)))
            .flat_map(|(_, saves)| saves.iter().filter(|s| s.into == own))
            .filter_map(|s| s.typed.as_ref())
            .filter(|typed| !typed.is_empty() && bare(typed))
            .flatten()
            .cloned()
            .collect()
    }

    /// The words of two programs that saved one line, where one of them shows
    /// it without its id: both read the same words when they opened the page.
    /// Each word stands or is in a kept copy. Also how many words went as in
    /// [`Save::wrote_over`], and how many lines have a save without a typed
    /// word before the one that counts. A text that its program took back
    /// ([`Self::undone`]) has no typed word. The second number: how
    /// many words went as in [`Self::went_under_old_window`]. The third one:
    /// how many of `typed_over` are missing. Holon took such a word in with a
    /// new line, so `other` does not have the line `id`.
    pub fn check_bare(
        &self,
        other: &BTreeSet<EntityUri>,
        typed_over: &BTreeSet<String>,
        store: &SimStore,
        disk: &SimDisk,
        notices: &[Notice],
    ) -> Result<(BTreeSet<String>, [u64; 3]), String> {
        let in_copies = in_copies(disk, notices);
        let on_page = page_words(store);
        let (mut words, mut over_new) = (BTreeSet::new(), 0);
        let (mut old_window, mut in_holon) = (0, 0);
        for bare in &self.1 {
            for (id, saves) in &self.0 {
                let same = |s: &&Save| s.into != bare.into && s.opened == bare.opened;
                let has_words = |s: &&Save| s.typed.as_ref().is_some_and(|t| !t.is_empty());
                let mut beside = saves.iter().filter(same).filter(has_words).peekable();
                if beside.peek().is_none() {
                    continue;
                }
                let id = EntityUri::block(id);
                let stands = store
                    .mem
                    .blocks
                    .get(&id)
                    .map(|b| words_in(&b.content))
                    .unwrap_or_default();
                let taken_back = |s: &&Save| {
                    let others: Vec<Save> =
                        saves.iter().filter(|o| o.at != s.at).cloned().collect();
                    s.holds == s.opened && self.undone(s, &others, &stands)
                };
                let with_id = beside.find(|s| !taken_back(s));
                // A word that its program saved this line without later is no
                // typed word: it took it back.
                let kept_by_its_program =
                    |w: &&String| !saves.iter().any(|s| s.took_back(bare.program, bare.at, w));
                let typed = with_id.and_then(|s| s.typed.as_ref());
                let typed: BTreeSet<String> = typed
                    .into_iter()
                    .flatten()
                    .chain(bare.typed.iter().filter(kept_by_its_program))
                    .cloned()
                    .collect();
                let missing = |w: &&String| {
                    !stands.contains(*w) && !on_page.contains(*w) && !in_copies.contains(*w)
                };
                let over = |w: &&String| {
                    saves.iter().filter(|s| s.wrote_over(w)).any(|s| {
                        let of_bare = bare.typed.contains(*w) && s.at > bare.at;
                        let of_id = with_id.is_some_and(|typed| {
                            typed.typed.iter().flatten().any(|t| t == *w) && s.at > typed.at
                        });
                        of_bare || (of_id && s.over_in_both.contains(*w))
                    })
                };
                over_new += typed.iter().filter(missing).filter(over).count() as u64;
                let under_window =
                    |w: &&String| !over(w) && self.went_under_old_window(bare, &id, w);
                old_window += typed.iter().filter(missing).filter(under_window).count() as u64;
                let chosen = |w: &&String| {
                    let typed_in = |s: &&Save| s.typed.iter().flatten().any(|t| t == *w);
                    bare.typed.contains(*w) && self.chosen_after_holon(bare.at, w)
                        || with_id
                            .filter(typed_in)
                            .is_some_and(|s| self.chosen_after_holon(s.at, w))
                };
                let by_holon = |w: &&String| typed_over.contains(*w) && !chosen(w);
                let alone = |w: &&String| by_holon(w) && !over(w) && !under_window(w);
                in_holon += typed.iter().filter(missing).filter(alone).count() as u64;
                let mut lost = typed.iter().filter(missing);
                let lost = lost.find(|w| !over(w) && !under_window(w) && !by_holon(w));
                if let Some(word) = lost.filter(|_| !other.contains(&id)) {
                    return Err(format!(
                        "O9: {word}, typed in {id} beside a text without this id, is in no kept copy: {notices:?}\n{bare:?}\n{saves:?}"
                    ));
                }
                words.extend(typed);
            }
        }
        Ok((words, [over_new, old_window, in_holon]))
    }

    /// The lines that a save of the page took away, without the words that a
    /// slot has for them: the slot words. A word that went as in
    /// [`Save::wrote_over`] does not count.
    pub fn deleted_and_edited(&self) -> BTreeMap<EntityUri, BTreeSet<String>> {
        let words = |saves: &Vec<Save>| {
            let page = saves
                .iter()
                .find(|s| s.into == Into::Page && s.typed.is_none())?;
            let slot = saves.iter().rev().find(|s| s.into != Into::Page)?;
            // Another program can show the line without its id in its slot.
            let later =
                |b: &&Bare| b.into != Into::Page && b.opened == slot.opened && b.at > slot.at;
            let bare = self.1.iter().filter(later).max_by_key(|b| b.at);
            let (at, mut typed) = match bare {
                Some(b) => (b.at, b.typed.clone()),
                None => (slot.at, slot.typed.clone()?),
            };
            typed.retain(|w| page.at < at || !page.wrote_over(w));
            (!typed.is_empty() && typed.is_disjoint(&page.read)).then_some(typed)
        };
        let of = |(id, saves): (&String, &Vec<Save>)| Some((EntityUri::block(id), words(saves)?));
        self.0.iter().filter_map(of).collect()
    }

    /// The lines that a page save took away before the page showed the word of
    /// a slot that stands in them now: a slot is a side of its own, also when
    /// the same program typed its word.
    pub fn deleted_before_shown(&self, now: &Rows) -> BTreeSet<EntityUri> {
        let lines = |text: &str| read_outline(text).map(|o| o.lines).unwrap_or_default();
        let mut out = BTreeSet::new();
        for gone in self.3.iter().filter(|w| w.into == Into::Page) {
            let left = lines(&gone.buf.text);
            let seen: BTreeSet<String> = words_in(&gone.here)
                .union(&words_in(&gone.buf.text))
                .cloned()
                .collect();
            for line in lines(&gone.here) {
                let first = words_in(&line.text);
                let Some(id) = line.id.filter(|id| {
                    !left.iter().any(|l| {
                        l.id.as_ref() == Some(id) || !words_in(&l.text).is_disjoint(&first)
                    })
                }) else {
                    continue;
                };
                let uri = EntityUri::block(&id);
                if !now.has(&uri) {
                    continue;
                }
                let stands = words_in(now.text_of(&uri));
                let with_id = (self.0.get(&id).into_iter().flatten())
                    .filter(|s| s.into != Into::Page)
                    .filter_map(|s| {
                        Some(s.typed.as_ref()?.difference(&s.opened).cloned().collect())
                    });
                let bare = (self.1.iter())
                    .filter(|b| b.into != Into::Page && b.opened == first)
                    .map(|b| b.typed.clone());
                if with_id.chain(bare).any(|typed: BTreeSet<String>| {
                    !typed.is_empty() && typed.is_subset(&stands) && typed.is_disjoint(&seen)
                }) {
                    out.insert(uri);
                }
            }
        }
        out
    }

    /// A save of the page has the line `id` with other words, and the page
    /// showed `word` there before it.
    fn page_went_over(&self, id: &EntityUri, word: &String) -> bool {
        let words = |text: &str| {
            let lines = read_outline(text).map(|o| o.lines).unwrap_or_default();
            let line = lines.into_iter().find(|l| l.id.as_deref() == Some(id.id()));
            line.map(|l| words_in(&l.text))
        };
        let over = |save: &Written| {
            words(&save.here).is_some_and(|there| there.contains(word))
                && words(&save.buf.text).is_some_and(|now| !now.contains(word))
        };
        planted_faults::fault!(
            "holon-file-sync::judge-a-slot-word-under-a-later-page-save-is-owed",
            (self.3.iter()).any(|save| save.into == Into::Page && over(save)),
            false
        )
    }

    /// `other`: the lines that Holon changed too. How many lines were judged,
    /// and in how many of them an older buffer met an edit in Holon. The words
    /// that only a hanging look at their slot explains. `typed_over`: as in
    /// [`Self::check_bare`].
    pub fn check(
        &self,
        other: &BTreeSet<EntityUri>,
        typed_over: &BTreeSet<String>,
        store: &SimStore,
        disk: &SimDisk,
        notices: &[Notice],
        kept_beside_bad: &BTreeSet<String>,
    ) -> Result<(u64, u64, u64, Used), String> {
        let in_copies = in_copies(disk, notices);
        let on_page = page_words(store);
        let behind = disk.words_behind_a_hang(notices);
        let (mut judged, mut over_holon, mut over_new) = (0, 0, 0);
        let mut used = Used::default();
        for (id, typed) in self.deleted_and_edited() {
            let text = store.mem.blocks.get(&id).filter(|_| store.mem.is_live(&id));
            if other.contains(&id) {
                continue;
            }
            let stands = text.map(|b| words_in(&b.content)).unwrap_or_default();
            if !typed.is_subset(&stands) {
                let saves = &self.0[id.id()];
                let slot = saves.iter().rfind(|s| s.into != Into::Page).unwrap();
                // As below, for a line that nobody deleted.
                let red = format!(
                    "O9: the page deleted {id} and a slot typed {typed:?}, at rest the line is {:?}",
                    text.map(|b| &b.content),
                );
                let mut lost = (typed.iter())
                    .filter(|w| !stands.contains(*w) && !in_copies.contains(*w))
                    .peekable();
                if lost.peek().is_some() && lost.all(|w| self.page_went_over(&id, w)) {
                    judged += 1;
                    used.under_the_page += 1;
                    continue;
                }
                if !typed
                    .iter()
                    .all(|w| stands.contains(w) || in_copies.contains(w))
                {
                    return Err(format!(
                        "{red}\nin copies {in_copies:?}\n{:?}",
                        self.0.get(id.id())
                    ));
                }
                judged += 1;
                if slot.over_holon {
                    over_holon += 1;
                } else {
                    used.quality.push((Quality::EarlierWord, red));
                }
                continue;
            }
            judged += 1;
        }
        for (id, saves) in &self.0 {
            let id = EntityUri::block(id);
            // A word of the page never gives way to a later slot.
            // A slot text without the id of the line is a save of it too.
            let mut older = self.with_bare_slots(&id, saves);
            let page = older.iter().position(|s| s.into == Into::Page);
            let last = older.remove(page.unwrap_or(older.len() - 1));
            let (Some(typed), Some(block)) = (&last.typed, store.mem.blocks.get(&id)) else {
                continue;
            };
            if older.is_empty() || other.contains(&id) {
                continue;
            }
            if last.over_holon {
                let stands = words_in(&block.content);
                let missing: BTreeSet<String> = saves
                    .iter()
                    .flat_map(|s| s.typed.iter().flatten().filter(|w| !s.opened.contains(*w)))
                    .filter(|w| !stands.contains(*w) && !in_copies.contains(*w))
                    .cloned()
                    .collect();
                // Both sides had these words when the old window saved over
                // them: the core sees an edit of a person.
                let shown = |w: &String| {
                    planted_faults::fault!(
                        "holon-file-sync::judge-a-word-in-step-goes-under-an-old-window-that-holon-passed",
                        last.over_in_step.contains(w),
                        false
                    )
                };
                let (in_step, missing): (BTreeSet<String>, BTreeSet<String>) =
                    missing.into_iter().partition(shown);
                used.over_in_step += u64::from(!in_step.is_empty());
                if let Some(word) = missing.difference(&behind).next() {
                    return Err(format!(
                        "O9: {word} of an old buffer, typed in {id} that Holon changed, is in no kept copy: {notices:?}\n{saves:?}"
                    ));
                }
                judged += 1;
                over_holon += 1;
                continue;
            }
            let stands = words_in(&block.content);
            let new_line = !typed.is_subset(&stands) && typed.is_subset(&on_page);
            let by_holon = |w: &String| {
                on_page.contains(w)
                    || typed_over.contains(w) && !self.chosen_after_holon(last.at, w)
            };
            let in_holon = !typed.is_subset(&stands) && !new_line && typed.iter().all(by_holon);
            let again = self.saved_again(&id, &last);
            used.new_line += u64::from(new_line);
            used.typed_over += u64::from(in_holon);
            if !typed.is_subset(&stands) && !new_line && !in_holon {
                let slot = match last.into {
                    Into::Page => last.slot_before(&older).map(|s| s.into),
                    slot => Some(slot),
                };
                let other_slot = |(into, _)| into != Into::Page && Some(into) != slot;
                if slot.is_some()
                    && typed.is_subset(kept_beside_bad)
                    && typed.is_subset(&in_copies)
                    && self.standing(&last, &older, &stands).any(other_slot)
                {
                    used.refused += 1;
                    continue;
                }
                if typed.is_subset(&in_copies) && again.is_some_and(|a| a.typed.is_subset(&stands))
                {
                    used.written_last += 1;
                    continue;
                }
                // A later save of its program read the typed words and took
                // them back.
                let took_back = |s: &Save| {
                    typed
                        .iter()
                        .all(|w| s.read.contains(w) && s.took_back(last.program, last.at, w))
                        && stands.is_subset(&s.holds)
                };
                let undone_late = last.into != Into::Page && self.undone(&last, &older, &stands);
                if undone_late || older.iter().any(took_back) {
                    used.undone += 1;
                    continue;
                }
                let red = format!(
                    "O9: the last save of {id} typed {typed:?}, at rest the line is {:?}",
                    block.content
                );
                if !typed.is_subset(&in_copies) {
                    return Err(format!("{red}\n{saves:?}"));
                }
                used.quality.push((Quality::EarlierWord, red));
                continue;
            }
            let kept = |w: &String| {
                in_copies.contains(w) || behind.contains(w) || words_in(&block.content).contains(w)
            };
            if let Some(again) = again {
                let gone: Vec<_> = again.typed.iter().filter(|w| !kept(w)).collect();
                if let Some(word) = gone.iter().find(|w| !last.over_in_step.contains(**w)) {
                    return Err(format!(
                        "O9: {word}, saved again in {id} after the last typed word, is in no kept copy: {notices:?}\n{saves:?}"
                    ));
                }
                used.typed_last += 1;
                used.over_in_step += u64::from(!gone.is_empty());
            }
            over_new += older
                .iter()
                .flat_map(|s| s.typed.iter().flatten())
                .any(|w| last.wrote_over(w) && !kept(w)) as u64;
            // `check_bare` looks for the words of the others.
            for save in saves.iter().filter(|s| s.at != last.at) {
                let stands = words_in(&block.content);
                let missing: BTreeSet<String> = save
                    .typed
                    .iter()
                    .flatten()
                    .filter(|w| {
                        !last.read.contains(*w)
                            && !last.wrote_over(w)
                            && !in_copies.contains(*w)
                            && !stands.contains(*w)
                    })
                    .cloned()
                    .collect();
                if let Some(word) = missing.difference(&behind).next() {
                    return Err(format!(
                        "O9: {word} of an older save of {id} is in no kept copy: {notices:?}\n{saves:?}"
                    ));
                }
            }
            judged += 1;
        }
        Ok((judged, over_holon, over_new, used))
    }

    /// The other saves of this line with a typed word that stands: file, time,
    /// typed words, words at the open.
    fn standing<'s>(
        &'s self,
        last: &'s Save,
        older: &'s [Save],
        stands: &'s BTreeSet<String>,
    ) -> impl Iterator<Item = (Into, u64)> + 's {
        let typed = |typed: &BTreeSet<String>, opened: &BTreeSet<String>| {
            typed.difference(opened).any(|w| stands.contains(w))
        };
        let with_id = older
            .iter()
            .filter(move |s| s.typed.as_ref().is_some_and(|t| typed(t, &s.opened)))
            .map(|s| (s.into, s.at));
        let bare = self
            .1
            .iter()
            .filter(move |b| b.opened == last.opened && typed(&b.typed, &b.opened))
            .map(|b| (b.into, b.at));
        with_id.chain(bare)
    }

    /// The saves of the line `id` by time, also the ones of the slots that show
    /// it without its id.
    fn with_bare_slots(&self, id: &EntityUri, saves: &[Save]) -> Vec<Save> {
        let of_line =
            |b: &&Bare| b.into != Into::Page && saves.iter().any(|s| s.opened == b.opened);
        let bare = self.1.iter().filter(of_line).map(|b| b.of_line(id));
        let mut all: Vec<Save> = saves.iter().cloned().chain(bare).collect();
        all.sort_by_key(|s| s.at);
        all
    }

    /// Known limit: the last save of the line by another program without a
    /// change, after the last typed word. Nobody can say which of both words is
    /// the last one.
    fn saved_again(&self, id: &EntityUri, last: &Save) -> Option<&Again> {
        let others = self.4.get(id.id())?.iter();
        others
            .filter(|(program, again)| **program != last.program && again.at > last.at)
            .map(|(_, again)| again)
            .max_by_key(|again| again.at)
    }

    /// Known limit: the words of the last save are the ones that its program
    /// read at its open, and a typed word of another program stands.
    fn undone(&self, last: &Save, older: &[Save], stands: &BTreeSet<String>) -> bool {
        last.typed.iter().all(|t| t.is_subset(&last.opened))
            && self
                .standing(last, older, stands)
                .any(|(into, _)| into != last.into)
    }
}

/// The words on all lines of the page: a word stands there whichever line
/// took it in.
fn page_words(store: &SimStore) -> BTreeSet<String> {
    page_lines(store, &page_id())
        .iter()
        .flat_map(|l| words_in(&l.block.content))
        .collect()
}

/// The saves into `into` are of `program`: `direct_save` gives each program 0.
fn by_program(saves: &mut LastSaves, into: Into, program: usize) {
    for save in saves.0.values_mut().flatten().filter(|s| s.into == into) {
        save.program = program;
    }
    for bare in saves.1.iter_mut().filter(|b| b.into == into) {
        bare.program = program;
    }
}

fn direct_save(saves: &mut LastSaves, into: Into, here: &str, read: &str, new: &str) {
    direct_save_opened(saves, into, read, here, read, new);
}

fn direct_save_opened(
    saves: &mut LastSaves,
    into: Into,
    opened: &str,
    here: &str,
    read: &str,
    new: &str,
) {
    let text = |line: &str| format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n{line}");
    let buf = Buffer {
        read: text(read),
        text: text(new),
        undo: None,
        opened_at: 0,
        opened: text(opened),
        holon_since: BTreeSet::new(),
        holon_values: BTreeSet::new(),
        typed: BTreeSet::new(),
        inode: 0,
        program: 0,
        read_cut: false,
        cut: Vec::new(),
    };
    let here = text(here);
    saves.saved(into, &buf, &here, "", &words_in(&here));
}

/// Program 1 types w7, program 0 types w8, both save late, and then some of
/// them save their text again. `own`: the one with w7 typed it, else it only
/// read it. `read`: program 0 read w7 before it typed.
#[test]
fn one_of_two_words_stands_when_a_program_saves_its_word_again() {
    let text = |line: &str| format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n{line}");
    let line = |word: &str| text(&format!("- {word} <<l2>>\n"));
    let l2 = EntityUri::block("l2");
    let none = BTreeSet::new();
    let copy = FileKey::parse("page.kept-1.outline").unwrap();
    let slot = |inode| Into::Slot { inode };
    for bits in 0..128 {
        let [own, again, page, has_line, again_0, read, kept] =
            [1, 2, 4, 8, 16, 32, 64].map(|b| bits & b != 0);
        for stands in ["w3", "w7", "w8"] {
            let mut saves = LastSaves::default();
            let mut save = |into, program, words: [&str; 3], here: &str| {
                let mut buf = buffer(program, "", "", "");
                [buf.opened, buf.read, buf.text] = words.map(line);
                saves.saved(into, &buf, here, "", &none);
            };
            save(
                slot(1),
                if own { 1 } else { 2 },
                ["w3", "w3", "w7"],
                &line("w3"),
            );
            let before = if read { "w7" } else { "w3" };
            save(slot(0), 0, ["w3", before, "w8"], &line(before));
            if again {
                let (into, here) = match (page, has_line) {
                    (false, _) => (slot(1), line("w7")),
                    (true, true) => (Into::Page, line("w7")),
                    (true, false) => (Into::Page, text("")),
                };
                let opened = if own { "w3" } else { "w7" };
                save(into, 1, [opened, "w7", "w7"], &here);
            }
            if again_0 {
                save(slot(0), 0, ["w3", "w8", "w8"], &line("w8"));
            }
            let mut store = SimStore::default();
            let block = Block::new_text(l2.clone(), page_id(), stands);
            store.mem.blocks.insert(l2.clone(), block);
            let mut disk = SimDisk::default();
            let mut notices = Vec::new();
            if kept {
                let others = ["w7", "w8"].into_iter().filter(|w| *w != stands);
                let others: Vec<&str> = others.collect();
                disk.create(copy.as_str(), &line(&others.join(" ")));
                notices.push(Notice {
                    about: About::File(copy.clone()),
                    what: What::KeptCopy {
                        at: copy.clone(),
                        lost: Vec::new(),
                        page: None,
                        saved: None,
                    },
                    question: None,
                });
            }
            let found = saves.check(
                &BTreeSet::new(),
                &BTreeSet::new(),
                &store,
                &disk,
                &notices,
                &none,
            );
            let two = own && again && !(page && has_line);
            let expected = match stands {
                "w8" => kept || read && !two,
                "w7" => kept && two,
                _ => false,
            };
            let case = format!("{bits}, {stands}: {found:?}");
            // With the copy every typed word is kept: the earlier word may
            // stand.
            assert_eq!(found.is_ok(), expected || kept, "{case}");
            if let Ok((.., used)) = &found
                && !expected
            {
                let rules: BTreeSet<_> = used.quality.iter().map(|(q, _)| *q).collect();
                assert_eq!(rules, BTreeSet::from([Quality::EarlierWord]), "{case}");
            }
            if let Ok((.., used)) = found
                && expected
            {
                let counted = (used.typed_last, used.written_last);
                let want = (two && stands == "w8", two && stands == "w7");
                assert_eq!(counted, (want.0 as u64, want.1 as u64), "{case}");
            }
        }
    }
}

/// The page goes over w8, then the program of w8 saves it again without a
/// change. Only a word that the line itself had in the page, in the last sync
/// and in the store, and that the program of the page never read, needs no
/// copy. `elsewhere`: another line has w8 in all of them.
#[test]
fn a_word_saved_again_needs_a_copy_unless_its_line_was_in_step() {
    let copy = FileKey::parse("page.kept-1.outline").unwrap();
    let slot = |inode| Into::Slot { inode };
    for bits in 0..256 {
        let [
            in_page,
            synced,
            stored,
            had_read,
            elsewhere,
            again,
            kept,
            doubt,
        ] = [1, 2, 4, 8, 16, 32, 64, 128].map(|b| bits & b != 0);
        let first = if elsewhere { "w8" } else { "w1" };
        let line =
            |word: &str| format!("#+ID: p1\n#+TITLE: page\n- {first} <<l1>>\n- {word} <<l2>>\n");
        let store = |word: &str| store_of_two_lines(first, word);
        let word = |there: bool| if there { "w8" } else { "w2" };
        let before = store(word(stored));
        let words = words_in(&format!("{first} {}", word(stored)));
        let mut bases = vec![line(word(synced))];
        if doubt {
            bases.insert(0, line("w2"));
        }
        let step = in_step(&bases, &before);
        let mut saves = LastSaves::default();
        let mut save = |into, program, texts: [&str; 3], here: &str| {
            let mut buf = buffer(program, "", "", "");
            [buf.opened, buf.read, buf.text] = texts.map(line);
            saves.saved_in_step(into, &buf, &line(here), "", &words, &step);
        };
        save(slot(1), 1, ["w3", "w3", "w7"], "w3");
        save(slot(0), 0, ["w3", "w3", "w8"], "w3");
        let read = if had_read { "w8" } else { "w7" };
        save(Into::Page, 1, ["w3", read, "w7"], word(in_page));
        if again {
            save(slot(0), 0, ["w3", "w8", "w8"], "w8");
        }
        let mut disk = SimDisk::default();
        let mut notices = Vec::new();
        if kept {
            disk.create(copy.as_str(), &line("w8"));
            notices.push(Notice {
                about: About::File(copy.clone()),
                what: What::KeptCopy {
                    at: copy.clone(),
                    lost: Vec::new(),
                    page: None,
                    saved: None,
                },
                question: None,
            });
        }
        let none = (BTreeSet::new(), BTreeSet::new());
        let found = saves.check(
            &none.0,
            &BTreeSet::new(),
            &store("w7"),
            &disk,
            &notices,
            &none.1,
        );
        let over = in_page && !had_read;
        let excused = over && synced && stored && !doubt;
        let expected = kept || if again { excused } else { over || had_read };
        assert_eq!(found.is_ok(), expected, "{bits}: {found:?}");
        if let Ok((.., used)) = found {
            assert_eq!(used.over_in_step, u64::from(again && !kept), "{bits}");
        }
    }
}

/// Program 1 opened the page before Holon changed the line. Program 0 read the
/// word of Holon and typed w7 into its slot, then program 1 saves over w7.
#[test]
fn a_word_goes_under_a_window_that_holon_passed_only_when_both_sides_had_it() {
    let page = |word: &str| format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n- {word} <<l2>>\n");
    for bits in 0..8 {
        let [in_page, synced, stored] = [1, 2, 4].map(|b| bits & b != 0);
        let word = |there: bool| if there { "w7" } else { "w5" };
        let step = in_step(
            &[page(word(synced))],
            &store_of_two_lines("w1", word(stored)),
        );
        let words = words_in(&format!("w1 {}", word(stored)));
        let mut saves = LastSaves::default();
        let mut save = |into, program, read: &str, new: &str, here: &str, passed: bool| {
            let mut buf = buffer(program, "", "", "");
            [buf.opened, buf.read, buf.text] = [read, read, new].map(page);
            if passed {
                buf.holon_since.insert(EntityUri::block("l2"));
            }
            saves.saved_in_step(into, &buf, &page(here), "", &words, &step);
        };
        save(Into::Slot { inode: 3 }, 0, "w5", "w7", "w5", false);
        save(Into::Page, 1, "w2", "w4", word(in_page), true);
        let none = BTreeSet::new();
        let found = saves.check(
            &none,
            &BTreeSet::new(),
            &store_of_two_lines("w1", "w4"),
            &SimDisk::default(),
            &[],
            &BTreeSet::new(),
        );
        if in_page && synced && stored {
            assert_eq!(found.map(|(.., used)| used.over_in_step), Ok(1));
        } else {
            let red = found.map(|_| ()).unwrap_err();
            assert!(red.starts_with("O9: w7 of an old buffer"), "{bits}: {red}");
        }
    }
}

fn store_of_two_lines(first: &str, second: &str) -> SimStore {
    store_of_lines("page", &[first, second])
}

/// A page with these lines, one below the other, with the ids l1, l2 and so on.
pub fn store_of_lines(title: &str, lines: &[&str]) -> SimStore {
    let mut store = SimStore::default();
    let page = Block::new_text(page_id(), root(), title);
    store.mem.blocks.insert(page_id(), page);
    store.mem.children.insert(root(), vec![page_id()]);
    for (n, text) in lines.iter().enumerate() {
        let id = EntityUri::block(&format!("l{}", n + 1));
        let block = Block::new_text(id.clone(), page_id(), *text);
        store.mem.blocks.insert(id.clone(), block);
        store.mem.children.entry(page_id()).or_default().push(id);
    }
    store
}

/// A program saves w6 into a slot, and w5 is saved into the page or into
/// another slot. At rest w6 stands, or w9 that nobody typed.
#[test]
fn an_earlier_slot_word_stands_only_beside_a_copy_of_the_last_one() {
    let line = |word: &str| format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n- {word} <<l2>>\n");
    let copy = FileKey::parse("page.kept-1.outline").unwrap();
    let mut kept = 0;
    for bits in 0..128 {
        let [in_page, synced, stored, slot_later, from_slot, copied, told] =
            [1, 2, 4, 8, 16, 32, 64].map(|b| bits & b != 0);
        if (slot_later && !in_page) || (told && !copied) {
            continue;
        }
        let word = |there: bool| if there { "w5" } else { "w2" };
        let before = store_of_two_lines("w1", word(stored));
        let words = words_in(&format!("w1 {}", word(stored)));
        let step = in_step(&[line(word(synced))], &before);
        let mut saves = LastSaves::default();
        let mut save = |into, program, read: &str, new: &str| {
            let mut buf = buffer(program, "", "", "");
            [buf.opened, buf.read, buf.text] = ["w3", read, new].map(line);
            saves.saved_in_step(into, &buf, &line(word(synced)), "", &words, &step);
        };
        let last = match in_page {
            true => Into::Page,
            false => Into::Slot { inode: 0 },
        };
        let slot = Into::Slot { inode: 1 };
        if slot_later {
            save(last, 0, "w3", "w5");
            save(slot, 1, "w3", "w6");
        } else {
            save(slot, 0, "w3", "w6");
            save(last, 0, "w6", "w5");
        }
        let mut disk = SimDisk::default();
        let mut notices = Vec::new();
        if copied {
            disk.create(copy.as_str(), &line("w5"));
        }
        if told {
            notices.push(Notice {
                about: About::File(copy.clone()),
                what: What::KeptCopy {
                    at: copy.clone(),
                    lost: Vec::new(),
                    page: None,
                    saved: None,
                },
                question: None,
            });
        }
        let at_rest = store_of_two_lines("w1", if from_slot { "w6" } else { "w9" });
        let none = (BTreeSet::new(), BTreeSet::new());
        let found = saves.check(
            &none.0,
            &BTreeSet::new(),
            &at_rest,
            &disk,
            &notices,
            &none.1,
        );
        // A last word in a kept copy with its notice is a quality result.
        let expected = told;
        assert_eq!(found.is_ok(), expected, "{bits}: {found:?}");
        if let Ok((.., used)) = found {
            assert_eq!(used.quality.len(), 1, "{bits}");
            kept += 1;
        }
    }
    assert!(kept > 0);
}

/// Two programs save the page one after the other, and the first save goes over
/// the word of a slot. The second one counts only while the word is gone and
/// its program never read it.
#[test]
fn a_save_over_a_save_of_the_page_keeps_the_words_that_the_first_one_went_over() {
    let line = |words: &str| format!("- {words} <<l2>>\n");
    let slot = |inode| Into::Slot { inode };
    let l2 = EntityUri::block("l2");
    let mut store = SimStore::default();
    let block = Block::new_text(l2.clone(), page_id(), "w7");
    store.mem.blocks.insert(l2, block);
    for bits in 0..32 {
        let [in_page, in_store, had_read, holds, again] = [1, 2, 4, 8, 16].map(|b| bits & b != 0);
        let mut saves = LastSaves::default();
        direct_save(&mut saves, slot(2), &line("w2"), &line("w2"), &line("w8"));
        let page = line(if in_page { "w8" } else { "w2" });
        direct_save(&mut saves, Into::Page, &page, &line("w2"), &line("w5"));
        if !in_store {
            for save in saves.0.values_mut().flatten() {
                save.over_in_both.clear();
            }
        }
        if again {
            direct_save(&mut saves, slot(3), &line("w2"), &line("w2"), &line("w8"));
        }
        let read = line(if had_read { "w8" } else { "w2" });
        let new = line(if holds { "w7 w8" } else { "w7" });
        direct_save(&mut saves, Into::Page, &line("w5"), &read, &new);
        let last = saves.0["l2"].last().unwrap();
        let counts = in_page && !had_read && !holds && !again;
        // This save itself goes over w5. The first one took out w2, and a
        // program that read w8 never read w2.
        let words = |of_slot| {
            let took = if had_read && !in_page { "w2" } else { "" };
            words_in(&format!("w5 {took} {}", if of_slot { "w8" } else { "" }))
        };
        assert_eq!(last.over, words(counts), "{bits}");
        assert_eq!(last.over_in_both, words(counts && in_store), "{bits}");
        if !had_read && !holds {
            let none = (BTreeSet::new(), BTreeSet::new());
            let found = saves.check(
                &none.0,
                &BTreeSet::new(),
                &store,
                &SimDisk::default(),
                &[],
                &none.1,
            );
            assert_eq!(found.is_ok(), counts, "{bits}");
        }
    }
}

/// The second half of a save lands in a new slot after the save of another
/// program. It is the last save of a line that its program typed and that the
/// old text of the slot has in another form.
#[test]
fn a_second_half_in_a_slot_is_the_last_save_of_its_typed_line() {
    let text = |word: &str| format!("#+ID: p1\n#+TITLE: page\n- {word} <<l2>>\n");
    let l2 = EntityUri::block("l2");
    let mut store = SimStore::default();
    let block = Block::new_text(l2.clone(), page_id(), "w7");
    store.mem.blocks.insert(l2, block);
    let at = FileKey::parse("page.kept-1.outline").unwrap();
    let notice = Notice {
        about: About::File(at.clone()),
        what: What::KeptCopy {
            at: at.clone(),
            lost: Vec::new(),
            page: None,
            saved: None,
        },
        question: None,
    };
    let mut disk = SimDisk::default();
    disk.create(at.as_str(), &text("w8"));
    for bits in 0..12 {
        let [typed, copied] = [1, 2].map(|b| bits & b != 0);
        let old_word = ["w7", "w3", "w8"][bits / 4];
        let mut saves = LastSaves::default();
        let line = |word: &str| format!("- {word} <<l2>>\n");
        let slot = |inode| Into::Slot { inode };
        direct_save(&mut saves, slot(3), &line("w3"), &line("w3"), &line("w7"));
        direct_save(&mut saves, slot(2), &line("w3"), &line("w3"), &line("w8"));
        let half = Buffer {
            read: text("w7"),
            text: text("w7"),
            undo: None,
            opened_at: 0,
            opened: text(if typed { "w3" } else { "w7" }),
            holon_since: BTreeSet::new(),
            holon_values: BTreeSet::new(),
            typed: BTreeSet::new(),
            inode: 4,
            program: 0,
            read_cut: false,
            cut: Vec::new(),
        };
        let old = text(old_word);
        let none = BTreeSet::new();
        saves.saved(slot(4), &half, "", &old, &none);
        let notices: Vec<_> = copied.then(|| notice.clone()).into_iter().collect();
        let found = saves.check(
            &BTreeSet::new(),
            &BTreeSet::new(),
            &store,
            &disk,
            &notices,
            &none,
        );
        // A word that the page showed goes without a copy; with the copy
        // the earlier word may stand.
        let ok = typed && (old_word == "w8" || old_word == "w3" && copied);
        assert_eq!(found.is_ok(), ok || copied, "{bits}: {found:?}");
        if let Ok((.., used)) = &found
            && !ok
        {
            let rules: BTreeSet<_> = used.quality.iter().map(|(q, _)| *q).collect();
            assert_eq!(
                rules,
                BTreeSet::from([Quality::EarlierWord]),
                "{bits}: {found:?}"
            );
        }
    }
}

/// The program that typed w8 takes it out of the page again, then another one
/// saves w7 over the page. Only a word that Holon had, that stood in the page
/// and that nobody typed again needs no copy. `third`: one more save of the
/// page between them.
#[test]
fn a_word_that_its_program_took_out_of_the_page_needs_no_copy_after_the_next_save() {
    let line = |words: &str| format!("#+ID: p1\n#+TITLE: page\n- {words} <<l2>>\n");
    let slot = |inode| Into::Slot { inode };
    let l2 = EntityUri::block("l2");
    let mut store = SimStore::default();
    let block = Block::new_text(l2.clone(), page_id(), "w7");
    store.mem.blocks.insert(l2, block);
    for bits in 0..32 {
        let [takes_out, in_page, in_store, again, third] = [1, 2, 4, 8, 16].map(|b| bits & b != 0);
        let mut saves = LastSaves::default();
        let mut save = |into, program, [here, read, new]: [&str; 3]| {
            let mut buf = buffer(program, "", "", "");
            [buf.opened, buf.read, buf.text] = [line("w6"), line(read), line(new)];
            let had = words_in(if in_store { "w8" } else { "w6" });
            saves.saved(into, &buf, &line(here), "", &had);
        };
        save(slot(2), 0, ["w6", "w6", "w8"]);
        if takes_out {
            save(
                Into::Page,
                0,
                [if in_page { "w8" } else { "w2" }, "w8", "w6"],
            );
        }
        if again {
            save(slot(3), 2, ["w6", "w6", "w8"]);
        }
        if third {
            save(Into::Page, 2, ["w6", "w6", "w5"]);
        }
        let here = if third { "w5" } else { "w6" };
        save(Into::Page, 1, [here, "w6", "w7"]);
        let last = saves.0["l2"].last().unwrap();
        let counts = takes_out && in_page && in_store && !again;
        assert_eq!(last.wrote_over(&"w8".to_string()), counts, "{bits}");
        assert_eq!(last.over_in_both.contains("w8"), counts, "{bits}");
        let none = (BTreeSet::new(), BTreeSet::new());
        let found = saves.check(
            &none.0,
            &BTreeSet::new(),
            &store,
            &SimDisk::default(),
            &[],
            &none.1,
        );
        assert_eq!(found.is_ok(), counts, "{bits}: {found:?}");
    }
}

/// The program that never saw the id saves its old text over the word of the
/// one that has it. Only where the page and Holon had the word nobody can keep
/// it.
#[test]
fn a_word_of_a_line_goes_under_an_old_text_only_when_both_sides_had_it() {
    let l3 = EntityUri::block("l3");
    for (in_page, in_store) in [(true, true), (true, false), (false, true), (false, false)] {
        let mut saves = LastSaves::default();
        let (bare, other) = (Into::Slot { inode: 1 }, Into::Slot { inode: 3 });
        let old = "- w3 <<l3>>\n";
        direct_save(&mut saves, bare, "- w3\n", "- w3\n", "- w8\n");
        direct_save(&mut saves, other, old, old, "- w7 <<l3>>\n");
        let page = if in_page { "- w7 <<l3>>\n" } else { old };
        direct_save(&mut saves, Into::Page, page, "- w3\n", "- w8\n");
        if !in_store {
            for save in saves.0.values_mut().flatten() {
                save.over_in_both.clear();
            }
        }
        let mut store = SimStore::default();
        let block = Block::new_text(l3.clone(), page_id(), "w8");
        store.mem.blocks.insert(l3.clone(), block);
        let found = saves.check_bare(
            &BTreeSet::new(),
            &BTreeSet::new(),
            &store,
            &SimDisk::default(),
            &[],
        );
        if in_page && in_store {
            let words = BTreeSet::from(["w7".to_string(), "w8".to_string()]);
            // Beside both texts without the id: the one of the slot and of the
            // page.
            assert_eq!(found, Ok((words, [2, 0, 0])));
        } else {
            let red = found.unwrap_err();
            assert!(red.starts_with("O9: w7, typed in block:l3"), "{red}");
        }
    }
}

/// #2082: an old text goes over the word of a line without an id. Only where
/// the word stood in the page nobody can keep it.
#[test]
fn a_word_of_a_bare_line_goes_only_with_the_page_that_showed_it() {
    let l3 = EntityUri::block("l3");
    for in_page in [true, false] {
        let mut saves = LastSaves::default();
        let (bare, other) = (Into::Slot { inode: 1 }, Into::Slot { inode: 3 });
        direct_save(&mut saves, bare, "- w3\n", "- w3\n", "- w8\n");
        let old = "- w3 <<l3>>\n";
        direct_save(&mut saves, other, old, old, "- w7 <<l3>>\n");
        let page = if in_page { "- w8 <<l3>>\n" } else { old };
        direct_save(&mut saves, Into::Page, page, old, old);
        by_program(&mut saves, other, 1);
        by_program(&mut saves, Into::Page, 2);
        let mut store = SimStore::default();
        // The word of the other program stands, the one of the bare line went.
        let block = Block::new_text(l3.clone(), page_id(), "w7");
        store.mem.blocks.insert(l3.clone(), block);
        let found = saves.check_bare(
            &BTreeSet::new(),
            &BTreeSet::new(),
            &store,
            &SimDisk::default(),
            &[],
        );
        if in_page {
            let words = BTreeSet::from(["w7".to_string(), "w8".to_string()]);
            assert_eq!(found, Ok((words, [1, 0, 0])));
        } else {
            let red = found.unwrap_err();
            assert!(red.starts_with("O9: w8, typed in block:l3"), "{red}");
        }
    }
}

/// The simulation loses such a copy only together with an earlier one, so the
/// four forms (with and without the copy, with and without a page save that
/// has no words of the line) are called directly.
#[test]
fn a_word_beside_a_line_without_its_id_stands_or_is_in_a_copy() {
    let text = |line: &str| format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n{line}");
    let l3 = EntityUri::block("l3");
    for (page_first, copy) in [(false, true), (false, false), (true, true), (true, false)] {
        let mut saves = LastSaves::default();
        let mut save = |into, read: &str, new: &str| direct_save(&mut saves, into, read, read, new);
        if page_first {
            save(Into::Page, "- w3 <<l3>>\n", "");
        }
        save(Into::Slot { inode: 1 }, "- w3\n", "- w8\n");
        save(Into::Slot { inode: 3 }, "- w3 <<l3>>\n", "- w7 <<l3>>\n");
        by_program(&mut saves, Into::Slot { inode: 3 }, 1);
        by_program(&mut saves, Into::Page, 2);
        let mut store = SimStore::default();
        let block = Block::new_text(l3.clone(), page_id(), "w8");
        store.mem.blocks.insert(l3.clone(), block);
        let mut disk = SimDisk::default();
        let at = FileKey::parse("page.kept-1.outline").unwrap();
        let mut notices = Vec::new();
        if copy {
            disk.create(at.as_str(), &text("- w7 <<l3>>\n"));
            notices.push(Notice {
                about: About::File(at.clone()),
                what: What::KeptCopy {
                    at,
                    lost: Vec::new(),
                    page: None,
                    saved: None,
                },
                question: None,
            });
        }
        let found = saves.check_bare(&BTreeSet::new(), &BTreeSet::new(), &store, &disk, &notices);
        if copy {
            let words = BTreeSet::from(["w7".to_string(), "w8".to_string()]);
            assert_eq!(found, Ok((words, [0, 0, 0])));
        } else {
            let red = found.unwrap_err();
            assert!(red.starts_with("O9: w7, typed in block:l3"), "{red}");
        }
    }
}

/// The old word that a program has back in its slot is not asked for,
/// but a word that it types after that is. No simulated case loses that word.
#[test]
fn a_word_typed_after_an_undo_beside_a_line_without_its_id_is_asked_for() {
    let l3 = EntityUri::block("l3");
    for (again, stands, red) in [
        (None, "w8", None),
        (Some("w9"), "w8", Some("w9")),
        (None, "w5", Some("w8")),
    ] {
        let mut saves = LastSaves::default();
        let opened = "- w3 <<l3>>\n";
        let mut save = |into, first: &str, read: &str, new: &str| {
            direct_save_opened(&mut saves, into, first, read, read, new);
        };
        save(Into::Slot { inode: 1 }, "- w3\n", "- w3\n", "- w8\n");
        let other = Into::Slot { inode: 3 };
        save(other, opened, opened, "- w7 <<l3>>\n");
        save(other, opened, "- w7 <<l3>>\n", opened);
        if let Some(word) = again {
            save(other, opened, opened, &format!("- {word} <<l3>>\n"));
        }
        by_program(&mut saves, other, 1);
        let mut store = SimStore::default();
        let block = Block::new_text(l3.clone(), page_id(), stands);
        store.mem.blocks.insert(l3.clone(), block);
        let found = saves.check_bare(
            &BTreeSet::new(),
            &BTreeSet::new(),
            &store,
            &SimDisk::default(),
            &[],
        );
        match red {
            None => assert_eq!(found, Ok((BTreeSet::from(["w8".to_string()]), [0, 0, 0]))),
            Some(word) => assert!(
                found
                    .as_ref()
                    .is_err_and(|e| e.contains("is in no kept copy")
                        && (e.starts_with(&format!("O9: {word},")) || stands == "w5")),
                "{found:?}"
            ),
        }
    }
}

/// The word of a slot brings a deleted line back only when the
/// page did not show this word yet. The core makes no such wrong notice, so
/// the forms are called directly.
#[test]
fn a_line_whose_slot_word_the_page_showed_stays_deleted() {
    let text = |line: &str| format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n{line}");
    let l3 = EntityUri::block("l3");
    for bare in [true, false] {
        for (here, at_rest, permitted) in [
            ("- w3 <<l3>>\n", "- w8 <<l3>>\n", true),
            ("- w8 <<l3>>\n", "- w8 <<l3>>\n", false),
            ("- w3 <<l3>>\n", "- w3 <<l3>>\n", false),
        ] {
            let id = if bare { "" } else { " <<l3>>" };
            let (old, new) = (format!("- w3{id}\n"), format!("- w8{id}\n"));
            let mut saves = LastSaves::default();
            direct_save(&mut saves, Into::Slot { inode: 1 }, &old, &old, &new);
            direct_save_opened(&mut saves, Into::Page, &old, here, &new, "");
            let now = Rows::of_text(&text(at_rest), &page_id()).unwrap();
            let want = BTreeSet::from_iter(permitted.then(|| l3.clone()));
            assert_eq!(
                saves.deleted_before_shown(&now),
                want,
                "{bare} {here} {at_rest}"
            );
            assert!(!saves.deleted_and_edited().contains_key(&l3));
        }
    }
}

/// The page deletes a line that a slot edits, and puts it back with its old
/// text: the slot word goes only when the page showed it before.
#[test]
fn a_slot_word_goes_under_a_later_page_save_only_after_the_page_showed_it() {
    let (old, new) = ("- w3 <<l3>>\n", "- w8 <<l3>>\n");
    for (here, put_back, permitted) in [
        (new, old, true),
        ("", old, false),
        (old, old, false),
        (new, "", false),
    ] {
        let mut saves = LastSaves::default();
        direct_save(&mut saves, Into::Slot { inode: 1 }, old, old, new);
        direct_save_opened(&mut saves, Into::Page, old, old, old, "");
        direct_save_opened(&mut saves, Into::Page, "", here, "", put_back);
        let found = saves.check(
            &BTreeSet::new(),
            &BTreeSet::new(),
            &store_of_lines("page", &["w1"]),
            &SimDisk::default(),
            &[],
            &BTreeSet::new(),
        );
        let what = format!("{here} {put_back}");
        match found {
            Ok((.., used)) if permitted => assert_eq!(used.under_the_page, 1, "{what}"),
            Err(red) if !permitted => {
                assert!(red.starts_with("O9: the page deleted block:l3"), "{red}")
            }
            found => panic!("{what}: {found:?}"),
        }
    }
}

/// The page takes a line away unseen after a slot typed w8 in it: w8 is an
/// earlier word only in a kept copy with its notice.
#[test]
fn a_slot_word_in_a_line_that_the_page_deleted_is_quality_only_in_a_copy() {
    let copy = FileKey::parse("page.kept-1.outline").unwrap();
    for kept in [false, true] {
        let mut saves = LastSaves::default();
        let (old, new) = ("- w3 <<l3>>\n", "- w8 <<l3>>\n");
        direct_save(&mut saves, Into::Slot { inode: 1 }, old, old, new);
        direct_save_opened(&mut saves, Into::Page, old, old, old, "");
        let mut disk = SimDisk::default();
        let mut notices = Vec::new();
        if kept {
            disk.create(copy.as_str(), new);
            notices.push(Notice {
                about: About::File(copy.clone()),
                what: What::KeptCopy {
                    at: copy.clone(),
                    lost: Vec::new(),
                    page: None,
                    saved: None,
                },
                question: None,
            });
        }
        let store = SimStore::default();
        let found = saves.check(
            &BTreeSet::new(),
            &BTreeSet::new(),
            &store,
            &disk,
            &notices,
            &BTreeSet::new(),
        );
        match found {
            Ok((.., used)) if kept => {
                let rules: Vec<_> = used.quality.iter().map(|(q, _)| *q).collect();
                assert_eq!(rules, [Quality::EarlierWord], "{used:?}");
            }
            Err(red) if !kept => assert!(red.starts_with("O9: the page deleted block:l3"), "{red}"),
            found => panic!("kept {kept}: {found:?}"),
        }
    }
}

/// The page showed w8, and the program that had cut the line pastes its old
/// text over it. Without the line in the page the cut is still its last act.
#[test]
fn a_cut_line_pasted_over_a_slot_word_is_not_deleted() {
    let l3 = EntityUri::block("l3");
    let (old, word) = ("- w3 <<l3>>\n", "- w8 <<l3>>\n");
    for (here, deleted) in [(word, false), ("", true)] {
        let mut saves = LastSaves::default();
        direct_save(&mut saves, Into::Slot { inode: 1 }, old, old, word);
        direct_save(&mut saves, Into::Page, old, old, "");
        direct_save_opened(&mut saves, Into::Page, old, here, "", old);
        assert_eq!(
            saves.deleted_and_edited().contains_key(&l3),
            deleted,
            "{here}"
        );
    }
}

/// No simulated case loses the word of the page, so the four forms (the text
/// with and without the id, the word in a new line and nowhere) are called
/// directly.
#[test]
fn a_word_of_a_line_without_its_id_stands_in_a_new_line_or_is_lost() {
    let text = |line: &str| format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n{line}");
    let page = text("- w3 <<l3>>\n");
    for (by_id, new_line) in [(false, true), (false, false), (true, true), (true, false)] {
        let mut saves = LastSaves::default();
        let mut save = |into, id: &str, word: &str| {
            let old = text(&format!("- w3{id}\n"));
            let buf = Buffer {
                read: old.clone(),
                text: text(&format!("- {word}{id}\n")),
                undo: None,
                opened_at: 0,
                opened: old,
                holon_since: BTreeSet::new(),
                holon_values: BTreeSet::new(),
                typed: BTreeSet::new(),
                inode: 0,
                program: 0,
                read_cut: false,
                cut: Vec::new(),
            };
            let none = BTreeSet::new();
            saves.saved(into, &buf, &page, "", &none);
        };
        save(Into::Slot { inode: 3 }, " <<l3>>", "w7");
        save(Into::Page, if by_id { " <<l3>>" } else { "" }, "w8");
        let mut store = SimStore::default();
        let page_block = Block::new_text(page_id(), root(), "page");
        store.mem.blocks.insert(page_id(), page_block);
        store.mem.children.insert(root(), vec![page_id()]);
        for (id, word) in [("l3", "w7"), ("l4", "w8")] {
            if id == "l3" || new_line {
                let id = EntityUri::block(id);
                let block = Block::new_text(id.clone(), page_id(), word);
                store.mem.blocks.insert(id.clone(), block);
                store.mem.children.entry(page_id()).or_default().push(id);
            }
        }
        let beside = saves.check_bare(
            &BTreeSet::new(),
            &BTreeSet::new(),
            &store,
            &SimDisk::default(),
            &[],
        );
        if by_id || new_line {
            assert!(beside.is_ok(), "{beside:?}");
        } else {
            let red = beside.unwrap_err();
            assert!(red.starts_with("O9: w8, typed in block:l3"), "{red}");
        }
        let found = saves.check(
            &BTreeSet::new(),
            &BTreeSet::new(),
            &store,
            &SimDisk::default(),
            &[],
            &BTreeSet::new(),
        );
        if new_line {
            assert_eq!(found.unwrap().3.new_line, 1);
        } else {
            let red = found.unwrap_err();
            assert!(red.starts_with("O9: the last save of block:l3"), "{red}");
        }
    }
}

/// The slot has w6 as a new line below l2. The simulation makes no red for the
/// forms that stay forbidden, so they are called directly.
#[test]
fn a_new_line_of_a_slot_stands_twice_only_in_another_form_in_the_page() {
    let old = "- w1 <<l1>>\n  - w2 <<l2>>\n";
    let slot = format!("{old}    - w6\n");
    let word = |w: &str| BTreeSet::from([(2, w.to_string())]);
    let none = BTreeSet::new;
    let slot_only = |lines: &str| (lines.to_string(), none(), none());
    let forms = [
        slot_only(&format!("{old}    - w6\n")),
        slot_only(&format!("{old}    - w6\n    - w8\n")),
        slot_only(&format!("{old}    - w6\n      - w8\n")),
        slot_only(&format!("{old}    - w8\n")),
        slot_only(&format!("- w8\n{old}")),
        slot_only(&format!("- w8 w9\n{old}    - w9\n")),
        slot_only(&format!("- w8 <<l8>>\n{old}    - w6\n")),
        (format!("- w8\n{old}    - w6\n"), none(), word("w6")),
        (format!("- w8\n- w9\n{old}    - w6\n"), none(), word("w6")),
        (format!("{old}    - w6 w8\n"), word("w6"), none()),
        (format!("- w9\n{old}    - w6 w8\n"), word("w6"), none()),
    ];
    let rows = |lines: &str| {
        let text = format!("#+ID: p1\n#+TITLE: page\n{lines}");
        Rows::of_text(&text, &page_id()).unwrap()
    };
    for (page, longer, below) in forms {
        let mut saves = LastSaves::default();
        for (into, wrote) in [
            (Into::Slot { inode: 1 }, slot.clone()),
            (Into::Page, page.clone()),
        ] {
            let buf = buffer(1, old, old, &wrote);
            saves.saved(into, &buf, old, "", &BTreeSet::new());
        }
        assert_eq!(saves.new_line_of_two_lengths(), longer, "{page}");
        let l2_gone = rows("- w1 <<l1>>\n");
        assert_eq!(saves.new_line_below_a_deleted(&l2_gone), below, "{page}");
        assert_eq!(saves.new_line_below_a_deleted(&rows(old)), none(), "{page}");
    }
}

/// The slot has more words than the page, or one more new line above.
#[test]
fn a_new_line_stands_twice_also_when_the_page_has_less() {
    let old = "- w1 <<l1>>\n";
    let gone = "#+ID: p1\n#+TITLE: page\n- w5 <<l5>>\n";
    let gone = Rows::of_text(gone, &page_id()).unwrap();
    let word = BTreeSet::from([(2, "w6".to_string())]);
    for (slot, page, longer, below) in [
        (
            "- w1 <<l1>>\n  - w6 w7\n",
            "- w1 <<l1>>\n  - w6\n",
            true,
            false,
        ),
        (
            "- w7\n- w1 <<l1>>\n  - w6\n",
            "- w1 <<l1>>\n  - w6\n",
            false,
            true,
        ),
        (
            "- w7\n- w1 <<l1>>\n  - w6\n",
            "- w8\n- w1 <<l1>>\n  - w6\n",
            false,
            false,
        ),
        (
            "- w1 <<l1>>\n  - w6 w7\n",
            "- w1 <<l1>>\n  - w6 w8\n",
            false,
            false,
        ),
    ] {
        let mut saves = LastSaves::default();
        for (into, wrote) in [(Into::Slot { inode: 1 }, slot), (Into::Page, page)] {
            saves.saved(into, &buffer(1, old, old, wrote), old, "", &BTreeSet::new());
        }
        let expected = |stands| {
            if stands {
                word.clone()
            } else {
                BTreeSet::new()
            }
        };
        assert_eq!(saves.new_line_of_two_lengths(), expected(longer), "{page}");
        assert_eq!(
            saves.new_line_below_a_deleted(&gone),
            expected(below),
            "{page}"
        );
    }
}

/// The person has w8 in one to three lines of the page. Only a slot of the same
/// program with the word, without the id of its line or with it, lets the word
/// stand one time more. The forms are the whole input space.
#[test]
fn a_slot_line_stands_beside_each_line_that_the_person_made() {
    let old = "- w1 <<l1>>\n- w3 <<l3>>\n";
    let bare = "- w1 <<l1>>\n- w3\n";
    for (opened, slot, one_more) in [
        (bare, None, 0),
        (old, None, 0),
        (bare, Some((1, "- w1 <<l1>>\n- w8\n")), 1),
        (old, Some((1, "- w1 <<l1>>\n- w8 <<l3>>\n")), 1),
        (bare, Some((1, "- w1 <<l1>>\n- w7\n")), 0),
        (bare, Some((2, "- w1 <<l1>>\n- w8\n")), 0),
    ] {
        for lines in 1..=3 {
            let mut saves = LastSaves::default();
            let mut last = opened;
            if let Some((inode, text)) = slot {
                let late = buffer(inode, opened, opened, text);
                saves.saved(Into::Slot { inode }, &late, opened, "", &BTreeSet::new());
                last = text;
            }
            let page = format!("- w1 <<l1>>\n{}", "- w8\n".repeat(lines));
            let page = buffer(1, opened, last, &page);
            let mut ledger = Ledger::default();
            ledger.copies.insert("w8".into(), lines - 1);
            let mut words = saves.bare_in_slot_too(&page);
            words.extend(saves.id_only_in_slot(&page));
            // A second save of the same text lets no further copy stand.
            for expected in [one_more, 0] {
                let more = words
                    .iter()
                    .map(|w| ledger.one_more_than_shown(w, &page.text));
                assert_eq!(more.sum::<usize>(), expected, "{slot:?}, {lines} lines");
            }
            for stands in 1..=5 {
                let list = vec!["w8".to_string(); stands];
                let found = ledger.check_copies("file", &list, "");
                let form = format!("{slot:?}, {lines} lines, stands {stands}: {found:?}");
                assert_eq!(found.is_ok(), stands <= lines + one_more, "{form}");
            }
        }
    }
}

/// Program 0 types w8 in a line without the id and saves it late; program 1
/// types w7 in l3. Later a program saves l3 again (`later`, `holds`). The word
/// w8 is no typed word only where its own program saved l3 without it.
/// The form `elsewhere` has w8 beside l4 too, where nobody took it back.
#[test]
fn a_bare_word_counts_only_while_its_program_keeps_it() {
    for (later, holds, elsewhere) in [
        (0, "w3", false),
        (0, "w8", false),
        (1, "w3", false),
        (0, "w3", true),
    ] {
        let mut saves = LastSaves::default();
        direct_save(
            &mut saves,
            Into::Slot { inode: 1 },
            "- w3\n",
            "- w3\n",
            "- w8\n",
        );
        let (old, new) = if elsewhere {
            ("- w3 <<l3>>\n- w3 <<l4>>\n", "- w7 <<l3>>\n- w9 <<l4>>\n")
        } else {
            ("- w3 <<l3>>\n", "- w7 <<l3>>\n")
        };
        direct_save(&mut saves, Into::Slot { inode: 3 }, old, old, new);
        by_program(&mut saves, Into::Slot { inode: 3 }, 1);
        let holds = format!("- {holds}\n");
        // The page shows the word of program 1, so no later save goes over w8.
        let (opened, here) = ("- w3\n", "- w7 <<l3>>\n");
        direct_save_opened(&mut saves, Into::Page, opened, here, opened, &holds);
        if later == 1 {
            let last = saves.0.get_mut("l3").unwrap().last_mut().unwrap();
            last.program = 1;
        }
        for save in saves.0.values_mut().flatten() {
            save.over_in_both.clear();
        }
        let mut store = SimStore::default();
        for (id, word) in [("l3", "w7"), ("l4", "w9")] {
            let block = Block::new_text(EntityUri::block(id), page_id(), word);
            store.mem.blocks.insert(EntityUri::block(id), block);
        }
        let found = saves.check_bare(
            &BTreeSet::new(),
            &BTreeSet::new(),
            &store,
            &SimDisk::default(),
            &[],
        );
        let form = (later, holds.trim(), elsewhere);
        if later == 0 && holds.contains("w3") && !elsewhere {
            assert!(found.is_ok(), "{form:?}: {found:?}");
        } else {
            let red = found.unwrap_err();
            let at = if elsewhere { "l4" } else { "l3" };
            assert!(
                red.starts_with(&format!("O9: w8, typed in block:{at}")),
                "{form:?}: {red}"
            );
        }
    }
}

/// A word that the later save of the page typed stands in a new line of the
/// store: it is not lost. Without the new line it is.
#[test]
fn a_word_of_the_later_save_stands_in_a_new_line() {
    for in_new_line in [true, false] {
        let mut saves = LastSaves::default();
        direct_save(
            &mut saves,
            Into::Slot { inode: 1 },
            "- w3\n",
            "- w3\n",
            "- w8\n",
        );
        let opened = "- w3\n";
        direct_save_opened(
            &mut saves,
            Into::Page,
            opened,
            "- w8 <<l3>>\n",
            "- w8\n",
            "- w6\n",
        );
        let last = saves.0.get_mut("l3").unwrap().last_mut().unwrap();
        last.over_in_both.clear();
        let mut store = SimStore::default();
        let page_block = Block::new_text(page_id(), root(), "page");
        store.mem.blocks.insert(page_id(), page_block);
        store.mem.children.insert(root(), vec![page_id()]);
        if in_new_line {
            let id = EntityUri::block("new");
            let block = Block::new_text(id.clone(), page_id(), "w6");
            store.mem.blocks.insert(id.clone(), block);
            store.mem.children.entry(page_id()).or_default().push(id);
        }
        let found = saves.check_bare(
            &BTreeSet::new(),
            &BTreeSet::new(),
            &store,
            &SimDisk::default(),
            &[],
        );
        if in_new_line {
            assert!(found.is_ok(), "{found:?}");
        } else {
            let red = found.unwrap_err();
            assert!(red.starts_with("O9: w6, typed in block:l3"), "{red}");
        }
    }
}

/// Program 0 types w5 and saves the page, then takes w5 back (Undo: w2) and
/// saves late into a slot; at rest w2 stands. The later save is of program 1
/// (`other`), still holds w5 (`holds`), a third save's w9 stands (`third`), or
/// program 0 types w5 again and saves the page (`again`): then w5 is lost.
#[test]
fn a_word_that_its_program_took_back_in_a_later_slot_save_need_not_stand() {
    let line = |word: &str| format!("#+ID: p1\n#+TITLE: page\n- {word} <<l2>>\n");
    let l2 = EntityUri::block("l2");
    let none = BTreeSet::new();
    for (other, holds, third, again) in [
        (false, false, false, false),
        (true, false, false, false),
        (false, true, false, false),
        (false, false, true, false),
        (false, false, false, true),
    ] {
        let mut saves = LastSaves::default();
        let mut save = |into, program, [opened, read, new]: [&str; 3]| {
            let mut buf = buffer(program, "", "", "");
            [buf.opened, buf.read, buf.text] = [opened, read, new].map(line);
            saves.saved(into, &buf, &line(read), "", &none);
        };
        save(Into::Page, 0, ["w2", "w2", "w5"]);
        let back = if holds { "w2 w5" } else { "w2" };
        save(
            Into::Slot { inode: 3 },
            u64::from(other),
            ["w2", "w5", back],
        );
        if third {
            save(Into::Slot { inode: 4 }, 2, ["w2", "w2", "w9"]);
        }
        if again {
            save(Into::Page, 0, ["w2", "w2", "w5"]);
        }
        let mut store = SimStore::default();
        let stands = if third { "w9" } else { "w2" };
        let block = Block::new_text(l2.clone(), page_id(), stands);
        store.mem.blocks.insert(l2.clone(), block);
        let found = saves.check(
            &BTreeSet::new(),
            &BTreeSet::new(),
            &store,
            &SimDisk::default(),
            &[],
            &none,
        );
        let form = (other, holds, third, again);
        if form == (false, false, false, false) {
            assert_eq!(found.map(|(.., used)| used.undone), Ok(1), "{form:?}");
        } else {
            let red = found.unwrap_err();
            let want = "O9: the last save of block:l2 typed {\"w5\"}";
            assert!(red.starts_with(want), "{form:?}: {red}");
        }
    }
}

/// OLDWINDOWNOID1987: program 1 saves w7 into its slot and into the page,
/// Holon takes it in, and the window of program 0 shows the line without its
/// id. The simulation makes only the first form.
#[test]
fn a_word_goes_under_an_old_window_only_when_holon_had_it_and_nobody_read_it() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum But {
        Nothing,
        /// The same window saves one more time.
        SavedTwice,
        /// The window saved its word into a slot before, and now the same text
        /// into the page.
        InASlotBefore,
        /// The same, but the save of the page is of another program.
        OfAnotherProgram,
        /// The page shows the word again, and a window with no line there takes
        /// it out.
        ShownAgain,
        NotInTheLastSync,
        NotInTheStore,
        NotInThePage,
        /// The window showed w7 at its last save.
        Read,
        /// A program saves w7 again after it.
        SavedLater,
        /// The window goes into a slot.
        IntoSlot,
    }
    // The window lacks this line of the page, so no line is known by its place.
    let page = |line: &str| format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n- w4 <<l2>>\n{line}");
    let window = |opened: &str, read: &str, new: &str| {
        let [opened, read, new] = [opened, read, new].map(|l| format!("- w1 <<l1>>\n{l}"));
        buffer(0, &opened, &read, &new)
    };
    let l3 = EntityUri::block("l3");
    let (bare, old, typed) = ("- w3\n", "- w3 <<l3>>\n", "- w7 <<l3>>\n");
    for but in [
        But::Nothing,
        But::SavedTwice,
        But::InASlotBefore,
        But::OfAnotherProgram,
        But::ShownAgain,
        But::NotInTheLastSync,
        But::NotInTheStore,
        But::NotInThePage,
        But::Read,
        But::SavedLater,
        But::IntoSlot,
    ] {
        let mut saves = LastSaves::default();
        let slot = Into::Slot { inode: 3 };
        direct_save(&mut saves, slot, old, old, typed);
        by_program(&mut saves, slot, 1);
        let stored = if but == But::NotInTheStore {
            "w5"
        } else {
            "w7"
        };
        let store = store_of_lines("page", &["w1", "w4", stored]);
        let line = |without: But| if but == without { old } else { typed };
        let step = in_step(&[page(line(But::NotInTheLastSync))], &store);
        let here = page(line(But::NotInThePage));
        let read = if but == But::Read { "- w7\n" } else { bare };
        let into = match but {
            But::IntoSlot => Into::Slot { inode: 5 },
            _ => Into::Page,
        };
        let mut save = |buf: &Buffer, into, here: &str| {
            let in_store = words_in("w1 w7");
            saves.saved_in_step(into, buf, here, "", &in_store, &step);
        };
        let mut new = window(bare, read, "- w8\n");
        if matches!(but, But::InASlotBefore | But::OfAnotherProgram) {
            save(&new, Into::Slot { inode: 5 }, "");
            new.read = new.text.clone();
            new.program = if but == But::OfAnotherProgram { 2 } else { 0 };
        }
        save(&new, into, &here);
        if but == But::ShownAgain {
            let text = "- w1 <<l1>>\n";
            let without_line = buffer(2, text, text, "- w5 <<l1>>\n");
            save(&without_line, Into::Page, &here);
        }
        if but == But::SavedTwice {
            save(
                &window(bare, "- w8\n", "- w9\n"),
                Into::Page,
                &page("- w8\n"),
            );
        }
        if but == But::SavedLater {
            // Program 2 types w7 on a line of its own.
            let later = window("", "", "- w7\n");
            save(&later, Into::Slot { inode: 7 }, &page(""));
        }
        let last = if but == But::SavedTwice { "w9" } else { "w8" };
        let store = store_of_lines("page", &["w1", "w4", last]);
        let found = saves.check_bare(
            &BTreeSet::new(),
            &BTreeSet::new(),
            &store,
            &SimDisk::default(),
            &[],
        );
        match but {
            But::Nothing | But::SavedTwice | But::InASlotBefore => {
                let words = BTreeSet::from(["w7".to_string(), last.to_string()]);
                assert_eq!(found, Ok((words, [0, 1, 0])), "{but:?}");
            }
            _ => assert!(
                found
                    .as_ref()
                    .is_err_and(|e| e.starts_with("O9: w7, typed in block:l3")),
                "{but:?}: {found:?}"
            ),
        }
    }
    // A window that had the id when it was opened knew the line.
    let step = InStep::from([(l3.clone(), BTreeSet::from(["w7".to_string()]))]);
    let gone = |opened| old_window_over(&window(opened, bare, "- w8\n"), &page(typed), &step);
    assert_eq!(gone(bare), BTreeSet::from([(l3, "w7".to_string())]));
    assert_eq!(gone(old), BTreeSet::new());
}

/// Program 1 has w3 in its slot, program 0 saves w2 beside it into the page on
/// a line without its id. Holon takes w2 in with a new line and has w4 there at
/// rest. The simulation makes only the forms of a person who types over w2.
#[test]
fn a_word_of_a_new_line_goes_only_when_a_person_types_over_it_in_holon() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum By {
        TypedOver,
        /// After it a save takes the word out of the file too.
        TypedOverThenOutOfTheFile,
        AnotherWordTypedOver,
        TakeIn,
        LineDeleted,
        TypedOverThenSavedAgain,
        /// After it a save changes another line only.
        TypedOverThenCarried,
        TypedOverThenItsLineChanged,
        TypedOverThenPastedAgain,
        /// After it a window without the id of the line saves it again.
        TypedOverThenIdNeverSeen,
        TypedOverThenIdTakenOff,
        BeforeItsFirstSave,
        Nobody,
    }
    let text = |line: &str| format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n{line}");
    let none = BTreeSet::new();
    for by in [
        By::TypedOver,
        By::TypedOverThenOutOfTheFile,
        By::AnotherWordTypedOver,
        By::TakeIn,
        By::LineDeleted,
        By::TypedOverThenSavedAgain,
        By::TypedOverThenCarried,
        By::TypedOverThenItsLineChanged,
        By::TypedOverThenPastedAgain,
        By::TypedOverThenIdNeverSeen,
        By::TypedOverThenIdTakenOff,
        By::BeforeItsFirstSave,
        By::Nobody,
    ] {
        let mut ledger = Ledger::default();
        let [first, word] = [(); 2].map(|_| ledger.type_word(Side::Editor, false));
        ledger.entered([&first]);
        if by == By::BeforeItsFirstSave {
            ledger.holon_typed_over([word.clone()]);
        }
        let mut file = text("");
        let mut save = |ledger: &mut Ledger, line: &str| {
            let new = text(line);
            ledger.save_begins();
            // The core was told last of a file with w2.
            let known = text("- w2\n");
            ledger.editor_saves(&file, &known, &file, &new, &none, &Saver::nobody());
            ledger.by = 0;
            file = new;
        };
        // This save is from before the typing, so it is no return of the word.
        save(&mut ledger, "- w2\n");
        match by {
            By::Nobody | By::BeforeItsFirstSave => {}
            By::AnotherWordTypedOver => ledger.holon_typed_over([first]),
            By::TakeIn => ledger.excuse([word], Why::OtherEditor),
            By::LineDeleted => ledger.holon_deleted([word]),
            _ => ledger.holon_typed_over([word]),
        }
        match by {
            By::TypedOverThenOutOfTheFile => save(&mut ledger, ""),
            By::TypedOverThenSavedAgain => {
                save(&mut ledger, "");
                save(&mut ledger, "- w2\n");
            }
            By::TypedOverThenCarried => save(&mut ledger, "- w2\n- more\n"),
            By::TypedOverThenItsLineChanged => save(&mut ledger, "- w2 more\n"),
            By::TypedOverThenPastedAgain => save(&mut ledger, "- w2\n- w2\n"),
            By::TypedOverThenIdNeverSeen | By::TypedOverThenIdTakenOff => {
                // Holon has written the id into the file.
                let (bare, with_id) = (text("- w2\n"), text("- w2 <<l9>>\n"));
                let saw_id = by == By::TypedOverThenIdTakenOff;
                let saver = Saver {
                    opened: if saw_id { &with_id } else { &bare },
                    ..Saver::nobody()
                };
                ledger.save_begins();
                ledger.editor_saves(&with_id, &with_id, &bare, &bare, &none, &saver);
                ledger.by = 0;
            }
            _ => {}
        }
        let mut saves = LastSaves::default();
        let slot = Into::Slot { inode: 3 };
        direct_save(
            &mut saves,
            slot,
            "- w9 <<l3>>\n",
            "- w9 <<l3>>\n",
            "- w3 <<l3>>\n",
        );
        by_program(&mut saves, slot, 1);
        let bare = buffer(
            0,
            "- w1 <<l1>>\n- w9\n",
            "- w1 <<l1>>\n- w9\n",
            "- w1 <<l1>>\n- w2\n",
        );
        saves.saved(Into::Page, &bare, "- w1 <<l1>>\n- w9 <<l3>>\n", "", &none);
        let store = store_of_lines("page", &["w1", "w4", "w3"]);
        let typed_over = ledger.typed_over_in_holon();
        let found = saves.check_bare(
            &BTreeSet::new(),
            &typed_over,
            &store,
            &SimDisk::default(),
            &[],
        );
        // The page has l3 at the place of the line without the id.
        let last = saves.check(
            &BTreeSet::new(),
            &typed_over,
            &store,
            &SimDisk::default(),
            &[],
            &none,
        );
        if matches!(
            by,
            By::TypedOver
                | By::TypedOverThenOutOfTheFile
                | By::TypedOverThenCarried
                | By::TypedOverThenIdNeverSeen
        ) {
            let words = BTreeSet::from(["w2".to_string(), "w3".to_string()]);
            assert_eq!(found, Ok((words, [0, 0, 1])), "{by:?}");
            assert_eq!(last.unwrap().3.typed_over, 1, "{by:?}");
            // The save came after the typing in Holon: it needs a copy.
            saves.typed_over_before(typed_over.clone());
            let (disk, nobody) = (SimDisk::default(), BTreeSet::new());
            let red = saves.check_bare(&nobody, &typed_over, &store, &disk, &[]);
            assert!(red.is_err_and(|e| e.starts_with("O9: w2, typed in block:l3")));
            let red = saves.check(&nobody, &typed_over, &store, &disk, &[], &none);
            assert!(red.is_err_and(|e| e.starts_with("O9: the last save of block:l3")));
        } else {
            let red = last.unwrap_err();
            let want = "O9: the last save of block:l3 typed {\"w2\"}";
            assert!(red.starts_with(want), "{by:?}: {red}");
            assert!(
                found
                    .as_ref()
                    .is_err_and(|e| e.starts_with("O9: w2, typed in block:l3")),
                "{by:?}: {found:?}"
            );
        }
    }
}
