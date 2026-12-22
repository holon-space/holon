//! What the last sync left, and the store that keeps it over a restart.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::file_port::FileChange;
use crate::file_port::SlotName;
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
use crate::types::WallTime;

#[derive(Debug, Clone, PartialEq)]
pub struct FileRecord {
    pub file: FileKey,
    /// The page that the file names. Two files can name one page; one of them
    /// has a [`Refusal`] then.
    pub page: PageId,
    pub base: Base,
    /// The version of the store that this record was made with. `None`: not
    /// known, so no line counts as deleted in the store.
    pub store: Option<StoreVersion>,
    /// `None`: not known.
    pub format: Option<FormatVersion>,
    /// The store can already hold this text of the file, which is newer than
    /// the base. While the file shows another one, no line of it is deleted,
    /// and a text that it replaces is kept. Only a take-in or a write that
    /// ended well takes the mark away.
    pub being_taken_in: Option<TakenText>,
    pub open_write: Option<OpenWrite>,
    /// Only the lines that are not plain.
    pub lines: BTreeMap<LineId, LineMark>,
    /// Ids that were given to lines and are not in the file yet.
    pub new_ids: Vec<NewId>,
    pub refusal: Option<Refusal>,
    pub waits: Vec<Wait>,
    pub owes: BTreeSet<Owed>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TakenText {
    Known(TextHash),
    /// Also when it can be more than one text.
    NotKnown,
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
    /// Read, but not taken in: it waits for another file.
    Waits {
        /// The line at the last sync; `None`: it is new in this file.
        was: Option<Box<StoredBlock>>,
        /// The time awake after which a pasted line becomes a line of its own.
        left: Option<Duration>,
    },
    ReadOnly,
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
    /// The version of the store that has the text that was taken in last, as
    /// for [`FileRecord::store`]. `None` before the first take-in.
    pub store: Option<StoreVersion>,
    /// For how long this file was the page.
    pub was_page_for: Duration,
}

/// Why a page of the store has no file, though it had one. Nothing else shows
/// this at a start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoFile {
    pub page: PageId,
    pub why: WhyNoFile,
    pub base: Base,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhyNoFile {
    /// The file went, and Holon has a text of the page that was in no file.
    GoneWithNews,
    /// The file of another page took its place.
    Replaced { by: PageId, at: FileKey },
}

/// One entry for a line, over all files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineNote {
    /// The user deleted it in the file while Holon had changed it.
    PutBack { line: LineId, seen: TextHash },
    /// Holon's side stood over what the file said.
    Overruled { line: LineId, what: Overruled },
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
    /// Holon deleted it, and it lives on from a copy in a file.
    Life,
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
    /// The format cannot hold a line of Holon; the reason names it. Only an
    /// edit of this line helps.
    CannotWrite(Reason),
    /// The file of a shared page has no base, and the store does not hold the
    /// page: the file can be the only copy.
    ShareNotHere,
    /// The file of a shared page brings in a line of another page.
    LineOfAnotherPage { line: LineId, page: PageId },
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
    /// `None`: the row was not there.
    pub held: Option<TextHash>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Row {
    Record(FileKey),
    OnDisk(FileKey),
    Page(PageId),
    Slot(SlotName),
}

/// All that a start finds. A part that cannot be read says so in its own row
/// and stops no other row.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Loaded {
    pub files: Vec<FileRecord>,
    pub slots: Vec<SlotRow>,
    pub no_file: Vec<NoFile>,
    pub notes: Vec<LineNote>,
    /// Files in a slot folder that no row names.
    pub lost_slots: Vec<SlotName>,
    /// The saved notes were damaged and are moved aside.
    pub notes_lost: Option<Reason>,
    /// One for each saved row that cannot be read and that no record stands
    /// for. The core shows each as a notice of the vault.
    pub damaged: Vec<Reason>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RecordChange {
    /// Sets only [`FileRecord::being_taken_in`] in the saved row. A file
    /// without a record gets a row that a later load leaves out: without a base
    /// no line is deleted and each replaced text is kept, with the mark or
    /// without it. The sender has compared `text` with the mark that is saved.
    Mark {
        file: FileKey,
        text: TakenText,
    },
    /// The whole record.
    Record(Arc<FileRecord>),
    End(FileKey),
    Slot(SlotRow),
    EndSlot(SlotName),
    NoFile(NoFile),
    EndNoFile(PageId),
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
