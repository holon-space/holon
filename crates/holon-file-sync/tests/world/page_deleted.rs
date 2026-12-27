//! Holon deletes the page: its file goes with it, except when a program saved
//! a text that the removal did not know.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::time::Duration;

use holon_api::EntityUri;
use holon_file_sync::Event;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::notice::About;
use holon_file_sync::notice::Answer;
use holon_file_sync::notice::By;
use holon_file_sync::notice::Choice;
use holon_file_sync::notice::Notice;
use holon_file_sync::notice::What;
use holon_file_sync::record::Base;
use holon_file_sync::record::Cause;
use holon_file_sync::record::FileRecord;
use holon_file_sync::record::Holds;
use holon_file_sync::record::Loaded;
use holon_file_sync::record::Overruled;
use holon_file_sync::record::RecordChange;
use holon_file_sync::record::Refusal;
use holon_file_sync::record::SlotRow;
use holon_file_sync::record::TakenText;
use holon_file_sync::store_port::StoreVersion;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::Reason;
use holon_file_sync::types::Stamp;
use holon_file_sync::types::TextHash;
use holon_file_sync::types::WallTime;

use super::calls::Kind;
use super::case::Action;
use super::case::Case;
use super::case::Expect;
use super::case::FILE;
use super::case::Odd;
use super::case::SaveHow;
use super::case::page_id;
use super::disk::Fault;
use super::editors::HolonOp;
use super::editors::TextOp;
use super::fault_cases::Example;
use super::fault_cases::Extra;
use super::fault_cases::after;
use super::fault_cases::both;
use super::fault_cases::holon;
use super::fault_cases::late;
use super::fault_cases::open;
use super::fault_cases::release;
use super::fault_cases::save;
use super::fault_cases::typed;
use super::format::read_outline;
use super::late_deletion::AtDeletion;
use super::notices::gone_with_news;
use super::oracle::Ledger;
use super::oracle::Why;
use super::oracle::words_in;
use super::places::To;
use super::property::Start;
use super::property::Want;
use super::records::SimRecords;
use super::sides::SHOWN_IN_COPY_OF_DELETED;
use super::store::StoreState;

/// A whole page or a whole file went at the first look after a start.
pub const WENT_AT_START: Want = Want::Has("what went at the start", |n| {
    matches!(n.what, What::GoneAtStart { .. })
});

pub const REMOVAL_RAN: &str = "a removal of Holon took the file off";
pub const HELD_BACK: &str = "a save held the removal of a deleted page back";
pub const BACK_AFTER_START: &str = "the page came back after a start that found it deleted";
pub const CAME_BACK: &str = "Holon brings its deleted page back";
pub const AHEAD_OF_RECORDS: &str =
    "Holon deletes a page whose file has a text that only the lost commits knew";
pub const NEVER_READ: &str = "a deleted page is live, and its file was never read before";
pub const NEW_FILE: &str = "a deleted page is live, and its file is new after the removal";
/// The person deleted the file and Holon the page.
pub const ONLY_SLOT_NAMES_IT: &str =
    "a deleted page is live by a new file, and only the row of a slot still names the page";
pub const READ_AFTER_ROW: &str = "a deleted page is live by a save before the end of the last row that names it, and the first read came after that end";
pub const STORE_BEHIND: &str = "a deleted page is live, and a crash took its store back";
pub const WHOLE_LATER: &str =
    "a deleted page is live by the whole text of a cut save, and its file is new after the removal";
pub const READABLE_LATER: &str = "a deleted page is live by the first readable save, after a text that is no outline, and its file is new after the removal";
pub const VALUE_OF_DELETED: &str =
    "a value of Holon that no file had goes with the page that the same user deleted";
pub const PLACES_OF_DELETED: &str =
    "places of Holon that no file had go with the page that the same user deleted";
pub const SAVE_STAYS: &str = "a save beside a removal of Holon that did nothing";
pub const MADE_LATER: &str =
    "a deleted page is live, and its file was made after a start that found nothing of the page";
pub const STOP_NEVER_READ: &str =
    "a stop leaves the file of a deleted page, and the file was never read before";
pub const STOP_NO_BASE: &str =
    "a stop leaves the file of a deleted page, and no base tells if the file has news";
pub const LAST_SYNC_SAVED: &str =
    "a program saves the last sync, or it without some ids, over the record of a deleted page";
pub const BOTH_DELETED: &str = "a page and the file of a save on it are both deleted";
/// The core has no answer yet for a live page whose file a person deleted
/// beside the page.
pub const WAITS_FOR_JOIN: &str =
    "waits for the join: a deleted page is back, and a person deleted its file";

pub const ASKED_AND_WRITTEN: &str =
    "a page without its file is asked about, and the answer writes the file";
/// The core cannot tell this page from one that nobody touched.
pub const BACK_UNSEEN: &str =
    "a page that was deleted and back before a view goes with its deleted file";
pub const SIGHT_LOST: &str =
    "a page goes with its deleted file after a crash took the view of its deletion";

/// The core knows the text of the last sync only, and the file went with the
/// text over it.
pub const TYPED_OVER_UNREAD: &str = "a person deletes the file with a save that Holon did not read";
pub const LINE_GOES_WITH_FILE: &str =
    "a person deletes the file with a line that the store does not have";
pub const ANSWERED_TEXT_GOES: &str =
    "a person deletes the file with a text that an answer put aside";
pub const BAD_LINE_WITHOUT_FILE: &str =
    "a line that the format cannot write, on a page that is asked about without its file";
pub const SEEN_NOT_SAVED: &str =
    "a crash takes the deletion of a page that a job saw, before a record had it";
pub const ASKED_OLDER: &str = "a page of an older store is asked about without its file";
pub const STOP_WITHOUT_FILE: &str = "a stop leaves a page without the file that a person deleted";

/// What there is of the page.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PageEnd {
    pub live: bool,
    pub file: bool,
    pub record: bool,
}

fn about_page(n: &Notice) -> bool {
    match &n.about {
        About::Page(page) | About::Line(page) => *page == page_id(),
        _ => false,
    }
}

pub fn page_lives_on(n: &Notice) -> bool {
    n.what == What::Overruled(Overruled::Life) && about_page(n)
}

pub fn tells_copy(n: &Notice) -> bool {
    matches!(n.what, What::KeptCopy { .. })
}

/// For how long Holon keeps the row of a slot.
const ROW_STANDS_MS: i64 = 600_000;

fn row_is_old(saved: WallTime, ended: WallTime) -> bool {
    ended.0 - saved.0 >= ROW_STANDS_MS
}

/// The commit has a record of the file with a base. The mark of a take-in
/// says only that a read began.
fn names_file(changes: &[RecordChange], file: &FileKey) -> bool {
    changes.iter().any(|change| match change {
        RecordChange::Record(record) => record.file == *file && record.base != Base::None,
        _ => false,
    })
}

/// A record of the file or a row of a slot of the page is saved.
fn stands(saved: &Loaded, file: &FileKey) -> bool {
    has_record(saved, file) || saved.slots.iter().any(|row| row.page == page_id())
}

fn has_record(saved: &Loaded, file: &FileKey) -> bool {
    saved.files.iter().any(|r| r.file == *file)
}

/// A slot of the page has a text that Holon had not decided on.
pub fn unread_in_slot(saved: &Loaded, text: impl Fn(&SlotName) -> Option<TextHash>) -> bool {
    let mut rows = saved.slots.iter().filter(|row| row.page == page_id());
    rows.any(|row| text(&row.name).is_some_and(|text| text != row.decided.1))
}

/// `saved` without the refusal of a text at `file` that nobody can read and
/// that no sync ever had.
fn without_unread_refusal(saved: &Loaded, file: &FileKey) -> Loaded {
    let unread = |r: &FileRecord| {
        r.file == *file
            && r.base == Base::None
            && (r.refusal.as_ref())
                .is_some_and(|x| matches!(x.cause, Cause::CutInLetter | Cause::NoPage(_)))
    };
    let mut saved = saved.clone();
    saved.files.retain(|r| !unread(r));
    saved
}

/// What `names` finds at a save. After a save that nobody can read, the refusal
/// of its text is not counted.
fn stands_at_save(
    names: fn(&Loaded, &FileKey) -> bool,
    unread_before: bool,
    saved: &Loaded,
    file: &FileKey,
) -> bool {
    match unread_before {
        true => names(&without_unread_refusal(saved, file), file),
        false => names(saved, file),
    }
}

/// What is left of a page at a start.
pub struct Left<'a> {
    pub deleted: bool,
    pub file: bool,
    pub saved: &'a Loaded,
}

/// A start finds the deletion of the page, and no file and nothing saved of it:
/// a file that comes later is new.
fn nothing_left(left: &Left<'_>, file: &FileKey) -> bool {
    left.deleted && !left.file && !stands(left.saved, file)
}

/// What a person still wants from a save: nothing when the page and its file
/// are both deleted.
pub fn still_wanted(expect: Option<Expect>, both_deleted: bool) -> Option<Expect> {
    expect.filter(|e| !(both_deleted && matches!(e, Expect::File(_))))
}

/// The saved store lacks a change that the record of the page names.
pub fn lacks_known(known: Option<&StoreVersion>, saved: &StoreState) -> bool {
    known.is_some_and(|known| !saved.contains(known))
}

/// The file that a removal took off, and what the commits did since then.
#[derive(Debug, Clone)]
struct Taken {
    slot: SlotName,
    /// A person deleted the file, so only its record can still name the page.
    by_person: bool,
    /// Only the row of a question about the page named it at the deletion.
    by_row: bool,
    /// At the first save after the end the row of a slot named the page.
    slot_named_it: bool,
    record_ended: bool,
    /// The commit that ended the row of the slot came at its time.
    row_ended: bool,
    /// The first save of a program since then came after the end of the
    /// removal.
    saved_after_end: Option<bool>,
    /// The first read since a save before the end came after it, and nothing
    /// named the page then.
    read_after_end: Option<bool>,
    /// Before that one the page file had a text that nobody can read: the count
    /// of a page that is live by the save after it.
    unread_before: Option<&'static str>,
}

impl Taken {
    fn new(slot: SlotName) -> Self {
        Self {
            slot,
            by_person: false,
            by_row: false,
            slot_named_it: false,
            record_ended: false,
            row_ended: false,
            saved_after_end: None,
            read_after_end: None,
            unread_before: None,
        }
    }

    /// Not Holon took the file off, and its record ended.
    fn without_file() -> Self {
        Self {
            by_person: true,
            record_ended: true,
            row_ended: true,
            ..Self::new(SlotName(String::new()))
        }
    }

    /// `stands`: a record of the file is saved, or, after a removal of Holon,
    /// a row of a slot of the page.
    fn at_end(&self, stands: bool) -> bool {
        self.record_ended && self.row_ended && !stands
    }

    fn is_new_file(&self) -> bool {
        self.saved_after_end == Some(true) || self.is_read_late()
    }

    /// Only the row of a slot that Holon took off, or of a question, can end
    /// beside a save.
    fn is_read_late(&self) -> bool {
        (!self.by_person || self.by_row)
            && planted_faults::fault!(
                "holon-file-sync::world-a-save-before-the-end-of-a-row-was-always-read",
                self.read_after_end == Some(true),
                false
            )
    }
}

/// What the ports showed about the file of a page that Holon deletes.
#[derive(Debug, Default, Clone)]
pub struct RemovalSeen {
    /// The record of the file ended, and no commit made a new one.
    record_ended: bool,
    /// A commit named the file, at any time.
    pub file_named: bool,
    /// This run started on a store that lacks a change that the record names,
    /// and no commit had the record since: the store cannot prove a deletion.
    pub store_behind: bool,
    rows_saved: BTreeMap<SlotName, WallTime>,
    never_named: bool,
    pub at_deletion: AtDeletion,
    /// `store_behind` when Holon deleted the page.
    unknown: bool,
    /// A start since the deletion found nothing of the page.
    nothing_at_start: bool,
    taken: Option<Taken>,
    /// The person closed the note that the deleted page lives.
    note_closed: bool,
    /// A program saved while the row of the question about the page stood.
    early_save: bool,
    /// The first read since then came after the end of that row.
    early_read: Option<bool>,
}

impl RemovalSeen {
    pub fn page_deleted(&mut self) {
        self.nothing_at_start = false;
        self.never_named = !self.file_named;
        self.unknown = self.store_behind;
        // The page had no file any more, so a file that comes is new.
        self.taken = planted_faults::fault!(
            "holon-file-sync::judge-forgets-that-the-record-ended-before-the-deletion",
            self.record_ended,
            false
        )
        .then(Taken::without_file);
        self.at_deletion = AtDeletion::default();
        self.note_closed = false;
        (self.early_save, self.early_read) = (false, None);
    }

    /// The last commits are gone, and `saved` is what is left: the core knows
    /// only the file that it names.
    /// A page that is `deleted` comes back in silence only when neither a
    /// record nor the row of a slot is left that names it. `true`: this is so.
    pub fn records_lost(&mut self, saved: &Loaded, file: &FileKey, deleted: bool) -> bool {
        self.record_ended &= !has_record(saved, file);
        let names = |r: &FileRecord| r.file == *file && r.base != Base::None;
        self.file_named = saved.files.iter().any(names);
        let nothing_names = deleted
            && !self.file_named
            && !stands(saved, file)
            && planted_faults::fault!(
                "holon-file-sync::world-records-that-go-back-name-each-deleted-page",
                true,
                false
            );
        self.never_named |= nothing_names;
        nothing_names
    }

