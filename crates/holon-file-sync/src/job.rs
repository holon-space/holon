//! What the net gives to an effect, and what the effect gives back. Only `net`
//! and `run` read it.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use crate::decide::After;
use crate::file_port::DiskSeen;
use crate::file_port::ListError;
use crate::file_port::Listing;
use crate::file_port::SlotEnd;
use crate::file_port::SlotSeen;
use crate::net::Now;
use crate::record::Cause;
use crate::record::FileRecord;
use crate::record::LineNote;
use crate::record::RecordError;
use crate::record::Refusal;
use crate::record::SlotRow;
use crate::record::TakenText;
use crate::types::ChangeNo;
use crate::types::FileKey;
use crate::types::LineId;
use crate::types::PageId;
use crate::types::Phase;
use crate::types::Reason;
use crate::types::Shown;
use crate::types::Stamp;
use crate::types::TextHash;

/// The memory of the net at the start of a job.
#[derive(Debug, Clone)]
pub(crate) struct Given {
    /// Without the mark `being_taken_in` that this job itself saves.
    pub record: Option<Arc<FileRecord>>,
    /// For a file without a record: what a first write that still runs saved
    /// before its first step on the disk. The file can hold that text.
    pub first_write: Option<Arc<FileRecord>>,
    pub slot: Option<SlotRow>,
    /// The other slots of the page, the one that came off first at the front.
    /// Empty for a file without a record: its page is not known yet.
    pub slots: Arc<[SlotRow]>,
    /// When the oldest text that waits in another slot of the page was saved
    /// (ns since 1970). A take-in of a slot takes no later text in before it.
    pub other_save: Option<i128>,
    pub notes: Arc<[LineNote]>,
    pub phase: Phase,
    pub now: Now,
    /// For how long the file that an exchange takes off was the page.
    pub was_page_for: Duration,
    /// The mark in the saved record, which an earlier try can have set.
    pub marked: Option<TakenText>,
    /// The page text, cut in the middle of a letter, that a take-in saw 5 s
    /// ago or more and waited on. Another text or stamp now is a new one.
    pub cut_before: Option<(Stamp, TextHash)>,
    /// The job passed its time limit: from now on it changes nothing more.
    pub gave_up: Arc<AtomicBool>,
    /// The text of the store change that the store can have without a known
    /// end. It is set before the job asks `gave_up`, so after the limit no
    /// change of another text begins.
    pub applying: Arc<Mutex<Option<TakenText>>>,
    /// Gets [`JobEnd::opened`] when it is saved, for a write that hangs.
    pub opened: Arc<Mutex<Option<FileRecord>>>,
}

/// The reason in [`Cause::NoPage`] of a page text that stays cut.
/// shortcut: only this text tells a refused cut text from a refused whole one
/// with the same letters; a `Cause` of its own when a second place needs it.
pub(crate) const CUT_IN_LETTER: &str = "the file ends in the middle of a letter";

impl Refusal {
    /// The whole text with the same letters is not refused.
    pub(crate) fn of_cut_text(&self) -> bool {
        matches!(&self.cause, Cause::NoPage(reason) if reason.0 == CUT_IN_LETTER)
    }
}

#[derive(Debug)]
pub(crate) enum End {
    Look(DiskSeen),
    Scan(Result<Listing, ListError>),
    LookSlot(SlotSeen),
    SlotText(DiskSeen),
    Job(Box<JobEnd>),
    RemoveSlot(SlotEnd),
    SaveStore(Result<ChangeNo, Reason>),
    SaveRecords(Result<(), RecordError>),
    Follow(Result<(), Reason>),
}

/// What the store told of a page.
#[derive(Debug, Clone)]
pub(crate) struct PageSeen {
    pub page: PageId,
    /// The block with a value that nobody can read, and why.
    pub damaged: Option<(LineId, Reason)>,
}

#[derive(Debug, Default)]
pub(crate) struct JobEnd {
    /// `None`: no view, or one that told nothing of the page.
    pub page_seen: Option<PageSeen>,
    /// The mark in the saved record, so the next try does not save it again.
    pub marked: Option<TakenText>,
    /// The record with the open write and the row of its slot, saved in one
    /// commit before the first step on the disk. Without the open write when
    /// the job stopped before that step.
    pub opened: Option<FileRecord>,
    pub opened_slot: Option<SlotRow>,
    /// What the file held at the exchange; it is in the slot now.
    pub came_off: Option<Shown>,
    /// A take-in of a slot read this text, which is newer than
    /// [`Given::other_save`], and took nothing in.
    pub slot_moved: Option<(Stamp, TextHash)>,
    /// The last look of the job at its own file. After an exchange only the
    /// read-back counts: `None` when a program can still write into the page,
    /// so the net looks again one second later.
    pub seen: Option<DiskSeen>,
    /// The path that `seen` is about.
    pub path: Option<FileKey>,
    /// An Apply of a take-in of this text began and did not say how it ended:
    /// the store can have the change.
    pub apply_in_doubt: Option<TextHash>,
    /// `None`: a port failed before the end was known. Nothing is concluded.
    pub after: Option<After>,
    /// Why a page without a file gets none; `after` is empty then. The refusal
    /// of a page with a file stands in its record.
    pub refused: Option<Cause>,
    /// The kept copies, in the order in which they were saved.
    pub kept: Vec<FileKey>,
    /// With an `after` that changes a record: the write did not start and is
    /// still owed, so the next try comes soon. With an empty `after`: no try
    /// helps before the page or its file changes. Without `after`: a port
    /// failed, and the next try comes soon.
    pub failed: Option<Reason>,
}
