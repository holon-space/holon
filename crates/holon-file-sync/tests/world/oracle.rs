//! The oracle. It knows each word the test typed and who took it away; it
//! reads the store, the disk and the notices, never a record of the core.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_api::EntityUri;
use holon_api::Value;
use holon_api::block::Block;
use holon_file_sync::notice::About;
use holon_file_sync::notice::Notice;
use holon_file_sync::notice::PageOfCopy;
use holon_file_sync::notice::What;
use holon_file_sync::record::Overruled;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::PageId;
use holon_org_format::org_props;

use super::disk::SimDisk;
use super::editors::page_lines;
use super::format::SHOWN;
use super::format::hidden;
use super::format::page_plain;
use super::format::read_outline;
use super::format::shown_part;
use super::format::shown_text;
use super::format::shown_title;
use super::quality::Found;
use super::quality::Quality;
use super::sides::Rows;
use super::store::SimStore;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Holon,
    Editor,
}

pub const OLD_TYPING: &str =
    "a program saves its old typing one more time, and Holon typed over it in the store";

pub const UNREADABLE_AS_OPENED: &str =
    "a word that was typed over is in an unreadable text, saved as opened";
pub const LATE_WORD_BACK: &str =
    "a program takes its late word back in the page before its slot is read";

pub const PUT_BACK_ELSEWHERE: &str = "a program cuts a line with a word that is away and pastes it at another place, before Holon looks";
pub const ID_TAKEN_OFF: &str =
    "a program takes only the id off a line with an old word, and Holon typed over the word";

pub const OWN_WRITE_DELETED: &str = "a program saves its old typing one more time, Holon deleted the line, and the write that the start found open had the word";

pub const OLD_WINDOW: &str = "a window that never read Holon's later word saved the old one again, and a notice names the line";

pub const UNDER_SYNCED: &str = "an old window saved a word again, without typing it, under a later word of Holon that the last sync had";

pub const IN_QUESTION: &str =
    "only the last sync has it, and the user is asked about the missing file";

/// Ends a red of O1: each lost word is [`Word::saved_over_newer`] or
/// [`Word::taken_out_again`].
pub const OLDER_SAVED_AGAIN: &str =
    "only words are lost that an old window saved again, under a newer word or a deletion";

/// Ends a red of O1: each lost word stands in the base of the records that a
/// crash put back, and in a copy whose notice says that the page has it.
pub const OLD_BASE_TOLD_AS_BOTH: &str =
    "only words are lost that older records had, and a copy for safety has them";

pub const BACK_AFTER_OLD_WINDOW: &str =
    "Holon brings a page back without a synced word that an old window saved over";

/// Why a word may be absent at rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Why {
    /// A person removed it from the text that held it.
    Removed,
    /// An editor saved a buffer older than Holon's write of the word, into a
    /// file without a stamp line.
    OldBuffer,
    /// An editor saved a buffer that never held the word of another editor.
    OtherEditor,
    /// Typed in Holon, on no disk at the end of the process.
    Crash,
    /// In the last sync of a page that Holon deleted, saved again by a program.
    LastSyncOfDeleted,
}

/// What happened to a word.
#[derive(Debug, Clone)]
enum Happened {
    /// It is in the store or in the file.
    Entered,
    /// A program saved its line as the file still had it.
    Carried,
    Gone(Why),
    /// The save of this program that took it away typed these words over it;
    /// `true`: into a slot.
    TakenBy(usize, BTreeSet<String>, bool),
    /// A program put it back into the file.
    PutBack,
    /// This program saves it from its text at the open, without a typed word on
    /// its line; `true`: the core read none of the words
    /// typed over it from a slot.
    SavedAsOpened(usize, bool),
    /// Holon brought its line back.
    Back {
        /// As the last sync has it, and no write without the line can come
        ///.
        as_synced: bool,
        /// The core read none of the words typed over it from a slot.
        unread: bool,
        /// See [`Word::replaced_in_page`].
        replaced: bool,
    },
    /// A write without its line came into the file after a bring-back as the
    /// last sync has the line.
    SyncedEnded,
    /// Holon typed over it while it stood in the store.
    TypedOver,
    /// Holon deleted its line while it stood in the store.
    Deleted,
}

#[derive(Debug, Clone)]
struct OldWindow {
    /// The ids of the lines of the word in the saved text.
    ids: BTreeSet<String>,
    /// The words that the window read.
    read: BTreeSet<String>,
    /// The last sync had a line of the word with a later word instead of it,
    /// which the window never read.
    synced: bool,
}

#[derive(Debug, Clone)]
pub struct Word {
    pub side: Side,
    /// In a field the format cannot show.
    pub hidden: bool,
    pub excused: Option<Why>,
    /// The places of the check that gave the excuse.
    given_at: BTreeSet<String>,
    /// Not in the world yet: in a buffer that was not saved, or of an edit
    /// that did not need it.
    pub pending: bool,
    /// The tick at which Holon's write put it in the file.
    pub on_disk_at: Option<u64>,
    pub typed_at: u64,
    /// Holon brought its line back.
    pub back: bool,
    /// A program brought it back into the file: it knew the word, so another
    /// save over it is one of two programs.
    pub by_editor: bool,
    /// Holon typed over it in the store, and nobody put it back since then.
    typed_over: bool,
    /// Holon deleted its line in the store, and nobody put it back since then.
    deleted: bool,
    /// The save that took it away last, its program, the words it typed over
    /// it, and whether it went into a slot.
    taken_by: Option<(u64, usize, BTreeSet<String>, bool)>,
    /// The excuse holds only while these words stand: another program saved
    /// the word again without typing it.
    pub kept_over: BTreeSet<String>,
    /// Holon had typed over it when a window saved it again as it opened it.
    old_window: Option<OldWindow>,
    /// Holon had typed over it when a window saved it again: the ids of its
    /// lines, and all words that this window had.
    over_newer: Option<[BTreeSet<String>; 2]>,
    /// The last save that took it away deleted its lines: the program and the
    /// ids of these lines.
    lines_deleted: Option<(usize, BTreeSet<String>)>,
    /// A person had deleted its lines in another program when a window saved
    /// them again with the text of its open: the ids of these lines.
    taken_out: Option<BTreeSet<String>>,
    /// What the state follows from, each with the number of its save.
    log: Vec<(u64, Happened)>,
}

impl Word {
    fn add(&mut self, by: u64, what: Happened) {
        self.log.push((by, what.clone()));
        match what {
            Happened::Entered | Happened::Carried => self.pending = false,
            Happened::Gone(why) => {
                self.excused.get_or_insert(why);
                self.kept_over.clear();
                // One save can give more than one excuse.
                self.taken_by.take_if(|(save, ..)| *save != by);
            }
            Happened::TakenBy(program, over, slot) => {
                self.taken_by = Some((by, program, over, slot));
            }
            Happened::SavedAsOpened(program, unread) if self.typed_over_by(program, unread) => {
                self.by_editor = true;
                self.kept_over = self.taken_by.clone().unwrap().2;
            }
            Happened::PutBack | Happened::SavedAsOpened(..) => {
                (self.excused, self.by_editor) = (None, true);
                (self.typed_over, self.deleted) = (false, false);
                (self.taken_by, self.kept_over) = (None, BTreeSet::new());
            }
            Happened::SyncedEnded => {
                let at = (self.log.iter()).rposition(|(_, h)| {
                    matches!(
                        h,
                        Happened::Back {
                            as_synced: true,
                            ..
                        }
                    )
                });
                let quiet = |(_, h): &(u64, Happened)| {
                    matches!(
                        h,
                        Happened::Entered | Happened::Carried | Happened::SyncedEnded
                    )
                };
                if self.kept_over.is_empty()
                    && at.is_some_and(|at| self.log[at + 1..].iter().all(quiet))
                {
                    self.excused = None;
                }
            }
            Happened::TypedOver => {
                self.excused.get_or_insert(Why::Removed);
                self.typed_over = true;
                (self.taken_by, self.kept_over) = (None, BTreeSet::new());
            }
            Happened::Deleted => {
                self.excused.get_or_insert(Why::Removed);
                self.deleted = true;
                self.kept_over.clear();
            }
            Happened::Back { unread, .. } if self.late_over(unread) => {
                self.kept_over = self.taken_by.clone().unwrap().2;
                (self.pending, self.side) = (false, Side::Holon);
                (self.back, self.by_editor) = (true, false);
                (self.typed_over, self.deleted) = (false, false);
            }
            Happened::Back { replaced, .. } => {
                let removed = self.removed_by_a_program(true);
                // A crash before the save takes it away like each word of
                // Holon.
                (self.pending, self.excused, self.side) = (false, removed, Side::Holon);
                (self.back, self.by_editor) = (true, false);
                (self.typed_over, self.deleted) = (false, false);
                self.taken_by.take_if(|_| !replaced);
                self.kept_over = BTreeSet::new();
            }
        }
    }

    /// A person who saw it typed other words over it in the page, and `file`
    /// still shows them: a page that Holon brings back does not ask for it.
    fn replaced_in_page(&self, file: &BTreeSet<String>) -> bool {
        let shown = |(_, _, over, slot): &(u64, usize, BTreeSet<String>, bool)| {
            !slot && !over.is_empty() && over.is_subset(file)
        };
        self.taken_by.as_ref().is_some_and(shown)
            && self.removed_by_a_program(false) == Some(Why::Removed)
    }

    /// OLDWINDOWWORD1987: a window that never read the later word of Holon
    /// saved this one again, the later word stands on both sides, and a notice
    /// about the line says so.
    fn overruled_old(
        &self,
        notices: &[Notice],
        lines: &[(EntityUri, BTreeSet<String>)],
        in_file: &BTreeSet<String>,
    ) -> bool {
        let Some(OldWindow { ids, read, .. }) = &self.old_window else {
            return false;
        };
        let what = What::Overruled(Overruled::OldText);
        let told = |id: &EntityUri| {
            (notices.iter()).any(|n| n.what == what && n.about == About::Line(id.clone()))
        };
        lines.iter().any(|(id, now)| {
            ids.contains(id.id()) && told(id) && !now.is_subset(read) && now.is_subset(in_file)
        })
    }

    /// A window that never read the later word of Holon saved this one again
    /// without typing it, the last sync had the later word, and that one or a
    /// still later one stands.
    fn under_a_synced_word(
        &self,
        lines: &[(EntityUri, BTreeSet<String>)],
        in_file: &BTreeSet<String>,
    ) -> bool {
        let later = |of: &OldWindow, (id, now): &(EntityUri, BTreeSet<String>)| {
            of.synced
                && of.ids.contains(id.id())
                && now.is_subset(in_file)
                && !now.is_subset(&of.read)
        };
        (self.old_window.as_ref()).is_some_and(|of| lines.iter().any(|line| later(of, line)))
    }

    /// A window that never had the later word of Holon saved this one again,
    /// and that one or a still later one stands on the line on both sides.
    fn saved_over_newer(
        &self,
        store: &[(EntityUri, BTreeSet<String>)],
        in_file: &BTreeSet<String>,
    ) -> bool {
        self.over_newer.as_ref().is_some_and(|[ids, had]| {
            store.iter().any(|(id, now)| {
                ids.contains(id.id()) && now.is_subset(in_file) && !now.is_subset(had)
            })
        })
    }

    /// A person took its lines out in another program, an old window saved them
    /// again, and none of them stands.
    fn taken_out_again(&self, store: &[(EntityUri, BTreeSet<String>)]) -> bool {
        (self.taken_out.as_ref())
            .is_some_and(|ids| !store.iter().any(|(id, _)| ids.contains(id.id())))
    }

    /// A program whose person saw the word took it out of the file, and no save
    /// or write put it back since then. `unseen`: also a save over the page
    /// from a window that never read the word (#2082), with its own reason.
    fn removed_by_a_program(&self, unseen: bool) -> Option<Why> {
        let mut returned = false;
        self.log.iter().fold(None, |removed, (_, h)| {
            // Holon's own bring-back enters the word right behind itself.
            let own = std::mem::replace(
                &mut returned,
                matches!(
                    h,
                    Happened::Back {
                        as_synced: true,
                        ..
                    } | Happened::Back { replaced: true, .. }
                ),
            );
            match h {
                Happened::Gone(Why::Removed) => Some(Why::Removed),
                Happened::TakenBy(_, _, slot) if unseen && !slot => {
                    removed.or(Some(Why::OldBuffer))
                }
                Happened::Entered if own => removed,
                Happened::Entered
                | Happened::Carried
                | Happened::PutBack
                | Happened::SavedAsOpened(..)
                | Happened::SyncedEnded
                | Happened::Back {
                    as_synced: false,
                    replaced: false,
                    ..
                } => None,
                Happened::Gone(_)
                | Happened::Back { .. }
                | Happened::TakenBy(..)
                | Happened::TypedOver
                | Happened::Deleted => removed,
            }
        })
    }

    /// Another program took it away by typing over it, or `program` did, late
    /// into a slot that the core had not read.
    fn typed_over_by(&self, program: usize, unread: bool) -> bool {
        let over = |(_, by, over, slot): &(u64, usize, BTreeSet<String>, bool)| {
            !over.is_empty() && (*by != program || *slot && unread)
        };
        self.excused.is_some() && self.taken_by.as_ref().is_some_and(over)
    }

    /// A program took it away by typing over it late into a slot that the core
    /// had not read.
    fn late_over(&self, unread: bool) -> bool {
        let over = |(_, _, over, slot): &(u64, usize, BTreeSet<String>, bool)| {
            !over.is_empty() && *slot && unread
        };
        self.excused.is_some() && self.taken_by.as_ref().is_some_and(over)
    }

    /// Away at rest by an excuse: `stands` says which words are there.
    pub fn away(&self, stands: impl Fn(&String) -> bool) -> bool {
        self.excused.is_some() && self.kept_over.iter().all(stands)
    }

