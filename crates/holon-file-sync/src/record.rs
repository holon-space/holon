//! What the last sync left, and the store that keeps it over a restart.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use holon_api::BlockWriteField;
use holon_api::RenderLoss;
use holon_api::Value;

use crate::decide::known_text;
use crate::file_port::DiskSeen;
use crate::file_port::FileChange;
use crate::file_port::SlotName;
use crate::file_port::WhyKept;
use crate::format::Format;
use crate::format::FormatVersion;
use crate::store_port::MovedFrom;
use crate::store_port::StoreVersion;
use crate::store_port::StoredBlock;
use crate::types::ChangeNo;
use crate::types::FileKey;
use crate::types::LineId;
use crate::types::PageId;
use crate::types::Reason;
use crate::types::Stamp;
use crate::types::TextHash;
use crate::types::UnreadPlace;
use crate::types::WallTime;

#[derive(Debug, Clone, PartialEq)]
pub struct FileRecord {
    pub file: FileKey,
    /// The page that the file names. Two files can name one page; one of them
    /// has a [`Refusal`] then.
    pub page: PageId,
    pub base: Base,
    /// The stamp of `base` proves nothing: its text was read in the clock step
    /// of its save, or nobody knows when. A store reads a row without this
    /// value as `true`.
    pub base_young: bool,
    /// The path at which `base` was the text of the file, when it is another
    /// one: a person renamed the file, and no take-in has seen the new name.
    pub base_file: Option<FileKey>,
    /// The folder that the pages above the page gave its file at the last sync,
    /// also when the file lay elsewhere. `None`: not known, so nobody moved.
    pub folder: Option<String>,
    /// The version of the store that this record was made with. `None`: not
    /// known, so no line counts as deleted in the store.
    pub store: Option<StoreVersion>,
    /// All values that the store had for the page at the last sync, hashed as
    /// [`crate::notice::Versions::page`]. Read only when `format` is another
    /// version; `None`: each line counts as edited in Holon.
    pub stored: Option<TextHash>,
    /// False for a record from before this sync: it does not say how its last
    /// take-in ended, so the file is taken in before a write.
    pub paired: bool,
    /// `None`: not known.
    pub format: Option<FormatVersion>,
    /// The last save of the page that Holon did not write, also one of the text
    /// that both sides had. `None`: none is known.
    pub saved: Option<Stamp>,
    /// The lines of `base` whose word a slot text replaced in the store without
    /// a copy, with the time of the save of that slot. A later save of the page
    /// that still shows such a word chose it.
    pub over: BTreeMap<LineId, i128>,
    /// The store can already hold this text of the file, which is newer than
    /// the base. While the file shows another one, no line of it is deleted,
    /// and a text that it replaces is kept. Only a take-in or a write that
    /// ended well takes the mark away.
    pub being_taken_in: Option<TakenText>,
    /// The title that this take-in takes from the page and that no file shows.
    /// The user learns it when the store does not have it any more.
    pub old_title: Option<String>,
    pub open_write: Option<OpenWrite>,
    /// Only the lines that are not plain.
    pub lines: BTreeMap<LineId, LineMark>,
    /// Ids that were given to lines and are not in the file yet.
    pub new_ids: Vec<NewId>,
    pub refusal: Option<Refusal>,
    /// Refused as a second file while the other one could not be read, and
    /// never beside a text of it: the file can be the renamed one, so its text
    /// is no old copy.
    pub home_unread: bool,
    pub waits: Vec<Wait>,
    pub owes: BTreeSet<Owed>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TakenText {
    Known(TextHash),
    /// Also when it can be more than one text.
    NotKnown,
}

/// `certain`: no take-in and no write was open as the file went. Else a line
/// that the store lacks can be one that a stopped take-in deleted, and a new
/// file that shows it keeps it.
pub(crate) fn version_of_row(store: Option<StoreVersion>, certain: bool) -> Option<StoreVersion> {
    planted_faults::fault!(
        "holon-file-sync::a-line-that-a-stopped-take-in-deleted-goes-from-the-new-file-of-its-page",
        store.filter(|_| certain),
        store
    )
}

/// What a job of one file learned about lines that the record of another file
/// names. Only the job of that file saves the rest of its record.
#[derive(Debug, Clone, PartialEq)]
pub struct OtherMarks {
    pub file: FileKey,
    pub page: PageId,
    pub marks: BTreeMap<LineId, LineMark>,
    /// The last sync that the job read, when `marks` are those of lines that
    /// had none: they say nothing about a newer sync.
    pub first_at: Option<Arc<str>>,
}

impl FileRecord {
    /// The marks are about the lines of one page: a file that got another page
    /// takes none of them.
    pub fn learn(&mut self, other: &OtherMarks) {
        assert_eq!(self.file, other.file);
        if self.page != other.page {
            return;
        }
        let same_sync = other.first_at.is_some() && known_text(&self.base) == other.first_at;
        if planted_faults::fault!(
            "holon-file-sync::the-first-mark-of-a-line-in-another-file-is-dropped",
            same_sync,
            false
        ) {
            self.lines.extend(other.marks.clone());
        } else {
            self.learn_marks(&other.marks);
        }
    }