    pub fn note_closed(&mut self, closed: &Notice) {
        self.note_closed |= page_lives_on(closed);
    }

    /// A note says that the deleted page lives, or did until the person closed
    /// it.
    fn told(&self, notices: &[Notice]) -> bool {
        self.note_closed || notices.iter().any(page_lives_on)
    }

    pub fn started(&mut self, left: &Left<'_>, file: &FileKey) {
        self.nothing_at_start |= nothing_left(left, file);
    }

    /// At a stop the file of the deleted page is still there, because Holon
    /// did not know it yet.
    pub fn leaves_file_at_stop(&self, deleted: bool) -> bool {
        deleted && self.never_named
    }

    /// The core deleted the page, which lived again, because a person deleted
    /// its file: Holon's own deletion is no longer the last one.
    pub fn went_with_file(&mut self) {
        let taken = planted_faults::fault!(
            "holon-file-sync::judge-a-page-that-went-with-its-file-is-still-deleted-by-holon",
            true,
            false
        );
        if taken {
            // The job before this one can have ended the record of the file.
            self.taken = Some(Taken {
                record_ended: self.record_ended,
                ..Taken::without_file()
            });
        }
    }

    pub fn ran(&mut self, slot: SlotName) {
        self.unknown = false;
        self.taken = Some(Taken::new(slot));
    }

    pub fn records_saved(&mut self, changes: &[RecordChange], file: &FileKey, now: WallTime) {
        self.file_named |= names_file(changes, file);
        for change in changes {
            match change {
                RecordChange::Slot(row) => {
                    self.rows_saved.entry(row.name.clone()).or_insert(now);
                }
                RecordChange::Record(record) if record.file == *file => {
                    self.record_ended = false;
                    self.store_behind = false;
                }
                _ => {}
            }
            // The record ends without a removal: a program had taken the file
            // off.
            if matches!(change, RecordChange::End { file: ended, .. } if ended == file) {
                self.record_ended = true;
                self.taken.get_or_insert_with(|| Taken {
                    record_ended: false,
                    ..Taken::without_file()
                });
            }
            if matches!(change, RecordChange::EndNoFile(page) if *page == page_id())
                && planted_faults::fault!(
                    "holon-file-sync::world-the-end-of-a-question-row-names-the-page-for-ever",
                    true,
                    false
                )
            {
                let saved = self.early_save.then_some(false);
                let read = self.early_read;
                self.taken.get_or_insert_with(|| Taken {
                    by_person: true,
                    by_row: true,
                    record_ended: true,
                    row_ended: true,
                    saved_after_end: saved,
                    read_after_end: read,
                    ..Taken::new(SlotName(String::new()))
                });
            }
            let Some(taken) = &mut self.taken else {
                continue;
            };
            match change {
                RecordChange::End { file: ended, .. } if ended == file => {
                    taken.record_ended = true;
                }
                RecordChange::EndSlot(name) if *name == taken.slot => {
                    let saved = self.rows_saved.get(name);
                    taken.row_ended = saved.is_some_and(|saved| row_is_old(*saved, now));
                }
                _ => {}
            }
        }
    }

    /// `unread`: the count for a text that Holon never takes in; it replaces
    /// the save before it.
    pub fn page_saved(&mut self, saved: &Loaded, file: &FileKey, unread: Option<&'static str>) {
        let Some(taken) = &mut self.taken else {
            self.early_save |= unread.is_none();
            return;
        };
        if unread.is_some() {
            if taken.saved_after_end != Some(true) {
                (taken.unread_before, taken.saved_after_end) = (unread, None);
                taken.read_after_end = None;
            }
            return;
        }
        if taken.saved_after_end.is_some() {
            return;
        }
        // Beside the row, the record of a text that nobody can read names no
        // page.
        let unread_before = taken.unread_before.is_some()
            || planted_faults::fault!(
                "holon-file-sync::world-a-refused-text-names-the-page-of-a-question",
                taken.by_row,
                false
            );
        let only_record = planted_faults::fault!(
            "holon-file-sync::world-a-slot-names-the-page-after-its-record",
            taken.by_person,
            false
        );
        let names = if only_record { has_record } else { stands };
        let at_end = taken.at_end(stands_at_save(names, unread_before, saved, file));
        taken.slot_named_it = at_end && stands_at_save(stands, unread_before, saved, file);
        taken.saved_after_end = Some(at_end);
    }

    /// A read showed the page file to the core. A row has ended for the core
    /// when it asked for that commit: `asked` are the open ones.
    pub fn page_read(
        &mut self,
        records: &SimRecords,
        file: &FileKey,
        asked: &[Vec<RecordChange>],
        now: WallTime,
    ) {
        let first = match &self.taken {
            Some(taken) => taken.saved_after_end == Some(false) && taken.read_after_end.is_none(),
            None => self.early_save && self.early_read.is_none(),
        };
        if !first {
            return;
        }
        let (mut ahead, mut records) = (self.clone(), records.clone());
        for changes in asked {
            ahead.records_saved(changes, file, now);
            records.commit(changes);
        }
        let stands = stands(&records.disk, file);
        let at_end = Some(ahead.taken.is_some_and(|taken| taken.at_end(stands)));
        match &mut self.taken {
            Some(taken) => taken.read_after_end = at_end,
            None => self.early_read = at_end,
        }
    }

    fn permits(&self) -> Permits {
        Permits {
            no_save: self.unknown,
            no_note: self.never_named
                || self.taken.as_ref().is_some_and(Taken::is_new_file)
                || self.nothing_at_start
                || self.unknown,
        }
    }
}

/// Why a deleted page can be live again without what the check wants else.
#[derive(Debug, Default, Clone, Copy)]
struct Permits {
    /// The core cannot know the deletion.
    no_save: bool,
    /// Or the file is new for the core.
    no_note: bool,
}

/// Holon wants that nothing of the page is there: its last edit is the
/// deletion.
fn wants_page_gone(expect: Option<&Expect>) -> bool {
    matches!(expect, Some(Expect::Holon(page)) if page.is_empty())
}

/// The file overrules the deletion, the last edit of Holon. `gone`: this
/// deletion is still wanted.
fn file_overrules(live: bool, permits: Permits, gone: bool) -> bool {
    live && (permits.no_note || gone)
}

/// Nobody can read this text of the page file: the count for the save after
/// it. A page that lives took a text in before a garbled one.
pub fn unread(cut: bool, garbled: bool, deleted: bool) -> Option<&'static str> {
    if cut {
        return Some(WHOLE_LATER);
    }
    (garbled && deleted).then_some(READABLE_LATER)
}

#[test]
fn a_garbled_text_is_no_save_only_while_the_page_is_deleted() {
    for form in 0..8 {
        let [cut, garbled, deleted] = [1, 2, 4].map(|bit| form & bit != 0);
        let wanted = match (cut, garbled, deleted) {
            (true, ..) => Some(WHOLE_LATER),
            (_, true, true) => Some(READABLE_LATER),
            _ => None,
        };
        assert_eq!(unread(cut, garbled, deleted), wanted, "{form}");
    }
}

/// The save is still one since the last removal, after a change of the page
/// file ended.
pub fn save_stays(saved: bool, removes: bool, did_nothing: bool) -> bool {
    saved && (!removes || did_nothing)
}

#[test]
fn only_a_removal_that_did_something_has_no_save_after_it() {
    for form in 0..4 {
        let [removes, did_nothing] = [1, 2].map(|bit| form & bit != 0);
        let ends = removes && !did_nothing;
        assert_eq!(save_stays(true, removes, did_nothing), !ends, "{form}");
        assert!(!save_stays(false, removes, did_nothing));
    }
}

/// Holon deleted the line after it set the value, and a save of a program
/// brought the page back. `told`: a note says so.
pub fn went_with_its_page(told: bool, deleted: &BTreeSet<EntityUri>, id: &EntityUri) -> bool {
    told && deleted.contains(id)
}

#[test]
fn a_value_goes_with_its_page_only_when_a_note_tells_it_and_holon_set_it_before() {
    let [l1, l2] = ["l1", "l2"].map(EntityUri::block);
    let deleted = BTreeSet::from([l1.clone()]);
    let goes = [(true, &l1), (true, &l2), (false, &l1), (false, &l2)]
        .map(|(told, id)| went_with_its_page(told, &deleted, id));
    assert_eq!(goes, [true, false, false, false]);
}

#[test]
fn only_an_empty_page_of_holon_wants_that_the_page_is_gone() {
    let line = ((0, "w1".into(), None), None);
    assert!(wants_page_gone(Some(&Expect::Holon(Vec::new()))));
    assert!(!wants_page_gone(Some(&Expect::Holon(vec![line]))));
    assert!(!wants_page_gone(Some(&Expect::File(Vec::new()))));
    assert!(!wants_page_gone(None));
}

#[test]
fn a_deleted_page_comes_back_without_a_note_only_where_the_core_cannot_know() {
    for form in 0..16 {
        let [never_named, new_file, unknown, nothing_at_start] =
            [1, 2, 4, 8].map(|bit| form & bit != 0);
        let seen = RemovalSeen {
            never_named,
            unknown,
            nothing_at_start,
            taken: Some(Taken {
                saved_after_end: Some(new_file),
                ..Taken::new(SlotName("s1".into()))
            }),
            ..RemovalSeen::default()
        };
        let permits = seen.permits();
        assert_eq!(permits.no_save, unknown, "{seen:?}");
        let no_note = never_named || new_file || unknown || nothing_at_start;
        assert_eq!(permits.no_note, no_note, "{seen:?}");
        assert_eq!(file_overrules(true, permits, false), no_note);
        assert!(file_overrules(true, permits, true));
        assert!(!file_overrules(false, permits, true));
    }
}

#[test]
fn a_deleted_page_is_told_only_by_its_own_note_since_the_deletion() {
    let note = |what, about| Notice {
        about,
        what,
        question: None,
    };
    let life = || What::Overruled(Overruled::Life);
    let page = || About::Line(page_id());
    let line = About::Line(EntityUri::block("l1"));
    for (closed, own) in [
        (note(life(), page()), true),
        (note(life(), line), false),
        (note(What::PutBack, page()), false),
    ] {
        let mut seen = RemovalSeen::default();
        assert!(!seen.told(&[]));
        assert_eq!(seen.told(std::slice::from_ref(&closed)), own);
        seen.note_closed(&closed);
        assert_eq!(seen.told(&[]), own, "{closed:?}");
        seen.page_deleted();
        assert!(!seen.told(&[]));
    }
}

#[test]
fn a_store_is_behind_only_without_a_change_that_the_record_names() {
    let saved = StoreState {
        version: BTreeMap::from([(1, 2)]),
        ..StoreState::default()
    };
    let behind = |known: &str| lacks_known(Some(&StoreVersion(known.into())), &saved);
    assert!(behind("1=3"));
    assert!(behind("1=2,2=1"));
    assert!(!behind("1=2"));
    assert!(!lacks_known(None, &saved));
}

fn record() -> RecordChange {
    let (disk, store) = super::property::first_state(Start::BaseNoPage, &mut Ledger::default());
    let record = super::property::first_record(Start::BaseNoPage, &disk, &store);
    RecordChange::Record(record.unwrap().into())
}

#[test]
fn a_store_behind_the_record_is_unknown_until_the_record_is_saved() {
    let file = FileKey::parse(FILE).unwrap();
    let other = FileKey::parse("other.outline").unwrap();
    let unknown = |seen: &RemovalSeen| {
        let mut seen = seen.clone();
        seen.page_deleted();
        seen.permits().no_save
    };
    let end = |file| RecordChange::End {
        file,
        page: page_id(),
    };
    let mark = |file| RecordChange::Mark {
        file,
        text: TakenText::Known(TextHash::of("a")),
        old_title: None,
    };
    let mut seen = RemovalSeen {
        file_named: true,
        ..RemovalSeen::default()
    };
    assert!(!unknown(&seen));
    seen.store_behind = true;
    seen.records_saved(&[end(file.clone()), mark(file.clone())], &file, WallTime(0));
    assert!(unknown(&seen));
    seen.records_saved(&[record()], &other, WallTime(0));
    assert!(unknown(&seen));
    let mut removed = seen.clone();
    removed.page_deleted();
    removed.ran(SlotName("s1".into()));
    assert!(!removed.permits().no_save);
    seen.records_saved(&[record()], &file, WallTime(0));
    assert!(!unknown(&seen));
}

#[test]
fn a_page_is_never_named_only_without_a_commit_of_its_file_before_the_deletion() {
    let file = FileKey::parse(FILE).unwrap();
    let mut seen = RemovalSeen::default();
    seen.page_deleted();
    assert!(seen.permits().no_note);
    seen.records_saved(&[record()], &file, WallTime(0));
    assert!(seen.permits().no_note);
    seen.records_saved(
        &[RecordChange::EndSlot(SlotName("s1".into()))],
        &file,
        WallTime(0),
    );
    seen.page_deleted();
    assert!(!seen.permits().no_note);
    let RecordChange::Record(named) = record() else {
        unreachable!("it is a record")
    };
    let named = (*named).clone();
    let mut unread = named.clone();
    unread.base = Base::None;
    for (left, no_note) in [(vec![named], false), (vec![unread], true), (vec![], true)] {
        seen.file_named = true;
        let saved = Loaded {
            files: left,
            ..Loaded::default()
        };
        seen.records_lost(&saved, &file, false);
        seen.page_deleted();
        assert_eq!(seen.permits().no_note, no_note, "{saved:?}");
    }
}