    /// `before` was away whatever stands, and since then it is away only while
    /// other words stand.
    pub fn away_only_beside_since(&self, before: &Word) -> bool {
        let for_good = before.excused.is_some() && before.kept_over.is_empty();
        planted_faults::fault!(
            "holon-file-sync::judge-a-word-taken-out-of-a-deleted-file-needs-the-word-beside-it",
            for_good && self.excused.is_some() && !self.kept_over.is_empty(),
            false
        )
    }

    /// A person typed over it in Holon while it stood in the store, and nobody
    /// saved it or brought it back after that. A later save that takes it out
    /// of a file, or that leaves its line as the file has it, changes nothing.
    fn typed_over_last(&self) -> bool {
        let later = |(_, h): &&(u64, Happened)| {
            !matches!(
                h,
                Happened::Carried
                    | Happened::Gone(_)
                    | Happened::TakenBy(..)
                    | Happened::SyncedEnded
            )
        };
        let last = self.log.iter().rev().find(later);
        last.is_some_and(|(_, h)| matches!(h, Happened::TypedOver))
    }

    fn take_back(&mut self, save: u64) {
        if self.log.iter().all(|(by, _)| *by != save) {
            return;
        }
        (self.pending, self.excused) = (true, None);
        (self.by_editor, self.typed_over, self.deleted) = (false, false, false);
        (self.taken_by, self.kept_over) = (None, BTreeSet::new());
        for (by, what) in std::mem::take(&mut self.log) {
            if by != save {
                self.add(by, what);
            }
        }
    }
}

type LineValue = (String, String);

/// What saves of windows took out of the page file, where the window is older
/// than Holon's last write of that line (#2082).
#[derive(Debug, Default)]
pub struct WindowTookAway {
    /// The lines of the file at the last look.
    seen: BTreeSet<LineValue>,
    /// Those that came without a save of a person, and when.
    by_holon: BTreeMap<LineValue, u64>,
    /// The lines of the saves since the last look.
    saved: BTreeSet<LineValue>,
    words: BTreeSet<String>,
    lines: BTreeSet<LineValue>,
}

impl WindowTookAway {
    fn saw_file(&mut self, text: &str, tick: u64) {
        let now = super::format::line_values(text);
        self.by_holon.retain(|line, _| now.contains(line));
        for line in now
            .difference(&self.seen)
            .filter(|line| !self.saved.contains(line))
        {
            self.by_holon.insert(line.clone(), tick);
        }
        self.saved.clear();
        // What is in the file again is not away because of the window.
        let words = words_in(text);
        self.words.retain(|word| !words.contains(word));
        self.lines.retain(|line| !now.contains(line));
        self.seen = now;
    }

    /// A window that read `read`, at `opened_at` or later, saves `text` over
    /// `file`.
    pub fn saves(&mut self, file: &str, read: &str, text: &str, opened_at: u64) {
        let [file, read, saved] = [file, read, text].map(super::format::line_values);
        let kept = words_in(text);
        for line in file
            .iter()
            .filter(|line| !read.contains(line) && !saved.contains(line))
        {
            if self.by_holon.get(line).is_some_and(|at| *at > opened_at) {
                self.words
                    .extend(words_in(&line.1).difference(&kept).cloned());
                self.lines.insert(line.clone());
            }
        }
        self.saved.extend(saved);
    }

    /// The second half of a save writes `text`.
    pub fn second_half(&mut self, text: &str) {
        self.saved.extend(super::format::line_values(text));
    }

    /// The words, and the names of the lines, that are away since then.
    pub fn away(&self) -> BTreeSet<String> {
        let names = self.lines.iter().map(|(name, _)| name.clone());
        self.words.iter().cloned().chain(names).collect()
    }
}

/// All cases, not a PBT: who wrote the line last, whether the window read it,
/// whether its text has it, and whether it came back.
#[test]
fn a_window_is_old_only_for_a_line_that_holon_wrote_after_it_and_that_it_never_read() {
    super::format::use_org(false);
    let (one, two) = ("- w1 <<l1>>\n", "- w2 <<l1>>\n");
    for bits in 0..32 {
        let [person, open_later, has_read, keeps, back] = [1, 2, 4, 8, 16].map(|b| bits & b != 0);
        let mut old = WindowTookAway::default();
        old.saw_file(one, 1);
        if person {
            old.saves(one, one, two, 1);
        }
        old.saw_file(two, 3);
        let read = if has_read { two } else { one };
        old.saves(
            two,
            read,
            if keeps { two } else { one },
            if open_later { 4 } else { 2 },
        );
        if back {
            old.saw_file(two, 5);
        }
        let away = !(person || open_later || has_read || keeps || back);
        let want: &[&str] = if away { &["<<l1>>", "w2"] } else { &[] };
        assert_eq!(Vec::from_iter(old.away()), want, "{bits}");
    }
}

#[derive(Debug, Default)]
pub struct Ledger {
    pub words: BTreeMap<String, Word>,
    pub tick: u64,
    pub old_window: WindowTookAway,
    next: u64,
    saves: u64,
    /// The number of the save that runs, 0 beside each save.
    pub by: u64,
    /// How many more times than once a person put a word into the page (a
    /// pasted copy of its line).
    pub copies: BTreeMap<String, usize>,
    /// Holon words that a save took out of the file before the core was told
    /// that they stood there.
    pub not_told: u64,
    /// Holon words that a program brought back into the file, and that a save
    /// of another one took out before the core was told.
    pub two_programs: u64,
    /// Words that stay away when Holon brings the page back, because an old
    /// window that never read them had saved over them.
    pub back_after_old_window: u64,
    /// Words of a program that Holon typed over in the store, and that the
    /// program saved one more time from its typing before that.
    pub old_typing: u64,
    /// Words that stood in the page of the store until Holon typed over them or
    /// deleted their line.
    pub holon_took_out: BTreeSet<String>,
    /// The same, but Holon deleted the line, and the core takes the word for
    /// its own write that the start found open.
    pub own_write_deleted: u64,
    /// Words that a program saved from its open after its late save over them
    /// into a slot that the core had not read.
    pub late_word_back: u64,
    /// Words that somebody typed over, and that a program saved again in a text
    /// as it had opened it and that nobody can read.
    pub unreadable_as_opened: u64,
    /// Words that Holon typed over, and that a program saved from its open in
    /// a line without the id that the line had there.
    pub id_taken_off: u64,
    /// Words that were away, in a line that a program cut and pasted at another
    /// place before Holon looked.
    pub put_back_elsewhere: u64,
    /// The ids of the lines that Holon deleted and did not bring back.
    pub deleted_lines: BTreeSet<String>,
    /// Words that stood more often than allowed at an earlier rest, as a
    /// quality result: how many times more.
    pub twice_known: BTreeMap<String, usize>,
    /// The words of the last sync of a page whose question about its missing
    /// file stands: the answer gives them back.
    pub in_question: BTreeSet<String>,
    /// The words of the last sync in the records that each crash put back,
    /// until the next rest.
    pub old_base: BTreeSet<String>,
    /// The words in the standing copies for safety whose notice the user
    /// closed.
    pub closed_for_safety: BTreeSet<String>,
    /// The words that were absent at a rest by an excuse alone, and which.
    pub absent_by: BTreeMap<String, String>,
}

/// Who saves: the program, the text it read at its open and when, whether the
/// save goes into a slot, and the words that the core read from slots so far.
#[derive(Clone, Copy)]
pub struct Saver<'a> {
    pub program: usize,
    pub opened: &'a str,
    pub opened_at: u64,
    pub slot: bool,
    pub slot_reads: &'a BTreeSet<String>,
    /// The text of the last sync, where a person deleted the file and the core
    /// compares with it.
    pub base: &'a str,
}

impl Saver<'_> {
    pub fn nobody() -> Saver<'static> {
        static NONE: BTreeSet<String> = BTreeSet::new();
        Saver {
            base: "",
            program: 0,
            opened: "",
            opened_at: 0,
            slot: false,
            slot_reads: &NONE,
        }
    }
}

/// The words of a line, text and shown field.
fn line_words(line: &super::format::OutlineLine) -> BTreeSet<String> {
    words_of_line(&line.text, line.shown.as_deref())
}

fn ids_with(word: &str, text: &str) -> BTreeSet<String> {
    let lines = read_outline(text).map(|o| o.lines).unwrap_or_default();
    let with = lines.into_iter().filter(|l| line_words(l).contains(word));
    with.filter_map(|l| l.id).collect()
}

fn line_ids(text: &str) -> BTreeSet<String> {
    let lines = read_outline(text).map(|o| o.lines).unwrap_or_default();
    lines.into_iter().filter_map(|l| l.id).collect()
}

/// The lines of `saved` with `word` are lines of `ids`, each with the same text
/// and value as in `opened`.
fn same_lines(word: &str, ids: &BTreeSet<String>, opened: &str, saved: &str) -> bool {
    let (Ok(opened), Ok(saved)) = (read_outline(opened), read_outline(saved)) else {
        return false;
    };
    let with = saved.lines.iter().filter(|l| line_words(l).contains(word));
    let mut lines = with.peekable();
    lines.peek().is_some()
        && lines.all(|l| {
            l.id.as_ref().is_some_and(|id| ids.contains(id))
                && (opened.lines.iter())
                    .any(|o| (&o.id, &o.text, &o.shown) == (&l.id, &l.text, &l.shown))
        })
}

/// `text` has one of the lines `ids` without `word`, and with a word that is
/// not in `read`.
fn typed_over_in(word: &str, ids: &BTreeSet<String>, text: &str, read: &BTreeSet<String>) -> bool {
    let lines = read_outline(text).map(|o| o.lines).unwrap_or_default();
    let mut of_word = lines
        .iter()
        .filter(|l| l.id.as_ref().is_some_and(|id| ids.contains(id)));
    of_word.any(|l| {
        let words = line_words(l);
        !words.contains(word) && !words.is_subset(read)
    })
}

/// Each line of `saved` with `word` has an id, and has no word that the line
/// with this id lacked in `opened`: the program typed nothing there that it
/// still holds. A text that nobody can read is the whole text of the open.
pub fn as_opened(word: &str, opened: &str, saved: &str) -> bool {
    let (Ok(opened), Ok(saved)) = (read_outline(opened), read_outline(saved)) else {
        return planted_faults::fault!(
            "holon-file-sync::judge-an-unreadable-text-saved-as-opened-is-typed-again",
            opened == saved,
            false
        );
    };
    let mut lines = saved
        .lines
        .iter()
        .filter(|l| line_words(l).contains(word))
        .peekable();
    let at_open = |id: &String| opened.lines.iter().find(|o| o.id.as_ref() == Some(id));
    lines.peek().is_some()
        && lines.all(|l| {
            l.id.as_ref()
                .and_then(at_open)
                .is_some_and(|o| line_words(l).is_subset(&line_words(o)))
        })
}

/// Each line of `saved` with `word` has no id and is a line of `opened`, with
/// the same text and value, whose id `saved` has no more. Each id counts once,
/// and only while Holon has its line (OLDWORDNOID1987).
fn id_taken_off(word: &str, opened: &str, saved: &str, deleted: &BTreeSet<String>) -> bool {
    let (Ok(opened), Ok(saved)) = (read_outline(opened), read_outline(saved)) else {
        return false;
    };
    let gone = |l: &&super::format::OutlineLine| {
        l.id.as_ref().is_some_and(|id| !deleted.contains(id))
            && saved.lines.iter().all(|s| s.id != l.id)
    };
    let gone: Vec<_> = opened.lines.iter().filter(gone).collect();
    let with_word = |l: &&super::format::OutlineLine| line_words(l).contains(word);
    let bare: Vec<_> = saved.lines.iter().filter(with_word).collect();
    let as_often = |l: &&super::format::OutlineLine| {
        let same = |o: &&&super::format::OutlineLine| (&o.text, &o.shown) == (&l.text, &l.shown);
        l.id.is_none() && bare.iter().filter(same).count() <= gone.iter().filter(same).count()
    };
    !bare.is_empty() && bare.iter().all(as_often)
}

/// `saved` has `word` in the same lines as `file`, each one as it was there. Of
/// an id that `opened` lacks the program knows nothing.
fn carried(word: &str, file: &str, opened: &str, saved: &str) -> bool {
    let (Ok(mut file), Ok(opened), Ok(saved)) = (
        read_outline(file),
        read_outline(opened),
        read_outline(saved),
    ) else {
        return false;
    };
    let known = |id: &Option<String>| opened.lines.iter().chain(&saved.lines).any(|l| l.id == *id);
    for line in &mut file.lines {
        line.id.take_if(|id| !known(&Some(id.clone())));
    }
    let with_word = |l: &&super::format::OutlineLine| line_words(l).contains(word);
    let lines: Vec<_> = saved.lines.iter().filter(with_word).collect();
    !lines.is_empty() && file.lines.iter().filter(with_word).eq(lines)
}

/// `saved` has `word` in the lines with the ids, texts and values of `seen`, at
/// any place: a cut and paste types nothing.
fn same_lines_elsewhere(word: &str, seen: &str, saved: &str) -> bool {
    let lines = |text: &str| -> Option<BTreeSet<(String, String, Option<String>)>> {
        let lines = read_outline(text).ok()?.lines.into_iter();
        let with_word = lines.filter(|l| line_words(l).contains(word));
        with_word.map(|l| Some((l.id?, l.text, l.shown))).collect()
    };
    planted_faults::fault!(
        "holon-file-sync::judge-a-line-pasted-at-another-place-is-typed-again",
        lines(saved).is_some_and(|now| !now.is_empty() && Some(now) == lines(seen)),
        false
    )
}