    /// A mark that is no copy says something only about a line that still has
    /// one.
    pub(crate) fn learn_marks(&mut self, marks: &BTreeMap<LineId, LineMark>) {
        for (id, mark) in marks {
            if *mark == LineMark::Copy || self.lines.contains_key(id) {
                self.lines.insert(id.clone(), mark.clone());
            }
        }
    }

    /// The version of the store for the row of a page that loses its file.
    pub(crate) fn store_without_file(&self) -> Option<StoreVersion> {
        let certain = self.being_taken_in.is_none() && self.open_write.is_none();
        planted_faults::fault!(
            "holon-file-sync::a-page-without-a-file-forgets-the-version-of-the-store",
            version_of_row(self.store.clone(), certain),
            None
        )
    }

    /// The stamp with which the file still has the text of its record.
    pub(crate) fn sure_stamp(&self) -> Option<Stamp> {
        let is_sure = planted_faults::fault!(
            "holon-file-sync::a-start-forgets-which-records-are-sure",
            !self.base_young,
            false
        ) || planted_faults::fault!(
            "holon-file-sync::a-young-record-says-what-a-file-that-nobody-can-read-has",
            false,
            true
        );
        match &self.base {
            Base::Known { stamp, .. } => stamp.filter(|_| is_sure),
            Base::None | Base::NotKnown(_) => None,
        }
    }

    /// The stamp of the last sync, when Holon wrote its text.
    pub(crate) fn written_by_holon(&self) -> Option<Stamp> {
        match &self.base {
            Base::Known { stamp, .. } => stamp.filter(|_| *stamp != self.saved),
            _ => None,
        }
    }

    /// No sync had the file: its page can be made from the path and is no fact.
    pub(crate) fn only_refused(&self) -> bool {
        matches!(self.base, Base::None) && self.open_write.is_none()
    }

    /// The disk refused the first write of the page.
    pub(crate) fn no_file_came(&self) -> bool {
        self.only_refused()
            && (self.refusal.as_ref())
                .is_some_and(|r| matches!(r.cause, Cause::DiskRefuses(_)) && r.saw.is_none())
    }

    /// What a [`Wait`] for this record holds, also when no line waits for the
    /// file.
    pub(crate) fn held(&self) -> Held {
        let is_second = matches!(self.base, Base::None)
            && (self.refusal.as_ref()).is_some_and(|r| matches!(r.cause, Cause::SecondFile { .. }));
        if planted_faults::fault!(
            "holon-file-sync::a-paste-beside-a-second-file-starts-its-take-in-for-ever",
            is_second,
            false
        ) {
            return Held::Text(second_file());
        }
        self.synced().into()
    }