fn refusal(cause: Cause) -> Refusal {
    Refusal {
        cause,
        saw: None,
        names: BTreeSet::new(),
        page: None,
    }
}

#[test]
fn only_the_refusal_of_a_text_that_nobody_reads_without_a_base_is_left_out() {
    let RecordChange::Record(record) = record() else {
        unreachable!("it is a record")
    };
    let other = FileKey::parse("other.outline").unwrap();
    for form in 0..32 {
        let [here, no_base, refused, cut, garbled] = [1, 2, 4, 8, 16].map(|bit| form & bit != 0);
        let mut record = (*record).clone();
        if !here {
            record.file = other.clone();
        }
        if no_base {
            record.base = Base::None;
        }
        record.refusal = refused.then(|| {
            refusal(match (cut, garbled) {
                (true, _) => Cause::CutInLetter,
                (_, true) => Cause::NoPage(Reason("a bad line".into())),
                _ => Cause::Emptied,
            })
        });
        let saved = Loaded {
            files: vec![record],
            slots: vec![slot_row("s1", page_id())],
            ..Loaded::default()
        };
        let left = without_unread_refusal(&saved, &FileKey::parse(FILE).unwrap());
        assert_eq!(
            left.files.is_empty(),
            here && no_base && refused && (cut || garbled)
        );
        assert_eq!(left.slots, saved.slots);
    }
}

fn slot_row(name: &str, page: EntityUri) -> SlotRow {
    SlotRow {
        name: SlotName(name.into()),
        page,
        file: FileKey::parse(FILE).unwrap(),
        old: Base::None,
        new_ids: Vec::new(),
        decided: (
            Stamp {
                modified_ns: 0,
                size: 0,
                inode: 0,
            },
            TextHash::of("a"),
        ),
        came_off: WallTime(0),
        changed: None,
        back: BTreeSet::new(),
        pasted: BTreeSet::new(),
        copies: BTreeSet::new(),
        store: None,
        was_page_for: Duration::ZERO,
        holds: Holds::Own,
        read: None,
    }
}

#[test]
fn only_a_new_text_in_a_slot_of_the_page_is_unread() {
    for (of_page, text) in [false, true]
        .into_iter()
        .flat_map(|p| [None, Some("a"), Some("b")].map(|t| (p, t)))
    {
        let page = match of_page {
            true => page_id(),
            false => EntityUri::block("p2"),
        };
        let saved = Loaded {
            slots: vec![slot_row("s1", page)],
            ..Loaded::default()
        };
        let seen = unread_in_slot(&saved, |slot| {
            assert_eq!(slot.0, "s1");
            text.map(TextHash::of)
        });
        assert_eq!(seen, of_page && text == Some("b"), "{of_page} {text:?}");
    }
}

#[test]
fn a_removal_is_at_its_end_only_by_the_commits_of_its_own_file_and_slot() {
    let file = FileKey::parse(FILE).unwrap();
    let slot = |name: &str| SlotName(name.into());
    let saved = |at, name| (at, RecordChange::Slot(slot_row(name, page_id())));
    let end = |file: &FileKey| {
        let end = RecordChange::End {
            file: file.clone(),
            page: page_id(),
        };
        (2, end)
    };
    let end_slot = |at, name| (at, RecordChange::EndSlot(slot(name)));
    let after = |commits: Vec<(i64, RecordChange)>, left: &Loaded| {
        let mut seen = RemovalSeen {
            file_named: true,
            ..RemovalSeen::default()
        };
        seen.page_deleted();
        seen.ran(slot("s1"));
        for (at, change) in commits {
            seen.records_saved(&[change], &file, WallTime(at));
        }
        seen.page_saved(left, &file, None);
        seen
    };
    let new = |commits, left: &Loaded| after(commits, left).permits().no_note;
    let nothing = Loaded::default();
    let whole = || {
        vec![
            saved(0, "s1"),
            saved(5, "s1"),
            end(&file),
            end_slot(ROW_STANDS_MS, "s1"),
        ]
    };
    assert!(new(whole(), &nothing));
    let other = FileKey::parse("other.outline").unwrap();
    for (at, step) in [
        (2, end(&other)),
        (3, saved(0, "s1")),
        (3, end_slot(ROW_STANDS_MS - 1, "s1")),
    ] {
        let mut commits = whole();
        commits[at] = step;
        assert!(!new(commits, &nothing), "step {at}");
    }
    assert!(!new(whole().split_off(2), &nothing));
    let beside = vec![
        saved(0, "s1"),
        saved(0, "s2"),
        end(&file),
        end_slot(ROW_STANDS_MS, "s2"),
    ];
    assert!(!new(beside, &nothing));

    let RecordChange::Record(of_page) = record() else {
        unreachable!("it is a record")
    };
    let mut of_other = (*of_page).clone();
    of_other.file = other;
    let files = |record| Loaded {
        files: vec![record],
        ..Loaded::default()
    };
    let slots = |page| Loaded {
        slots: vec![slot_row("s3", page)],
        ..Loaded::default()
    };
    assert!(!new(whole(), &files((*of_page).clone())));
    assert!(new(whole(), &files(of_other)));
    assert!(!new(whole(), &slots(page_id())));
    assert!(new(whole(), &slots(EntityUri::block("p2"))));

    // A save before the end, cut or not, then the whole text: in its time or
    // after it. A whole save before the cut one changes nothing.
    for (late, sees_cut) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut seen = after(Vec::new(), &nothing);
        seen.page_deleted();
        seen.ran(slot("s1"));
        seen.page_saved(&nothing, &file, None);
        seen.page_saved(&nothing, &file, sees_cut.then_some(WHOLE_LATER));
        let (steps, mut refused) = (whole(), (*of_page).clone());
        for (at, change) in steps.into_iter().take(if late { 4 } else { 3 }) {
            seen.records_saved(&[change], &file, WallTime(at));
        }
        refused.base = Base::None;
        refused.refusal = Some(refusal(Cause::CutInLetter));
        seen.page_saved(&files(refused.clone()), &file, None);
        assert_eq!(seen.permits().no_note, late && sees_cut);
        // Without a cut save a refusal at the path counts as before.
        let refused = files(refused);
        assert!(!new(whole(), &refused));
        assert_eq!(stands_at_save(stands, sees_cut, &refused, &file), !sees_cut);
    }
    let mut cut_later = after(whole(), &nothing);
    cut_later.page_saved(&nothing, &file, Some(WHOLE_LATER));
    cut_later.page_saved(&files((*of_page).clone()), &file, None);
    assert!(cut_later.permits().no_note);
    let mut early = after(Vec::new(), &nothing);
    for (at, change) in whole() {
        early.records_saved(&[change], &file, WallTime(at));
    }
    early.page_saved(&nothing, &file, None);
    assert!(!early.permits().no_note);
    let mut again = after(whole(), &nothing);
    again.page_deleted();
    assert!(!again.permits().no_note);
}

#[test]
fn only_a_record_with_a_base_names_the_file() {
    let key = |name: &str| FileKey::parse(name).unwrap();
    let text = TakenText::Known(TextHash::of("a"));
    let mark = |file| RecordChange::Mark {
        file,
        text,
        old_title: None,
    };
    let slot = RecordChange::EndSlot(SlotName("s1".into()));
    let file = key(FILE);
    let with = |base| {
        let RecordChange::Record(record) = record() else {
            unreachable!("it is a record")
        };
        let mut record = (*record).clone();
        record.base = base;
        RecordChange::Record(record.into())
    };
    let damaged = Base::NotKnown(holon_file_sync::types::Reason("damaged".into()));
    assert!(names_file(&[slot.clone(), record()], &file));
    assert!(names_file(&[with(damaged)], &file));
    assert!(!names_file(&[with(Base::None)], &file));
    assert!(!names_file(&[slot.clone(), mark(file.clone())], &file));
    assert!(!names_file(&[record()], &key("other.outline")));
    assert!(!names_file(&[slot], &file));
}

#[test]
fn a_file_is_new_without_a_removal_only_after_the_end_of_its_own_record() {
    let file = FileKey::parse(FILE).unwrap();
    for ended in [None, Some("other.outline"), Some(FILE)] {
        let mut seen = RemovalSeen {
            file_named: true,
            ..RemovalSeen::default()
        };
        seen.page_deleted();
        let ends = ended.map(|ended| RecordChange::End {
            file: FileKey::parse(ended).unwrap(),
            page: page_id(),
        });
        seen.records_saved(ends.as_slice(), &file, WallTime(0));
        for form in 0..4 {
            let [recorded, in_slot] = [1, 2].map(|bit| form & bit != 0);
            let RecordChange::Record(of_page) = record() else {
                unreachable!("it is a record")
            };
            let saved = Loaded {
                files: recorded.then(|| (*of_page).clone()).into_iter().collect(),
                slots: (in_slot.then(|| slot_row("s1", page_id())))
                    .into_iter()
                    .collect(),
                ..Loaded::default()
            };
            let mut seen = seen.clone();
            seen.page_saved(&saved, &file, None);
            let new = ended == Some(FILE) && !recorded;
            assert_eq!(seen.permits().no_note, new, "{ended:?} {form}");
            let named = seen.taken.is_some_and(|taken| taken.slot_named_it);
            assert_eq!(named, new && in_slot, "{ended:?} {form}");
        }
    }
}

/// Holon deleted the page, a save brought it back, and the page went again or
/// not: only its own file that a person deleted makes the next file new.
#[test]
fn a_file_is_new_after_the_page_went_with_the_file_that_a_person_deleted() {
    let file = FileKey::parse(FILE).unwrap();
    for form in 0..8 {
        let [went, ended, ended_before] = [1, 2, 4].map(|bit| form & bit != 0);
        let mut seen = RemovalSeen {
            file_named: true,
            ..RemovalSeen::default()
        };
        seen.page_deleted();
        seen.ran(SlotName("s1".into()));
        seen.page_saved(&Loaded::default(), &file, None);
        seen.records_saved(&[record()], &file, WallTime(0));
        let end = RecordChange::End {
            file: file.clone(),
            page: page_id(),
        };
        if ended_before {
            seen.records_saved(std::slice::from_ref(&end), &file, WallTime(0));
        }
        if went {
            seen.went_with_file();
        }
        seen.records_saved(
            if ended {
                std::slice::from_ref(&end)
            } else {
                &[]
            },
            &file,
            WallTime(0),
        );
        seen.page_saved(&Loaded::default(), &file, None);
        assert_eq!(
            seen.permits().no_note,
            went && (ended || ended_before),
            "{form}"
        );
    }
}

#[test]
fn a_file_is_new_after_a_deletion_only_when_its_record_had_ended() {
    let file = FileKey::parse(FILE).unwrap();
    let none = Loaded::default();
    for form in 0..8 {
        let [ended, again, there] = [1, 2, 4].map(|bit| form & bit != 0);
        let mut seen = RemovalSeen::default();
        seen.records_saved(&[record()], &file, WallTime(0));
        let end = RecordChange::End {
            file: file.clone(),
            page: page_id(),
        };
        seen.records_saved(
            if ended {
                std::slice::from_ref(&end)
            } else {
                &[]
            },
            &file,
            WallTime(0),
        );
        if again {
            seen.records_saved(&[record()], &file, WallTime(0));
        }
        seen.page_deleted();
        let RecordChange::Record(of_page) = record() else {
            unreachable!("it is a record")
        };
        let one = Loaded {
            files: vec![(*of_page).clone()],
            ..Loaded::default()
        };
        seen.page_saved(if there { &one } else { &none }, &file, None);
        assert_eq!(seen.permits().no_note, ended && !again && !there, "{form}");
    }
}

/// A save before the end of the slot row; each read before or after that end,
/// beside another row of the page or not.
#[test]
fn a_save_before_the_end_of_a_row_is_new_only_when_no_read_showed_it_before() {
    let file = FileKey::parse(FILE).unwrap();
    let name = || SlotName("s1".into());
    let row = |name: &str| Loaded {
        slots: vec![slot_row(name, page_id())],
        ..Loaded::default()
    };
    for form in 0..16 {
        let [early, late, named, by_person] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let mut seen = RemovalSeen {
            file_named: true,
            ..RemovalSeen::default()
        };
        seen.page_deleted();
        seen.taken = Some(Taken {
            by_person,
            record_ended: true,
            ..Taken::new(name())
        });
        seen.rows_saved.insert(name(), WallTime(0));
        if by_person {
            // The record of the file ends after the save.
            seen.taken.as_mut().unwrap().record_ended = false;
        }
        seen.page_saved(&row("s1"), &file, None);
        let read = |seen: &mut RemovalSeen, disk: Loaded| {
            let mut records = SimRecords::default();
            records.disk = disk;
            seen.page_read(&records, &file, &[], WallTime(ROW_STANDS_MS));
        };
        if early {
            read(&mut seen, row("s1"));
        }
        let ends = [
            RecordChange::EndSlot(name()),
            RecordChange::End {
                file: file.clone(),
                page: page_id(),
            },
        ];
        seen.records_saved(&ends, &file, WallTime(ROW_STANDS_MS));
        if late {
            let left = if named { row("s2") } else { Loaded::default() };
            read(&mut seen, left);
            // The take-in of this text saves a record of its own.
            read(&mut seen, row("s3"));
        }
        let new = late && !early && !named && !by_person;
        assert_eq!(seen.permits().no_note, new, "{form}");
    }
}