/// The words that a save typed over `word`: the new ones of the lines of
/// `saved` with the id of its line in `file`, or without an id.
fn typed_over_it(
    word: &str,
    file: &str,
    saved: &str,
    in_file: &BTreeSet<String>,
    known: &BTreeSet<String>,
) -> BTreeSet<String> {
    let (Ok(file), Ok(saved)) = (read_outline(file), read_outline(saved)) else {
        return BTreeSet::new();
    };
    let ids: Vec<&Option<String>> = file
        .lines
        .iter()
        .filter(|l| line_words(l).contains(word))
        .map(|l| &l.id)
        .collect();
    let of_it = |l: &&super::format::OutlineLine| l.id.is_none() || ids.contains(&&l.id);
    let new = |w: &String| !in_file.contains(w) && !known.contains(w);
    saved
        .lines
        .iter()
        .filter(of_it)
        .flat_map(line_words)
        .filter(new)
        .collect()
}

pub fn words_in(text: &str) -> BTreeSet<String> {
    word_list(text).into_iter().collect()
}

/// What a pasted copy of a line took over from it.
#[derive(Debug, Clone, Default)]
struct Copied {
    /// Of the text, with the marks in it.
    text: BTreeSet<String>,
    /// Of the field that the line shows.
    shown: BTreeSet<String>,
}

thread_local! {
    /// By the word typed into a pasted copy. One case runs on one thread.
    static COPIED: RefCell<BTreeMap<String, Copied>> = const { RefCell::new(BTreeMap::new()) };
}

pub fn forget_copies() {
    COPIED.take();
}

/// `word` is typed into a pasted copy: it marks these words as copied.
pub fn mark_copy(word: &str, text: &str, shown: Option<&str>) {
    let words = |t: &str| typed_words(t).into_iter().collect();
    let copied = Copied {
        text: words(text),
        shown: shown.map(words).unwrap_or_default(),
    };
    COPIED.with_borrow_mut(|all| all.insert(word.to_string(), copied));
}

/// `word` is typed over the text `old` of a line that keeps its field `shown`:
/// it marks what the marks in `old` said of the field.
pub fn keep_mark(word: &str, old: &str, shown: Option<&str>) {
    let kept: BTreeSet<String> = COPIED.with_borrow(|all| {
        let marks = typed_words(old);
        let copied = marks.iter().filter_map(|mark| all.get(mark));
        let copied: BTreeSet<&String> = copied.flat_map(|c| &c.shown).collect();
        let shown = shown.map(typed_words).unwrap_or_default();
        shown.into_iter().filter(|w| copied.contains(w)).collect()
    });
    if !kept.is_empty() {
        let copied = Copied {
            shown: kept,
            ..Copied::default()
        };
        COPIED.with_borrow_mut(|all| all.insert(word.to_string(), copied));
    }
}

/// The words of one line without the ones that its marks copied: these stand
/// on another line, or nowhere.
fn own_words(mut words: Vec<String>) -> Vec<String> {
    COPIED.with_borrow(|all| {
        let marks: Vec<&Copied> = words.iter().filter_map(|w| all.get(w)).collect();
        words.retain(|w| !(marks.iter()).any(|c| c.text.contains(w) || c.shown.contains(w)));
    });
    words
}

/// A pasted copy has each word of the text that it copied: an edit takes the
/// whole text of a line or adds to it.
fn check_whole_copy(line: &str) -> Result<(), String> {
    let words = typed_words(line);
    COPIED.with_borrow(|all| {
        for mark in &words {
            let copied = all.get(mark).map(|c| &c.text);
            if let Some(lost) = copied.into_iter().flatten().find(|w| !words.contains(w)) {
                return Err(format!(
                    "O1: {lost} is lost in the copy that {mark} marks: {line:?}"
                ));
            }
        }
        Ok(())
    })
}

pub fn typed_words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| t.len() > 1 && t.starts_with('w') && t[1..].bytes().all(|b| b.is_ascii_digit()))
        .map(str::to_string)
        .collect()
}

/// The lines of a text, each with the drawer below it.
fn with_drawers(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        match out.last_mut() {
            Some(last) if line.trim_start().starts_with(':') => {
                last.push('\n');
                last.push_str(line);
            }
            _ => out.push(line.to_string()),
        }
    }
    out
}

/// Every typed word in a text, as often as it stands there; of a pasted copy
/// only the words typed into it.
pub fn word_list(text: &str) -> Vec<String> {
    let lines = with_drawers(text).into_iter();
    lines.flat_map(|l| own_words(typed_words(&l))).collect()
}

/// The words of a line, text and shown field, as [`word_list`] counts them.
pub fn words_of_line(text: &str, shown: Option<&str>) -> BTreeSet<String> {
    let shown = shown.map(typed_words).unwrap_or_default();
    let words = typed_words(text).into_iter().chain(shown).collect();
    own_words(words).into_iter().collect()
}

/// The words of the page in the store, text and every field, as often as
/// they stand there.
pub fn store_word_list(store: &SimStore, page: &PageId) -> Vec<String> {
    let mut out = Vec::new();
    if !store.mem.is_live(page) {
        return out;
    }
    for stored in store.mem.subtree(page) {
        out.extend(block_words(&stored.block));
    }
    out
}

/// The properties that hold only the form of the org text do not count.
pub fn block_words(block: &Block) -> Vec<String> {
    let mut out = typed_words(&block.content);
    for (key, value) in &block.properties {
        if org_props::PARSER_CARRIERS.contains(&key.as_str()) {
            continue;
        }
        if let Value::String(text) = value {
            out.extend(typed_words(text));
        }
    }
    own_words(out)
}

pub fn store_words(store: &SimStore, page: &PageId) -> BTreeSet<String> {
    store_word_list(store, page).into_iter().collect()
}

/// The words in the kept copies that a notice names, and in `told`, the ones
/// that a notice of an earlier run named. Not of a copy for safety: its notice
/// says that the page has them.
pub fn copied_words(
    disk: &SimDisk,
    notices: &[Notice],
    told: &BTreeSet<String>,
) -> BTreeSet<String> {
    let before = told.iter().filter_map(|at| disk.text(at).map(words_in));
    notices
        .iter()
        .flat_map(|n| match &n.what {
            What::KeptCopy { at, page, .. } if !matches!(page, Some(PageOfCopy::HasBoth(_))) => {
                std::slice::from_ref(at)
            }
            What::GoneAtStart { copies } => copies,
            _ => &[],
        })
        .filter_map(|at| disk.text(at.as_str()).map(words_in))
        .chain(before)
        .flatten()
        .collect()
}

/// The words in the standing copies for safety. Only for a check after
/// [`Ledger::check_no_loss`], which proves that no wanted word stands only
/// there.
pub fn words_for_safety(disk: &SimDisk, notices: &[Notice]) -> BTreeSet<String> {
    let texts = notices.iter().filter_map(|n| match &n.what {
        What::KeptCopy {
            at,
            page: Some(PageOfCopy::HasBoth(_)),
            ..
        } => disk.text(at.as_str()),
        _ => None,
    });
    texts.flat_map(words_in).collect()
}

impl Ledger {
    /// A crash put older records back, with these words of the last sync.
    pub fn records_went_back(&mut self, words: impl IntoIterator<Item = String>) {
        self.old_base.extend(words);
    }

    pub fn type_word(&mut self, side: Side, hidden: bool) -> String {
        self.next += 1;
        let word = format!("w{}", self.next);
        self.words.insert(
            word.clone(),
            Word {
                side,
                hidden,
                excused: None,
                given_at: BTreeSet::new(),
                pending: true,
                on_disk_at: None,
                typed_at: self.tick,
                back: false,
                by_editor: false,
                typed_over: false,
                deleted: false,
                taken_by: None,
                kept_over: BTreeSet::new(),
                old_window: None,
                over_newer: None,
                lines_deleted: None,
                taken_out: None,
                log: Vec::new(),
            },
        );
        word
    }

    /// What follows is the work of one save, until `by` is 0 again.
    pub fn save_begins(&mut self) {
        self.saves += 1;
        self.by = self.saves;
    }

    /// The text of this save never came into the page.
    pub fn take_back(&mut self, save: u64) {
        for word in self.words.values_mut() {
            word.take_back(save);
        }
    }