    /// The text of the last sync and the
    /// marks. Not the time that a pasted line has left, which
    /// each save can change.
    pub(crate) fn synced(&self) -> Option<TextHash> {
        let Base::Known { text, .. } = &self.base else {
            return None;
        };
        let mark = |(id, mark): (&LineId, &LineMark)| {
            let kind = match mark {
                LineMark::Copy => "copy",
                LineMark::CutCopy => "cutcopy",
                LineMark::Waits { was: Some(_), .. } => "gone",
                LineMark::Waits { was: None, .. } => "new",
                LineMark::ReadOnly => "readonly",
                LineMark::NotOut => "notout",
            };
            format!("{kind} {}\n", id.as_str())
        };
        let marks = planted_faults::fault!(
            "holon-file-sync::a-wait-for-a-page-does-not-see-its-marks",
            self.lines.iter().map(mark).collect(),
            String::new()
        );
        Some(TextHash::of(&format!("{:?}\n{marks}", TextHash::of(text))))
    }

    /// The lines that the file had as its own at the last sync, and the cut
    /// ones that wait.
    pub(crate) fn synced_ids(&self, format: &dyn Format) -> BTreeSet<LineId> {
        let Base::Known { text, .. } = &self.base else {
            return BTreeSet::new();
        };
        let mut ids = format.ids_in(text);
        for (id, mark) in &self.lines {
            match mark {
                LineMark::Copy | LineMark::CutCopy | LineMark::Waits { was: None, .. } => {
                    ids.remove(id);
                }
                LineMark::Waits { was: Some(_), .. } => {
                    ids.insert(id.clone());
                }
                LineMark::ReadOnly | LineMark::NotOut => {}
            }
        }
        ids
    }

    /// No sync had this file yet, and no take-in of it began.
    pub(crate) fn is_first_try(&self) -> bool {
        matches!(self.base, Base::None)
            && self.open_write.is_none()
            && self.refusal.is_none()
            && self.being_taken_in.is_none()
    }

    /// The page of a text at this path that names none. Only the id in its text
    /// made a refused copy one of its page.
    pub(crate) fn page_without_id(&self) -> PageId {
        let was_copy = self.only_refused()
            && (self.refusal.as_ref())
                .is_some_and(|refusal| matches!(refusal.cause, Cause::SecondFile { .. }));
        if planted_faults::fault!(
            "holon-file-sync::a-text-without-an-id-at-the-path-of-a-refused-copy-is-that-copy",
            was_copy,
            false
        ) {
            crate::lines::page_of_file(&self.file)
        } else {
            self.page.clone()
        }
    }
}

impl TakenText {
    /// The mark when a take-in of this text begins and `before` still stands.
    pub(crate) fn over(self, before: Option<TakenText>) -> TakenText {
        let mark = match before {
            Some(before) if before != self => planted_faults::fault!(
                "holon-file-sync::a-second-text-replaces-the-one-that-the-mark-names",
                TakenText::NotKnown,
                self
            ),
            _ => self,
        };
        planted_faults::fault!(
            "holon-file-sync::the-mark-does-not-know-its-text",
            mark,
            TakenText::NotKnown
        )
    }
}

/// The text that both sides had at the last sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Base {
    Known {
        text: Arc<str>,
        /// Of the file that held the text. `None`: not known, so the file is
        /// read.
        stamp: Option<Stamp>,
    },
    /// There was no sync yet.
    None,
    /// There was one, and its text cannot be read. No side wins in silence.
    NotKnown(Reason),
}

#[derive(Debug, Clone, PartialEq)]
pub enum LineMark {
    /// The file holds the line as a copy. Its text is no base of the line.
    Copy,
    /// A pasted copy that the user cut while Holon wrote the file, so that the
    /// write put it back. With the text of the last sync it is no line of the
    /// file, and the next write leaves it out.
    CutCopy,
    /// Read, but not taken in: it waits for another file. The line can be gone
    /// from this file; `was` is then its base.
    Waits {
        /// The line at the last sync; `None`: it is new in this file.
        was: Option<Box<StoredBlock>>,
        /// The time awake after which a pasted line becomes a line of its own.
        left: Option<Duration>,
        /// The file of the page went with the line, and Holon wrote the next
        /// one without it. So the user did not cut it there.
        with_file: bool,
        /// For a pasted line: the line in its old file when it was pasted.
        /// `None`: not known, as in a record without this value.
        original: Option<Box<StoredBlock>>,
    },
    ReadOnly,
    /// Holon took it off the page, and the write that takes it out of the file
    /// did not start. A file without the line says nothing about the user then.
    NotOut,
}