/// The save comes before the row of the question ends, or after it; then a
/// record of the file stands or not, with a base or only a refused text.
#[test]
fn a_file_is_new_after_a_question_only_when_its_row_ended_before_the_save() {
    let file = FileKey::parse(FILE).unwrap();
    let RecordChange::Record(of_page) = record() else {
        unreachable!("it is a record")
    };
    let mut refused = (*of_page).clone();
    refused.base = Base::None;
    refused.refusal = Some(refusal(Cause::NoPage(Reason("no outline".into()))));
    let mut emptied = refused.clone();
    emptied.refusal = Some(refusal(Cause::Emptied));
    let records = [
        (None, true),
        (Some((*of_page).clone()), false),
        (Some(refused), true),
        (Some(emptied), false),
    ];
    for (record, names_nothing) in &records {
        for save_first in [false, true] {
            let mut seen = RemovalSeen {
                file_named: true,
                ..RemovalSeen::default()
            };
            seen.page_deleted();
            let saved = Loaded {
                files: record.iter().cloned().collect(),
                ..Loaded::default()
            };
            if save_first {
                seen.page_saved(&saved, &file, None);
            }
            let end = RecordChange::EndNoFile(page_id());
            seen.records_saved(&[end], &file, WallTime(0));
            if !save_first {
                seen.page_saved(&saved, &file, None);
            }
            let new = *names_nothing && !save_first;
            assert_eq!(seen.permits().no_note, new, "{record:?} {save_first}");
        }
    }
}

/// The save comes before the row of the question ends. The first read comes
/// before Holon asked for that end, beside the open commit, or after it.
#[test]
fn a_save_beside_the_end_of_a_question_is_new_only_when_no_read_showed_it_before() {
    let file = FileKey::parse(FILE).unwrap();
    for form in 0..16 {
        let [early, beside, late, saved] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let mut seen = RemovalSeen {
            file_named: true,
            ..RemovalSeen::default()
        };
        seen.page_deleted();
        if saved {
            seen.page_saved(&Loaded::default(), &file, None);
        }
        let end = [RecordChange::EndNoFile(page_id())];
        let read = |seen: &mut RemovalSeen, asked: &[Vec<RecordChange>]| {
            seen.page_read(&SimRecords::default(), &file, asked, WallTime(0));
        };
        if early {
            read(&mut seen, &[]);
        }
        if beside {
            read(&mut seen, &[end.to_vec()]);
        }
        seen.records_saved(&end, &file, WallTime(0));
        if late {
            read(&mut seen, &[]);
        }
        let new = saved && !early && (beside || late);
        assert_eq!(seen.permits().no_note, new, "{form}");
    }
}

#[test]
fn a_file_is_new_after_a_start_only_when_that_start_found_nothing_of_the_page() {
    let file = FileKey::parse(FILE).unwrap();
    let RecordChange::Record(of_page) = record() else {
        unreachable!("it is a record")
    };
    let one = Loaded {
        files: vec![(*of_page).clone()],
        ..Loaded::default()
    };
    let none = Loaded::default();
    for form in 0..8 {
        let [deleted, there, recorded] = [1, 2, 4].map(|bit| form & bit != 0);
        let left = Left {
            deleted,
            file: there,
            saved: if recorded { &one } else { &none },
        };
        let mut seen = RemovalSeen {
            file_named: true,
            ..RemovalSeen::default()
        };
        seen.page_deleted();
        seen.started(&left, &file);
        let new = deleted && !there && !recorded;
        assert_eq!(seen.permits().no_note, new, "{form}");
        assert!(!seen.permits().no_save);
        // The file came after that start, and the next one finds it.
        let later = Left { file: true, ..left };
        seen.started(&later, &file);
        assert_eq!(seen.permits().no_note, new, "{form}");
        seen.page_deleted();
        assert!(!seen.permits().no_note);
    }
}

#[test]
fn a_stop_leaves_only_the_file_of_a_deleted_page_that_nothing_named() {
    for form in 0..4 {
        let [deleted, file_named] = [1, 2].map(|bit| form & bit != 0);
        let mut seen = RemovalSeen {
            file_named,
            ..RemovalSeen::default()
        };
        seen.page_deleted();
        let leaves = deleted && !file_named;
        assert_eq!(seen.leaves_file_at_stop(deleted), leaves, "{form}");
    }
}

#[test]
fn only_a_save_into_the_file_of_a_deleted_page_is_not_wanted_after_its_end() {
    let file = || Some(Expect::File(Vec::new()));
    let holon = || Some(Expect::Holon(Vec::new()));
    assert!(still_wanted(file(), true).is_none());
    assert!(still_wanted(file(), false).is_some());
    assert!(still_wanted(holon(), true).is_some());
    assert!(still_wanted(None, true).is_none());
}

#[test]
fn the_row_of_a_slot_is_old_at_its_time_only() {
    let old = |ended| row_is_old(WallTime(5), WallTime(ended));
    assert!(old(5 + ROW_STANDS_MS));
    assert!(!old(4 + ROW_STANDS_MS));
}

#[test]
fn a_file_is_new_only_after_the_whole_end_of_its_removal() {
    for form in 0..16 {
        let [record_ended, row_ended, stands, late] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let mut taken = Taken {
            record_ended,
            row_ended,
            ..Taken::new(SlotName("s1".into()))
        };
        // A first save before the end of the removal counts.
        taken.saved_after_end = Some(late && taken.at_end(stands));
        let good = record_ended && row_ended && !stands && late;
        assert_eq!(taken.is_new_file(), good, "{taken:?} stands {stands}");
    }
    assert!(!Taken::new(SlotName("s1".into())).is_new_file());
}

/// `text` has the lines of `synced` with their words, places and fields; only
/// ids can be missing.
pub fn is_last_sync_but_ids(synced: &str, text: &str) -> bool {
    let (Ok(mut synced), Ok(text)) = (read_outline(synced), read_outline(text)) else {
        return false;
    };
    for (old, new) in synced.lines.iter_mut().zip(&text.lines) {
        old.id = old.id.take().filter(|_| new.id.is_some());
    }
    synced == text
}

/// Each line loses its id or not, and each other change of one line is an edit.
#[test]
fn only_missing_ids_leave_a_text_the_last_sync() {
    let line = |n: usize, id: bool| {
        let id = if id {
            format!(" <<l{n}>>")
        } else {
            String::new()
        };
        format!("- w{n}{id}")
    };
    let page = |lines: &[String]| format!("#+ID: p1\n#+TITLE: page\n{}\n", lines.join("\n"));
    let full: Vec<String> = (1..=3).map(|n| line(n, true)).collect();
    for ids in 0..8 {
        let some: Vec<String> = (0..3).map(|n| line(n + 1, ids >> n & 1 == 1)).collect();
        let same = |lines: &[String]| is_last_sync_but_ids(&page(&full), &page(lines));
        assert!(same(&some), "ids {ids}");
        assert!(!is_last_sync_but_ids(&page(&some), &page(&full)) || ids == 7);
        for at in 0..3 {
            let with = |new: &str| {
                let mut lines = some.clone();
                lines[at] = new.to_string();
                lines
            };
            let mut less = some.clone();
            less.remove(at);
            let mut more = some.clone();
            more.insert(at, "- w9".into());
            let mut swapped = some.clone();
            swapped.swap(at, (at + 1) % 3);
            let edits = [
                ("a line less", less),
                ("a new line", more),
                ("another order", swapped),
                ("another word", with("- w9")),
                (
                    "another field",
                    with(
                        &some[at]
                            .replace(&format!("- w{}", at + 1), &format!("- w{} :p=w9:", at + 1)),
                    ),
                ),
                ("another id", with(&format!("- w{} <<l9>>", at + 1))),
            ];
            for (what, edit) in edits {
                assert!(!same(&edit), "ids {ids}, line {at}: {what}");
            }
            if at > 0 {
                let deeper = format!("  {}", some[at]);
                assert!(!same(&with(&deeper)), "ids {ids}, line {at}: another place");
            }
        }
    }
}

/// The page at rest after Holon deleted it. `saved`: a program saved it after
/// the last text on which the removal was decided. `told`: a notice says that
/// the page lives on.
fn deleted_page_end(
    end: PageEnd,
    saved: bool,
    told: bool,
    permits: Permits,
) -> Result<&'static str, String> {
    match end {
        PageEnd { live: true, .. } if !saved && !permits.no_save => Err(
            "a page that Holon deleted is live, and no program saved it since the removal was decided"
                .into(),
        ),
        PageEnd { live: true, .. } if !told && !permits.no_note => {
            Err("a page that Holon deleted is live, and no notice says so".into())
        }
        PageEnd { live: true, .. } if !told => Ok("a page that Holon deleted is live, and the core cannot know the deletion"),
        PageEnd { live: true, .. } if !saved => {
            Ok("a page that Holon deleted is live, and a crash took a save of the store back")
        }
        PageEnd { live: true, .. } => Ok("a page that Holon deleted is live by a save"),
        PageEnd {
            file: false,
            record: false,
            ..
        } => Ok("a page that Holon deleted has no file"),
        _ => Err(format!(
            "a page that Holon deleted has still a file or a record: {end:?}"
        )),
    }
}

#[test]
fn a_deleted_page_is_live_only_by_a_told_save_and_else_leaves_nothing() {
    for form in 0..128 {
        let [live, file, record, saved, told, no_save, no_note] =
            [1, 2, 4, 8, 16, 32, 64].map(|bit| form & bit != 0);
        let permits = Permits { no_save, no_note };
        let end = PageEnd { live, file, record };
        let good = if live {
            (saved || no_save) && (told || no_note)
        } else {
            !file && !record
        };
        assert_eq!(
            deleted_page_end(end, saved, told, permits).is_ok(),
            good,
            "{end:?} saved {saved} told {told} {permits:?}"
        );
    }
}

/// The disk took no removal: only then the file and the record of a deleted
/// page may stay, and a notice about the file tells it. `told`: with the reason
/// of the disk.
fn removal_not_done(end: PageEnd, told: bool) -> Result<(), String> {
    let stays = PageEnd {
        live: false,
        file: true,
        record: true,
    };
    match end == stays && told {
        true => Ok(()),
        false => Err(format!(
            "a removal that the disk did not take must leave the file with a notice: {end:?}, told {told}"
        )),
    }
}

#[test]
fn a_removal_that_the_disk_did_not_take_leaves_the_file_and_is_told() {
    for form in 0..16 {
        let [live, file, record, told] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let end = PageEnd { live, file, record };
        let good = !live && file && record && told;
        assert_eq!(
            removal_not_done(end, told).is_ok(),
            good,
            "{end:?} told {told}"
        );
    }
}

pub const BACK_BEFORE_THE_END: &str =
    "O4 excused: a deleted page lives by a save, and then the process ended beside an edit";

/// The store on the disk had the page deleted, and has it live again. `states`:
/// each saved state before this one has it deleted; `at_deletion` of them were
/// there when Holon deleted it, and the next one is older than that too.
pub fn return_is_saved(states: &[bool], at_deletion: usize, live: bool) -> bool {
    live && states.iter().skip(at_deletion + 1).any(|deleted| *deleted)
}

#[test]
fn only_a_deletion_and_a_return_that_were_both_saved_are_known() {
    assert!(return_is_saved(&[false, false, true], 1, true));
    assert!(return_is_saved(&[false, false, true, false], 1, true));
    assert!(!return_is_saved(&[false, false, true], 1, false));
    assert!(!return_is_saved(&[false, false], 1, true));
    // The states of an earlier deletion.
    assert!(!return_is_saved(&[false, true], 1, true));
    assert!(!return_is_saved(&[true, false], 2, true));
}

/// The note that the deleted page lives, at a rest where it does by a save that
/// the record did not know.
pub fn tells_life_by_save(n: &Notice, lives_by_save: bool) -> bool {
    lives_by_save && n.what == What::Overruled(Overruled::Life) && n.about == About::Line(page_id())
}

#[test]
fn only_the_note_of_the_page_that_lives_by_a_save_is_excused() {
    let note = |what, about| Notice {
        about,
        what,
        question: None,
    };
    let life = || What::Overruled(Overruled::Life);
    let page = || About::Line(page_id());
    assert!(tells_life_by_save(&note(life(), page()), true));
    assert!(!tells_life_by_save(&note(life(), page()), false));
    assert!(!tells_life_by_save(&note(What::PutBack, page()), true));
    assert!(!tells_life_by_save(
        &note(What::Overruled(Overruled::Place), page()),
        true
    ));
    let line = About::Line(holon_api::EntityUri::block("l1"));
    assert!(!tells_life_by_save(&note(life(), line), true));
    assert!(!tells_life_by_save(&note(life(), About::Vault), true));
}