    /// These words are in the store or in the file from now on.
    pub fn entered<'w>(&mut self, words: impl IntoIterator<Item = &'w String>) {
        for word in words {
            let w = self.words.get_mut(word).expect("a typed word");
            w.add(self.by, Happened::Entered);
        }
    }

    #[track_caller]
    pub fn excuse(&mut self, words: impl IntoIterator<Item = String>, why: Why) {
        let at = std::panic::Location::caller();
        let file = at.file().rsplit('/').next().unwrap();
        for word in words {
            if let Some(w) = self.words.get_mut(&word) {
                if w.excused.is_none() {
                    w.given_at.clear();
                }
                w.given_at.insert(format!("{why:?} {file}:{}", at.line()));
                w.add(self.by, Happened::Gone(why));
            }
        }
    }

    /// A write without the line of these words came into the file.
    pub fn synced_ended(&mut self, words: impl IntoIterator<Item = String>) {
        for word in words {
            if let Some(w) = self.words.get_mut(&word) {
                w.add(self.by, Happened::SyncedEnded);
            }
        }
    }

    /// Holon types over these words of the store.
    pub fn holon_typed_over(&mut self, words: impl IntoIterator<Item = String>) {
        for word in words {
            if let Some(w) = self.words.get_mut(&word) {
                w.add(self.by, Happened::TypedOver);
            }
        }
    }

    /// A person who saw the word took it out of the file, and nobody put it
    /// back.
    pub fn a_person_took_out(&self, word: &str) -> bool {
        let word = self.words.get(word);
        word.is_some_and(|w| w.removed_by_a_program(false) == Some(Why::Removed))
    }

    /// The words of [`Word::typed_over_last`].
    pub fn typed_over_in_holon(&self) -> BTreeSet<String> {
        let over = self.words.iter().filter(|(_, w)| w.typed_over_last());
        over.map(|(word, _)| word.clone()).collect()
    }

    /// Holon deletes the lines with these words of the store.
    pub fn holon_deleted(&mut self, words: impl IntoIterator<Item = String>) {
        for word in words {
            if let Some(w) = self.words.get_mut(&word) {
                w.add(self.by, Happened::Deleted);
            }
        }
    }

    /// After each step: which Holon words the file shows now.
    pub fn saw_file(&mut self, file_text: &str) {
        self.tick += 1;
        self.old_window.saw_file(file_text, self.tick);
        for word in words_in(file_text) {
            if let Some(w) = self.words.get_mut(&word)
                && w.side == Side::Holon
                && w.on_disk_at.is_none()
            {
                w.on_disk_at = Some(self.tick);
            }
        }
    }

    /// An editor saves `saved` over `file`, from a buffer that read `held` at
    /// `opened_at`. `known`: the text of the file that the core was told last.
    /// A Holon word that it lacks is not excused: to the core the save is no
    /// removal of it. `own_write`: the words that the store lacks, of the write
    /// that the last start found open.
    pub fn editor_saves(
        &mut self,
        file: &str,
        known: &str,
        held: &str,
        saved: &str,
        own_write: &BTreeSet<String>,
        saver: &Saver,
    ) {
        let Saver {
            program,
            opened,
            opened_at,
            slot,
            slot_reads,
            base,
        } = *saver;
        let (file_text, saved_text, known_text) = (file, saved, known);
        let (held, saved) = (words_in(held), words_in(saved));
        let (file, known) = (words_in(file), words_in(known));
        for word in &saved {
            if let Some(w) = self.words.get_mut(word) {
                let removed = w.removed_by_a_program(false).is_some();
                let untold = !slot && removed && !w.typed_over && !w.deleted;
                let carried = carried(word, file_text, opened, saved_text);
                // A slot that keeps its word puts nothing back into the page.
                let no_news = planted_faults::fault!(
                    "holon-file-sync::world-a-slot-that-keeps-a-word-puts-it-back",
                    carried && slot && !w.pending,
                    false
                );
                if !no_news {
                    let what = if carried {
                        Happened::Carried
                    } else {
                        Happened::Entered
                    };
                    w.add(self.by, what);
                }
                // `untold`: the core does not know that the page lacked the
                // word.
                if file.contains(word) || known.contains(word) && !untold {
                    continue;
                }
                // The person typed it after the open and before the last save,
                // so they never read the newer text of Holon.
                let old_typing = w.typed_at > opened_at && held.contains(word);
                let had = || held.union(&saved).cloned().collect();
                w.over_newer = (w.typed_over).then(|| [ids_with(word, saved_text), had()]);
                let deleted = w.excused == Some(Why::Removed)
                    && (w.taken_by.as_ref())
                        .is_some_and(|(_, _, over, slot)| over.is_empty() && !slot);
                w.taken_out = (w.lines_deleted.as_ref())
                    .filter(|(by, ids)| {
                        deleted && *by != program && same_lines(word, ids, opened, saved_text)
                    })
                    .map(|(_, ids)| ids.clone());
                if w.side == Side::Editor && w.typed_over && old_typing {
                    self.old_typing += 1;
                } else if w.side == Side::Editor
                    && w.deleted
                    && old_typing
                    && own_write.contains(word)
                {
                    self.own_write_deleted += 1;
                } else if w.excused.is_some()
                    && w.typed_over
                    && id_taken_off(word, opened, saved_text, &self.deleted_lines)
                {
                    self.id_taken_off += 1;
                } else if as_opened(word, opened, saved_text) {
                    w.old_window = (w.typed_over).then(|| {
                        let ids = ids_with(word, saved_text);
                        OldWindow {
                            synced: typed_over_in(word, &ids, known_text, &held)
                                || typed_over_in(word, &ids, base, &held),
                            ids,
                            read: held.clone(),
                        }
                    });
                    let unread = (w.taken_by.as_ref()).is_some_and(|t| t.2.is_disjoint(slot_reads));
                    w.add(self.by, Happened::SavedAsOpened(program, unread));
                    let own = w.taken_by.as_ref().is_some_and(|t| t.1 == program);
                    self.late_word_back += u64::from(own && !w.kept_over.is_empty());
                    self.unreadable_as_opened +=
                        u64::from(!w.kept_over.is_empty() && read_outline(saved_text).is_err());
                } else {
                    // The person puts back a word that somebody took away.
                    w.old_window = None;
                    w.add(self.by, Happened::PutBack);
                }
            }
        }
        for word in file.difference(&saved) {
            let Some(w) = self.words.get(word) else {
                continue;
            };
            let why = if held.contains(word) {
                Why::Removed
            } else if w.side == Side::Holon && !known.contains(word) {
                if !w.by_editor {
                    self.not_told += u64::from(w.excused.is_none());
                    continue;
                }
                self.two_programs += 1;
                Why::OtherEditor
            } else if w.side == Side::Holon && w.on_disk_at.is_some_and(|t| t > opened_at) {
                Why::OldBuffer
            } else {
                Why::OtherEditor
            };
            self.excuse([word.clone()], why);
            let over = typed_over_it(word, file_text, saved_text, &file, &known);
            let ids = ids_with(word, file_text);
            let deleted = !ids.is_empty() && ids.is_disjoint(&line_ids(saved_text));
            let w = self.words.get_mut(word).expect("a typed word");
            w.lines_deleted = deleted.then_some((program, ids));
            w.add(self.by, Happened::TakenBy(program, over, slot));
        }
        for word in words_in(base).difference(&saved) {
            let over = typed_over_it(word, base, saved_text, &words_in(base), &known);
            let Some(w) = self.words.get_mut(word) else {
                continue;
            };
            if held.contains(word) && !over.is_empty() {
                w.add(self.by, Happened::Gone(Why::Removed));
                w.add(self.by, Happened::TakenBy(program, over, slot));
            }
        }
    }

    /// The page had `seen` when the core read it last, then the `saves` took
    /// words out, and the save of now puts them back on the same lines: the
    /// core sees no change, so a word that was away before them stays away.
    /// How many of these words there are.
    pub fn put_back_unseen(
        &mut self,
        seen: &str,
        saves: &[u64],
        file: &str,
        opened: &str,
        saved: &str,
    ) -> usize {
        let mut back = words_in(saved);
        back.retain(|w| {
            !words_in(file).contains(w)
                && (carried(w, seen, opened, saved) || same_lines_elsewhere(w, seen, saved))
        });
        let mut n = 0;
        for word in back {
            let Some(w) = self.words.get_mut(&word) else {
                continue;
            };
            let mut before = w.clone();
            for save in saves.iter().chain([&self.by]) {
                before.take_back(*save);
            }
            let elsewhere = !carried(&word, seen, opened, saved);
            // A line that Holon deleted and a person puts at another place is
            // wanted there.
            let away = planted_faults::fault!(
                "holon-file-sync::judge-a-word-put-back-before-a-look-is-typed-again",
                before.excused.is_some() && !(elsewhere && before.deleted),
                false
            );
            if away {
                self.put_back_elsewhere += u64::from(elsewhere);
                before.add(self.by, Happened::Carried);
                *w = before;
                n += 1;
            }
        }
        n
    }

    /// The `saves` put words into a slot, and the save of now takes them out
    /// before the core read them there: a word that was away before the `saves`
    /// stays away. How many of these words there are.
    pub fn unread_put_back_goes(&mut self, unread: &BTreeSet<String>, saves: &[u64]) -> usize {
        let mut n = 0;
        for word in unread {
            let Some(w) = self.words.get_mut(word) else {
                continue;
            };
            let mut before = w.clone();
            for save in saves {
                before.take_back(*save);
            }
            let away = planted_faults::fault!(
                "holon-file-sync::judge-a-word-put-back-into-a-slot-unread-is-typed-again",
                w.excused.is_none() && before.excused.is_some(),
                false
            );
            if away {
                *w = before;
                n += 1;
            }
        }
        n
    }

    /// A person takes words out of a text that `shown` had and that they read:
    /// `saved` lacks them. `true`: one of them was not excused before.
    #[track_caller]
    pub fn typed_over(&mut self, shown: &str, read: &str, saved: &str) -> bool {
        let (shown, saved) = (words_in(shown), words_in(saved));
        let gone =
            |w: &String| shown.contains(w) && !saved.contains(w) && self.words.contains_key(w);
        let gone: Vec<String> = words_in(read).into_iter().filter(gone).collect();
        let some = gone.iter().any(|w| self.words[w].excused.is_none());
        self.excuse(gone, Why::Removed);
        some
    }

    /// A program saves `saved` over words that another one typed and that
    /// nobody read between the two saves: the core cannot
    /// know them.
    #[track_caller]
    pub fn overwritten(&mut self, unread: &[String], read: &str, saved: &str) -> bool {
        let (read, saved) = (words_in(read), words_in(saved));
        let gone = |w: &&String| !read.contains(*w) && !saved.contains(*w);
        let gone: Vec<String> = unread.iter().filter(gone).cloned().collect();
        let some = gone.iter().any(|w| self.words[w].excused.is_none());
        self.excuse(gone, Why::OtherEditor);
        some
    }

    /// The words of Holon that a buffer, opened before they came into the file,
    /// saves over (#2082).
    pub fn over_old(
        &self,
        file: &str,
        known: &str,
        held: &str,
        saved: &str,
        opened_at: u64,
    ) -> BTreeSet<String> {
        let mut over = self.over_unread(file, known, held, saved, opened_at);
        over.retain(|w| self.words[w].side == Side::Holon);
        over
    }

    /// As [`Self::over_old`], with the words of other programs.
    pub fn over_unread(
        &self,
        file: &str,
        known: &str,
        held: &str,
        saved: &str,
        opened_at: u64,
    ) -> BTreeSet<String> {
        let (known, held, saved) = (words_in(known), words_in(held), words_in(saved));
        let old = |w: &String| {
            let of = self.words.get(w);
            of.is_some_and(|of| {
                of.side == Side::Editor || of.on_disk_at.is_some_and(|t| t > opened_at)
            })
        };
        let there = words_in(file).into_iter();
        there
            .filter(|w| known.contains(w) && !held.contains(w) && !saved.contains(w) && old(w))
            .collect()
    }

    /// `saved` takes the place of `old`, a text of the page that is no longer
    /// at the path; the core compares with `known` (#2082). `at_path`: the save
    /// makes the page file again, it does not go into a slot. `true`: a
    /// word was not excused before.
    #[track_caller]
    pub fn old_text_goes(
        &mut self,
        old: &str,
        known: &str,
        held: &str,
        saved: &str,
        opened_at: u64,
        at_path: bool,
    ) -> bool {
        let gone = self.over_old(old, known, held, saved, opened_at);
        let some = gone.iter().any(|w| self.words[w].excused.is_none());
        self.excuse(gone.iter().cloned(), Why::OldBuffer);
        // As a save over the page: when Holon brings the page back, the file
        // still lacks the word against the last sync.
        let taken = planted_faults::fault!(
            "holon-file-sync::judge-a-word-that-an-old-window-left-out-at-the-free-path-is-wanted-again",
            at_path,
            false
        );
        for word in gone.into_iter().filter(|_| taken) {
            let w = self.words.get_mut(&word).expect("a typed word");
            w.add(self.by, Happened::TakenBy(0, BTreeSet::new(), false));
        }
        some
    }

    /// The end of the process: Holon words that no saved store and no file
    /// hold. `saved_all`: a word that Holon brought back must be saved.
    /// `unchanged`: the words of the lines that the page has as at the last
    /// sync; the saved deletion of such a line goes on. `deleted`: the words
    /// that the saved store shows as deleted. The words that Holon brought back
    /// and that are lost: the ones on no disk, and the ones that only their
    /// saved deletion takes away, while a file has them as at the last sync.
    pub fn crash(
        &mut self,
        saved_store: &BTreeSet<String>,
        disk: &SimDisk,
        saved_all: bool,
        unchanged: &BTreeSet<String>,
        deleted: &BTreeSet<String>,
    ) -> [usize; 2] {
        let words = |changed_only: bool| -> BTreeSet<String> {
            disk.names
                .values()
                .map(|inode| &disk.inodes[inode])
                .filter(|n| !changed_only || n.came_off.as_ref() != Some(&n.text))
                .flat_map(|n| words_in(&n.text))
                .collect()
        };
        // A line that Holon brought back is not saved by the file that came off
        // before it was deleted.
        let (on_disk, changed) = (words(false), words(true));
        let mut lost = [Vec::new(), Vec::new()];
        for (word, w) in &self.words {
            if w.side != Side::Holon || w.back && saved_all || saved_store.contains(word) {
                continue;
            }
            let as_synced = !changed.contains(word) || unchanged.contains(word);
            if !on_disk.contains(word) {
                lost[0].push(word.clone());
            } else if w.back && as_synced && deleted.contains(word) {
                lost[1].push(word.clone());
            }
        }
        let back = |w: &&String| self.words[*w].back && self.words[*w].excused.is_none();
        let counts = [0, 1].map(|i| lost[i].iter().filter(back).count());
        self.excuse(lost.concat(), Why::Crash);
        counts
    }

    /// A person brought back a line with these words. `as_synced`: see
    /// [`Happened::Back`]; the core read `slot_reads` from slots so far, and
    /// the page shows the words `file`.
    pub fn back(
        &mut self,
        words: &BTreeSet<String>,
        as_synced: bool,
        slot_reads: &BTreeSet<String>,
        file: &BTreeSet<String>,
    ) {
        for word in words {
            let w = self.words.get_mut(word).expect("a typed word");
            let unread = (w.taken_by.as_ref()).is_some_and(|t| t.2.is_disjoint(slot_reads));
            let replaced = planted_faults::fault!(
                "holon-file-sync::the-judge-asks-for-a-replaced-word-when-the-page-comes-back",
                !as_synced && w.replaced_in_page(file),
                false
            );
            w.old_window = None;
            w.add(
                self.by,
                Happened::Back {
                    as_synced,
                    unread,
                    replaced,
                },
            );
            self.back_after_old_window += u64::from(w.excused == Some(Why::OldBuffer));
        }
    }

    pub fn count(&self, why: Why) -> usize {
        self.words
            .values()
            .filter(|w| w.excused == Some(why))
            .count()
    }

    /// The line of a slot can stand beside every line of the saved text `shows`
    /// that has the word. The number of copies that this
    /// permits beside the ones from before.
    pub fn one_more_than_shown(&mut self, word: &str, shows: &str) -> usize {
        let lines = read_outline(shows).map(|o| o.lines).unwrap_or_default();
        let shown = lines.iter().filter(|l| words_in(&l.text).contains(word));
        let copies = self.copies.entry(word.to_string()).or_default();
        let more = shown.count().saturating_sub(*copies);
        *copies += more;
        more
    }

    /// O8: no word stands more often than a person or a limit put it there.
    pub fn check_copies(&self, side: &str, list: &[String], file: &str) -> Result<(), String> {
        match self.over_copies(list).first() {
            Some((twice, n, _)) => Err(format!(
                "O8: {twice} stands {n} times in the {side}\nfile {file}"
            )),
            None => Ok(()),
        }
    }

    /// The words that stand more often than allowed: how often, and how many
    /// times more.
    fn over_copies(&self, list: &[String]) -> Vec<(String, usize, usize)> {
        let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
        for word in list {
            *seen.entry(word).or_default() += 1;
        }
        seen.into_iter()
            .filter_map(|(w, n)| {
                let allowed = 1 + self.copies.get(w).copied().unwrap_or(0);
                (n > allowed).then(|| (w.to_string(), n, n - allowed))
            })
            .collect()
    }

    /// O8 with its notice: a word that stands too often is a quality result
    /// when a notice names one of its lines or a kept copy with its notice has
    /// it, and when it does not stand more often than at an earlier rest.
    fn check_twice(
        &mut self,
        side: &str,
        list: &[String],
        lines: &[(EntityUri, BTreeSet<String>)],
        notices: &[Notice],
        copied: &BTreeSet<String>,
        quality: &mut Vec<Found>,
    ) -> Result<(), String> {
        for (word, n, more) in self.over_copies(list) {
            let named = |id: &EntityUri| {
                notices
                    .iter()
                    .any(|n| matches!(&n.about, About::Line(at) if at == id))
            };
            let told = copied.contains(&word)
                || lines
                    .iter()
                    .any(|(id, words)| words.contains(&word) && named(id));
            let red = format!("O8: {word} stands {n} times in the {side}");
            if !told {
                return Err(format!("{red}, and no notice names it: {notices:?}"));
            }
            let known = self.twice_known.entry(word.clone()).or_default();
            if more > *known && *known > 0 {
                return Err(format!("{red}: it grows, an earlier rest had {known} more"));
            }
            *known = more.max(*known);
            quality.push((Quality::TwoTimes, red));
        }
        Ok(())
    }

    /// OLDWINDOWWORD1987: the notice says that `now`, the text of its line in
    /// Holon and in the file, stands over an old word that a window saved.
    pub fn names_an_old_window(
        &self,
        notice: &Notice,
        now: BTreeSet<String>,
        in_file: &BTreeSet<String>,
    ) -> bool {
        let About::Line(id) = &notice.about else {
            return false;
        };
        let lines = [(id.clone(), now)];
        planted_faults::fault!(
            "holon-file-sync::the-judge-has-no-reason-for-the-notice-of-an-old-window",
            (self.words.values()).any(|w| w.overruled_old(
                std::slice::from_ref(notice),
                &lines,
                in_file
            )),
            false
        )
    }

    /// OLDWINDOWWORD1987: the store differs from the saved text only in lines
    /// where an old window saved words again that Holon had typed over.
    pub fn only_overrules_a_window(
        &self,
        saved: &[Line],
        now: &[Line],
        store: &[(EntityUri, BTreeSet<String>)],
        notices: &[Notice],
    ) -> bool {
        let in_file: BTreeSet<String> =
            now.iter().flat_map(|(_, text, _)| words_in(text)).collect();
        let overruled = |((depth, old, field), (depth_now, new, field_now)): (&Line, &Line)| {
            let new = words_in(new);
            let lines: Vec<_> = store
                .iter()
                .filter(|(_, words)| *words == new)
                .cloned()
                .collect();
            let mut gone = words_in(old)
                .into_iter()
                .filter(|w| !new.contains(w))
                .peekable();
            (depth, field) == (depth_now, field_now)
                && gone.peek().is_some()
                && gone.all(|w| self.words[&w].overruled_old(notices, &lines, &in_file))
        };
        planted_faults::fault!(
            "holon-file-sync::the-judge-asks-for-the-old-word-of-an-old-window",
            saved.len() == now.len()
                && (saved.iter().zip(now)).all(|both| both.0 == both.1 || overruled(both)),
            false
        )
    }

    /// O1 at rest: each word that nobody took away is in the store and in the
    /// file, or in a kept copy or a waiting slot that a notice names. The words
    /// that only a hanging look at their slot explains. `file` is none
    /// while a question about the page whose file a person deleted stands, so
    /// the store is enough.
    pub fn check_no_loss(
        &mut self,
        store: &SimStore,
        page: &PageId,
        file: Option<&str>,
        disk: &SimDisk,
        notices: &[Notice],
        told: &BTreeSet<String>,
    ) -> Result<Vec<Found>, String> {
        let asked = planted_faults::fault!(
            "holon-file-sync::world-a-word-waits-for-no-answer-about-its-page",
            file.is_none(),
            false
        );
        let file = file.unwrap_or_default();
        let mut quality = Vec::new();
        let in_store = store_words(store, page);
        let in_file = words_in(file);
        let mut in_copies = copied_words(disk, notices, told);
        in_copies.extend(disk.waiting_words(notices));
        let behind = disk.words_behind_a_hang(notices);
        let noticed = super::quality::in_copies(disk, notices);
        let rows = |rows: Option<Rows>| -> Vec<(EntityUri, BTreeSet<String>)> {
            let rows = rows.unwrap_or_default();
            let lines = rows
                .ids()
                .map(|id| (id.clone(), words_in(rows.text_of(id))));
            lines.collect()
        };
        let store_lines = rows(Some(Rows::of_store(store, page)));
        let mut lines = store_lines.clone();
        lines.extend(rows(Rows::of_text(file, page)));
        for (side, list) in [
            ("file", word_list(file)),
            ("store", store_word_list(store, page)),
        ] {
            if let Some(word) = list.iter().find(|w| !self.words.contains_key(w.as_str())) {
                return Err(format!(
                    "{word} stands in the {side}, and nobody typed it\nfile {file}"
                ));
            }
            self.check_twice(side, &list, &lines, notices, &noticed, &mut quality)
                .map_err(|e| format!("{e}\nfile {file}"))?;
        }
        for line in with_drawers(file) {
            check_whole_copy(&line)?;
        }
        for line in page_lines(store, page) {
            check_whole_copy(&line.block.content)?;
        }
        let stands = |word: &String| {
            let hidden = self.words.get(word).is_some_and(|w| w.hidden);
            in_copies.contains(word)
                || in_store.contains(word) && (hidden || asked || in_file.contains(word))
        };
        let for_safety = &words_for_safety(disk, notices) | &self.closed_for_safety;
        let mut lost = Vec::new();
        for (word, w) in &self.words {
            let here = in_store.contains(word) && (w.hidden || asked || in_file.contains(word));
            if w.pending || in_copies.contains(word) {
                continue;
            }
            if w.away(stands) {
                if !here && !self.absent_by.contains_key(word) {
                    let by = if w.given_at.is_empty() {
                        "Removed by an edit in Holon".to_string()
                    } else {
                        let at: Vec<_> = w.given_at.iter().cloned().collect();
                        at.join(" + ")
                    };
                    self.absent_by.insert(word.clone(), by);
                }
                continue;
            }
            if !here && behind.contains(word) {
                let by = "a slot whose look hangs".to_string();
                self.absent_by.entry(word.clone()).or_insert(by);
            }
            if !here && self.in_question.contains(word) {
                self.absent_by.insert(word.clone(), IN_QUESTION.into());
                continue;
            }
            let under_synced = planted_faults::fault!(
                "holon-file-sync::judge-asks-for-an-old-word-that-a-window-saved-under-a-synced-one",
                !here && w.under_a_synced_word(&lines, &in_file),
                false
            );
            if under_synced {
                self.absent_by.insert(word.clone(), UNDER_SYNCED.into());
                continue;
            }
            if !here && !behind.contains(word) {
                let red = format!(
                    "O1: {word} ({:?}{}) is lost: in store {}, in file {}; typed over it and gone {:?}; notices {notices:?}\n    its log {:?}",
                    w.side,
                    if w.hidden { ", hidden field" } else { "" },
                    in_store.contains(word),
                    in_file.contains(word),
                    w.kept_over,
                    w.log,
                );
                let older = w.saved_over_newer(&store_lines, &in_file);
                let again = !in_file.contains(word) && w.taken_out_again(&store_lines);
                let old_base = self.old_base.contains(word) && for_safety.contains(word);
                lost.push((red, older || again, old_base));
            }
        }
        let only_older = lost.iter().all(|(_, older, _)| *older);
        let only_old_base = lost.iter().all(|(.., old_base)| *old_base);
        match lost.into_iter().next() {
            Some((red, ..)) if only_older => Err(format!("{red}\n{OLDER_SAVED_AGAIN}")),
            Some((red, ..)) if only_old_base => Err(format!("{red}\n{OLD_BASE_TOLD_AS_BOTH}")),
            Some((red, ..)) => Err(red),
            None => Ok(quality),
        }
    }

    /// Why this end is no proof that each typed word is safe: a word that no
    /// person took away stands in neither side and in no told copy, one stands
    /// too often in a side, or a removed one is live and no notice names its
    /// line. Empty: all stand.
    pub fn not_safe(
        &self,
        store: &SimStore,
        page: &PageId,
        file: &str,
        disk: &SimDisk,
        notices: &[Notice],
        told: &BTreeSet<String>,
    ) -> Vec<String> {
        let [in_store, in_file] = [store_word_list(store, page), word_list(file)];
        let live = BTreeSet::from_iter(in_store.iter().chain(&in_file).cloned());
        let in_copies = copied_words(disk, notices, told);
        let stands = |word: &String| live.contains(word) || in_copies.contains(word);
        let of_line = |rows: Rows, word: &String| {
            let ids = Vec::from_iter(rows.ids().cloned());
            ids.into_iter()
                .filter(|id| words_in(rows.text_of(id)).contains(word))
                .collect::<Vec<_>>()
        };
        let named = |word: &String| {
            let mut lines = of_line(Rows::of_store(store, page), word);
            lines.extend(
                Rows::of_text(file, page)
                    .into_iter()
                    .flat_map(|rows| of_line(rows, word)),
            );
            lines.iter().any(|id| {
                notices
                    .iter()
                    .any(|n| matches!(&n.about, About::Line(at) if at == id))
            })
        };
        let mut why = Vec::new();
        for (word, w) in self.words.iter().filter(|(_, w)| !w.pending) {
            let removed = w.excused == Some(Why::Removed) && w.away(stands);
            if !removed && !stands(word) {
                why.push(format!("{word} is gone"));
            }
            if removed && live.contains(word) && !named(word) {
                why.push(format!("{word} is live again"));
            }
        }
        for list in [&in_store, &in_file] {
            why.extend(
                self.over_copies(list)
                    .iter()
                    .map(|(word, n, _)| format!("{word} stands {n} times")),
            );
        }
        why
    }
}