/// The line had no id in the file at this place of its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewId {
    /// The id that [`crate::format::Parsed`] gave it.
    pub place: LineId,
    pub id: LineId,
    /// Its text, so that a file that changed in the meantime gives the id to no
    /// other line.
    pub text: TextHash,
}

/// Work that follows from a text and is not done yet. Doing it two times is
/// harmless.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Owed {
    Rows,
    Images,
    HistoryEntry(ChangeNo),
    Command(Wrote),
}

/// What the command of the user is told about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Wrote {
    File,
    Removal,
}

/// Saved before the first step on the disk, also for a new file and a removal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenWrite {
    pub change: FileChange,
    /// The lines whose text in the file this write changes.
    pub lines: BTreeSet<LineId>,
    pub slot: SlotName,
}

/// A file that came off a page. Another program can still have it open, so it
/// lives longer than its write and longer than the record of its file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotRow {
    pub name: SlotName,
    pub page: PageId,
    pub file: FileKey,
    /// The next take-in compares with this text: what came off, and after a
    /// take-in the text that was taken in with the lines that it lacked.
    pub old: Base,
    /// The ids of the lines that have none in `old`. The page can have newer
    /// lines with the same text, so its base does not tell which ones they are.
    pub new_ids: Vec<NewId>,
    /// The text that was decided last. Another text in the slot is news.
    pub decided: (Stamp, TextHash),
    pub came_off: WallTime,
    pub changed: Option<WallTime>,
    /// The lines whose text of `old` the page brought back as an edit. `old`
    /// proves nothing for them: an edit in this slot is a conflict. A line goes
    /// when a take-in of this slot changes its text of `old`.
    pub back: BTreeSet<LineId>,
    /// The lines that somebody pasted into this slot while they lived on
    /// another page. `old` does not prove that this page had them.
    pub pasted: BTreeSet<LineId>,
    /// The pasted lines that waited in the text that came off. That text says
    /// nothing about the line: the store never had it.
    pub copies: BTreeSet<LineId>,
    /// The version of the store that has the text that was taken in last, as
    /// for [`FileRecord::store`]. `None` before the first take-in.
    pub store: Option<StoreVersion>,
    /// For how long this file was the page.
    pub was_page_for: Duration,
    /// The page of the text in the slot.
    pub holds: Holds,
    /// The text that says it. `None`: Holon does not know yet what came off,
    /// and `holds` is about the text that it expected.
    pub read: Option<(Stamp, TextHash)>,
}

/// A person can put the file of another page at the path just before Holon
/// writes there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holds {
    /// The page of the row, or a text that names no page.
    Own,
    Other(PageId),
    /// The text was cut or cannot be parsed, so it can be of any page.
    NotKnown,
}

/// The pages whose files went when no known file was left in the vault. Each
/// stays until a file of it is back or the user deletes it in Holon.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GoneTogether {
    /// Each with the path of the file that went. The file of another page can
    /// stand there now.
    pub pages: BTreeMap<PageId, FileKey>,
    /// No file of a known page is back.
    pub none_left: bool,
}

/// Why a page of the store has no file, though it had one. Nothing else shows
/// this at a start.
#[derive(Debug, Clone, PartialEq)]
pub struct NoFile {
    pub page: PageId,
    pub why: WhyNoFile,
    pub base: Base,
    /// The path at which `base` was the text of the file: a person can rename a
    /// file two times before a take-in sees it.
    pub base_file: FileKey,
    /// Those of the record that ended: a line that waits is in no base.
    pub lines: BTreeMap<LineId, LineMark>,
    /// As [`FileRecord::store`]. `None` too when the store could hold a text
    /// newer than `base` as the record ended: see [`NoFile::doubt`].
    pub store: Option<StoreVersion>,
    /// The state of the page in the store that the user is asked about. `None`:
    /// the user is not asked.
    pub state: Option<TextHash>,
}

