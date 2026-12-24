//! What the net gives to an effect, and what the effect gives back. Only `net`
//! and `run` read it.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use crate::decide::After;
use crate::decide::Begun;
use crate::decide::Home;
use crate::file_port::DiskSeen;
use crate::file_port::ListError;
use crate::file_port::Listing;
use crate::file_port::SlotEnd;
use crate::file_port::SlotSeen;
use crate::net::Now;
use crate::record::Cause;
use crate::record::FileRecord;
use crate::record::Hidden;
use crate::record::KeptRow;
use crate::record::LineNote;
use crate::record::NoFile;
use crate::record::RecordError;
use crate::record::Row;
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

/// The net writes it, and a job reads it when its view names a page.
pub(crate) type Homes = Arc<Mutex<BTreeMap<PageId, Arc<FileRecord>>>>;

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
    /// For a take-in of a slot: [`FileRecord::saved`] with the last look at the
    /// page. A save of the text that Holon knows starts no job, so the record
    /// does not have it.
    pub page_saved: Option<Stamp>,
    /// The pages that have a slot and no file. Only for a file that no sync
    /// had: its page is not known before the read.
    pub removed: Arc<BTreeSet<PageId>>,
    /// The row of the page of this job; for a take-in the page that the last
    /// look of its file named.
    pub no_file: Option<NoFile>,
    /// For each page that the user deleted in Holon: the stamp and the text of
    /// its last sync.
    pub unwanted: Arc<BTreeMap<PageId, (Stamp, TextHash)>>,
    /// The row of each page without a file: a take-in marks the lines in them
    /// that it takes over.
    pub without_file: Arc<BTreeMap<PageId, NoFile>>,
    /// The file that the net knows as the one of the page that the last look of
    /// this file named. Never this file itself.
    pub home: Option<Home>,
    /// The page that the last look of the file named. The text that the job
    /// reads can name another one; then `home` and `no_file` say nothing.
    pub look_named: Option<PageId>,
    /// The last look read a text without a page id, or a job read one in this
    /// slot. The net starts the job then only after each new file was read.
    pub look_without_id: bool,
    /// No other file has the page: a listing that began after the last look
    /// that found the home gone, with each new file read, names none. For a
    /// slot: no file but the one that it came off.
    pub alone: bool,
    /// The rows whose text names a line, never a [`Row::Page`]. A line that is
    /// no key was not named by the look.
    pub holders: Arc<BTreeMap<LineId, BTreeSet<Row>>>,
    /// The records of the files in `holders`, of the file of each page that a
    /// wait of the own record names, and of each file whose take-in runs or was
    /// stopped: the store can have its new lines, and no record names them yet.
    pub records: Arc<BTreeMap<FileKey, Arc<FileRecord>>>,
    pub unsure: Arc<Mutex<Unsure>>,
    /// The record of the file that has each page, at the moment of the look.
    pub homes: Homes,
    /// The slots in `holders`. They can be slots of other pages. For
    /// [`Job::PageLost`]: the slots of other pages that hold its text.
    pub holder_slots: Arc<[SlotRow]>,
    /// [`Job::TakeSlot`]: the files whose last look named the page of the slot,
    /// without the path that the text came off.
    pub other_files: Arc<[FileKey]>,
    /// [`Job::PageLost`]: a file that nobody can read, or a text that came
    /// off the path of another page, can be the file of this one.
    pub in_unread_slot: bool,
    /// The page that has the path which the last try of this page found.
    /// `None` also when no try found one yet.
    pub path_owner: Option<PageId>,
    /// The path for the new title that the last try of this page asked about;
    /// `path_owner` is the answer.
    pub asked_path: Option<FileKey>,
    /// The time awake since the lines of the record began to wait for the time
    /// that is left in their marks.
    pub waited: Duration,
    /// Of all files: a line can come back in another one, and the job reads a
    /// text that no look saw.
    pub hidden: Arc<BTreeMap<LineId, Hidden>>,
    /// When the oldest text that waits in another slot of the page was saved
    /// (ns since 1970). A take-in of a slot takes no later text in before it.
    pub other_save: Option<i128>,
    pub notes: Arc<[LineNote]>,
    pub phase: Phase,
    pub now: Now,
    /// Since the start the file and the page were not compared yet, so the
    /// record can be older than both.
    pub first_look: bool,
    /// For how long the file that an exchange takes off was the page.
    pub was_page_for: Duration,
    /// The mark in the saved record, which an earlier try can have set.
    pub marked: Option<TakenText>,
    /// The page text, cut in the middle of a letter, that a take-in saw 5 s
    /// ago or more and waited on. Another text or stamp now is a new one.
    pub cut_before: Option<(Stamp, TextHash)>,
    /// The job writes into it what it begins, also for a job that hangs.
    pub begun: Arc<Mutex<Begun>>,
    /// The job passed its time limit: from now on it changes nothing more.
    pub gave_up: Arc<AtomicBool>,
    /// The text of the store change that the store can have without a known
    /// end. It is set before the job asks `gave_up`, so after the limit no
    /// change of another text begins.
    pub applying: Arc<Mutex<Option<TakenText>>>,
    /// Gets [`JobEnd::opened`] when it is saved, for a write that hangs.
    pub opened: Arc<Mutex<Option<FileRecord>>>,
}