/// All cases, not a PBT: where the word stands, whether its copy is told, and
/// who took it away. The end is made by hand, so no run of the core can hide a
/// wide class.
#[test]
fn an_end_is_safe_only_when_each_typed_word_stands_one_time_or_was_removed() {
    use super::last_save::store_of_lines;
    super::format::use_org(false);
    let page = super::case::page_id();
    let ways = [
        None,
        Some(Why::Removed),
        Some(Why::OldBuffer),
        Some(Why::OtherEditor),
        Some(Why::Crash),
    ];
    for (bits, why) in (0..32).flat_map(|bits| ways.map(|why| (bits, why))) {
        let [store, file, copy, told, twice] = [1, 2, 4, 8, 16].map(|b| bits & b != 0);
        let mut ledger = Ledger::default();
        let word = ledger.type_word(Side::Editor, false);
        let other = ledger.type_word(Side::Holon, false);
        ledger.entered([&word, &other]);
        if let Some(why) = why {
            ledger.excuse([word.clone()], why);
        }
        let mut lines = vec![other.as_str()];
        lines.extend(store.then_some(word.as_str()));
        let mut text = format!("#+ID: p1\n#+TITLE: page\n- {other} <<l1>>\n");
        for id in [file.then_some("l2"), (file && twice).then_some("l3")]
            .into_iter()
            .flatten()
        {
            text += &format!("- {word} <<{id}>>\n");
        }
        let at = ".holon/kept/page.kept-1.outline";
        let mut disk = SimDisk::default();
        if copy {
            disk.create(at, &format!("- {word}\n"));
        }
        let told = BTreeSet::from_iter(told.then(|| at.to_string()));
        let end = ledger.not_safe(
            &store_of_lines("page", &lines),
            &page,
            &text,
            &disk,
            &[],
            &told,
        );
        let live = store || file;
        let removed = why == Some(Why::Removed);
        let mut want = Vec::new();
        if !removed && !live && !(copy && !told.is_empty()) {
            want.push(format!("{word} is gone"));
        }
        if removed && live {
            want.push(format!("{word} is live again"));
        }
        if file && twice {
            want.push(format!("{word} stands 2 times"));
        }
        assert_eq!(end, want, "{bits} {why:?}");
    }
}

/// One line as both sides can show it: depth, text, shown field.
pub type Line = (usize, String, Option<String>);

/// The lines of the page in the store, each with its hidden field.
pub fn store_full(store: &SimStore, page: &PageId) -> Vec<(Line, Option<String>)> {
    store_full_without(store, page, &BTreeSet::new())
}

/// [`store_full`] without these lines.
pub fn store_full_without(
    store: &SimStore,
    page: &PageId,
    without: &BTreeSet<EntityUri>,
) -> Vec<(Line, Option<String>)> {
    let mut depth_of: BTreeMap<_, usize> = BTreeMap::new();
    depth_of.insert(page.clone(), 0);
    let text =
        |l: &holon_file_sync::store_port::StoredBlock, key: &str| match l.block.properties.get(key)
        {
            Some(Value::String(v)) => Some(v.clone()),
            _ => None,
        };
    page_lines(store, page)
        .iter()
        .filter_map(|l| {
            let depth = depth_of[&l.place.parent];
            depth_of.insert(l.block.id.clone(), depth + 1);
            (!without.contains(&l.block.id)).then(|| {
                (
                    (
                        depth,
                        shown_text(&l.block),
                        l.block.properties.get(SHOWN).and_then(shown_part),
                    ),
                    text(l, hidden()),
                )
            })
        })
        .collect()
}

pub fn store_lines(store: &SimStore, page: &PageId) -> Vec<Line> {
    store_full(store, page)
        .into_iter()
        .map(|(line, _)| line)
        .collect()
}

/// The hidden field of each line of the page that has one.
pub fn hidden_values(store: &SimStore, page: &PageId) -> BTreeMap<EntityUri, Value> {
    page_lines(store, page)
        .into_iter()
        .filter_map(|l| {
            l.block
                .properties
                .get(hidden())
                .cloned()
                .map(|v| (l.block.id, v))
        })
        .collect()
}

/// The lines of the page that `saved` lacks, with their hidden values: an old
/// buffer saves over a word (`over`) of each of them.
pub fn hidden_over(
    page: &BTreeMap<EntityUri, (String, Option<String>)>,
    saved: &str,
    over: &BTreeSet<String>,
    hidden: &BTreeMap<EntityUri, Value>,
) -> Vec<(EntityUri, String)> {
    page.iter()
        .filter(|(id, (text, _))| {
            !super::format::has_id(saved, id.id()) && !words_in(text).is_disjoint(over)
        })
        .filter_map(|(id, _)| Some((id.clone(), hidden.get(id)?.as_string()?.to_string())))
        .collect()
}

/// The words of the hidden values whose lines are gone.
pub fn hidden_with_its_line(
    over: &[(EntityUri, String)],
    lives: impl Fn(&EntityUri) -> bool,
) -> Vec<String> {
    let gone = over.iter().filter(|(id, _)| !lives(id));
    gone.flat_map(|(_, value)| words_in(value)).collect()
}

/// O7: a line that is still in the store keeps the field that the file
/// cannot show, unless a person dropped the id of its line or agreed that the
/// line goes.
pub fn check_hidden_kept(
    before: &BTreeMap<EntityUri, Value>,
    store: &SimStore,
    page: &PageId,
    dropped: &BTreeSet<EntityUri>,
) -> Result<(), String> {
    let now = hidden_values(store, page);
    for (id, value) in before {
        if dropped.contains(id) || !store.mem.is_live(id) {
            continue;
        }
        if now.get(id) != Some(value) {
            return Err(format!(
                "O7: {id} had the hidden field {value:?}, now {:?}",
                now.get(id)
            ));
        }
    }
    Ok(())
}