impl Case<'_> {
    /// `now`: the next try can work, else the disk refuses until something
    /// changes.
    pub fn check_removal_not_done(&self, now: bool) -> Result<(), String> {
        let about = About::File(self.world.file.clone());
        let notices = self.world.core.as_ref().unwrap().notices();
        let told = notices.iter().any(|n| {
            let why = match &n.what {
                What::WriteWaits(_) => now,
                What::Refused(Cause::DiskRefuses(_)) => !now,
                _ => false,
            };
            why && n.about == about
        });
        removal_not_done(self.page_end(), told).map_err(|e| format!("{e}: {notices:?}"))
    }

    pub fn page_end(&self) -> PageEnd {
        let world = &self.world;
        PageEnd {
            live: world.store.mem.is_live(&page_id()),
            file: world.disk.inode_of(FILE).is_some(),
            record: world
                .records
                .disk
                .files
                .iter()
                .any(|r| r.file == world.file),
        }
    }

    /// A person deleted the file, and nothing is at its path. A live page is
    /// asked about, and the person wants its file again. The jobs that the
    /// answer needs, as for each help of a person.
    pub fn page_without_file(&mut self) -> Result<u64, String> {
        if !self.world.file_deleted || self.world.disk.text(FILE).is_some() {
            return Ok(0);
        }
        if !self.world.store.mem.is_live(&page_id()) {
            if let Some(seen) = self.back_seen {
                let why = super::excused::goes_after_its_return(seen, self.world.sight_lost)?;
                self.back_seen = None;
                let hidden = self.ledger.words.iter().filter(|(_, w)| w.hidden);
                let mut gone = Vec::from_iter(hidden.map(|(word, _)| word.clone()));
                gone.extend(self.person_deleted.iter().flatten().cloned());
                self.ledger.excuse(gone, Why::Removed);
                self.expect = None;
                self.sides.not_judged = Some("a page went with its file");
                self.world.counts.add(why);
            }
            return Ok(0);
        }
        let notices = self.world.core.as_ref().unwrap().notices();
        if !self.asked_with_news(&notices)? {
            return Ok(0);
        }
        let notice = notices.into_iter().find(gone_with_news).unwrap();
        let question = notice.question.expect("the user is asked about the page");
        self.world.counts.add(ASKED_AND_WRITTEN);
        if self.world.removal.store_behind {
            self.world.counts.add(ASKED_OLDER);
        }
        self.world.step(Event::Answer(
            question.asked,
            Answer {
                choice: Choice::RewriteFromStore,
                saw: question.saw,
                by: By::User,
            },
        ));
        self.settle()?;
        Ok(4)
    }

    /// The last save on the deleted page was its last sync: the page and all
    /// words of this text stay gone (LATEOFDELETED1987).
    pub fn last_sync_stays_deleted(&mut self) {
        let end = self.page_end();
        if end.file && !end.live {
            return;
        }
        let text = self.world.last_sync_saved.take().filter(|_| !end.live);
        if let Some(text) = text {
            self.ledger.excuse(words_in(&text), Why::LastSyncOfDeleted);
            let file = matches!(self.expect, Some(Expect::File(_)));
            self.expect = self.expect.take().filter(|_| !file);
            self.world.counts.add(LAST_SYNC_SAVED);
        }
    }

    pub fn check_deleted_page(&mut self, notices: &[Notice]) -> Result<(), String> {
        let end = self.page_end();
        let deleted = match end.live {
            true => self.page_deleted.take().is_some(),
            false => self.world.store.mem.deleted.contains_key(&page_id()),
        };
        self.page_lives_by_save = deleted && end.live;
        self.life_told = self.page_lives_by_save && self.world.removal.told(notices);
        if deleted {
            let told = self.world.removal.told(notices);
            let permits = self.world.removal.permits();
            let saved = self.world.saved_since_removal;
            let what = deleted_page_end(end, saved, told, permits)
                .map_err(|e| format!("{e}: {permits:?}, {:?}", self.world.removal))?;
            let removal = &self.world.removal;
            let new_file = removal.taken.as_ref().is_some_and(Taken::is_new_file);
            let unread = removal.taken.as_ref().and_then(|t| t.unread_before);
            let slot_named_it = removal.taken.as_ref().is_some_and(|t| t.slot_named_it);
            let by_ended_row =
                new_file && (removal.taken.as_ref()).is_some_and(|t| t.by_row && !t.is_read_late());
            if end.live && by_ended_row && !told {
                return Err("a page that Holon deleted is live, and no notice says so: the row of its question had ended before the save".into());
            }
            let used = [
                (NEVER_READ, removal.never_named && !told),
                (unread.unwrap_or(NEW_FILE), new_file && !told),
                (
                    READ_AFTER_ROW,
                    removal.taken.as_ref().is_some_and(Taken::is_read_late) && !told,
                ),
                (ONLY_SLOT_NAMES_IT, slot_named_it && !told),
                (MADE_LATER, removal.nothing_at_start && !told),
                (STORE_BEHIND, removal.unknown && !(saved && told)),
            ];
            for (permission, _) in used.into_iter().filter(|(_, used)| end.live && *used) {
                self.world.counts.add(permission);
            }
            if file_overrules(end.live, permits, wants_page_gone(self.expect.as_ref())) {
                let holon = matches!(self.expect, Some(Expect::Holon(_)));
                self.expect = self.expect.take().filter(|_| !holon);
            }
            self.world.counts.add(what);
            if end.live && !self.world.removal_ran {
                self.world.counts.add(HELD_BACK);
            }
        }
        Ok(())
    }
}

/// The store hangs in the take-in of one slot, and another slot has a text that
/// Holon did not read. The app starts again before the removal.
fn two_slots_unread() -> Vec<Action> {
    let edit = |buffer| typed(buffer, TextOp::Edit, 1);
    let pass = |ms| Action::Extra(Extra::Pass { ms });
    let damage = Action::DamagePage {
        at: 1,
        lines_gone: false,
    };
    vec![
        open(0),
        holon(HolonOp::Edit, 0),
        Action::Settle,
        open(1),
        holon(HolonOp::Edit, 0),
        Action::Settle,
        Action::Rest,
        damage.clone(),
        edit(0),
        late(0),
        pass(2000),
        edit(1),
        late(1),
        pass(0),
        edit(0),
        late(0),
        Action::Extra(Extra::SlotsWait { older: 0, newer: 1 }),
        damage,
        Action::ReleaseKind {
            kind: Kind::Apply,
            fault: Fault::Hang,
        },
        Action::DeletePage,
        Action::Rest,
    ]
}

/// A program saves beside the removal of the page, or after it.
fn saves_beside_removal() -> Vec<Example> {
    use Action::DeletePage;
    use Action::Rest;
    let gone = || Action::Extra(Extra::PageGone);
    let kept = || Action::Extra(Extra::WordKept("w4"));
    let lives = Want::Has("that the page lives on", page_lives_on);
    let quiet = Want::Lacks("of any kind", |_| true);
    let one_copy = || Action::Extra(Extra::OneCopy("w4"));
    let copied = Want::Has("a kept copy", tells_copy);
    let saved = |how| Action::Save { buffer: 0, how };
    let edit = || typed(0, TextOp::Edit, 0);
    let old_text_after = |how| {
        vec![
            open(0),
            Action::Extra(Extra::RememberLines),
            DeletePage,
            Rest,
            gone(),
            saved(how),
            Rest,
            Action::Extra(Extra::LinesStand),
            Action::Extra(Extra::HoldsPage { buffer: 0 }),
        ]
    };
    let edit_while = |kind| {
        vec![
            open(0),
            edit(),
            DeletePage,
            Action::RunUntil(kind),
            save(0),
            Rest,
            kept(),
        ]
    };
    // The damaged page holds the removal back until the slot is taken in.
    let slot_text_then = |then: Vec<Action>| {
        let first = vec![
            open(0),
            holon(HolonOp::Edit, 0),
            Rest,
            Action::DamagePage {
                at: 1,
                lines_gone: false,
            },
        ];
        let last = vec![Rest, Action::Extra(Extra::WordKept("w5"))];
        after(after(first, then), last)
    };
    vec![
        (
            "a program saves the old text in place after the page was removed",
            Start::Both,
            old_text_after(SaveHow::InPlace),
            lives,
        ),
        (
            "a program saves the old text as a new file after the page was removed",
            Start::Both,
            old_text_after(SaveHow::Rename),
            lives,
        ),
        (
            "a program saves an edit after the page was removed",
            Start::Both,
            vec![
                open(0),
                DeletePage,
                Rest,
                gone(),
                edit(),
                save(0),
                Rest,
                kept(),
            ],
            lives,
        ),
        (
            "a person closes the note that the deleted page lives",
            Start::Both,
            vec![
                Rest,
                open(0),
                edit(),
                DeletePage,
                save(0),
                Rest,
                Action::Close { at: 0 },
                Rest,
                kept(),
            ],
            Want::Ends("that the page lives on", page_lives_on),
        ),
        (
            "a program saves the old text while the removal of the page is open",
            Start::Both,
            vec![
                open(0),
                DeletePage,
                Action::RunUntil(Kind::Change),
                save(0),
                Rest,
                gone(),
            ],
            quiet,
        ),
        (
            "a program saves an edit before the last read of the removal",
            Start::Both,
            edit_while(Kind::Read),
            lives,
        ),
        (
            "a program saves an edit after the last read of the removal",
            Start::Both,
            after(edit_while(Kind::Change), vec![gone(), one_copy()]),
            copied,
        ),
        (
            "a program writes the old text late into the page that was removed",
            Start::Both,
            vec![open(0), DeletePage, Rest, gone(), late(0), Rest, gone()],
            quiet,
        ),
        (
            "a program saves into a slot, and Holon deletes the page before it took the text in",
            Start::Both,
            slot_text_then(vec![
                typed(0, TextOp::Edit, 0),
                late(0),
                Action::Extra(Extra::Pass { ms: 2000 }),
                Action::DamagePage {
                    at: 1,
                    lines_gone: false,
                },
                DeletePage,
            ]),
            copied,
        ),
        (
            "Holon deletes the page, and a program saves into an older slot before the removal",
            Start::Both,
            vec![
                open(0),
                holon(HolonOp::Edit, 0),
                Rest,
                DeletePage,
                typed(0, TextOp::Edit, 0),
                late(0),
                Rest,
                gone(),
                Action::Extra(Extra::OneCopy("w5")),
            ],
            copied,
        ),
        (
            "a program writes an edit late into the page before its removal",
            Start::Both,
            vec![open(0), edit(), DeletePage, late(0), Rest, kept()],
            lives,
        ),
        (
            "an old text in a slot is taken in and hangs, a newer slot is unread, and Holon deletes the page",
            Start::Both,
            two_slots_unread(),
            Want::Nothing,
        ),
        (
            "a program writes an edit late into the page that was removed",
            Start::Both,
            vec![
                open(0),
                DeletePage,
                Rest,
                gone(),
                edit(),
                late(0),
                Rest,
                gone(),
                one_copy(),
            ],
            copied,
        ),
        (
            "a program writes an edit late into the page that was removed, then the page comes back",
            Start::Both,
            vec![
                open(0),
                DeletePage,
                Rest,
                gone(),
                edit(),
                late(0),
                Action::PageBack,
                Rest,
                kept(),
                Action::Extra(Extra::Lines(3)),
            ],
            Want::Lacks("a kept copy", tells_copy),
        ),
    ]
}

/// A page has three lines that a program wrote without ids. Holon deletes the
/// page, and programs save its file again. `proven`: Holon had listed the vault
/// before, so the record ended, and only the row of the removed file stands.
fn last_sync_saved() -> Vec<Example> {
    use Action::DeletePage;
    use Action::Rest;
    let swap = || {
        let op = TextOp::MoveBlock {
            n: 1,
            to: To::Behind,
        };
        typed(0, op, 0)
    };
    let lives = Want::Only("that the page lives on", page_lives_on);
    let no_list = || Action::ReleaseKind {
        kind: Kind::List,
        fault: Fault::Before,
    };
    let case = |proven: bool, opened: Vec<Action>, saves: Vec<Action>| {
        let mut steps = vec![open(0), typed(0, TextOp::AddBlock(3), 0), save(0)];
        steps.push(Rest);
        steps.extend(opened);
        steps.push(DeletePage);
        steps.push(if proven { Rest } else { no_list() });
        steps.extend(saves);
        steps.push(Rest);
        steps.push(Action::Extra(Extra::PageIs(PageEnd {
            live: true,
            file: true,
            record: true,
        })));
        steps
    };
    let bare = Vec::new;
    let exact = || vec![open(0)];
    // Program 1 opens the page after Holon wrote the ids.
    let other = || vec![open(1)];
    let both = |then| vec![save(1), then, save(0)];
    let word = || vec![typed(0, TextOp::Append, 1), save(0)];
    vec![
        (
            "a program saves the last sync without some ids on the record of a deleted page",
            Start::Both,
            case(false, bare(), vec![save(0)]),
            lives,
        ),
        (
            "a program saves the last sync without some ids after the record of a deleted page ended, while the row of its file stands",
            Start::Both,
            case(true, bare(), vec![save(0)]),
            lives,
        ),
        (
            "a program saves the exact last sync on the record of a deleted page",
            Start::Both,
            case(false, exact(), vec![save(0)]),
            lives,
        ),
        (
            "a program saves the exact last sync after the record of a deleted page ended, while the row of its file stands",
            Start::Both,
            case(true, exact(), vec![save(0)]),
            lives,
        ),
        (
            "two programs save the last sync on the record of a deleted page",
            Start::Both,
            case(false, other(), both(no_list())),
            lives,
        ),
        (
            "two programs save the last sync after the record of a deleted page ended, while the row of its file stands",
            Start::Both,
            case(true, other(), both(Action::Settle)),
            lives,
        ),
        (
            "a program swaps two lines on the record of a deleted page",
            Start::Both,
            case(false, bare(), vec![swap(), save(0)]),
            lives,
        ),
        (
            "a program swaps two lines after the record of a deleted page ended, while the row of its file stands",
            Start::Both,
            case(true, bare(), vec![swap(), save(0)]),
            lives,
        ),
        (
            "a program types a new word on the record of a deleted page",
            Start::Both,
            case(false, bare(), word()),
            lives,
        ),
        (
            "a program types a new word after the record of a deleted page ended, while the row of its file stands",
            Start::Both,
            case(true, bare(), word()),
            lives,
        ),
    ]
}