impl NoFile {
    /// For the record of the next file of the page. The store can be older than
    /// the last sync, and without a version nobody sees that.
    pub(crate) fn doubt(&self) -> Option<TakenText> {
        planted_faults::fault!(
            "holon-file-sync::a-page-that-lost-its-file-in-a-doubt-comes-back-without-it",
            (self.store.is_none() && matches!(self.base, Base::Known { .. }))
                .then_some(TakenText::NotKnown),
            None
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhyNoFile {
    /// The file went, and Holon has a text of the page that was in no file.
    GoneWithNews,
    /// The file of another page took its place.
    Replaced { by: PageId, at: FileKey },
    /// The user removed the file `at`, and the page still has to leave the
    /// store.
    Going { at: FileKey },
}

/// The values of a deleted line that its file did not show, and all values when
/// Holon wrote them over an older text a short time before; none when Holon
/// deleted it, because its values went with it. The line can come
/// back in another file, so no record of a file holds them.
#[derive(Debug, Clone, PartialEq)]
pub struct Hidden {
    pub line: LineId,
    pub fields: Vec<(BlockWriteField, Value)>,
    /// Only for a page that went with its file: the lines of its last sync that
    /// it lacked then. One that Holon had moved to another page is no paste
    /// when the file comes back.
    pub moved_off: Vec<StoredBlock>,
    /// The line lives again, so the row is no proof of a deletion. A power cut
    /// can take the store back to before that: a line that is made then still
    /// gets the values.
    pub back: bool,
    pub at: WallTime,
}

impl Hidden {
    /// The save of a row without values can land after a newer row of its line.
    pub fn replaces(&self, old: &Self) -> bool {
        planted_faults::fault!(
            "holon-file-sync::a-late-row-without-values-replaces-the-newer-values",
            old.at <= self.at || old.fields.is_empty() && !self.fields.is_empty() && !self.back,
            true
        )
    }
}

/// The values that the text of a kept copy does not hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptRow {
    pub at: FileKey,
    pub lost: Vec<RenderLoss>,
    /// The page of the copy, and the place that nobody could read as it went:
    /// the page can still be there.
    pub may_be_in: Option<(PageId, UnreadPlace)>,
    /// The page of the copy, and what the notice says of it.
    pub why: Option<(PageId, WhyKept)>,
    pub saved: WallTime,
    /// The user closed the notice of the copy.
    pub dismissed: bool,
}

impl KeptRow {
    /// The row of the copy after this one lands on `old`. The same text of a
    /// page makes no second copy, so one copy can stand for values that went at
    /// two times.
    pub fn over(mut self, old: Option<&Self>) -> Self {
        // The user closed the notice of another time that the copy was kept.
        if let Some(newer) = old.filter(|old| self.dismissed && old.saved != self.saved)
            && planted_faults::fault!(
                "holon-file-sync::a-close-that-crosses-a-new-copy-closes-its-notice-too",
                true,
                false
            )
        {
            return newer.clone();
        }
        self.may_be_in = (self.may_be_in).or_else(|| old.and_then(|old| old.may_be_in.clone()));
        // A copy with a text that went at one of the two times is no copy for
        // safety.
        if let Some(old) = old
            && !matches!(self.why, Some((_, WhyKept::SameWord(_))))
            && self.why != old.why
        {
            self.why = (old.why.clone()).filter(|(_, why)| matches!(why, WhyKept::SameWord(_)));
        }
        let old = old.map(|old| old.lost.clone()).unwrap_or_default();
        let mut lost = planted_faults::fault!(
            "holon-file-sync::a-second-copy-with-the-same-text-takes-the-earlier-values-away",
            old,
            Vec::new()
        );
        for loss in self.lost {
            if !lost.contains(&loss) {
                lost.push(loss);
            }
        }
        self.lost = lost;
        self
    }
}

/// One entry for a line, over all files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineNote {
    /// The user deleted it in the file while Holon had changed it, or a paste
    /// brought words back that Holon can have deleted before a stop.
    PutBack { line: LineId, seen: TextHash },
    /// Holon's side stood over what the file said.
    Overruled { line: LineId, what: Overruled },
    /// The page lost this name: a new name of its file took the place of the
    /// title, or the file could not stay at the path where a person put it.
    OldTitle { page: PageId, title: String },
    /// A saved text lacks these lines, and nothing says whether its user
    /// deleted them or never saw them, also when no base is known: they stay.
    /// One entry for each text: of the page (`by` is `None`) and of each slot.
    Lacking {
        page: PageId,
        by: Option<SlotName>,
        lines: BTreeSet<LineId>,
    },
    /// It lives in another document now, with a new id. `told`: the late texts
    /// of the old line that are in a kept copy.
    MovedTo {
        new: LineId,
        from: MovedFrom,
        source: SourceLeft,
        told: BTreeSet<TextHash>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overruled {
    /// Both sides moved it; Holon's place stood.
    Place,
    /// It was deleted, and it lives on from a copy in a file. Values that the
    /// file does not show can be missing.
    Life,
    /// The pasted text is an older text of the line; Holon's text stood.
    OldText,
}

/// How far the second half of a move between two documents is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceLeft {
    /// The old line still lives.
    NotYet,
    Yes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub cause: Cause,
    /// The text that was refused; `None` when the cause is not in the text.
    pub saw: Option<TextHash>,
    /// The ids that stand in that text, see [`crate::format::Format::ids_in`].
    pub names: BTreeSet<LineId>,
    /// The state of the page in the store that was refused.
    pub page: Option<TextHash>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cause {
    /// Another file is the home of the page.
    SecondFile { home: FileKey },
    /// The file was emptied.
    Emptied,
    /// The text of the file is no page of this format.
    NoPage(Reason),
    /// The text ends in the middle of a letter and stays so.
    CutInLetter,
    /// The format cannot hold a line of Holon; the reason names it. Only an
    /// edit of this line helps.
    CannotWrite(Reason),
    /// The file of a shared page has no base, and the store does not hold the
    /// page: the file can be the only copy.
    ShareNotHere,
    /// The title of the page gives no path.
    NoPath(Reason),
    /// Another page has this path.
    PathTaken { by: PageId },
    /// The disk will not take this change before the user changes something.
    DiskRefuses(Reason),
    /// The text that Holon wants to write lacks a line that is on the page.
    WouldLose { line: LineId },
    /// A file that came off has a second name.
    SecondNameOfSlot { slot: SlotName },
}

/// A decision that waits for a row of the net. It is made again when the row
/// does not hold this any more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wait {
    pub row: Row,
    pub held: Held,
}

/// What a row held when a decision was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Held {
    Text(TextHash),
    /// A file is there, or its folder, and it cannot be read.
    Unreadable,
    /// See [`crate::job::Given::silent`].
    Silent,
    /// The row or its file was not there.
    Nothing,
}

impl Held {
    pub fn on_disk(seen: &DiskSeen) -> Self {
        match seen {
            DiskSeen::Text(shown) | DiskSeen::CutInLetter(shown) => {
                Self::Text(TextHash::of(&shown.text))
            }
            DiskSeen::Unreadable(_) | DiskSeen::FolderNotPresent => Self::Unreadable,
            DiskSeen::Gone(_) => Self::Nothing,
        }
    }
}

/// What a wait for the record of a second file of a page holds: a wait from
/// before the refusal ends once, and one from after it only with other news.
pub(crate) fn second_file() -> TextHash {
    TextHash::of("second")
}

impl From<Option<TextHash>> for Held {
    fn from(hash: Option<TextHash>) -> Self {
        hash.map_or(Self::Nothing, Self::Text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Row {
    Record(FileKey),
    OnDisk(FileKey),
    Page(PageId),
    Slot(SlotName),
    /// The file waits until no other file has this path, the one of its page.
    FreePath(FileKey),
    /// Until the page has a file again, or a listing proved that none is left.
    NoFile(PageId),
}

/// Its row went with the last commits of the records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LostSlot {
    pub name: SlotName,
    /// Read as [`crate::file_port::FilePort::read_slot`] does.
    pub now: DiskSeen,
}

/// All that a start finds. A part that cannot be read says so in its own row
/// and stops no other row.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Loaded {
    /// The store came from a join, and not every file was read since.
    pub joined: bool,
    pub files: Vec<FileRecord>,
    pub slots: Vec<SlotRow>,
    pub no_file: Vec<NoFile>,
    pub hidden: Vec<Hidden>,
    pub kept: Vec<KeptRow>,
    pub gone_together: GoneTogether,
    pub notes: Vec<LineNote>,
    /// Files in a slot folder that no row names.
    pub lost_slots: Vec<LostSlot>,
    /// The saved notes were damaged and are moved aside.
    pub notes_lost: Option<Reason>,
    /// One for each saved row that cannot be read and that no record stands
    /// for. The core shows each as a notice of the vault.
    pub damaged: Vec<Reason>,
}

#[expect(
    clippy::large_enum_variant,
    reason = "few of them live at once: the changes of one save"
)]
#[derive(Debug, Clone, PartialEq)]
pub enum RecordChange {
    /// Sets only [`FileRecord::being_taken_in`] in the saved row, and
    /// [`FileRecord::old_title`] when it has one. A file
    /// without a record gets a row that a later load leaves out: without a base
    /// no line is deleted and each replaced text is kept, with the mark or
    /// without it. The sender has compared `text` with the mark that is saved.
    Mark {
        file: FileKey,
        text: TakenText,
        old_title: Option<String>,
    },
    /// The whole record. A job saves only the one of its own file.
    Record(Arc<FileRecord>),
    /// Goes into the saved row with [`FileRecord::learn`]: that row can be
    /// newer than the one that the sender read. A file without a row gets none.
    OtherMarks(OtherMarks),
    /// The same commit takes away the rows of typed tables that came from the
    /// text of this file. Only when the saved record of the file belongs to
    /// this page: a job saves the record of its own page itself, and the sender
    /// does not know yet that it stands there.
    End {
        file: FileKey,
        page: PageId,
    },
    Slot(SlotRow),
    EndSlot(SlotName),
    NoFile(NoFile),
    EndNoFile(PageId),
    /// In the same save as the mark of the take-in that deletes the line, or as
    /// the first record after Holon deleted it (then without values). Goes in
    /// only when it [`Hidden::replaces`] the row of the line.
    Hidden(Hidden),
    /// The line is back and saved, or its time is over. Ends only the row of
    /// this time: this save can land after a newer row of the line.
    EndHidden {
        line: LineId,
        at: WallTime,
    },
    /// Replaces the saved one.
    GoneTogether(GoneTogether),
    /// Each file was read since the join: ends [`Loaded::joined`].
    JoinRead,
    /// In the same save as the mark of the take-in that makes the copy. Goes in
    /// [`KeptRow::over`] the row of the copy.
    Kept(KeptRow),
    /// The copy is gone. Ends only the row of this time, as
    /// [`RecordChange::EndHidden`].
    EndKept {
        copy: FileKey,
        saved: WallTime,
    },
    Notes(Vec<LineNote>),
    /// The history entry of a page that a file brought in.
    History {
        page: PageId,
        no: ChangeNo,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct RecordError(pub Reason);

#[async_trait]
pub trait RecordPort: Send + Sync {
    /// An error means that the sync cannot start.
    async fn load(&self) -> Result<Loaded, RecordError>;

    /// One commit for all of them. A base text is on the disk before the row
    /// that names it. The notes are on the disk before the commit: a note that
    /// is there twice is harmless, one that is lost is not. All saves land in
    /// the order of their starts. One that ended with an error can have landed.
    async fn save(&self, changes: &[RecordChange]) -> Result<(), RecordError>;
}

/// Does what [`Owed`] names. The history entry is no part of it: that one goes
/// into the commit of its record.
#[async_trait]
pub trait FollowPort: Send + Sync {
    async fn follow(&self, file: &FileKey, text: &str, what: Owed) -> Result<(), Reason>;
}