/// O7 for the page: what Holon wrote there and an org file does not show.
pub fn check_plain_kept(
    want: &BTreeMap<String, Value>,
    store: &SimStore,
    page: &PageId,
) -> Result<(), String> {
    let now = page_plain(&store.mem.subtree(page)[0].block);
    match now == *want {
        true => Ok(()),
        false => Err(format!("O7: the page had {want:?}, now {now:?}")),
    }
}

/// The lines of an outline text: depth, text, shown field.
pub fn text_lines(text: &str) -> Result<Vec<Line>, String> {
    let outline = read_outline(text).map_err(|e| format!("no outline: {e}\n{text}"))?;
    Ok(outline
        .lines
        .iter()
        .map(|l| (l.depth, l.text.clone(), l.shown.clone()))
        .collect())
}

/// `title_line_gone`: a program took the line of the title away. In org such a
/// page is named by its path, so the file is right while the page has no title
/// of its own; then the answer is `true`.
pub fn check_agree(
    store: &SimStore,
    page: &PageId,
    file: &str,
    title_line_gone: bool,
) -> Result<bool, String> {
    let from_file = text_lines(file).map_err(|e| format!("O2: the file at rest: {e}"))?;
    let from_store = store_lines(store, page);
    if from_store != from_file {
        return Err(format!(
            "O2: store and file differ at rest\nstore {from_store:?}\nfile  {from_file:?}"
        ));
    }
    let outline = read_outline(file).expect("its lines were read");
    let ids: Vec<Option<String>> = outline.lines.into_iter().map(|l| l.id).collect();
    let stored: Vec<Option<String>> = page_lines(store, page)
        .iter()
        .map(|l| Some(l.block.id.id().to_string()))
        .collect();
    if ids != stored {
        return Err(format!(
            "O2: the ids differ at rest\nstore {stored:?}\nfile  {ids:?}"
        ));
    }
    if store.mem.is_live(page) {
        let block = &store.mem.subtree(page)[0].block;
        let by_path = super::format::is_org()
            && title_line_gone
            && outline.title.is_none()
            && !block.properties.contains_key("title");
        let title = (!by_path).then(|| shown_title(block));
        let heads = (
            super::format::page_shown(block),
            super::format::page_second(block),
            super::format::page_top(block),
        );
        if heads
            != (
                outline.shown.clone(),
                outline.second.clone(),
                outline.top.clone(),
            )
        {
            return Err(format!(
                "O2: drawer and top text of the page differ at rest\nstore {heads:?}\nfile  {:?}",
                (outline.shown, outline.second, outline.top)
            ));
        }
        let (own, shown) = (
            (Some(page.id().to_string()), title),
            (outline.page, outline.title),
        );
        if own != shown {
            return Err(format!(
                "O2: page id and title differ at rest\nstore {own:?}\nfile  {shown:?}"
            ));
        }
        return Ok(by_path);
    }
    Ok(false)
}

/// The core never leaves such a page, so the forms are called directly.
#[test]
fn a_file_lacks_the_title_line_only_when_a_program_took_it_away() {
    for form in 0..8 {
        let [org, gone, own_title] = [1, 2, 4].map(|bit| form & bit != 0);
        super::format::use_org(org);
        let page = super::case::page_id();
        let mut block = Block::new_text(page.clone(), super::format::root(), "page");
        if own_title {
            let title = Value::String("page".into());
            block.properties.insert("title".into(), title);
        }
        let mut store = SimStore::default();
        store.mem.blocks.insert(page.clone(), block);
        store
            .mem
            .children
            .insert(super::format::root(), vec![page.clone()]);
        let found = check_agree(&store, &page, "#+ID: p1\n", gone);
        super::format::use_org(false);
        if org && gone && !own_title {
            assert_eq!(found, Ok(true));
        } else {
            let red = found.unwrap_err();
            assert!(
                red.starts_with("O2: page id and title differ"),
                "form {form}: {red}"
            );
        }
    }
}

/// Three facts decide, and only all of them together excuse the word: Holon
/// typed over it in the store, the program typed it after its open, and it was
/// in the last save. Eight fixed forms are the whole input space.
#[test]
fn a_program_that_saves_its_old_typing_again_puts_no_word_back() {
    for form in 0..8 {
        let [in_store, own, held] = [1, 2, 4].map(|bit| form & bit != 0);
        let mut ledger = Ledger::default();
        ledger.saw_file("");
        let word = ledger.type_word(Side::Editor, false);
        let opened_at = if own { 0 } else { ledger.tick + 1 };
        ledger.entered([&word]);
        if in_store {
            ledger.holon_typed_over([word.clone()]);
        } else {
            ledger.excuse([word.clone()], Why::Removed);
        }
        let read = if held { word.as_str() } else { "" };
        ledger.save_begins();
        ledger.editor_saves(
            "",
            "",
            read,
            &word,
            &BTreeSet::new(),
            &Saver {
                opened_at,
                ..Saver::nobody()
            },
        );
        let excused = ledger.words[&word].excused.is_some();
        assert_eq!(excused, in_store && own && held, "form {form}");
    }
}

/// A window saves the old word of a line again: the store can keep its own word
/// only when Holon typed over the old one, the window did not read the later
/// word, the notice names the line, and no other line differs.
#[test]
fn a_line_differs_from_the_text_of_an_old_window_only_with_its_notice() {
    let none = BTreeSet::new();
    for form in 0..16 {
        let [by_holon, unread, alone, told] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let mut ledger = Ledger::default();
        let old = ledger.type_word(Side::Editor, false);
        let now = ledger.type_word(Side::Holon, false);
        let other = ledger.type_word(Side::Editor, false);
        ledger.entered([&old, &now, &other]);
        if by_holon {
            ledger.holon_typed_over([old.clone()]);
        }
        let text = |word: &str| format!("#+ID: p1\n#+TITLE: page\n- {word} <<l1>>\n");
        let read = text(&if unread {
            old.clone()
        } else {
            format!("{old} {now}")
        });
        let saver = Saver {
            opened: &read,
            opened_at: 9,
            ..Saver::nobody()
        };
        ledger.save_begins();
        ledger.editor_saves("", "", &read, &text(&old), &none, &saver);
        let line = |word: &str| (0, word.to_string(), None);
        let saved = [line(&old), line(&other)];
        let stands = [line(&now), line(if alone { &other } else { "" })];
        let store = [
            (EntityUri::block("l1"), words_in(&now)),
            (EntityUri::block("l2"), words_in(&stands[1].1)),
        ];
        let notice = Notice {
            about: About::Line(EntityUri::block("l1")),
            what: What::Overruled(Overruled::OldText),
            question: None,
        };
        let notices = Vec::from_iter(told.then_some(notice));
        let right = ledger.only_overrules_a_window(&saved, &stands, &store, &notices);
        assert_eq!(right, form == 15, "form {form}");
        let in_file = words_in(&if alone { text(&now) } else { text(&old) });
        let named = (notices.first())
            .is_some_and(|n| ledger.names_an_old_window(n, words_in(&now), &in_file));
        assert_eq!(named, form == 15, "the notice alone, form {form}");
    }
}

/// A page comes back in Holon with a word that a program had replaced, and the
/// last sync does not have it yet: the word stays away only when the person
/// saw it, typed other words over it in the page, the file has them, and nobody
/// typed it in Holon after that.
#[test]
fn a_page_that_comes_back_does_not_ask_for_a_replaced_word() {
    let none = BTreeSet::new();
    for form in 0..32 {
        let [saw, typed, page, shown, again] = [1, 2, 4, 8, 16].map(|bit| form & bit != 0);
        let mut ledger = Ledger::default();
        let old = ledger.type_word(Side::Editor, false);
        let now = ledger.type_word(Side::Editor, false);
        ledger.entered([&old]);
        let text = |word: &str| format!("#+ID: p1\n#+TITLE: page\n- {word} <<l1>>\n");
        let read = if saw { text(&old) } else { text("") };
        let saver = Saver {
            opened: &read,
            slot: !page,
            ..Saver::nobody()
        };
        let saved = text(if typed { &now } else { "" });
        ledger.save_begins();
        ledger.editor_saves(&text(&old), &text(&old), &read, &saved, &none, &saver);
        ledger.by = 0;
        let file = if shown {
            words_in(&saved)
        } else {
            none.clone()
        };
        if again {
            ledger.entered([&old]);
        }
        // The page goes and comes back two times.
        for _ in 0..2 {
            ledger.holon_deleted([old.clone()]);
            // The core read the words of the slot.
            let read = BTreeSet::from([now.clone()]);
            ledger.back(&BTreeSet::from([old.clone()]), false, &read, &file);
            ledger.entered([&old]);
        }
        let excused = ledger.words[&old].excused.is_some();
        assert_eq!(excused, form == 15, "form {form}");
    }
}

/// The word stays away only when Holon deleted its line in the store, the
/// program typed it after its open, it was in the last save, and the write that
/// the start found open had it. The 32 forms are the whole input space.
#[test]
fn a_deleted_word_of_an_open_write_stays_away_only_with_its_old_typing() {
    for form in 0..32 {
        let [deleted, own, held, open, editor] = [1, 2, 4, 8, 16].map(|bit| form & bit != 0);
        let mut ledger = Ledger::default();
        ledger.saw_file("");
        let side = if editor { Side::Editor } else { Side::Holon };
        let word = ledger.type_word(side, false);
        let opened_at = if own { 0 } else { ledger.tick + 1 };
        ledger.entered([&word]);
        if deleted {
            ledger.holon_deleted([word.clone()]);
        } else {
            ledger.excuse([word.clone()], Why::Removed);
        }
        let read = if held { word.as_str() } else { "" };
        let own_write = open.then(|| word.clone()).into_iter().collect();
        ledger.save_begins();
        let saver = Saver {
            opened_at,
            ..Saver::nobody()
        };
        ledger.editor_saves("", "", read, &word, &own_write, &saver);
        let excused = ledger.words[&word].excused.is_some();
        assert_eq!(excused, form == 31, "form {form}");
        assert_eq!(ledger.own_write_deleted, u64::from(form == 31));
    }
}

/// Holon typed over w1. A program that still shows its line saves it without
/// the id: only then w1 may be gone at rest. In each other row the program put
/// w1 there itself, or Holon has no newer word on the line (OLDWORDNOID1987).
#[test]
fn an_old_word_goes_only_with_a_save_that_takes_the_id_off_its_line() {
    enum By {
        TypedOver,
        TypedOverThenDeleted,
        Deleted,
        AnotherProgram,
    }
    let one = "- w1 <<l1>>\n";
    let two = "- w1 <<l1>>\n- w1 <<l2>>\n";
    for (name, by, opened, saved, may_go) in [
        ("only the id goes", By::TypedOver, one, "- w1\n", true),
        ("two ids go", By::TypedOver, two, "- w1\n- w1\n", true),
        (
            "the line stays, a second one is new",
            By::TypedOver,
            one,
            "- w1 <<l1>>\n- w1\n",
            false,
        ),
        (
            "the line has another word, a second one is new",
            By::TypedOver,
            one,
            "- w9 <<l1>>\n- w1\n",
            false,
        ),
        (
            "two lines for one id",
            By::TypedOver,
            one,
            "- w1\n- w1\n",
            false,
        ),
        ("other words", By::TypedOver, one, "- w1 w9\n", false),
        ("another value", By::TypedOver, one, "- w1 :p=x:\n", false),
        (
            "the program never showed it",
            By::TypedOver,
            "",
            "- w1\n",
            false,
        ),
        (
            "Holon deleted the line after that",
            By::TypedOverThenDeleted,
            one,
            "- w1\n",
            false,
        ),
        ("Holon deleted the line", By::Deleted, one, "- w1\n", false),
        (
            "another program took it away",
            By::AnotherProgram,
            one,
            "- w1\n",
            false,
        ),
    ] {
        let mut ledger = Ledger::default();
        let word = ledger.type_word(Side::Editor, false);
        ledger.entered([&word]);
        match by {
            By::TypedOver | By::TypedOverThenDeleted => ledger.holon_typed_over([word]),
            By::Deleted => ledger.holon_deleted([word]),
            By::AnotherProgram => ledger.excuse([word], Why::Removed),
        }
        if matches!(by, By::TypedOverThenDeleted | By::Deleted) {
            ledger.deleted_lines.insert("l1".into());
        }
        let text = |lines: &str| format!("#+ID: p1\n#+TITLE: page\n{lines}");
        let (opened, saved) = (text(opened), text(saved));
        let saver = Saver {
            opened: &opened,
            ..Saver::nobody()
        };
        let none = BTreeSet::new();
        ledger.save_begins();
        ledger.editor_saves("", "", &opened, &saved, &none, &saver);
        ledger.by = 0;
        let now = ledger.type_word(Side::Editor, false);
        ledger.entered([&now]);
        let store = super::last_save::store_of_lines("page", &[now.as_str()]);
        let file = text(&format!("- {now} <<l1>>\n"));
        let page = super::case::page_id();
        let end = ledger.check_no_loss(&store, &page, Some(&file), &SimDisk::default(), &[], &none);
        match end {
            Ok(_) => assert!(may_go, "{name}: w1 is lost, and the check says nothing"),
            Err(red) => assert!(!may_go && red.starts_with("O1: w1 "), "{name}: {red}"),
        }
        assert_eq!(ledger.id_taken_off, u64::from(may_go), "{name}");
    }
}

/// Only a program that read the word can take it back. The two forms are the
/// whole input space.
#[test]
fn a_line_that_another_program_deletes_takes_no_word_back() {
    for knew in [true, false] {
        let mut ledger = Ledger::default();
        let word = ledger.type_word(Side::Editor, false);
        ledger.entered([&word]);
        ledger.typed_over(&word, if knew { &word } else { "" }, "");
        assert_eq!(ledger.words[&word].excused.is_some(), knew);
    }
}