/// The person takes the file away while Holon deletes its page.
fn both_delete() -> Vec<Example> {
    use Action::DeleteFile;
    use Action::DeletePage;
    use Action::PageBack;
    use Action::Rest;
    let gone = || Action::Extra(Extra::PageGone);
    let remember = || Action::Extra(Extra::RememberLines);
    let stand = || Action::Extra(Extra::LinesStand);
    let quiet = Want::Lacks("of any kind", |_| true);
    let while_open = |kind, then: Vec<Action>| {
        let first = vec![remember(), DeletePage, Action::RunUntil(kind)];
        after(first, then)
    };
    vec![
        (
            "a person deletes the file of a page that Holon deleted, and the page comes back",
            Start::Both,
            vec![
                remember(),
                DeletePage,
                DeleteFile,
                Rest,
                gone(),
                PageBack,
                Rest,
                stand(),
            ],
            quiet,
        ),
        // A job saw both gone, and no listing proved yet that the page has no
        // other file.
        (
            "a person deletes the file of a page that Holon deleted, and the page comes back before the proof",
            Start::Both,
            vec![
                remember(),
                DeletePage,
                DeleteFile,
                Action::RunUntil(Kind::List),
                PageBack,
                Rest,
                stand(),
            ],
            quiet,
        ),
        (
            "a person deletes the file of a page that Holon deleted, and the page comes back after a start",
            Start::Both,
            vec![
                remember(),
                DeletePage,
                DeleteFile,
                Action::RunUntil(Kind::List),
                Action::Crash { back: 0 },
                PageBack,
                Rest,
                stand(),
            ],
            quiet,
        ),
        (
            "a person deletes the file of a page that Holon deleted, and only the next start sees it",
            Start::Both,
            vec![
                remember(),
                DeletePage,
                // The store keeps the deletion, and no job saw the file gone.
                Action::ReleaseKind {
                    kind: Kind::Save,
                    fault: Fault::None,
                },
                DeleteFile,
                Action::Crash { back: 0 },
                Action::RunUntil(Kind::SaveRecords),
                PageBack,
                Rest,
                stand(),
            ],
            quiet,
        ),
        (
            "a crash takes the deletion of a page and the page itself back",
            Start::FileOnly,
            vec![Rest, DeletePage, Action::Crash { back: 1 }, Rest],
            quiet,
        ),
        (
            "a person deletes the file of a deleted page, and a program saves it much later",
            Start::FileOnly,
            vec![
                Rest,
                open(0),
                late(0),
                DeletePage,
                DeleteFile,
                Rest,
                save(0),
                Rest,
            ],
            quiet,
        ),
        (
            "a person deletes the file of a deleted page before Holon reads the save of a program",
            Start::FileOnly,
            vec![
                Rest,
                DeletePage,
                open(2),
                Rest,
                save(2),
                DeleteFile,
                Rest,
                gone(),
            ],
            quiet,
        ),
        (
            "a person deletes the file of a deleted page, and a program saves it cut, then whole much later",
            Start::FileOnly,
            vec![
                Rest,
                holon(HolonOp::Edit, 0),
                DeletePage,
                open(2),
                DeleteFile,
                Rest,
                // The first save makes the file, the next one is cut over it.
                save(2),
                Action::CutSlots,
                save(2),
                Action::Extra(Extra::Pass { ms: 10_000 }),
                save(2),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a person deletes the file of a deleted page, and a program saves it whole, then cut",
            Start::FileOnly,
            vec![
                Rest,
                holon(HolonOp::Edit, 0),
                DeletePage,
                open(2),
                DeleteFile,
                Rest,
                Action::CutSlots,
                save(2),
                open(1),
                late(1),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a person deletes the file before the removal is saved, and the page comes back",
            Start::Both,
            while_open(
                Kind::SaveRecords,
                vec![DeleteFile, Rest, gone(), PageBack, Rest, stand()],
            ),
            quiet,
        ),
        (
            "a person deletes the file while its removal is open, and the page comes back later",
            Start::Both,
            while_open(
                Kind::Change,
                vec![DeleteFile, Rest, gone(), PageBack, Rest, stand()],
            ),
            quiet,
        ),
        (
            "a person deletes the file while its removal is open, then the page comes back",
            Start::Both,
            while_open(Kind::Change, vec![DeleteFile, PageBack, Rest, stand()]),
            quiet,
        ),
        (
            "the page comes back while its removal is open, then a person deletes the file",
            Start::Both,
            while_open(Kind::Change, vec![PageBack, DeleteFile, Rest, stand()]),
            quiet,
        ),
        (
            "the page comes back while its removal is open",
            Start::Both,
            while_open(Kind::Change, vec![PageBack, Rest, stand()]),
            quiet,
        ),
    ]
}

/// The process ends at each step of a removal. The next start finds the store
/// or the records as they are, or older.
fn crashes() -> Vec<Example> {
    use Action::Crash;
    use Action::CrashOldRecords;
    use Action::DeletePage;
    use Action::Rest;
    let gone = || Action::Extra(Extra::PageGone);
    let stand = || Action::Extra(Extra::LinesStand);
    let quiet = Want::Lacks("of any kind", |_| true);
    let saved = || release(Kind::Save);
    let until = Action::RunUntil;
    let landed = Action::ReleaseKind {
        kind: Kind::Change,
        fault: Fault::Hang,
    };
    let points = [
        ("before its removal is saved", vec![saved()]),
        ("with its removal open", vec![saved(), until(Kind::Change)]),
        ("after a removal without a known end", vec![saved(), landed]),
        (
            "after the removal, before the record ends",
            vec![saved(), release(Kind::Change), until(Kind::SaveRecords)],
        ),
        ("after the record ended", vec![Rest, gone()]),
    ];
    let mut cases = vec![(
        "a crash before the deletion of the page is saved",
        Start::Both,
        vec![
            Action::Extra(Extra::RememberLines),
            DeletePage,
            Crash { back: 0 },
            Rest,
            stand(),
        ],
        quiet,
    )];
    let told = WENT_AT_START;
    for (at, (point, steps)) in points.into_iter().enumerate() {
        let ends = [
            ("", Crash { back: 0 }, gone()),
            (", on an older store", Crash { back: 1 }, stand()),
            (", one commit older", CrashOldRecords { commits: 1 }, gone()),
            (
                ", two commits older",
                CrashOldRecords { commits: 2 },
                gone(),
            ),
        ];
        for (how, crash, end) in ends {
            let name = format!("a crash {point}{how}").leak();
            let first = vec![Action::Extra(Extra::RememberLines), DeletePage];
            let steps = after(after(first, steps.clone()), vec![crash, Rest, end]);
            // The start finds the file of the deleted page.
            let goes = at < 2 && !matches!(steps[steps.len() - 3], Crash { back: 1 });
            cases.push((name, Start::Both, steps, if goes { told } else { quiet }));
        }
    }
    // The notice of the first start names the copy, the later start tells of
    // the copy itself.
    cases.push((
        "a crash before its removal is saved, and one more start",
        Start::Both,
        vec![
            DeletePage,
            saved(),
            Crash { back: 0 },
            Rest,
            Crash { back: 0 },
            Rest,
            gone(),
        ],
        Want::Stays("a kept copy", tells_copy),
    ));
    let went = |n: &Notice| matches!(n.what, What::GoneAtStart { .. });
    let starts = |first: Vec<Action>, then: Vec<Action>| {
        let crash = vec![Crash { back: 0 }];
        let end = vec![Action::PageBack, Rest, stand()];
        [
            vec![Action::Extra(Extra::RememberLines)],
            first,
            crash,
            then,
            end,
        ]
        .concat()
    };
    cases.extend([
        (
            "a page comes back while its file goes at a start",
            Start::Both,
            starts(vec![DeletePage, saved()], vec![until(Kind::Change)]),
            Want::Lacks("that a live page went", went),
        ),
        (
            "a page comes back after its file went at a start",
            Start::Both,
            starts(vec![DeletePage, saved()], vec![Rest]),
            Want::Ends("what went at the start", went),
        ),
    ]);
    let edit_then = |then| {
        let first = vec![open(0), typed(0, TextOp::Edit, 0), save(0), Rest];
        after(first, then)
    };
    cases.push((
        "a crash with records older than an edit, and the page is deleted",
        Start::Both,
        edit_then(vec![
            DeletePage,
            saved(),
            CrashOldRecords { commits: 2 },
            Rest,
            Action::Extra(Extra::WordKept("w4")),
            Action::Extra(Extra::HoldsPage { buffer: 0 }),
        ]),
        Want::Has("that the page lives on", page_lives_on),
    ));
    cases
}

/// The store of the next start is from before the page.
fn before_the_page() -> Vec<Example> {
    use Action::DeletePage;
    use Action::Rest;
    let gone = || Action::Extra(Extra::PageGone);
    let there = || {
        Action::Extra(Extra::PageIs(PageEnd {
            live: true,
            file: true,
            record: true,
        }))
    };
    let older = || Action::Crash { back: 100 };
    let landed = Action::ReleaseKind {
        kind: Kind::Change,
        fault: Fault::Hang,
    };
    vec![
        (
            "Holon deletes the lines of a page, and the next start has a store from before the page",
            Start::FileOnly,
            vec![
                Rest,
                holon(HolonOp::Delete, 0),
                holon(HolonOp::Delete, 0),
                Rest,
                older(),
                Rest,
                there(),
            ],
            Want::Nothing,
        ),
        (
            "only the open write has the page: the file is off its path, and the store is from before the page",
            Start::FileOnly,
            vec![
                Rest,
                Action::Extra(Extra::NoSwap),
                holon(HolonOp::Edit, 0),
                Action::RunUntil(Kind::Change),
                release(Kind::Change),
                older(),
                Rest,
                there(),
                Action::Extra(Extra::WordKept("w4")),
            ],
            Want::Nothing,
        ),
        (
            "a person deletes the file of a deleted page, and the next start has a store from before the page",
            Start::FileOnly,
            vec![
                Rest,
                DeletePage,
                Action::DeleteFile,
                older(),
                Rest,
                gone(),
                Action::Extra(Extra::OneCopy("w3")),
            ],
            WENT_AT_START,
        ),
        (
            "a crash after a removal without a known end, on a store from before the page",
            Start::FileOnly,
            vec![
                Rest,
                DeletePage,
                release(Kind::Save),
                landed,
                older(),
                Rest,
                gone(),
            ],
            Want::Nothing,
        ),
    ]
}

/// The disk does not take the removal of the file, or its end is not known.
fn faults() -> Vec<Example> {
    use Action::DeletePage;
    use Action::Rest;
    let gone = || Action::Extra(Extra::PageGone);
    let pass = |ms| Action::Extra(Extra::Pass { ms });
    let ends = |kind, fault| Action::ReleaseKind { kind, fault };
    let not_done = |now| Action::Extra(Extra::RemovalNotDone { now });
    let stays = || {
        Action::Extra(Extra::PageIs(PageEnd {
            live: false,
            file: true,
            record: true,
        }))
    };
    let mut cases = Vec::new();
    for (how, fault) in [
        ("did nothing", Fault::Before),
        ("has no known end", Fault::After),
        ("hangs", Fault::Hang),
        ("ends late", Fault::Late),
        ("is refused by the disk", Fault::Never),
    ] {
        cases.push(both(
            format!("the removal of a deleted page {how}").leak(),
            vec![DeletePage, ends(Kind::Change, fault), Rest, gone()],
        ));
    }
    // The next try is open at the end of this time: at once after a failure,
    // with the next listing after a refusal.
    let to_next_try = |ms| {
        Action::Extra(Extra::Slow {
            calls: &[(Kind::Change, 1_000_000_000)],
            ms,
            most: 0,
        })
    };
    for (how, fault, now, ms) in [
        ("fails", Fault::Before, true, 1_000),
        ("is refused by the disk", Fault::Never, false, 300_000),
    ] {
        let tries = [(); 3].map(|()| [ends(Kind::Change, fault), to_next_try(ms), not_done(now)]);
        let steps = after(vec![DeletePage], tries.into_iter().flatten().collect());
        cases.push(both(
            format!("the removal of a deleted page {how} three times").leak(),
            after(steps, vec![Rest, gone()]),
        ));
    }
    let hidden = || {
        vec![
            Action::Extra(Extra::PageUnreadable),
            Action::Odd(Odd::PartUnreadable),
        ]
    };
    cases.extend([
        both(
            "Holon deletes the page while nobody can read its folder",
            after(
                after(vec![Rest], hidden()),
                vec![DeletePage, pass(400_000), stays(), Rest, gone()],
            ),
        ),
        both(
            "a person deletes the file of a deleted page, and nobody can read its folder",
            after(
                after(vec![Rest], hidden()),
                vec![
                    DeletePage,
                    Action::DeleteFile,
                    pass(400_000),
                    Action::Extra(Extra::PageIs(PageEnd {
                        live: false,
                        file: false,
                        record: true,
                    })),
                    Rest,
                    gone(),
                ],
            ),
        ),
        both(
            "nobody can read the folder after the file of a deleted page was removed",
            after(
                after(vec![DeletePage, Action::RunUntil(Kind::Change)], hidden()),
                vec![
                    pass(400_000),
                    Action::Extra(Extra::PageIs(PageEnd {
                        live: false,
                        file: false,
                        record: true,
                    })),
                    Rest,
                    gone(),
                ],
            ),
        ),
    ]);
    cases
}

/// A page that Holon deleted is live again: its file is a new file, or a crash
/// took a save of the store back and the core cannot know the deletion.
fn live_again() -> Vec<Example> {
    use Action::DeletePage;
    use Action::Rest;
    let gone = || Action::Extra(Extra::PageGone);
    let remember = || Action::Extra(Extra::RememberLines);
    let stand = || Action::Extra(Extra::LinesStand);
    let told = WENT_AT_START;
    let quiet = Want::Lacks("of any kind", |_| true);
    let copied = Want::Has("a kept copy", tells_copy);
    let saved = |how| Action::Save { buffer: 0, how };
    let old_text = |how| {
        vec![
            open(0),
            remember(),
            DeletePage,
            Rest,
            gone(),
            Action::Advance { ms: 600_100 },
            Rest,
            saved(how),
            Rest,
            stand(),
            Action::Extra(Extra::HoldsPage { buffer: 0 }),
        ]
    };
    // The first save makes the file, the next one is cut over it.
    let cut_save = |between: Vec<Action>, ms| {
        let first = vec![
            open(0),
            remember(),
            DeletePage,
            Rest,
            gone(),
            saved(SaveHow::InPlace),
        ];
        let then = vec![
            Action::CutSlots,
            saved(SaveHow::InPlace),
            Action::Extra(Extra::Pass { ms }),
            saved(SaveHow::InPlace),
            Rest,
            stand(),
            Action::Extra(Extra::HoldsPage { buffer: 0 }),
        ];
        after(after(first, between), then)
    };
    // The file has the change of Holon and the record names it. Then a crash
    // takes so many saves of the store back.
    let store_back = |op, at, back, end: Vec<Action>| {
        let steps = vec![
            Action::Holon { op, at, other: at },
            Action::ReleaseKind {
                kind: Kind::LookAtSlot,
                fault: Fault::Before,
            },
            Action::Crash { back },
        ];
        after(steps, end)
    };
    let from_file = |then: Vec<Action>| {
        let back = Action::Extra(Extra::PageIs(PageEnd {
            live: true,
            file: true,
            record: true,
        }));
        after(vec![DeletePage, Rest, back], then)
    };
    let kept = || Action::Extra(Extra::WordKept("w4"));
    let first = || {
        Action::Extra(Extra::LineIsOneOf {
            at: 0,
            texts: &["w3"],
        })
    };
    let two = || Action::Extra(Extra::Lines(2));
    // No saved store has the deletion, so the line is back in both.
    let three = || Action::Extra(Extra::Lines(3));
    let goes = || vec![DeletePage, Rest, gone()];
    // `ended`: the start proved that neither the page nor a file is there
    // before the second half comes.
    let half = |ended: bool, edited: bool, stop_again: bool| {
        let mut steps = vec![remember(), Rest];
        if ended {
            steps.extend([Action::Advance { ms: 600_100 }, Rest]);
        }
        steps.push(open(0));
        steps.extend(edited.then(|| typed(0, TextOp::Edit, 0)));
        steps.extend([saved(SaveHow::DeleteCreate), DeletePage, Action::Stop]);
        steps.extend(ended.then_some(Action::Extra(Extra::Pass { ms: 5_000 })));
        steps.push(Action::Extra(Extra::PageIs(PageEnd {
            live: false,
            file: false,
            record: !ended,
        })));
        steps.extend(stop_again.then_some(Action::Stop));
        steps.push(Rest);
        let holds = Action::Extra(Extra::HoldsPage { buffer: 0 });
        steps.extend([if edited { kept() } else { stand() }, holds]);
        steps
    };
    vec![
        (
            "Holon deletes the page before it read the file one time",
            Start::Both,
            vec![Action::AtOnce, remember(), DeletePage, Rest, stand()],
            quiet,
        ),
        (
            "Holon deletes the page after the first take-in failed",
            Start::Both,
            vec![
                Action::AtOnce,
                remember(),
                Action::ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Before,
                },
                DeletePage,
                Rest,
                gone(),
            ],
            // The store never had the third line of the file.
            copied,
        ),
        (
            "Holon deletes the page before it read the file one time, and stops",
            Start::Both,
            vec![
                Action::AtOnce,
                remember(),
                DeletePage,
                Action::Stop,
                Rest,
                stand(),
            ],
            quiet,
        ),
        (
            "Holon deletes a page of the older app before it read the file",
            Start::Upgraded,
            vec![Action::AtOnce, remember(), DeletePage, Rest, stand()],
            Want::Has("that the page lives on", page_lives_on),
        ),
        (
            "Holon deletes a page of the older app before it read the file, and stops",
            Start::Upgraded,
            vec![
                Action::AtOnce,
                remember(),
                DeletePage,
                Action::Stop,
                Rest,
                stand(),
            ],
            Want::Has("that the page lives on", page_lives_on),
        ),
        (
            "the saved base is damaged, and Holon deletes the page before it read the file",
            Start::BaseNotKnown,
            vec![Action::AtOnce, remember(), DeletePage, Rest, stand()],
            Want::Has("that the page lives on", page_lives_on),
        ),
        (
            "the saved base is no page, and Holon deletes the page before it read the file",
            Start::BaseNoPage,
            vec![Action::AtOnce, remember(), DeletePage, Rest, stand()],
            Want::Has("that the page lives on", page_lives_on),
        ),
        (
            "the saved base is damaged, and Holon deletes the page before it read the file, and stops",
            Start::BaseNotKnown,
            vec![
                Action::AtOnce,
                remember(),
                DeletePage,
                Action::Stop,
                Rest,
                stand(),
            ],
            Want::Has("that the page lives on", page_lives_on),
        ),
        (
            "the saved base is damaged, and Holon deletes the page after it read the file, and stops",
            Start::BaseNotKnown,
            vec![DeletePage, Action::Stop, Rest, gone()],
            quiet,
        ),
        (
            "Holon deletes the page after it read the file, and stops",
            Start::Both,
            vec![DeletePage, Action::Stop, Rest, gone()],
            quiet,
        ),
        (
            "a program saves the file of a deleted page again, and a person deletes it",
            Start::Both,
            vec![
                open(0),
                DeletePage,
                Rest,
                saved(SaveHow::InPlace),
                Action::DeleteFile,
                Rest,
                gone(),
            ],
            quiet,
        ),
        (
            "the second half of a save makes the file after a start that found nothing of the page",
            Start::Both,
            half(true, false, false),
            quiet,
        ),
        (
            "the second half of an edited save makes the file after a start that found nothing of the page",
            Start::Both,
            half(true, true, false),
            quiet,
        ),
        (
            "the record of a deleted page ended, a stop, then the second half of a save makes the file",
            Start::Both,
            half(true, false, true),
            quiet,
        ),
        (
            "the second half of a save makes the file after a start that found a row of the page",
            Start::Both,
            half(false, false, false),
            Want::Has("that the page lives on", page_lives_on),
        ),
        (
            "the second half of an edited save makes the file after a start that found a row of the page",
            Start::Both,
            half(false, true, false),
            Want::Has("that the page lives on", page_lives_on),
        ),
        (
            "a program saves the old text in place after the row of the removed file ended",
            Start::Both,
            old_text(SaveHow::InPlace),
            quiet,
        ),
        (
            "a program saves the old text as a new file after the row of the removed file ended",
            Start::Both,
            old_text(SaveHow::Rename),
            quiet,
        ),
        (
            "a cut save stands until the row of the removed file ended, then comes the whole text",
            Start::Both,
            cut_save(Vec::new(), 601_000),
            quiet,
        ),
        (
            "a cut save stands for a moment after the page was removed, then comes the whole text",
            Start::Both,
            cut_save(Vec::new(), 10_000),
            Want::Has("that the page lives on", page_lives_on),
        ),
        (
            "a save is taken in after the page was removed, then a cut save stands until the row ended",
            Start::Both,
            cut_save(vec![Action::Extra(Extra::Pass { ms: 1_000 })], 601_000),
            Want::Has("that the page lives on", page_lives_on),
        ),
        (
            "a program saves an edit after the row of the removed file ended",
            Start::Both,
            vec![
                open(0),
                DeletePage,
                Rest,
                gone(),
                Action::Advance { ms: 600_100 },
                Rest,
                typed(0, TextOp::Edit, 0),
                save(0),
                Rest,
                Action::Extra(Extra::WordKept("w4")),
                Action::Extra(Extra::HoldsPage { buffer: 0 }),
            ],
            quiet,
        ),
        (
            "an older store lost an edit that the file shows, and the page is deleted",
            Start::Both,
            store_back(HolonOp::Edit, 0, 1, from_file(vec![kept()])),
            Want::Has("that the page lives on", page_lives_on),
        ),
        (
            "an older store lost a move that the file shows, and the page is deleted",
            Start::Both,
            store_back(HolonOp::Move, 2, 1, from_file(vec![first()])),
            Want::Has("that the page lives on", page_lives_on),
        ),
        (
            "an older store lost a deletion that the file shows, and the page is deleted",
            Start::Both,
            store_back(HolonOp::Delete, 1, 1, from_file(vec![two()])),
            Want::Has("that the page lives on", page_lives_on),
        ),
        (
            "an older store lost an edit, the record was saved, and then the page is deleted",
            Start::Both,
            store_back(HolonOp::Edit, 0, 1, after(vec![Rest, kept()], goes())),
            Want::Nothing,
        ),
        (
            "an older store lost a move, the record was saved, and then the page is deleted",
            Start::Both,
            store_back(HolonOp::Move, 2, 1, after(vec![Rest, first()], goes())),
            Want::Nothing,
        ),
        (
            "an older store lost a deletion, the record was saved, and then the page is deleted",
            Start::Both,
            store_back(HolonOp::Delete, 1, 1, after(vec![Rest, three()], goes())),
            Want::Nothing,
        ),
        (
            "an older store lost an edit, the record was saved, and the page is deleted beside a save",
            Start::Both,
            store_back(
                HolonOp::Edit,
                0,
                1,
                vec![
                    Rest,
                    open(0),
                    typed(0, TextOp::Edit, 0),
                    save(0),
                    DeletePage,
                    Rest,
                    Action::Extra(Extra::WordKept("w5")),
                    Action::Extra(Extra::HoldsPage { buffer: 0 }),
                ],
            ),
            Want::Has("that the page lives on", page_lives_on),
        ),
        (
            "a crash takes an edit back that no record names, and the page is deleted",
            Start::Both,
            after(
                vec![
                    holon(HolonOp::Edit, 0),
                    release(Kind::Save),
                    Action::Crash { back: 1 },
                ],
                goes(),
            ),
            told,
        ),
        (
            "a crash beside an edit that the store and the file have, and the page is deleted",
            Start::Both,
            store_back(HolonOp::Edit, 0, 0, goes()),
            told,
        ),
    ]
}

/// Beside each rule for a page that the same user deleted: a case where the
/// core knew enough, so the rule does not count.
fn known_deletions() -> Vec<Example> {
    use Action::DeletePage;
    use Action::PageBack;
    use Action::Rest;
    let counted = |what, wanted| Action::Extra(Extra::Counted(what, wanted));
    let lives = Want::Has("that the page lives on", page_lives_on);
    let quiet = Want::Lacks("of any kind", |_| true);
    let garbled = |ms| {
        vec![
            open(0),
            open(1),
            DeletePage,
            Rest,
            Action::Extra(Extra::PageGone),
            typed(0, TextOp::Garble, 0),
            save(0),
            Action::Extra(Extra::Pass { ms }),
            typed(1, TextOp::Edit, 0),
            save(1),
            Rest,
            counted(READABLE_LATER, ms > 600_000),
        ]
    };
    let moves = || Action::Holon {
        op: HolonOp::Move,
        at: 2,
        other: 2,
    };
    let moved = || {
        Action::Extra(Extra::LineIsOneOf {
            at: 0,
            texts: &["w3"],
        })
    };
    let case = |name, steps, want| (name, Start::Both, steps, want);
    vec![
        case(
            "a garbled text at a deleted page is good again before the row of the removed file ended",
            garbled(10_000),
            lives,
        ),
        case(
            "a garbled text at a deleted page is good again after the row of the removed file ended",
            garbled(601_000),
            quiet,
        ),
        case(
            "a move of Holon that the file has comes back with the deleted page",
            vec![
                moves(),
                Rest,
                open(0),
                DeletePage,
                typed(0, TextOp::Edit, 1),
                save(0),
                Rest,
                counted(PLACES_OF_DELETED, false),
                moved(),
            ],
            lives,
        ),
        case(
            "a move of Holon that no file has stands when the user undoes the deletion of the page",
            vec![
                moves(),
                DeletePage,
                PageBack,
                Rest,
                counted(PLACES_OF_DELETED, false),
                moved(),
            ],
            Want::Nothing,
        ),
        case(
            "a move of Holon stands beside a save when the user undoes the deletion of the page",
            vec![
                open(0),
                typed(0, TextOp::Edit, 1),
                save(0),
                moves(),
                DeletePage,
                PageBack,
                Rest,
                counted(PLACES_OF_DELETED, false),
                moved(),
            ],
            Want::Nothing,
        ),
        case(
            "a value of Holon that no file has is in the list of a kept copy when the user undoes the deletion of the page",
            vec![
                open(0),
                typed(0, TextOp::SetShown, 1),
                save(0),
                holon(HolonOp::SetUnseen, 1),
                Action::Extra(Extra::ShownInPart(1)),
                DeletePage,
                PageBack,
                Rest,
                counted(VALUE_OF_DELETED, false),
                Action::Extra(Extra::ShownInPart(0)),
            ],
            Want::Nothing,
        ),
        case(
            "the note that a deleted page lives stands after a stop",
            vec![
                open(0),
                DeletePage,
                typed(0, TextOp::Edit, 0),
                save(0),
                Rest,
                Action::Stop,
                Rest,
            ],
            Want::Nothing,
        ),
        case(
            "a late value for a page that the user deleted and brought back stands on its line",
            vec![
                open(0),
                typed(0, TextOp::SetShown, 1),
                DeletePage,
                Rest,
                PageBack,
                Rest,
                Action::Late { buffer: 0 },
                Rest,
                counted(SHOWN_IN_COPY_OF_DELETED, false),
            ],
            Want::Nothing,
        ),
        case(
            "a removal that did its work has no save after it",
            vec![DeletePage, Rest, counted(SAVE_STAYS, false)],
            Want::Nothing,
        ),
    ]
}

/// The page is back, or was never away in a saved store, and its file is gone.
fn back_without_a_file() -> Vec<Example> {
    use Action::Crash;
    use Action::DeleteFile;
    use Action::DeletePage;
    use Action::PageBack;
    use Action::Rest;
    let goes = Action::Extra(Extra::PageGone);
    let typed_over = |fault| {
        vec![
            open(0),
            typed(0, TextOp::Edit, 0),
            save(0),
            Action::ReleaseKind {
                kind: Kind::Read,
                fault,
            },
            DeletePage,
            DeleteFile,
            PageBack,
            Rest,
            goes.clone(),
        ]
    };
    let bad = holon(HolonOp::EditBad, 0);
    let apply = |fault| Action::ReleaseKind {
        kind: Kind::Apply,
        fault,
    };
    let mut refused = vec![
        holon(HolonOp::AddAfter, 1),
        holon(HolonOp::AddAfter, 2),
        Rest,
        open(0),
    ];
    refused.extend((0..4).map(|line| typed(0, TextOp::Edit, line)));
    refused.push(save(0));
    for line in 0..3 {
        refused.extend([
            Action::RunUntil(Kind::Apply),
            holon(HolonOp::Edit, line),
            apply(Fault::None),
        ]);
    }
    refused.extend([
        Action::ReleaseKind {
            kind: Kind::ApplyDecided,
            fault: Fault::Never,
        },
        DeletePage,
        DeleteFile,
        PageBack,
        Rest,
        Action::Extra(Extra::PageIs(PageEnd {
            live: true,
            file: true,
            record: true,
        })),
        Action::Extra(Extra::WordKept("w10")),
        Action::Extra(Extra::WordKept("w11")),
        Action::Extra(Extra::WordKept("w12")),
        Action::Extra(Extra::OneCopy("w6")),
    ]);
    vec![
        (
            "a save that the store refuses is deleted with its file, and the deleted page comes back",
            Start::Both,
            refused,
            Want::Has("a kept copy", tells_copy),
        ),
        (
            "a save that Holon could not read is deleted with its file, and the deleted page comes back",
            Start::Both,
            typed_over(Fault::Before),
            Want::Nothing,
        ),
        (
            "a save under a look that hangs is deleted with its file, and the deleted page comes back",
            Start::Both,
            typed_over(Fault::Hang),
            Want::Nothing,
        ),
        (
            "a job sees the deletion of a page, a crash forgets it, and the page comes back without its file",
            Start::FileOnly,
            vec![
                DeletePage,
                Action::RunUntil(Kind::SaveRecords),
                DeleteFile,
                Crash { back: 0 },
                PageBack,
                Rest,
                goes.clone(),
            ],
            Want::Nothing,
        ),
        (
            "a crash takes the deletion of a page back, its file is gone, and Holon deletes a line",
            Start::FileOnly,
            vec![
                DeletePage,
                DeleteFile,
                Crash { back: 0 },
                holon(HolonOp::Delete, 0),
                Rest,
                goes.clone(),
            ],
            Want::Nothing,
        ),
        (
            "a page comes back without its file, and Holon stops",
            Start::FileOnly,
            vec![DeletePage, DeleteFile, PageBack, Action::Stop, Rest, goes],
            Want::Nothing,
        ),
        (
            "a page comes back without its file, with a text that no file can hold",
            Start::FileOnly,
            vec![DeletePage, DeleteFile, PageBack, bad.clone(), Rest],
            Want::Has("that the page has no file", gone_with_news),
        ),
        (
            "a crash brings a page back without its file, and Holon types a text that no file can hold",
            Start::FileOnly,
            vec![DeletePage, DeleteFile, Crash { back: 0 }, bad, Rest],
            Want::Nothing,
        ),
        (
            "a page with a new value of its own comes back without its file",
            Start::Upgraded,
            vec![
                holon(HolonOp::PageShown, 0),
                DeletePage,
                DeleteFile,
                PageBack,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an older store has the page, and its file is gone",
            Start::Both,
            vec![DeletePage, DeleteFile, Crash { back: 1 }, Rest],
            Want::Nothing,
        ),
    ]
}

pub fn cases() -> Vec<Example> {
    use Action::DeletePage;
    use Action::PageBack;
    use Action::Rest;
    let gone = || Action::Extra(Extra::PageGone);
    let remember = || Action::Extra(Extra::RememberLines);
    let stand = || Action::Extra(Extra::LinesStand);
    let quiet = Want::Lacks("of any kind", |_| true);
    let mut cases = vec![
        (
            "Holon deletes the page",
            Start::Both,
            vec![DeletePage, Rest, gone()],
            quiet,
        ),
        (
            "Holon edits a line and deletes the page before the file has the edit",
            Start::Both,
            vec![holon(HolonOp::Edit, 0), DeletePage, Rest, gone()],
            quiet,
        ),
        (
            "Holon deletes the page after the edit of a program was taken in",
            Start::Both,
            vec![
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                Rest,
                DeletePage,
                Rest,
                gone(),
            ],
            quiet,
        ),
        (
            "Holon deletes the page beside an edit that it did not read",
            Start::Both,
            vec![
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                DeletePage,
                Rest,
                Action::Extra(Extra::WordKept("w4")),
                Action::Extra(Extra::HoldsPage { buffer: 0 }),
            ],
            Want::Has("that the page lives on", page_lives_on),
        ),
        both(
            "Holon deletes the page and brings it back before the file is removed",
            vec![
                open(0),
                remember(),
                DeletePage,
                PageBack,
                Rest,
                stand(),
                Action::Extra(Extra::HoldsPage { buffer: 0 }),
            ],
        ),
        both(
            "Holon deletes the page and brings it back after the file is removed",
            vec![
                remember(),
                DeletePage,
                Rest,
                gone(),
                PageBack,
                Rest,
                stand(),
                holon(HolonOp::Edit, 0),
                Rest,
            ],
        ),
    ];
    cases.extend(back_without_a_file());
    cases.push((
        "the user answers for a text that is no page, and Holon deletes the page before the answer runs",
        Start::Both,
        vec![
            open(0),
            typed(0, TextOp::Edit, 0),
            typed(0, TextOp::Garble, 0),
            save(0),
            Action::Settle,
            Action::Extra(Extra::Asks),
            Action::Answer {
                at: 0,
                pick: 0,
                agent: false,
                old: false,
            },
            DeletePage,
            Action::Settle,
            Action::Extra(Extra::PageIs(PageEnd {
                live: false,
                file: true,
                record: true,
            })),
            Rest,
            Action::Extra(Extra::WordKept("w4")),
        ],
        Want::Has("that the page lives on", page_lives_on),
    ));
    cases.push((
        "the disk refuses the first write of a page, and Holon deletes the page",
        Start::PageOnly,
        vec![
            Action::AtOnce,
            Action::RunUntil(Kind::FreeSlot),
            Action::ReleaseKind {
                kind: Kind::FreeSlot,
                fault: Fault::Never,
            },
            DeletePage,
            Rest,
            gone(),
            Action::Extra(Extra::NoNotice),
        ],
        Want::Nothing,
    ));
    cases.extend(saves_beside_removal());
    cases.extend(last_sync_saved());
    cases.extend(both_delete());
    cases.extend(crashes());
    cases.extend(before_the_page());
    cases.extend(faults());
    cases.extend(live_again());
    cases.extend(known_deletions());
    cases.extend(old_texts());
    cases
}

/// A text that is no new edit comes after the deletion, or a job that began
/// before it fails: only an edit of the file brings the page back, with one
/// note.
fn old_texts() -> Vec<Example> {
    use Action::AtOnce;
    use Action::DeletePage;
    use Action::Rest;
    use Action::RunUntil;
    use Action::Settle;
    let gone = || Action::Extra(Extra::PageGone);
    let pass = |ms| Action::Extra(Extra::Pass { ms });
    let damage = || Action::DamagePage {
        at: 1,
        lines_gone: false,
    };
    let copied = Want::Has("a kept copy", tells_copy);
    let lives = Want::Has("that the page lives on", page_lives_on);
    let not_back = Want::Lacks("that the page lives on", page_lives_on);
    vec![
        (
            "a late save waits in its slot, then Holon deletes the page",
            Start::Both,
            vec![
                open(0),
                holon(HolonOp::Edit, 0),
                Settle,
                typed(0, TextOp::Edit, 0),
                late(0),
                DeletePage,
                Rest,
                gone(),
            ],
            copied,
        ),
        (
            "late saves of two programs wait in their slots, then Holon deletes the page",
            Start::Both,
            vec![
                open(0),
                holon(HolonOp::Edit, 0),
                Settle,
                open(1),
                holon(HolonOp::Edit, 0),
                Settle,
                Rest,
                damage(),
                typed(0, TextOp::Edit, 0),
                late(0),
                pass(2000),
                typed(1, TextOp::Edit, 0),
                late(1),
                pass(0),
                typed(0, TextOp::Edit, 0),
                late(0),
                Action::Extra(Extra::SlotsWait { older: 0, newer: 1 }),
                damage(),
                DeletePage,
                Rest,
                gone(),
            ],
            copied,
        ),
        (
            "the store has the text of a slot, the job fails, and Holon deletes the page",
            Start::Both,
            vec![
                open(0),
                holon(HolonOp::Edit, 0),
                Rest,
                typed(0, TextOp::Edit, 1),
                late(0),
                Action::Advance { ms: 600_100 },
                Action::ReleaseKind {
                    kind: Kind::ReadSlot,
                    fault: Fault::Before,
                },
                RunUntil(Kind::Save),
                Action::Release {
                    at: 0,
                    fault: Fault::Before,
                },
                DeletePage,
                Rest,
                gone(),
            ],
            not_back,
        ),
        (
            "the store has the text of the file, the job fails, and Holon deletes the page",
            Start::Both,
            vec![
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                RunUntil(Kind::Save),
                Action::Release {
                    at: 0,
                    fault: Fault::Before,
                },
                DeletePage,
                Rest,
                gone(),
            ],
            not_back,
        ),
        (
            "Holon deletes the page during the first take-in of its file",
            Start::Both,
            vec![
                AtOnce,
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::Apply),
                DeletePage,
                Rest,
                gone(),
            ],
            not_back,
        ),
        (
            "Holon deletes the page between the halves of a save, and its record ends before the second",
            Start::Both,
            vec![
                Rest,
                open(1),
                typed(1, TextOp::Edit, 0),
                Action::Advance { ms: 600_100 },
                Rest,
                Action::Save {
                    buffer: 1,
                    how: SaveHow::DeleteCreate,
                },
                DeletePage,
                Rest,
                Action::Extra(Extra::WordKept("w4")),
            ],
            Want::Nothing,
        ),
        (
            "a save makes a deleted page again, and the store answers with an error",
            Start::FileOnly,
            vec![
                open(1),
                DeletePage,
                Rest,
                gone(),
                Action::Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Action::ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::After,
                },
                Rest,
            ],
            lives,
        ),
    ]
}

pub const NOTHING_NAMES_IT: &str =
    "the records go back behind all that names a page that Holon deleted";

#[test]
fn a_page_deleted_before_the_records_go_back_is_unknown_only_when_nothing_names_it() {
    let RecordChange::Record(record) = record() else {
        unreachable!("it is a record")
    };
    let file = record.file.clone();
    for (left, deleted, unknown) in [
        (vec![], true, true),
        (vec![], false, false),
        (vec![(*record).clone()], true, false),
    ] {
        let mut seen = RemovalSeen {
            file_named: true,
            ..RemovalSeen::default()
        };
        seen.page_deleted();
        let saved = Loaded {
            files: left,
            ..Loaded::default()
        };
        assert_eq!(seen.records_lost(&saved, &file, deleted), unknown);
        assert_eq!(seen.permits().no_note, unknown);
    }
}