/// The deletions by a file that its record can lack.
#[derive(Debug, Default)]
pub struct Unsure {
    /// A take-in of these files was stopped, so nobody knows what it deleted.
    pub stopped: BTreeSet<FileKey>,
    /// What jobs deleted whose saves waited as this job started.
    pub deleted: BTreeSet<LineId>,
    /// [`Given::begun`] of each job that runs or ran beside this one.
    pub beside: Vec<Arc<Mutex<Begun>>>,
}

impl Unsure {
    /// A job deleted the line because of a file. A job tells it before its
    /// store change begins.
    pub fn by_a_file(&self, line: &LineId) -> bool {
        let saved_later = planted_faults::fault!(
            "holon-file-sync::a-deletion-by-a-file-counts-as-one-by-holon-while-its-save-waits",
            self.deleted.contains(line),
            false
        );
        let beside = self.beside.iter().any(|begun| {
            let begun = begun.lock().expect("no panic holds it");
            planted_faults::fault!(
                "holon-file-sync::a-job-beside-hides-that-holon-deleted-a-line",
                begun.deleted.contains(line),
                true
            )
        });
        saved_later
            || planted_faults::fault!(
                "holon-file-sync::a-deletion-by-a-file-counts-as-one-by-holon-while-its-job-runs",
                beside,
                false
            )
    }
}

/// The page of a text, as far as the text says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Names {
    Page(Option<PageId>),
    /// The text does not parse. It can be the file of each page whose id
    /// stands in it.
    Damaged(BTreeSet<LineId>),
}

impl Names {
    pub fn pages(&self) -> BTreeSet<PageId> {
        match self {
            Self::Page(page) => page.iter().cloned().collect(),
            Self::Damaged(ids) => ids.clone(),
        }
    }
}

#[derive(Debug)]
pub(crate) enum End {
    Look {
        disk: DiskSeen,
        /// `None`: no text was read.
        names: Option<Names>,
    },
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
    /// The store does not have it.
    pub absent: bool,
    /// The block with a value that nobody can read, and why.
    pub damaged: Option<(LineId, Reason)>,
}

#[derive(Debug, Default)]
pub(crate) struct JobEnd {
    /// `None`: no view, or one that told nothing of the page.
    pub page_seen: Option<PageSeen>,
    /// The mark in the saved record, so the next try does not save it again.
    pub marked: Option<TakenText>,
    /// Only the rows that a save has really written.
    pub hidden: Vec<Hidden>,
    /// The record with the open write and the row of its slot, saved in one
    /// commit before the first step on the disk. Without the open write when
    /// the job stopped before that step.
    pub opened: Option<FileRecord>,
    /// The records of other files that were saved before the store change.
    /// Those of `after` are newer.
    pub forgot: Vec<FileRecord>,
    /// The same for the pages without a file.
    pub forgot_rows: Vec<NoFile>,
    /// The saved record of these files can have a mark for a store change that
    /// did not come.
    pub take_back: BTreeMap<FileKey, PageId>,
    /// The same for the pages without a file.
    pub take_back_rows: BTreeSet<PageId>,
    pub opened_slot: Option<SlotRow>,
    /// What the file held at the exchange; it is in the slot now.
    pub came_off: Option<Shown>,
    /// A take-in of a slot read this text, which is newer than
    /// [`Given::other_save`], and took nothing in.
    pub slot_moved: Option<(Stamp, TextHash)>,
    /// A take-in of a slot read this text, which lost the page id, and took
    /// nothing in: another file can have the id.
    pub slot_lost_id: Option<(Stamp, TextHash)>,
    /// The last read of the slot by its take-in failed. `seen` is only about a
    /// path.
    pub slot_unread: Option<Reason>,
    /// The last look of the job at its own file. After an exchange only the
    /// read-back counts: `None` when a program can still write into the page,
    /// so the net looks again one second later.
    pub seen: Option<DiskSeen>,
    /// For each text in `seen` and in `after`.
    pub names: BTreeMap<TextHash, Names>,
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
    /// The next try needs to know who has this path. `after` is `None` then.
    /// With an empty `after`: a page that has no file yet waits until the
    /// record of another page at this path ends. An answer about such a page
    /// is tried again after a time.
    pub asks_path: Option<FileKey>,
    /// The kept copies, in the order in which they were saved, each with the
    /// values that its text does not hold.
    pub kept: Vec<KeptRow>,
    /// With an `after` that changes a record: the write did not start and is
    /// still owed, so the next try comes soon. With an empty `after`: no try
    /// helps before the page or its file changes. Without `after`: a port
    /// failed, and the next try comes soon.
    pub failed: Option<Reason>,
}