/// Program 0 types w2 over w1, into the page or late into a slot; then a
/// program saves w1 again, or Holon deletes the line and brings it back. After
/// the save w1 stays away only when that program read it at its open, holds
/// no typed word on its line, w2 stands at rest, and it is not program 0 or
/// program 0 saved w2 into a slot that the core had not read. After the
/// bring-back only the slot that the core had not read and w2 at rest count.
/// The 128 forms are the whole input space.
#[test]
fn a_word_saved_again_as_opened_stays_away_only_while_the_word_over_it_stands() {
    let text = |line: &str| format!("#+ID: p1\n#+TITLE: page\n- {line} <<l3>>\n");
    for form in 0..128 {
        let [read, typed, other, stands, slot, unread, back] =
            [1, 2, 4, 8, 16, 32, 64].map(|bit| form & bit != 0);
        let mut ledger = Ledger::default();
        ledger.saw_file("");
        let old = ledger.type_word(Side::Editor, false);
        let over = ledger.type_word(Side::Editor, false);
        let own = ledger.type_word(Side::Editor, false);
        ledger.entered([&old]);
        let (was, now) = (text(&old), text(&over));
        let none = BTreeSet::new();
        let first = Saver {
            base: "",
            program: 0,
            opened: &was,
            opened_at: 0,
            slot,
            slot_reads: &none,
        };
        ledger.save_begins();
        ledger.editor_saves(&was, "", &was, &now, &none, &first);
        // The same save gives the word one more excuse.
        ledger.excuse([old.clone()], Why::OldBuffer);
        let opened = if read { was.clone() } else { text("w99") };
        let saved = if typed {
            text(&format!("{old} {own}"))
        } else {
            was.clone()
        };
        let read_slots = if unread {
            none.clone()
        } else {
            BTreeSet::from([over.clone()])
        };
        let second = Saver {
            base: "",
            program: usize::from(other),
            opened: &opened,
            opened_at: 0,
            slot: false,
            slot_reads: &read_slots,
        };
        if back {
            ledger.holon_deleted([old.clone()]);
            // For a bring-back these two bits say: as the last sync has the
            // line, and a write without the line lands after it.
            let (as_synced, lands) = (read, typed);
            ledger.back(
                &BTreeSet::from([old.clone()]),
                as_synced,
                &read_slots,
                &none,
            );
            if lands {
                ledger.synced_ended([old.clone()]);
            }
        } else {
            ledger.save_begins();
            ledger.editor_saves(&now, &now, &opened, &saved, &none, &second);
        }
        let away = ledger.words[&old].away(|w| stands && *w == over);
        let want = match back {
            true if slot && unread => stands,
            // The person who took it out had read it.
            true => read && !typed,
            false => read && !typed && stands && (other || slot && unread),
        };
        assert_eq!(away, want, "form {form}");
    }
}

/// All cases, not a PBT: whether the window had the later word, whether that
/// one stands, whether the person typed on the line, whether one more typed
/// word is gone, and a second line of the window that is gone at rest (`line`):
/// 1 another program had deleted it, 2 the same and it stands with another
/// word, 3 nobody had deleted it, 4 another program took only its word out, 5
/// and 6 as 1, and the window saves it with a letter or a typed word more. The
/// words are made by hand, so no run of the core can hide a wide rule.
#[test]
fn an_older_word_is_rare_only_under_a_word_that_its_window_never_had() {
    use super::last_save::store_of_lines;
    super::format::use_org(false);
    let text = |words: &str| format!("#+ID: p1\n#+TITLE: page\n- {words} <<l1>>\n");
    for form in 0..7 * 16 {
        let [had, stands, typed, gone] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let line = form / 16;
        let [out, line_stands] = [line > 0, line == 2];
        let mut ledger = Ledger::default();
        let [old, own, new] = [(); 3].map(|()| ledger.type_word(Side::Editor, false));
        let newer = ledger.type_word(Side::Holon, false);
        let [taken, other, late] = [(); 3].map(|()| ledger.type_word(Side::Editor, false));
        ledger.entered([&old, &newer]);
        ledger.entered(gone.then_some(&new));
        ledger.entered(out.then_some(&taken));
        ledger.entered(line_stands.then_some(&other));
        ledger.entered((line == 6).then_some(&late));
        let second = |word: &str, on: bool| {
            if on {
                format!("- {word} <<l2>>\n")
            } else {
                String::new()
            }
        };
        let (was, now) = (text(&old), text(&newer));
        let opened = format!("{was}{}", second(&taken, out));
        let none = BTreeSet::new();
        let saver = Saver {
            base: "",
            program: 0,
            opened: &opened,
            opened_at: 0,
            slot: false,
            slot_reads: &none,
        };
        let without = second("x", line == 4);
        if out && line != 3 {
            ledger.save_begins();
            let other_program = Saver {
                program: 1,
                ..saver
            };
            let left = format!("{was}{without}");
            ledger.editor_saves(&opened, "", &opened, &left, &none, &other_program);
        }
        ledger.holon_typed_over([old.clone()]);
        let read = if had {
            format!("{opened}{now}")
        } else {
            opened.clone()
        };
        let with_own = |word: &str| {
            if typed {
                format!("{word} {own}")
            } else {
                word.into()
            }
        };
        let again = match line {
            5 => format!("{taken} x"),
            6 => format!("{taken} {late}"),
            _ => taken.clone(),
        };
        let saved = format!("{}{}", text(&with_own(&old)), second(&again, out));
        ledger.save_begins();
        ledger.editor_saves(&format!("{now}{without}"), "", &read, &saved, &none, &saver);
        let at_rest = with_own(if stands { &newer } else { &old });
        let judged = ledger.check_no_loss(
            &store_of_lines(
                "page",
                &[at_rest.as_str(), other.as_str()][..1 + usize::from(line_stands)],
            ),
            &super::case::page_id(),
            Some(&format!(
                "{}{}",
                text(&at_rest),
                second(&other, line_stands)
            )),
            &SimDisk::default(),
            &[],
            &none,
        );
        let rare = judged.is_err_and(|red| red.ends_with(OLDER_SAVED_AGAIN));
        assert_eq!(
            rare,
            !gone
                && if out {
                    line == 1 && had != stands
                } else {
                    !had && stands
                },
            "form {form}"
        );
    }
}

/// Holon typed over w1 or not; a save takes it off the page, and the next one
/// puts it back, on its line or on another one. Without a look between them it
/// stays away only as it was before, on its own line.
#[test]
fn a_word_put_back_before_a_look_is_away_only_as_before() {
    let text = |line: &str| format!("#+ID: p1\n#+TITLE: page\n- a <<l1>>\n{line}");
    for form in 0..32 {
        let [over, same, with_id, lower, deleted] = [1, 2, 4, 8, 16].map(|bit| form & bit != 0);
        let mut ledger = Ledger::default();
        ledger.saw_file("");
        let word = ledger.type_word(Side::Editor, false);
        ledger.entered([&word]);
        if over {
            ledger.holon_typed_over([word.clone()]);
        }
        if deleted {
            ledger.holon_deleted([word.clone()]);
        }
        let id = if with_id { " <<l3>>" } else { "" };
        let seen = text(&format!("- {word}{id}\n"));
        let cut = text("");
        let back = match same {
            true if lower => text(&format!("  - {word}{id}\n")),
            true => seen.clone(),
            false => text(&format!("- {word} <<l4>>\n")),
        };
        let none = BTreeSet::new();
        let saver = Saver {
            opened_at: ledger.tick + 1,
            ..Saver::nobody()
        };
        ledger.save_begins();
        let first = ledger.by;
        ledger.editor_saves(&seen, "", &seen, &cut, &none, &saver);
        ledger.save_begins();
        ledger.editor_saves(&cut, "", &back, &back, &none, &saver);
        assert!(ledger.words[&word].excused.is_none(), "form {form}");
        let n = ledger.put_back_unseen(&seen, &[first], &cut, &seen, &back);
        let stays = match lower {
            true => over && !deleted && same && with_id,
            false => (over || deleted) && same,
        };
        assert_eq!(n, usize::from(stays), "form {form}");
        assert_eq!(
            ledger.put_back_elsewhere,
            u64::from(stays && lower),
            "form {form}"
        );
        let away = ledger.words[&word].away(|_| false);
        assert_eq!(away, stays, "form {form}");
    }
}

/// Only the save that put the word into the slot is undone, and only a word
/// that was away before it stays away.
#[test]
fn a_word_put_back_into_a_slot_unread_is_away_only_as_before() {
    let text = |line: &str| format!("#+ID: p1\n#+TITLE: page\n- a <<l1>>\n{line}");
    for form in 0..4 {
        let [removed, of_slot] = [1, 2].map(|bit| form & bit != 0);
        let mut ledger = Ledger::default();
        ledger.saw_file("");
        let word = ledger.type_word(Side::Editor, false);
        ledger.entered([&word]);
        let with = text(&format!("- {word} <<l3>>\n"));
        let (none, saver) = (BTreeSet::new(), Saver::nobody());
        ledger.save_begins();
        if removed {
            ledger.editor_saves(&with, "", &with, &text(""), &none, &saver);
        }
        ledger.save_begins();
        ledger.editor_saves(&text(""), "", &with, &with, &none, &saver);
        assert!(ledger.words[&word].excused.is_none(), "form {form}");
        let saves = if of_slot { vec![ledger.by] } else { vec![] };
        let n = ledger.unread_put_back_goes(&BTreeSet::from([word.clone()]), &saves);
        assert_eq!(n, usize::from(removed && of_slot), "form {form}");
        let away = ledger.words[&word].away(|_| false);
        assert_eq!(away, removed && of_slot, "form {form}");
    }
}

/// Only a word of Holon that stood in the old text, that the core knows
/// there, that came into the file after the open, that the program never read
/// and that its text lacks. The 48 forms are the whole input space of one word.
#[test]
fn an_old_text_goes_only_with_what_its_program_never_saw() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum OnDisk {
        Never,
        BeforeOpen,
        AfterOpen,
    }
    for on_disk in [OnDisk::Never, OnDisk::BeforeOpen, OnDisk::AfterOpen] {
        for form in 0..16 {
            let [in_old, known, read, saved] = [1, 2, 4, 8].map(|bit| form & bit != 0);
            let mut ledger = Ledger::default();
            let word = ledger.type_word(Side::Holon, false);
            ledger.entered([&word]);
            if on_disk == OnDisk::BeforeOpen {
                ledger.saw_file(&word);
            }
            let opened_at = ledger.tick;
            if on_disk == OnDisk::AfterOpen {
                ledger.saw_file(&word);
            }
            let text = |has: bool| if has { word.as_str() } else { "" };
            let some = ledger.old_text_goes(
                text(in_old),
                text(known),
                text(read),
                text(saved),
                opened_at,
                true,
            );
            let wanted = on_disk == OnDisk::AfterOpen && in_old && known && !read && !saved;
            assert_eq!(some, wanted, "{on_disk:?}, form {form}");
            assert_eq!(
                ledger.words[&word].excused.is_some(),
                wanted,
                "{on_disk:?}, form {form}"
            );
            // Holon deletes the page and brings it back as the last sync has
            // it.
            let [all, none] = [BTreeSet::from([word.clone()]), BTreeSet::new()];
            ledger.holon_deleted([word.clone()]);
            ledger.back(&all, true, &none, &none);
            let away = ledger.words[&word].away(|_| false);
            assert_eq!(away, wanted, "back: {on_disk:?}, form {form}");
        }
    }
}

/// In a case the core never takes a hidden value alone, and no case sees the
/// reason, so each input is called directly.
#[test]
pub fn a_hidden_value_goes_unread_only_with_its_line() {
    let id = EntityUri::block("l2");
    let hidden = BTreeMap::from([(id.clone(), Value::String("w9".into()))]);
    for form in 0..64 {
        let [in_page, in_saved, read, lives, known, of_holon] =
            [1, 2, 4, 8, 16, 32].map(|bit| form & bit != 0);
        let mut ledger = Ledger::default();
        let side = if of_holon { Side::Holon } else { Side::Editor };
        let word = ledger.type_word(side, false);
        ledger.entered([&word]);
        let opened_at = ledger.tick;
        ledger.saw_file(&word);
        let line = (id.clone(), (word.clone(), None));
        let page = in_page.then_some(line).into_iter().collect();
        let saved = match (in_saved, super::format::is_org()) {
            (false, _) => "",
            (true, true) => ":ID: l2\n",
            (true, false) => "- w8 <<l2>>\n",
        };
        let text = |has: bool| if has { word.as_str() } else { "" };
        let over = ledger.over_unread(&word, text(known), text(read), saved, opened_at);
        let gone = hidden_with_its_line(&hidden_over(&page, saved, &over, &hidden), |_| lives);
        let wanted = in_page && !in_saved && !read && known && !lives;
        assert_eq!(gone == ["w9"], wanted, "form {form}");
        assert_eq!(gone.is_empty(), !wanted, "form {form}");
    }
}

#[test]
fn a_word_two_times_is_quality_only_with_its_notice_and_only_while_it_does_not_grow() {
    for form in 0..8 {
        let [on_line, in_copy, grows] = [0, 1, 2].map(|b| form >> b & 1 == 1);
        let (l1, l2) = (EntityUri::block("l1"), EntityUri::block("l2"));
        let w3 = BTreeSet::from(["w3".to_string()]);
        let lines = [(l1.clone(), w3.clone()), (l2, w3.clone())];
        let notices: Vec<Notice> = on_line
            .then_some(Notice {
                about: About::Line(l1),
                what: What::Overruled(holon_file_sync::record::Overruled::Life),
                question: None,
            })
            .into_iter()
            .collect();
        let copied = if in_copy { w3.clone() } else { BTreeSet::new() };
        let mut ledger = Ledger::default();
        let mut quality = Vec::new();
        let twice = vec!["w3".to_string(); 2];
        let first = ledger.check_twice("file", &twice, &lines, &notices, &copied, &mut quality);
        let case = format!("on a line {on_line}, in a copy {in_copy}, grows {grows}: {first:?}");
        assert_eq!(first.is_ok(), on_line || in_copy, "{case}");
        if first.is_err() {
            continue;
        }
        let again = vec!["w3".to_string(); if grows { 3 } else { 2 }];
        let second = ledger.check_twice("file", &again, &lines, &notices, &copied, &mut quality);
        assert_eq!(second.is_ok(), !grows, "{case}, {second:?}");
        assert_eq!(quality.len(), if grows { 1 } else { 2 }, "{case}");
        assert!(
            quality.iter().all(|(q, _)| *q == Quality::TwoTimes),
            "{case}"
        );
    }
}

/// An old text takes a word away unread only when all hold: a word of Holon, in
/// the last sync, on the disk after the program opened the page, not in its
/// saved text. One row for each that is false.
#[test]
fn an_old_text_excuses_only_an_unread_word_of_holon_of_the_last_sync() {
    // (name, side, the last sync has it, opened before it came, saved has it)
    let rows = [
        ("all hold", Side::Holon, true, true, false),
        ("a word of a program", Side::Editor, true, true, false),
        ("not in the last sync", Side::Holon, false, true, false),
        (
            "the program opened after it came",
            Side::Holon,
            true,
            false,
            false,
        ),
        ("the saved text has it", Side::Holon, true, true, true),
    ];
    for (name, side, synced, before, kept) in rows {
        let mut ledger = Ledger::default();
        let word = ledger.type_word(side, false);
        ledger.saw_file(&format!("- {word} <<l1>>\n"));
        let line = |has: bool| match has {
            true => format!("- {word} <<l1>>\n"),
            false => "- w9 <<l1>>\n".to_string(),
        };
        let opened_at = if before { 0 } else { ledger.tick };
        let base = line(synced);
        let excused =
            ledger.old_text_goes(&base, &base, &line(false), &line(kept), opened_at, true);
        assert_eq!(excused, name == "all hold", "{name}");
    }
}

/// The core was not told of the second word of Holon: an old window that saved
/// it once more makes it a word of two programs, else it is a loss.
#[test]
fn an_untold_word_goes_only_after_an_old_window_saved_it_again() {
    let text = |line: &str| format!("#+ID: p1\n#+TITLE: page\n- {line} <<l1>>\n");
    for again in [false, true] {
        let mut ledger = Ledger::default();
        let old = ledger.type_word(Side::Holon, false);
        let over = ledger.type_word(Side::Editor, false);
        ledger.entered([&old]);
        let (was, now) = (text(&old), text(&over));
        ledger.saw_file(&was);
        let none = BTreeSet::new();
        let saver = |program, opened| Saver {
            base: "",
            program,
            opened,
            opened_at: 0,
            slot: false,
            slot_reads: &none,
        };
        ledger.save_begins();
        ledger.editor_saves(&was, &was, &was, &now, &none, &saver(0, &was));
        if again {
            ledger.save_begins();
            ledger.editor_saves(&now, "", &was, &was, &none, &saver(1, &was));
        }
        let before = (ledger.not_told, ledger.two_programs);
        if !again {
            ledger.words.get_mut(&old).unwrap().excused = None;
        }
        ledger.save_begins();
        ledger.editor_saves(&was, "", &now, &now, &none, &saver(0, &now));
        let counted = (ledger.not_told - before.0, ledger.two_programs - before.1);
        let want = if again { (0, 1) } else { (1, 0) };
        assert_eq!(counted, want, "saved again: {again}");
    }
}

/// A window that never read the word of Holon takes it out unseen.
#[test]
fn a_person_took_out_only_a_word_that_the_window_had_read() {
    for has_read in [true, false] {
        let mut ledger = Ledger::default();
        let word = ledger.type_word(Side::Holon, false);
        let over = ledger.type_word(Side::Editor, false);
        ledger.entered([&word]);
        let text = |word: &str| format!("#+ID: p1\n#+TITLE: page\n- {word} <<l3>>\n");
        let (was, now) = (text(&word), text(&over));
        ledger.saw_file(&was);
        assert!(!ledger.a_person_took_out(&word));
        let none = BTreeSet::new();
        let read = if has_read { &*was } else { "" };
        let saver = Saver {
            base: "",
            program: 0,
            opened: read,
            opened_at: 0,
            slot: false,
            slot_reads: &none,
        };
        ledger.save_begins();
        ledger.editor_saves(&was, read, read, &now, &none, &saver);
        assert_eq!(ledger.a_person_took_out(&word), has_read);
    }
}

/// An old word goes without a notice only when Holon typed over it, the window
/// never read the later word, the last sync had that one, it or a still later
/// one stands, and nobody typed on the line of the old one. The typed word is
/// never excused.
#[test]
fn an_old_word_goes_in_silence_only_under_a_word_of_the_last_sync() {
    let text = |word: &str| format!("#+ID: p1\n#+TITLE: page\n- {word} <<l1>>\n");
    for form in 0..64 {
        let [by_holon, unread, synced, stands, typed, edited_since] =
            [1, 2, 4, 8, 16, 32].map(|bit| form & bit != 0);
        let mut ledger = Ledger::default();
        let old = ledger.type_word(Side::Editor, false);
        let now = ledger.type_word(Side::Holon, false);
        ledger.entered([&old, &now]);
        if by_holon {
            ledger.holon_typed_over([old.clone()]);
        }
        let read = text(&if unread {
            old.clone()
        } else {
            format!("{old} {now}")
        });
        let saver = Saver {
            opened: &read,
            opened_at: 9,
            ..Saver::nobody()
        };
        let known = if synced { text(&now) } else { String::new() };
        let new = ledger.type_word(Side::Editor, false);
        let saved = text(&if typed {
            format!("{old} {new}")
        } else {
            old.clone()
        });
        ledger.save_begins();
        ledger.editor_saves("", &known, &read, &saved, &BTreeSet::new(), &saver);
        let last = if edited_since {
            ledger.type_word(Side::Holon, false)
        } else {
            now
        };
        let line = [(
            EntityUri::block("l1"),
            words_in(if stands { &last } else { "" }),
        )];
        let away = |word| ledger.words[word].under_a_synced_word(&line, &words_in(&last));
        assert_eq!(away(&old), form % 32 == 15, "form {form}");
        assert!(!away(&new), "form {form}");
    }
}

/// All cases, not a PBT: the known fault needs the word in the older records of
/// a crash since the last rest and in a copy for safety, and no other lost
/// word. Each case is red.
#[test]
fn a_lost_word_is_of_the_old_base_only_in_a_copy_for_safety() {
    let at = ".holon/kept/page.kept-1.outline";
    for bits in 0..128 {
        let [
            in_base,
            in_copy,
            for_safety,
            one_more,
            closed,
            in_second,
            rest_between,
        ] = [1, 2, 4, 8, 16, 32, 64].map(|bit| bits & bit != 0);
        let mut ledger = Ledger::default();
        let word = ledger.type_word(Side::Holon, false);
        ledger.entered([&word]);
        ledger.records_went_back(in_base.then(|| word.clone()));
        if rest_between {
            ledger.old_base.clear();
        }
        ledger.records_went_back(in_second.then(|| word.clone()));
        if one_more {
            let other = ledger.type_word(Side::Holon, false);
            ledger.entered([&other]);
        }
        let mut disk = SimDisk::default();
        let text = if in_copy { word.as_str() } else { "" };
        disk.create(at, &format!("- {text} <<l1>>\n"));
        let page = super::case::page_id();
        let at = FileKey::parse(at).unwrap();
        let notices = [Notice {
            about: About::File(at.clone()),
            what: What::KeptCopy {
                at,
                lost: Vec::new(),
                page: for_safety.then(|| PageOfCopy::HasBoth(page.clone())),
                saved: None,
            },
            question: None,
        }];
        let store = SimStore::default();
        let shown: &[Notice] = if closed { &[] } else { &notices };
        if closed {
            ledger.closed_for_safety = words_for_safety(&disk, &notices);
        }
        let end = ledger.check_no_loss(&store, &page, Some(""), &disk, shown, &BTreeSet::new());
        let told = in_copy && !for_safety && !closed;
        assert_eq!(end.is_ok(), told && !one_more, "{bits:07b} {end:?}");
        let known = end.is_err_and(|red| red.ends_with(OLD_BASE_TOLD_AS_BOTH));
        let in_a_base = in_second || in_base && !rest_between;
        let is_known = in_a_base && in_copy && for_safety && !one_more;
        assert_eq!(known, is_known, "{bits:07b}");
    }
}

/// A word that only the last sync has is no loss while the user is asked.
#[test]
fn a_word_of_the_last_sync_waits_only_for_an_open_question() {
    for asked in [false, true] {
        let mut ledger = Ledger::default();
        let word = ledger.type_word(Side::Editor, false);
        ledger.entered([&word]);
        if asked {
            ledger.in_question = BTreeSet::from([word.clone()]);
        }
        let (store, page) = (SimStore::default(), super::case::page_id());
        let disk = SimDisk::default();
        let end = ledger.check_no_loss(&store, &page, None, &disk, &[], &BTreeSet::new());
        assert_eq!(end.is_ok(), asked, "{end:?}");
        assert_eq!(ledger.absent_by.contains_key(&word), asked);
    }
}

/// An old window saves a word again that another program typed over, in a text
/// that nobody can read: the word stays away only when the window typed
/// nothing.
#[test]
fn a_word_in_an_unreadable_text_stays_away_only_as_opened() {
    let text = |line: &str| format!("#+ID: p1\n#+TITLE: page\n- {line} <<l1>>\n");
    for typed in [false, true] {
        let mut ledger = Ledger::default();
        let old = ledger.type_word(Side::Editor, false);
        let over = ledger.type_word(Side::Editor, false);
        ledger.entered([&old]);
        let (was, now) = (text(&old), text(&over));
        let garbled = format!("{was}garbled\n");
        assert!(read_outline(&garbled).is_err());
        let saved = format!("{garbled}{}", if typed { "more\n" } else { "" });
        let none = BTreeSet::new();
        let saver = |program, opened, slot| Saver {
            base: "",
            program,
            opened,
            opened_at: 0,
            slot,
            slot_reads: &none,
        };
        ledger.save_begins();
        ledger.editor_saves(&was, &was, &was, &now, &none, &saver(0, &was, false));
        ledger.save_begins();
        ledger.editor_saves("", "", &garbled, &saved, &none, &saver(1, &garbled, true));
        let away = ledger.words[&old].away(|word| *word == over);
        assert_eq!(away, !typed, "typed {typed}");
        assert_eq!(ledger.unreadable_as_opened, u64::from(!typed));
    }
}

/// A person takes the word out of the page, a program saves a text with it, and
/// Holon brings the page back. Only a slot that had the word before leaves it
/// away: a save into the page, or a new word in the slot, puts it back.
#[test]
fn a_slot_that_keeps_a_word_puts_it_not_back_into_the_page() {
    for (into_slot, had_it) in [(true, true), (true, false), (false, true), (false, false)] {
        let mut ledger = Ledger::default();
        ledger.saw_file("");
        let word = ledger.type_word(Side::Holon, false);
        let text = format!("- {word} <<l1>>\n");
        ledger.entered([&word]);
        let none = BTreeSet::new();
        ledger.save_begins();
        ledger.editor_saves(&text, &text, &text, "", &none, &Saver::nobody());
        assert_eq!(ledger.words[&word].excused, Some(Why::Removed));
        ledger.save_begins();
        let saver = Saver {
            opened: &text,
            slot: into_slot,
            ..Saver::nobody()
        };
        let before = if had_it { text.as_str() } else { "" };
        ledger.editor_saves(before, before, &text, &text, &none, &saver);
        ledger.back(&BTreeSet::from([word.clone()]), true, &none, &none);
        let stays_away = ledger.words[&word].excused.is_some();
        assert_eq!(stays_away, into_slot && had_it, "{into_slot} {had_it}");
    }
}

/// One program types over a word, an old window can save it as it opened it,
/// a third save can take it out again, and that save goes unread with the file:
/// only then the word needs its excuse again.
#[test]
fn a_word_taken_out_of_a_deleted_file_is_away_for_good() {
    let none = BTreeSet::new();
    for form in 0..4 {
        let [old_window, taken_out] = [1, 2].map(|bit| form & bit != 0);
        let mut ledger = Ledger::default();
        let old = ledger.type_word(Side::Editor, false);
        let over = ledger.type_word(Side::Editor, false);
        ledger.entered([&old]);
        let text = |word: &str| format!("#+ID: p1\n#+TITLE: page\n- {word} <<l3>>\n");
        let (was, new) = (text(&old), text(&over));
        let saver = |program, opened| Saver {
            program,
            opened,
            ..Saver::nobody()
        };
        ledger.save_begins();
        ledger.editor_saves(&was, "", &was, &new, &none, &saver(1, &was));
        if old_window {
            ledger.save_begins();
            ledger.editor_saves(&new, "", &was, &was, &none, &saver(2, &was));
        }
        ledger.save_begins();
        if taken_out {
            let page = if old_window { &was } else { &new };
            ledger.editor_saves(page, "", &new, &new, &none, &saver(3, &new));
        }
        let before = ledger.words[&old].clone();
        ledger.take_back(ledger.by);
        let again = ledger.words[&old].away_only_beside_since(&before);
        assert_eq!(again, old_window && taken_out, "form {form}");
    }
}
