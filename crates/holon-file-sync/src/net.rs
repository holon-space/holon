//! When something is done. The net holds for each file what the disk shows and
//! what the last sync left, and for each page that the store moved on; work is
//! due when these differ.

mod def;
mod ends;
mod hang;
mod places;
mod rest;
mod waiting;
pub(crate) mod whereis;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

pub use def::file_sync_net;
use holon_api::RenderLoss;
use holon_api::Value;
use holon_net::exec::AttemptId;
use holon_net::exec::Content;
use holon_net::exec::EffectRequest;
use holon_net::exec::EffectResult;
use holon_net::exec::ExecError;
use holon_net::exec::Executor;
use holon_net::exec::Output;
use holon_net::exec::POOL_SUBJECT;
use holon_net::exec::Subject;

use self::def::*;
use self::ends::SCAN_AGAIN_MS;
use self::ends::pool_of;
use self::places::*;
use self::whereis::Told as MayBe;
use self::whereis::WhereIs;
use self::whereis::beside_copies;
use self::whereis::is_held_back;
use self::whereis::nothing_comes;
use self::whereis::only_held;
use self::whereis::switch_holds;
use self::whereis::where_is;
use crate::decide::Asked;
use crate::decide::Begun;
use crate::decide::Home;
use crate::decide::Job;
use crate::decide::folder::is_inside;
use crate::decide::folder::without_ending;
use crate::file_port::DiskSeen;
use crate::file_port::FileChange;
use crate::file_port::Scope;
use crate::file_port::SlotName;
use crate::file_port::UnreadableFolder;
use crate::file_port::WithoutAnswer;
use crate::format::Format;
use crate::job::Carried;
use crate::job::Given;
use crate::job::Homes;
use crate::job::LineFiles;
use crate::job::Names;
use crate::job::SlotsOfPages;
use crate::job::Unsure;
use crate::listing::Known;
use crate::notice::About;
use crate::notice::Answer;
use crate::notice::What;
use crate::record::Base;
use crate::record::Cause;
use crate::record::FileRecord;
use crate::record::GoneTogether;
use crate::record::Hidden;
use crate::record::Holds;
use crate::record::KeptRow;
use crate::record::LineMark;
use crate::record::LineNote;
use crate::record::Loaded;
use crate::record::LostSlot;
use crate::record::NoFile;
use crate::record::OpenWrite;
use crate::record::Owed;
use crate::record::RecordChange;
use crate::record::Row as Holder;
use crate::record::SlotRow;
use crate::record::TakenText;
use crate::record::WhyNoFile;
use crate::run::Ended;
use crate::store_port::StoreDoc;
use crate::store_port::StoredBlock;
use crate::types::Awake;
use crate::types::ChangeNo;
use crate::types::FileKey;
use crate::types::LineId;
use crate::types::PageId;
use crate::types::Phase;
use crate::types::Reason;
use crate::types::Shown;
use crate::types::Stamp;
use crate::types::TextHash;
use crate::types::WallTime;

/// Both clocks at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Now {
    pub awake: Awake,
    pub wall: WallTime,
}

/// What happened outside. Events can be lost, late or double: none of them is
/// the only sign of a change.
#[derive(Debug)]
pub enum Event {
    /// Something was done to this path.
    FileTouched(FileKey),
    /// Changes of files can have been missed.
    WatchLost,
    /// `false`: the folder cannot be watched, so it is listed more often.
    Watching(bool),
    StoreChanged {
        doc: StoreDoc,
        no: ChangeNo,
        /// Each page whose view is different now.
        pages: Vec<PageId>,
        /// The change came from another device.
        from_device: bool,
    },
    /// Changes of the store can have been missed; also sent once after the
    /// start.
    FeedRestarted {
        /// Each page that the store has now.
        pages: Vec<PageId>,
    },
    Answer(Asked, Answer),
    /// The user read this notice. It ends only one that lives by itself
    /// (`PutBack`, `Overruled`, `OldTitle`, `LinesStay`, `FolderEmptied`,
    /// `SharedStays`); a notice with a standing cause stays until its cause
    /// goes.
    Close(About, What),
    Ended(EffectId, Ended),
    /// The time of [`FileSync::next_due`] came.
    Due,
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EffectId(pub u64);

/// Run it with [`crate::carry_out`] and give its end back in
/// [`Event::Ended`]. Effects of one step do not wait for each other.
#[derive(Debug)]
pub struct Effect {
    pub id: EffectId,
    pub work: Work,
    /// Only for [`Work::Job`].
    pub(crate) given: Option<Given>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Work {
    Scan {
        scope: Scope,
        /// Only for a proof: no write of Holon runs beside it.
        known: Option<Known>,
    },
    Look(FileKey),
    LookSlot {
        slot: SlotName,
        /// Not only the stamp.
        text: bool,
    },
    Job(Job),
    RemoveSlot(SlotName, WithoutAnswer),
    SaveStore(StoreDoc),
    /// One commit.
    SaveRecords(Vec<RecordChange>),
    Follow(FileKey, Owed),
}

/// A token to write: place, subject, content.
type Row = (&'static str, String, Content);

/// One effect that did not end yet.
#[derive(Debug)]
struct Running {
    attempt: AttemptId,
    transition: Arc<str>,
    subject: String,
    input: Content,
    work: Work,
    /// The file that waits for this effect (the page for a write of a page
    /// without a file), fixed at its start.
    key: String,
    /// The `look` of `OnDisk(key)` at the start.
    look: Option<String>,
    /// The files that something else looked at since the start.
    looked: BTreeSet<FileKey>,
    /// The newest text of each page that something else read at a path since
    /// the start, or that a write of Holon took off.
    read_since: BTreeMap<(FileKey, Option<PageId>), Shown>,
    /// The notes that a job started with.
    given_notes: Arc<[LineNote]>,
    /// ms awake.
    started: i64,
    /// How long it can run before it counts as hung.
    limit: i64,
    /// Its time limit passed; the net goes on without it.
    hung: bool,
    /// Something newer is known than what a listing of this start can tell, or
    /// a later call of this kind and subject ended. For a follow: the file has
    /// another record than the one it was given.
    overtaken: bool,
    /// Another save landed the same records, or newer ones, or will land them.
    counted: bool,
    /// Tells the job the same.
    gave_up: Arc<AtomicBool>,
    /// See [`Given::applying`].
    applying: Arc<Mutex<Option<TakenText>>>,
    /// See [`Given::begun`].
    begun: Arc<Mutex<Begun>>,
    /// See [`Given::opened`].
    opened: Arc<Mutex<Option<FileRecord>>>,
    /// See [`Given::unsure`].
    unsure: Arc<Mutex<Unsure>>,
    /// The mark in the memory at the start of a job.
    mark_before: Option<TakenText>,
    /// What other jobs found out about lines since the start of this one, which
    /// hangs: its own record does not know it.
    learned: BTreeMap<LineId, LineMark>,
    /// The records and slots of the jobs that hung and ended while this one
    /// runs.
    ended_late: BTreeSet<Holder>,
    /// The store told a change since the start of this job.
    store_changed: bool,
}

impl Running {
    /// A listing or a look at a slot can run while the core is at rest.
    fn keeps_from_rest(&self) -> bool {
        !matches!(self.work, Work::Scan { .. } | Work::LookSlot { .. })
    }

    /// The job can give a page without a file its file.
    fn first_write(&self) -> bool {
        self.key == self.subject
            && matches!(
                self.work,
                Work::Job(Job::WriteOut(_) | Job::Answer(Asked::Page(_), _))
            )
    }

    fn reads_since(&mut self, file: &FileKey, page: Option<PageId>, shown: &Shown) {
        let at = (file.clone(), page);
        let newest = self.read_since.entry(at).or_insert_with(|| shown.clone());
        if newest.stamp.modified_ns <= shown.stamp.modified_ns {
            *newest = shown.clone();
        }
    }

    fn answers_about_a_page(&self) -> bool {
        matches!(self.work, Work::Job(Job::Answer(Asked::Page(_), _)))
    }
}

/// What a save of a store document holds: the change that it ends with, and how
/// many saves were asked for without a change that was told.
#[derive(Debug, Clone, Copy)]
struct Saved {
    no: i64,
    asked: i64,
}

impl Saved {
    fn max(self, other: Self) -> Self {
        Self {
            no: self.no.max(other.no),
            asked: self.asked.max(other.asked),
        }
    }
}

/// The page numbers that a record gets with its save. `None`: as they are.
#[derive(Debug, Default)]
struct Reached {
    taken: Option<String>,
    refused: Option<String>,
    /// The take-in knew that no other file of the page is left.
    alone: bool,
}

impl Reached {
    fn or(self, before: Self) -> Self {
        Self {
            taken: self.taken.or(before.taken),
            refused: self.refused.or(before.refused),
            alone: self.alone,
        }
    }
}

/// Changes of records whose save did not end yet.
#[derive(Debug, Default)]
struct Pending {
    changes: Vec<RecordChange>,
    /// The subjects that wait for this save: its key, and each file and page
    /// that `changes` are about. No two entries share one.
    of: BTreeSet<String>,
    /// Per document of the store, the change that its save must hold first.
    needs: BTreeMap<String, i64>,
    /// By the file of the record.
    reached: BTreeMap<String, Reached>,
    /// The save writes the notes as they are then.
    notes: bool,
    /// The save writes the records of these files as they are in the memory
    /// then.
    again: BTreeSet<String>,
    /// See [`Unsure::deleted`].
    deleted: BTreeSet<LineId>,
    /// See [`Unsure::written`].
    written: Vec<StoredBlock>,
}

impl From<Vec<RecordChange>> for Pending {
    fn from(changes: Vec<RecordChange>) -> Self {
        Self {
            changes,
            ..Self::default()
        }
    }
}

/// The record that stands at the file after these changes. An end takes only
/// the record of its page.
fn newest_record<'a>(
    changes: impl IntoIterator<Item = &'a RecordChange>,
    file: &FileKey,
) -> Option<&'a Arc<FileRecord>> {
    changes.into_iter().fold(None, |last, change| match change {
        RecordChange::Record(r) if r.file == *file => Some(r),
        RecordChange::End { file: ended, page } if ended == file => {
            last.filter(|r| r.page != *page)
        }
        _ => last,
    })
}

fn files_of_records(changes: &[RecordChange]) -> Vec<FileKey> {
    let files = changes.iter().filter_map(|change| match change {
        RecordChange::Record(r) => Some(r.file.clone()),
        _ => None,
    });
    files.collect()
}

impl Pending {
    /// A save that did not end well and the changes that came after its start.
    fn with_later(mut self, later: Option<Self>) -> Self {
        if let Some(later) = later {
            self.changes.extend(later.changes);
            self.of.extend(later.of);
            for (doc, no) in later.needs {
                let most = self.needs.entry(doc).or_insert(no);
                *most = no.max(*most);
            }
            for (file, reached) in later.reached {
                let before = self.reached.remove(&file).unwrap_or_default();
                self.reached.insert(file, reached.or(before));
            }
            self.notes |= later.notes;
            self.again.extend(later.again);
            self.deleted.extend(later.deleted);
            self.written.extend(later.written);
        }
        self.changes
            .retain(|c| !matches!(c, RecordChange::Notes(_)));
        self
    }
}

/// What only a notice shows. No guard reads it.
#[derive(Debug, Default)]
struct Told {
    vault_not_there: bool,
    unreadable: BTreeMap<FileKey, Reason>,
    /// Keyed like `pending`.
    record_not_saved: BTreeMap<String, Reason>,
    scan_failed: Option<Reason>,
    /// Of the last good listing.
    folders: Vec<UnreadableFolder>,
    /// See [`Listing::switch_runs`].
    switch_runs: Option<String>,
    slot_unreadable: BTreeMap<SlotName, Reason>,
    store_not_saved: BTreeMap<String, Reason>,
    /// Keyed by the `key` of the effect.
    failed: BTreeMap<String, (crate::notice::About, Reason)>,
    /// A good job of the file does not end it.
    follow_failed: BTreeMap<FileKey, Reason>,
    /// Pages without a file, with the reason why they get none.
    refused: BTreeMap<PageId, crate::record::Cause>,
    /// With the newest effect that ran when a job told it. 0: a listing found
    /// it.
    kept: BTreeMap<FileKey, EffectId>,
    /// New copies that a listing found while a first look ran. The end of that
    /// job says why they are there.
    kept_without_reason: BTreeSet<FileKey>,
    /// The kept copies of what went at the first look after the start, each
    /// with its page.
    gone_at_start: BTreeMap<FileKey, PageId>,
    /// The pages that went with their files while Holon ran, each with its last
    /// path.
    went_pages: BTreeMap<PageId, FileKey>,
    /// By the top page of the share: its pages that stay though their files
    /// went.
    stay_shared: BTreeMap<PageId, BTreeSet<PageId>>,
    /// Each with the ids that stand in its text.
    lost_slots: Vec<(LostSlot, BTreeSet<LineId>)>,
    /// The pages without a file that a proof told as lost: they stay told when
    /// another file goes. Of the others a file that is not read yet can be
    /// theirs.
    losses: BTreeMap<PageId, WhyNoFile>,
    /// Files with a refusal that the last run saved.
    refused_before: BTreeSet<FileKey>,
    /// Files of which this run read no text that the stamp of the last listing
    /// proves.
    other_text: BTreeSet<FileKey>,
    /// The last look or listing found no such file, and no event told of it
    /// since.
    went: BTreeSet<FileKey>,
    /// A job read a text of the file that a look during this job did not find.
    /// Only the next look says which one is newer. The value is what that look
    /// saw, or empty when it did not end yet.
    two_texts: BTreeMap<FileKey, String>,
    notes_lost: Option<Reason>,
    damaged: Vec<Reason>,
    /// The block with a value that nobody can read, by its page.
    damaged_pages: BTreeMap<PageId, (LineId, Reason)>,
    /// By the file whose take-in waits, each with the time of the first such
    /// take-in (ms awake).
    carried: BTreeMap<FileKey, Vec<(i64, Carried)>>,
    /// See [`crate::decide::After::not_held`]; no page has an empty list. After
    /// a start the first write of each page fills it again.
    not_held: BTreeMap<PageId, Vec<RenderLoss>>,
}

/// The record brings a refusal of its path that the one before did not have.
fn is_newly_refused_a_path(before: Option<&FileRecord>, record: &FileRecord) -> bool {
    let cause = |record: &FileRecord| record.refusal.as_ref().map(|r| r.cause.clone());
    let now = cause(record);
    matches!(now, Some(crate::record::Cause::PathTaken { .. })) && now != before.and_then(cause)
}

pub struct FileSync {
    exec: Executor,
    now: Now,
    watching: bool,
    records: BTreeMap<FileKey, Arc<FileRecord>>,
    /// See [`Loaded::joined`].
    joined: bool,
    /// Ms awake, of each record whose lines wait for a time. One save can hold
    /// two records of a file, so the net has the row of an older one.
    waits_since: BTreeMap<FileKey, i64>,
    /// See [`Given::homes`].
    homes: Homes,
    /// The last file of a page that has none now.
    last_homes: BTreeMap<PageId, FileKey>,
    /// The file of a page above these has another path since the last step.
    below_a_moved_file: BTreeSet<PageId>,
    /// See [`Given::slots_of_pages`].
    slots_of_pages: SlotsOfPages,
    slots: BTreeMap<SlotName, SlotRow>,
    slots_of: BTreeMap<PageId, BTreeSet<SlotName>>,
    /// The slots that programs can still write into, each with the names of
    /// these programs.
    held_slots: BTreeMap<SlotName, Vec<String>>,
    /// ms awake.
    started: i64,
    /// Each time that a row holds, with the subject whose guards wait for it.
    /// A time whose row changed since costs one decision.
    times: BTreeSet<(i64, String)>,
    no_file: Arc<BTreeMap<PageId, NoFile>>,
    /// See [`Given::hidden`].
    hidden: Arc<BTreeMap<LineId, Hidden>>,
    /// As the last save has it, or will have it.
    gone_together: GoneTogether,
    /// The page files that the last listing beside a known file found. A file
    /// that came into an emptied vault is none of them.
    known_files: BTreeSet<FileKey>,
    /// The page files and placeholders of the last listing that read each
    /// folder.
    listing: BTreeSet<FileKey>,
    /// The saved rows of the kept copies.
    lost_in_copies: BTreeMap<FileKey, KeptRow>,
    /// Only for the ids in a text.
    format: &'static dyn Format,
    /// As saved.
    notes: Arc<[LineNote]>,
    /// With the changes whose save did not end yet.
    notes_next: Vec<LineNote>,
    /// The path that the last write of a page asked for.
    asked_paths: BTreeMap<PageId, FileKey>,
    /// The save that wrote `notes`. 0: the last run of the app.
    notes_of: EffectId,
    /// The marks on the disk. A job saves its own one before the memory has it.
    marked: BTreeMap<FileKey, TakenText>,
    /// The text of a take-in that the store can have, of a file without a
    /// record.
    tried: BTreeMap<FileKey, TakenText>,
    /// See [`Begun`]. Until the next record of the file.
    begun: BTreeMap<FileKey, Begun>,
    /// The first and the last of the writes that the disk refused for good, one
    /// after the other (ms awake).
    disk_refused: BTreeMap<FileKey, (i64, i64)>,
    /// The pages whose file can show a line that the store could not place. No
    /// event names them when it can: their view stays the same.
    line_out_of_reach: BTreeSet<PageId>,
    /// When a listing last ended the waits of the pages without a file (ms
    /// awake).
    homeless_tried: Option<i64>,
    /// The pages that such a listing tried and that got no file since, and when
    /// the newest of them was tried first (ms awake).
    homeless_since: (BTreeSet<String>, i64),
    /// Since when a look at such a file fails with the same reason, in ms
    /// awake.
    unreadable_since: BTreeMap<FileKey, i64>,
    /// The pages without a file that wait for the next listing that tries them,
    /// each with the `homeless_tried` of when its wait began.
    homeless: BTreeMap<String, Option<i64>>,
    /// The limit in ms of the next job of this kind with this key.
    slow: BTreeMap<(String, Arc<str>), i64>,
    /// The cut text on which the last take-in waited, and since when (ms
    /// awake).
    cut_waits: BTreeMap<FileKey, (Stamp, TextHash, i64)>,
    /// The pages whose last take-in waited for their last lines.
    tail_waits: BTreeMap<FileKey, ends::TailWait>,
    /// The last text with news of each page that a read found at a path, and
    /// each text without a page id, oldest first. A restart forgets them.
    texts_read: waiting::TextsRead,
    /// How many jobs in a row left the text of the slot to an older one in
    /// another slot.
    slot_turns: BTreeMap<SlotName, u32>,
    /// The lines that no record names any more, since the last save that the
    /// memory took.
    no_record_names: BTreeSet<LineId>,
    /// The ones of [`Self::no_record_names`] that a slot has as pasted, or can
    /// have when the job ends that takes it in.
    gone_beside: BTreeMap<SlotName, BTreeSet<LineId>>,
    /// The first one of a file stays until a job carried it out.
    answers: BTreeMap<Asked, VecDeque<Answer>>,
    pending: BTreeMap<String, Pending>,
    saving: BTreeMap<String, Pending>,
    /// Files whose record is saved again when their job ends.
    saved_again_later: BTreeSet<FileKey>,
    running: BTreeMap<EffectId, Running>,
    next_id: u64,
    /// Files of the first listing that Holon writes too, without their first
    /// look.
    first_looks: Option<BTreeSet<FileKey>>,
    /// Pages of the loaded rows whose file and store were not at rest together
    /// since the start.
    not_compared: BTreeSet<PageId>,
    /// Listed pages without a record whose last look gave a text, or that had
    /// no look yet: each can be the file of a page that has no `Home`.
    can_be_home: BTreeSet<FileKey>,
    /// Files without a record whose last take-in named its page, with the text
    /// that it read: until this text changes, no other page can be in the file.
    named: BTreeMap<FileKey, (PageId, String)>,
    /// What the text says that the last look at the file gave. No entry: the
    /// file is gone, or no look gave a text yet.
    names: BTreeMap<FileKey, Names>,
    /// See [`SHOWN`].
    shown: BTreeMap<PageId, BTreeSet<FileKey>>,
    /// Files that a listing found new, changed or as a placeholder, and that
    /// had no look since. The look at a placeholder counts only when it found a
    /// text or no file.
    unread: BTreeSet<FileKey>,
    /// The time of a page can begin in this step, see [`HELD`].
    holds_change: bool,
    /// See [`NOT_KNOWN`].
    not_known: BTreeMap<String, CanHold>,
    /// The placeholders of the last good listing. "Gone" is no news of them.
    placeholders: BTreeSet<FileKey>,
    /// The sync conflict files of the last good listing.
    sync_conflicts: BTreeSet<FileKey>,
    /// What the last text said of each file that went.
    last_names: BTreeMap<FileKey, (Names, BTreeSet<LineId>)>,
    /// The stamp of the last text of each file that is gone or a placeholder.
    last_stamps: BTreeMap<FileKey, String>,
    /// The stamps of the page files and placeholders in the last good listing.
    listed_stamps: BTreeMap<FileKey, String>,
    /// The files that came to a path where Holon had seen none, each with its
    /// page and the [`PAGE_NOW`] of it at that look: a deletion after it is
    /// newer. A placeholder counts as its file; `None`: its path was not free.
    came_back: BTreeMap<FileKey, (PageId, Option<String>)>,
    /// The files whose path was free as their placeholder came there, each with
    /// the pages that the store changed since. A change of a page that Holon
    /// saw deleted before is not among them.
    free_before_placeholder: BTreeMap<FileKey, BTreeSet<PageId>>,
    /// The files of `free_before_placeholder` that Holon read since: a later
    /// save of one is newer than what the store changed before it.
    read_after_placeholder: BTreeSet<FileKey>,
    /// The pages that the last job saw deleted in the store.
    absent: BTreeSet<PageId>,
    /// The pages that the store lacked, or whose file Holon took off its path,
    /// as their record ended. shortcut: a restart forgets them, so a file
    /// without an id that comes after it brings the page back with a notice.
    /// Upgrade: save them.
    taken_off: BTreeSet<PageId>,
    /// The files of `came_back` that came after the deletion of their page,
    /// each with the time (ms) from which that counts: an event after it still
    /// tells of that deletion. 0: the page was in `absent` when they came. Else
    /// no job had seen the deletion, and its event can come until then.
    came_after_it: BTreeMap<FileKey, i64>,
    /// See [`crate::job::Given::stood_beside`]: each such file with the page.
    stood_beside: BTreeSet<(FileKey, PageId)>,
    /// Refused copies that nobody hears of before their take-in or the rest:
    /// the row came before that take-in, or the copy went together with its
    /// home.
    copies_untold: BTreeMap<FileKey, Arc<FileRecord>>,
    /// The files that wait for a look, each with the last effect that began
    /// before Holon heard of it.
    heard_of: BTreeMap<FileKey, EffectId>,
    /// The last effect that read a page in a file: the file and its inode.
    /// shortcut: a restart forgets it, so a newer copy of a file that goes then
    /// is its new name. Upgrade: save it.
    page_read: BTreeMap<PageId, (EffectId, FileKey, u64)>,
    /// The inode of each file that names a page, at its last look or take-in.
    inode_read: BTreeMap<FileKey, u64>,
    /// The lines that each row names: a file in its last text, a record in its
    /// base, its open write, its refused text and its marks, a slot in its old
    /// text and in the one that no job decided.
    named_in: BTreeMap<Holder, BTreeSet<LineId>>,
    /// The same from the side of the line.
    holders: Arc<BTreeMap<LineId, BTreeSet<Holder>>>,
    /// See [`Given::unwanted`].
    // shortcut: only the memory has it, so a stop before the slot is decided
    // leaves a told copy; a row on the disk when that copy is not wanted.
    unwanted: Arc<BTreeMap<PageId, (Stamp, TextHash)>>,
    /// See [`Given::stood`].
    stood: Arc<BTreeSet<PageId>>,
    /// The pages of [`Self::stood`] whose files came into the emptied vault.
    new_in_emptied: BTreeSet<PageId>,
    /// The last text of each slot.
    slot_texts: BTreeMap<SlotName, (TextHash, BTreeSet<LineId>)>,
    /// ms awake.
    scan_started: i64,
    /// A listing can find a change that no event told, and none began since:
    /// after the start, a lost watch, or a touch of a file that is not listed.
    /// A listing after this effect answers it.
    scan_asked: Option<EffectId>,
    told: Told,
}

impl std::fmt::Debug for FileSync {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileSync")
            .field("now", &self.now)
            .field("records", &self.records.len())
            .field("slots", &self.slots.len())
            .field("running", &self.running)
            .finish_non_exhaustive()
    }
}

fn ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).expect("the awake clock fits in i64 ms")
}

pub(crate) fn doc_subject(doc: &StoreDoc) -> String {
    match doc {
        StoreDoc::Global => "Global".into(),
        StoreDoc::Layout => "Layout".into(),
        StoreDoc::Share(name) => format!("share:{name}"),
    }
}

/// The row of a document that this run did not save yet.
fn not_saved() -> Content {
    content([
        ("no", "0".into()),
        ("at", "0".into()),
        ("asked", "0".into()),
        ("answered", "0".into()),
    ])
}

fn needs_of(store: &[(StoreDoc, ChangeNo)]) -> BTreeMap<String, i64> {
    let no = |no: ChangeNo| i64::try_from(no.0).expect("a change number fits in i64");
    store
        .iter()
        .map(|(doc, n)| (doc_subject(doc), no(*n)))
        .collect()
}

fn no_answer() -> Content {
    content([
        ("pending", flag(false)),
        ("at", "0".into()),
        ("seen", String::new()),
        ("page_no", String::new()),
    ])
}

fn doc_of(subject: &str) -> StoreDoc {
    match subject {
        "Global" => StoreDoc::Global,
        "Layout" => StoreDoc::Layout,
        other => StoreDoc::Share(
            other
                .strip_prefix("share:")
                .unwrap_or_else(|| panic!("{other:?} names no store document"))
                .to_string(),
        ),
    }
}

fn file_key(subject: &str) -> FileKey {
    FileKey::parse(subject).unwrap_or_else(|e| panic!("file sync net subject: {e}"))
}

fn page_id(subject: &str) -> PageId {
    PageId::parse(subject).unwrap_or_else(|e| panic!("file sync net page {subject:?}: {e}"))
}

fn with<const N: usize>(mut c: Content, fields: [(&str, String); N]) -> Content {
    c.extend(
        fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), Value::String(v))),
    );
    c
}

fn decided(row: &SlotRow) -> String {
    format!(
        "{}|{}",
        places::stamp_text(&row.decided.0),
        places::hex(&row.decided.1)
    )
}

/// A slot whose text is not read yet: its stamp differs from the decided one,
/// or its removal ended with a change.
fn stamp_only(stamp: &Stamp) -> String {
    format!("{}|?", places::stamp_text(stamp))
}

/// More would be a net that never comes to rest.
const STEPS_IN_A_ROW: usize = 100;

/// The lines that wait for a time, each with what was left of it.
fn lines_wait(record: &FileRecord) -> BTreeMap<&LineId, Duration> {
    let lines = record.lines.iter();
    let left = lines.filter_map(|(line, mark)| match mark {
        LineMark::Waits { left, .. } => Some((line, left.filter(|left| !left.is_zero())?)),
        _ => None,
    });
    left.collect()
}

/// The file that has the page of this refused copy.
fn second_home(record: &FileRecord) -> Option<&FileKey> {
    match &record.refusal.as_ref()?.cause {
        Cause::SecondFile { home } if record.only_refused() => Some(home),
        _ => None,
    }
}

fn is_removal(record: &FileRecord) -> bool {
    let open = record.open_write.as_ref();
    open.is_some_and(|w| matches!(w.change, crate::file_port::FileChange::Remove { .. }))
}

/// See [`crate::job::Given::read_before`]. It ends when a job decides on it
/// (`read_before` of its end), when a later text of its page is known
/// (`older_texts_end`), or when a record has it as the last sync. So a job that
/// gets it may leave it undecided only while it waits for another file.
#[derive(Clone)]
struct TextRead {
    shown: Shown,
    /// It ends in the middle of a letter.
    cut: bool,
    /// Holon could not read it as a page: `page` is the one of the record of
    /// the path at the read.
    broken: bool,
    page: Option<PageId>,
    /// It is the page of the record of the path.
    own: bool,
    /// The record of the path at the read, when `own`: what the person changed.
    record: Option<Arc<FileRecord>>,
    /// Holon wrote the page after the read, or an older text came to the path:
    /// the path does not show the text any more, and `record` has no last sync.
    over: bool,
    /// Its refusal is told: each read or listing that ends now began after
    /// that.
    told: bool,
    /// The user answered a question about the file after the read.
    answered: bool,
}

impl TextRead {
    fn seen(&self) -> String {
        match self.cut {
            true => places::seen(&DiskSeen::CutInLetter(self.shown.clone())),
            false => text_seen(&self.shown.text),
        }
    }
}

/// `now` ([`text_seen`]) was saved at the path of the broken text after it.
fn is_repaired(read: &TextRead, now: &str, stamp: Stamp) -> bool {
    let newer = planted_faults::fault!(
        "holon-file-sync::a-broken-text-that-was-read-ends-by-an-older-one",
        read.shown.stamp.modified_ns < stamp.modified_ns,
        true
    );
    planted_faults::fault!(
        "holon-file-sync::a-broken-text-waits-after-its-file-was-repaired",
        read.broken && newer && !places::same_text(now, &read.seen()),
        false
    )
}

/// `record` is of a write of Holon that ended after the read.
fn is_written_over(read: &TextRead, record: &FileRecord) -> bool {
    record.written_by_holon().is_some_and(|stamp| {
        read.page.as_ref() == Some(&record.page)
            && read.shown.stamp.modified_ns < stamp.modified_ns
            && read
                .record
                .as_ref()
                .is_some_and(|old| old.base != record.base)
    })
}

/// The row of a slot that an open write names, made from the write alone.
fn row_of_open_write(record: &FileRecord, now: Now, format: &dyn Format) -> Option<SlotRow> {
    crate::decide::slot_row(record, now.wall, Duration::ZERO, format)
}

/// The records that a start ends, so that each page has one file: the one with
/// an open write stays, then the one with the newest text.
fn second_records(files: &[FileRecord]) -> BTreeSet<FileKey> {
    let rank = |record: &FileRecord| {
        let stamp = match &record.base {
            Base::Known { stamp, .. } => stamp.map(|stamp| stamp.modified_ns),
            Base::None | Base::NotKnown(_) => None,
        };
        (record.open_write.is_some(), stamp)
    };
    let mut kept: BTreeMap<&PageId, &FileRecord> = BTreeMap::new();
    let mut second = BTreeSet::new();
    for record in files.iter().filter(|r| !r.only_refused()) {
        let Some(other) = kept.insert(&record.page, record) else {
            continue;
        };
        let goes = if rank(other) > rank(record) {
            kept.insert(&record.page, other);
            record
        } else {
            other
        };
        second.insert(goes.file.clone());
    }
    planted_faults::fault!(
        "holon-file-sync::a-start-leaves-two-records-of-one-page",
        second,
        BTreeSet::new()
    )
}

impl FileSync {
    /// The state after a start, before any event.
    /// `format`: the one that each job of this run reads and writes with.
    pub fn start(loaded: Loaded, format: &'static dyn Format, now: Now) -> (Self, Vec<Effect>) {
        let mut sync = Self {
            exec: Executor::new(file_sync_net()).expect("the file sync net loads"),
            now,
            watching: true,
            records: BTreeMap::new(),
            joined: loaded.joined,
            waits_since: BTreeMap::new(),
            homes: Homes::default(),
            last_homes: BTreeMap::new(),
            below_a_moved_file: BTreeSet::new(),
            slots_of_pages: SlotsOfPages::default(),
            slots: BTreeMap::new(),
            slots_of: BTreeMap::new(),
            held_slots: BTreeMap::new(),
            started: ms(now.awake),
            times: BTreeSet::new(),
            no_file: Arc::new(
                (loaded.no_file.into_iter())
                    .map(|n| (n.page.clone(), n))
                    .collect(),
            ),
            hidden: Arc::new(
                loaded
                    .hidden
                    .into_iter()
                    .map(|h| (h.line.clone(), h))
                    .collect(),
            ),
            known_files: (loaded.files.iter())
                .filter(|r| {
                    let together = &loaded.gone_together;
                    !together.none_left || together.pages.contains_key(&r.page)
                })
                .map(|r| r.file.clone())
                .collect(),
            gone_together: loaded.gone_together,
            listing: BTreeSet::new(),
            lost_in_copies: (loaded.kept.into_iter())
                .map(|mut row| {
                    row.may_be_in = planted_faults::fault!(
                        "holon-file-sync::a-start-forgets-where-the-page-of-a-copy-may-be",
                        row.may_be_in,
                        None
                    );
                    (row.at.clone(), row)
                })
                .collect(),
            format,
            notes: loaded.notes.clone().into(),
            notes_of: EffectId(0),
            notes_next: loaded.notes,
            asked_paths: BTreeMap::new(),
            marked: BTreeMap::new(),
            disk_refused: BTreeMap::new(),
            line_out_of_reach: BTreeSet::new(),
            homeless_tried: None,
            homeless_since: Default::default(),
            unreadable_since: BTreeMap::new(),
            homeless: BTreeMap::new(),
            slow: BTreeMap::new(),
            cut_waits: BTreeMap::new(),
            tail_waits: BTreeMap::new(),
            texts_read: waiting::TextsRead::default(),
            slot_turns: BTreeMap::new(),
            no_record_names: BTreeSet::new(),
            gone_beside: BTreeMap::new(),
            answers: BTreeMap::new(),
            pending: BTreeMap::new(),
            saving: BTreeMap::new(),
            saved_again_later: BTreeSet::new(),
            running: BTreeMap::new(),
            next_id: 0,
            first_looks: None,
            not_compared: BTreeSet::new(),
            can_be_home: BTreeSet::new(),
            named: BTreeMap::new(),
            names: BTreeMap::new(),
            shown: BTreeMap::new(),
            unread: BTreeSet::new(),
            holds_change: false,
            not_known: BTreeMap::new(),
            placeholders: BTreeSet::new(),
            sync_conflicts: BTreeSet::new(),
            last_names: BTreeMap::new(),
            last_stamps: BTreeMap::new(),
            listed_stamps: BTreeMap::new(),
            came_back: BTreeMap::new(),
            free_before_placeholder: BTreeMap::new(),
            read_after_placeholder: BTreeSet::new(),
            absent: BTreeSet::new(),
            taken_off: BTreeSet::new(),
            came_after_it: BTreeMap::new(),
            stood_beside: BTreeSet::new(),
            copies_untold: BTreeMap::new(),
            heard_of: BTreeMap::new(),
            page_read: BTreeMap::new(),
            inode_read: BTreeMap::new(),
            named_in: BTreeMap::new(),
            holders: Arc::default(),
            unwanted: Arc::default(),
            stood: Arc::default(),
            new_in_emptied: BTreeSet::new(),
            slot_texts: BTreeMap::new(),
            tried: BTreeMap::new(),
            begun: BTreeMap::new(),
            scan_started: 0,
            scan_asked: Some(EffectId(0)),
            told: Told {
                lost_slots: (loaded.lost_slots.into_iter())
                    .map(|slot| {
                        let ids = match &slot.now {
                            DiskSeen::Text(shown) => format.ids_in(&shown.text),
                            _ => BTreeSet::new(),
                        };
                        (slot, ids)
                    })
                    .collect(),
                notes_lost: loaded.notes_lost,
                damaged: loaded.damaged,
                refused_before: (loaded.files.iter())
                    .filter(|record| record.refusal.is_some())
                    .map(|record| record.file.clone())
                    .collect(),
                ..Told::default()
            },
        };
        let mut requests = Vec::new();
        sync.put(
            &mut requests,
            PHASE,
            VAULT,
            content([("phase", "start".into())]),
        );
        sync.put_store_doc(&mut requests, &StoreDoc::Global);
        sync.put_home_waits(&mut requests, false);
        let mut without = Vec::new();
        for row in sync.no_file.values() {
            without.push(no_file_row(&row.page, Some(row), true));
            let page = row.page.as_str().to_string();
            without.push((HOME, page, content([("file", String::new())])));
        }
        without.push(sync.none_left_row());
        // What the last run saw of the disk proves nothing now.
        let copies = loaded.files.iter().any(|r| second_home(r).is_some());
        if copies || !sync.no_file.is_empty() {
            without.extend(planted_faults::fault!(
                "holon-file-sync::a-page-goes-after-a-start-without-a-new-listing",
                sync.left_rows(),
                {
                    let proof = [("at", PROOF_MS.to_string()), ("clean", flag(true))];
                    vec![
                        (LAST_LEFT, VAULT.into(), content([("at", "0".into())])),
                        (PROOF, VAULT.into(), content(proof)),
                    ]
                }
            ));
        }
        sync.put_rows(&mut requests, without);
        sync.not_compared = (loaded.files.iter().map(|r| r.page.clone()))
            .chain(planted_faults::fault!(
                "holon-file-sync::a-page-whose-file-went-shortly-before-a-stop-goes-without-a-copy",
                sync.no_file.keys().cloned().collect(),
                Vec::new()
            ))
            .collect();
        let mut missing_rows: Vec<SlotRow> = Vec::new();
        let mut free = Vec::new();
        let second = second_records(&loaded.files);
        for mut record in loaded.files {
            planted_faults::fault!(
                "holon-file-sync::a-start-forgets-the-base-of-a-record",
                (),
                record.base = Base::None
            );
            let row = row_of_open_write(&record, now, format)
                .filter(|row| !loaded.slots.iter().any(|s| s.name == row.name));
            // A removal is saved together with the row of its slot, and the end
            // that a free path gives it is saved without one.
            let was_free = planted_faults::fault!(
                "holon-file-sync::a-start-forgets-that-the-path-of-a-deleted-page-was-free",
                row.as_ref().is_some_and(|row| {
                    is_removal(&record)
                        && !(sync.told.lost_slots.iter()).any(|(slot, _)| slot.name == row.name)
                }),
                false
            );
            if was_free {
                free.push((record.file.clone(), record.page.clone()));
            } else if let Some(row) = row {
                sync.told
                    .lost_slots
                    .retain(|(slot, _)| slot.name != row.name);
                missing_rows.push(row);
            }
            let file = record.file.as_str().to_string();
            // Its file is a new one for this start, so its text is compared
            // with the file that keeps the page.
            if second.contains(&record.file) {
                let (key, page) = (record.file, record.page);
                let ends = vec![RecordChange::End { file: key, page }];
                let rows = sync.pending_rows(&file, ends.into());
                sync.put_rows(&mut requests, rows);
                sync.put(&mut requests, FILE_HINT, &file, Content::new());
                continue;
            }
            // With the mark the job that refused the text can have ended
            // without its record, so the text is decided one more time.
            let refused_page = if record.being_taken_in.is_some() {
                "0"
            } else {
                "1"
            };
            if let Some(mark) = record.being_taken_in {
                sync.marked.insert(record.file.clone(), mark);
            }
            let rows = sync.record_rows(&record, "0", refused_page);
            sync.put_rows(&mut requests, rows);
            if planted_faults::fault!(
                "holon-file-sync::a-record-counts-as-a-look-of-this-run",
                true,
                record.sure_stamp().is_none()
            ) {
                sync.put(&mut requests, FILE_HINT, &file, Content::new());
            }
            missing_rows.extend(sync.rows_come_back(&record));
            // Beside a home that nobody could read it was not known as a copy.
            if planted_faults::fault!(
                "holon-file-sync::a-start-forgets-that-a-refused-file-stood-beside-its-page",
                second_home(&record).is_some() && !record.home_unread,
                false
            ) {
                (sync.stood_beside).insert((record.file.clone(), record.page.clone()));
            }
            sync.record_in(Arc::new(record));
        }
        for row in loaded.slots {
            sync.slot_in(row.clone());
            let rows = sync.slot_rows(&row, None);
            sync.put_rows(&mut requests, rows);
        }
        for row in missing_rows {
            let rows = sync.lost_row_rows(row);
            sync.put_rows(&mut requests, rows);
        }
        sync.put(&mut requests, SCAN_OWED, VAULT, Content::new());
        let effects = sync.finish(requests);
        for (file, page) in free {
            let no = sync.page_no(&page);
            sync.came_back.insert(file, (page, no));
        }
        (sync, effects)
    }

    /// The lost slots whose text the record knows: their rows are made again.
    fn rows_come_back(&mut self, record: &FileRecord) -> Vec<SlotRow> {
        let (format, wall) = (self.format, self.now.wall);
        let mut rows = Vec::new();
        self.told.lost_slots.retain(|(slot, ids)| {
            let DiskSeen::Text(shown) = &slot.now else {
                return true;
            };
            let known = planted_faults::fault!(
                "holon-file-sync::a-slot-whose-row-is-lost-is-told-for-ever",
                planted_faults::fault!(
                    "holon-file-sync::a-text-that-no-record-has-gets-its-slot-row-back-in-silence",
                    crate::decide::base_has(record, &shown.text, ids, format),
                    true
                ),
                false
            );
            if known {
                let name = slot.name.clone();
                let row =
                    crate::decide::row_of_slot(name, record, shown, wall, Duration::ZERO, format);
                rows.push(row);
            }
            !known
        });
        rows
    }

    fn lost_row_rows(&mut self, row: SlotRow) -> Vec<Row> {
        self.slot_in(row.clone());
        let mut rows = self.slot_rows(&row, None);
        let key = row.file.as_str().to_string();
        rows.extend(self.pending_rows(&key, vec![RecordChange::Slot(row)].into()));
        rows
    }

    /// The record of the file is newer now, or both sides are at rest with it.
    fn compared(&mut self, file: &FileKey) -> Vec<Row> {
        let Some(record) = self.records.get(file).cloned() else {
            return Vec::new();
        };
        if self.not_compared.contains(&record.page)
            && self.home_of(record.page.as_str()).as_deref() == Some(file.as_str())
            && self.rests_with_its_file(&record.page)
            // Such a file can still go when the other one shows its lines.
            && planted_faults::fault!(
                "holon-file-sync::a-file-that-waits-for-another-page-ends-the-first-look",
                !(record.waits.iter()).any(|w| matches!(w.row, crate::record::Row::Page(_))),
                true
            )
        {
            self.not_compared.remove(&record.page);
        }
        let rows = self.rows_come_back(&record);
        rows.into_iter()
            .flat_map(|row| self.lost_row_rows(row))
            .collect()
    }

    /// Each file of the first listing since the start that Holon writes too had
    /// its first look, or this look hangs.
    pub fn first_looks_done(&self) -> bool {
        planted_faults::fault!(
            "holon-file-sync::the-first-looks-are-done-before-the-first-listing",
            self.first_looks.as_ref().is_some_and(BTreeSet::is_empty),
            self.first_looks.as_ref().is_none_or(BTreeSet::is_empty)
        )
    }

    /// The path of each text that a read found and that waits for its take-in:
    /// none at rest.
    pub fn texts_waiting(&self) -> impl Iterator<Item = &FileKey> {
        let owed = |(file, _): &(&FileKey, _)| !self.waits_beside_a_section(file.as_str());
        (self.texts_read.iter().filter(owed)).flat_map(move |(file, texts)| {
            let seen = self.text_of(ON_DISK, file.as_str(), "seen");
            let waits = move |read: &&TextRead| {
                let text = read.seen();
                !self.is_refused(file, &text) || seen.as_ref() != Some(&text)
            };
            texts.iter().filter(waits).map(move |_| file)
        })
    }

    /// The only way in. The clocks never go back.
    pub fn step(&mut self, event: Event, now: Now) -> Vec<Effect> {
        assert!(now.awake >= self.now.awake, "the awake clock went back");
        self.now = now;
        let mut requests = Vec::new();
        let news = matches!(event, Event::FileTouched(_) | Event::StoreChanged { .. });
        if planted_faults::fault!(
            "holon-file-sync::each-change-puts-the-proof-of-a-deletion-off",
            false,
            news && self.token(PROOF_OWED, VAULT).is_some()
        ) {
            let at = content([("at", ms(now.awake).to_string())]);
            self.put(&mut requests, LAST_LEFT, VAULT, at);
        }
        match event {
            Event::FileTouched(file) => {
                self.told.went.remove(&file);
                self.hears_of(&file);
                if !self.records.contains_key(&file) && self.token(LISTED, file.as_str()).is_none()
                {
                    self.scan_asked = Some(EffectId(self.next_id));
                    let at = ms(self.now.awake).max(self.scan_started + SCAN_AGAIN_MS);
                    let rows = self.scan_by(at).into_iter().collect();
                    self.put_rows(&mut requests, rows);
                }
                // A look that a listing or a job asked for stays theirs.
                let asked = planted_faults::fault!(
                    "holon-file-sync::a-touch-takes-the-look-of-a-listing",
                    (self.token(FILE_HINT, file.as_str()))
                        .is_some_and(|hint| hint.get("touch") != Some(&Value::String("1".into()))),
                    false
                );
                if !self.format.writes(&file) {
                    let news = content([("news", flag(true))]);
                    self.put(&mut requests, ONLY_READ, file.as_str(), news);
                }
                let hint = content([("touch", if asked { "" } else { "1" }.to_string())]);
                self.put(&mut requests, FILE_HINT, file.as_str(), hint)
            }
            Event::WatchLost => {
                self.scan_asked = Some(EffectId(self.next_id));
                self.put(&mut requests, SCAN_OWED, VAULT, Content::new())
            }
            Event::Watching(watching) => {
                self.watching = watching;
                let sooner = planted_faults::fault!(
                    "holon-file-sync::a-watcher-that-goes-leaves-the-next-listing-at-its-time",
                    !watching,
                    false
                );
                if sooner {
                    let rows = self.scan_by(ms(self.now.awake) + ends::SCAN_UNWATCHED_MS);
                    self.put_rows(&mut requests, rows.into_iter().collect());
                }
            }
            Event::StoreChanged {
                doc,
                no,
                pages,
                from_device,
            } => {
                self.put_store_doc(&mut requests, &doc);
                let subject = doc_subject(&doc);
                let told = self.num_of(STORE_NOW, &subject, "no").unwrap_or(0);
                let no = told.max(i64::try_from(no.0).expect("a change number fits in i64"));
                self.put(
                    &mut requests,
                    STORE_NOW,
                    &subject,
                    content([("no", no.to_string())]),
                );
                for run in self.running.values_mut() {
                    run.store_changed = true;
                }
                let waiting = planted_faults::fault!(
                    "holon-file-sync::a-line-out-of-reach-is-not-looked-at-after-a-change-of-the-store",
                    self.line_out_of_reach.clone(),
                    BTreeSet::new()
                );
                for page in waiting.iter().filter(|page| !pages.contains(page)) {
                    self.bump_page(&mut requests, page.as_str(), false);
                }
                // A line that the write of another page waits for can leave the
                // store, and no file of these pages tells it.
                let waiting: Vec<_> = (self.records.values())
                    .filter(|r| {
                        planted_faults::fault!(
                            "holon-file-sync::a-line-that-a-write-waits-for-leaves-the-store-unheard",
                            !pages.contains(&r.page)
                                && (r.waits.iter())
                                    .any(|w| matches!(&w.row, Holder::Page(p) if pages.contains(p))),
                            false
                        )
                    })
                    .map(|r| {
                        let news = self.came_since(&r.file, &r.page);
                        (r.file.clone(), r.page.clone(), news)
                    })
                    .collect();
                let late: Vec<_> = (self.came_after_it.keys())
                    .filter(|file| self.came_after_it(file))
                    .filter_map(|file| Some((file, self.came_back.get(file)?)))
                    .filter(|(file, (page, _))| pages.contains(page) && self.came_since(file, page))
                    .map(|(file, (page, _))| (file.clone(), page.clone()))
                    .collect();
                let as_lines = planted_faults::fault!(
                    "holon-file-sync::the-deletion-of-a-line-is-not-told-to-its-placeholder",
                    self.lines_with_a_placeholder(&pages),
                    Vec::new()
                );
                for page in &as_lines {
                    self.bump_page(&mut requests, page.as_str(), false);
                }
                for changed in self.free_before_placeholder.values_mut() {
                    changed.extend(as_lines.iter().cloned());
                    let new = pages.iter().filter(|page| !self.absent.contains(page));
                    changed.extend(new.cloned());
                }
                for page in pages {
                    self.bump_page(&mut requests, page.as_str(), !from_device);
                }
                for (file, page) in late {
                    planted_faults::fault!(
                        "holon-file-sync::the-late-event-of-a-deletion-makes-a-file-that-came-back-an-old-one",
                        {
                            let no = self.page_no(&page);
                            self.came_back.insert(file, (page, no));
                        },
                        ()
                    );
                }
                for (file, page, news) in waiting {
                    self.bump_page(&mut requests, page.as_str(), false);
                    if planted_faults::fault!(
                        "holon-file-sync::a-line-of-another-page-makes-a-file-that-came-back-an-old-one",
                        news,
                        false
                    ) {
                        let no = self.page_no(&page);
                        self.came_back.insert(file, (page, no));
                    }
                }
            }
            Event::FeedRestarted { pages } => {
                Arc::make_mut(&mut self.stood).extend(pages.iter().cloned());
                self.came_into_emptied();
                // The page of an open removal was deleted before its path was
                // free, so a list without it tells no newer deletion.
                let deleted: Vec<_> = (self.records.values())
                    .filter(|r| is_removal(r) && !pages.contains(&r.page))
                    .filter(|r| self.came_since(&r.file, &r.page))
                    .map(|r| (r.file.clone(), r.page.clone()))
                    .collect();
                // A known page that is not in the list can be gone; its job
                // sees that.
                let known = self.exec.tokens().subjects(PAGE_NOW);
                let pages: BTreeSet<String> = known
                    .iter()
                    .map(|page| page.as_str())
                    .filter(|page| self.text_of(PAGE_NOW, page, "no").as_deref() != Some(NO_PAGE))
                    .chain(pages.iter().map(|page| page.as_str()))
                    .filter(|page| {
                        planted_faults::fault!(
                            "holon-file-sync::f83-a-start-gives-no-pagenow-to-a-page-without-lines",
                            true,
                            self.records.values().any(|r| r.page.as_str() == *page)
                        )
                    })
                    .map(str::to_string)
                    .collect();
                for page in &pages {
                    self.bump_page(&mut requests, page, false);
                }
                for (file, page) in deleted {
                    let no = self.page_no(&page);
                    self.came_back.insert(file, (page, no));
                }
                // So can a change of the store that no event told.
                if planted_faults::fault!(
                    "holon-file-sync::a-restart-of-the-feed-asks-for-no-save-of-the-store",
                    true,
                    false
                ) {
                    self.ask_for_saves(&mut requests);
                }
            }
            Event::Answer(Asked::Page(page), _) if !self.asks_about(&page) => {}
            Event::Answer(asked, answer) => {
                if let Asked::File(file) = &asked {
                    let texts = self.texts_read.get_mut(file).into_iter().flatten();
                    texts.for_each(|read| read.answered = true);
                }
                let answers = self.answers.entry(asked.clone()).or_default();
                if !answers.contains(&answer) {
                    answers.push_back(answer);
                    let subject = match &asked {
                        Asked::File(file) => file.as_str(),
                        Asked::Page(page) => page.as_str(),
                    };
                    self.put(
                        &mut requests,
                        ANSWER,
                        subject,
                        content([
                            ("pending", flag(true)),
                            ("at", "0".into()),
                            ("seen", String::new()),
                            ("page_no", String::new()),
                        ]),
                    );
                }
            }
            Event::Close(About::File(folder), What::FolderEmptied { pages }) => {
                if planted_faults::fault!(
                    "holon-file-sync::a-folder-notice-cannot-be-closed",
                    true,
                    false
                ) {
                    self.close_emptied_folder(&folder, pages);
                }
            }
            Event::Close(About::Page(page), What::SharedStays { pages }) => {
                let read = self
                    .stay_shared()
                    .find(|stay| stay.1 == &page && stay.2 == pages);
                if let Some(top) = read.map(|(top, ..)| top.clone()) {
                    self.told.stay_shared.remove(&top);
                }
            }
            Event::Close(About::File(_), What::KeptCopy { at, saved, .. }) => {
                let row = self.lost_in_copies.get(&at);
                if self.told.kept.contains_key(&at) && row.map(|row| row.saved) == saved {
                    let mut row = row.cloned().unwrap_or_else(|| KeptRow {
                        why: None,
                        at: at.clone(),
                        lost: Vec::new(),
                        may_be_in: None,
                        saved: WallTime(0),
                        dismissed: false,
                    });
                    row.dismissed = true;
                    self.lost_in_copies.insert(at, row.clone());
                    let saves = planted_faults::fault!(
                        "holon-file-sync::a-closed-notice-of-a-copy-comes-back-at-the-next-start",
                        vec![RecordChange::Kept(row)],
                        vec![]
                    );
                    let rows = self.pending_rows(NOTES, saves.into());
                    self.put_rows(&mut requests, rows);
                }
            }
            Event::Close(About::Line(line), what) => {
                let read = (&line, what);
                self.notes_next.retain(|note| {
                    planted_faults::fault!(
                        "holon-file-sync::a-close-ends-all-notes-of-the-line",
                        note_told(note).as_ref() != Some(&read),
                        note_told(note).is_none_or(|(of, _)| *of != line)
                    )
                });
                let notes = Pending {
                    notes: true,
                    ..Pending::default()
                };
                let rows = self.pending_rows(NOTES, notes);
                self.put_rows(&mut requests, rows);
            }
            // Its cause stands.
            Event::Close(..) => {}
            Event::Ended(id, Ended(end)) => {
                let run = self
                    .running
                    .remove(&id)
                    .unwrap_or_else(|| panic!("{id:?} ended twice or never ran"));
                if let Some(opened) = &*run.opened.lock().expect("no panic holds it") {
                    planted_faults::fault!(
                        "holon-file-sync::the-row-of-a-file-stays-when-the-job-that-wrote-it-ends",
                        self.texts_read.mark(&opened.file),
                        ()
                    );
                }
                let no_news = planted_faults::fault!(
                    "holon-file-sync::a-listing-that-failed-overtakes-the-older-one",
                    matches!(
                        end,
                        crate::job::End::Scan(Err(crate::file_port::ListError::Unreadable(_)))
                    ),
                    false
                );
                for (_, older) in self.running.range_mut(..id).filter(|_| !no_news) {
                    older.overtaken |=
                        (&older.transition, &older.subject) == (&run.transition, &run.subject);
                    // The two kinds of a listing.
                    older.overtaken |= older.hung
                        && matches!(older.work, Work::Scan { .. })
                        && matches!(end, crate::job::End::Scan(Ok(_)));
                }
                if run.hung {
                    self.late_end(id, run, end, &mut requests);
                    return self.finish(requests);
                }
                let mut end = end;
                let (read, read_late) = self.read_by_listing(&run, &mut end);
                let mut rows = self.ended(id, &run, end);
                self.home_waits_rise(&mut requests);
                // The executor drops an output into a row that moved since the
                // effect read it. These rows are made from the state of now,
                // and no other job starts before the pool is back.
                if matches!(pool_of(&run.transition), Some(ONE_CHANGE | FOLLOWS))
                    || matches!(&*run.transition, LOOK_SLOT | SAVE_STORE | SCAN)
                {
                    self.put_rows(&mut requests, std::mem::take(&mut rows));
                }
                self.complete(&mut requests, &run, rows);
                self.put_rows(&mut requests, slot_free(&run).into_iter().collect());
                for (file, disk) in read_late {
                    let rows = self.listing_read_late(&run, &file, &disk);
                    self.put_rows(&mut requests, rows);
                }
                let any_read = !read.is_empty();
                for (file, disk) in read {
                    let rows = self.listing_read(id, &file, &disk);
                    self.put_rows(&mut requests, rows);
                    let rows = self.compared(&file);
                    self.put_rows(&mut requests, rows);
                }
                if any_read {
                    let rows = self.proof_row();
                    self.put_rows(&mut requests, rows);
                }
                self.next_limit(&run);
                let mut gone = std::mem::take(&mut self.told.gone_at_start);
                gone.retain(|_, page| {
                    planted_faults::fault!(
                        "holon-file-sync::a-page-that-is-back-is-told-as-gone",
                        !self.rests_with_its_file(page),
                        true
                    )
                });
                self.told.gone_at_start = gone;
                let mut went = std::mem::take(&mut self.told.went_pages);
                went.retain(|page, _| !self.rests_with_its_file(page));
                self.told.went_pages = went;
                if !self.first_look_runs() {
                    self.told.kept_without_reason.clear();
                }
                if run.key != NOTES {
                    let rows = self.compared(&file_key(&run.key));
                    self.put_rows(&mut requests, rows);
                }
            }
            Event::Due => {}
            Event::Stop => {
                self.put(
                    &mut requests,
                    PHASE,
                    VAULT,
                    content([("phase", "stopping".into())]),
                );
                // The event of the last change can be lost.
                if planted_faults::fault!(
                    "holon-file-sync::a-stop-saves-only-what-was-told",
                    true,
                    false
                ) {
                    self.ask_for_saves(&mut requests);
                }
            }
        }
        self.finish(requests)
    }

    /// A refused file has a record too, and nothing of it is in the store.
    fn was_read(&self, file: &FileKey) -> bool {
        (self.records.get(file)).is_some_and(|record| {
            planted_faults::fault!(
                "holon-file-sync::a-refused-file-counts-as-read-since-the-join",
                !record.only_refused(),
                true
            )
        })
    }

    /// Only when the record of each file is saved: a crash before that must
    /// find the join again.
    fn join_is_read(&self) -> bool {
        self.joined
            && self.first_looks_done()
            && planted_faults::fault!(
                "holon-file-sync::a-join-ends-before-the-records-are-saved",
                self.pending.is_empty() && self.saving.is_empty(),
                true
            )
            && self.listing.iter().all(|file| self.was_read(file))
    }

    fn finish(&mut self, mut requests: Vec<EffectRequest>) -> Vec<Effect> {
        if self.join_is_read() {
            self.joined = false;
            let rows = self.pending_rows(NOTES, vec![RecordChange::JoinRead].into());
            self.put_rows(&mut requests, rows);
        }
        for page in std::mem::take(&mut self.below_a_moved_file) {
            self.bump_page(&mut requests, page.as_str(), false);
        }
        let rows = self.texts_read_rows();
        self.put_rows(&mut requests, rows);
        self.pages_are_held(&mut requests);
        self.losses_are_proven(&mut requests);
        self.hang_due(&mut requests);
        self.late_answers_go(&mut requests);
        if self.can_be_home.is_empty() {
            self.put_home_waits(&mut requests, false);
        }
        let first = self.exec.step(self.now.awake).map(|s| s.requests);
        self.go_on(&mut requests, first, || "a step".into());
        let now = ms(self.now.awake);
        while self.times.first().is_some_and(|(at, _)| *at <= now) {
            let (at, subject) = self.times.pop_first().expect("looked at above");
            if self.clock(&subject) < at {
                let c = content([
                    ("awake", now.to_string()),
                    ("wall", self.now.wall.0.to_string()),
                ]);
                self.put(&mut requests, CLOCK, &subject, c);
            }
        }
        // Each condition is a fault of the net, and the executor tells it only
        // here.
        let conditions = self.exec.conditions();
        assert!(
            conditions.is_empty(),
            "the file sync net refused something: {conditions:?}"
        );
        let effects = self.effects(requests);
        // Only now each job of this step counts as running.
        self.refused_texts_told();
        effects
    }

    /// The last time that the guards of the subject saw.
    fn clock(&self, subject: &str) -> i64 {
        self.num_of(CLOCK, subject, "awake").unwrap_or(0)
    }

    fn row_written(&mut self, place: &str, subject: &str, c: &Content) {
        if place == HOME {
            let file = field(c, "file");
            if !file.is_empty() {
                self.page_has_file(subject);
            }
        }
        // A copy that is refused only now can wait for the time of its page.
        self.holds_change |= place == RECORD && is_second_file(c);
        self.wait_for_times(place, subject, c);
        match place {
            ON_DISK => self.path_changed(&file_key(subject)),
            RECORD => self.record_changed(&file_key(subject)),
            _ => {}
        }
    }

    fn path_changed(&mut self, file: &FileKey) {
        planted_faults::fault!(
            "holon-file-sync::the-row-of-a-file-stays-when-its-path-shows-something-else",
            self.texts_read.mark(file),
            ()
        );
    }

    fn record_changed(&mut self, file: &FileKey) {
        planted_faults::fault!(
            "holon-file-sync::the-row-of-a-file-stays-when-its-record-changes",
            self.texts_read.mark(file),
            ()
        );
    }

    /// The file that the copy was refused beside went, and the listing or the
    /// take-in that gives the copy the page did not end yet. Counts only for 5
    /// s after the last file went, so that a listing that never ends is told.
    fn can_be_the_only_file(&self, copy: &FileRecord, home: &FileKey) -> bool {
        let home = home.as_str();
        let page = page_of_copy(
            |place, s, name| self.text_of(place, s, name),
            copy.file.as_str(),
        );
        // Of a look and a job nobody knows which one is newer.
        let a_look_found_it_gone = planted_faults::fault!(
            "holon-file-sync::a-copy-is-told-beside-a-file-that-went-while-a-job-read-it",
            (self.told.two_texts.get(&file_key(home))).is_some_and(|looked| looked == "gone"),
            false
        );
        let left = a_look_found_it_gone
            || !lost_its_id(|place, s, name| self.text_of(place, s, name), home)
                && !(self.shown.get(&page_id(&page)))
                    .is_some_and(|files| files.contains(&file_key(home)));
        let recent = (self.num_of(LAST_LEFT, VAULT, "at"))
            .is_some_and(|at| ms(self.now.awake) < at + ends::RETRY_MS);
        let others = (self.shown.get(&page_id(&page))).is_some_and(|files| {
            (files.iter()).any(|file| {
                *file != copy.file
                    && planted_faults::fault!(
                        "holon-file-sync::a-kept-copy-counts-as-one-more-file-of-its-page",
                        !self.told.kept.contains_key(file),
                        true
                    )
            })
        });
        // The take-in can make a copy of the page before it ends.
        let runs = (self.running.values())
            .any(|run| run.work == Work::Job(Job::TakeIn(copy.file.clone())));
        // This take-in gives the copy the page, however long ago the file went.
        let gets_the_page = planted_faults::fault!(
            "holon-file-sync::a-copy-that-was-unread-is-told-beside-a-file-that-went",
            !others && (runs || self.unsaved_record(&copy.file).is_some()),
            false
        );
        left && (gets_the_page || recent && (runs || !(others && self.gone_is_proven())))
    }

    fn gone_is_proven(&self) -> bool {
        nothing_comes(|place, s, name| self.text_of(place, s, name))
    }

    fn where_is(&self, page: &PageId) -> WhereIs {
        where_is(page, |place, s, name| self.text_of(place, s, name))
    }

    /// See [`Listing::switch_runs`].
    fn switch_holds(&self) -> bool {
        self.told.switch_runs.is_some()
            && switch_holds(|place, s, name| self.text_of(place, s, name))
    }

    fn was_replaced(&self, page: &PageId) -> bool {
        (self.no_file.get(page)).is_some_and(|row| matches!(row.why, WhyNoFile::Replaced { .. }))
    }

    /// Now the time of the pages begins that only places keep which nobody can
    /// read. No other such place and no new stamp begins it again.
    fn pages_are_held(&mut self, requests: &mut Vec<EffectRequest>) {
        let some = (self.text_of(UNKNOWN, VAULT, "files")).is_some_and(|files| {
            files
                .lines()
                .any(|line| MayBe::of_line(line).nobody_can_read())
        });
        if !std::mem::take(&mut self.holds_change) || !some {
            return;
        }
        let begun = |page: &PageId| {
            planted_faults::fault!(
                "holon-file-sync::the-time-of-an-unreadable-file-begins-again-at-each-look",
                self.text_of(HELD, page.as_str(), "at")
                    .is_some_and(|at| !at.is_empty()),
                false
            )
        };
        let pages: BTreeSet<PageId> = (self.records.values().map(|r| &r.page))
            .chain(self.no_file.keys())
            .filter(|page| {
                let copy = |f: &FileKey| self.records.get(f).is_some_and(|r| r.only_refused());
                self.shown.get(*page).is_none_or(|files| files.iter().all(copy)) && !begun(page)
            })
            .filter(|page| {
                let see = |place: &str, s: &str, name: &str| self.text_of(place, s, name);
                planted_faults::fault!(
                    "holon-file-sync::a-refused-copy-waits-for-ever-beside-a-place-that-nobody-can-read",
                    only_held(page, beside_copies("", see)),
                    only_held(page, see)
                )
            })
            .cloned()
            .collect();
        for page in pages {
            let at = content([("at", ms(self.now.awake).to_string())]);
            self.put(requests, HELD, page.as_str(), at);
        }
    }

    /// See [`Told::losses`].
    fn losses_are_proven(&mut self, requests: &mut Vec<EffectRequest>) {
        if self.no_file.is_empty() {
            self.told.losses.clear();
            return;
        }
        let proven = self.gone_is_proven();
        // The job ends the row of a page that the store lost.
        let decided = |page: &PageId| {
            planted_faults::fault!(
                "holon-file-sync::a-replaced-page-is-told-before-the-store-was-asked-for-it",
                !self.was_replaced(page)
                    || self.token(WAITED_LOST, page.as_str()).is_some_and(|c| {
                        field(&c, "until").is_empty()
                            && num(&field(&c, "page_no")) == self.num_of_page(page.as_str())
                    }),
                true
            )
        };
        let losses = (self.no_file.values())
            .filter(|row| {
                self.told.losses.get(&row.page) == Some(&row.why) || proven && decided(&row.page)
            })
            .filter(|row| !self.a_look_found(&row.page))
            .map(|row| (row.page.clone(), row.why.clone()))
            .collect();
        self.told.losses = losses;
        let mut read = self.unread_pages();
        // A file that names the page can have the lines below one that moves.
        read.retain(|page| proven && self.shown.get(page).is_none_or(BTreeSet::is_empty));
        for page in read {
            let (place, subject, row) = no_file_row(&page, self.no_file.get(&page), false);
            self.put(requests, place, &subject, row);
        }
    }

    /// The replaced pages whose file can still be at a path that nobody read.
    fn unread_pages(&self) -> BTreeSet<PageId> {
        (self.no_file.keys())
            .filter(|page| self.is_unread_page(page))
            .cloned()
            .collect()
    }

    /// Also the pages whose new row is not saved yet: no listing proved those.
    fn unread_or_unsaved(&self) -> BTreeSet<PageId> {
        let is_new = |(page, row): &(&PageId, &NoFile)| {
            (self.no_file.get(*page)).is_none_or(|old| old.why != row.why)
        };
        let new = planted_faults::fault!(
            "holon-file-sync::a-replaced-page-counts-as-read-until-its-row-is-saved",
            self.unsaved_rows(),
            BTreeMap::new()
        );
        let new = new.into_iter().filter(is_new).map(|(page, _)| page.clone());
        self.unread_pages().into_iter().chain(new).collect()
    }

    fn is_unread_page(&self, page: &PageId) -> bool {
        self.text_of(NO_FILE, page.as_str(), "unproven").as_deref() == Some("1")
    }

    /// The user is asked about a page only while no file names it. A text that
    /// does not parse gives the page no file: it has its own notice.
    fn asks_about(&self, page: &PageId) -> bool {
        let row = self.no_file.get(page);
        let named = planted_faults::fault!(
            "holon-file-sync::a-page-is-asked-about-while-a-file-names-it",
            self.home_of(page.as_str()).is_some() || self.a_look_found(page),
            false
        );
        row.is_some_and(|row| row.state.is_some()) && !named && !self.unread_file_can_have(page)
    }

    /// The last look at a file found the page there, and its take-in comes. A
    /// kept copy and a text that does not parse give the page no file.
    fn a_look_found(&self, page: &PageId) -> bool {
        self.shown.get(page).is_some_and(|files| {
            (files.iter()).any(|file| {
                planted_faults::fault!(
                    "holon-file-sync::a-refused-text-ends-the-question-about-its-page",
                    !matches!(self.names.get(file), Some(Names::Damaged(_))),
                    true
                ) && !self.told.kept.contains_key(file)
            })
        })
    }

    /// NOFILEUNREAD1987.
    fn unread_file_can_have(&self, page: &PageId) -> bool {
        self.phase() == Phase::Start
            || is_held_back(page, |place, s, name| self.text_of(place, s, name))
    }

    /// The question of these answers ended before a job could carry them out.
    fn late_answers_go(&mut self, requests: &mut Vec<EffectRequest>) {
        let runs = |page: &PageId| {
            (self.running.values())
                .any(|r| *r.transition == *GIVE_ANSWER && r.subject == page.as_str())
        };
        let late: Vec<PageId> = self
            .answers
            .keys()
            .filter_map(|asked| match asked {
                Asked::Page(page) => Some(page),
                Asked::File(_) => None,
            })
            .filter(|page| !self.asks_about(page) && !runs(page))
            .cloned()
            .collect();
        for page in late {
            if planted_faults::fault!(
                "holon-file-sync::an-answer-about-a-page-waits-for-ever-after-its-question-ended",
                false,
                true
            ) {
                continue;
            }
            self.page_has_file(page.as_str());
            self.put(requests, ANSWER, page.as_str(), no_answer());
            self.answers.remove(&Asked::Page(page));
        }
    }

    /// What is told of a page without a file ends.
    fn page_has_file(&mut self, page: &str) {
        if planted_faults::fault!(
            "holon-file-sync::a-page-with-a-file-is-told-as-one-without",
            true,
            false
        ) {
            self.told.failed.remove(page);
            self.told.refused.remove(&page_id(page));
        }
        if planted_faults::fault!(
            "holon-file-sync::a-page-that-got-a-file-still-waits-for-a-listing",
            true,
            false
        ) {
            self.homeless.remove(page);
        }
        self.homeless_since.0.remove(page);
    }

    fn wait_for_times(&mut self, place: &str, subject: &str, c: &Content) {
        let seen = self.clock(subject);
        self.times.extend(
            times_of(place, c)
                .into_iter()
                .filter(|at| *at > seen)
                .map(|at| (at, subject.to_string())),
        );
    }

    /// The executor stops a step after a fixed number of firings. One change
    /// can concern more subjects than that, so the step goes on.
    fn go_on(
        &mut self,
        requests: &mut Vec<EffectRequest>,
        mut step: Result<Vec<EffectRequest>, ExecError>,
        what: impl Fn() -> String,
    ) {
        let steps = planted_faults::fault!(
            "holon-file-sync::a-step-of-more-than-1000-firings-ends-the-program",
            STEPS_IN_A_ROW,
            1
        );
        for _ in 0..steps {
            match step {
                Ok(more) => return requests.extend(more),
                Err(ExecError::NoQuiescence(_)) => {
                    step = self.exec.step(self.now.awake).map(|s| s.requests)
                }
                Err(e) => panic!("the net takes {}: {e}", what()),
            }
        }
        panic!("the file sync net fires without an end after {}", what());
    }

    /// Ends the attempt and gives back the pool that the line of the work took.
    fn complete(&mut self, requests: &mut Vec<EffectRequest>, run: &Running, rows: Vec<Row>) {
        let slots = rows.iter().filter(|(place, _, _)| *place == SLOT);
        let slots: Vec<_> = slots
            .map(|(_, slot, c)| (slot.clone(), c.clone()))
            .collect();
        let records = records_of(&rows);
        self.slots_not_known(requests, &slots, true);
        self.moved_lines(requests, &records, true);
        let outputs = self.outputs(rows);
        let ended = self
            .exec
            .complete(run.attempt, EffectResult::Done(outputs), self.now.awake)
            .map(|q| q.requests);
        self.go_on(requests, ended, || format!("the end of {run:?}"));
        self.slots_not_known(requests, &slots, false);
        self.moved_lines(requests, &records, false);
        let pool = match &*run.transition {
            LOOK | FOLLOW if self.is_only_read(&run.subject) => Some(ONLY_READ_TURN),
            other => pool_of(other),
        };
        if pool == Some(ONLY_READ_TURN) {
            let news = self.text_of(ONLY_READ, &run.subject, "news").as_deref() == Some("1");
            self.put(
                requests,
                ONLY_READ_LAST,
                VAULT,
                content([("news", flag(news))]),
            );
        }
        let comes_back = planted_faults::fault!(
            "holon-file-sync::a-recipe-that-hangs-keeps-the-turn-of-all-recipes",
            true,
            !(run.hung && pool == Some(ONLY_READ_TURN))
        );
        if let Some(pool) = pool.filter(|_| comes_back) {
            self.put(requests, pool, POOL_SUBJECT, Content::new());
        }
    }

    fn outputs(&mut self, rows: Vec<Row>) -> Vec<Output> {
        rows.into_iter()
            .map(|(place, subject, c)| {
                self.row_written(place, &subject, &c);
                Output::new(place, &Subject::new(&subject), c)
            })
            .collect()
    }

    fn is_only_read(&self, file: &str) -> bool {
        self.token(ONLY_READ, file).is_some()
    }

    fn put(&mut self, requests: &mut Vec<EffectRequest>, place: &str, subject: &str, c: Content) {
        // Its first work stands in the right line.
        if matches!(place, FILE_HINT | FOLLOW_OWED)
            && !self.is_only_read(subject)
            && planted_faults::fault!(
                "holon-file-sync::files-that-holon-only-reads-take-the-turns-of-the-others",
                !self.format.writes(&file_key(subject)),
                false
            )
        {
            let news = content([("news", flag(false))]);
            self.put(requests, ONLY_READ, subject, news);
        }
        self.row_written(place, subject, &c);
        let slot = (place == SLOT).then(|| (subject.to_string(), c.clone()));
        let record = (place == RECORD).then(|| (subject.to_string(), has_moved(&c)));
        self.slots_not_known(requests, slot.as_slice(), true);
        self.moved_lines(requests, record.as_slice(), true);
        let written = self
            .exec
            .write(place, subject, c, self.now.awake)
            .map(|q| q.requests);
        self.go_on(requests, written, || format!("{place}({subject})"));
        self.slots_not_known(requests, slot.as_slice(), false);
        self.moved_lines(requests, record.as_slice(), false);
    }

    /// Before and after a write of the rows of these records, so that no page
    /// goes between such a row and [`MOVED_LINES`].
    fn moved_lines(
        &mut self,
        requests: &mut Vec<EffectRequest>,
        records: &[(String, bool)],
        before: bool,
    ) {
        for (file, moved) in records.iter().filter(|(_, moved)| *moved == before) {
            let row = self
                .text_of(MOVED_LINES, VAULT, "files")
                .unwrap_or_default();
            let mut files: BTreeSet<&str> = row.lines().collect();
            let changed = match moved {
                true => files.insert(file),
                false => files.remove(file.as_str()),
            };
            if changed {
                let files = Vec::from_iter(files).join("\n");
                self.put(requests, MOVED_LINES, VAULT, content([("files", files)]));
            }
        }
    }

    /// Before and after a write of these rows, so that no page goes between the
    /// row of a slot and [`NOT_KNOWN`].
    fn slots_not_known(
        &mut self,
        requests: &mut Vec<EffectRequest>,
        slots: &[(String, Content)],
        before: bool,
    ) {
        for (slot, c) in slots {
            let any = can_hold_any(c);
            if any == before {
                let holder = any.then(|| CanHold {
                    since: ms(self.now.awake),
                    page: field(c, "page"),
                    name: slot.clone(),
                });
                self.not_known(requests, slot, holder);
            }
        }
    }

    fn not_known(
        &mut self,
        requests: &mut Vec<EffectRequest>,
        name: &str,
        holder: Option<CanHold>,
    ) {
        if let Some((place, subject, c)) = self.not_known_row(name, holder) {
            self.put(requests, place, &subject, c);
        }
    }

    /// `None`: it can not hold the file of another page any more.
    fn not_known_row(&mut self, name: &str, holder: Option<CanHold>) -> Option<Row> {
        let before = self.not_known.len();
        match holder {
            Some(holder) => _ = self.not_known.entry(name.into()).or_insert(holder),
            None => _ = self.not_known.remove(name),
        }
        (self.not_known.len() != before).then(|| {
            let holders = Vec::from_iter(self.not_known.values().map(CanHold::line)).join("\n");
            (NOT_KNOWN, VAULT.into(), content([("holders", holders)]))
        })
    }

    /// See [`crate::job::Given::in_unread_slot`]. The net starts the job only
    /// when nobody reads such a slot soon.
    fn in_unread_slot(&self, page: &str) -> bool {
        let holders = self.text_of(NOT_KNOWN, VAULT, "holders");
        (holders.zip(self.num_of(PROOF, VAULT, "at")))
            .is_some_and(|(holders, proof)| !CanHold::of_page(&holders, page, proof).is_empty())
    }

    fn home_waits_rise(&mut self, requests: &mut Vec<EffectRequest>) {
        if !self.can_be_home.is_empty() {
            self.put_home_waits(requests, true);
        }
    }

    fn put_home_waits(&mut self, requests: &mut Vec<EffectRequest>, waits: bool) {
        if self.text_of(HOME_WAITS, VAULT, "pending") != Some(flag(waits)) {
            self.put(
                requests,
                HOME_WAITS,
                VAULT,
                content([("pending", flag(waits))]),
            );
        }
    }

    /// Call it when the listing, the last look or the record of a file changed.
    fn count_home(&mut self, file: &FileKey, listed: bool, seen: Option<&str>) -> Option<Row> {
        // It can be the home of one page only, see `OnlyReadPage`.
        let one_page = planted_faults::fault!(
            "holon-file-sync::a-new-page-waits-for-the-looks-at-files-that-holon-only-reads",
            !self.format.writes(file),
            false
        );
        if !listed
            || one_page
            || self.records.contains_key(file)
            || seen.is_some_and(|s| !s.starts_with("t:"))
        {
            return self.no_home(file);
        }
        if self
            .named
            .get(file)
            .is_some_and(|(_, text)| Some(text.as_str()) == seen)
        {
            return None;
        }
        let row = self.no_home(file);
        self.can_be_home.insert(file.clone());
        row
    }

    /// The page of the record that this path has, or still has on the disk.
    fn path_owner(&self, file: &FileKey) -> Option<PageId> {
        let ending = || {
            [&self.pending, &self.saving]
                .into_iter()
                .flat_map(|saves| saves.values())
                .flat_map(|save| &save.changes)
                .find_map(|c| match c {
                    RecordChange::End { file: ended, page } if ended == file => Some(page.clone()),
                    _ => None,
                })
        };
        (self.unsaved_record(file).or_else(|| self.records.get(file)))
            .map(|r| r.page.clone())
            .or_else(ending)
    }

    /// The save that ends the saved record of the file did not land yet.
    fn end_is_unsaved(&self, file: &FileKey) -> bool {
        [&self.pending, &self.saving]
            .into_iter()
            .flat_map(|saves| saves.values())
            .filter(|save| save.of.contains(file.as_str()))
            .flat_map(|save| &save.changes)
            .any(|c| matches!(c, RecordChange::End { file: ended, .. } if ended == file))
    }

    /// A save that did not end yet says that the page has no file (`true`), or
    /// ends the row that says so.
    fn unsaved_no_file(&self, page: &PageId) -> Option<bool> {
        // Entries share no page, so only a save and the changes after it have
        // an order.
        [&self.pending, &self.saving]
            .into_iter()
            .flat_map(|saves| saves.values())
            .filter(|save| save.of.contains(page.as_str()))
            .find_map(|save| {
                save.changes.iter().rev().find_map(|change| match change {
                    RecordChange::NoFile(row) if row.page == *page => Some(true),
                    RecordChange::EndNoFile(ended) if ended == page => Some(false),
                    _ => None,
                })
            })
    }

    /// The rows of the saves that did not end, the newest of each page. The
    /// record of such a page has left the memory already.
    fn unsaved_rows(&self) -> BTreeMap<&PageId, &NoFile> {
        let mut rows = BTreeMap::new();
        for change in (self.saving.values().chain(self.pending.values())).flat_map(|s| &s.changes) {
            match change {
                RecordChange::NoFile(row) => _ = rows.insert(&row.page, row),
                RecordChange::EndNoFile(page) => _ = rows.remove(page),
                _ => {}
            }
        }
        planted_faults::fault!(
            "holon-file-sync::a-page-has-neither-a-record-nor-a-row-until-its-row-is-saved",
            rows,
            BTreeMap::new()
        )
    }

    /// `of`: the record of the job. The page that its file had before is not in
    /// the answer when a save that did not end yet gives it another file.
    fn without_file(&self, of: Option<&FileRecord>) -> Arc<BTreeMap<PageId, NoFile>> {
        let mut all = self.no_file.clone();
        for (page, row) in self.unsaved_rows() {
            Arc::make_mut(&mut all).insert(page.clone(), row.clone());
        }
        let found = all.values().find(|row| {
            let replaced = matches!(&row.why, WhyNoFile::Replaced { by, at }
                if of.is_some_and(|of| of.page == *by && of.file == *at));
            replaced && self.unsaved_no_file(&row.page) == Some(false)
        });
        let found = planted_faults::fault!(
            "holon-file-sync::a-page-goes-over-the-old-file-of-its-line-though-its-own-file-was-found",
            found.map(|row| row.page.clone()),
            None
        );
        if let Some(page) = found {
            Arc::make_mut(&mut all).remove(&page);
        }
        all
    }

    fn no_file_is_unsaved(&self, page: &PageId) -> bool {
        self.unsaved_no_file(page) == Some(true)
    }

    /// The record that the memory has now ends with the next save. One that
    /// comes after this is newer and stays, and so does one of another page.
    /// `next`: the file that has the page now.
    fn record_ends(&mut self, file: &FileKey, page: &PageId, next: Option<&FileKey>) -> Vec<Row> {
        if self.records.get(file).is_some_and(|r| r.page != *page) {
            return Vec::from_iter(self.home_ends(file, page, next));
        }
        // The next first write saves its record after this save.
        if planted_faults::fault!(
            "holon-file-sync::the-end-of-a-removed-file-takes-the-record-of-the-next-file-at-its-path",
            true,
            false
        ) {
            self.can_be_home.insert(file.clone());
        }
        if planted_faults::fault!(
            "holon-file-sync::a-removed-file-leaves-its-record",
            false,
            true
        ) {
            return Vec::new();
        }
        let mut rows = self.record_goes(file, None);
        if next.is_some() {
            rows.extend(self.path_is_left(file));
        }
        let Some(before) = self.records.remove(file) else {
            return rows;
        };
        self.record_changed(file);
        self.waits_since.remove(file);
        self.page_leaves(&before);
        if is_removal(&before) || self.absent.contains(&before.page) {
            self.taken_off.insert(before.page.clone());
        }
        if self.known_files.remove(file) {
            self.known_files.extend(next.cloned());
        }
        // The next file can be gone too: its page still has no file.
        let has_no_file = planted_faults::fault!(
            "holon-file-sync::a-page-that-went-with-all-is-asked-about-after-its-new-name-went",
            next.is_some_and(|next| !self.listing.contains(next)),
            false
        );
        // The file of the page went with all others, and this was a refused
        // copy.
        let was_copy = planted_faults::fault!(
            "holon-file-sync::the-end-of-a-copy-ends-the-mark-of-its-page",
            before.only_refused(),
            false
        );
        if !has_no_file && !was_copy {
            rows.extend(self.together_ends(page));
        }
        self.loss_ends(&before.page);
        self.record_names(file);
        rows.extend(self.home_ends(file, page, next));
        if planted_faults::fault!(
            "holon-file-sync::the-net-goes-on-with-the-record-of-a-removed-file",
            true,
            false
        ) {
            let ended = content([("ended", flag(true))]);
            rows.push((RECORD, file.as_str().to_string(), ended));
        }
        rows
    }

    /// The text that was read at `file` is not in the copy `next`, so it stays.
    /// The same file under a new name has a newer text.
    fn copy_gets_the_page(&mut self, file: &FileKey, next: &FileRecord) {
        let inode = match &next.base {
            Base::Known { stamp, .. } => stamp.map(|stamp| stamp.inode),
            _ => None,
        };
        let Some(texts) = self.texts_read.get_mut(file) else {
            return;
        };
        texts.retain(|read| {
            let renamed = planted_faults::fault!(
                "holon-file-sync::a-text-that-was-read-stays-when-its-file-is-renamed-and-edited",
                inode == Some(read.shown.stamp.inode),
                false
            );
            !(read.own && read.page.as_ref() == Some(&next.page) && renamed)
        });
    }

    fn home_ends(&self, file: &FileKey, page: &PageId, next: Option<&FileKey>) -> Option<Row> {
        let page = page.as_str().to_string();
        (self.home_of(&page)? == file.as_str()).then(|| {
            let next = next.map_or_else(|| self.named_file(&page), |f| f.as_str().to_string());
            (HOME, page, content([("file", next)]))
        })
    }

    /// What was told of the page at its old path is no fact of the new one.
    fn path_is_left(&mut self, file: &FileKey) -> Option<Row> {
        let key = file.as_str();
        self.slow.retain(|(of, _), _| of != key);
        self.told.failed.remove(key);
        let runs = |r: &Running| *r.transition == *GIVE_ANSWER && r.subject == key;
        if self.running.values().any(runs) {
            return None;
        }
        self.answers.remove(&Asked::File(file.clone()))?;
        Some((ANSWER, key.to_string(), no_answer()))
    }

    /// The file holds back the first file of no page, unless the end of its
    /// record is not saved: that save would take the record of the next write.
    fn no_home(&mut self, file: &FileKey) -> Option<Row> {
        if planted_faults::fault!(
            "holon-file-sync::a-look-lets-a-first-write-start-before-the-end-of-a-record-is-saved",
            !self.end_is_unsaved(file),
            true
        ) {
            self.can_be_home.remove(file);
        }
        let (page, _) = self.named.remove(file)?;
        let page = page.as_str().to_string();
        (self.home_of(&page).as_deref() == Some(file.as_str())).then(|| {
            let next = self.named_file(&page);
            (HOME, page, content([("file", next)]))
        })
    }

    /// The take-in of this text named its page and gave the file no record.
    fn names_page(&mut self, file: &FileKey, page: PageId, text: String) -> Vec<Row> {
        let mut rows = Vec::from_iter(self.no_home(file));
        let home = self
            .home_of(page.as_str())
            .filter(|home| home != file.as_str());
        if home.is_none() {
            let c = content([("file", file.as_str().to_string())]);
            rows.push((HOME, page.as_str().to_string(), c));
        }
        self.named.insert(file.clone(), (page, text));
        rows
    }

    /// A file without a record that names the page; "": none.
    fn named_file(&self, page: &str) -> String {
        let mut named = self.named.iter().filter(|(_, (of, _))| of.as_str() == page);
        named
            .next()
            .map_or_else(String::new, |(file, _)| file.as_str().to_string())
    }

    /// `holder` names these lines now, and no other ones.
    fn names_lines(&mut self, holder: Holder, lines: BTreeSet<LineId>) {
        let before = self.named_in.remove(&holder).unwrap_or_default();
        let holders = Arc::make_mut(&mut self.holders);
        for line in before.difference(&lines) {
            let rows = holders.get_mut(line).expect("the row named the line");
            rows.remove(&holder);
            if matches!(holder, Holder::Record(_))
                && !rows.iter().any(|row| matches!(row, Holder::Record(_)))
            {
                self.no_record_names.insert(line.clone());
            }
            if rows.is_empty() {
                holders.remove(line);
            }
        }
        for line in lines.difference(&before) {
            let rows = holders.entry(line.clone()).or_default();
            rows.insert(holder.clone());
        }
        if let Holder::OnDisk(file) = &holder {
            for run in self.running.values() {
                let mut unsure = run.unsure.lock().expect("no panic holds it");
                for line in lines.difference(&before) {
                    (unsure.shown.entry(line.clone()).or_default()).insert(file.clone());
                }
                if let Some(record) = self.records.get(file) {
                    unsure.shown_records.insert(file.clone(), record.clone());
                }
            }
        }
        if !lines.is_empty() {
            self.named_in.insert(holder, lines);
        }
    }

    fn lines_of_base(&self, base: &Base) -> BTreeSet<LineId> {
        match base {
            Base::Known { text, .. } => self.format.ids_in(text),
            Base::None | Base::NotKnown(_) => BTreeSet::new(),
        }
    }

    fn lines_of_record(&self, record: &FileRecord) -> BTreeSet<LineId> {
        let mut lines = self.lines_of_base(&record.base);
        if let Some(OpenWrite { change, .. }) = &record.open_write
            && let FileChange::New { text, .. } | FileChange::Exchange { text, .. } = change
        {
            lines.extend(self.format.ids_in(text));
        }
        let refused = record.refusal.iter().flat_map(|r| &r.names);
        planted_faults::fault!(
            "holon-file-sync::a-refused-text-names-no-line",
            lines.extend(refused.cloned()),
            ()
        );
        lines.extend(record.lines.keys().cloned());
        lines
    }

    /// A record names its lines from the moment that its save waits, and the
    /// one before it until that save landed: after a crash each of the two can
    /// be the record of the file.
    fn record_names(&mut self, file: &FileKey) {
        let saves = self.saving.values().chain(self.pending.values());
        let changes =
            (saves.filter(|save| save.of.contains(file.as_str()))).flat_map(|save| &save.changes);
        let unsaved = changes.filter_map(|change| match change {
            RecordChange::Record(r) if r.file == *file => Some(r),
            _ => None,
        });
        let unsaved = planted_faults::fault!(
            "holon-file-sync::a-record-that-waits-for-its-save-names-no-line",
            Vec::from_iter(unsaved),
            Vec::new()
        );
        let mut lines = BTreeSet::new();
        for record in self.records.get(file).into_iter().chain(unsaved) {
            lines.extend(self.lines_of_record(record));
            // The page can be a line of another one now.
            lines.insert(record.page.clone());
        }
        self.names_lines(Holder::Record(file.clone()), lines);
    }

    fn record_in(&mut self, record: Arc<FileRecord>) {
        if !record.only_refused() {
            self.beside_ends(&record.file);
        }
        let base = places::base(&record.base);
        self.texts_read.each(|file, texts| {
            texts.retain(|read| {
                *file != record.file && read.page.as_ref() != Some(&record.page)
                    || !at_base(&read.seen(), &base)
            });
            for read in texts
                .iter_mut()
                .filter(|read| read.own && *file == record.file)
            {
                planted_faults::fault!(
                    "holon-file-sync::a-text-that-was-read-ends-when-holon-writes-over-it",
                    read.over |= is_written_over(read, &record),
                    ()
                );
            }
        });
        let since = planted_faults::fault!(
            "holon-file-sync::the-memory-does-not-know-since-when-lines-wait",
            self.lines_wait_since(&record),
            None
        );
        let since = planted_faults::fault!(
            "holon-file-sync::lines-that-start-to-wait-get-the-time-of-the-lines-before-them",
            since,
            since.map(|since| *(self.waits_since.get(&record.file)).unwrap_or(&since))
        );
        match since {
            Some(since) => self.waits_since.insert(record.file.clone(), since),
            None => self.waits_since.remove(&record.file),
        };
        let before = self.records.insert(record.file.clone(), record.clone());
        self.record_changed(&record.file);
        if planted_faults::fault!(
            "holon-file-sync::a-taken-path-is-told-while-a-look-at-its-file-runs",
            is_newly_refused_a_path(before.as_deref(), &record) && self.look_comes(&record.file),
            false
        ) {
            self.told.two_texts.entry(record.file.clone()).or_default();
        }
        self.record_names(&record.file);
        if let Some(before) = &before {
            self.page_leaves(before);
        }
        if !record.only_refused() {
            self.home_in(record);
        }
        if let Some(before) = before {
            self.loss_ends(&before.page);
        }
    }

    /// A page without a file has no text that lacks a value.
    fn loss_ends(&mut self, page: &PageId) {
        let homes = self.homes.lock().expect("no panic holds it");
        if !homes.contains_key(page) {
            self.told.not_held.remove(page);
        }
    }

    /// The folder of the pages below follows the file of the page, and no
    /// change of the store tells them.
    fn home_in(&mut self, record: Arc<FileRecord>) {
        let (page, file) = (record.page.clone(), record.file.clone());
        let last = self.last_homes.remove(&page);
        let before = (self.homes.lock().expect("no panic holds it")).insert(page, record);
        let Some(old) = before
            .map(|r| r.file.clone())
            .or(last)
            .filter(|old| *old != file)
        else {
            return;
        };
        let below = self.records.values().filter(|r| {
            planted_faults::fault!(
                "holon-file-sync::the-pages-below-a-renamed-file-are-not-looked-at",
                (r.folder.as_ref()).is_some_and(|folder| is_inside(folder, without_ending(&old))),
                false
            )
        });
        (self.below_a_moved_file).extend(below.map(|r| r.page.clone()));
    }

    /// The page can have the record of another file already.
    fn page_leaves(&mut self, record: &FileRecord) {
        let mut homes = self.homes.lock().expect("no panic holds it");
        if homes
            .get(&record.page)
            .is_some_and(|home| home.file == record.file)
        {
            homes.remove(&record.page);
            (self.last_homes).insert(record.page.clone(), record.file.clone());
        }
    }

    /// The record of another file, for the page that the text of `file` names.
    fn record_at_old_name(&self, file: &FileKey) -> Option<&FileRecord> {
        let Some(Names::Page(Some(page))) = self.names.get(file) else {
            return None;
        };
        let home = file_key(&self.home_of(page.as_str())?);
        (home != *file)
            .then(|| self.records.get(&home))?
            .map(|r| &**r)
    }

    /// What the other files and slots have of the lines of this job.
    fn give_holders(&self, file: Option<&FileKey>, slot: Option<&SlotName>, given: &mut Given) {
        let own: BTreeSet<Holder> = (file.into_iter())
            .flat_map(|f| [Holder::Record(f.clone()), Holder::OnDisk(f.clone())])
            .chain(slot.map(|s| Holder::Slot(s.clone())))
            .collect();
        let lines = own
            .iter()
            .filter_map(|row| self.named_in.get(row))
            .flatten();
        // The lines of a page whose record ended: no text of the page has to
        // name them.
        let of_row = planted_faults::fault!(
            "holon-file-sync::a-job-does-not-hear-of-the-pastes-of-a-page-that-lost-its-file",
            given.no_file.as_ref(),
            None
        );
        let of_row: BTreeSet<LineId> = (of_row.into_iter())
            .flat_map(|row| {
                let marked = row.lines.keys().cloned();
                self.lines_of_base(&row.base).into_iter().chain(marked)
            })
            .filter(|line| self.holders.contains_key(line))
            .collect();
        // A new file of such a page can name no line of the job.
        let without_file = planted_faults::fault!(
            "holon-file-sync::a-job-does-not-hear-of-the-new-file-of-a-page-without-one",
            file,
            None
        );
        let without_file = (without_file.into_iter())
            .flat_map(|_| self.no_file.keys())
            .filter(|page| self.holders.contains_key(page));
        // A new name of the file of a page: its text lacks a line that was cut.
        let of_home: BTreeSet<LineId> = planted_faults::fault!(
            "holon-file-sync::a-job-does-not-hear-of-the-pastes-of-a-page-whose-file-has-a-new-name",
            file.and_then(|file| self.record_at_old_name(file)),
            None
        )
        .into_iter()
        .flat_map(|record| self.lines_of_record(record))
        .filter(|line| self.holders.contains_key(line))
        .collect();
        // The last look found another text at the path, or no file.
        let of_read: BTreeSet<LineId> = planted_faults::fault!(
            "holon-file-sync::a-text-that-was-read-does-not-hear-of-the-files-with-its-lines",
            given.read_before.as_ref(),
            None
        )
        .into_iter()
        .flat_map(|read| self.format.ids_in(&read.text))
        .filter(|line| self.holders.contains_key(line))
        .collect();
        let lines = lines
            .chain(&of_row)
            .chain(without_file)
            .chain(&of_home)
            .chain(&of_read);
        let holders: BTreeMap<LineId, BTreeSet<Holder>> = lines
            .map(|line| {
                (
                    line.clone(),
                    self.holders[line].difference(&own).cloned().collect(),
                )
            })
            .collect();
        let rows: BTreeSet<&Holder> = holders.values().flatten().collect();
        // The first record of a file that has the page of another one now: that
        // other one has left the memory, so no other text has the lines cut
        // there.
        let first_record = |file: &FileKey| {
            planted_faults::fault!(
                "holon-file-sync::a-job-does-not-hear-of-the-first-record-of-a-file-before-it-is-saved",
                self.unsaved_record(file),
                None
            )
        };
        let records = rows.iter().filter_map(|row| match row {
            Holder::Record(f) | Holder::OnDisk(f) => {
                let record = self.records.get(f).or_else(|| first_record(f))?;
                Some((f.clone(), record.clone()))
            }
            Holder::Slot(_) => None,
            Holder::Page(_) | Holder::FreePath(_) | Holder::NoFile(_) => {
                unreachable!("{row:?} is no text")
            }
        });
        let mut records: BTreeMap<_, _> = records.collect();
        let waits = given.record.iter().flat_map(|r| &r.waits);
        records.extend(waits.filter_map(|wait| match &wait.row {
            Holder::Page(page) => {
                let home = file_key(&self.home_of(page.as_str())?);
                Some((home.clone(), self.records.get(&home)?.clone()))
            }
            _ => None,
        }));
        let saves = self.pending.values().chain(self.saving.values());
        given.unsure = Arc::new(Mutex::new(Unsure {
            stopped: self.marked.keys().cloned().collect(),
            deleted: (saves.clone())
                .flat_map(|save| save.deleted.clone())
                .collect(),
            written: saves.flat_map(|save| save.written.clone()).collect(),
            beside: Vec::new(),
            shown: BTreeMap::new(),
            shown_records: BTreeMap::new(),
        }));
        planted_faults::fault!(
            "holon-file-sync::a-job-does-not-hear-of-a-take-in-that-has-not-ended",
            records.extend(
                (self.marked.keys())
                    .filter(|f| Some(*f) != file)
                    .filter_map(|f| Some((f.clone(), self.records.get(f)?.clone())))
            ),
            ()
        );
        planted_faults::fault!(
            "holon-file-sync::a-job-hears-of-the-records-of-files-that-it-has-no-line-of",
            (),
            records.extend(
                (self.records.iter())
                    .filter(|(f, _)| Some(*f) != file)
                    .map(|(f, record)| (f.clone(), record.clone()))
            )
        );
        given.records = Arc::new(records);
        let unsaved = rows.iter().filter_map(|row| match row {
            Holder::Record(f) => Some((f.clone(), self.unsaved_record(f)?.page.clone())),
            _ => None,
        });
        given.unsaved = Arc::new(unsaved.collect());
        let mut names: BTreeSet<&SlotName> = (rows.iter())
            .filter_map(|row| match row {
                Holder::Slot(name) => Some(name),
                _ => None,
            })
            .collect();
        // Only the job that took the slot in has read its text until then.
        planted_faults::fault!(
            "holon-file-sync::a-paste-into-a-slot-is-not-known-before-its-row-is-saved",
            names.extend(
                self.unsaved_slots()
                    .filter(|row| Some(&row.name) != slot && self.slots.contains_key(&row.name))
                    .filter(|row| row.pasted.iter().any(|id| holders.contains_key(id)))
                    .map(|row| &row.name)
            ),
            ()
        );
        let slots = names.into_iter().map(|name| self.newest_slot(name).clone());
        let mut slots: Vec<SlotRow> = slots.collect();
        slots.sort_by_key(|row| row.came_off.0);
        given.holder_slots = slots.into();
        given.holders = Arc::new(holders);
    }

    fn unsaved_slots(&self) -> impl Iterator<Item = &SlotRow> {
        (self.saving.values().chain(self.pending.values()))
            .flat_map(|p| &p.changes)
            .filter_map(|c| match c {
                RecordChange::Slot(row) => Some(row),
                _ => None,
            })
    }

    /// The save of its row waits for the store, which has the lines already.
    fn newest_slot(&self, name: &SlotName) -> &SlotRow {
        let unsaved = self.unsaved_slots().filter(|row| row.name == *name);
        planted_faults::fault!(
            "holon-file-sync::a-take-in-does-not-hear-of-a-paste-into-a-slot-that-is-not-saved-yet",
            unsaved.last(),
            None
        )
        .unwrap_or(&self.slots[name])
    }

    /// The file of the page of a slot. A page without a file: the path where
    /// the slot came off.
    fn file_of_slot(&self, slot: &SlotRow) -> FileKey {
        planted_faults::fault!(
            "holon-file-sync::a-slot-of-a-renamed-file-is-taken-in-without-its-record",
            self.home_of(slot.page.as_str())
                .map_or_else(|| slot.file.clone(), |file| file_key(&file)),
            slot.file.clone()
        )
    }

    /// Before the record of the write that took the slot off: a job that reads
    /// this record must find the text that came off.
    fn jobs_hear_of_slot(&self, row: &SlotRow) {
        let mut slots = self.slots_of_pages.lock().expect("no panic holds it");
        let of_page = slots.entry(row.page.clone()).or_default();
        of_page.insert(row.name.clone(), row.clone());
    }

    fn slot_in(&mut self, row: SlotRow) {
        self.jobs_hear_of_slot(&row);
        self.slots_of
            .entry(row.page.clone())
            .or_default()
            .insert(row.name.clone());
        let mut lines = self.lines_of_base(&row.old);
        if let Some((text, news)) = self.slot_texts.get(&row.name)
            && *text != row.decided.1
        {
            planted_faults::fault!(
                "holon-file-sync::a-new-text-in-a-slot-names-no-line",
                lines.extend(news.iter().cloned()),
                ()
            );
        }
        self.names_lines(Holder::Slot(row.name.clone()), lines);
        self.slots.insert(row.name.clone(), row);
    }

    fn slot_out(&mut self, name: &SlotName) -> Option<SlotRow> {
        let row = self.slots.remove(name)?;
        self.held_slots.remove(name);
        self.slot_texts.remove(name);
        self.names_lines(Holder::Slot(name.clone()), BTreeSet::new());
        self.slots_of
            .get_mut(&row.page)
            .expect("each slot is in the list of its page")
            .remove(name);
        let mut slots = self.slots_of_pages.lock().expect("no panic holds it");
        (slots.get_mut(&row.page))
            .expect("a job hears of each slot")
            .remove(name);
        drop(slots);
        Some(row)
    }

    fn put_store_doc(&mut self, requests: &mut Vec<EffectRequest>, doc: &StoreDoc) {
        let subject = doc_subject(doc);
        if self.token(STORE_SAVED, &subject).is_none() {
            self.put(requests, STORE_NOW, &subject, content([("no", "0".into())]));
            self.put(requests, STORE_SAVED, &subject, not_saved());
        }
    }

    /// Each document is saved once more, also when no change of it was told.
    fn ask_for_saves(&mut self, requests: &mut Vec<EffectRequest>) {
        for doc in self.subjects(STORE_SAVED) {
            let c = self.token(STORE_SAVED, &doc).expect("listed above");
            let c = with(
                c.clone(),
                [("asked", (num(&field(&c, "asked")) + 1).to_string())],
            );
            self.put(requests, STORE_SAVED, &doc, c);
        }
    }

    /// 0: no file names the page.
    fn num_of_page(&self, page: &str) -> i64 {
        self.text_of(PAGE_NOW, page, "no")
            .filter(|no| no != NO_PAGE)
            .map_or(0, |no| num(&no))
    }

    fn bump_page(&mut self, requests: &mut Vec<EffectRequest>, page: &str, edited: bool) {
        let old = self
            .token(PAGE_NOW, page)
            .filter(|c| field(c, "no") != NO_PAGE);
        let no = old.as_ref().map_or(0, |c| num(&field(c, "no"))) + 1;
        let edited = edited || old.is_some_and(|c| field(&c, "edited") == "1");
        let row = content([("no", no.to_string()), ("edited", flag(edited))]);
        self.put(requests, PAGE_NOW, page, row);
    }

    /// The file of the page; a page whose file went has none.
    fn home_of(&self, page: &str) -> Option<String> {
        self.text_of(HOME, page, "file").filter(|f| !f.is_empty())
    }

    fn token(&self, place: &str, subject: &str) -> Option<Content> {
        self.exec
            .tokens()
            .token(place, subject)
            .map(|t| t.record().clone())
    }

    fn text_of(&self, place: &str, subject: &str, name: &str) -> Option<String> {
        (self.exec.tokens().token(place, subject)).map(|t| field(t.record(), name))
    }

    fn num_of(&self, place: &str, subject: &str, name: &str) -> Option<i64> {
        self.text_of(place, subject, name).map(|t| num(&t))
    }

    fn record_content(record: &FileRecord, taken: &str, refused_page: &str) -> Content {
        let refusal = record.refusal.as_ref();
        // Another take-in moved or deleted a line that the text of the last
        // sync has, so a file with that text shows the line again.
        let cut_carried_out = planted_faults::fault!(
            "holon-file-sync::a-file-that-shows-a-moved-line-again-counts-as-unchanged",
            (record.lines.values()).any(|mark| *mark == LineMark::Copy),
            false
        );
        content([
            ("page", record.page.as_str().to_string()),
            ("base", places::base(&record.base)),
            ("open", flag(record.open_write.is_some())),
            ("removes", flag(is_removal(record))),
            (
                "removes",
                flag(matches!(
                    &record.open_write,
                    Some(open) if matches!(open.change, FileChange::Remove { .. })
                )),
            ),
            (
                "open_slot",
                record
                    .open_write
                    .as_ref()
                    .map(|open| open.slot.0.clone())
                    .unwrap_or_default(),
            ),
            (
                "marked",
                flag(record.being_taken_in.is_some() || cut_carried_out),
            ),
            ("moved", flag(cut_carried_out)),
            (
                "refused_saw",
                refusal
                    .and_then(|r| {
                        // The whole text with the same letters is not refused.
                        let cut = matches!(r.cause, crate::record::Cause::CutInLetter);
                        let kind = if cut { "cut" } else { "t" };
                        r.saw.map(|h| format!("{kind}:{}", places::hex(&h)))
                    })
                    .unwrap_or_default(),
            ),
            (
                "refused_page",
                if refusal.is_some() {
                    refused_page.to_string()
                } else {
                    "-1".into()
                },
            ),
            ("taken", taken.to_string()),
            ("owes", flag(!record.owes.is_empty())),
            (
                "beside",
                second_home(record).map_or_else(String::new, |home| home.as_str().to_string()),
            ),
            (
                "refused_beside",
                flag(refusal.is_some_and(|r| matches!(r.cause, Cause::SecondFile { .. }))),
            ),
            ("waits", places::wait_lines(&record.waits)),
            (
                "synced",
                (record.synced()).map_or_else(String::new, |hash| places::hex(&hash)),
            ),
        ])
    }

    fn put_rows(&mut self, requests: &mut Vec<EffectRequest>, rows: Vec<Row>) {
        for (place, subject, c) in rows {
            self.put(requests, place, &subject, c);
        }
    }

    /// `None`: no line of the record waits for a time.
    fn lines_wait_since(&self, record: &FileRecord) -> Option<i64> {
        let waits = lines_wait(record);
        if waits.is_empty() {
            return None;
        }
        let same = (self.records.get(&record.file)).is_some_and(|old| lines_wait(old) == waits);
        let goes_on = planted_faults::fault!(
            "holon-file-sync::a-save-of-the-record-starts-the-time-of-its-lines-anew",
            same,
            false
        );
        Some(if goes_on {
            self.waits_since[&record.file]
        } else {
            ms(self.now.awake)
        })
    }

    /// The rows of a record that is on the disk now.
    fn record_rows(&self, record: &FileRecord, taken: &str, refused_page: &str) -> Vec<Row> {
        let file = record.file.as_str().to_string();
        let page = record.page.as_str().to_string();
        let until = self
            .lines_wait_since(record)
            .map_or_else(String::new, |since| {
                let left = lines_wait(record).into_values().min();
                (since + ms(left.expect("a line waits"))).to_string()
            });
        let before = !record.waits.is_empty() && self.phase() == Phase::Start;
        let mut rows = vec![(
            RECORD,
            file.clone(),
            with(
                Self::record_content(record, taken, refused_page),
                [
                    ("again", flag(before)),
                    ("refused_alone", flag(false)),
                    ("waits_until", until),
                ],
            ),
        )];
        // A record without a base only holds a refusal, so the next text can
        // name another page.
        if let Some(old) = self.records.get(&record.file)
            && old.page != record.page
            && planted_faults::fault!(
                "holon-file-sync::a-page-keeps-a-file-that-names-another-page",
                self.home_of(old.page.as_str()).as_deref() == Some(file.as_str()),
                false
            )
        {
            let next = self.named_file(old.page.as_str());
            rows.push((
                HOME,
                old.page.as_str().to_string(),
                content([("file", next)]),
            ));
            if old.refusal.as_ref().is_none_or(|r| r.page.is_none()) {
                rows.push((
                    PAGE_NOW,
                    old.page.as_str().to_string(),
                    content([("no", NO_PAGE.into()), ("edited", flag(false))]),
                ));
            }
        }
        let only_refusal = matches!(record.base, Base::None) && record.open_write.is_none();
        let refused_text = record
            .refusal
            .as_ref()
            .filter(|r| only_refusal && r.saw.is_some());
        let is_home = refused_text.is_none_or(|refusal| {
            let other = planted_faults::fault!(
                "holon-file-sync::a-refused-copy-takes-the-page-from-its-file",
                self.home_of(&page).is_some_and(|home| home != file),
                false
            );
            // Without a page in the refusal the page is made from the path.
            planted_faults::fault!(
                "holon-file-sync::a-refused-new-file-names-no-page",
                refusal.page.is_some() && !other,
                false
            ) && second_home(record).is_none()
        });
        if is_home {
            rows.push((HOME, page.clone(), content([("file", file.clone())])));
            let missing = self
                .text_of(PAGE_NOW, &page, "no")
                .is_none_or(|no| no == NO_PAGE);
            if missing {
                let row = content([("no", "1".into()), ("edited", flag(false))]);
                rows.push((PAGE_NOW, page, row));
            }
        }
        let following = self
            .running
            .values()
            .any(|r| &*r.transition == FOLLOW && r.key == file && !r.hung);
        if !record.owes.is_empty() && !following {
            rows.push((
                FOLLOW_OWED,
                file,
                content([("pending", flag(true)), ("at", "0".into())]),
            ));
        }
        rows
    }

    fn slot_content(&self, row: &SlotRow, old: Option<Content>) -> Content {
        let now = ms(self.now.awake).to_string();
        let old_decided = old.as_ref().map(|old| field(old, "decided"));
        // Only a start makes the first row of a slot that was taken in.
        let compare = planted_faults::fault!(
            "holon-file-sync::a-slot-that-was-taken-in-is-not-compared-at-a-start",
            old.is_none() && row.changed.is_some(),
            false
        );
        let base = old.unwrap_or_else(|| {
            content([
                ("seen", "unlooked".into()),
                ("since", now.clone()),
                ("first_diff", now.clone()),
                ("changed", now.clone()),
                ("tell_at", (ms(self.now.awake) + SLOT_TOLD_MS).to_string()),
                ("look_at", now.clone()),
                ("look_text", flag(false)),
                ("needs_no", "0".into()),
                ("needs_page", "0".into()),
                ("retry_at", "0".into()),
                ("news_before", flag(false)),
                ("lost_id", flag(false)),
                (
                    "old",
                    flag(self.now.wall.0 - row.came_off.0 > SLOT_OLD_WALL_MS),
                ),
                ("removed", flag(false)),
            ])
        });
        // An older row can be saved after the end of its slot, and no name is
        // used again.
        let removed = planted_faults::fault!(
            "holon-file-sync::a-slot-that-ended-comes-back-with-its-older-row",
            field(&base, "removed"),
            flag(false)
        );
        // Another text was stored: the one in the slot waits since it came.
        let tell_at = if old_decided.is_some_and(|old| old != decided(row)) {
            (num(&field(&base, "since")) + SLOT_TOLD_MS).to_string()
        } else {
            field(&base, "tell_at")
        };
        with(
            base,
            [
                ("tell_at", tell_at),
                ("page", row.page.as_str().to_string()),
                ("file", row.file.as_str().to_string()),
                ("decided", decided(row)),
                ("came_off", row.came_off.0.to_string()),
                (
                    "last_text",
                    row.changed
                        .map_or(row.came_off.0, |changed| changed.0.max(row.came_off.0))
                        .to_string(),
                ),
                ("removed", removed),
                ("compare", flag(compare)),
                ("holds", holds(&row.holds)),
            ],
        )
    }

    /// The slot row of the net; the memory holds `row` already.
    fn slot_rows(&self, row: &SlotRow, needs_no: Option<i64>) -> Vec<Row> {
        let name = row.name.0.clone();
        let mut c = self.slot_content(row, self.token(SLOT, &name));
        let decided = field(&c, "decided");
        let stamp = decided
            .split_once('|')
            .expect("a decided slot text has a stamp")
            .0;
        // The text that was decided is the one whose stamp the look saw.
        if field(&c, "seen") == format!("{stamp}|?") {
            c = with(c, [("seen", decided)]);
        }
        if let Some(no) = needs_no {
            c = with(c, [("needs_no", no.to_string())]);
            if row.store.is_some() {
                let page_no = self.num_of_page(row.page.as_str());
                c = with(c, [("needs_page", page_no.to_string())]);
            }
        }
        let new = self.token(SLOT, &name).is_none();
        let mut rows = vec![(SLOT, name.clone(), c)];
        rows.extend(new.then(|| (SLOT_FREE, name, Content::new())));
        rows.push(self.page_slots_row(&row.page));
        rows
    }

    fn page_slots_row(&self, page: &PageId) -> Row {
        let mut rows: Vec<&SlotRow> = self
            .slots_of
            .get(page)
            .into_iter()
            .flatten()
            .map(|name| &self.slots[name])
            .collect();
        rows.sort_by_key(|row| {
            planted_faults::fault!(
                "holon-file-sync::f76-the-oldest-slot-goes-not-the-one-that-was-the-page-for-the-shortest-time",
                (row.was_page_for, row.came_off.0),
                (Duration::ZERO, row.came_off.0)
            )
        });
        let names = |rows: &[&SlotRow]| {
            let names: Vec<&str> = rows.iter().map(|row| row.name.0.as_str()).collect();
            names.join("\n")
        };
        let all = names(&rows);
        rows.retain(|row| {
            planted_faults::fault!(
                "holon-file-sync::held-files-count-for-the-limit-of-a-page",
                !self.held_slots.contains_key(&row.name),
                true
            )
        });
        let over = rows.len().saturating_sub(planted_faults::fault!(
            "holon-file-sync::a-page-with-60-old-files-is-over-the-limit",
            SLOTS_OF_PAGE,
            SLOTS_OF_PAGE - 1
        ));
        (
            PAGE_SLOTS,
            page.as_str().to_string(),
            content([("names", all), ("over", names(&rows[..over]))]),
        )
    }

    /// Adds changes to the save of `key`; the save waits for each of their
    /// `needs`, or for the last change that the store told. The entries that
    /// share a subject with them become one, so no save lands a part of them.
    fn pending_rows(&mut self, key: &str, mut new: Pending) -> Vec<Row> {
        if new.needs.is_empty() {
            let mut no = 0;
            if key != NOTES {
                let mut changes = new.changes.iter();
                let version = changes.find(|c| self.names_a_new_version(c, &new.changes));
                assert!(version.is_none(), "no store change goes with {version:?}");
                no = self.num_of(STORE_NOW, "Global", "no").unwrap_or(0);
            }
            new.needs.insert("Global".into(), no);
        }
        new.of.insert(key.to_string());
        let records = files_of_records(&new.changes);
        let goes_over = !records.is_empty();
        for change in &new.changes {
            new.of.extend(match change {
                RecordChange::Record(r) => Some(r.file.as_str().to_string()),
                RecordChange::OtherMarks(other) => Some(other.file.as_str().to_string()),
                RecordChange::End { file, page } => {
                    let held = self.unsaved_record(file);
                    assert!(
                        goes_over || held.is_none_or(|r| r.page != *page),
                        "{file:?} ends while a save holds its record"
                    );
                    Some(file.as_str().to_string())
                }
                RecordChange::NoFile(row) => Some(row.page.as_str().to_string()),
                RecordChange::EndNoFile(page) => Some(page.as_str().to_string()),
                _ => None,
            });
        }
        let shares = |saves: &BTreeMap<String, Pending>| -> Vec<String> {
            let shared = saves.iter().filter(|(_, e)| !e.of.is_disjoint(&new.of));
            shared.map(|(key, _)| key.clone()).collect()
        };
        let mut entries = shares(&self.saving);
        for waits in shares(&self.pending) {
            if !entries.contains(&waits) {
                entries.push(waits);
            }
        }
        let into = entries.first().cloned().unwrap_or_else(|| key.to_string());
        let mut all = self.pending.remove(&into).unwrap_or_default();
        for entry in entries.iter().filter(|entry| **entry != into) {
            // Its changes are saved once more. That save starts later, so it
            // lands later.
            if let Some(save) = self.saving.remove(entry) {
                for run in self.running.values_mut() {
                    run.counted |= *run.transition == *SAVE_RECORDS && run.subject == *entry;
                }
                all = all.with_later(Some(save));
            }
            all = all.with_later(self.pending.remove(entry));
            self.told.record_not_saved.remove(entry);
        }
        all = all.with_later(Some(new));
        all.of.insert(into.clone());
        let mut needs = all.needs.iter();
        let (doc, no) = needs.next().expect("a save waits for its store change");
        let also: Vec<String> = needs.map(|(doc, no)| format!("{doc} {no}")).collect();
        let row = content([
            ("pending", flag(true)),
            ("key", into.clone()),
            ("doc", doc.clone()),
            ("no", no.to_string()),
            ("also", also.join("\n")),
            ("at", "0".into()),
        ]);
        let rows = all.of.iter().map(|of| (UNSAVED, of.clone(), row.clone()));
        let rows = rows.collect();
        self.pending.insert(into, all);
        for file in &records {
            self.record_names(file);
        }
        rows
    }

    /// No record in the memory names the store version of this change.
    fn names_a_new_version(&self, change: &RecordChange, save: &[RecordChange]) -> bool {
        let (file, page, version) = match change {
            RecordChange::Record(r) => (r.file.clone(), &r.page, &r.store),
            RecordChange::Slot(s) => {
                let file = planted_faults::fault!(
                    "holon-file-sync::the-version-of-a-slot-is-looked-up-at-the-old-path-of-its-page",
                    self.file_of_slot(s),
                    s.file.clone()
                );
                (file, &s.page, &s.store)
            }
            _ => return false,
        };
        // The record of a renamed file goes on under its new name, and the old
        // one ends in the same save.
        let ended = save.iter().filter_map(|c| match c {
            RecordChange::End { file, .. } => Some(file),
            _ => None,
        });
        let named = std::iter::once(&file)
            .chain(ended)
            .any(|file| self.records.get(file).is_some_and(|r| r.store == *version))
            || self
                .slots_of
                .get(page)
                .into_iter()
                .flatten()
                .any(|name| self.slots[name].store == *version)
            || self
                .no_file
                .get(page)
                .is_some_and(|row| row.store == *version);
        version.is_some() && !named
    }

    fn to_save(&self, key: &str, pending: &Pending) -> Vec<RecordChange> {
        let mut changes = pending.changes.clone();
        if pending.notes {
            changes.push(RecordChange::Notes(self.notes_next.clone()));
        }
        for file in &pending.again {
            let file = file_key(file);
            if newest_record(&changes, &file).is_none()
                && let Some(record) = self.records.get(&file)
            {
                changes.push(RecordChange::Record(record.clone()));
            }
        }
        planted_faults::fault!(
            "holon-file-sync::a-page-is-saved-with-two-files",
            {},
            changes.retain(|c| {
                !matches!(c, RecordChange::End { file, .. } if file.as_str() != key)
            })
        );
        changes
    }

    fn effects(&mut self, requests: Vec<EffectRequest>) -> Vec<Effect> {
        requests.into_iter().map(|r| self.effect(r)).collect()
    }

    fn effect(&mut self, request: EffectRequest) -> Effect {
        let subject = request.subject.as_str().to_string();
        let (work, given) = match &*request.transition {
            LOOK => (Work::Look(file_key(&subject)), None),
            scan @ (SCAN | PROVE_SCAN) => {
                self.scan_started = ms(self.now.awake);
                (
                    Work::Scan {
                        scope: Scope::Vault,
                        known: (scan == PROVE_SCAN).then(|| self.known_texts()),
                    },
                    None,
                )
            }
            LOOK_SLOT => (
                Work::LookSlot {
                    slot: SlotName(subject.clone()),
                    text: field(&request.input, "text") == "1",
                },
                None,
            ),
            REMOVE_SLOT => {
                let slot = SlotName(subject.clone());
                let row = self.slots[&slot].clone();
                let given = self.given(Some(&self.file_of_slot(&row)), Some(row));
                let without_answer = match field(&request.input, "unasked").as_str() {
                    "1" => WithoutAnswer::Goes,
                    _ => WithoutAnswer::Stays,
                };
                (Work::RemoveSlot(slot, without_answer), Some(given))
            }
            SAVE_STORE => (Work::SaveStore(doc_of(&subject)), None),
            SAVE_RECORDS => {
                let later = self.pending.remove(&subject);
                let mut pending = match self.saving.remove(&subject) {
                    Some(hung) => hung.with_later(later),
                    None => {
                        later.unwrap_or_else(|| panic!("a save of {subject:?} without changes"))
                    }
                };
                let changes = self.to_save(&subject, &pending);
                pending.changes = changes.clone();
                self.saving.insert(subject.clone(), pending);
                (Work::SaveRecords(changes), None)
            }
            FOLLOW => {
                let file = file_key(&subject);
                let owed = *self.records[&file]
                    .owes
                    .first()
                    .expect("a FollowOwed file owes something");
                let given = self.given(Some(&file), None);
                (Work::Follow(file, owed), Some(given))
            }
            TAKE_IN => {
                let file = file_key(&subject);
                let read = self.read_before(&file);
                let given = self.given_for_text(&file, &request.input, read);
                (Work::Job(Job::TakeIn(file)), Some(given))
            }
            WRITE_OUT => {
                let page = page_id(&subject);
                let home = self.home_of(&subject).map(|f| file_key(&f));
                let mut given = Given {
                    alone: field(&request.input, "alone") == "1",
                    leaves_with_its_top: home.is_none()
                        && planted_faults::fault!(
                            "holon-file-sync::a-page-gets-its-file-while-the-top-of-its-share-leaves",
                            self.leaves_with_its_top(&page),
                            false
                        ),
                    ..self.given(home.as_ref(), None)
                };
                if home.is_none()
                    && let Some(path) = self.asked_paths.get(&page)
                {
                    given.path_owner = self.path_owner(path);
                    given.asked_path = Some(path.clone());
                }
                (Work::Job(Job::WriteOut(page)), Some(given))
            }
            PAGE_LOST => {
                let page = page_id(&subject);
                let home = self.home_of(&subject).map(|f| file_key(&f));
                let where_is = self.where_is(&page);
                let given = Given {
                    may_be_in: match &where_is {
                        WhereIs::Gone(proof) => planted_faults::fault!(
                            "holon-file-sync::a-copy-does-not-name-the-place-that-nobody-could-read",
                            proof.beside().map(MayBe::place),
                            None
                        ),
                        _ => None,
                    },
                    no_file: self.no_file.get(&page).cloned(),
                    first_look: self.not_compared.contains(&page),
                    holder_slots: (self.slots.values())
                        .filter(|slot| slot.holds == Holds::Other(page.clone()))
                        .cloned()
                        .collect(),
                    in_unread_slot: self.in_unread_slot(&subject),
                    where_is: Some(where_is),
                    ..self.given(home.as_ref(), None)
                };
                let goes = home.is_some() || given.no_file.as_ref().and_then(going).is_some();
                assert!(
                    !goes || !matches!(given.where_is, Some(WhereIs::At(_) | WhereIs::MayBeIn(_))),
                    "{subject} goes, and it is {:?}",
                    given.where_is
                );
                (Work::Job(Job::PageLost(page)), Some(given))
            }
            TAKE_SLOT => {
                let slot = SlotName(subject.clone());
                let row = self.slots[&slot].clone();
                let shown = self.shown.get(&row.page).into_iter().flatten();
                let other_files: Arc<[_]> =
                    shown.filter(|file| **file != row.file).cloned().collect();
                let alone = other_files.is_empty();
                let lost_id = self.text_of(SLOT, &subject, "lost_id");
                let given = Given {
                    alone,
                    other_files,
                    look_without_id: lost_id.as_deref() == Some("1"),
                    ..self.given(Some(&self.file_of_slot(&row)), Some(row))
                };
                (Work::Job(Job::TakeSlot(slot)), Some(given))
            }
            GIVE_ANSWER => {
                let of_file = Asked::File(file_key(&subject));
                let asked = if self.answers.contains_key(&of_file) {
                    of_file
                } else {
                    Asked::Page(page_id(&subject))
                };
                let given = match &asked {
                    Asked::File(file) => Given {
                        texts_answered: planted_faults::fault!(
                            "holon-file-sync::a-text-that-was-read-before-an-answer-comes-in-after-it",
                            self.texts_answered(file),
                            Vec::new()
                        ),
                        ..self.given_for_text(file, &request.input, None)
                    },
                    Asked::Page(page) => {
                        let asked_path = self.asked_paths.get(page).cloned();
                        let mut given = Given {
                            no_file: Some(self.no_file[page].clone()),
                            path_owner: (asked_path.as_ref())
                                .and_then(|path| self.path_owner(path)),
                            asked_path,
                            where_is: Some(self.where_is(page)),
                            ..self.given(None, None)
                        };
                        planted_faults::fault!(
                            "holon-file-sync::an-answer-about-a-page-does-not-hear-of-the-pastes-of-its-lines",
                            self.give_holders(None, None, &mut given),
                            ()
                        );
                        given
                    }
                };
                let answer = self.answers[&asked][0].clone();
                (Work::Job(Job::Answer(asked, answer)), Some(given))
            }
            other => panic!("the file sync net has no effect {other}"),
        };
        let key = match &work {
            Work::Look(f)
            | Work::Follow(f, _)
            | Work::Job(Job::TakeIn(f) | Job::Answer(Asked::File(f), _)) => f.as_str().to_string(),
            Work::Job(Job::TakeSlot(s)) | Work::RemoveSlot(s, _) => {
                self.file_of_slot(&self.slots[s]).as_str().to_string()
            }
            Work::Job(Job::PageLost(page)) => self
                .home_of(&subject)
                .or_else(|| Some(going(&self.no_file[page])?.as_str().to_string()))
                .unwrap_or_else(|| subject.clone()),
            Work::Job(Job::WriteOut(_)) => {
                self.home_of(&subject).unwrap_or_else(|| subject.clone())
            }
            _ => subject.clone(),
        };
        let look = self.text_of(ON_DISK, &key, "look");
        let slow = self
            .slow
            .get(&(key.clone(), hang::limit_of(&request.transition)));
        let limit = slow.copied().unwrap_or_else(|| hang::limit_ms(&work));
        self.next_id += 1;
        let id = EffectId(self.next_id);
        if let Some(given) = &given {
            let mut own = given.unsure.lock().expect("no panic holds it");
            for run in self.running.values() {
                own.beside.push(run.begun.clone());
                let mut unsure = run.unsure.lock().expect("no panic holds it");
                unsure.beside.push(given.begun.clone());
            }
        }
        self.running.insert(
            id,
            Running {
                attempt: request.attempt,
                transition: request.transition.clone(),
                subject,
                key,
                look,
                looked: BTreeSet::new(),
                read_since: BTreeMap::new(),
                input: request.input,
                work: work.clone(),
                given_notes: given
                    .as_ref()
                    .map_or_else(|| self.notes.clone(), |g| g.notes.clone()),
                started: ms(self.now.awake),
                limit,
                hung: false,
                overtaken: false,
                counted: false,
                gave_up: given
                    .as_ref()
                    .map_or_else(Arc::default, |g| g.gave_up.clone()),
                applying: given
                    .as_ref()
                    .map_or_else(Arc::default, |g| g.applying.clone()),
                begun: given
                    .as_ref()
                    .map_or_else(Arc::default, |g| g.begun.clone()),
                opened: given
                    .as_ref()
                    .map_or_else(Arc::default, |g| g.opened.clone()),
                unsure: given
                    .as_ref()
                    .map_or_else(Arc::default, |g| g.unsure.clone()),
                mark_before: given
                    .as_ref()
                    .and_then(|g| g.record.as_ref()?.being_taken_in),
                learned: BTreeMap::new(),
                ended_late: BTreeSet::new(),
                store_changed: false,
            },
        );
        Effect { id, work, given }
    }

    fn given(&self, file: Option<&FileKey>, slot: Option<SlotRow>) -> Given {
        let record = file.and_then(|f| {
            let tried = || {
                let tried = self.tried.get(f)?;
                Some(Arc::new(record_of_first_try(
                    f,
                    self.new_page(f),
                    Some(*tried),
                )))
            };
            self.records.get(f).cloned().or_else(tried)
        });
        let record = record.filter(|r| {
            let of_slot = |s: &SlotRow| s.page == r.page && !r.only_refused();
            planted_faults::fault!(
                "holon-file-sync::a-slot-is-taken-in-with-the-record-of-another-page",
                slot.as_ref().is_none_or(of_slot),
                true
            )
        });
        let asked_path = (record.as_ref())
            .and_then(|r| self.asked_paths.get(&r.page))
            .cloned();
        let first = slot.is_none() && record.as_ref().is_none_or(|r| r.only_refused());
        let page = slot
            .as_ref()
            .map(|s| &s.page)
            .or(record.as_ref().map(|r| &r.page));
        let mut slots = page.map_or_else(Vec::new, |page| self.slots_of_page(page));
        slots.retain(|row| slot.as_ref().is_none_or(|own| own.name != row.name));
        let other_save = slot.as_ref().and_then(|own| self.other_save(own, &slots));
        let first_look = page.is_some_and(|page| self.not_compared.contains(page));
        let where_is = page.map(|page| self.where_is(page));
        let came_back = file.is_some_and(|f| self.came_back(f));
        let own_slot = slot.as_ref().map(|own| own.name.clone());
        let without_file = self.without_file(record.as_deref());
        let page_saved = (slot.as_ref().and(record.as_deref())).and_then(|r| self.page_saved(r));
        let mut given = Given {
            page_saved,
            record,
            first_write: file.and_then(|f| self.first_write(f)),
            slot,
            slots: slots.into(),
            removed: Arc::new(if first {
                self.removed()
            } else {
                BTreeSet::new()
            }),
            store_saved: (self.subjects(STORE_SAVED).into_iter())
                .filter_map(|doc| Some((doc.clone(), self.num_of(STORE_SAVED, &doc, "no")?)))
                .collect(),
            stood: self.stood.clone(),
            unread_pages: Arc::new(self.unread_or_unsaved()),
            silent: Arc::new(
                (self
                    .text_of(SILENT_FILES, VAULT, "files")
                    .unwrap_or_default()
                    .lines())
                .map(file_key)
                .collect(),
            ),
            no_file: None,
            unwanted: self.unwanted.clone(),
            without_file,
            home: None,
            read_before: None,
            read_record: None,
            read_is_over: false,
            read_is_cut: false,
            read_at_old_home: false,
            texts_answered: Vec::new(),
            look_named: None,
            look_without_id: false,
            alone: false,
            where_is,
            holders: Arc::default(),
            records: Arc::default(),
            unsaved: Arc::default(),
            unsure: Arc::default(),
            homes: self.homes.clone(),
            slots_of_pages: self.slots_of_pages.clone(),
            holder_slots: Arc::default(),
            other_files: Arc::default(),
            home_was_there: false,
            new_file_lines: Arc::default(),
            line_files: Arc::default(),
            in_unread_slot: false,
            may_be_in: None,
            leaves_with_its_top: false,
            path_owner: asked_path.as_ref().and_then(|path| self.path_owner(path)),
            asked_path,
            waited: self.waited(file),
            hidden: self.hidden.clone(),
            gone_together: file
                .filter(|f| {
                    let page = self.records.get(f).map(|r| &r.page);
                    page.is_some_and(|page| self.gone_together.pages.contains_key(page))
                        || self.page_removed_at(f).is_some()
                })
                .map(|f| self.new_page(f)),
            other_save,
            notes: planted_faults::fault!(
                "holon-file-sync::a-closed-note-is-given-to-a-job-until-its-close-is-saved",
                planted_faults::fault!(
                    "holon-file-sync::a-note-is-given-to-a-job-only-after-its-save",
                    self.notes_next.clone().into(),
                    self.notes
                        .iter()
                        .filter(|note| self.notes_next.contains(note))
                        .cloned()
                        .collect()
                ),
                self.notes.clone()
            ),
            phase: self.phase(),
            now: self.now,
            first_look,
            came_back,
            came_after_it: file.is_some_and(|f| self.came_after_it(f)),
            stood_beside: false,
            joined: self.joined && file.is_some_and(|f| !self.was_read(f)),
            was_page_for: self.was_page_for(file),
            marked: file.and_then(|f| self.marked.get(f).copied()),
            cut_before: file
                .and_then(|f| self.cut_waits.get(f))
                .filter(|(_, _, since)| ms(self.now.awake) - since >= ends::RETRY_MS)
                .map(|(stamp, hash, _)| (*stamp, *hash)),
            tail_before: file
                .and_then(|f| self.tail_waits.get(f))
                .and_then(|wait| wait.before(ms(self.now.awake))),
            begun: Arc::new(Mutex::new(
                file.and_then(|f| self.begun.get(f).cloned())
                    .unwrap_or_default(),
            )),
            gave_up: Arc::default(),
            applying: Arc::default(),
            opened: Arc::default(),
        };
        self.give_holders(file, own_slot.as_ref(), &mut given);
        given
    }

    /// See [`Given::read_before`].
    fn read_before(&self, file: &FileKey) -> Option<TextRead> {
        let first = self.text_of(ON_DISK, file.as_str(), "before");
        let first = first.filter(|text| !text.is_empty());
        let went = self.text_of(ON_DISK, file.as_str(), "seen").as_deref() == Some("gone");
        (self.texts_read.get(file)?.iter())
            .find(|read| {
                (first.as_ref()).is_none_or(|text| read.seen() == *text)
                    // The job is about the path. A refused text whose file went
                    // needs its copy.
                    && planted_faults::fault!(
                        "holon-file-sync::a-refused-text-that-was-read-is-decided-for-ever",
                        !self.is_refused(file, &read.seen())
                            || planted_faults::fault!(
                                "holon-file-sync::a-refused-text-whose-file-went-is-asked-for-without-end",
                                went,
                                false
                            ),
                        true
                    )
            })
            .cloned()
    }

    /// See [`Given::texts_answered`]. The text of another page still goes
    /// there.
    fn texts_answered(&self, file: &FileKey) -> Vec<Shown> {
        let page = self.records.get(file).map(|r| &r.page);
        (self.texts_read.get(file).into_iter().flatten())
            .filter(|read| read.answered && (read.page.is_none() || read.page.as_ref() == page))
            .map(|read| read.shown.clone())
            .collect()
    }

    /// The memory for a job that can give the file the page that its text
    /// names.
    fn given_for_text(
        &self,
        file: &FileKey,
        input: &Content,
        read_before: Option<TextRead>,
    ) -> Given {
        let read_over = read_before.as_ref().filter(|read| read.over);
        let read_is_over = read_over.is_some();
        let read_is_cut = read_before.as_ref().is_some_and(|read| read.cut);
        // A copy can have the page now: then the path has no record to go on
        // with.
        let of_path = read_over.filter(|read| {
            planted_faults::fault!(
                "holon-file-sync::a-text-of-an-old-home-is-compared-with-the-record-of-its-path",
                read.own,
                true
            )
        });
        let read_record = of_path.and_then(|read| read.record.clone());
        // A text of a file that was never the one of the page has no record.
        let read_at_old_home =
            (read_before.as_ref()).is_some_and(|read| !read.own && read.record.is_some());
        let (read_before, read_page) = read_before.map(|read| (read.shown, read.page)).unzip();
        let mut given = Given {
            read_before,
            read_record,
            read_is_over,
            read_is_cut,
            read_at_old_home,
            ..self.given(Some(file), None)
        };
        // The job is about the page of the text that it takes in.
        let names = match read_page {
            Some(page) => Some(Names::Page(page)),
            None => self.names.get(file).cloned(),
        };
        let look_named = match &names {
            Some(Names::Page(Some(page))) => Some(page.clone()),
            _ => None,
        };
        given.look_without_id = matches!(names, Some(Names::Page(None)));
        if given.record.is_none() && look_named.is_none() {
            let page = self.new_page(file);
            if page != crate::lines::page_of_file(file) {
                given.record = Some(Arc::new(record_of_first_try(file, page, None)));
            }
        }
        // A text without a page id keeps the page of its record.
        let Some(page) = look_named
            .clone()
            .or_else(|| Some(given.record.as_ref()?.page.clone()))
        else {
            planted_faults::fault!(
                "holon-file-sync::a-text-that-was-read-without-an-id-does-not-hear-of-the-files-with-its-lines",
                self.give_holders(Some(file), None, &mut given),
                ()
            );
            return given;
        };
        // A copy waits for the file that it was refused beside, also after the
        // record of that file ended.
        let own = given.record.as_ref().filter(|r| r.page == page);
        let beside = own.and_then(|r| second_home(r));
        let home = self
            .home_of(page.as_str())
            .map(|home| file_key(&home))
            .filter(|home| home != file)
            .or_else(|| beside.cloned());
        let is_refused = |f: &FileKey| self.records.get(f).is_some_and(|r| r.only_refused());
        let other_files = planted_faults::fault!(
            "holon-file-sync::an-untouched-copy-takes-the-page-of-a-file-with-a-new-name",
            (self.shown.get(&page).into_iter().flatten())
                .filter(|f| *f != file && Some(*f) != home.as_ref() && !is_refused(f))
                .cloned()
                .collect(),
            Arc::default()
        );
        let home_was_there = (home.as_ref())
            .and_then(|home| self.text_of(ON_DISK, home.as_str(), "seen"))
            .is_some_and(|seen| seen != "gone");
        let mut given = Given {
            home_was_there,
            no_file: self.no_file.get(&page).cloned(),
            other_files,
            home: home.map(|file| Home {
                record: self.records.get(&file).cloned(),
                file,
            }),
            look_named,
            alone: field(input, "alone") == "1",
            stood_beside: self.stood_beside.contains(&(file.clone(), page.clone())),
            slots: self.slots_of_page(&page).into(),
            // A file with a new name has no record that names its page.
            first_look: given.first_look
                || planted_faults::fault!(
                    "holon-file-sync::a-file-with-a-new-name-is-no-first-look-at-its-page",
                    self.not_compared.contains(&page),
                    false
                ),
            ..given
        };
        planted_faults::fault!(
            "holon-file-sync::a-new-text-of-a-page-does-not-hear-of-the-pastes-of-its-lines",
            self.give_holders(Some(file), None, &mut given),
            {
                let row = given.no_file.take();
                self.give_holders(Some(file), None, &mut given);
                given.no_file = row;
            }
        );
        if given
            .record
            .as_ref()
            .is_some_and(|r| r.being_taken_in.is_some())
        {
            given.new_file_lines = Arc::new(self.new_file_lines(file));
            given.line_files = Arc::new(LineFiles {
                rows: self.holders.clone(),
                records: self.records.clone(),
            });
        }
        given
    }

    /// See [`Given::new_file_lines`]. Nobody waits for a take-in that failed,
    /// or for one of a file that nobody can read.
    fn new_file_lines(&self, own: &FileKey) -> BTreeSet<LineId> {
        let home_went = |page: &PageId| {
            (self.home_of(page.as_str())).is_some_and(|home| {
                home != own.as_str()
                    && self.text_of(ON_DISK, &home, "seen").as_deref() == Some("gone")
            })
        };
        let can_start = |file: &FileKey| {
            planted_faults::fault!(
                "holon-file-sync::a-stopped-take-in-waits-for-a-new-file-that-nobody-can-read",
                !self.placeholders.contains(file) && !self.told.unreadable.contains_key(file),
                true
            )
        };
        (self.shown.iter().filter(|(page, _)| home_went(page)))
            .flat_map(|(_, files)| files)
            .filter(|file| {
                *file != own
                    && !self.records.contains_key(*file)
                    && self.token(WAITED_FILE, file.as_str()).is_none()
                    && can_start(file)
            })
            .filter_map(|file| self.named_in.get(&Holder::OnDisk(file.clone())))
            .flatten()
            .cloned()
            .collect()
    }

    /// The page that a text without an id gets from its path. A file that was
    /// at this path before can have taken a page along, so the next one is new.
    fn new_page(&self, file: &FileKey) -> PageId {
        let mut page = crate::lines::page_of_file(file);
        while planted_faults::fault!(
            "holon-file-sync::a-new-file-at-the-path-of-a-renamed-one-gets-its-page",
            (self.home_of(page.as_str())).is_some_and(|home| home != file.as_str()),
            false
        ) || self.gone_together.pages.contains_key(&page)
            || self.page_removed_at(file) == Some(&page)
            || planted_faults::fault!(
                "holon-file-sync::a-later-file-at-the-path-of-a-removed-page-is-that-page",
                self.taken_off.contains(&page),
                false
            )
            || planted_faults::fault!(
                "holon-file-sync::a-new-file-gets-the-page-that-another-text-names",
                (self.shown.get(&page)).is_some_and(|files| files.iter().any(|f| f != file)),
                false
            )
        {
            page = crate::lines::page_after(file, &page);
        }
        page
    }

    /// The deleted page whose file Holon took off this path before the file
    /// that is there now came. The removal stays open until a listing.
    fn page_removed_at(&self, file: &FileKey) -> Option<&PageId> {
        let record = self.records.get(file)?;
        planted_faults::fault!(
            "holon-file-sync::a-new-file-at-the-path-of-a-removed-page-is-that-page",
            is_removal(record)
                && planted_faults::fault!(
                    "holon-file-sync::a-text-that-lost-its-id-beside-a-removal-is-a-new-page",
                    self.came_after_it(file),
                    true
                ),
            false
        )
        .then_some(&record.page)
    }

    /// The one that came off first at the front.
    fn slots_of_page(&self, page: &PageId) -> Vec<SlotRow> {
        let names = self.slots_of.get(page).into_iter().flatten();
        let mut slots: Vec<SlotRow> = names.map(|name| self.slots[name].clone()).collect();
        slots.sort_by_key(|row| row.came_off.0);
        slots
    }

    /// See [`Given::removed`].
    fn removed(&self) -> BTreeSet<PageId> {
        let synced = |page: &PageId| {
            let home = self.home_of(page.as_str());
            home.and_then(|f| self.records.get(&file_key(&f)))
                .is_some_and(|r| !r.only_refused())
        };
        let pages = self.slots.values().map(|row| &row.page);
        let removed = pages.filter(|page| !synced(page)).cloned().collect();
        planted_faults::fault!(
            "holon-file-sync::a-new-file-does-not-hear-that-its-page-was-removed",
            removed,
            BTreeSet::new()
        )
    }

    /// See [`Given::first_write`].
    fn first_write(&self, file: &FileKey) -> Option<Arc<FileRecord>> {
        if self.records.contains_key(file) {
            return None;
        }
        let opened = self.running.values().find_map(|run| {
            let opened = run.opened.lock().expect("no panic holds it");
            opened.clone().filter(|record| record.file == *file)
        });
        planted_faults::fault!(
            "holon-file-sync::a-take-in-beside-a-first-write-that-hangs-does-not-know-its-text",
            opened,
            None
        )
        .map(|record| {
            Arc::new(FileRecord {
                being_taken_in: self.tried.get(file).copied(),
                ..record
            })
        })
    }

    /// See [`Given::page_saved`].
    fn page_saved(&self, record: &FileRecord) -> Option<Stamp> {
        let same_text_again = || {
            let look = self.token(ON_DISK, record.file.as_str())?;
            let Base::Known { stamp: known, .. } = &record.base else {
                return None;
            };
            if field(&look, "seen") != places::base(&record.base) {
                return None;
            }
            let stamp = places::stamp_of(&field(&look, "stamp"));
            known.is_some_and(|known| known != stamp).then_some(stamp)
        };
        planted_faults::fault!(
            "holon-file-sync::a-slot-job-does-not-know-the-last-look-at-its-page",
            same_text_again(),
            None
        )
        .or(record.saved)
    }

    /// See [`Given::other_save`].
    fn other_save(&self, own: &SlotRow, others: &[SlotRow]) -> Option<i128> {
        let turns = self.slot_turns.get(&own.name).copied().unwrap_or(0);
        if planted_faults::fault!(
            "holon-file-sync::two-slots-that-are-saved-all-the-time-wait-for-ever",
            turns >= ends::SLOT_TURNS,
            false
        ) {
            return None;
        }
        let waits = |row: &SlotRow| {
            let c = self.token(SLOT, &row.name.0)?;
            let seen = field(&c, "seen");
            let news = seen != field(&c, "decided") && !places::no_text(&seen);
            news.then(|| places::modified_ns(&seen))
        };
        others.iter().filter_map(waits).min()
    }

    /// Since the last write; at least since the start when there was none.
    fn was_page_for(&self, file: Option<&FileKey>) -> Duration {
        let since = file
            .and_then(|f| self.records.get(f))
            .and_then(|r| self.num_of(LAST_WRITE, r.page.as_str(), "at"))
            .unwrap_or(self.started);
        let ms = ms(self.now.awake) - since;
        Duration::from_millis(u64::try_from(ms).expect("the awake clock never goes back"))
    }

    /// See [`Given::waited`].
    fn waited(&self, file: Option<&FileKey>) -> Duration {
        let since = file.and_then(|f| self.waits_since.get(f));
        since.map_or(Duration::ZERO, |since| {
            let ms = ms(self.now.awake) - since;
            Duration::from_millis(u64::try_from(ms).expect("the awake clock never goes back"))
        })
    }

    fn phase(&self) -> Phase {
        match self.text_of(PHASE, VAULT, "phase").as_deref() {
            Some("start") => Phase::Start,
            Some("running") => Phase::Running,
            Some("stopping") => Phase::Stopping,
            other => panic!("the phase is {other:?}"),
        }
    }
}

/// The times at which a guard of the row's subject can become true.
fn times_of(place: &str, c: &Content) -> Vec<i64> {
    let at = |name| num(&field(c, name));
    match place {
        LOOK_AGAIN | SETTLES | NEXT_SCAN | STORE_SAVED => vec![at("at")],
        UNSAVED | FOLLOW_OWED | ANSWER if field(c, "pending") == "1" => vec![at("at")],
        PROOF_OWED if !field(c, "at").is_empty() => vec![at("at")],
        // At the second one a copy beside the file that went is told.
        LAST_LEFT => vec![at("at") + PROOF_MS, at("at") + ends::RETRY_MS],
        WAITED_FILE | WAITED_PAGE | WAITED_LOST if !field(c, "until").is_empty() => {
            vec![at("until")]
        }
        RECORD if (c.get("waits_until")).is_some() && !field(c, "waits_until").is_empty() => {
            vec![at("waits_until")]
        }
        HELD if !field(c, "at").is_empty() => {
            vec![at("at") + self::whereis::UNREADABLE_HOLDS_MS]
        }
        LAST_WRITE => vec![at("at") + WRITE_PAUSE_MS],
        SLOT if field(c, "removed") == "0" => vec![
            at("look_at"),
            at("retry_at"),
            at("changed") + SLOT_KEPT_MS,
            at("since") + SLOT_QUIET_MS,
            at("first_diff") + SLOT_LATEST_MS,
            at("tell_at"),
        ],
        _ => Vec::new(),
    }
}

/// The file that took the page with it, while the page is in the store.
fn going(row: &NoFile) -> Option<&FileKey> {
    match &row.why {
        WhyNoFile::Going { at } => Some(at),
        WhyNoFile::GoneWithNews | WhyNoFile::Replaced { .. } => None,
    }
}

/// `None`: the page has a file again, or the store lost it.
/// `unproven`: the file of a replaced page can be at a path that nobody read.
fn no_file_row(page: &PageId, now: Option<&NoFile>, unproven: bool) -> Row {
    let at = now.and_then(going).map_or("", FileKey::as_str);
    let taken = now.and_then(|row| match &row.why {
        WhyNoFile::Replaced { at, .. } => Some(at.as_str()),
        WhyNoFile::GoneWithNews | WhyNoFile::Going { .. } => None,
    });
    let replaced = taken.is_some();
    let c = content([
        ("pending", flag(now.is_some())),
        ("at", at.into()),
        ("replaced", flag(replaced)),
        ("taken", taken.unwrap_or_default().into()),
        ("unproven", flag(replaced && unproven)),
    ]);
    (NO_FILE, page.as_str().to_string(), c)
}

/// The end of a call on a slot, in time or late.
fn slot_free(run: &Running) -> Option<Row> {
    matches!(&*run.transition, LOOK_SLOT | TAKE_SLOT | REMOVE_SLOT)
        .then(|| (SLOT_FREE, run.subject.clone(), Content::new()))
}

/// The record only holds the refusal of a text, and its page is made from the
/// path of the file.
fn path_only(record: &FileRecord) -> bool {
    matches!(record.base, Base::None)
        && record.open_write.is_none()
        && record
            .refusal
            .as_ref()
            .is_some_and(|r| r.saw.is_some() && r.page.is_none())
}

/// No sync had this file yet, but the store can hold `tried`. It has `page`
/// until a text names one.
pub(crate) fn record_of_first_try(
    file: &FileKey,
    page: PageId,
    tried: Option<TakenText>,
) -> FileRecord {
    FileRecord {
        saved: None,
        base_young: false,
        over: BTreeMap::new(),
        file: file.clone(),
        page,
        base: Base::None,
        store: None,
        stored: None,
        base_file: None,
        old_title: None,
        folder: None,
        paired: true,
        format: None,
        being_taken_in: tried,
        open_write: None,
        lines: BTreeMap::new(),
        new_ids: Vec::new(),
        refusal: None,
        home_unread: false,
        waits: Vec::new(),
        owes: BTreeSet::new(),
    }
}

/// What a failure of the effect is about: its file, or the page that has none.
fn about_of(run: &Running) -> crate::notice::About {
    if run.first_write() {
        crate::notice::About::Page(page_id(&run.subject))
    } else {
        crate::notice::About::File(file_key(&run.key))
    }
}

/// What the user is told of this note.
fn note_told(note: &LineNote) -> Option<(&LineId, What)> {
    match note {
        LineNote::PutBack { line, .. } => Some((line, What::PutBack)),
        LineNote::Overruled { line, what } => Some((line, What::Overruled(*what))),
        LineNote::OldTitle { page, title } => Some((page, What::OldTitle(title.clone()))),
        LineNote::Lacking { page, lines, .. } => Some((page, What::LinesStay(lines.clone()))),
        LineNote::MovedTo { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::time::Duration;

    use super::hang::limit_ms;
    use super::*;
    use crate::decide::After;
    use crate::file_port::DiskSeen;
    use crate::file_port::FileChange;
    use crate::file_port::ListError;
    use crate::file_port::Listed;
    use crate::file_port::ListedKind;
    use crate::file_port::Listing;
    use crate::file_port::SlotEnd;
    use crate::file_port::SlotSeen;
    use crate::file_port::UnreadableFolder;
    use crate::job::End;
    use crate::job::JobEnd;
    use crate::notice::Notice;
    use crate::notice::PageOfCopy;
    use crate::types::Shown;
    use crate::types::UnreadPlace;

    mod answers;
    mod at_rest;
    mod gone_slot;
    mod hidden;
    mod joined;
    mod lost_id;
    mod lost_rows;
    mod moves;
    mod not_read;
    mod other_slots;
    mod proof;
    mod queues;
    mod refused;
    mod removal;
    mod settles;
    mod shipped;
    mod told;

    /// [`Hand::event`] says which page the text names.
    fn sees_page(disk: DiskSeen) -> End {
        End::Look { disk, names: None }
    }

    /// Only [`Format::ids_in`]: each word that begins as an id.
    struct Words;

    impl Format for Words {
        fn version(&self) -> crate::format::FormatVersion {
            unreachable!("the net asks for no version")
        }
        fn writes(&self, file: &FileKey) -> bool {
            !file.as_str().ends_with(".cook")
        }
        fn parse(&self, _: &FileKey, text: &str) -> Result<crate::format::Parsed, Reason> {
            let page = text.strip_prefix("page ").ok_or(Reason("no page".into()))?;
            Ok(crate::format::Parsed {
                page: Some(PageId::parse(page).expect("an id")),
                blocks: Vec::new(),
                without_id: BTreeSet::new(),
                seconds: BTreeMap::new(),
            })
        }
        fn render(
            &self,
            _: &FileKey,
            _: &[crate::store_port::StoredBlock],
        ) -> Result<holon_api::Rendered, Reason> {
            unreachable!("the net asks only for ids")
        }
        fn ids_in(&self, text: &str) -> BTreeSet<LineId> {
            // Each word is a line, so each text of these tests names some.
            let words = text.split_whitespace();
            let id = |word: &str| match word.starts_with("block:") {
                true => LineId::parse(word).expect("an id"),
                false => LineId::block(word),
            };
            words.map(id).collect()
        }
        fn follows(&self, _: &FileKey, _: &str) -> crate::format::Follows {
            unreachable!("the net asks only for ids")
        }
        fn is_layout(&self, _: &str) -> bool {
            unreachable!("the net asks only for ids")
        }
        fn page_file(&self, _: &[&str]) -> Result<FileKey, Reason> {
            unreachable!("the net asks only for ids")
        }
        fn collision_key(&self, _: &FileKey) -> String {
            unreachable!("the net asks only for ids")
        }
        fn shipped(&self, _: &PageId) -> Option<Arc<str>> {
            unreachable!("the net asks only for ids")
        }
    }

    fn format() -> &'static dyn Format {
        &Words
    }

    fn at(s: u64) -> Now {
        Now {
            awake: Duration::from_secs(s),
            wall: WallTime(1_000 * i64::try_from(s).expect("fits")),
        }
    }

    // Example, not a PBT: it checks that the executor accepts the net, which
    // has no input space; the behaviour is the tester's property.
    #[test]
    fn an_empty_vault_starts_with_a_listing() {
        let (mut sync, effects) = FileSync::start(Loaded::default(), format(), at(0));
        assert!(
            effects.iter().any(|e| matches!(e.work, Work::Scan { .. })),
            "{effects:?}"
        );
        assert!(sync.step(Event::Due, at(1)).is_empty());
    }

    /// Ends each effect by hand and counts the starts of each kind of work.
    struct Hand {
        sync: FileSync,
        open: Vec<Effect>,
        starts: BTreeMap<String, usize>,
        /// Seconds awake.
        clock: u64,
        /// The last text that was read in each slot.
        slot_texts: BTreeMap<SlotName, Arc<str>>,
        /// Calls that ended since the last event of another kind.
        ended: usize,
    }

    impl Hand {
        fn start(loaded: Loaded) -> Self {
            let (sync, effects) = FileSync::start(loaded, format(), at(0));
            let mut hand = Self {
                sync,
                open: Vec::new(),
                starts: BTreeMap::new(),
                clock: 1,
                slot_texts: BTreeMap::new(),
                ended: 0,
            };
            hand.take(effects);
            hand.lines_named();
            hand
        }

        fn take(&mut self, effects: Vec<Effect>) {
            let (second, effects): (Vec<_>, Vec<_>) = (effects.into_iter())
                .partition(|effect| is_of_second(&self.sync.running[&effect.id]));
            for effect in effects {
                let kind = self.sync.running[&effect.id].transition.to_string();
                *self.starts.entry(kind).or_default() += 1;
                self.open.push(effect);
            }
            for effect in second {
                let end = second_ends(&effect.work);
                self.event(Event::Ended(effect.id, Ended(end)));
            }
        }

        fn event(&mut self, mut event: Event) {
            self.ended = match event {
                Event::Ended(..) => self.ended + 1,
                _ => 0,
            };
            assert!(
                self.ended < 3000 + 100 * self.sync.records.len(),
                "the net does not come to rest\n{}",
                self.table()
            );
            if let Event::Ended(id, Ended(End::Scan(Ok(listing)))) = &mut event
                && let Some(Work::Scan { scope, .. }) =
                    self.sync.running.get(id).map(|run| &run.work)
                && self.sync.records.contains_key(&second_file())
                && match scope {
                    Scope::Vault => true,
                    Scope::Folders(folders) => folders.iter().any(String::is_empty),
                }
            {
                listing.files.push(Listed {
                    file: second_file(),
                    stamp: second_text().stamp,
                    kind: ListedKind::Page,
                });
            }
            self.name_the_page(&mut event);
            if let Event::Ended(id, Ended(End::SlotText(disk))) = &event
                && let Some(text) = crate::decide::shown(disk)
                && let Some(look) = self.sync.running.get(id)
            {
                let slot = SlotName(look.key.clone());
                self.slot_texts.insert(slot, text.text.clone());
            }
            let slots: Vec<SlotName> = self.sync.slots.keys().cloned().collect();
            let effects = self.sync.step(event, at(self.clock));
            for slot in slots.iter().filter(|s| !self.sync.slots.contains_key(s)) {
                self.slot_texts.remove(slot);
            }
            self.take(effects);
            self.lines_named();
        }

        /// The records and slots that name each line, against a count over all.
        fn lines_named(&self) {
            let sync = &self.sync;
            let mut slow: BTreeMap<LineId, BTreeSet<Holder>> = BTreeMap::new();
            let mut names = |holder: Holder, texts: &[&str], ids: Vec<&LineId>| {
                let of_texts = texts.iter().flat_map(|text| Words.ids_in(text));
                for line in of_texts.chain(ids.into_iter().cloned()) {
                    slow.entry(line).or_default().insert(holder.clone());
                }
            };
            let saves = sync.saving.values().chain(sync.pending.values());
            let unsaved = saves.flat_map(|save| &save.changes);
            let unsaved = unsaved.filter_map(|change| match change {
                RecordChange::Record(r) => Some((&r.file, r)),
                _ => None,
            });
            for (file, r) in sync.records.iter().chain(unsaved) {
                let mut texts = Vec::from_iter(text_of(&r.base));
                if let Some(FileChange::New { text, .. } | FileChange::Exchange { text, .. }) =
                    r.open_write.as_ref().map(|open| &open.change)
                {
                    texts.push(text);
                }
                let refused = r.refusal.iter().flat_map(|refusal| &refusal.names);
                let ids = refused.chain(r.lines.keys()).chain([&r.page]);
                names(Holder::Record(file.clone()), &texts, ids.collect());
            }
            let heard = sync.slots_of_pages.lock().expect("no panic");
            let heard = heard
                .values()
                .flatten()
                .map(|(name, row)| (name.clone(), row.clone()));
            assert_eq!(
                heard.collect::<BTreeMap<_, _>>(),
                sync.slots,
                "{}",
                self.table()
            );
            for (name, slot) in &sync.slots {
                let news = self.slot_texts.get(name).map(|text| &**text);
                let news = news.filter(|text| TextHash::of(text) != slot.decided.1);
                let texts: Vec<_> = text_of(&slot.old).into_iter().chain(news).collect();
                names(Holder::Slot(name.clone()), &texts, Vec::new());
            }
            let of_a_look = |row: &Holder| matches!(row, Holder::OnDisk(_));
            let told = sync.holders.iter().filter_map(|(line, rows)| {
                let rows: BTreeSet<_> = rows.iter().filter(|r| !of_a_look(r)).cloned().collect();
                (!rows.is_empty()).then(|| (line.clone(), rows))
            });
            assert_eq!(told.collect::<BTreeMap<_, _>>(), slow, "{}", self.table());
        }

        /// A text of which the test says nothing names the page of its record,
        /// or [`page`].
        fn name_the_page(&self, event: &mut Event) {
            let Event::Ended(id, Ended(end)) = event else {
                return;
            };
            let key = &self.sync.running[id].key;
            let mut records = self.sync.records.values();
            let known = records
                .find(|r| r.file.as_str() == key)
                .map(|r| r.page.clone());
            match end {
                End::Look { disk, names, .. } if crate::decide::shown(disk).is_some() => {
                    names.get_or_insert(Names::Page(Some(known.unwrap_or_else(page))));
                }
                End::Job(end) => {
                    let changes = end.after.iter().flat_map(|a| &a.changes);
                    let new = changes.filter_map(|c| match c {
                        RecordChange::Record(r) => Some(&**r),
                        _ => None,
                    });
                    let new = new.chain(&end.opened).next().map(|r| r.page.clone());
                    let names = Names::Page(Some(new.or(known).unwrap_or_else(page)));
                    let others = end.after.iter().flat_map(|a| &a.seen).map(|(_, disk)| disk);
                    let texts = end.seen.iter().chain(others);
                    let texts = texts.filter_map(crate::decide::shown);
                    for hash in texts.map(|s| TextHash::of(&s.text)).collect::<Vec<_>>() {
                        end.names.entry(hash).or_insert_with(|| names.clone());
                    }
                }
                _ => {}
            }
        }

        fn end(&mut self, kind: &str, end: End) {
            let id = self.open.remove(self.position(kind)).id;
            self.event(Event::Ended(id, Ended(end)));
        }

        fn position(&self, kind: &str) -> usize {
            self.open
                .iter()
                .position(|e| &*self.sync.running[&e.id].transition == kind)
                .unwrap_or_else(|| panic!("no {kind} runs\n{}", self.table()))
        }

        fn running(&self, kind: &str) -> &Running {
            &self.sync.running[&self.open[self.position(kind)].id]
        }

        fn started(&self, kind: &str) -> usize {
            self.starts.get(kind).copied().unwrap_or(0)
        }

        fn table(&self) -> String {
            let tokens = self.sync.exec.tokens();
            let mut out = format!("open {:?}\nstarts {:?}\n", self.open, self.starts);
            for place in self.sync.exec.places().keys().filter(|p| !p.contains('.')) {
                for s in tokens.subjects(place) {
                    out += &format!(
                        "{place}({s:?}) {:?}\n",
                        tokens.token(place, &s).map(|t| t.record())
                    );
                }
            }
            out
        }
    }

    fn file() -> FileKey {
        FileKey::parse("a.org").expect("a path")
    }

    fn page() -> PageId {
        PageId::parse("block:a").expect("an id")
    }

    fn shown(text: &str, n: u64) -> Shown {
        Shown {
            text: text.into(),
            stamp: Stamp {
                modified_ns: n.into(),
                size: 1,
                inode: n,
            },
            young: false,
        }
    }

    fn second_file() -> FileKey {
        file_key("stays.org")
    }

    fn second_text() -> Shown {
        // Without a word: a test counts the lines that it names.
        shown(" ", 99)
    }

    /// With a second known file, so the vault is not empty when the files of
    /// the test go. It never changes: [`Hand`] lists it and answers each call
    /// about it at once.
    fn beside_a_second(loaded: Loaded) -> Loaded {
        let second = FileRecord {
            file: second_file(),
            page: PageId::parse("block:stays").expect("an id"),
            ..record(&second_text())
        };
        let files = loaded.files.into_iter().chain([second]).collect();
        Loaded { files, ..loaded }
    }

    fn is_of_second(run: &Running) -> bool {
        run.key == second_file().as_str() || run.subject == "block:stays"
    }

    fn second_ends(work: &Work) -> End {
        let seen = DiskSeen::Text(second_text());
        match work {
            Work::Look(_) => sees_page(seen),
            Work::Job(_) => End::Job(Box::new(JobEnd {
                seen: Some(seen),
                path: Some(second_file()),
                after: Some(After::default()),
                ..JobEnd::default()
            })),
            other => unreachable!("the second file never changes: {other:?}"),
        }
    }

    fn text_of(base: &Base) -> Option<&str> {
        match base {
            Base::Known { text, .. } => Some(text),
            Base::None | Base::NotKnown(_) => None,
        }
    }

    /// The file of another page, which stays. Without it the file of [`page`]
    /// is the last one, and ALLREADABLE1987 says: "The mark 'all files went' is
    /// set when no file that Holon can read is left, whatever unread or
    /// unreadable places there are".
    fn kept() -> FileRecord {
        FileRecord {
            file: FileKey::parse("k.org").expect("a path"),
            page: PageId::parse("block:k").expect("an id"),
            ..record(&shown("K", 8))
        }
    }

    /// How a call at [`kept`] ends.
    fn end_at_kept(work: &Work) -> Option<End> {
        match work {
            Work::Look(at) if *at == kept().file => Some(End::Look {
                disk: DiskSeen::Text(shown("K", 8)),
                names: Some(Names::Page(Some(kept().page))),
            }),
            Work::Job(Job::TakeIn(at)) if *at == kept().file => Some(saves(&shown("K", 8), kept())),
            Work::Job(Job::WriteOut(of)) if *of == kept().page => Some(waits()),
            _ => None,
        }
    }

    fn beside_kept(scan: End) -> End {
        let End::Scan(Ok(mut listing)) = scan else {
            unreachable!("made by a test")
        };
        listing.files.push(Listed {
            file: kept().file,
            stamp: shown("K", 8).stamp,
            kind: ListedKind::Page,
        });
        End::Scan(Ok(listing))
    }

    fn record(on_disk: &Shown) -> FileRecord {
        FileRecord {
            saved: None,
            base_young: false,
            over: BTreeMap::new(),
            file: file(),
            page: page(),
            base: Base::Known {
                text: on_disk.text.clone(),
                stamp: Some(on_disk.stamp),
            },
            store: None,
            stored: None,
            base_file: None,
            old_title: None,
            folder: None,
            paired: true,
            format: None,
            being_taken_in: None,
            open_write: None,
            lines: BTreeMap::new(),
            new_ids: Vec::new(),
            refusal: None,
            home_unread: false,
            waits: Vec::new(),
            owes: BTreeSet::new(),
        }
    }

    fn page_changed(no: u64) -> Event {
        Event::StoreChanged {
            doc: StoreDoc::Global,
            no: ChangeNo(no),
            pages: vec![page()],
            from_device: false,
        }
    }

    // Example, not a PBT: the order of the ends is the whole input. A job that
    // starts between the rows of the end works on the record of before it.
    #[test]
    fn no_job_starts_between_the_end_of_a_follow_and_the_save_of_its_record() {
        let owing = FileRecord {
            owes: BTreeSet::from([crate::record::Owed::Rows]),
            ..record(&shown("A", 1))
        };
        let mut hand = Hand::start(Loaded {
            files: vec![owing],
            ..Loaded::default()
        });
        hand.end(LOOK, sees_page(DiskSeen::Text(shown("B", 2))));
        hand.end(SCAN, listing(&[&shown("B", 2)]));
        hand.end(FOLLOW, End::Follow(Ok(())));
        assert_eq!(hand.started(TAKE_IN), 0, "{}", hand.table());
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        assert_eq!(hand.started(TAKE_IN), 1, "{}", hand.table());
    }

    fn slot_row(name: &str, came_off: i64) -> SlotRow {
        let decided = shown("B", 2);
        SlotRow {
            name: SlotName(name.into()),
            file: file(),
            page: page(),
            old: Base::Known {
                text: decided.text.clone(),
                stamp: Some(decided.stamp),
            },
            new_ids: Vec::new(),
            decided: (decided.stamp, TextHash::of(&decided.text)),
            came_off: WallTime(came_off),
            changed: None,
            back: Default::default(),
            pasted: Default::default(),
            copies: BTreeSet::new(),
            store: None,
            was_page_for: Duration::ZERO,
            holds: Holds::Own,
            read: None,
        }
    }

    // All cases, not drawn ones: the marks before, and the ways in which the
    // end of a take-in can stay unknown.
    #[test]
    fn a_take_in_without_a_known_end_marks_the_record_with_its_text() {
        let known = |text| Some(TakenText::Known(TextHash::of(text)));
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum How {
            Lost,
            HangsInItsApply,
            HangsBeforeItsApply,
        }
        for before in [None, known("B"), known("C"), Some(TakenText::NotKnown)] {
            for how in [How::Lost, How::HangsInItsApply, How::HangsBeforeItsApply] {
                let loaded = FileRecord {
                    being_taken_in: before,
                    ..record(&shown("A", 1))
                };
                let mut hand = Hand::start(Loaded {
                    files: vec![loaded],
                    ..Loaded::default()
                });
                hand.end(LOOK, sees_page(DiskSeen::Text(shown("B", 2))));
                hand.end(SCAN, listing(&[&shown("B", 2)]));
                let given = hand.open[hand.position(TAKE_IN)]
                    .given
                    .clone()
                    .expect("a job");
                assert_eq!(given.marked, before, "the mark on the disk");
                if how != How::HangsBeforeItsApply {
                    *given.applying.lock().expect("no panic") = known("B");
                }
                if how == How::Lost {
                    hand.end(
                        TAKE_IN,
                        End::Job(Box::new(JobEnd {
                            failed: Some(Reason("no".into())),
                            apply_in_doubt: Some(TextHash::of("B")),
                            ..JobEnd::default()
                        })),
                    );
                } else {
                    hand.clock = 11;
                    hand.event(Event::Due);
                }
                let mark = match before {
                    _ if how == How::HangsBeforeItsApply => before,
                    None => known("B"),
                    Some(_) if before == known("B") => before,
                    Some(_) => Some(TakenText::NotKnown),
                };
                let now = hand.sync.records[&file()].being_taken_in;
                assert_eq!(now, mark, "before {before:?}, {how:?}");
            }
        }
    }

    // Example, not a PBT: all orders of the ends are the whole input.
    #[test]
    fn a_text_that_was_read_is_taken_in_before_what_came_to_its_path() {
        let read = shown("B", 2);
        let other = PageId::parse("block:other").expect("an id");
        let gone = || DiskSeen::Gone(crate::file_port::GoneProof { folder: "".into() });
        for (now, page) in [
            (gone(), None),
            (
                DiskSeen::Text(shown("C", 3)),
                Some(Names::Page(Some(other))),
            ),
            (DiskSeen::Text(shown("C", 3)), Some(Names::Page(None))),
        ] {
            for looks_first in [true, false] {
                let case = format!("{now:?}, {page:?}, the look first: {looks_first}");
                let mut hand = Hand::start(Loaded {
                    files: vec![record(&shown("A", 1))],
                    ..Loaded::default()
                });
                let look = || End::Look {
                    disk: now.clone(),
                    names: page.clone(),
                };
                hand.end(LOOK, sees_page(DiskSeen::Text(read.clone())));
                if looks_first {
                    // No take-in starts before the first listing ended.
                    hand.event(Event::FileTouched(file()));
                    hand.end(LOOK, look());
                }
                hand.end(SCAN, listing(&[&read]));
                let mut taken = false;
                for _ in 0..20 {
                    let Some(effect) = hand.open.first() else {
                        hand.clock += 1;
                        hand.event(Event::Due);
                        continue;
                    };
                    let call = hand.sync.running[&effect.id].transition.to_string();
                    let end = match call.as_str() {
                        LOOK => look(),
                        SCAN | PROVE_SCAN => listing(&[]),
                        SAVE_STORE => End::SaveStore(Ok(ChangeNo(2))),
                        SAVE_RECORDS => End::SaveRecords(Ok(())),
                        TAKE_IN => {
                            let given = effect.given.as_ref().expect("a job");
                            let before = given.read_before.as_ref() == Some(&read);
                            assert_eq!(before, !taken, "{case}");
                            taken = true;
                            let before = takes_in_before(&file(), given, &now, page.as_ref());
                            End::Job(Box::new(before.unwrap_or_else(|| JobEnd {
                                seen: Some(now.clone()),
                                names: shown_names(&now, page.as_ref()),
                                after: Some(After::default()),
                                ..JobEnd::default()
                            })))
                        }
                        PAGE_LOST => {
                            assert!(taken, "{case}: the page goes before its text is taken in");
                            break;
                        }
                        other => panic!("{case}: {other} runs"),
                    };
                    hand.end(&call, end);
                }
                assert!(taken, "{case}\n{}", hand.table());
            }
        }
    }

    // Example, not a PBT: what shows Holon the refused text after its notice is
    // the whole input.
    #[test]
    fn a_refused_text_ends_when_a_look_from_after_its_notice_finds_it() {
        let read = shown("B", 2);
        let gone = || DiskSeen::Gone(crate::file_port::GoneProof { folder: "".into() });
        let all_ends = |hand: &mut Hand, job: &dyn Fn() -> End| {
            for _ in 0..20 {
                let calls =
                    (hand.open.iter()).map(|e| hand.sync.running[&e.id].transition.to_string());
                let Some(call) = calls.into_iter().find(|call| call != SCAN) else {
                    return;
                };
                let end = match call.as_str() {
                    SAVE_STORE => End::SaveStore(Ok(ChangeNo(1))),
                    SAVE_RECORDS => End::SaveRecords(Ok(())),
                    LOOK | PROVE_SCAN => panic!("{call} runs"),
                    _ => job(),
                };
                hand.end(&call, end);
            }
            panic!(
                "jobs without end
{}",
                hand.table()
            );
        };
        let touched = |hand: &mut Hand, disk: DiskSeen| {
            hand.event(Event::FileTouched(file()));
            hand.end(LOOK, sees_page(disk));
        };
        for (case, copied) in [
            ("nothing", true),
            ("a listing from before the notice", true),
            ("a look", false),
            ("a listing", false),
            ("a listing and a look", false),
        ] {
            let mut hand = Hand::start(Loaded {
                files: vec![record(&shown("A", 1))],
                ..Loaded::default()
            });
            hand.end(LOOK, sees_page(DiskSeen::Text(shown("A", 1))));
            hand.end(SCAN, listing(&[&shown("A", 1)]));
            let synced = || saves(&shown("A", 1), record(&shown("A", 1)));
            all_ends(&mut hand, &synced);
            let lists = |hand: &mut Hand| {
                hand.clock += 1000;
                hand.event(Event::Due);
                assert_eq!(&*hand.running(SCAN).transition, SCAN, "{case}");
            };
            if case == "a listing from before the notice" {
                lists(&mut hand);
            }
            touched(&mut hand, DiskSeen::Text(read.clone()));
            let refusal = Some(crate::record::Refusal {
                cause: crate::record::Cause::NoPage(Reason("the store refuses it".into())),
                saw: Some(TextHash::of("B")),
                names: Default::default(),
                page: None,
            });
            let refused = FileRecord {
                refusal,
                ..record(&shown("A", 1))
            };
            let refused = || saves(&read, refused.clone());
            hand.end(TAKE_IN, refused());
            all_ends(&mut hand, &refused);
            assert!(hand.sync.at_rest(), "{case}: {:?}", hand.sync.not_at_rest());
            assert_eq!(hand.sync.notices().len(), 1, "{case}");
            if case.starts_with("a listing and") || case == "a listing" {
                lists(&mut hand);
            }
            if case.starts_with("a listing") {
                hand.end(SCAN, listing(&[&read]));
            }
            if case.ends_with("a look") {
                touched(&mut hand, DiskSeen::Text(read.clone()));
            }
            assert!(hand.sync.at_rest(), "{case}: {:?}", hand.sync.not_at_rest());
            touched(&mut hand, gone());
            let is_waiting = hand.sync.texts_waiting().count() > 0;
            assert_eq!(is_waiting, copied, "{case}\n{}", hand.table());
        }
    }

    /// Ends each call but [`TAKE_IN`] well. The file of [`file`] shows
    /// `on_disk`.
    fn ends_well(hand: &Hand, call: &str, now: &DiskSeen, on_disk: &[&Shown]) -> End {
        match call {
            LOOK => End::Look {
                disk: now.clone(),
                names: None,
            },
            SCAN | PROVE_SCAN => listing(on_disk),
            SAVE_STORE => End::SaveStore(Ok(ChangeNo(2))),
            SAVE_RECORDS => End::SaveRecords(Ok(())),
            other => panic!("{other} runs\n{}", hand.table()),
        }
    }

    // Example, not a PBT: no look beside the job, an older text and a newer one
    // are the whole input.
    #[test]
    fn a_job_brings_back_the_text_that_it_read_only_over_an_older_look() {
        let gone = || DiskSeen::Gone(crate::file_port::GoneProof { folder: "".into() });
        let (first, of_job) = (shown("X", 2), shown("B", 4));
        for (looked, waits) in [
            (None, &of_job),
            (Some(shown("C", 3)), &of_job),
            (Some(shown("D", 5)), &shown("D", 5)),
        ] {
            let mut hand = Hand::start(Loaded {
                files: vec![record(&shown("A", 1))],
                ..Loaded::default()
            });
            hand.end(LOOK, sees_page(DiskSeen::Text(first.clone())));
            hand.end(SCAN, listing(&[&first]));
            hand.position(TAKE_IN);
            for disk in looked.iter().cloned().map(DiskSeen::Text).chain([gone()]) {
                hand.event(Event::FileTouched(file()));
                hand.end(LOOK, sees_page(disk));
            }
            let names = Names::Page(Some(page()));
            let end = JobEnd {
                path: Some(file()),
                seen: Some(gone()),
                reads: vec![(file(), of_job.clone())],
                names: [(TextHash::of(&of_job.text), names)].into(),
                after: Some(After::default()),
                ..JobEnd::default()
            };
            hand.end(TAKE_IN, End::Job(Box::new(end)));
            let mut taken = None;
            for _ in 0..20 {
                let Some(effect) = hand.open.first() else {
                    hand.clock += 1;
                    hand.event(Event::Due);
                    continue;
                };
                let call = hand.sync.running[&effect.id].transition.to_string();
                if call == TAKE_IN {
                    taken = effect.given.as_ref().expect("a job").read_before.clone();
                    break;
                }
                let end = ends_well(&hand, &call, &gone(), &[]);
                hand.end(&call, end);
            }
            assert_eq!(taken.as_ref(), Some(waits), "{looked:?}\n{}", hand.table());
        }
    }

    // All cases, not a PBT: what the job saw and what the look read is the
    // whole input.
    #[test]
    fn a_look_beside_a_job_keeps_the_text_of_a_person_that_no_job_read() {
        let gone = || DiskSeen::Gone(crate::file_port::GoneProof { folder: "".into() });
        let saw = shown("X", 5);
        let same_step = Shown {
            text: "B".into(),
            ..saw.clone()
        };
        for (looked, waits) in [
            (shown("B", 6), true),
            (same_step, true),
            (saw.clone(), false),
            (shown("C", 4), false),
        ] {
            let mut hand = Hand::start(Loaded {
                files: vec![record(&shown("A", 1))],
                ..Loaded::default()
            });
            hand.end(LOOK, sees_page(DiskSeen::Text(shown("W", 3))));
            hand.end(SCAN, listing(&[&shown("W", 3)]));
            hand.position(TAKE_IN);
            hand.event(Event::FileTouched(file()));
            hand.position(LOOK);
            let taken = JobEnd {
                path: Some(file()),
                seen: Some(DiskSeen::Text(saw.clone())),
                after: Some(After {
                    changes: vec![RecordChange::Record(Arc::new(record(&saw)))],
                    ..After::default()
                }),
                ..JobEnd::default()
            };
            hand.end(TAKE_IN, End::Job(Box::new(taken)));
            hand.end(LOOK, sees_page(DiskSeen::Text(looked.clone())));
            // The file goes before the next look.
            let mut read = None;
            for _ in 0..20 {
                let Some(effect) = hand.open.first() else {
                    hand.clock += 1;
                    hand.event(Event::Due);
                    continue;
                };
                let call = hand.sync.running[&effect.id].transition.to_string();
                if call == TAKE_IN {
                    read = effect.given.as_ref().expect("a job").read_before.clone();
                    break;
                }
                let end = match &*call {
                    WRITE_OUT => End::Job(Box::new(JobEnd {
                        path: Some(file()),
                        seen: Some(gone()),
                        after: Some(After::default()),
                        ..JobEnd::default()
                    })),
                    LOOK | SCAN | PROVE_SCAN | SAVE_STORE | SAVE_RECORDS => {
                        ends_well(&hand, &call, &gone(), &[])
                    }
                    _ => break,
                };
                hand.end(&call, end);
            }
            let expected = waits.then_some(&looked);
            assert_eq!(read.as_ref(), expected, "{looked:?}\n{}", hand.table());
        }
    }

    // All cases, not a PBT: whether the listing read a newer text than the look
    // beside it, and whether the file went since, is the whole input.
    #[test]
    fn a_listing_beside_a_look_keeps_only_a_newer_text_of_a_person() {
        let looked = shown("W", 3);
        for (listed, went, waits) in [
            (shown("B", 6), false, "B"),
            (shown("B", 6), true, "B"),
            (shown("V", 2), false, "W"),
            (shown("V", 2), true, "W"),
        ] {
            let mut hand = Hand::start(Loaded {
                files: vec![record(&shown("A", 1))],
                ..Loaded::default()
            });
            hand.end(LOOK, sees_page(DiskSeen::Text(looked.clone())));
            let mut scan = listing(&[&listed]);
            if let End::Scan(Ok(listing)) = &mut scan {
                let read = (file(), DiskSeen::Text(listed.clone()));
                match went {
                    true => listing.went = vec![read],
                    false => listing.texts = [read].into(),
                }
            }
            hand.end(SCAN, scan);
            let texts = hand.sync.texts_read[&file()].iter();
            let texts = Vec::from_iter(texts.map(|read| &*read.shown.text));
            assert_eq!(texts, [waits], "{listed:?}\n{}", hand.table());
        }
    }

    // All cases, not a PBT: who saved the text that a look finds in the place
    // of a broken one, and when, is the whole input.
    #[test]
    fn a_broken_text_ends_only_when_a_person_saved_a_newer_one_over_it() {
        let written = shown("CC", 5);
        let other = Names::Page(Some(PageId::parse("block:b").expect("an id")));
        for (now, names, waits) in [
            (shown("T", 6), other.clone(), false),
            (shown("T", 2), other, true),
            (written.clone(), Names::Page(Some(page())), true),
            // The first part of the last sync: this look adds no text.
            (shown("C", 6), Names::Damaged(BTreeSet::new()), false),
        ] {
            let mut hand = Hand::start(Loaded {
                files: vec![record(&written)],
                ..Loaded::default()
            });
            let look = |hand: &mut Hand, disk: &Shown, names| {
                let disk = DiskSeen::Text(disk.clone());
                hand.end(
                    LOOK,
                    End::Look {
                        disk,
                        names: Some(names),
                    },
                );
            };
            look(&mut hand, &shown("D", 3), Names::Damaged(BTreeSet::new()));
            hand.end(SCAN, listing(&[&shown("D", 3)]));
            hand.event(Event::FileTouched(file()));
            look(&mut hand, &now, names);
            let texts = hand.sync.texts_read.get(&file()).into_iter().flatten();
            let broken = texts.filter(|read| &*read.shown.text == "D").count();
            assert_eq!(broken == 1, waits, "{now:?}\n{}", hand.table());
        }
    }

    // Example, not a PBT: one order of the ends is the whole input.
    #[test]
    fn a_look_beside_a_write_adds_no_text_that_the_write_took_off() {
        let (old, written) = (shown("A", 1), shown("C", 3));
        let mut hand = Hand::start(Loaded {
            files: vec![record(&old)],
            ..Loaded::default()
        });
        hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
        hand.end(SCAN, listing(&[&old]));
        hand.position(WRITE_OUT);
        hand.event(Event::FileTouched(file()));
        hand.position(LOOK);
        let opened = FileRecord {
            open_write: Some(crate::record::OpenWrite {
                change: FileChange::Exchange {
                    path: file(),
                    expect: old.clone(),
                    text: written.text.clone(),
                },
                lines: BTreeSet::new(),
                slot: SlotName(".holon/slots/1".into()),
            }),
            ..record(&old)
        };
        let opened_slot = row_of_open_write(&opened, at(1), &Words);
        let end = JobEnd {
            opened: Some(opened),
            opened_slot,
            came_off: Some(old.clone()),
            path: Some(file()),
            seen: Some(DiskSeen::Text(written.clone())),
            after: Some(After {
                changes: vec![RecordChange::Record(Arc::new(record(&written)))],
                ..After::default()
            }),
            ..JobEnd::default()
        };
        hand.end(WRITE_OUT, End::Job(Box::new(end)));
        // From here the record has the written text as the last sync.
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        hand.end(LOOK, sees_page(DiskSeen::Text(old)));
        assert_eq!(hand.sync.texts_waiting().count(), 0, "{}", hand.table());
    }

    // Example, not a PBT: one order of the ends is the whole input. The end is
    // the one of a late write whose record was dropped.
    #[test]
    fn a_broken_text_ends_with_the_write_whose_text_stands_in_its_place() {
        let (old, broken, written) = (shown("A", 1), shown("D", 3), shown("C", 5));
        let mut hand = Hand::start(Loaded {
            files: vec![record(&old)],
            ..Loaded::default()
        });
        hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
        hand.end(SCAN, listing(&[&old]));
        *hand.running(WRITE_OUT).opened.lock().expect("no panic") = Some(FileRecord {
            open_write: Some(crate::record::OpenWrite {
                change: FileChange::Exchange {
                    path: file(),
                    expect: old.clone(),
                    text: written.text.clone(),
                },
                lines: BTreeSet::new(),
                slot: SlotName(".holon/slots/1".into()),
            }),
            ..record(&old)
        });
        let sees = [
            (broken, Names::Damaged(BTreeSet::new())),
            (written, Names::Page(Some(page()))),
        ];
        for (text, names) in sees {
            hand.event(Event::FileTouched(file()));
            let disk = DiskSeen::Text(text);
            hand.end(
                LOOK,
                End::Look {
                    disk,
                    names: Some(names),
                },
            );
        }
        let waits = |hand: &Hand| {
            let texts = hand.sync.texts_read.get(&file()).into_iter().flatten();
            texts.filter(|read| &*read.shown.text == "D").count()
        };
        assert_eq!(waits(&hand), 1, "{}", hand.table());
        hand.end(WRITE_OUT, End::Job(Box::default()));
        assert_eq!(waits(&hand), 0, "{}", hand.table());
    }

    // All pairs, not a PBT: what the look and the job saw is the whole input.
    #[test]
    fn a_look_beside_a_job_that_read_the_same_file_stands_until_a_new_look() {
        let other = file_key("b.org");
        let other_page = PageId::parse("block:b").expect("an id");
        let disks = [
            DiskSeen::Text(shown("D", 4)),
            DiskSeen::Text(shown("E", 5)),
            DiskSeen::Gone(crate::file_port::GoneProof { folder: "".into() }),
        ];
        for (l, looked) in disks.iter().enumerate() {
            for (j, of_job) in disks.iter().enumerate() {
                let mut hand = Hand::start(beside_a_second(Loaded {
                    files: vec![
                        record(&shown("A", 1)),
                        FileRecord {
                            file: other.clone(),
                            page: other_page.clone(),
                            ..record(&shown("D", 4))
                        },
                    ],
                    ..Loaded::default()
                }));
                for _ in 0..2 {
                    let text = match hand.running(LOOK).key == other.as_str() {
                        true => shown("D", 4),
                        false => shown("X", 2),
                    };
                    hand.end(LOOK, sees_page(DiskSeen::Text(text)));
                }
                let mut scan = listing(&[&shown("X", 2)]);
                if let End::Scan(Ok(listing)) = &mut scan {
                    listing.files.push(Listed {
                        file: other.clone(),
                        stamp: shown("D", 4).stamp,
                        kind: ListedKind::Page,
                    });
                }
                hand.end(SCAN, scan);
                // Writes and take-ins of the start go in turns.
                let checked = JobEnd {
                    path: Some(other.clone()),
                    seen: Some(DiskSeen::Text(shown("D", 4))),
                    after: Some(After::default()),
                    ..JobEnd::default()
                };
                hand.end(WRITE_OUT, End::Job(Box::new(checked)));
                assert_eq!(hand.running(TAKE_IN).key, file().as_str());
                hand.event(Event::FileTouched(other.clone()));
                assert_eq!(hand.running(LOOK).key, other.as_str());
                hand.end(LOOK, sees_page(looked.clone()));
                let seen = |hand: &Hand| hand.sync.text_of(ON_DISK, other.as_str(), "seen");
                let (row, looks) = (seen(&hand), hand.started(LOOK));
                let names = Names::Page(Some(other_page.clone()));
                let end = JobEnd {
                    path: Some(file()),
                    seen: Some(DiskSeen::Text(shown("X", 2))),
                    names: shown_names(of_job, Some(&names)),
                    after: Some(After {
                        seen: vec![(other.clone(), of_job.clone())],
                        ..After::default()
                    }),
                    ..JobEnd::default()
                };
                hand.end(TAKE_IN, End::Job(Box::new(end)));
                let again = usize::from(l != j);
                assert_eq!(
                    (seen(&hand), hand.started(LOOK) - looks),
                    (row, again),
                    "the look saw {looked:?}, the job {of_job:?}\n{}",
                    hand.table()
                );
            }
        }
    }

    // Example, not a PBT: one order of the ends is the whole input.
    #[test]
    fn a_text_without_an_id_that_only_a_job_read_waits_for_a_listing() {
        let new = file_key("new.org");
        let read = shown("N", 3);
        let gone = || DiskSeen::Gone(crate::file_port::GoneProof { folder: "".into() });
        let first = shown("X", 2);
        let on_disk = DiskSeen::Text(first.clone());
        let mut hand = Hand::start(Loaded {
            files: vec![record(&shown("A", 1))],
            ..Loaded::default()
        });
        hand.end(LOOK, sees_page(on_disk.clone()));
        hand.end(SCAN, listing(&[&first]));
        hand.position(TAKE_IN);
        hand.event(Event::FileTouched(new.clone()));
        hand.end(LOOK, sees_page(gone()));
        let end = JobEnd {
            path: Some(file()),
            seen: Some(on_disk.clone()),
            reads: vec![(new.clone(), read.clone())],
            names: [
                (TextHash::of(&read.text), Names::Page(None)),
                (TextHash::of(&first.text), Names::Page(Some(page()))),
            ]
            .into(),
            after: Some(After {
                changes: vec![RecordChange::Record(Arc::new(record(&first)))],
                ..After::default()
            }),
            ..JobEnd::default()
        };
        hand.end(TAKE_IN, End::Job(Box::new(end)));
        let mut listed = false;
        for _ in 0..40 {
            let is_take_in = |e: &&Effect| &*hand.sync.running[&e.id].transition == TAKE_IN;
            let Some(effect) = hand.open.iter().find(is_take_in).or(hand.open.first()) else {
                hand.clock += 1;
                hand.event(Event::Due);
                continue;
            };
            let run = &hand.sync.running[&effect.id];
            let (call, key) = (run.transition.to_string(), run.key.clone());
            if call == TAKE_IN {
                assert_eq!(key, new.as_str(), "{}", hand.table());
                let given = effect.given.as_ref().expect("a job");
                assert_eq!(given.read_before.as_ref(), Some(&read));
                assert!(listed, "no listing looked for the file\n{}", hand.table());
                return;
            }
            let now = if key == new.as_str() {
                gone()
            } else {
                on_disk.clone()
            };
            let end = match call.as_str() {
                WRITE_OUT => End::Job(Box::new(JobEnd {
                    after: Some(After::default()),
                    ..JobEnd::default()
                })),
                _ => ends_well(&hand, &call, &now, &[&first]),
            };
            hand.end(&call, end);
            // Another listing can miss a file in the middle of a rename.
            listed |= call == PROVE_SCAN;
        }
        panic!("the text waits for ever\n{}", hand.table());
    }

    /// As the core: a take-in decides the text from before when the path does
    /// not show its page any more ([`Given::read_before`]).
    fn takes_in_before(
        file: &FileKey,
        given: &Given,
        now: &DiskSeen,
        names: Option<&Names>,
    ) -> Option<JobEnd> {
        let read = given.read_before.as_ref()?;
        let named = given.look_named.as_ref();
        let of_record = given.record.as_ref().map(|old| &old.page);
        let page =
            (named.or(of_record).cloned()).unwrap_or_else(|| crate::lines::page_of_file(file));
        let other = match now {
            DiskSeen::Gone(_) => true,
            DiskSeen::Text(now) => {
                given.read_is_over
                    && ((given
                        .record
                        .as_deref()
                        .and_then(FileRecord::written_by_holon))
                        == Some(now.stamp)
                        || !now.ends(read))
                    || matches!(names, Some(Names::Page(now_named))
                        if now_named.as_ref() != named || named.is_none() && now.text != read.text)
            }
            _ => false,
        };
        let taken = || FileRecord {
            file: file.clone(),
            page: page.clone(),
            owes: (given.record.iter())
                .filter(|old| old.page == page)
                .flat_map(|old| old.owes.clone())
                .collect(),
            ..match (&given.read_record, &given.record) {
                (Some(_), Some(now)) => FileRecord::clone(now),
                _ => record(read),
            }
        };
        other.then(|| JobEnd {
            path: Some(file.clone()),
            seen: Some(now.clone()),
            read_before: Some(TextHash::of(&read.text)),
            names: shown_names(now, names),
            after: Some(After {
                changes: vec![RecordChange::Record(Arc::new(taken()))],
                ..After::default()
            }),
            ..JobEnd::default()
        })
    }

    /// The take-in of a text from before of a damaged page without a record:
    /// the file is gone, so the text stays in a kept copy.
    fn keeps_copy(read: &Shown) -> End {
        End::Job(Box::new(JobEnd {
            seen: Some(DiskSeen::Gone(crate::file_port::GoneProof {
                folder: String::new(),
            })),
            read_before: Some(TextHash::of(&read.text)),
            kept: vec![KeptRow {
                why: None,
                at: file_key("kept.org"),
                lost: Vec::new(),
                may_be_in: None,
                saved: WallTime(1),
                dismissed: false,
            }],
            after: Some(After::default()),
            ..JobEnd::default()
        }))
    }

    fn shown_names(disk: &DiskSeen, names: Option<&Names>) -> BTreeMap<TextHash, Names> {
        let text = crate::decide::shown(disk);
        let named = text.zip(names);
        BTreeMap::from_iter(named.map(|(s, names)| (TextHash::of(&s.text), names.clone())))
    }

    // Example, not a PBT: the order of three names against their times is the
    // whole input.
    #[test]
    fn a_job_gets_the_other_slots_of_its_page_the_oldest_first() {
        let rows = [slot_row("s1", 30), slot_row("s2", 10), slot_row("s3", 20)];
        let hand = Hand::start(Loaded {
            files: vec![record(&shown("A", 1))],
            slots: rows.to_vec(),
            ..Loaded::default()
        });
        let names = |slot| {
            let given = hand.sync.given(Some(&file()), slot);
            given
                .slots
                .iter()
                .map(|row| row.name.0.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(None), ["s2", "s3", "s1"]);
        assert_eq!(names(Some(rows[2].clone())), ["s2", "s1"]);
    }

    // All cases, not drawn ones: whose record stands, and at which path. The
    // planted fault of a slot of a renamed file is red here.
    #[test]
    fn a_slot_job_gets_only_the_record_of_its_page() {
        let new_file = FileKey::parse("new.org").expect("a path");
        let own = record(&shown("A", 1));
        let at_other_path = FileRecord {
            file: FileKey::parse("moved.org").expect("a path"),
            ..own.clone()
        };
        let of_other_page = FileRecord {
            page: PageId::parse("block:b").expect("an id"),
            ..own.clone()
        };
        let refused = FileRecord {
            base: Base::None,
            ..own.clone()
        };
        for (case, record, given_to_slot, removed) in [
            ("none", None, false, true),
            ("own", Some(own), true, false),
            ("at another path", Some(at_other_path), true, false),
            ("of another page", Some(of_other_page), false, true),
            ("only refused", Some(refused), false, true),
        ] {
            let row = slot_row("s1", 10);
            let hand = Hand::start(Loaded {
                files: Vec::from_iter(record),
                slots: vec![row.clone()],
                ..Loaded::default()
            });
            let of_slot = hand.sync.file_of_slot(&row);
            let slot_job = hand.sync.given(Some(&of_slot), Some(row));
            assert_eq!(slot_job.record.is_some(), given_to_slot, "{case}");
            let take_in = hand.sync.given(Some(&new_file), None);
            assert_eq!(take_in.removed.contains(&page()), removed, "{case}");
        }
    }

    // Example, not a PBT: the moment before and at the limit are the whole
    // input.
    #[test]
    fn a_job_hears_that_its_time_limit_passed() {
        let mut hand = Hand::start(Loaded {
            files: vec![record(&shown("A", 1))],
            ..Loaded::default()
        });
        hand.end(LOOK, sees_page(DiskSeen::Text(shown("B", 2))));
        hand.end(SCAN, listing(&[&shown("B", 2)]));
        let gave_up = hand.open[hand.position(TAKE_IN)]
            .given
            .as_ref()
            .expect("a job")
            .gave_up
            .clone();
        let limit = u64::try_from(limit_ms(&hand.running(TAKE_IN).work) / 1_000).expect("fits");
        hand.clock = limit;
        hand.event(Event::Due);
        assert!(!gave_up.load(std::sync::atomic::Ordering::SeqCst));
        hand.clock = limit + 1;
        hand.event(Event::Due);
        assert!(gave_up.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// The user emptied the file, Holon changed the page, and an answer to the
    /// refusal runs.
    fn answered() -> (Hand, FileRecord) {
        answered_about("")
    }

    /// The file shows `on_disk` at stamp 2, and the user answered its refusal.
    fn answered_about(on_disk: &str) -> (Hand, FileRecord) {
        let refused = FileRecord {
            refusal: Some(crate::record::Refusal {
                cause: crate::record::Cause::Emptied,
                saw: Some(TextHash::of(on_disk)),
                names: Default::default(),
                page: None,
            }),
            ..record(&shown("A", 1))
        };
        let mut hand = Hand::start(Loaded {
            files: vec![refused.clone()],
            ..Loaded::default()
        });
        hand.end(LOOK, sees_page(DiskSeen::Text(shown(on_disk, 2))));
        let listed = Listed {
            file: file(),
            stamp: shown(on_disk, 2).stamp,
            kind: ListedKind::Page,
        };
        hand.end(
            SCAN,
            End::Scan(Ok(Listing {
                files: vec![listed],
                still: true,
                ..Listing::default()
            })),
        );
        hand.event(page_changed(1));
        hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
        hand.end(
            TAKE_IN,
            End::Job(Box::new(JobEnd {
                seen: Some(DiskSeen::Text(shown(on_disk, 2))),
                after: Some(After {
                    changes: vec![RecordChange::Record(Arc::new(refused.clone()))],
                    ..After::default()
                }),
                ..JobEnd::default()
            })),
        );
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        hand.event(Event::Answer(
            Asked::File(file()),
            Answer {
                choice: crate::notice::Choice::RewriteFromStore,
                saw: crate::notice::Versions {
                    file: Some(TextHash::of(on_disk)),
                    page: None,
                },
                by: crate::notice::By::User,
            },
        ));
        (hand, refused)
    }

    // Example, not a PBT: two states of one field are the whole input.
    #[test]
    fn a_rewrite_is_offered_only_for_a_page_that_the_store_has() {
        let choices = |page| {
            let refused = FileRecord {
                refusal: Some(crate::record::Refusal {
                    cause: crate::record::Cause::NoPage(crate::types::Reason("no page".into())),
                    saw: Some(TextHash::of("B")),
                    names: Default::default(),
                    page,
                }),
                ..record(&shown("A", 1))
            };
            let mut hand = Hand::start(Loaded {
                files: vec![refused],
                ..Loaded::default()
            });
            // A loaded refusal is told only after a look at its file.
            hand.end(LOOK, sees_page(DiskSeen::Text(shown("B", 2))));
            let notices = hand.sync.notices();
            let refusal = notices
                .iter()
                .find(|n| matches!(n.what, crate::notice::What::Refused(_)));
            refusal
                .expect("the refusal is told")
                .question
                .as_ref()
                .map(|q| q.choices.clone())
        };
        assert_eq!(choices(None), None);
        assert_eq!(
            choices(Some(TextHash::of("A"))),
            Some(vec![crate::notice::Choice::RewriteFromStore])
        );
    }

    // Example, not a PBT: only the net knows the number of the page.
    #[test]
    fn a_late_answer_renews_the_refusal_for_the_page_of_its_start() {
        let (mut hand, refused) = answered();
        hand.event(page_changed(2));
        hand.end(
            GIVE_ANSWER,
            End::Job(Box::new(JobEnd {
                seen: Some(DiskSeen::Text(shown("", 2))),
                after: Some(After {
                    changes: vec![RecordChange::Record(Arc::new(refused))],
                    ..After::default()
                }),
                ..JobEnd::default()
            })),
        );
        hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(2))));
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        assert_eq!(hand.sync.num_of(PAGE_NOW, page().as_str(), "no"), Some(3));
        assert_eq!(
            hand.sync.num_of(RECORD, "a.org", "refused_page"),
            Some(2),
            "{}",
            hand.table()
        );
        assert_eq!(
            hand.started(TAKE_IN),
            2,
            "the page of now is decided too\n{}",
            hand.table()
        );
    }

    // Example, not a PBT: whether the page changes during the job is the whole
    // input.
    #[test]
    fn an_answer_that_meets_a_damaged_page_ends_and_the_question_stands_again() {
        let asks = |hand: &Hand| {
            hand.sync
                .notices()
                .iter()
                .filter(|n| n.question.is_some())
                .count()
        };
        for changes in [false, true] {
            let (mut hand, _) = answered();
            if changes {
                hand.event(page_changed(2));
            }
            let before = [TAKE_IN, WRITE_OUT].map(|kind| hand.started(kind));
            for _ in 0..60 {
                while let Some(effect) = hand.open.first() {
                    let call = hand.sync.running[&effect.id].transition.to_string();
                    let job = |after, failed: Option<&str>| {
                        End::Job(Box::new(JobEnd {
                            page_seen: Some(crate::job::PageSeen {
                                page: page(),
                                absent: false,
                                damaged: Some((
                                    LineId::parse("block:l").expect("an id"),
                                    Reason("bad".into()),
                                )),
                            }),
                            seen: Some(DiskSeen::Text(shown("", 2))),
                            after,
                            failed: failed.map(|why| Reason(why.into())),
                            ..JobEnd::default()
                        }))
                    };
                    let end = match call.as_str() {
                        SCAN => listing(&[&shown("", 2)]),
                        LOOK => sees_page(DiskSeen::Text(shown("", 2))),
                        SAVE_STORE => End::SaveStore(Ok(ChangeNo(2))),
                        SAVE_RECORDS => End::SaveRecords(Ok(())),
                        GIVE_ANSWER => job(None, Some("the answer cannot be carried out now")),
                        TAKE_IN | WRITE_OUT => job(Some(After::default()), None),
                        other => panic!("{other} runs"),
                    };
                    hand.end(&call, end);
                }
                hand.clock += 1;
                hand.event(Event::Due);
            }
            assert_eq!(hand.started(GIVE_ANSWER), 1, "{}", hand.table());
            for (kind, before) in [TAKE_IN, WRITE_OUT].into_iter().zip(before) {
                assert!(hand.started(kind) <= before + 1, "{kind}\n{}", hand.table());
            }
            assert_eq!(hand.sync.not_at_rest(), None);
            let notices = hand.sync.notices();
            assert_eq!(asks(&hand), 1, "{notices:?}");
            assert!(
                notices
                    .iter()
                    .any(|n| matches!(n.about, crate::notice::About::Line(_))),
                "{notices:?}"
            );
            assert_eq!(notices.len(), 2, "{notices:?}");
        }
    }

    // Example, not a PBT: what the answer reads first, the text that stays on
    // the disk and an edit in Holon are the whole input.
    #[test]
    fn a_save_during_an_answer_is_decided_by_a_take_in_and_the_answer_ends() {
        let cases = [
            ("a: the refused text comes back", "X", "C", false, false),
            ("b: another text stays", "X", "B", false, false),
            ("c: empty, then the refused text", "", "C", false, false),
            (
                "d: an edit in Holon while the refused text stays",
                "C",
                "C",
                true,
                false,
            ),
            // The core ends the refusal in the take-in of the last sync; the
            // answer then goes.
            (
                "e: the file shows the last sync and half a letter",
                "A",
                "A",
                false,
                true,
            ),
            ("f: the last sync comes back whole", "A", "A", false, false),
        ];
        for (name, first, stays, edit, cut) in cases {
            let (mut hand, mut record) = answered_about("C");
            let answered = record.refusal.clone().expect("a refusal");
            let other = crate::record::Refusal {
                cause: crate::record::Cause::NoPage(Reason("no page".into())),
                saw: Some(TextHash::of(stays)),
                page: Some(TextHash::of("page")),
                names: Default::default(),
            };
            // Without a save the stamp stays the one of the refused text.
            let stamp = if edit { 2 } else { 3 };
            let last_sync = stays == "A";
            let stays = shown(stays, stamp);
            let disk = |seen: &Shown| {
                if cut {
                    DiskSeen::CutInLetter(seen.clone())
                } else {
                    DiskSeen::Text(seen.clone())
                }
            };
            let fails = |seen: &Shown, why: &str| {
                End::Job(Box::new(JobEnd {
                    seen: Some(disk(seen)),
                    failed: Some(Reason(why.into())),
                    ..JobEnd::default()
                }))
            };
            let cannot = "the answer cannot be carried out now";
            let why = if edit {
                "the store does not answer"
            } else {
                cannot
            };
            let before = hand.started(TAKE_IN);
            hand.end(GIVE_ANSWER, fails(&shown(first, stamp), why));
            if edit {
                hand.event(page_changed(2));
            } else {
                hand.event(Event::FileTouched(file()));
            }
            let mut held_back = true;
            let mut jobs = 0;
            for _ in 0..60 {
                while let Some(effect) = hand.open.first() {
                    jobs += 1;
                    assert!(jobs <= 50, "jobs without end: {name}\n{}", hand.table());
                    let call = hand.sync.running[&effect.id].transition.to_string();
                    let job = |changes: Vec<RecordChange>| {
                        End::Job(Box::new(JobEnd {
                            seen: Some(disk(&stays)),
                            after: Some(After {
                                changes,
                                ..After::default()
                            }),
                            ..JobEnd::default()
                        }))
                    };
                    let asked = !edit && record.refusal.as_ref() == Some(&answered);
                    let refused_text = &*stays.text == "C";
                    let end = match call.as_str() {
                        SCAN => listing(&[&stays]),
                        LOOK => sees_page(disk(&stays)),
                        SAVE_STORE => End::SaveStore(Ok(ChangeNo(2))),
                        SAVE_RECORDS => End::SaveRecords(Ok(())),
                        // After the answer took effect the file shows its page.
                        TAKE_IN if record.refusal.is_none() => job(Vec::new()),
                        TAKE_IN => {
                            held_back &= !edit || hand.started(GIVE_ANSWER) >= 2;
                            if last_sync {
                                record.refusal = None;
                            } else if !refused_text {
                                record.refusal = Some(other.clone());
                            }
                            job(vec![RecordChange::Record(Arc::new(record.clone()))])
                        }
                        GIVE_ANSWER if asked && refused_text => {
                            record.refusal = None;
                            record.base = Base::Known {
                                text: stays.text.clone(),
                                stamp: Some(stays.stamp),
                            };
                            job(vec![RecordChange::Record(Arc::new(record.clone()))])
                        }
                        GIVE_ANSWER if asked => fails(&stays, cannot),
                        GIVE_ANSWER | WRITE_OUT => job(Vec::new()),
                        kind => panic!("{kind} runs"),
                    };
                    hand.end(&call, end);
                }
                hand.clock += 1;
                hand.event(Event::Due);
            }
            let case = format!("{name}\n{}", hand.table());
            if &*stays.text != "C" {
                assert!(hand.started(TAKE_IN) > before, "{case}");
            }
            assert!(held_back, "the take-in ran before the answer ended: {case}");
            if last_sync {
                assert_eq!(hand.started(TAKE_IN), before + 1, "{case}");
            }
            assert!(hand.started(GIVE_ANSWER) <= 3, "{case}");
            assert_eq!(hand.sync.not_at_rest(), None, "{case}");
            let questions: Vec<_> = (hand.sync.notices().into_iter())
                .filter(|n| n.question.is_some())
                .map(|n| n.what)
                .collect();
            let asks_now: Vec<_> = match (&*stays.text == "C", edit) {
                _ if last_sync => Vec::new(),
                (true, false) => Vec::new(),
                (true, true) => vec![crate::notice::What::Refused(answered.cause.clone())],
                (false, _) => vec![crate::notice::What::Refused(other.cause.clone())],
            };
            assert_eq!(questions, asks_now, "{case}");
        }
    }

    // Example, not a PBT: the times between the tries are the whole input.
    #[test]
    fn a_change_of_a_text_ends_the_wait_of_an_answer_at_once() {
        let (mut hand, _) = answered();
        let fails = |hand: &mut Hand, text: &str, n: u64| {
            hand.end(
                GIVE_ANSWER,
                End::Job(Box::new(JobEnd {
                    seen: Some(DiskSeen::Text(shown(text, n))),
                    failed: Some(crate::types::Reason("the store does not answer".into())),
                    ..JobEnd::default()
                })),
            );
        };
        fails(&mut hand, "", 2);
        hand.clock = 2;
        hand.event(Event::FileTouched(file()));
        hand.end(LOOK, sees_page(DiskSeen::Text(shown("", 2))));
        assert_eq!(hand.started(GIVE_ANSWER), 1, "{}", hand.table());
        hand.event(page_changed(2));
        assert_eq!(hand.started(GIVE_ANSWER), 2, "{}", hand.table());
        fails(&mut hand, "", 2);
        assert_eq!(hand.started(GIVE_ANSWER), 2, "{}", hand.table());
        hand.event(Event::FileTouched(file()));
        hand.end(LOOK, sees_page(DiskSeen::Text(shown("B", 3))));
        assert_eq!(hand.started(GIVE_ANSWER), 3, "{}", hand.table());
        fails(&mut hand, "B", 3);
        hand.clock = 6;
        hand.event(Event::Due);
        assert_eq!(hand.started(GIVE_ANSWER), 3, "{}", hand.table());
        // The other text is decided beside the answer that waits.
        hand.end(
            TAKE_IN,
            End::Job(Box::new(JobEnd {
                seen: Some(DiskSeen::Text(shown("B", 3))),
                after: Some(After::default()),
                ..JobEnd::default()
            })),
        );
        hand.clock = 7;
        hand.event(Event::Due);
        assert_eq!(hand.started(GIVE_ANSWER), 4, "{}", hand.table());
    }

    // Example, not a PBT: the time and the stamp of one answer are the whole
    // input; the stamp is the decided one, so only the answer tells of a
    // change.
    #[test]
    fn a_slot_that_changed_at_its_removal_is_read_before_the_next_removal() {
        let decided = shown("B", 2);
        let name = SlotName(".holon/slots/1".into());
        let row = SlotRow {
            name: name.clone(),
            file: file(),
            page: page(),
            old: Base::Known {
                text: decided.text.clone(),
                stamp: Some(decided.stamp),
            },
            new_ids: Vec::new(),
            decided: (decided.stamp, TextHash::of(&decided.text)),
            came_off: WallTime(-SLOT_OLD_WALL_MS - 1),
            changed: None,
            back: Default::default(),
            pasted: Default::default(),
            copies: BTreeSet::new(),
            store: None,
            was_page_for: Duration::ZERO,
            holds: Holds::Own,
            read: None,
        };
        let on_disk = shown("A", 1);
        let mut hand = Hand::start(Loaded {
            files: vec![record(&on_disk)],
            slots: vec![row.clone()],
            ..Loaded::default()
        });
        let stamp = || End::LookSlot(SlotSeen::Stamp(decided.stamp));
        hand.end(LOOK, sees_page(DiskSeen::Text(on_disk.clone())));
        let listed = Listed {
            file: file(),
            stamp: on_disk.stamp,
            kind: ListedKind::Page,
        };
        hand.end(
            SCAN,
            End::Scan(Ok(Listing {
                files: vec![listed],
                still: true,
                ..Listing::default()
            })),
        );
        hand.end(LOOK_SLOT, stamp());
        hand.end(
            WRITE_OUT,
            End::Job(Box::new(JobEnd {
                seen: Some(DiskSeen::Text(on_disk.clone())),
                after: Some(After {
                    changes: vec![RecordChange::Record(Arc::new(record(&on_disk)))],
                    ..After::default()
                }),
                ..JobEnd::default()
            })),
        );
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        assert_eq!(hand.started(REMOVE_SLOT), 1, "{}", hand.table());
        hand.end(
            REMOVE_SLOT,
            End::RemoveSlot(SlotEnd::Changed(decided.stamp)),
        );
        hand.event(Event::Due);
        assert_eq!(
            (hand.started(REMOVE_SLOT), hand.started(TAKE_SLOT)),
            (1, 0),
            "{}",
            hand.table()
        );

        hand.clock = 2;
        hand.event(Event::Due);
        assert_eq!(
            (hand.started(LOOK_SLOT), hand.started(TAKE_SLOT)),
            (1, 1),
            "{}",
            hand.table()
        );
        hand.end(
            TAKE_SLOT,
            End::Job(Box::new(JobEnd {
                after: Some(After {
                    changes: vec![RecordChange::Slot(row)],
                    ..After::default()
                }),
                ..JobEnd::default()
            })),
        );
        hand.end(LOOK_SLOT, stamp());
        assert_eq!(hand.started(REMOVE_SLOT), 1, "{}", hand.table());
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        assert_eq!(
            (hand.started(REMOVE_SLOT), hand.started(TAKE_SLOT)),
            (2, 1),
            "{}",
            hand.table()
        );
    }

    // Example, not a PBT: it needs a second file, which the property does not
    // draw.
    #[test]
    fn a_first_look_that_hangs_holds_back_no_first_file_of_a_page() {
        let mut hand = Hand::start(Loaded::default());
        assert!(!hand.sync.first_looks_done(), "no listing yet");
        let listed = Listed {
            file: file(),
            stamp: shown("", 2).stamp,
            kind: ListedKind::Page,
        };
        hand.end(
            SCAN,
            End::Scan(Ok(Listing {
                files: vec![listed],
                still: true,
                ..Listing::default()
            })),
        );
        hand.event(page_changed(1));
        hand.clock = 10;
        hand.event(Event::Due);
        assert_eq!(
            (hand.started(LOOK), hand.started(WRITE_OUT)),
            (1, 0),
            "{}",
            hand.table()
        );
        assert!(!hand.sync.first_looks_done(), "{}", hand.table());
        hand.clock = 11;
        hand.event(Event::Due);
        assert_eq!(hand.started(WRITE_OUT), 1, "{}", hand.table());
        assert!(hand.sync.first_looks_done(), "{}", hand.table());
    }

    // Example, not a PBT: the order "a look hangs, then a job of its file, then
    // the look ends" is one path, and only the net sees the token.
    #[test]
    fn a_job_that_hangs_beside_a_look_that_hung_keeps_its_file_waiting() {
        let (old, new) = (shown("A", 1), shown("B", 2));
        let owing = FileRecord {
            owes: BTreeSet::from([crate::record::Owed::Rows]),
            ..record(&old)
        };
        let job = || End::Job(Box::default());
        let failed = || End::Follow(Err(Reason("no".into())));
        let inputs = [
            (
                WRITE_OUT,
                record(&old),
                &old,
                vec![(WRITE_OUT, job())],
                job(),
            ),
            (TAKE_IN, record(&old), &new, vec![(TAKE_IN, job())], job()),
            (
                FOLLOW,
                owing,
                &old,
                vec![(FOLLOW, failed()), (WRITE_OUT, job())],
                failed(),
            ),
        ];
        for (kind, record, on_disk, first_ends, late) in inputs {
            let look = || sees_page(DiskSeen::Text(on_disk.clone()));
            let mut hand = Hand::start(Loaded {
                files: vec![record],
                ..Loaded::default()
            });
            hand.end(LOOK, look());
            hand.end(SCAN, listing(&[on_disk]));
            hand.event(Event::FileTouched(file()));
            for (kind, end) in first_ends {
                hand.end(kind, end);
            }
            hand.clock = 6;
            hand.event(Event::Due);
            assert_eq!(
                (hand.started(LOOK), hand.started(kind)),
                (2, 2),
                "{kind}\n{}",
                hand.table()
            );
            hand.clock = 11;
            hand.event(Event::Due);
            hand.clock = 12;
            hand.end(LOOK, look());
            let jobs = |hand: &Hand| [TAKE_IN, WRITE_OUT, FOLLOW].map(|kind| hand.started(kind));
            let before = jobs(&hand);
            for clock in [16, 30, 60] {
                hand.clock = clock;
                hand.event(Event::Due);
                assert_eq!(
                    jobs(&hand),
                    before,
                    "a second job beside the {kind} that hangs\n{}",
                    hand.table()
                );
            }
            hand.end(kind, late);
            assert_ne!(
                jobs(&hand),
                before,
                "the late end of the {kind} frees the file\n{}",
                hand.table()
            );
        }
    }

    // Example, not a PBT: each call that has a time limit, once.
    #[test]
    fn a_call_that_hangs_is_told_until_its_late_end() {
        let old = shown("A", 1);
        let slot = SlotRow {
            name: SlotName("slot".into()),
            page: record(&old).page,
            file: file(),
            old: Base::None,
            new_ids: Vec::new(),
            decided: (old.stamp, TextHash::of(&old.text)),
            came_off: WallTime(0),
            changed: None,
            back: Default::default(),
            pasted: Default::default(),
            copies: BTreeSet::new(),
            store: None,
            was_page_for: Duration::ZERO,
            holds: Holds::Own,
            read: None,
        };
        let known = || Loaded {
            files: vec![record(&old)],
            ..Loaded::default()
        };
        let listing = Listing {
            files: Vec::new(),
            still: true,
            ..Listing::default()
        };
        let inputs = [
            (LOOK, known(), None, sees_page(DiskSeen::Text(old.clone()))),
            (
                LOOK_SLOT,
                Loaded {
                    slots: vec![slot],
                    ..Loaded::default()
                },
                None,
                End::LookSlot(SlotSeen::Stamp(old.stamp)),
            ),
            (
                SAVE_STORE,
                Loaded::default(),
                Some(page_changed(1)),
                End::SaveStore(Ok(ChangeNo(1))),
            ),
            (SCAN, Loaded::default(), None, End::Scan(Ok(listing))),
        ];
        for (kind, loaded, before, late) in inputs {
            let mut hand = Hand::start(loaded);
            if kind != SCAN {
                hand.end(SCAN, End::Scan(Err(ListError::FolderNotPresent)));
                hand.sync.told.vault_not_there = false;
            }
            if let Some(event) = before {
                hand.event(event);
            }
            assert_eq!(hand.started(kind), 1, "{}", hand.table());
            assert!(
                hand.sync.notices().is_empty(),
                "{kind}: {:?}",
                hand.sync.notices()
            );
            hand.clock =
                1 + u64::try_from(limit_ms(&hand.running(kind).work)).expect("a limit") / 1_000;
            hand.event(Event::Due);
            let told = |hand: &Hand| {
                let hangs = format!("{kind} hangs");
                let of = |n: &Notice| matches!(&n.what, What::WriteWaits(r) | What::CannotRead(r) if r.0 == hangs);
                hand.sync.notices().iter().filter(|n| of(n)).count()
            };
            assert_eq!(told(&hand), 1, "{kind}: {:?}", hand.sync.notices());
            hand.end(kind, late);
            assert_eq!(told(&hand), 0, "{kind}: {:?}", hand.sync.notices());
        }
    }

    // Example, not a PBT: the calls that share one retry are the whole input.
    #[test]
    fn a_call_that_hangs_has_at_most_one_retry_beside_it() {
        let old = shown("A", 1);
        let saves_a_record = |hand: &mut Hand| {
            hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
            hand.end(
                WRITE_OUT,
                End::Job(Box::new(JobEnd {
                    seen: Some(DiskSeen::Text(old.clone())),
                    after: Some(After {
                        changes: vec![RecordChange::Record(Arc::new(record(&old)))],
                        ..After::default()
                    }),
                    ..JobEnd::default()
                })),
            );
        };
        let changes_the_store = |hand: &mut Hand| hand.event(page_changed(1));
        let known = Loaded {
            files: vec![record(&old)],
            ..Loaded::default()
        };
        type Before<'a> = &'a dyn Fn(&mut Hand);
        let inputs: [(_, _, Before<'_>, _); 3] = [
            (
                SAVE_STORE,
                Loaded::default(),
                &changes_the_store,
                End::SaveStore(Ok(ChangeNo(0))),
            ),
            (
                SAVE_RECORDS,
                known,
                &saves_a_record,
                End::SaveRecords(Err(crate::record::RecordError(Reason("no".into())))),
            ),
            (
                SCAN,
                Loaded::default(),
                &|_| {},
                End::Scan(Err(ListError::FolderNotPresent)),
            ),
        ];
        for (kind, loaded, before, late) in inputs {
            let mut hand = Hand::start(loaded);
            before(&mut hand);
            let open = |hand: &Hand| {
                let of_kind = |e: &&Effect| &*hand.sync.running[&e.id].transition == kind;
                hand.open.iter().filter(of_kind).count()
            };
            let five_minutes = |hand: &mut Hand| {
                for _ in 0..300 {
                    hand.clock += 1;
                    hand.event(Event::Due);
                    assert!(
                        open(hand) <= 2,
                        "{kind} at {} s\n{}",
                        hand.clock,
                        hand.table()
                    );
                }
                assert_eq!(open(hand), 2, "{kind}: the retry\n{}", hand.table());
            };
            five_minutes(&mut hand);
            assert_eq!(hand.started(kind), 2, "{kind}\n{}", hand.table());
            hand.end(kind, late);
            assert_eq!(
                (open(&hand), hand.started(kind)),
                (2, 3),
                "{kind}\n{}",
                hand.table()
            );
            five_minutes(&mut hand);
            assert_eq!(hand.started(kind), 3, "{kind}\n{}", hand.table());
        }
    }

    // Example, not a PBT: the slot whose look hangs is the whole input.
    #[test]
    fn a_slot_whose_look_hangs_stays_until_its_end_and_another_one_goes() {
        let row = slot_row("s1", 0);
        let look = |hand: &Hand, name: &str| {
            hand.open
                .iter()
                .position(|e| matches!(&e.work, Work::LookSlot { slot, .. } if slot.0 == name))
        };
        let good = |hand: &mut Hand, at: usize| {
            let id = hand.open.remove(at).id;
            hand.event(Event::Ended(
                id,
                Ended(End::LookSlot(SlotSeen::Stamp(row.decided.0))),
            ));
        };
        let mut hand = Hand::start(Loaded {
            slots: vec![row.clone(), slot_row("s2", 0)],
            ..Loaded::default()
        });
        hand.end(SCAN, listing(&[]));
        while hand.clock < 650 {
            while let Some(at) = look(&hand, "s2") {
                good(&mut hand, at);
            }
            // The look at 300 s hangs.
            while hand.clock < 200
                && let Some(at) = look(&hand, "s1")
            {
                good(&mut hand, at);
            }
            hand.clock += 1;
            hand.event(Event::Due);
        }
        assert_eq!(hand.started(REMOVE_SLOT), 1, "{}", hand.table());
        assert_eq!(hand.running(REMOVE_SLOT).subject, "s2");
        let told = |hand: &Hand| {
            let hangs = "LookSlot hangs";
            hand.sync
                .notices()
                .iter()
                .any(|n| matches!(&n.what, What::CannotRead(r) if r.0 == hangs))
        };
        assert!(told(&hand), "{:?}", hand.sync.notices());
        while hand
            .open
            .iter()
            .any(|e| matches!(e.work, Work::RemoveSlot(..)))
        {
            hand.end(REMOVE_SLOT, End::RemoveSlot(SlotEnd::Removed));
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        }
        assert_eq!(hand.started(REMOVE_SLOT), 1, "{}", hand.table());
        let at = look(&hand, "s1").expect("it hangs");
        good(&mut hand, at);
        assert!(!told(&hand), "{:?}", hand.sync.notices());
        assert_eq!(hand.running(REMOVE_SLOT).subject, "s1", "{}", hand.table());
    }

    // All cases, not drawn ones: the call, the record and the listing.
    #[test]
    fn a_call_that_hangs_at_a_file_without_a_record_is_told_no_more_when_the_file_went() {
        let new = shown("A", 1);
        for kind in [LOOK, TAKE_IN] {
            for (known, folder_unreadable) in [(false, false), (true, false), (false, true)] {
                let files = if known {
                    vec![record(&shown("B", 2))]
                } else {
                    Vec::new()
                };
                let mut hand = Hand::start(Loaded {
                    files,
                    ..Loaded::default()
                });
                hand.end(SCAN, listing(&[&new]));
                if kind == TAKE_IN {
                    hand.end(LOOK, sees_page(DiskSeen::Text(new.clone())));
                }
                assert_eq!(hand.started(kind), 1, "{}", hand.table());
                while hand.started(SCAN) == 1 {
                    hand.clock += 1;
                    assert!(hand.clock < 700, "{}", hand.table());
                    hand.event(Event::Due);
                }
                let told = |hand: &Hand| {
                    let hangs = format!("{kind} hangs");
                    hand.sync
                        .notices()
                        .iter()
                        .any(|n| matches!(&n.what, What::WriteWaits(r) if r.0 == hangs))
                };
                let case = format!("{kind}, known {known}, folder unreadable {folder_unreadable}");
                assert!(told(&hand), "{case}: {:?}", hand.sync.notices());
                let unreadable = folder_unreadable.then(|| UnreadableFolder {
                    folder: file().folder().to_string(),
                    reason: Reason("no".into()),
                });
                hand.end(
                    SCAN,
                    End::Scan(Ok(Listing {
                        files: Vec::new(),
                        still: true,
                        unreadable: unreadable.into_iter().collect(),
                        ..Listing::default()
                    })),
                );
                assert_eq!(
                    told(&hand),
                    // The text that was read still waits for the take-in.
                    known || folder_unreadable || kind == TAKE_IN,
                    "{case}: {:?}",
                    hand.sync.notices()
                );
                hand.event(Event::FileTouched(file()));
                assert!(
                    told(&hand),
                    "{case}, the file came back: {:?}",
                    hand.sync.notices()
                );
            }
        }
    }

    fn listing(files: &[&Shown]) -> End {
        let files = files
            .iter()
            .map(|s| Listed {
                file: file(),
                stamp: s.stamp,
                kind: ListedKind::Page,
            })
            .collect();
        End::Scan(Ok(Listing {
            files,
            still: true,
            ..Listing::default()
        }))
    }

    /// The end of each of the two jobs of a page whose file is gone. `no`: the
    /// change of the store that takes the page away.
    fn loses(hand: &Hand, page: &PageId, no: u64) -> End {
        let home = hand.sync.home_of(page.as_str()).map(|f| file_key(&f));
        let (changes, store) = match home {
            Some(file) => {
                let base = hand.sync.records[&file].base.clone();
                let row = NoFile {
                    page: page.clone(),
                    why: WhyNoFile::Going { at: file.clone() },
                    base,
                    base_file: file.clone(),
                    store: None,
                    lines: Default::default(),
                    state: None,
                };
                let page = page.clone();
                let end = RecordChange::End { file, page };
                (vec![end, RecordChange::NoFile(row)], Vec::new())
            }
            None => (
                vec![RecordChange::EndNoFile(page.clone())],
                vec![(StoreDoc::Global, ChangeNo(no))],
            ),
        };
        End::Job(Box::new(JobEnd {
            seen: Some(DiskSeen::Gone(crate::file_port::GoneProof {
                folder: String::new(),
            })),
            after: Some(After {
                changes,
                store,
                ..After::default()
            }),
            ..JobEnd::default()
        }))
    }

    /// One folder cannot be listed.
    fn proves_nothing(files: &[&Shown]) -> End {
        let End::Scan(Ok(good)) = listing(files) else {
            unreachable!("made there")
        };
        End::Scan(Ok(Listing {
            unreadable: vec![UnreadableFolder {
                folder: "closed".into(),
                reason: Reason("no".into()),
            }],
            ..good
        }))
    }

    fn synced(on_disk: &Shown) -> End {
        End::Job(Box::new(JobEnd {
            seen: Some(DiskSeen::Text(on_disk.clone())),
            after: Some(After {
                changes: vec![RecordChange::Record(Arc::new(record(on_disk)))],
                ..After::default()
            }),
            ..JobEnd::default()
        }))
    }

    // Example, not a PBT: the two moments of the stop are the whole input.
    #[test]
    fn a_stop_before_the_first_looks_gives_no_page_its_first_file() {
        let new = shown("A", 1);
        for stop_before_the_listing in [true, false] {
            let mut hand = Hand::start(Loaded::default());
            hand.event(page_changed(1));
            hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
            if stop_before_the_listing {
                hand.event(Event::Stop);
                hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
                assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());
            }
            hand.end(SCAN, listing(&[&new]));
            hand.event(Event::Stop);
            hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
            hand.end(LOOK, sees_page(DiskSeen::Text(new.clone())));
            assert_eq!(
                hand.started(WRITE_OUT),
                0,
                "the file can be the home of the page\n{}",
                hand.table()
            );
            assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());
        }
    }

    // All cases, not drawn ones: if one take-in hangs, and what its end knows.
    #[test]
    fn a_take_in_whose_store_change_can_have_landed_marks_the_record_until_a_good_one() {
        let (old, new) = (shown("A", 1), shown("B", 2));
        let failed = |apply_in_doubt: bool| {
            End::Job(Box::new(JobEnd {
                seen: Some(DiskSeen::Text(new.clone())),
                failed: Some(Reason("no".into())),
                apply_in_doubt: apply_in_doubt.then_some(TextHash::of("B")),
                ..JobEnd::default()
            }))
        };
        for (hangs, in_doubt) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut hand = Hand::start(Loaded {
                files: vec![record(&old)],
                ..Loaded::default()
            });
            hand.end(LOOK, sees_page(DiskSeen::Text(new.clone())));
            hand.end(SCAN, listing(&[&new]));
            let marked = |hand: &Hand| hand.sync.records[&file()].being_taken_in.is_some();
            if hangs {
                let given = hand.open[hand.position(TAKE_IN)]
                    .given
                    .clone()
                    .expect("a job");
                *given.applying.lock().expect("no panic") =
                    Some(TakenText::Known(TextHash::of("B")));
                hand.clock = 11;
                hand.event(Event::Due);
                assert!(marked(&hand), "{}", hand.table());
            }
            hand.end(TAKE_IN, failed(in_doubt));
            assert_eq!(marked(&hand), in_doubt, "{}", hand.table());
            // The user takes the edit back: the store can still have it.
            hand.clock += 1;
            hand.event(Event::FileTouched(file()));
            // A look beside a job counts only as a hint for the next one.
            while hand.open.iter().any(|e| matches!(e.work, Work::Look(_))) {
                hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
            }
            let more = hand
                .open
                .iter()
                .any(|e| matches!(e.work, Work::Job(Job::TakeIn(_))));
            assert_eq!(more, in_doubt, "{}", hand.table());
            if in_doubt {
                assert!(!hand.sync.at_rest());
                hand.end(TAKE_IN, synced(&old));
                hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
                assert!(!marked(&hand), "{}", hand.table());
            }
        }
    }

    // Example, not a PBT: which of the two looks ends in time is the whole
    // input.
    #[test]
    fn an_open_write_is_taken_in_after_looks_that_ended_late() {
        let on_disk = shown("B", 2);
        let opened = FileRecord {
            open_write: Some(crate::record::OpenWrite {
                change: FileChange::Exchange {
                    path: file(),
                    expect: on_disk.clone(),
                    text: "C".into(),
                },
                lines: BTreeSet::new(),
                slot: SlotName("s2".into()),
            }),
            ..record(&on_disk)
        };
        let old = slot_row("s1", 0);
        for in_time in ["s1", "s2"] {
            let mut hand = Hand::start(Loaded {
                files: vec![opened.clone()],
                slots: vec![
                    old.clone(),
                    row_of_open_write(&opened, at(0), &Words).expect("it is open"),
                ],
                ..Loaded::default()
            });
            let end_look = |hand: &mut Hand, slot: &str| {
                let of =
                    |e: &Effect| matches!(&e.work, Work::LookSlot { slot: s, .. } if s.0 == slot);
                let id = hand
                    .open
                    .remove(hand.open.iter().position(of).expect("a look runs"))
                    .id;
                let seen = if slot == "s1" {
                    SlotSeen::Stamp(old.decided.0)
                } else {
                    SlotSeen::Empty
                };
                hand.event(Event::Ended(id, Ended(End::LookSlot(seen))));
            };
            hand.event(Event::FeedRestarted {
                pages: vec![page()],
            });
            end_look(&mut hand, in_time);
            hand.clock = 600;
            hand.event(page_changed(1));
            hand.end(LOOK, sees_page(DiskSeen::Text(on_disk.clone())));
            end_look(&mut hand, if in_time == "s1" { "s2" } else { "s1" });
            hand.end(SCAN, listing(&[&on_disk]));
            hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
            for _ in 0..10 {
                hand.clock += 1;
                hand.event(Event::Due);
                while hand
                    .open
                    .iter()
                    .any(|e| matches!(e.work, Work::SaveRecords(_)))
                {
                    hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
                }
            }
            assert_eq!(hand.started(TAKE_IN), 1, "{in_time}\n{}", hand.table());
        }
    }

    // Example, not a PBT: whether the slot has the text is the whole input.
    #[test]
    fn a_text_that_was_read_does_not_hold_back_the_open_write_that_took_it_off() {
        let expected = shown("A", 1);
        let read = shown("B", 2);
        let opened = FileRecord {
            open_write: Some(crate::record::OpenWrite {
                change: FileChange::Exchange {
                    path: file(),
                    expect: expected.clone(),
                    text: "C".into(),
                },
                lines: BTreeSet::new(),
                slot: SlotName("s2".into()),
            }),
            ..record(&expected)
        };
        let gone = || {
            sees_page(DiskSeen::Gone(crate::file_port::GoneProof {
                folder: String::new(),
            }))
        };
        for in_slot in [true, false] {
            let mut hand = Hand::start(Loaded {
                files: vec![opened.clone()],
                slots: vec![row_of_open_write(&opened, at(0), &Words).expect("it is open")],
                ..Loaded::default()
            });
            hand.event(Event::FeedRestarted {
                pages: vec![page()],
            });
            hand.event(page_changed(1));
            hand.end(LOOK, sees_page(DiskSeen::Text(read.clone())));
            hand.event(Event::FileTouched(file()));
            hand.end(LOOK, gone());
            for _ in 0..10 {
                while let Some(call) = (hand.open.iter())
                    .find(|e| !matches!(e.work, Work::Job(_)))
                    .map(|e| hand.sync.running[&e.id].transition.to_string())
                {
                    let end = match call.as_str() {
                        LOOK => gone(),
                        LOOK_SLOT if in_slot => End::LookSlot(SlotSeen::Stamp(read.stamp)),
                        LOOK_SLOT => End::LookSlot(SlotSeen::Empty),
                        SCAN | PROVE_SCAN => listing(&[]),
                        SAVE_STORE => End::SaveStore(Ok(ChangeNo(1))),
                        SAVE_RECORDS => End::SaveRecords(Ok(())),
                        other => panic!("{other} runs"),
                    };
                    hand.end(&call, end);
                }
                hand.clock += 1;
                hand.event(Event::Due);
            }
            let started = [WRITE_OUT, TAKE_IN].map(|job| hand.started(job));
            let wanted = if in_slot { [1, 0] } else { [0, 1] };
            assert_eq!(started, wanted, "{in_slot}\n{}", hand.table());
        }
    }

    // Example, not a PBT: the job reads a newer save than the look that started
    // it, and no look comes before its next try.
    #[test]
    fn a_slot_text_that_was_taken_in_is_not_taken_in_again_for_an_older_look() {
        let on_disk = shown("A", 1);
        let row = slot_row("s1", 0);
        let mut hand = Hand::start(Loaded {
            files: vec![record(&on_disk)],
            slots: vec![row.clone()],
            ..Loaded::default()
        });
        hand.end(
            LOOK_SLOT,
            End::LookSlot(SlotSeen::Stamp(shown("C", 3).stamp)),
        );
        hand.clock = 2;
        hand.event(Event::Due);
        let read = shown("C", 4);
        let taken = SlotRow {
            decided: (read.stamp, TextHash::of(&read.text)),
            ..row
        };
        hand.end(
            TAKE_SLOT,
            End::Job(Box::new(JobEnd {
                after: Some(After {
                    changes: vec![RecordChange::Slot(taken)],
                    ..After::default()
                }),
                ..JobEnd::default()
            })),
        );
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        assert_eq!(hand.started(TAKE_SLOT), 1, "{}", hand.table());
    }

    // Example, not a PBT: the two changes of one end are the whole input.
    #[test]
    fn a_take_in_of_a_slot_that_ended_leaves_no_mark_on_the_disk() {
        let on_disk = shown("A", 1);
        let row = slot_row("s1", 0);
        for changes in [vec![RecordChange::Slot(row.clone())], Vec::new()] {
            let mut hand = Hand::start(Loaded {
                files: vec![record(&on_disk)],
                slots: vec![row.clone()],
                ..Loaded::default()
            });
            hand.end(
                LOOK_SLOT,
                End::LookSlot(SlotSeen::Stamp(shown("C", 3).stamp)),
            );
            hand.clock = 2;
            hand.event(Event::Due);
            hand.end(
                TAKE_SLOT,
                End::Job(Box::new(JobEnd {
                    marked: Some(TakenText::NotKnown),
                    after: Some(After {
                        changes,
                        ..After::default()
                    }),
                    ..JobEnd::default()
                })),
            );
            let Work::SaveRecords(saved) = &hand.running(SAVE_RECORDS).work else {
                unreachable!("found by its kind")
            };
            let unmarked = |c: &RecordChange| matches!(c, RecordChange::Record(r) if r.being_taken_in.is_none());
            assert!(saved.iter().any(unmarked), "{saved:?}");
        }
    }

    // All cases, not drawn ones: where the first try hangs, and what the next
    // one decides.
    #[test]
    fn a_take_in_of_a_slot_leaves_a_mark_only_while_its_text_can_be_in_the_store_alone() {
        let news = shown("C", 3);
        let known = |shown: &Shown| Some(TakenText::Known(TextHash::of(&shown.text)));
        let row = slot_row("s1", 0);
        let decided = |text: &Shown, taken: bool| SlotRow {
            old: if taken {
                Base::Known {
                    text: text.text.clone(),
                    stamp: Some(text.stamp),
                }
            } else {
                row.old.clone()
            },
            decided: (text.stamp, TextHash::of(&text.text)),
            ..row.clone()
        };
        for (applies, next, taken, mark_after) in [
            (false, &news, true, None),
            (true, &news, true, None),
            (true, &news, false, known(&news)),
            (true, &shown("D", 4), true, known(&news)),
        ] {
            let mut hand = Hand::start(Loaded {
                files: vec![record(&shown("A", 1))],
                slots: vec![row.clone()],
                ..Loaded::default()
            });
            let until_take_in = |hand: &mut Hand, n: usize, text: &Shown| {
                while hand.started(TAKE_SLOT) < n {
                    while hand
                        .open
                        .iter()
                        .any(|e| matches!(e.work, Work::LookSlot { .. }))
                    {
                        hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Stamp(text.stamp)));
                    }
                    // No write of the page starts before the take-in.
                    while hand.open.iter().any(|e| matches!(e.work, Work::Look(_))) {
                        hand.end(LOOK, sees_page(DiskSeen::Unreadable(Reason("no".into()))));
                    }
                    hand.clock += 1;
                    assert!(hand.clock < 100, "{}", hand.table());
                    hand.event(Event::Due);
                }
            };
            let marks = |hand: &Hand| {
                let of_record = hand.sync.records[&file()].being_taken_in;
                (of_record, hand.sync.marked.get(&file()).copied())
            };
            until_take_in(&mut hand, 1, &news);
            if applies {
                let given = hand.open[hand.position(TAKE_SLOT)]
                    .given
                    .clone()
                    .expect("a job");
                *given.applying.lock().expect("no panic") = known(&news);
            }
            hand.clock += 10;
            hand.event(Event::Due);
            let in_doubt = known(&news).filter(|_| applies);
            assert_eq!(marks(&hand).0, in_doubt, "applies {applies}");
            hand.end(
                TAKE_SLOT,
                End::Job(Box::new(JobEnd {
                    marked: known(&news),
                    failed: Some(Reason("late".into())),
                    apply_in_doubt: applies.then(|| TextHash::of(&news.text)),
                    ..JobEnd::default()
                })),
            );
            if !applies {
                hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            }
            assert_eq!(
                marks(&hand),
                (in_doubt, in_doubt),
                "applies {applies}\n{}",
                hand.table()
            );
            until_take_in(&mut hand, 2, next);
            hand.end(
                TAKE_SLOT,
                End::Job(Box::new(JobEnd {
                    after: Some(After {
                        changes: vec![RecordChange::Slot(decided(next, taken))],
                        ..After::default()
                    }),
                    ..JobEnd::default()
                })),
            );
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            let case = format!(
                "applies {applies}, next {:?}, taken {taken}\n{}",
                next.text,
                hand.table()
            );
            assert_eq!(marks(&hand), (mark_after, mark_after), "{case}");
        }
    }

    // All cases, not drawn ones: only how the times compare counts.
    #[test]
    fn two_slots_with_news_are_taken_in_in_the_order_of_their_saves() {
        // The times of the saves, and the ms at which a look finds them.
        for (saves, found, first) in [
            ([5, 9], [1_000, 1_000], "s1"),
            ([9, 5], [1_000, 1_000], "s2"),
            ([5, 9], [1_500, 1_000], "s1"),
            ([9, 5], [1_000, 1_500], "s2"),
            ([5, 5], [1_000, 1_500], "s1"),
            ([5, 5], [1_500, 1_000], "s2"),
            ([5, 5], [1_000, 1_000], "s1"),
        ] {
            let slots = ["s1", "s2"];
            let mut hand = Hand::start(Loaded {
                files: vec![record(&shown("A", 1))],
                slots: slots.map(|name| slot_row(name, 0)).to_vec(),
                ..Loaded::default()
            });
            let mut clock = 1_000;
            while hand.started(TAKE_SLOT) == 0 {
                assert!(clock < 9_000, "{}", hand.table());
                let now = Now {
                    awake: Duration::from_millis(clock),
                    ..at(1)
                };
                let effects = hand.sync.step(Event::Due, now);
                hand.take(effects);
                for ((name, save), found) in slots.iter().zip(saves).zip(found) {
                    let of_slot = |e: &Effect| matches!(&e.work, Work::LookSlot { slot, .. } if slot.0 == *name);
                    if clock >= found
                        && let Some(at) = hand.open.iter().position(of_slot)
                    {
                        let id = hand.open.remove(at).id;
                        let seen = End::LookSlot(SlotSeen::Stamp(shown("C", save).stamp));
                        let effects = hand.sync.step(Event::Ended(id, Ended(seen)), now);
                        hand.take(effects);
                    }
                }
                clock += 500;
            }
            let taken = &hand.running(TAKE_SLOT).subject;
            assert_eq!(
                taken,
                first,
                "saves {saves:?}, found {found:?}\n{}",
                hand.table()
            );
        }
    }

    // All cases, not drawn ones: which slots are saved again while they wait.
    #[test]
    fn a_slot_that_is_saved_again_waits_for_the_older_save_of_another_slot_but_not_for_ever() {
        for (again, endless, order) in [
            (["s1"].as_slice(), false, ["s2", "s1"].as_slice()),
            (&["s1", "s2"], false, &["s1", "s2"]),
            (&["s1", "s2"], true, &[]),
        ] {
            let mut saves = BTreeMap::from([("s1".to_string(), 5), ("s2".to_string(), 9)]);
            let mut later = 20;
            let mut hand = Hand::start(Loaded {
                files: vec![record(&shown("A", 1))],
                slots: vec![slot_row("s1", 0), slot_row("s2", 0)],
                ..Loaded::default()
            });
            let mut left: Vec<&str> = again.to_vec();
            let mut taken: Vec<String> = Vec::new();
            let mut jobs = 0;
            while !["s1", "s2"].iter().all(|s| taken.iter().any(|t| t == s)) {
                hand.clock += 1;
                assert!(hand.clock < 200, "{again:?}\n{}", hand.table());
                hand.event(Event::Due);
                while let Some(at) = hand
                    .open
                    .iter()
                    .position(|e| matches!(e.work, Work::LookSlot { .. } | Work::Look(_)))
                {
                    let effect = hand.open.remove(at);
                    let end = match effect.work {
                        Work::LookSlot { slot, .. } => {
                            End::LookSlot(SlotSeen::Stamp(shown("C", saves[&slot.0]).stamp))
                        }
                        _ => sees_page(DiskSeen::Unreadable(Reason("no".into()))),
                    };
                    hand.event(Event::Ended(effect.id, Ended(end)));
                }
                if !hand
                    .open
                    .iter()
                    .any(|e| matches!(e.work, Work::Job(Job::TakeSlot(_))))
                {
                    continue;
                }
                jobs += 1;
                let slot = hand.running(TAKE_SLOT).subject.clone();
                if endless || left.contains(&slot.as_str()) {
                    left.retain(|s| *s != slot);
                    saves.insert(slot.clone(), later);
                    later += 1;
                }
                let read = shown("C", saves[&slot]);
                let given = hand.open[hand.position(TAKE_SLOT)]
                    .given
                    .clone()
                    .expect("a job");
                let this = (read.stamp, TextHash::of(&read.text));
                let moved = given
                    .other_save
                    .is_some_and(|other| read.stamp.modified_ns > other);
                let end = if moved {
                    JobEnd {
                        slot_moved: Some(this),
                        after: Some(After::default()),
                        ..JobEnd::default()
                    }
                } else {
                    taken.push(slot.clone());
                    let row = given.slot.expect("a slot job has its slot");
                    JobEnd {
                        after: Some(After {
                            changes: vec![RecordChange::Slot(SlotRow {
                                decided: this,
                                ..row
                            })],
                            ..After::default()
                        }),
                        ..JobEnd::default()
                    }
                };
                hand.end(TAKE_SLOT, End::Job(Box::new(end)));
                if !moved {
                    hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
                }
            }
            if endless {
                assert!(jobs > 2, "no slot waited for the other one");
            } else {
                assert_eq!(taken, order, "{again:?}");
            }
        }
    }

    // Example, not a PBT: the texts and the ends of a first try are the whole
    // input.
    /// Example based: the time runs alone, and the only choice is which call
    /// fails. The files world has the slots and pages that wait.
    #[test]
    fn a_call_that_fails_again_and_again_is_made_less_and_less() {
        let text = shown("A", 1);
        let no = || Reason("no".into());
        let is_open = |hand: &Hand, kind: &str| {
            let mut open = hand.open.iter();
            open.any(|e| &*hand.sync.running[&e.id].transition == kind)
        };
        for kind in [LOOK, TAKE_IN] {
            let fails = |hand: &mut Hand| {
                for _ in 0..20 {
                    if is_open(hand, SCAN) {
                        hand.end(SCAN, listing(&[&text]));
                    } else if is_open(hand, LOOK) {
                        let sees = if kind == LOOK {
                            DiskSeen::Unreadable(no())
                        } else {
                            DiskSeen::Text(text.clone())
                        };
                        hand.end(LOOK, sees_page(sees));
                    } else if is_open(hand, TAKE_IN) {
                        let end = JobEnd {
                            failed: Some(no()),
                            ..JobEnd::default()
                        };
                        hand.end(TAKE_IN, End::Job(Box::new(end)));
                    }
                }
            };
            let mut hand = Hand::start(Loaded::default());
            fails(&mut hand);
            let mut at = Vec::new();
            for second in 1..=1_500 {
                let before = hand.started(kind);
                hand.clock += 1;
                hand.event(Event::Due);
                fails(&mut hand);
                if hand.started(kind) > before {
                    at.push(second);
                }
            }
            assert_eq!(at[..3], [5, 15, 35], "{kind}\n{}", hand.table());
            assert!((8..=16).contains(&at.len()), "{kind}: {at:?}");
            let gaps = at.windows(2).map(|two| two[1] - two[0]);
            assert!(gaps.max() <= Some(300), "{kind}: {at:?}");
        }
    }

    #[test]
    fn a_first_take_in_or_a_first_write_that_failed_is_owed() {
        let failed = || JobEnd {
            failed: Some(Reason("no".into())),
            ..JobEnd::default()
        };
        let waits = || JobEnd {
            after: Some(After::default()),
            ..JobEnd::default()
        };
        let unreadable = || DiskSeen::Unreadable(Reason("no".into()));
        let new = shown("A", 1);
        for disk in [
            DiskSeen::Text(new.clone()),
            DiskSeen::CutInLetter(new.clone()),
        ] {
            for end in [
                failed(),
                JobEnd {
                    seen: Some(disk.clone()),
                    ..waits()
                },
            ] {
                let mut hand = Hand::start(Loaded::default());
                hand.end(SCAN, listing(&[&new]));
                hand.end(LOOK, sees_page(disk.clone()));
                hand.end(TAKE_IN, End::Job(Box::new(end)));
                assert!(
                    hand.open.is_empty() && !hand.sync.at_rest(),
                    "{}",
                    hand.table()
                );
                hand.clock += 5;
                hand.event(Event::Due);
                assert_eq!(hand.started(TAKE_IN), 2, "{}", hand.table());
                hand.end(TAKE_IN, synced(&new));
                hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
                hand.end(WRITE_OUT, synced(&new));
                hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
                assert!(
                    hand.sync.at_rest(),
                    "{:?}\n{}",
                    hand.sync.not_at_rest(),
                    hand.table()
                );
            }
        }
        for end in [
            failed(),
            JobEnd {
                seen: Some(unreadable()),
                ..waits()
            },
        ] {
            let mut hand = Hand::start(Loaded::default());
            hand.end(SCAN, listing(&[]));
            hand.event(page_changed(1));
            hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
            hand.end(WRITE_OUT, End::Job(Box::new(end)));
            assert!(
                hand.open.is_empty() && !hand.sync.at_rest(),
                "{}",
                hand.table()
            );
            assert!(!hand.sync.notices().is_empty(), "{}", hand.table());
            hand.clock += 5;
            hand.event(Event::Due);
            assert_eq!(hand.started(WRITE_OUT), 2, "{}", hand.table());
            hand.end(WRITE_OUT, synced(&new));
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            assert!(hand.sync.notices().is_empty(), "{:?}", hand.sync.notices());
        }
    }

    // Example, not a PBT: only the net knows the number of the page.
    #[test]
    fn a_refused_text_is_decided_again_once_for_each_version_of_its_page() {
        let seen = shown("B", 2);
        for being_taken_in in [false, true] {
            let refused = FileRecord {
                being_taken_in: being_taken_in.then_some(TakenText::NotKnown),
                refusal: Some(crate::record::Refusal {
                    cause: crate::record::Cause::NoPage(Reason("the page of the store".into())),
                    saw: Some(TextHash::of("B")),
                    names: Default::default(),
                    page: Some(TextHash::of("bad")),
                }),
                ..record(&shown("A", 1))
            };
            let mut hand = Hand::start(Loaded {
                files: vec![refused.clone()],
                ..Loaded::default()
            });
            hand.end(LOOK, sees_page(DiskSeen::Text(seen.clone())));
            hand.end(SCAN, listing(&[&seen]));
            let decide = |hand: &mut Hand| {
                hand.end(
                    TAKE_IN,
                    End::Job(Box::new(JobEnd {
                        seen: Some(DiskSeen::Text(seen.clone())),
                        after: Some(After {
                            changes: vec![RecordChange::Record(Arc::new(refused.clone()))],
                            ..After::default()
                        }),
                        ..JobEnd::default()
                    })),
                );
            };
            let mut jobs = 0;
            if being_taken_in {
                // A crash can have hidden the end of the job.
                jobs = 1;
                assert_eq!(hand.started(TAKE_IN), jobs, "{}", hand.table());
                decide(&mut hand);
                hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            }
            for no in 1..=2 {
                assert!(
                    being_taken_in || hand.sync.at_rest(),
                    "{:?}",
                    hand.sync.not_at_rest()
                );
                assert_eq!(hand.started(TAKE_IN), jobs, "{}", hand.table());
                hand.event(page_changed(no));
                jobs += 1;
                assert_eq!(hand.started(TAKE_IN), jobs, "{}", hand.table());
                assert!(!hand.sync.at_rest());
                decide(&mut hand);
                hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(no))));
                hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            }
            assert_eq!(hand.started(TAKE_IN), jobs, "{}", hand.table());
        }
    }

    // Example, not a PBT: an answer that waits, then a stop.
    #[test]
    fn a_stop_does_not_wait_for_an_answer_that_no_job_carries_out() {
        let (mut hand, _) = answered();
        hand.event(Event::Stop);
        hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
        hand.end(
            GIVE_ANSWER,
            End::Job(Box::new(JobEnd {
                seen: Some(DiskSeen::Text(shown("", 2))),
                failed: Some(Reason("no".into())),
                ..JobEnd::default()
            })),
        );
        hand.clock = 60;
        hand.event(Event::Due);
        assert_eq!(hand.started(GIVE_ANSWER), 1, "{}", hand.table());
        assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());
    }

    // Example, not a PBT: if a save from before the stop runs is the whole
    // input.
    #[test]
    fn a_stop_saves_the_store_also_when_no_change_was_told() {
        for one_runs in [false, true] {
            let mut hand = Hand::start(Loaded::default());
            hand.end(SCAN, listing(&[]));
            if one_runs {
                hand.event(Event::StoreChanged {
                    doc: StoreDoc::Global,
                    no: ChangeNo(1),
                    pages: Vec::new(),
                    from_device: false,
                });
            }
            assert_eq!(hand.started(SAVE_STORE), usize::from(one_runs));
            hand.event(Event::Stop);
            if one_runs {
                hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
            }
            hand.event(Event::FeedRestarted { pages: Vec::new() });
            let saves = 1 + usize::from(one_runs);
            assert_eq!(
                hand.started(SAVE_STORE),
                saves,
                "{one_runs}\n{}",
                hand.table()
            );
            hand.end(SAVE_STORE, End::SaveStore(Err(Reason("no".into()))));
            assert!(!hand.sync.at_rest(), "{}", hand.table());
            assert_eq!(hand.sync.notices().len(), 1, "{:?}", hand.sync.notices());
            hand.clock = 7;
            hand.event(Event::Due);
            hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
            assert_eq!(hand.started(SAVE_STORE), saves + 1, "{}", hand.table());
            assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());
            assert!(hand.sync.notices().is_empty(), "{:?}", hand.sync.notices());
        }
    }

    // Example, not a PBT: what the late look saw is the whole input.
    #[test]
    fn a_slot_whose_look_hangs_is_not_refused_for_an_older_look() {
        let row = slot_row("s1", 0);
        for still in [true, false] {
            let mut hand = Hand::start(Loaded {
                slots: vec![row.clone()],
                ..Loaded::default()
            });
            hand.end(SCAN, listing(&[]));
            let other = Stamp {
                inode: row.decided.0.inode + 1,
                ..row.decided.0
            };
            let second = || End::LookSlot(SlotSeen::SecondName(other));
            hand.end(LOOK_SLOT, second());
            let told = |hand: &Hand| {
                let of = |n: &Notice| match &n.what {
                    What::Refused(crate::record::Cause::SecondNameOfSlot { .. }) => Some("refused"),
                    What::CannotRead(_) => Some("cannot read"),
                    _ => None,
                };
                hand.sync
                    .notices()
                    .iter()
                    .filter_map(of)
                    .collect::<Vec<_>>()
            };
            assert_eq!(told(&hand), ["refused"]);
            hand.clock = 3;
            hand.event(Event::Due);
            hand.clock = 14;
            hand.event(Event::Due);
            assert_eq!(told(&hand), ["cannot read"], "{}", hand.table());
            let stamp = End::LookSlot(SlotSeen::Stamp(row.decided.0));
            hand.end(LOOK_SLOT, if still { second() } else { stamp });
            assert_eq!(
                told(&hand),
                if still { vec!["refused"] } else { vec![] },
                "{}",
                hand.table()
            );
        }
    }

    fn hangs(hand: &mut Hand, kind: &str) {
        hand.clock += 11;
        hand.event(Event::Due);
        assert!(hand.running(kind).hung, "{}", hand.table());
    }

    /// Goes on until a job of `kind` for `key` runs. The disk has the texts of
    /// `files` and `slot`, and each other effect ends well.
    fn until_runs(
        hand: &mut Hand,
        kind: &str,
        key: &str,
        files: &[FileRecord],
        slot: Option<&Shown>,
    ) {
        let on_disk = |key: &str| {
            let record = files.iter().find(|r| r.file.as_str() == key);
            match &record.expect("a file of the test").base {
                Base::Known {
                    text,
                    stamp: Some(stamp),
                } => Shown {
                    text: text.clone(),
                    stamp: *stamp,
                    young: false,
                },
                other => panic!("no text of {key}: {other:?}"),
            }
        };
        let runs = |hand: &Hand, e: &Effect| {
            let run = &hand.sync.running[&e.id];
            &*run.transition == kind && run.key == key
        };
        while !hand.open.iter().any(|e| runs(hand, e)) {
            let next = hand.open.iter().find_map(|e| {
                let key = &hand.sync.running[&e.id].key;
                let end = match &e.work {
                    Work::Look(file) => sees_page(DiskSeen::Text(on_disk(file.as_str()))),
                    Work::Scan { .. } => End::Scan(Ok(Listing {
                        files: (files.iter())
                            .map(|r| Listed {
                                file: r.file.clone(),
                                stamp: on_disk(r.file.as_str()).stamp,
                                kind: ListedKind::Page,
                            })
                            .collect(),
                        still: true,
                        ..Listing::default()
                    })),
                    Work::LookSlot { text: false, .. } => {
                        End::LookSlot(SlotSeen::Stamp(slot.expect("a slot").stamp))
                    }
                    Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                    Work::Job(Job::WriteOut(_)) => {
                        let record = files.iter().find(|r| r.file.as_str() == key);
                        let record = record.expect("a file of the test").clone();
                        End::Job(Box::new(JobEnd {
                            seen: Some(DiskSeen::Text(on_disk(key))),
                            after: Some(After {
                                changes: vec![RecordChange::Record(Arc::new(record))],
                                ..After::default()
                            }),
                            ..JobEnd::default()
                        }))
                    }
                    _ => return None,
                };
                Some((e.id, end))
            });
            if let Some((id, end)) = next {
                hand.open.retain(|e| e.id != id);
                hand.event(Event::Ended(id, Ended(end)));
            } else {
                hand.clock += 1;
                assert!(
                    hand.clock < 100,
                    "no {kind} of {key} runs\n{}",
                    hand.table()
                );
                hand.event(Event::Due);
            }
        }
    }

    fn saves_end(hand: &mut Hand) {
        while (hand.open.iter()).any(|e| matches!(e.work, Work::SaveRecords(_))) {
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        }
    }

    /// Goes on until second `until`. `end` gets each open effect and how long
    /// it runs, in seconds.
    fn goes_on(hand: &mut Hand, until: u64, end: impl Fn(&Hand, &Work, u64) -> Option<End>) {
        while hand.clock < until {
            // The end of an open effect can depend on each second.
            let next = match hand.sync.next_due() {
                _ if !hand.open.is_empty() => 0,
                Some(at) => u64::try_from(at.as_millis().div_ceil(1_000)).expect("a time"),
                None => until,
            };
            hand.clock = next.clamp(hand.clock + 1, until);
            hand.event(Event::Due);
            let mut ends = 0;
            while let Some((id, how)) = hand.open.iter().find_map(|e| {
                let started =
                    u64::try_from(hand.sync.running[&e.id].started).expect("a time") / 1_000;
                Some((e.id, end(hand, &e.work, hand.clock - started)?))
            }) {
                ends += 1;
                assert!(ends < 50, "the net does not come to rest\n{}", hand.table());
                hand.open.retain(|e| e.id != id);
                hand.event(Event::Ended(id, Ended(how)));
            }
        }
    }

    // All cases, not drawn ones: if the net knows the file before the first
    // good listing, and if a listing failed before it.
    #[test]
    fn a_look_that_hung_before_the_first_good_listing_holds_back_no_first_file() {
        let on_disk = shown("A", 1);
        for known in [true, false] {
            for fails_first in [false, true] {
                let files = known.then(|| record(&on_disk)).into_iter().collect();
                let mut hand = Hand::start(Loaded {
                    files,
                    ..Loaded::default()
                });
                hand.event(Event::FileTouched(file()));
                hand.event(Event::StoreChanged {
                    doc: StoreDoc::Global,
                    no: ChangeNo(1),
                    pages: vec![PageId::parse("block:b").expect("an id")],
                    from_device: false,
                });
                if fails_first {
                    hand.end(
                        SCAN,
                        End::Scan(Err(ListError::Unreadable(Reason("no".into())))),
                    );
                }
                goes_on(&mut hand, 11, |_, _, _| None);
                assert!(hand.running(LOOK).hung, "{}", hand.table());
                hand.clock = 12;
                hand.end(SCAN, listing(&[&on_disk]));
                assert_eq!(
                    hand.started(WRITE_OUT),
                    1,
                    "{known} {fails_first}\n{}",
                    hand.table()
                );
            }
        }
    }

    // All cases, not drawn ones: a late end before and after the retry is due.
    #[test]
    fn a_follow_that_always_ends_late_is_done_once_and_lets_the_edit_in() {
        let (old, new) = (shown("A", 1), shown("B", 2));
        for takes in [12, 20] {
            let owing = FileRecord {
                owes: BTreeSet::from([crate::record::Owed::Rows]),
                ..record(&old)
            };
            let mut hand = Hand::start(Loaded {
                files: vec![owing],
                ..Loaded::default()
            });
            let end = |on_disk: &Shown, work: &Work, age: u64| match work {
                Work::Look(_) => Some(sees_page(DiskSeen::Text(on_disk.clone()))),
                Work::Scan { .. } => Some(listing(&[on_disk])),
                Work::SaveRecords(_) => Some(End::SaveRecords(Ok(()))),
                Work::Job(Job::WriteOut(_)) => Some(waits()),
                Work::Follow(..) if age >= takes => Some(End::Follow(Ok(()))),
                _ => None,
            };
            goes_on(&mut hand, 11, |_, work, age| end(&old, work, age));
            hand.event(Event::FileTouched(file()));
            goes_on(&mut hand, 60, |_, work, age| end(&new, work, age));
            assert_eq!(
                (hand.started(FOLLOW), hand.started(TAKE_IN)),
                (1, 1),
                "{takes}\n{}",
                hand.table()
            );
        }
    }

    // Example, not a PBT: one order of the ends is the whole input.
    #[test]
    fn a_late_failure_of_a_follow_is_told_until_a_good_one() {
        let old = shown("A", 1);
        let owing = FileRecord {
            owes: BTreeSet::from([crate::record::Owed::Rows]),
            ..record(&old)
        };
        let mut hand = Hand::start(Loaded {
            files: vec![owing],
            ..Loaded::default()
        });
        hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
        hand.end(SCAN, listing(&[&old]));
        hand.clock = 20;
        hand.event(Event::Due);
        hand.end(FOLLOW, End::Follow(Err(Reason("no".into()))));
        assert_eq!(hand.sync.notices().len(), 1, "{:?}", hand.sync.notices());
        hand.end(WRITE_OUT, waits());
        while hand.started(FOLLOW) < 2 {
            hand.clock += 1;
            assert!(hand.clock < 40, "{}", hand.table());
            hand.event(Event::Due);
        }
        assert_eq!(hand.sync.notices().len(), 1, "{:?}", hand.sync.notices());
        hand.end(FOLLOW, End::Follow(Ok(())));
        assert!(hand.sync.notices().is_empty(), "{:?}", hand.sync.notices());
    }

    /// A call of this kind that began before hangs.
    fn beside_a_hung_one(hand: &Hand, kind: &str, age: u64) -> bool {
        age < 30
            && hand
                .sync
                .running
                .values()
                .any(|r| r.hung && *r.transition == *kind)
    }

    // All cases, not drawn ones: how the listing beside the late one ends.
    #[test]
    fn a_listing_that_always_ends_late_counts() {
        let new = shown("B", 2);
        for retry_fails in [false, true] {
            let mut hand = Hand::start(Loaded::default());
            let end = |hand: &Hand, work: &Work, age: u64| match work {
                Work::Look(_) => Some(sees_page(DiskSeen::Text(new.clone()))),
                Work::Scan { .. } if age >= 70 => Some(listing(&[&new])),
                Work::Scan { .. }
                    if retry_fails && age >= 1 && beside_a_hung_one(hand, SCAN, age) =>
                {
                    Some(End::Scan(Err(ListError::Unreadable(Reason("no".into())))))
                }
                Work::SaveRecords(_) => Some(End::SaveRecords(Ok(()))),
                Work::Job(Job::WriteOut(_)) => Some(waits()),
                Work::Job(Job::TakeIn(_)) => Some(synced(&new)),
                _ => None,
            };
            goes_on(&mut hand, 69, end);
            assert_eq!(
                hand.sync.notices().len(),
                1,
                "{retry_fails} {:?}",
                hand.sync.notices()
            );
            goes_on(&mut hand, 71, end);
            assert_eq!(hand.started(TAKE_IN), 1, "{retry_fails}\n{}", hand.table());
            assert!(
                hand.sync.notices().is_empty(),
                "{retry_fails} {:?}",
                hand.sync.notices()
            );
            goes_on(&mut hand, 360, end);
            assert_eq!(hand.started(SCAN), 2, "{retry_fails}\n{}", hand.table());
            assert!(
                hand.sync.at_rest(),
                "{retry_fails} {:?}",
                hand.sync.not_at_rest()
            );
            assert!(
                hand.sync.notices().is_empty(),
                "{retry_fails} {:?}",
                hand.sync.notices()
            );
        }
    }

    // All cases, not drawn ones: what is newer than the listing that ends late.
    #[test]
    fn a_late_listing_changes_nothing_that_is_newer() {
        let old = shown("A", 1);
        for listed_later in [true, false] {
            let mut hand = Hand::start(Loaded {
                files: vec![record(&old)],
                ..Loaded::default()
            });
            hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
            hand.end(WRITE_OUT, waits());
            let late = hand.open.remove(hand.position(SCAN)).id;
            for clock in [60, 65] {
                hand.clock = clock;
                hand.event(Event::Due);
            }
            if listed_later {
                hand.end(SCAN, End::Scan(Err(ListError::FolderNotPresent)));
            } else {
                hand.event(Event::FileTouched(file()));
                hand.end(LOOK, sees_page(DiskSeen::FolderNotPresent));
            }
            hand.event(Event::Ended(late, Ended(listing(&[&old]))));
            let told = hand.sync.notices();
            assert!(
                told.iter().any(|n| n.what == What::VaultNotThere),
                "{listed_later}: {told:?}"
            );
        }
    }

    // All cases, not drawn ones: a save that ends before its retry starts, one
    // that ends beside it, a retry that fails at once, and a change in the time
    // of the first one.
    #[test]
    fn saves_that_always_end_late_come_to_rest() {
        let (old, new) = (shown("A", 1), shown("B", 2));
        for kind in [SAVE_STORE, SAVE_RECORDS] {
            for (takes, saves, retry_fails) in [
                (33, 1, false),
                (40, 2, false),
                (80, 2, false),
                (40, 2, true),
            ] {
                for change in [false, true] {
                    let case =
                        format!("{kind} {takes} s, retry fails {retry_fails}, change {change}");
                    let mut hand = Hand::start(Loaded {
                        files: vec![record(&old)],
                        ..Loaded::default()
                    });
                    let fails = |hand: &Hand, age| {
                        retry_fails
                            && (1..takes).contains(&age)
                            && beside_a_hung_one(hand, kind, age)
                    };
                    let no = || Reason("no".into());
                    let end = |hand: &Hand, work: &Work, age: u64| match work {
                        Work::Look(_) => Some(sees_page(DiskSeen::Text(new.clone()))),
                        Work::Scan { .. } => Some(listing(&[&new])),
                        Work::Job(Job::TakeIn(_)) => Some(synced(&new)),
                        Work::Job(_) => Some(waits()),
                        Work::SaveStore(_) if kind == SAVE_STORE && fails(hand, age) => {
                            Some(End::SaveStore(Err(no())))
                        }
                        Work::SaveRecords(_) if kind == SAVE_RECORDS && fails(hand, age) => {
                            Some(End::SaveRecords(Err(crate::record::RecordError(no()))))
                        }
                        Work::SaveStore(_) if kind == SAVE_RECORDS || age >= takes => {
                            let no = hand.sync.num_of(STORE_NOW, "Global", "no").expect("a row");
                            Some(End::SaveStore(Ok(ChangeNo(
                                u64::try_from(no).expect("fits"),
                            ))))
                        }
                        Work::SaveRecords(_) if kind == SAVE_STORE || age >= takes => {
                            Some(End::SaveRecords(Ok(())))
                        }
                        _ => None,
                    };
                    if kind == SAVE_STORE {
                        hand.event(page_changed(1));
                    }
                    goes_on(&mut hand, 10, end);
                    if change {
                        hand.event(page_changed(2));
                    }
                    goes_on(&mut hand, 600, end);
                    assert!(
                        hand.sync.at_rest(),
                        "{case}: {:?}\n{}",
                        hand.sync.not_at_rest(),
                        hand.table()
                    );
                    assert!(
                        hand.sync.notices().is_empty(),
                        "{case}: {:?}",
                        hand.sync.notices()
                    );
                    let more = if change { 2 } else { 0 };
                    assert!(
                        hand.started(kind) <= saves + more,
                        "{case}\n{}",
                        hand.table()
                    );
                }
            }
        }
    }

    // Example, not a PBT: if the page has its file before the write is the
    // whole input.
    #[test]
    fn a_write_that_lands_late_closes_its_open_write() {
        let (old, written) = (shown("A", 1), shown("C", 3));
        for first in [false, true] {
            let slot = SlotName("s1".into());
            let change = if first {
                FileChange::New {
                    path: file(),
                    text: "C".into(),
                }
            } else {
                FileChange::Exchange {
                    path: file(),
                    expect: old.clone(),
                    text: "C".into(),
                }
            };
            let opened = FileRecord {
                base: if first { Base::None } else { record(&old).base },
                open_write: Some(crate::record::OpenWrite {
                    change,
                    lines: BTreeSet::new(),
                    slot,
                }),
                ..record(&old)
            };
            let files = if first {
                Vec::new()
            } else {
                vec![record(&old)]
            };
            let mut hand = Hand::start(Loaded {
                files,
                ..Loaded::default()
            });
            hand.end(
                SCAN,
                if first {
                    listing(&[])
                } else {
                    listing(&[&old])
                },
            );
            hand.event(page_changed(1));
            hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
            if !first {
                hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
            }
            hangs(&mut hand, WRITE_OUT);
            hand.end(
                WRITE_OUT,
                End::Job(Box::new(JobEnd {
                    opened_slot: row_of_open_write(&opened, at(1), &Words),
                    opened: Some(opened),
                    seen: Some(DiskSeen::Text(written.clone())),
                    after: Some(After {
                        changes: vec![RecordChange::Record(Arc::new(record(&written)))],
                        ..After::default()
                    }),
                    ..JobEnd::default()
                })),
            );
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            assert_eq!(
                *hand.sync.records[&file()],
                record(&written),
                "first {first}\n{}",
                hand.table()
            );
            assert_eq!(
                (hand.started(TAKE_IN), hand.started(WRITE_OUT)),
                (0, 1),
                "{}",
                hand.table()
            );
            if !first {
                hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Stamp(old.stamp)));
            }
            // The user puts the old text back.
            hand.event(Event::FileTouched(file()));
            // A look from before the late end counts only as a hint.
            while hand.open.iter().any(|e| matches!(e.work, Work::Look(_))) {
                hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
            }
            assert_eq!(hand.started(TAKE_IN), 1, "{}", hand.table());
        }
    }

    // All cases, not drawn ones: if the write began on the disk before its job
    // stopped at the time limit.
    #[test]
    fn a_write_that_stopped_before_its_first_step_leaves_no_open_write() {
        let (old, written, edited) = (shown("A", 1), shown("C", 3), shown("B", 4));
        for began in [false, true] {
            let open = FileRecord {
                open_write: Some(crate::record::OpenWrite {
                    change: FileChange::Exchange {
                        path: file(),
                        expect: old.clone(),
                        text: "C".into(),
                    },
                    lines: BTreeSet::new(),
                    slot: SlotName("s1".into()),
                }),
                ..record(&old)
            };
            let opened = FileRecord {
                open_write: open.open_write.clone().filter(|_| began),
                ..open.clone()
            };
            let mut hand = Hand::start(Loaded {
                files: vec![record(&old)],
                ..Loaded::default()
            });
            hand.end(SCAN, listing(&[&old]));
            hand.event(page_changed(1));
            hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
            hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
            hangs(&mut hand, WRITE_OUT);
            hand.end(
                WRITE_OUT,
                End::Job(Box::new(JobEnd {
                    opened_slot: row_of_open_write(&open, at(1), &Words),
                    opened: Some(opened.clone()),
                    seen: Some(DiskSeen::Text(if began { &written } else { &old }.clone())),
                    failed: Some(Reason("the job took too long".into())),
                    ..JobEnd::default()
                })),
            );
            let case = format!("began {began}");
            // A restart reads the record of the last save that held one.
            let mut on_disk = None;
            while let Some(at) = hand
                .open
                .iter()
                .position(|e| matches!(e.work, Work::SaveRecords(_)))
            {
                if let Work::SaveRecords(changes) = &hand.open[at].work {
                    on_disk = changes
                        .iter()
                        .rev()
                        .find_map(|c| match c {
                            RecordChange::Record(r) if r.file == file() => Some(r.clone()),
                            _ => None,
                        })
                        .or(on_disk);
                }
                let id = hand.open.remove(at).id;
                hand.event(Event::Ended(id, Ended(End::SaveRecords(Ok(())))));
            }
            let open_on_disk = on_disk.as_ref().map(|r| r.open_write.is_some());
            if began {
                assert_ne!(open_on_disk, Some(false), "{case}\n{}", hand.table());
            } else {
                assert_eq!(
                    on_disk.as_deref(),
                    Some(&opened),
                    "{case}\n{}",
                    hand.table()
                );
            }
            assert_eq!(
                *hand.sync.records[&file()],
                opened,
                "{case}\n{}",
                hand.table()
            );
            // A program changes the file: its take-in starts from this record.
            hand.event(Event::FileTouched(file()));
            for _ in 0..8 {
                if hand
                    .open
                    .iter()
                    .any(|e| matches!(e.work, Work::Job(Job::TakeIn(_))))
                {
                    break;
                }
                let Some(e) = hand.open.first() else {
                    hand.clock += 1;
                    hand.event(Event::Due);
                    continue;
                };
                let end = match &e.work {
                    Work::Look(_) => sees_page(DiskSeen::Text(edited.clone())),
                    Work::LookSlot { .. } => End::LookSlot(SlotSeen::Empty),
                    Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                    other => panic!("{case}: {other:?}\n{}", hand.table()),
                };
                let id = hand.open.remove(0).id;
                hand.event(Event::Ended(id, Ended(end)));
            }
            let given = hand
                .open
                .iter()
                .find(|e| matches!(e.work, Work::Job(Job::TakeIn(_))))
                .and_then(|e| e.given.as_ref())
                .unwrap_or_else(|| panic!("{case}: no take-in\n{}", hand.table()));
            let given_open = given.record.as_ref().map(|r| r.open_write.is_some());
            assert_eq!(given_open, Some(began), "{case}\n{}", hand.table());
        }
    }

    // All cases, not drawn ones: the mark before, and if the store refused.
    #[test]
    fn a_take_in_that_ends_late_leaves_the_record_as_one_in_time() {
        let (old, new) = (shown("A", 1), shown("B", 2));
        let mark = |text| Some(TakenText::Known(TextHash::of(text)));
        for before in [None, mark("B"), mark("C"), Some(TakenText::NotKnown)] {
            for landed in [true, false] {
                let loaded = FileRecord {
                    being_taken_in: before,
                    ..record(&old)
                };
                let mut hand = Hand::start(Loaded {
                    files: vec![loaded.clone()],
                    ..Loaded::default()
                });
                hand.end(LOOK, sees_page(DiskSeen::Text(new.clone())));
                hand.end(SCAN, listing(&[&new]));
                let given = hand.open[hand.position(TAKE_IN)]
                    .given
                    .clone()
                    .expect("a job");
                *given.applying.lock().expect("no panic") = mark("B");
                hangs(&mut hand, TAKE_IN);
                hand.end(
                    TAKE_IN,
                    End::Job(Box::new(JobEnd {
                        marked: Some(TakenText::Known(TextHash::of("B")).over(before)),
                        seen: Some(DiskSeen::Text(new.clone())),
                        failed: (!landed).then(|| Reason("no".into())),
                        after: landed.then(|| After {
                            changes: vec![RecordChange::Record(Arc::new(record(&new)))],
                            ..After::default()
                        }),
                        ..JobEnd::default()
                    })),
                );
                while hand
                    .open
                    .iter()
                    .any(|e| matches!(e.work, Work::SaveRecords(_)))
                {
                    hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
                }
                let expected = if landed { record(&new) } else { loaded };
                let case = format!("before {before:?}, landed {landed}\n{}", hand.table());
                assert_eq!(*hand.sync.records[&file()], expected, "{case}");
                assert_eq!(
                    hand.sync.marked.get(&file()).copied(),
                    expected.being_taken_in,
                    "{case}"
                );
                assert_eq!(hand.started(TAKE_IN), 1, "{case}");
            }
        }
    }

    // Example, not a PBT: the ways of one text through its take-in are a closed
    // list.
    #[test]
    fn a_text_in_a_slot_is_told_only_while_something_holds_it() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Way {
            Taken,
            JobFails,
            JobDecidesNothing,
            JobHangs,
            NoVault,
        }
        use Way::*;
        for way in [Taken, JobFails, JobDecidesNothing, JobHangs, NoVault] {
            let on_disk = shown("A", 1);
            let row = slot_row("s1", 0);
            let news = shown("C", 3);
            let mut hand = Hand::start(Loaded {
                files: vec![record(&on_disk)],
                slots: vec![row.clone()],
                ..Loaded::default()
            });
            let told = |hand: &Hand| {
                let what = What::TextWaitsInSlot(row.name.clone());
                hand.sync.notices().iter().any(|n| n.what == what)
            };
            hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Stamp(news.stamp)));
            assert!(!told(&hand), "{way:?}: the text can still change");
            if way == NoVault {
                hand.end(SCAN, End::Scan(Err(ListError::FolderNotPresent)));
                assert!(told(&hand), "{way:?}\n{}", hand.table());
                continue;
            }
            hand.clock = 2;
            hand.event(Event::Due);
            assert!(!told(&hand), "{way:?}: its job runs");
            let ended = |failed: Option<Reason>, changes: Vec<RecordChange>| {
                let after = failed.is_none().then(|| After {
                    changes,
                    ..After::default()
                });
                End::Job(Box::new(JobEnd {
                    after,
                    failed,
                    ..JobEnd::default()
                }))
            };
            match way {
                Taken => {}
                JobFails => hand.end(TAKE_SLOT, ended(Some(Reason("no".into())), Vec::new())),
                JobDecidesNothing => hand.end(TAKE_SLOT, ended(None, Vec::new())),
                JobHangs => hangs(&mut hand, TAKE_SLOT),
                NoVault => unreachable!("done above"),
            }
            assert_eq!(told(&hand), way != Taken, "{way:?}\n{}", hand.table());
            if matches!(way, JobFails | JobDecidesNothing) {
                hand.clock += 6;
                hand.event(Event::Due);
                hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Stamp(news.stamp)));
                assert_eq!(hand.started(TAKE_SLOT), 2, "{way:?}\n{}", hand.table());
                assert!(told(&hand), "{way:?}: the next try did not end yet");
            }
            let taken = SlotRow {
                decided: (news.stamp, TextHash::of(&news.text)),
                ..row.clone()
            };
            hand.end(TAKE_SLOT, ended(None, vec![RecordChange::Slot(taken)]));
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            assert!(!told(&hand), "{way:?}\n{}", hand.table());
        }
    }

    // Example, not a PBT: one order of the ends is the whole input.
    #[test]
    fn a_take_in_of_a_slot_that_lands_late_is_not_done_again() {
        let row = slot_row("s1", 0);
        let news = shown("C", 3);
        let mut hand = Hand::start(Loaded {
            files: vec![record(&shown("A", 1))],
            slots: vec![row.clone()],
            ..Loaded::default()
        });
        hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Stamp(news.stamp)));
        hand.clock = 2;
        hand.event(Event::Due);
        let given = hand.open[hand.position(TAKE_SLOT)]
            .given
            .clone()
            .expect("a job");
        *given.applying.lock().expect("no panic") = Some(TakenText::Known(TextHash::of("C")));
        hangs(&mut hand, TAKE_SLOT);
        let taken = SlotRow {
            old: Base::Known {
                text: "C".into(),
                stamp: Some(news.stamp),
            },
            decided: (news.stamp, TextHash::of("C")),
            ..row
        };
        hand.end(
            TAKE_SLOT,
            End::Job(Box::new(JobEnd {
                marked: Some(TakenText::Known(TextHash::of("C"))),
                after: Some(After {
                    changes: vec![RecordChange::Slot(taken.clone())],
                    ..After::default()
                }),
                ..JobEnd::default()
            })),
        );
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        assert_eq!(hand.sync.slots[&taken.name], taken);
        assert_eq!(hand.sync.records[&file()].being_taken_in, None);
        assert!(hand.sync.marked.is_empty(), "{:?}", hand.sync.marked);
        // An open look would hold the next take-in back.
        hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Stamp(news.stamp)));
        hand.clock += 6;
        hand.event(Event::Due);
        assert_eq!(hand.started(TAKE_SLOT), 1, "{}", hand.table());
    }

    // Example, not a PBT: one order of the ends is the whole input.
    #[test]
    fn an_answer_that_was_carried_out_late_is_not_carried_out_again() {
        let (mut hand, _) = answered();
        hangs(&mut hand, GIVE_ANSWER);
        hand.end(GIVE_ANSWER, synced(&shown("C", 3)));
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        hand.clock += 6;
        hand.event(Event::Due);
        assert_eq!(hand.started(GIVE_ANSWER), 1, "{}", hand.table());
    }

    // All cases, not drawn ones: how the first look at the other slot ends.
    #[test]
    fn a_slot_is_taken_in_only_after_the_first_look_at_each_slot_of_its_page() {
        let other = slot_row("s2", 0);
        for (end, starts_at) in [
            (Some(SlotSeen::Stamp(other.decided.0)), 7),
            (Some(SlotSeen::Unreadable(Reason("no".into()))), 7),
            (None, 10),
        ] {
            let mut hand = Hand::start(Loaded {
                files: vec![record(&shown("A", 1))],
                slots: vec![slot_row("s1", 0), other.clone()],
                ..Loaded::default()
            });
            let case = format!("{end:?}");
            let mut end = end;
            while hand.started(TAKE_SLOT) == 0 {
                assert!(hand.clock <= starts_at, "{case}\n{}", hand.table());
                hand.event(Event::Due);
                // No write of the page starts before the take-in.
                while hand.open.iter().any(|e| matches!(e.work, Work::Look(_))) {
                    hand.end(LOOK, sees_page(DiskSeen::Unreadable(Reason("no".into()))));
                }
                let of = |name| move |e: &Effect| matches!(&e.work, Work::LookSlot { slot, .. } if slot.0 == name);
                if let Some(at) = hand.open.iter().position(of("s1")) {
                    let id = hand.open.remove(at).id;
                    hand.event(Event::Ended(
                        id,
                        Ended(End::LookSlot(SlotSeen::Stamp(shown("C", 3).stamp))),
                    ));
                }
                if hand.clock == 7
                    && let Some(seen) = end.take()
                {
                    let at = hand.open.iter().position(of("s2")).expect("the first look");
                    let id = hand.open.remove(at).id;
                    hand.event(Event::Ended(id, Ended(End::LookSlot(seen))));
                }
                hand.clock += 1;
            }
            assert_eq!(hand.clock, starts_at + 1, "{case}\n{}", hand.table());
            assert_eq!(hand.running(TAKE_SLOT).subject, "s1", "{case}");
        }
    }

    // Example, not a PBT: one order of the ends is the whole input.
    #[test]
    fn no_second_write_of_a_page_starts_beside_its_first_one_that_hangs() {
        let new = shown("A", 1);
        let mut hand = Hand::start(Loaded::default());
        hand.end(SCAN, listing(&[]));
        hand.event(page_changed(1));
        hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
        hand.clock = 11;
        hand.event(Event::Due);
        hand.event(Event::FileTouched(file()));
        hand.end(LOOK, sees_page(DiskSeen::Text(new.clone())));
        hand.end(SCAN, listing(&[&new]));
        hand.end(TAKE_IN, synced(&new));
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        hand.event(page_changed(2));
        assert_eq!(hand.started(WRITE_OUT), 1, "{}", hand.table());
        hand.end(WRITE_OUT, End::Job(Box::default()));
        assert_eq!(hand.started(WRITE_OUT), 2, "{}", hand.table());
    }

    // All cases, not drawn ones: how the retry ends. The first save holds one
    // of two changes and ends good after 40 s.
    #[test]
    fn a_late_good_save_ends_no_change_that_it_did_not_hold() {
        let line = |id: &str| LineId::parse(id).expect("an id");
        let overruled = crate::record::Overruled::Place;
        let notes = ["block:l1", "block:l2"].map(|id| LineNote::Overruled {
            line: line(id),
            what: overruled,
        });
        for retry_fails in [false, true] {
            let mut hand = Hand::start(Loaded {
                notes: notes.to_vec(),
                ..Loaded::default()
            });
            let on_disk = std::cell::RefCell::new(None);
            let end = |hand: &Hand, work: &Work, age: u64| match work {
                Work::Scan { .. } => Some(listing(&[])),
                Work::SaveStore(_) => Some(End::SaveStore(Ok(ChangeNo(0)))),
                Work::SaveRecords(_)
                    if retry_fails && age >= 1 && beside_a_hung_one(hand, SAVE_RECORDS, age) =>
                {
                    Some(End::SaveRecords(Err(crate::record::RecordError(Reason(
                        "no".into(),
                    )))))
                }
                Work::SaveRecords(changes) if age >= 40 => {
                    on_disk.replace(Some(changes.clone()));
                    Some(End::SaveRecords(Ok(())))
                }
                _ => None,
            };
            for id in ["block:l1", "block:l2"] {
                hand.event(Event::Close(
                    About::Line(line(id)),
                    What::Overruled(overruled),
                ));
                goes_on(&mut hand, 10, end);
            }
            goes_on(&mut hand, 300, end);
            assert_eq!(
                on_disk.take(),
                Some(vec![RecordChange::Notes(Vec::new())]),
                "{retry_fails}"
            );
            assert!(
                hand.sync.at_rest(),
                "{retry_fails} {:?}",
                hand.sync.not_at_rest()
            );
            assert_eq!(hand.sync.notices(), [], "{retry_fails}");
            assert!(
                hand.started(SAVE_RECORDS) <= 4,
                "{retry_fails}\n{}",
                hand.table()
            );
        }
    }

    // All cases, not drawn ones: what ended between the hang of a save and its
    // good end.
    #[test]
    fn the_notes_are_those_of_the_newest_save_that_landed() {
        let overruled = crate::record::Overruled::Place;
        let line = |no: usize| LineId::parse(&format!("block:l{no}")).expect("an id");
        let notes = [1, 2, 3].map(|no| LineNote::Overruled {
            line: line(no),
            what: overruled,
        });
        let (old, new) = (shown("A", 1), shown("B", 2));
        for (case, expected) in [
            ("its retry failed", &notes[1..]),
            ("its retry held more and failed", &notes[1..]),
            ("a later save of other changes was good", &notes[1..]),
        ] {
            let other = case.starts_with("a later save");
            let mut hand = Hand::start(Loaded {
                files: vec![record(&old)],
                notes: if other { Vec::new() } else { notes.to_vec() },
                ..Loaded::default()
            });
            let close = |hand: &mut Hand, no| {
                hand.event(Event::Close(
                    About::Line(line(no)),
                    What::Overruled(overruled),
                ))
            };
            if other {
                hand.end(LOOK, sees_page(DiskSeen::Text(new.clone())));
                hand.end(SCAN, listing(&[&new]));
                hand.end(
                    TAKE_IN,
                    End::Job(Box::new(JobEnd {
                        seen: Some(DiskSeen::Text(new.clone())),
                        after: Some(After {
                            changes: vec![
                                RecordChange::Record(Arc::new(record(&new))),
                                RecordChange::Notes(notes.to_vec()),
                            ],
                            ..After::default()
                        }),
                        ..JobEnd::default()
                    })),
                );
            } else {
                close(&mut hand, 1);
            }
            let late = hand.open.remove(hand.position(SAVE_RECORDS)).id;
            hand.clock = 31;
            hand.event(Event::Due);
            assert!(hand.sync.running[&late].hung, "{case}");
            if other {
                close(&mut hand, 1);
                hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            } else {
                if case.contains("held more") {
                    close(&mut hand, 2);
                }
                hand.clock = 36;
                hand.event(Event::Due);
                hand.end(
                    SAVE_RECORDS,
                    End::SaveRecords(Err(crate::record::RecordError(Reason("no".into())))),
                );
            }
            hand.event(Event::Ended(late, Ended(End::SaveRecords(Ok(())))));
            assert_eq!(&*hand.sync.notes, expected, "{case}");
        }
    }

    /// The next listings, of which the first can have begun before now.
    fn lists(hand: &mut Hand, end: impl Fn() -> End) {
        for _ in 0..2 {
            hand.clock += 6;
            hand.event(Event::Due);
            while hand
                .open
                .iter()
                .any(|e| matches!(e.work, Work::Scan { .. }))
            {
                hand.end(SCAN, end());
            }
        }
    }

    // All cases, not drawn ones: a third save starts only after one of two
    // ended.
    #[test]
    fn records_whose_save_hangs_are_told_when_the_vault_is_back() {
        let gone = Notice {
            about: crate::notice::About::Vault,
            what: What::VaultNotThere,
            question: None,
        };
        let new = shown("B", 2);
        for hung in [1, 2] {
            let mut hand = Hand::start(Loaded {
                files: vec![record(&shown("A", 1))],
                ..Loaded::default()
            });
            hand.end(LOOK, sees_page(DiskSeen::Text(new.clone())));
            hand.end(SCAN, listing(&[&new]));
            hand.end(TAKE_IN, synced(&new));
            for clock in [31, 36, 67].into_iter().take(2 * hung - 1) {
                hand.clock = clock;
                hand.event(Event::Due);
            }
            let hang = |hand: &Hand| {
                hand.sync
                    .running
                    .values()
                    .filter(|r| r.hung && *r.transition == *SAVE_RECORDS)
                    .count()
            };
            assert_eq!(hang(&hand), hung, "{}", hand.table());
            a_look_finds_the_vault_gone(&mut hand);
            assert_eq!(hand.sync.notices(), std::slice::from_ref(&gone), "{hung}");
            lists(&mut hand, || listing(&[&new]));
            assert_eq!(hang(&hand), hung, "{}", hand.table());
            let told = Notice {
                about: crate::notice::About::Vault,
                what: What::RecordNotSaved(Reason("SaveRecords hangs".into())),
                question: None,
            };
            assert_eq!(hand.sync.notices(), [told], "{hung}");
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            assert_eq!(hand.sync.notices(), [], "{hung}");
        }
    }

    // All cases, not drawn ones: if the listing ends in its time limit.
    #[test]
    fn a_vault_that_cannot_be_listed_is_there() {
        use crate::notice::About;
        let tells = |about, what| Notice {
            about,
            what,
            question: None,
        };
        let gone = tells(About::Vault, What::VaultNotThere);
        let no = || Reason("no permission".into());
        let unreadable = || End::Scan(Err(ListError::Unreadable(no())));
        for late in [false, true] {
            let mut hand = Hand::start(Loaded::default());
            hand.end(SCAN, End::Scan(Err(ListError::FolderNotPresent)));
            hand.clock = 6;
            hand.event(Event::Due);
            if late {
                hand.clock = 67;
                hand.event(Event::Due);
                assert!(hand.running(SCAN).hung, "{}", hand.table());
            }
            assert_eq!(
                hand.sync.notices(),
                std::slice::from_ref(&gone),
                "late {late}"
            );
            hand.end(SCAN, unreadable());
            assert_eq!(
                hand.sync.notices(),
                [tells(About::Vault, What::CannotRead(no()))],
                "late {late}"
            );
            lists(&mut hand, || listing(&[]));
            assert_eq!(hand.sync.notices(), [], "late {late}");
            assert!(
                hand.sync.at_rest(),
                "late {late}: {:?}",
                hand.sync.not_at_rest()
            );
        }
        let mut hand = Hand::start(Loaded::default());
        a_look_finds_the_vault_gone(&mut hand);
        hand.end(SCAN, unreadable());
        assert_eq!(
            hand.sync.notices(),
            [gone],
            "it began before the vault went"
        );
    }

    // All cases, not drawn ones: a take-in that failed starts again only when a
    // look found its file since the vault went.
    #[test]
    fn a_failure_stands_while_no_new_try_can_start() {
        use crate::notice::About;
        let tells = |about, what| Notice {
            about,
            what,
            question: None,
        };
        let no = || Reason("no".into());
        let new = shown("B", 2);
        for own in [false, true] {
            let mut hand = Hand::start(Loaded {
                files: vec![record(&shown("A", 1))],
                ..Loaded::default()
            });
            hand.end(LOOK, sees_page(DiskSeen::Text(new.clone())));
            hand.end(SCAN, listing(&[&new]));
            hand.end(
                TAKE_IN,
                End::Job(Box::new(JobEnd {
                    failed: Some(no()),
                    ..JobEnd::default()
                })),
            );
            let failure = tells(About::File(file()), What::WriteWaits(no()));
            assert_eq!(
                hand.sync.notices(),
                std::slice::from_ref(&failure),
                "own {own}"
            );
            if own {
                hand.event(Event::FileTouched(file()));
                hand.end(LOOK, sees_page(DiskSeen::FolderNotPresent));
            } else {
                a_look_finds_the_vault_gone(&mut hand);
            }
            lists(&mut hand, || End::Scan(Err(ListError::Unreadable(no()))));
            assert_eq!(
                hand.started(TAKE_IN),
                2 - usize::from(own),
                "{}",
                hand.table()
            );
            let mut told = vec![tells(About::Vault, What::CannotRead(no()))];
            told.extend(own.then_some(failure));
            assert_eq!(hand.sync.notices(), told, "own {own}");
        }
    }

    // Example, not a PBT: the late failure of a save whose retry was good.
    #[test]
    fn a_late_failure_of_a_store_save_tells_nothing_when_all_is_saved() {
        let mut hand = Hand::start(Loaded::default());
        hand.end(SCAN, listing(&[]));
        hand.event(page_changed(1));
        let late = hand.open.remove(hand.position(SAVE_STORE)).id;
        for clock in [31, 36] {
            hand.clock = clock;
            hand.event(Event::Due);
        }
        hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
        hand.end(WRITE_OUT, synced(&shown("A", 1)));
        hand.event(Event::Ended(
            late,
            Ended(End::SaveStore(Err(Reason("no".into())))),
        ));
        assert!(hand.sync.notices().is_empty(), "{:?}", hand.sync.notices());
    }

    // Example, not a PBT: the time is the whole input.
    #[test]
    fn a_take_in_that_hangs_holds_back_no_first_file_of_a_page() {
        let new = shown("A", 1);
        let mut hand = Hand::start(Loaded::default());
        hand.end(SCAN, listing(&[&new]));
        hand.end(LOOK, sees_page(DiskSeen::Text(new)));
        hand.event(page_changed(1));
        assert_eq!(
            (hand.started(TAKE_IN), hand.started(WRITE_OUT)),
            (1, 0),
            "{}",
            hand.table()
        );
        hand.clock = 11;
        hand.event(Event::Due);
        assert_eq!(hand.started(WRITE_OUT), 1, "{}", hand.table());
    }

    // Example, not a PBT: the listing that fails is the whole input.
    #[test]
    fn a_listing_that_failed_is_owed_until_a_good_one() {
        for error in [
            ListError::FolderNotPresent,
            ListError::Unreadable(Reason("no".into())),
        ] {
            let mut hand = Hand::start(Loaded::default());
            hand.end(SCAN, End::Scan(Err(error)));
            assert_eq!(hand.sync.notices().len(), 1, "{:?}", hand.sync.notices());
            assert!(
                !hand.sync.at_rest(),
                "the notice can end without an event\n{}",
                hand.table()
            );
            hand.clock = 6;
            hand.event(Event::Due);
            hand.end(
                SCAN,
                End::Scan(Ok(Listing {
                    files: Vec::new(),
                    still: true,
                    ..Listing::default()
                })),
            );
            assert!(hand.sync.notices().is_empty(), "{:?}", hand.sync.notices());
            assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());
        }
    }

    // Example, not a PBT: the order of the ends of two saves of one file is the
    // whole input.
    #[test]
    fn a_save_of_a_record_that_ends_after_its_retry_is_no_news() {
        let old = shown("A", 1);
        let mut hand = Hand::start(Loaded {
            files: vec![record(&old)],
            ..Loaded::default()
        });
        hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
        hand.end(
            WRITE_OUT,
            End::Job(Box::new(JobEnd {
                seen: Some(DiskSeen::Text(old.clone())),
                after: Some(After {
                    changes: vec![RecordChange::Record(Arc::new(record(&old)))],
                    ..After::default()
                }),
                ..JobEnd::default()
            })),
        );
        let late = hand.open.remove(hand.position(SAVE_RECORDS)).id;
        for clock in [31, 36] {
            hand.clock = clock;
            hand.event(Event::Due);
        }
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        assert_eq!(hand.started(SAVE_RECORDS), 2, "{}", hand.table());
        hand.event(Event::Ended(late, Ended(End::SaveRecords(Ok(())))));
        assert_eq!(hand.started(SAVE_RECORDS), 2, "{}", hand.table());
        assert!(
            !hand.sync.not_at_rest().iter().any(|w| w.contains("Save")),
            "{:?}",
            hand.sync.not_at_rest()
        );
    }

    fn refused(on_disk: &Shown, page_of_store: Option<&str>) -> FileRecord {
        FileRecord {
            base: Base::None,
            refusal: Some(crate::record::Refusal {
                cause: crate::record::Cause::NoPage(Reason("a bad line".into())),
                saw: Some(TextHash::of(&on_disk.text)),
                names: Default::default(),
                page: page_of_store.map(TextHash::of),
            }),
            ..record(on_disk)
        }
    }

    /// The write of a page that Holon does not write now.
    fn waits() -> End {
        End::Job(Box::new(JobEnd {
            after: Some(After::default()),
            ..JobEnd::default()
        }))
    }

    fn saves(on_disk: &Shown, record: FileRecord) -> End {
        End::Job(Box::new(JobEnd {
            seen: Some(DiskSeen::Text(on_disk.clone())),
            after: Some(After {
                changes: vec![RecordChange::Record(Arc::new(record))],
                ..After::default()
            }),
            ..JobEnd::default()
        }))
    }

    // Example, not a PBT: what the job read and how the next one ends are the
    // whole input.
    #[test]
    fn a_page_that_gets_no_file_is_told_once_and_waits_for_its_next_version() {
        let cause = crate::record::Cause::NoPath(Reason("no title".into()));
        let refusal = |seen: &Option<DiskSeen>| {
            End::Job(Box::new(JobEnd {
                seen: seen.clone(),
                refused: Some(cause.clone()),
                after: Some(After::default()),
                ..JobEnd::default()
            }))
        };
        let told = Notice {
            about: crate::notice::About::Page(page()),
            what: What::Refused(cause.clone()),
            question: None,
        };
        let new = shown("A", 1);
        let waits = End::Job(Box::new(JobEnd {
            after: Some(After::default()),
            ..JobEnd::default()
        }));
        for (seen, good) in [
            (None, synced(&new)),
            (Some(DiskSeen::Unreadable(Reason("no".into()))), waits),
        ] {
            let mut hand = Hand::start(Loaded::default());
            hand.end(SCAN, listing(&[]));
            let failed = JobEnd {
                failed: Some(Reason("no".into())),
                ..JobEnd::default()
            };
            for no in 1..=2 {
                hand.event(page_changed(no));
                hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(no))));
                hand.end(WRITE_OUT, refusal(&seen));
                assert_eq!(hand.sync.notices(), vec![told.clone()], "{}", hand.table());
                assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());
                hand.clock += 60;
                hand.event(Event::Due);
                assert_eq!(
                    hand.started(WRITE_OUT),
                    usize::try_from(no).expect("fits"),
                    "{}",
                    hand.table()
                );
            }
            hand.event(page_changed(3));
            hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(3))));
            hand.end(WRITE_OUT, End::Job(Box::new(failed)));
            assert!(
                hand.sync.notices().contains(&told),
                "{:?}",
                hand.sync.notices()
            );
            hand.clock += 6;
            hand.event(Event::Due);
            hand.end(WRITE_OUT, good);
            assert!(hand.sync.notices().is_empty(), "{:?}", hand.sync.notices());
        }
        let mut hand = Hand::start(Loaded::default());
        hand.end(SCAN, listing(&[]));
        hand.event(page_changed(1));
        hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
        hand.end(WRITE_OUT, refusal(&None));
        hand.event(Event::FileTouched(file()));
        hand.end(LOOK, sees_page(DiskSeen::Text(new.clone())));
        hand.clock += 5;
        hand.event(Event::Due);
        hand.end(SCAN, listing(&[&new]));
        hand.end(TAKE_IN, synced(&new));
        assert!(hand.sync.notices().is_empty(), "{:?}", hand.sync.notices());
    }

    // Example, not a PBT: the state of the page that was refused is the whole
    // input.
    #[test]
    fn a_new_file_that_is_refused_for_its_page_is_the_file_of_the_page() {
        let new = shown("A", 1);
        for page_of_store in [Some("bad"), None] {
            let mut hand = Hand::start(Loaded::default());
            hand.event(page_changed(1));
            hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
            hand.end(SCAN, listing(&[&new]));
            hand.end(LOOK, sees_page(DiskSeen::Text(new.clone())));
            let page = page_of_store
                .map_or(PageId::parse("block:of-the-path").expect("an id"), |_| {
                    page()
                });
            let first = FileRecord {
                page,
                ..refused(&new, page_of_store)
            };
            hand.end(TAKE_IN, saves(&new, first));
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            if page_of_store.is_none() {
                assert_eq!(hand.started(TAKE_IN), 1, "{}", hand.table());
                assert_eq!(hand.started(WRITE_OUT), 1, "{}", hand.table());
                continue;
            }
            // The first job did not know its page, so it is decided once more.
            hand.end(TAKE_IN, saves(&new, refused(&new, page_of_store)));
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            assert!(
                hand.sync.at_rest(),
                "{:?}\n{}",
                hand.sync.not_at_rest(),
                hand.table()
            );
            hand.event(page_changed(2));
            hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(2))));
            assert_eq!(
                (hand.started(TAKE_IN), hand.started(WRITE_OUT)),
                (3, 0),
                "{}",
                hand.table()
            );
            hand.end(TAKE_IN, synced(&new));
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            assert!(hand.sync.notices().is_empty(), "{:?}", hand.sync.notices());
        }
    }

    // Example, not a PBT: the text that names another page is the whole input.
    #[test]
    fn a_page_whose_refused_file_names_another_page_gets_a_file_of_its_own() {
        let (new, other) = (shown("A", 1), shown("B", 2));
        let mut hand = Hand::start(Loaded {
            files: vec![refused(&new, Some("bad"))],
            ..Loaded::default()
        });
        hand.event(Event::FeedRestarted {
            pages: vec![page()],
        });
        hand.end(LOOK, sees_page(DiskSeen::Text(other.clone())));
        hand.end(SCAN, listing(&[&other]));
        let named = FileRecord {
            page: PageId::parse("block:b").expect("an id"),
            ..record(&other)
        };
        hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(0))));
        hand.end(TAKE_IN, saves(&other, named));
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        assert_eq!(hand.sync.home_of("block:a"), None, "{}", hand.table());
        hand.end(WRITE_OUT, synced(&other));
        while hand
            .open
            .iter()
            .any(|e| matches!(e.work, Work::SaveRecords(_)))
        {
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        }
        assert_eq!(hand.started(WRITE_OUT), 2, "{}", hand.table());
    }

    // Example, not a PBT: the copy is the whole input.
    #[test]
    fn a_refused_copy_of_a_file_does_not_take_the_page_from_the_file() {
        let (on_disk, copy) = (shown("A", 1), shown("B", 2));
        let hand = Hand::start(Loaded {
            files: vec![record(&on_disk)],
            ..Loaded::default()
        });
        let copied = FileKey::parse("copy.org").expect("a path");
        let rows = hand.sync.record_rows(
            &FileRecord {
                file: copied,
                ..refused(&copy, Some("A"))
            },
            "0",
            "0",
        );
        assert!(!rows.iter().any(|(place, _, _)| *place == HOME), "{rows:?}");
    }

    // Example, not a PBT: the record that the file has is the whole input.
    #[test]
    fn a_refused_first_write_takes_no_record_from_another_page() {
        let (old, bad) = (shown("A", 1), shown("B", 2));
        let path_only = FileRecord {
            page: PageId::parse("block:of-the-path").expect("an id"),
            ..refused(&bad, None)
        };
        let synced_before = FileRecord {
            refusal: refused(&bad, Some("A")).refusal,
            ..record(&old)
        };
        let second = PageId::parse("block:b").expect("an id");
        for (has, taken) in [
            (synced_before, false),
            (refused(&bad, Some("bad")), false),
            (path_only, true),
        ] {
            let mut hand = Hand::start(Loaded {
                files: vec![has.clone()],
                ..Loaded::default()
            });
            hand.end(LOOK, sees_page(DiskSeen::Text(bad.clone())));
            hand.end(SCAN, listing(&[&bad]));
            hand.event(Event::StoreChanged {
                doc: StoreDoc::Global,
                no: ChangeNo(1),
                pages: vec![second.clone()],
                from_device: false,
            });
            hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
            let new = FileRecord {
                page: second.clone(),
                ..refused(&bad, Some("the second"))
            };
            hand.end(WRITE_OUT, saves(&bad, new));
            assert_eq!(
                hand.started(SAVE_RECORDS),
                usize::from(taken),
                "{}",
                hand.table()
            );
            let told = Notice {
                about: crate::notice::About::Page(second.clone()),
                what: What::Refused(crate::record::Cause::PathTaken {
                    by: has.page.clone(),
                }),
                question: None,
            };
            assert_eq!(
                hand.sync.notices().contains(&told),
                !taken,
                "{:?}",
                hand.sync.notices()
            );
            if !taken {
                assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());
                assert_eq!(*hand.sync.records[&file()], has);
            }
        }
    }

    // Example, not a PBT: the copy that goes is the whole input.
    #[test]
    fn a_refused_copy_that_went_owes_no_write() {
        let on_disk = shown("A", 1);
        let copied = FileKey::parse("copy.org").expect("a path");
        let copy = FileRecord {
            file: copied.clone(),
            ..refused(&shown("B", 2), Some("A"))
        };
        let mut hand = Hand::start(Loaded {
            files: vec![record(&on_disk), copy],
            ..Loaded::default()
        });
        for _ in 0..2 {
            let Work::Look(looked) = &hand.running(LOOK).work else {
                unreachable!("found by its kind")
            };
            let gone = DiskSeen::Gone(crate::file_port::GoneProof {
                folder: String::new(),
            });
            let seen = if *looked == file() {
                DiskSeen::Text(on_disk.clone())
            } else {
                gone
            };
            hand.end(LOOK, sees_page(seen));
        }
        hand.end(SCAN, listing(&[&on_disk]));
        while hand.open.iter().any(|e| matches!(e.work, Work::Look(_))) {
            hand.end(
                LOOK,
                sees_page(DiskSeen::Gone(crate::file_port::GoneProof {
                    folder: String::new(),
                })),
            );
        }
        hand.event(page_changed(2));
        hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(2))));
        while hand.open.iter().any(|e| matches!(e.work, Work::Job(_))) {
            hand.end(WRITE_OUT, synced(&on_disk));
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        }
        hand.clock += 2;
        hand.event(Event::Due);
        hand.end(PROVE_SCAN, listing(&[&on_disk]));
        hand.end(
            LOOK,
            sees_page(DiskSeen::Gone(crate::file_port::GoneProof {
                folder: String::new(),
            })),
        );
        let ends = RecordChange::End {
            file: copied,
            page: page(),
        };
        hand.end(
            TAKE_IN,
            End::Job(Box::new(JobEnd {
                seen: Some(DiskSeen::Gone(crate::file_port::GoneProof {
                    folder: String::new(),
                })),
                after: Some(After {
                    changes: vec![ends],
                    ..After::default()
                }),
                ..JobEnd::default()
            })),
        );
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        hand.end(
            LOOK,
            sees_page(DiskSeen::Gone(crate::file_port::GoneProof {
                folder: String::new(),
            })),
        );
        assert_eq!(hand.started(PAGE_LOST), 0, "{}", hand.table());
        assert!(
            hand.sync.at_rest(),
            "{:?}\n{}",
            hand.sync.not_at_rest(),
            hand.table()
        );
    }

    // Example, not a PBT: who asked for the look, and what it can have missed,
    // are the whole input.
    #[test]
    fn a_file_that_is_still_gone_is_taken_in_again_only_after_news() {
        let on_disk = shown("A", 1);
        let gone = || DiskSeen::Gone(crate::file_port::GoneProof { folder: "".into() });
        let touched = |hand: &mut Hand, disk: DiskSeen| {
            hand.event(Event::FileTouched(file()));
            hand.end(LOOK, sees_page(disk));
        };
        let end_jobs = |hand: &mut Hand| {
            for _ in 0..10 {
                // A lost page stays open: its real end ends the record too.
                let kind = [TAKE_IN, WRITE_OUT].into_iter().find(|kind| {
                    (hand.open.iter()).any(|e| &*hand.sync.running[&e.id].transition == *kind)
                });
                let Some(kind) = kind else { break };
                let end = JobEnd {
                    seen: Some(gone()),
                    after: Some(After::default()),
                    ..JobEnd::default()
                };
                hand.end(kind, End::Job(Box::new(end)));
            }
        };
        for (case, wanted) in [
            ("touched during the job", 1),
            ("touched after the job", 1),
            ("a text came and went", 2),
            ("listed", 2),
            ("listed between two touches", 2),
        ] {
            let mut hand = Hand::start(beside_a_second(Loaded {
                files: vec![record(&on_disk)],
                ..Loaded::default()
            }));
            hand.end(LOOK, sees_page(DiskSeen::Text(on_disk.clone())));
            hand.end(SCAN, listing(&[&on_disk]));
            // Writes and take-ins of the start go in turns.
            let checked = JobEnd {
                path: Some(file()),
                seen: Some(DiskSeen::Text(on_disk.clone())),
                after: Some(After::default()),
                ..JobEnd::default()
            };
            hand.end(WRITE_OUT, End::Job(Box::new(checked)));
            touched(&mut hand, gone());
            assert_eq!(hand.started(TAKE_IN), 1, "{case}\n{}", hand.table());
            match case {
                "touched during the job" => touched(&mut hand, gone()),
                "a text came and went" => {
                    touched(&mut hand, DiskSeen::Text(shown("B", 2)));
                    touched(&mut hand, gone());
                }
                _ => {}
            }
            end_jobs(&mut hand);
            if case == "touched after the job" {
                touched(&mut hand, gone());
            }
            if case.starts_with("listed") {
                hand.clock += 2;
                hand.event(Event::Due);
                let between = case == "listed between two touches";
                if between {
                    hand.event(Event::FileTouched(file()));
                }
                hand.end(PROVE_SCAN, listing(&[]));
                if between {
                    hand.event(Event::FileTouched(file()));
                    hand.end(LOOK, sees_page(gone()));
                }
                hand.end(LOOK, sees_page(gone()));
            }
            end_jobs(&mut hand);
            assert_eq!(
                (
                    hand.started(TAKE_IN),
                    hand.sync.text_of(ON_DISK, file().as_str(), "seen")
                ),
                (wanted, Some("gone".into())),
                "{case}\n{}",
                hand.table()
            );
        }
    }

    // Example, not a PBT: a listing that hangs and a later good one are the
    // whole input.
    #[test]
    fn a_listing_that_hangs_owes_no_proof_after_a_later_good_one() {
        let on_disk = shown("A", 1);
        let there = DiskSeen::Text(on_disk.clone());
        let gone = DiskSeen::Gone(crate::file_port::GoneProof {
            folder: String::new(),
        });
        let owes = |hand: &Hand| {
            let things = hand.sync.things_not_at_rest(usize::MAX);
            things.iter().any(|thing| thing.contains("must prove"))
        };
        let goes_on = |hand: &mut Hand, disk: &DiskSeen, seconds: usize, proves: bool| {
            let text = crate::decide::shown(disk);
            for _ in 0..seconds {
                hand.clock += 1;
                hand.event(Event::Due);
                for _ in 0..20 {
                    let ends = |e: &&Effect| {
                        let run = &hand.sync.running[&e.id];
                        !run.hung && (proves || *run.transition != *PROVE_SCAN)
                    };
                    let Some(effect) = hand.open.iter().find(ends) else {
                        break;
                    };
                    let end = match &effect.work {
                        Work::Look(_) => sees_page(disk.clone()),
                        Work::Scan { .. } => listing(&Vec::from_iter(text)),
                        Work::Job(_) => End::Job(Box::new(JobEnd {
                            path: text.map(|_| file()),
                            seen: Some(disk.clone()),
                            after: Some(After::default()),
                            ..JobEnd::default()
                        })),
                        Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                        other => panic!("{other:?}\n{}", hand.table()),
                    };
                    let id = effect.id;
                    hand.open.retain(|e| e.id != id);
                    hand.event(Event::Ended(id, Ended(end)));
                }
            }
        };
        let mut hand = Hand::start(beside_a_second(Loaded {
            files: vec![record(&on_disk)],
            ..Loaded::default()
        }));
        goes_on(&mut hand, &there, 1, true);
        hand.event(Event::FileTouched(file()));
        goes_on(&mut hand, &gone, 3, false);
        assert_eq!(hand.started(PROVE_SCAN), 1, "{}", hand.table());
        hand.event(Event::FileTouched(file()));
        goes_on(&mut hand, &there, 61, false);
        assert!(hand.running(PROVE_SCAN).hung, "{}", hand.table());
        assert!(owes(&hand), "nothing proved it: {}", hand.table());
        goes_on(&mut hand, &there, 60, true);
        assert!(hand.started(PROVE_SCAN) > 1, "{}", hand.table());
        assert!(hand.running(PROVE_SCAN).hung, "{}", hand.table());
        assert!(!owes(&hand), "{}", hand.table());
    }

    // Example, not a PBT: the two reasons for a listing are the whole input.
    #[test]
    fn a_listing_that_can_find_a_change_is_owed() {
        let mut hand = Hand::start(Loaded::default());
        assert!(!hand.sync.at_rest(), "{}", hand.table());
        hand.event(Event::WatchLost);
        hand.end(SCAN, listing(&[]));
        assert!(!hand.sync.at_rest(), "{}", hand.table());
        hand.end(SCAN, listing(&[]));
        assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());
    }

    // Example, not a PBT: what happened to the other file during the job and
    // how the job ends are the whole input, and all pairs run.
    #[test]
    fn the_memory_has_the_marks_that_a_job_made_in_another_file() {
        let cut: LineId = holon_api::EntityUri::block("cut");
        let text = shown("A", 1);
        let old = FileRecord {
            file: FileKey::parse("b.org").expect("a path"),
            page: PageId::parse("block:b").expect("an id"),
            ..record(&shown("B", 2))
        };
        let newer = FileRecord {
            base: record(&shown("B newer", 3)).base,
            ..old.clone()
        };
        let marks = crate::record::OtherMarks {
            file: old.file.clone(),
            page: old.page.clone(),
            marks: BTreeMap::from([(cut.clone(), LineMark::Copy)]),
            first_at: None,
        };
        for now in [Some(&old), Some(&newer), None] {
            for [before_the_change, with_the_record, fails, refused] in [
                [true, false, true, false],
                [true, false, true, true],
                [true, false, false, false],
                [false, true, false, false],
                [true, true, false, false],
            ] {
                let mut hand = Hand::start(Loaded {
                    files: vec![record(&shown("0", 0)), old.clone()],
                    ..Loaded::default()
                });
                let mut list = listing(&[&text, &shown("B", 2)]);
                let End::Scan(Ok(listed)) = &mut list else {
                    unreachable!("a listing")
                };
                listed.files[1].file = old.file.clone();
                hand.end(SCAN, list);
                while hand.open.iter().any(|e| matches!(e.work, Work::Look(_))) {
                    let seen = match hand.running(LOOK).key.as_str() {
                        "b.org" => shown("B", 2),
                        _ => text.clone(),
                    };
                    hand.end(LOOK, sees_page(DiskSeen::Text(seen)));
                }
                while hand.started(TAKE_IN) == 0 {
                    hand.clock += 1;
                    assert!(hand.clock < 100, "{}", hand.table());
                    hand.event(Event::Due);
                }
                // A record is saved again only after the job of its own file.
                while let Some(at) = (hand.open.iter()).position(|e| {
                    matches!(e.work, Work::Job(_)) && hand.sync.running[&e.id].key == "b.org"
                }) {
                    let id = hand.open.remove(at).id;
                    let end = JobEnd {
                        failed: Some(Reason("the disk is slow".into())),
                        ..JobEnd::default()
                    };
                    hand.event(Event::Ended(id, Ended(End::Job(Box::new(end)))));
                }
                let mut disk: BTreeMap<FileKey, FileRecord> = BTreeMap::new();
                match now {
                    Some(now) => {
                        hand.sync.record_in(Arc::new(now.clone()));
                        disk.insert(now.file.clone(), now.clone());
                    }
                    None => {
                        hand.sync.records.remove(&old.file);
                        let record = Holder::Record(old.file.clone());
                        hand.sync.names_lines(record, BTreeSet::new());
                    }
                }
                if before_the_change && let Some(row) = disk.get_mut(&old.file) {
                    row.learn(&marks);
                }
                let mut changes = vec![RecordChange::Record(Arc::new(record(&text)))];
                if with_the_record {
                    changes.push(RecordChange::OtherMarks(marks.clone()));
                }
                let end = JobEnd {
                    seen: Some(DiskSeen::Text(text.clone())),
                    forgot: Vec::from_iter((before_the_change && !refused).then(|| marks.clone())),
                    take_back: BTreeMap::from_iter(
                        refused.then(|| (marks.file.clone(), marks.page.clone())),
                    ),
                    failed: fails.then(|| Reason("the store refuses".into())),
                    after: (!fails).then(|| After {
                        changes,
                        ..After::default()
                    }),
                    ..JobEnd::default()
                };
                hand.end(TAKE_IN, End::Job(Box::new(end)));
                while hand
                    .open
                    .iter()
                    .any(|e| matches!(e.work, Work::SaveRecords(_)))
                {
                    let Work::SaveRecords(saved) = &hand.running(SAVE_RECORDS).work else {
                        unreachable!("found by its kind")
                    };
                    for change in saved {
                        match change {
                            RecordChange::Record(r) => {
                                disk.insert(r.file.clone(), (**r).clone());
                            }
                            RecordChange::End { file, .. } => _ = disk.remove(file),
                            _ => {}
                        }
                    }
                    hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
                }
                let case = format!(
                    "{:?}, {before_the_change} {with_the_record} {fails} {refused}",
                    now.map(|r| &r.base)
                );
                let memory = hand.sync.records.get(&old.file).map(|r| (**r).clone());
                let of_wished = if refused { &old.lines } else { &marks.marks };
                let wished = now.map(|now| FileRecord {
                    lines: of_wished.clone(),
                    ..now.clone()
                });
                assert_eq!(memory, wished, "the memory: {case}");
                assert_eq!(disk.get(&old.file), wished.as_ref(), "the disk: {case}");
            }
        }
    }

    // Example, not a PBT: what the page has as the job ends, what it had as the
    // job began, and when the mark was saved are the whole input.
    #[test]
    fn a_page_that_loses_or_gets_its_file_during_a_job_has_the_marks_of_the_job() {
        use crate::record::LineMark;
        let cut: LineId = holon_api::EntityUri::block("cut");
        let other: LineId = holon_api::EntityUri::block("other");
        let mark = |id: &LineId| BTreeMap::from([(id.clone(), LineMark::Copy)]);
        let of_page = FileRecord {
            file: FileKey::parse("b.org").expect("a path"),
            page: PageId::parse("block:b").expect("an id"),
            lines: mark(&other),
            ..record(&shown("B", 2))
        };
        let row = NoFile {
            page: of_page.page.clone(),
            why: WhyNoFile::GoneWithNews,
            base: of_page.base.clone(),
            base_file: of_page.file.clone(),
            lines: mark(&other),
            store: None,
            state: None,
        };
        let both: BTreeMap<_, _> = [mark(&other), mark(&cut)].into_iter().flatten().collect();
        for (had_row, has_row, saved) in [false, true]
            .into_iter()
            .flat_map(|a| [false, true].map(|b| (a, b)))
            .flat_map(|(a, b)| [false, true].map(|c| (a, b, c)))
        {
            let case = format!("had a row {had_row}, has one {has_row}, saved {saved}");
            let mut hand = Hand::start(Loaded {
                files: Vec::from_iter((!has_row).then(|| of_page.clone())),
                no_file: Vec::from_iter(has_row.then(|| row.clone())),
                ..Loaded::default()
            });
            let marked = crate::record::OtherMarks {
                file: of_page.file.clone(),
                page: of_page.page.clone(),
                marks: mark(&cut),
                first_at: None,
            };
            let marked_row = NoFile {
                lines: mark(&cut),
                ..row.clone()
            };
            let records = Vec::from_iter((!had_row).then(|| marked.clone()));
            let mut after = After::default();
            if saved {
                let rows = Vec::from_iter(had_row.then(|| marked_row.clone()));
                hand.sync.forgot(records, rows);
                let of_row = hand.sync.no_file.get(&of_page.page).map(|r| &r.lines);
                let of_record = hand.sync.records.get(&of_page.file).map(|r| &r.lines);
                assert_eq!(of_row, has_row.then_some(&both), "{case}");
                assert_eq!(of_record, (!has_row).then_some(&both), "{case}");
                continue;
            }
            if had_row {
                after.rows_learn.insert(row.page.clone(), mark(&cut));
            }
            let given_back = hand.sync.rows_learn(&records, &mut after);
            let of_row = after.changes.iter().map(|c| match c {
                RecordChange::NoFile(row) => &row.lines,
                other => panic!("{case}: {other:?}"),
            });
            let wished = Vec::from_iter(has_row.then_some(&both));
            assert_eq!(of_row.collect::<Vec<_>>(), wished, "{case}");
            // A record that is still there learns its marks by itself.
            let wished = Vec::from_iter((had_row && !has_row).then(|| mark(&cut)));
            let of_record = given_back.iter().map(|r| r.marks.clone());
            assert_eq!(of_record.collect::<Vec<_>>(), wished, "{case}");
        }
    }

    /// When a job that hung ends: after the other job, or while that one runs.
    /// Its save can still run at the end of the other job.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum LateEnd {
        After,
        During,
        SavedAfter,
    }

    // Example, not a PBT: how the other job tells of the line and what the late
    // job knows at its end are the whole input, and all pairs run.
    #[test]
    fn a_line_that_another_job_took_does_not_look_cut_in_the_record_of_a_late_job() {
        /// What the job of a.org does while the one of b.org hangs.
        struct Other {
            case: &'static str,
            told_before: bool,
            told_with: bool,
            fails: bool,
            kind: &'static str,
            copy: bool,
            marks: bool,
        }
        let base = Other {
            case: "it did not know that b.org had the line",
            told_before: false,
            told_with: false,
            fails: false,
            kind: TAKE_IN,
            copy: false,
            marks: true,
        };
        let others = [
            Other {
                case: "told before the change",
                told_before: true,
                ..base
            },
            Other {
                case: "told with the record",
                told_with: true,
                ..base
            },
            Other {
                case: "told two times",
                told_before: true,
                told_with: true,
                ..base
            },
            Other {
                case: "told before a change that failed",
                told_before: true,
                fails: true,
                ..base
            },
            Other {
                case: "a.org has a copy",
                copy: true,
                marks: false,
                ..base
            },
            Other {
                case: "Holon wrote the line into a.org",
                kind: WRITE_OUT,
                marks: false,
                ..base
            },
            base,
        ];
        let copies = |ids: &[&str]| -> BTreeMap<LineId, LineMark> {
            (ids.iter())
                .map(|id| (LineId::block(id), LineMark::Copy))
                .collect()
        };
        let b = FileKey::parse("b.org").expect("a path");
        let (text, newer) = (shown("A cut", 1), shown("B newer cut", 3));
        let of_b = |on_disk: &Shown, marks: &[&str]| FileRecord {
            file: b.clone(),
            page: PageId::parse("block:b").expect("an id"),
            lines: copies(marks),
            ..record(on_disk)
        };
        let old = of_b(&shown("B", 2), &["back"]);
        let marks = crate::record::OtherMarks {
            file: b.clone(),
            page: old.page.clone(),
            marks: copies(&["cut"]),
            first_at: None,
        };
        // The late job read that the line `back` is in the file again.
        let taken = of_b(&newer, &[]);
        let opened = FileRecord {
            open_write: Some(crate::record::OpenWrite {
                change: crate::file_port::FileChange::New {
                    path: b.clone(),
                    text: newer.text.clone(),
                },
                slot: SlotName("s1".into()),
                lines: BTreeSet::new(),
            }),
            base: old.base.clone(),
            ..taken.clone()
        };
        let whens = [LateEnd::After, LateEnd::During, LateEnd::SavedAfter];
        let mut wrong = Vec::new();
        for (other, when) in others.iter().flat_map(|o| whens.map(|when| (o, when))) {
            for wrote in [false, true] {
                let mut hand = Hand::start(Loaded {
                    files: vec![record(&shown("0", 0)), old.clone()],
                    ..Loaded::default()
                });
                let end_job = |hand: &mut Hand, key: &str, end: JobEnd| {
                    let at = (hand.open.iter())
                        .position(|e| {
                            matches!(e.work, Work::Job(_)) && hand.sync.running[&e.id].key == key
                        })
                        .unwrap_or_else(|| panic!("no job of {key} runs\n{}", hand.table()));
                    let id = hand.open.remove(at).id;
                    hand.event(Event::Ended(id, Ended(End::Job(Box::new(end)))));
                };
                let mut disk = old.clone();
                let save = |hand: &mut Hand, disk: &mut FileRecord| {
                    while (hand.open.iter()).any(|e| matches!(e.work, Work::SaveRecords(_))) {
                        let Work::SaveRecords(saved) = &hand.running(SAVE_RECORDS).work else {
                            unreachable!("found by its kind")
                        };
                        for change in saved {
                            match change {
                                RecordChange::Record(r) if r.file == b => *disk = (**r).clone(),
                                RecordChange::OtherMarks(other) if other.file == b => {
                                    disk.learn(other);
                                }
                                _ => {}
                            }
                        }
                        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
                    }
                };
                let mut list = listing(&[&shown("0", 0), &newer]);
                let End::Scan(Ok(listed)) = &mut list else {
                    unreachable!("a listing")
                };
                listed.files[1].file = b.clone();
                hand.end(SCAN, list);
                while hand.open.iter().any(|e| matches!(e.work, Work::Look(_))) {
                    let seen = match hand.running(LOOK).key.as_str() {
                        "b.org" => newer.clone(),
                        _ => shown("0", 0),
                    };
                    hand.end(LOOK, sees_page(DiskSeen::Text(seen)));
                }
                hand.end(WRITE_OUT, synced(&shown("0", 0)));
                save(&mut hand, &mut disk);
                assert_eq!(hand.running(TAKE_IN).key, "b.org", "{}", hand.table());
                hangs(&mut hand, TAKE_IN);
                let a_now = if other.kind == WRITE_OUT {
                    hand.event(page_changed(2));
                    hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(2))));
                    shown("0", 0)
                } else {
                    hand.event(Event::FileTouched(file()));
                    text.clone()
                };
                let files = [record(&a_now), of_b(&newer, &[])];
                until_runs(&mut hand, other.kind, "a.org", &files, None);
                let late_end = |hand: &mut Hand, disk: &mut FileRecord| {
                    let end = if wrote {
                        // The job saved it before its first step.
                        *disk = opened.clone();
                        JobEnd {
                            opened: Some(opened.clone()),
                            failed: Some(Reason("the disk is slow".into())),
                            ..JobEnd::default()
                        }
                    } else {
                        JobEnd {
                            seen: Some(DiskSeen::Text(newer.clone())),
                            after: Some(After {
                                changes: vec![RecordChange::Record(Arc::new(taken.clone()))],
                                ..After::default()
                            }),
                            ..JobEnd::default()
                        }
                    };
                    end_job(hand, b.as_str(), end);
                };
                if when != LateEnd::After {
                    late_end(&mut hand, &mut disk);
                }
                if when == LateEnd::During {
                    save(&mut hand, &mut disk);
                }
                if other.told_before {
                    disk.learn(&marks);
                }
                let of_a = FileRecord {
                    lines: copies(if other.copy { &["cut"] } else { &[] }),
                    ..record(&text)
                };
                let mut changes = vec![RecordChange::Record(Arc::new(of_a))];
                if other.told_with {
                    changes.push(RecordChange::OtherMarks(marks.clone()));
                }
                let end = JobEnd {
                    seen: Some(DiskSeen::Text(text.clone())),
                    forgot: Vec::from_iter(other.told_before.then(|| marks.clone())),
                    failed: (other.fails).then(|| Reason("the store refuses".into())),
                    after: (!other.fails).then(|| After {
                        changes,
                        ..After::default()
                    }),
                    ..JobEnd::default()
                };
                end_job(&mut hand, file().as_str(), end);
                save(&mut hand, &mut disk);
                if when == LateEnd::After {
                    // A stop now leaves this record.
                    let told = other.told_before || other.told_with;
                    let is = disk.lines.contains_key(&LineId::block("cut"));
                    if is != told {
                        wrong.push(format!(
                            "a stop beside the late job: {}: {disk:?}",
                            other.case
                        ));
                    }
                    late_end(&mut hand, &mut disk);
                }
                save(&mut hand, &mut disk);
                let wished = FileRecord {
                    lines: copies(if other.marks { &["cut"] } else { &[] }),
                    ..if wrote { opened.clone() } else { taken.clone() }
                };
                let case = format!("{}, wrote {wrote}, {when:?}", other.case);
                for (place, is) in [("memory", &*hand.sync.records[&b]), ("disk", &disk)] {
                    if *is != wished {
                        wrong.push(format!("the {place}: {case}: {is:?}, wished {wished:?}"));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    // Example, not a PBT: whether b.org had a record before is the whole input.
    // The save of its new record runs until the take-in of a.org has ended.
    #[test]
    fn a_take_in_marks_its_lines_in_a_record_whose_save_runs() {
        let b = FileKey::parse("b.org").expect("a path");
        let of_b = |on_disk: &Shown| FileRecord {
            file: b.clone(),
            page: PageId::parse("block:b").expect("an id"),
            ..record(on_disk)
        };
        let old = FileRecord {
            // The job of a.org marks the line again: it stands in the newer
            // text.
            lines: BTreeMap::from([(LineId::block("x"), LineMark::Copy)]),
            ..of_b(&shown("B", 2))
        };
        let newer = of_b(&shown("B x", 3));
        let (a_old, a_cut) = (record(&shown("A x", 1)), record(&shown("A", 4)));
        let x = LineId::block("x");
        for had in [true, false] {
            let mut files = vec![a_old.clone()];
            files.extend(had.then(|| old.clone()));
            let mut hand = Hand::start(Loaded {
                files,
                ..Loaded::default()
            });
            let end_job = |hand: &mut Hand, key: &str, end: JobEnd| {
                let mut open = hand.open.iter();
                let at = open.position(|e| {
                    matches!(e.work, Work::Job(_)) && hand.sync.running[&e.id].key == key
                });
                let id = hand.open.remove(at.expect("the job runs")).id;
                hand.event(Event::Ended(id, Ended(End::Job(Box::new(end)))));
            };
            let on_disk = [a_old.clone(), newer.clone()];
            until_runs(&mut hand, TAKE_IN, "b.org", &on_disk, None);
            let takes = |record: &FileRecord| JobEnd {
                seen: Some(DiskSeen::Text(Shown {
                    text: text_of(&record.base).expect("a text").into(),
                    stamp: shown("", if record.file == b { 3 } else { 4 }).stamp,
                    young: false,
                })),
                after: Some(After {
                    changes: vec![RecordChange::Record(Arc::new(record.clone()))],
                    ..After::default()
                }),
                ..JobEnd::default()
            };
            end_job(&mut hand, "b.org", takes(&newer));
            let of_newer = |e: &Effect| match &e.work {
                Work::SaveRecords(changes) => newest_record(changes, &b).is_some(),
                _ => false,
            };
            // One save runs at a time, and the one of a.org can be the first.
            while !hand.open.iter().any(of_newer) {
                hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            }
            let at = hand.open.iter().position(of_newer).expect("the save of b");
            let held = hand.open.remove(at);

            hand.event(Event::FileTouched(file()));
            let on_disk = [a_cut.clone(), newer.clone()];
            until_runs(&mut hand, TAKE_IN, "a.org", &on_disk, None);
            assert_eq!(hand.sync.records.contains_key(&b), had, "{}", hand.table());
            let mut open = hand.open.iter();
            let given = open.find(|e| e.given.is_some() && hand.sync.running[&e.id].key == "a.org");
            let given = given.and_then(|e| e.given.as_ref()).expect("a job");
            let rows = given.holders.get(&x);
            assert!(
                rows.is_some_and(|rows| rows.contains(&Holder::Record(b.clone()))),
                "had {had}: {rows:?}"
            );
            assert_eq!(given.unsaved.get(&b), Some(&newer.page), "had {had}");

            let marks = crate::record::OtherMarks {
                file: b.clone(),
                page: newer.page.clone(),
                marks: BTreeMap::from([(x.clone(), LineMark::Copy)]),
                first_at: None,
            };
            let end = JobEnd {
                forgot: vec![marks],
                ..takes(&a_cut)
            };
            end_job(&mut hand, "a.org", end);
            hand.open.insert(0, held);
            let mut disk = had.then(|| old.clone());
            while (hand.open.iter()).any(|e| matches!(e.work, Work::SaveRecords(_))) {
                let Work::SaveRecords(saved) = &hand.running(SAVE_RECORDS).work else {
                    unreachable!("found by its kind")
                };
                disk = newest_record(saved, &b).map(|r| (**r).clone()).or(disk);
                hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            }
            let wished = FileRecord {
                lines: BTreeMap::from([(x.clone(), LineMark::Copy)]),
                ..newer.clone()
            };
            assert_eq!(*hand.sync.records[&b], wished, "the memory, had {had}");
            assert_eq!(disk.as_ref(), Some(&wished), "the disk, had {had}");
        }
    }

    // Example, not a PBT: which of the two jobs takes in a slot is the whole
    // input.
    #[test]
    fn a_late_job_and_the_slot_of_the_line_that_went() {
        let cut: BTreeSet<LineId> = BTreeSet::from([LineId::block("cut")]);
        let row = slot_row("s1", 0);
        let news = shown("B cut", 3);
        let slot_with = |pasted: &BTreeSet<LineId>| SlotRow {
            old: record(&news).base,
            decided: (news.stamp, TextHash::of(&news.text)),
            pasted: pasted.clone(),
            ..row.clone()
        };
        let lands = |changes: Vec<RecordChange>| {
            End::Job(Box::new(JobEnd {
                after: Some(After {
                    changes,
                    ..After::default()
                }),
                ..JobEnd::default()
            }))
        };
        let of_b = |on_disk: &Shown| FileRecord {
            file: FileKey::parse("b.org").expect("a path"),
            page: PageId::parse("block:b").expect("an id"),
            ..record(on_disk)
        };
        let (b_old, b_new) = (shown("0", 4), shown("0 cut", 5));
        let whens = [LateEnd::After, LateEnd::During, LateEnd::SavedAfter];
        let mut wrong = Vec::new();
        // `told`: the take-in of the file knew the slot, and gives its row with
        // the mark.
        for (slot_is_late, told, when) in [(true, false), (true, true), (false, false)]
            .into_iter()
            .flat_map(|(late, told)| whens.map(|when| (late, told, when)))
        {
            // Ends both jobs; the late one is the first of the two.
            let both_end = |hand: &mut Hand, late: (&str, End), other: (&str, End)| {
                let (first, then) = match when {
                    LateEnd::After => (other, late),
                    LateEnd::During | LateEnd::SavedAfter => (late, other),
                };
                hand.end(first.0, first.1);
                if when != LateEnd::SavedAfter {
                    saves_end(hand);
                }
                hand.end(then.0, then.1);
                saves_end(hand);
            };
            let mut hand = Hand::start(Loaded {
                files: vec![record(&shown("A", 1)), of_b(&b_old)],
                slots: vec![row.clone()],
                ..Loaded::default()
            });
            let slot_starts = |hand: &mut Hand, b_now: &Shown| {
                let files = [record(&shown("A", 1)), of_b(b_now)];
                until_runs(hand, TAKE_SLOT, "a.org", &files, Some(&news));
            };
            let file_starts = |hand: &mut Hand| {
                hand.event(Event::FileTouched(of_b(&b_new).file));
                let files = [record(&shown("A", 1)), of_b(&b_new)];
                until_runs(hand, TAKE_IN, "b.org", &files, Some(&news));
            };
            let taken = RecordChange::Record(Arc::new(of_b(&b_new)));
            if slot_is_late {
                slot_starts(&mut hand, &b_old);
                hangs(&mut hand, TAKE_SLOT);
                file_starts(&mut hand);
                let late = lands(vec![RecordChange::Slot(slot_with(&BTreeSet::new()))]);
                let known = SlotRow {
                    pasted: cut.clone(),
                    ..row.clone()
                };
                let mut changes = vec![taken];
                changes.extend(told.then_some(RecordChange::Slot(known)));
                both_end(&mut hand, (TAKE_SLOT, late), (TAKE_IN, lands(changes)));
                if hand.sync.slots[&row.name] != slot_with(&cut) {
                    let is = &hand.sync.slots[&row.name];
                    wrong.push(format!("the slot is late, {told}, {when:?}: {is:?}"));
                }
            } else {
                file_starts(&mut hand);
                hangs(&mut hand, TAKE_IN);
                slot_starts(&mut hand, &b_new);
                let other = lands(vec![RecordChange::Slot(slot_with(&cut))]);
                both_end(&mut hand, (TAKE_IN, lands(vec![taken])), (TAKE_SLOT, other));
                let marks = &hand.sync.records[&of_b(&b_new).file].lines;
                let copy = (LineId::block("cut"), LineMark::Copy);
                if *marks != BTreeMap::from([copy]) {
                    wrong.push(format!("the file is late, {when:?}: {marks:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    // Example, not a PBT: what the late write left on the disk and when it ends
    // are the whole input.
    #[test]
    fn a_first_write_that_ends_late_gives_a_page_no_second_record() {
        let new = shown("A", 1);
        let first = FileKey::parse("b.org").expect("a path");
        let opened = FileRecord {
            file: first.clone(),
            base: Base::None,
            open_write: Some(crate::record::OpenWrite {
                change: crate::file_port::FileChange::New {
                    path: first.clone(),
                    text: "A".into(),
                },
                slot: SlotName("s1".into()),
                lines: BTreeSet::new(),
            }),
            ..record(&new)
        };
        let gone = || {
            DiskSeen::Gone(crate::file_port::GoneProof {
                folder: String::new(),
            })
        };
        let closed = After {
            changes: vec![RecordChange::Record(Arc::new(FileRecord {
                file: first.clone(),
                ..record(&shown("A", 7))
            }))],
            ..After::default()
        };
        for (seen, after, during_the_take_in) in [
            (gone(), None, false),
            (DiskSeen::Text(shown("A", 7)), None, false),
            (DiskSeen::Text(shown("A", 7)), Some(closed), false),
            (gone(), None, true),
        ] {
            let mut hand = Hand::start(Loaded::default());
            hand.end(SCAN, listing(&[]));
            hand.event(page_changed(1));
            hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
            hand.clock = 11;
            hand.event(Event::Due);
            hand.event(Event::FileTouched(file()));
            hand.end(LOOK, sees_page(DiskSeen::Text(new.clone())));
            hand.end(SCAN, listing(&[&new]));
            let late = End::Job(Box::new(JobEnd {
                opened: Some(opened.clone()),
                seen: Some(seen),
                failed: after.is_none().then(|| Reason("too late".into())),
                after,
                ..JobEnd::default()
            }));
            if !during_the_take_in {
                hand.end(TAKE_IN, synced(&new));
                hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            }
            hand.end(WRITE_OUT, late);
            let Work::SaveRecords(saved) = &hand.running(SAVE_RECORDS).work else {
                unreachable!("found by its kind")
            };
            assert_eq!(
                saved,
                &vec![RecordChange::End {
                    file: first.clone(),
                    page: opened.page.clone()
                }]
            );
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            if during_the_take_in {
                hand.end(TAKE_IN, synced(&new));
                hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            }
            let files: Vec<&FileKey> = hand.sync.records.keys().collect();
            assert_eq!(files, vec![&file()], "{}", hand.table());
            assert_eq!(
                hand.sync.home_of("block:a").as_deref(),
                Some("a.org"),
                "{}",
                hand.table()
            );
        }
    }

    // Example, not a PBT: whether the change of the store began is the whole
    // input.
    #[test]
    fn a_take_in_that_failed_before_its_store_change_leaves_no_mark_on_the_disk() {
        let (old, new) = (shown("A", 1), shown("B", 2));
        for apply_in_doubt in [false, true] {
            let mut hand = Hand::start(Loaded {
                files: vec![record(&old)],
                ..Loaded::default()
            });
            hand.end(LOOK, sees_page(DiskSeen::Text(new.clone())));
            hand.end(SCAN, listing(&[&new]));
            hand.end(
                TAKE_IN,
                End::Job(Box::new(JobEnd {
                    marked: Some(TakenText::Known(TextHash::of("B"))),
                    seen: Some(DiskSeen::Text(new.clone())),
                    failed: Some(Reason("no".into())),
                    apply_in_doubt: apply_in_doubt.then_some(TextHash::of("B")),
                    ..JobEnd::default()
                })),
            );
            assert_eq!(
                hand.started(SAVE_RECORDS),
                usize::from(!apply_in_doubt),
                "{}",
                hand.table()
            );
            if !apply_in_doubt {
                hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
                assert!(hand.sync.marked.is_empty(), "{:?}", hand.sync.marked);
            }
        }
    }

    // Example, not a PBT: a failed first write of a page, then a good one.
    #[test]
    fn the_failure_of_a_first_write_ends_with_the_write_that_works() {
        let mut hand = Hand::start(Loaded::default());
        hand.end(
            SCAN,
            End::Scan(Ok(Listing {
                files: Vec::new(),
                still: true,
                ..Listing::default()
            })),
        );
        hand.event(page_changed(1));
        hand.end(
            WRITE_OUT,
            End::Job(Box::new(JobEnd {
                failed: Some(Reason("no".into())),
                ..JobEnd::default()
            })),
        );
        assert_eq!(hand.sync.notices().len(), 1, "{:?}", hand.sync.notices());
        hand.clock = 7;
        hand.event(Event::Due);
        let written = shown("A", 1);
        hand.end(
            WRITE_OUT,
            End::Job(Box::new(JobEnd {
                seen: Some(DiskSeen::Text(written.clone())),
                after: Some(After {
                    changes: vec![RecordChange::Record(Arc::new(record(&written)))],
                    ..After::default()
                }),
                ..JobEnd::default()
            })),
        );
        assert!(hand.sync.notices().is_empty(), "{:?}", hand.sync.notices());
    }

    // All cases, not drawn ones: how the page of the failed first write gets
    // its file.
    #[test]
    fn the_failure_of_a_first_write_ends_when_the_page_has_a_file() {
        let new = shown("A", 1);
        let opened = JobEnd {
            opened: Some(record(&new)),
            failed: Some(Reason("no".into())),
            ..JobEnd::default()
        };
        let by_take_in = || [(LOOK, sees_page(DiskSeen::Text(new.clone())))].into_iter();
        for ends in [
            by_take_in()
                .chain([(TAKE_IN, synced(&new))])
                .collect::<Vec<_>>(),
            by_take_in()
                .chain([(TAKE_IN, saves(&new, refused(&new, Some("bad"))))])
                .collect(),
            vec![(WRITE_OUT, End::Job(Box::new(opened)))],
        ] {
            let mut hand = Hand::start(Loaded::default());
            hand.end(SCAN, listing(&[&new]));
            hand.end(LOOK, sees_page(DiskSeen::Unreadable(Reason("no".into()))));
            hand.event(page_changed(1));
            hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
            let failed = JobEnd {
                failed: Some(Reason("no".into())),
                ..JobEnd::default()
            };
            hand.end(WRITE_OUT, End::Job(Box::new(failed)));
            let told = |hand: &Hand| {
                let about = crate::notice::About::Page(page());
                hand.sync
                    .notices()
                    .iter()
                    .any(|n| n.about == about && matches!(n.what, What::WriteWaits(_)))
            };
            assert!(told(&hand), "{:?}", hand.sync.notices());
            if ends[0].0 == LOOK {
                hand.event(Event::FileTouched(file()));
            } else {
                hand.clock += 5;
                hand.event(Event::Due);
            }
            for (kind, end) in ends {
                hand.end(kind, end);
            }
            if hand
                .open
                .iter()
                .any(|e| matches!(e.work, Work::SaveRecords(_)))
            {
                hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            }
            assert!(!told(&hand), "{:?}\n{}", hand.sync.notices(), hand.table());
        }
    }

    // Example, not a PBT: the order of the two looks is the whole input. No
    // listing asks for a look at a kept copy.
    #[test]
    fn a_kept_copy_that_could_not_be_read_is_told_no_more_when_the_vault_went() {
        let copy = FileKey::parse("a.kept-1.org").expect("a path");
        let mut hand = Hand::start(Loaded::default());
        hand.end(SCAN, listing(&[]));
        hand.event(Event::FileTouched(copy));
        hand.end(LOOK, sees_page(DiskSeen::Unreadable(Reason("no".into()))));
        assert_eq!(hand.sync.notices().len(), 1, "{:?}", hand.sync.notices());
        for _ in 0..12 {
            hand.clock += 1;
            hand.event(Event::Due);
            while hand.open.iter().any(|e| matches!(e.work, Work::Look(_))) {
                hand.end(LOOK, sees_page(DiskSeen::FolderNotPresent));
            }
            while hand
                .open
                .iter()
                .any(|e| matches!(e.work, Work::Scan { .. }))
            {
                hand.end(SCAN, listing(&[]));
            }
        }
        assert!(hand.sync.notices().is_empty(), "{:?}", hand.sync.notices());
        assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());
    }

    // All cases, not drawn ones: how the next removal ends.
    #[test]
    fn a_removal_of_a_slot_that_failed_is_owed_until_its_next_end() {
        let row = slot_row("s1", -SLOT_OLD_WALL_MS - 1);
        for (next, removed) in [
            (SlotEnd::Removed, true),
            (SlotEnd::Changed(row.decided.0), false),
        ] {
            let mut hand = Hand::start(Loaded {
                slots: vec![row.clone()],
                ..Loaded::default()
            });
            hand.end(SCAN, listing(&[]));
            hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Stamp(row.decided.0)));
            hand.end(
                REMOVE_SLOT,
                End::RemoveSlot(SlotEnd::Failed(Reason("no".into()))),
            );
            let waits = Notice {
                about: crate::notice::About::Page(page()),
                what: What::WriteWaits(Reason("no".into())),
                question: None,
            };
            assert_eq!(hand.sync.notices(), [waits], "{}", hand.table());
            assert!(
                !hand.sync.at_rest(),
                "the notice can end without an event\n{}",
                hand.table()
            );
            hand.clock = 7;
            hand.event(Event::Due);
            hand.end(REMOVE_SLOT, End::RemoveSlot(next));
            let left = hand.sync.notices();
            assert!(left.is_empty(), "{left:?}");
            if removed {
                hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            }
            assert_eq!(
                hand.sync.at_rest(),
                removed,
                "a changed slot has a text to take in: {:?}",
                hand.sync.not_at_rest()
            );
        }
    }

    // Example, not a PBT: the time of the first look at the slot is the whole
    // input.
    #[test]
    fn a_first_look_at_a_slot_that_hangs_does_not_hold_the_page_back() {
        let (old, new) = (shown("A", 1), shown("D", 4));
        let mut hand = Hand::start(Loaded {
            files: vec![record(&old)],
            slots: vec![slot_row("s1", 0)],
            ..Loaded::default()
        });
        hand.end(SCAN, listing(&[&new]));
        hand.end(LOOK, sees_page(DiskSeen::Text(new.clone())));
        hand.clock = 9;
        hand.event(Event::Due);
        assert_eq!(hand.started(TAKE_IN), 0, "{}", hand.table());
        hand.clock = 10;
        hand.event(Event::Due);
        assert_eq!(hand.started(TAKE_IN), 1, "{}", hand.table());
        hand.end(TAKE_IN, synced(&new));
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        hand.end(WRITE_OUT, waits());
        hand.end(LOOK, sees_page(DiskSeen::Text(new)));
        hand.end(
            LOOK_SLOT,
            End::LookSlot(SlotSeen::Stamp(shown("C", 3).stamp)),
        );
        hand.clock += 1;
        hand.event(Event::Due);
        assert_eq!(hand.started(TAKE_SLOT), 1, "{}", hand.table());
    }

    // All cases, not drawn ones: when and how the save that hung ends.
    #[test]
    fn a_store_save_that_ends_late_asks_for_no_other_one() {
        for retry_ended in [true, false] {
            for late_end in [Ok(ChangeNo(1)), Err(Reason("no".into()))] {
                let case = format!("{retry_ended} {late_end:?}");
                let mut hand = Hand::start(Loaded::default());
                hand.end(SCAN, listing(&[]));
                hand.event(page_changed(1));
                hand.end(WRITE_OUT, waits());
                let late = hand.open.remove(hand.position(SAVE_STORE)).id;
                hand.event(page_changed(2));
                hand.end(WRITE_OUT, waits());
                for clock in [31, 36] {
                    hand.clock = clock;
                    hand.event(Event::Due);
                }
                let good = || End::SaveStore(Ok(ChangeNo(2)));
                let saved = |hand: &Hand| {
                    hand.sync
                        .num_of(STORE_SAVED, "Global", "no")
                        .expect("a row")
                };
                let late = Event::Ended(late, Ended(End::SaveStore(late_end)));
                if retry_ended {
                    hand.end(SAVE_STORE, good());
                    assert_eq!(saved(&hand), 2, "{case}");
                    hand.event(late);
                } else {
                    hand.event(late);
                    hand.end(SAVE_STORE, good());
                }
                assert_eq!(
                    (saved(&hand), hand.started(SAVE_STORE)),
                    (2, 2),
                    "{case}\n{}",
                    hand.table()
                );
                goes_on(&mut hand, 60, |_, _, _| None);
                assert_eq!(hand.started(SAVE_STORE), 2, "{case}\n{}", hand.table());
                assert!(hand.sync.at_rest(), "{case} {:?}", hand.sync.not_at_rest());
                assert!(
                    hand.sync.notices().is_empty(),
                    "{case} {:?}",
                    hand.sync.notices()
                );
            }
        }
    }

    // All cases, not drawn ones: a look that starts between the two saves ends
    // before or after the second one.
    #[test]
    fn a_slot_that_ended_beside_the_save_of_its_row_is_looked_at_no_more() {
        for late in [true, false] {
            let row = slot_row("s1", 0);
            let mut hand = Hand::start(Loaded {
                slots: vec![row.clone()],
                ..Loaded::default()
            });
            hand.end(SCAN, listing(&[]));
            hand.end(
                LOOK_SLOT,
                End::LookSlot(SlotSeen::Stamp(shown("C", 3).stamp)),
            );
            hand.clock = 2;
            hand.event(Event::Due);
            hand.end(
                TAKE_SLOT,
                End::Job(Box::new(JobEnd {
                    after: Some(After {
                        changes: vec![RecordChange::Slot(row)],
                        ..After::default()
                    }),
                    ..JobEnd::default()
                })),
            );
            hand.clock = 4;
            hand.event(Event::Due);
            hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Empty));
            let looks = hand.started(LOOK_SLOT);
            let look_ends = |hand: &mut Hand| {
                if hand.started(LOOK_SLOT) > looks {
                    hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Empty));
                }
            };
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            if !late {
                look_ends(&mut hand);
            }
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            if late {
                look_ends(&mut hand);
            }
            assert_eq!(hand.started(LOOK_SLOT), looks, "{late}: {}", hand.table());
            assert!(hand.sync.slots.is_empty(), "{late}: {}", hand.table());
            assert!(hand.sync.at_rest(), "{late}: {:?}", hand.sync.not_at_rest());
        }
    }

    // Example, not a PBT: the end of the slot between the two saves is the
    // whole input.
    #[test]
    fn a_slot_that_ended_while_its_row_was_not_saved_stays_ended() {
        let row = slot_row("s1", 0);
        let mut hand = Hand::start(Loaded {
            slots: vec![row.clone()],
            ..Loaded::default()
        });
        hand.end(SCAN, listing(&[]));
        hand.end(
            LOOK_SLOT,
            End::LookSlot(SlotSeen::Stamp(shown("C", 3).stamp)),
        );
        hand.clock = 2;
        hand.event(Event::Due);
        hand.end(
            TAKE_SLOT,
            End::Job(Box::new(JobEnd {
                after: Some(After {
                    changes: vec![RecordChange::Slot(row)],
                    ..After::default()
                }),
                ..JobEnd::default()
            })),
        );
        hand.end(
            SAVE_RECORDS,
            End::SaveRecords(Err(crate::record::RecordError(Reason("no".into())))),
        );
        hand.clock = 4;
        hand.event(Event::Due);
        hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Empty));
        hand.clock = 9;
        hand.event(Event::Due);
        while hand
            .open
            .iter()
            .any(|e| matches!(e.work, Work::SaveRecords(_)))
        {
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        }
        assert!(hand.sync.slots.is_empty(), "{}", hand.table());
        assert_eq!(
            hand.sync.text_of(SLOT, "s1", "removed").as_deref(),
            Some("1"),
            "{}",
            hand.table()
        );
        assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum PageWrite {
        Written,
        FoundEqual,
        Fails,
        Refused,
    }

    /// A slot whose text is in the store: `told` says when the net hears of the
    /// change, `None` when the store had the text already.
    #[derive(Debug, Clone, Copy)]
    struct TakenSlot {
        told: Option<bool>,
        before_start: bool,
        store_saved: bool,
        file_taken_in: bool,
        page: PageWrite,
    }

    fn a_taken_slot_goes_after_its_page_was_written(case: TakenSlot) {
        let version = |no: &str| Some(crate::store_port::StoreVersion(no.into()));
        let in_slot = shown("D", 4);
        let taken = |row: &SlotRow| SlotRow {
            decided: (in_slot.stamp, TextHash::of(&in_slot.text)),
            changed: Some(WallTime(1)),
            store: version("2"),
            ..row.clone()
        };
        let mut row = slot_row("s1", 0);
        if case.before_start {
            row = taken(&row);
        }
        let on_disk = std::cell::RefCell::new(shown("A", 1));
        let mut hand = Hand::start(Loaded {
            files: vec![FileRecord {
                store: version("1"),
                ..record(&on_disk.borrow())
            }],
            slots: vec![row.clone()],
            ..Loaded::default()
        });
        let page_way = Cell::new(case.page);
        let store_saved = Cell::new(case.store_saved);
        let (slot_taken, page_has_text) = (Cell::new(false), Cell::new(false));
        let end = |hand: &Hand, work: &Work, _: u64| {
            let failure = Reason("no".into());
            Some(match work {
                Work::Scan { .. } => listing(&[&on_disk.borrow()]),
                Work::Look(_) => sees_page(DiskSeen::Text(on_disk.borrow().clone())),
                Work::LookSlot { text: true, .. } => End::SlotText(DiskSeen::Text(in_slot.clone())),
                Work::LookSlot { .. } => End::LookSlot(SlotSeen::Stamp(in_slot.stamp)),
                Work::SaveStore(_) => End::SaveStore(if store_saved.get() {
                    let no = hand.sync.num_of(STORE_NOW, "Global", "no");
                    Ok(ChangeNo(no.expect("a number").try_into().expect("fits")))
                } else {
                    Err(failure)
                }),
                Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                Work::RemoveSlot(..) => {
                    let table = hand.table();
                    assert!(page_has_text.get(), "only the store has the text\n{table}");
                    assert!(hand.clock >= 600, "before its ten minutes\n{table}");
                    End::RemoveSlot(SlotEnd::Removed)
                }
                Work::Job(Job::TakeSlot(_)) => {
                    slot_taken.set(true);
                    End::Job(Box::new(JobEnd {
                        after: Some(After {
                            changes: vec![RecordChange::Slot(taken(&row))],
                            store: vec![(StoreDoc::Global, ChangeNo(case.told.map_or(0, |_| 1)))],
                            ..After::default()
                        }),
                        ..JobEnd::default()
                    }))
                }
                Work::Job(Job::TakeIn(_)) => {
                    let shows = on_disk.borrow();
                    saves(&shows, record(&shows))
                }
                Work::Job(Job::WriteOut(_)) => {
                    let shows = on_disk.borrow().clone();
                    if case.told.is_some() && !slot_taken.get() {
                        return Some(saves(&shows, record(&shows)));
                    }
                    match page_way.get() {
                        PageWrite::Written => {
                            page_has_text.set(true);
                            let written = shown("AD", 20);
                            on_disk.replace(written.clone());
                            saves(&written, record(&written))
                        }
                        PageWrite::FoundEqual => {
                            page_has_text.set(true);
                            saves(&shows, record(&shows))
                        }
                        PageWrite::Fails => End::Job(Box::new(JobEnd {
                            failed: Some(failure),
                            ..JobEnd::default()
                        })),
                        PageWrite::Refused => saves(
                            &shows,
                            FileRecord {
                                refusal: Some(crate::record::Refusal {
                                    cause: crate::record::Cause::NoPage(failure),
                                    saw: None,
                                    page: Some(TextHash::of("AD")),
                                    names: Default::default(),
                                }),
                                ..record(&shows)
                            },
                        ),
                    }
                }
                other => panic!("{other:?} runs\n{}", hand.table()),
            })
        };
        let tells = |hand: &mut Hand, early: bool| {
            if case.told == Some(early) {
                hand.event(page_changed(1));
            }
        };
        goes_on(&mut hand, 20, end);
        assert!(slot_taken.get(), "{}", hand.table());
        tells(&mut hand, true);
        goes_on(&mut hand, 100, end);
        if case.file_taken_in {
            on_disk.replace(shown("E", 9));
            hand.event(Event::FileTouched(file()));
        }
        goes_on(&mut hand, 120, end);
        // Until the ten minutes end there is only the same try every 5 s.
        hand.clock = 580;
        goes_on(&mut hand, 700, end);
        let lands = matches!(case.page, PageWrite::Written | PageWrite::FoundEqual);
        let saved = case.store_saved || case.told.is_none();
        let gone = |hand: &Hand| hand.started(REMOVE_SLOT);
        assert_eq!(gone(&hand), usize::from(lands && saved), "{}", hand.table());
        if case.page == PageWrite::Refused && saved {
            assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());
            // The listings and the looks at the page go on beside each page.
            let effects = |hand: &Hand| -> usize {
                let all = hand.starts.iter();
                all.filter(|(kind, _)| ![SCAN, LOOK].contains(&kind.as_str()))
                    .map(|(_, n)| n)
                    .sum()
            };
            let before = effects(&hand);
            goes_on(&mut hand, 3_700, end);
            let more = effects(&hand) - before;
            assert!(more <= 12, "{more} effects at rest\n{}", hand.table());
            assert_eq!(gone(&hand), 0, "{}", hand.table());
        }
        store_saved.set(true);
        tells(&mut hand, false);
        if !lands {
            page_way.set(PageWrite::Written);
            hand.event(page_changed(2));
        }
        let until = hand.clock + 700;
        goes_on(&mut hand, until, end);
        assert_eq!(gone(&hand), 1, "the slot stays\n{}", hand.table());
        assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());
    }

    // All cases, not drawn ones: how the text came into the store, and what
    // stands between the store and the page file.
    #[test]
    fn a_slot_stays_until_the_page_file_has_its_text() {
        let mut wrong = Vec::new();
        for told in [None, Some(true), Some(false)] {
            for page in [
                PageWrite::Written,
                PageWrite::FoundEqual,
                PageWrite::Fails,
                PageWrite::Refused,
            ] {
                for bits in 0..8 {
                    let case = TakenSlot {
                        told,
                        page,
                        before_start: bits & 1 != 0,
                        store_saved: bits & 2 != 0,
                        file_taken_in: bits & 4 != 0,
                    };
                    let run = std::panic::AssertUnwindSafe(|| {
                        a_taken_slot_goes_after_its_page_was_written(case);
                    });
                    if let Err(why) = std::panic::catch_unwind(run) {
                        let why = why
                            .downcast_ref::<String>()
                            .map_or("a panic", String::as_str);
                        let why: String = why.replace('\n', " ").chars().take(160).collect();
                        wrong.push(format!("WRONG {case:?}: {why}"));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    // Example, not a PBT: the open write and the time are the whole input.
    #[test]
    fn only_the_slot_of_an_open_write_waits_for_its_end() {
        let on_disk = shown("A", 1);
        let (row, other) = (slot_row("s1", 0), slot_row("s2", 0));
        let opened = FileRecord {
            open_write: Some(crate::record::OpenWrite {
                change: FileChange::Exchange {
                    path: file(),
                    expect: shown("B", 2),
                    text: "A".into(),
                },
                lines: BTreeSet::new(),
                slot: row.name.clone(),
            }),
            ..record(&on_disk)
        };
        let mut hand = Hand::start(Loaded {
            files: vec![opened],
            slots: vec![row.clone(), other.clone()],
            ..Loaded::default()
        });
        hand.end(SCAN, listing(&[&on_disk]));
        let looks = |hand: &mut Hand, disk: &DiskSeen| {
            while hand.open.iter().any(|e| matches!(e.work, Work::Look(_))) {
                hand.end(LOOK, sees_page(disk.clone()));
            }
            while hand
                .open
                .iter()
                .any(|e| matches!(e.work, Work::LookSlot { .. }))
            {
                hand.end(
                    LOOK_SLOT,
                    match hand.running(LOOK_SLOT).work {
                        Work::LookSlot { text: true, .. } => {
                            End::SlotText(DiskSeen::Text(shown("B", 2)))
                        }
                        _ => End::LookSlot(SlotSeen::Stamp(row.decided.0)),
                    },
                );
            }
        };
        while hand.clock < 700 {
            looks(&mut hand, &DiskSeen::Unreadable(Reason("no".into())));
            if hand
                .open
                .iter()
                .any(|e| matches!(e.work, Work::RemoveSlot(..)))
            {
                assert_eq!(
                    hand.running(REMOVE_SLOT).subject,
                    other.name.0,
                    "{} s",
                    hand.clock
                );
                hand.end(REMOVE_SLOT, End::RemoveSlot(SlotEnd::Removed));
                hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            }
            hand.clock += 1;
            hand.event(Event::Due);
        }
        assert_eq!(hand.started(REMOVE_SLOT), 1, "{}", hand.table());
        looks(&mut hand, &DiskSeen::Text(on_disk.clone()));
        while hand.started(TAKE_IN) == 0 {
            hand.clock += 1;
            assert!(hand.clock <= 1_001, "{}", hand.table());
            hand.event(Event::Due);
            looks(&mut hand, &DiskSeen::Text(on_disk.clone()));
        }
        hand.end(TAKE_IN, synced(&on_disk));
        assert_eq!(hand.started(REMOVE_SLOT), 1, "{}", hand.table());
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        if hand.open.iter().any(|e| matches!(e.work, Work::Job(_))) {
            hand.end(WRITE_OUT, waits());
        }
        assert_eq!(hand.started(REMOVE_SLOT), 2, "{}", hand.table());
    }

    // All cases, not drawn ones: whose page the new file is, how far its save
    // is, and what the late write says.
    #[test]
    fn a_first_write_that_ends_late_leaves_a_newer_record_of_its_path_alone() {
        let on_disk = shown("B", 2);
        let opened = FileRecord {
            base: Base::None,
            open_write: Some(crate::record::OpenWrite {
                change: FileChange::New {
                    path: file(),
                    text: "A".into(),
                },
                slot: SlotName("s1".into()),
                lines: BTreeSet::new(),
            }),
            ..record(&on_disk)
        };
        let gone = || {
            DiskSeen::Gone(crate::file_port::GoneProof {
                folder: String::new(),
            })
        };
        for of_page in ["block:a", "block:b"] {
            for save_hangs in [false, true] {
                for landed in [false, true] {
                    let case = format!("{of_page}, save hangs {save_hangs}, landed {landed}");
                    let taken = FileRecord {
                        page: PageId::parse(of_page).expect("an id"),
                        ..record(&on_disk)
                    };
                    let mut hand = Hand::start(Loaded::default());
                    hand.end(SCAN, listing(&[]));
                    hand.event(page_changed(1));
                    hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
                    hangs(&mut hand, WRITE_OUT);
                    hand.event(Event::FileTouched(file()));
                    hand.end(LOOK, sees_page(DiskSeen::Text(on_disk.clone())));
                    hand.end(SCAN, listing(&[&on_disk]));
                    hand.end(TAKE_IN, saves(&on_disk, taken.clone()));
                    let late_save = save_hangs.then(|| {
                        hand.clock += 31;
                        hand.event(Event::Due);
                        assert!(hand.running(SAVE_RECORDS).hung, "{case}\n{}", hand.table());
                        hand.open.remove(hand.position(SAVE_RECORDS)).id
                    });
                    hand.end(
                        WRITE_OUT,
                        End::Job(Box::new(JobEnd {
                            opened: Some(opened.clone()),
                            seen: Some(if landed {
                                DiskSeen::Text(shown("A", 7))
                            } else {
                                gone()
                            }),
                            after: landed.then(|| After {
                                changes: vec![RecordChange::Record(Arc::new(record(&shown(
                                    "A", 7,
                                ))))],
                                ..After::default()
                            }),
                            ..JobEnd::default()
                        })),
                    );
                    if let Some(id) = late_save {
                        hand.event(Event::Ended(id, Ended(End::SaveRecords(Ok(())))));
                    }
                    hand.clock += 6;
                    hand.event(Event::Due);
                    let mut saved = None;
                    while hand
                        .open
                        .iter()
                        .any(|e| matches!(e.work, Work::SaveRecords(_)))
                    {
                        let Work::SaveRecords(changes) = &hand.running(SAVE_RECORDS).work else {
                            panic!("a save")
                        };
                        saved = changes
                            .iter()
                            .rev()
                            .find(|c| !matches!(c, RecordChange::Slot(_)))
                            .cloned()
                            .or(saved);
                        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
                    }
                    assert_eq!(
                        saved,
                        Some(RecordChange::Record(Arc::new(taken.clone()))),
                        "{case}"
                    );
                    assert_eq!(*hand.sync.records[&file()], taken, "{case}");
                }
            }
        }
    }

    /// Ends all saves of records, also those that they start. The last record
    /// that they save.
    fn all_saved(hand: &mut Hand) -> Option<Arc<FileRecord>> {
        let mut saved = None;
        while let Some(changes) = hand.open.iter().find_map(|e| match &e.work {
            Work::SaveRecords(changes) => Some(changes.clone()),
            _ => None,
        }) {
            for change in changes {
                if let RecordChange::Record(record) = change {
                    saved = Some(record);
                }
            }
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        }
        saved
    }

    /// The open record of the first write of this page.
    fn first_opened(of_page: &PageId, text: &str) -> FileRecord {
        FileRecord {
            page: of_page.clone(),
            base: Base::None,
            open_write: Some(crate::record::OpenWrite {
                change: FileChange::New {
                    path: file(),
                    text: text.into(),
                },
                slot: SlotName("s1".into()),
                lines: BTreeSet::new(),
            }),
            ..record(&shown(text, 1))
        }
    }

    // All cases, not drawn ones: which page writes to the path of a take-in
    // that hangs, if the end of its write is known, and if the record of the
    // take-in is saved before this end.
    #[test]
    fn the_next_record_of_a_path_does_not_get_the_owed_work_of_the_old_one() {
        let (old, new) = (shown("A", 1), shown("B", 7));
        for (of_page, landed, saved_first) in ["block:a", "block:b"]
            .into_iter()
            .flat_map(|p| [false, true].map(|l| (p, l)))
            .flat_map(|(p, l)| [false, true].map(|s| (p, l, s)))
        {
            let case = format!("{of_page}, landed {landed}, saved first {saved_first}");
            let next_page = PageId::parse(of_page).expect("an id");
            let opened = first_opened(&next_page, "B");
            let known = FileRecord {
                page: next_page.clone(),
                ..record(&new)
            };
            let mut hand = Hand::start(Loaded::default());
            hand.end(SCAN, listing(&[&old]));
            hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
            hangs(&mut hand, TAKE_IN);
            let late = hand.open.remove(hand.position(TAKE_IN)).id;
            // The file goes. No look tells it while the take-in hangs.
            hand.event(Event::FileTouched(file()));
            hand.event(Event::StoreChanged {
                doc: StoreDoc::Global,
                no: ChangeNo(1),
                pages: vec![next_page],
                from_device: false,
            });
            hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
            assert_eq!(hand.running(WRITE_OUT).subject, of_page, "{case}");
            let owing = FileRecord {
                owes: BTreeSet::from([crate::record::Owed::Rows]),
                ..record(&old)
            };
            hand.event(Event::Ended(late, Ended(saves(&old, owing.clone()))));
            // The job saved it before the late end.
            let mut on_disk = Some(Arc::new(opened.clone()));
            if saved_first {
                on_disk = all_saved(&mut hand);
                assert_eq!(*hand.sync.records[&file()], owing, "{case}");
            }
            hand.end(
                WRITE_OUT,
                End::Job(Box::new(JobEnd {
                    opened: Some(opened.clone()),
                    seen: Some(DiskSeen::Text(new.clone())),
                    failed: (!landed).then(|| Reason("no".into())),
                    after: landed.then(|| After {
                        changes: vec![RecordChange::Record(Arc::new(known.clone()))],
                        ..After::default()
                    }),
                    ..JobEnd::default()
                })),
            );
            on_disk = all_saved(&mut hand).or(on_disk);
            let next = Arc::new(if landed { known } else { opened });
            assert_eq!(hand.sync.records[&file()], next, "{case}");
            assert_eq!(on_disk, Some(next), "{case}");
            assert_eq!(hand.started(FOLLOW), 0, "{case}\n{}", hand.table());
        }
    }

    // All cases, not drawn ones: no write of page b, one that ends in time, one
    // that hangs, and how the follow of the old record ends. A write that hangs
    // finds the record of page a, which stays.
    #[test]
    fn the_end_of_a_follow_says_nothing_about_the_next_record_of_its_path() {
        let (old, new) = (shown("A", 1), shown("B", 7));
        let owing = FileRecord {
            owes: BTreeSet::from([crate::record::Owed::Rows]),
            ..record(&old)
        };
        let next_page = PageId::parse("block:b").expect("an id");
        let known = FileRecord {
            page: next_page.clone(),
            ..record(&new)
        };
        let looks_end = |hand: &mut Hand, on_disk: &Shown| {
            while hand.open.iter().any(|e| matches!(e.work, Work::Look(_))) {
                hand.end(LOOK, sees_page(DiskSeen::Text(on_disk.clone())));
            }
        };
        for (write, follow_hangs, good) in ["none", "in time", "hangs"]
            .into_iter()
            .flat_map(|w| [false, true].map(|f| (w, f)))
            .flat_map(|(w, f)| [false, true].map(|g| (w, f, g)))
        {
            let case = format!("write {write}, follow hangs {follow_hangs}, {good}");
            let write_hangs = write == "hangs";
            let mut hand = Hand::start(Loaded {
                files: Vec::from_iter((!write_hangs).then(|| owing.clone())),
                ..Loaded::default()
            });
            hand.end(SCAN, listing(&[&old]));
            hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
            let take_in = write_hangs.then(|| {
                hangs(&mut hand, TAKE_IN);
                hand.open.remove(hand.position(TAKE_IN)).id
            });
            if write != "none" {
                hand.event(Event::StoreChanged {
                    doc: StoreDoc::Global,
                    no: ChangeNo(1),
                    pages: vec![next_page.clone()],
                    from_device: false,
                });
                hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
                assert_eq!(hand.running(WRITE_OUT).subject, "block:b", "{case}");
                if let Some(take_in) = take_in {
                    hangs(&mut hand, WRITE_OUT);
                    hand.event(Event::Ended(take_in, Ended(saves(&old, owing.clone()))));
                    all_saved(&mut hand);
                }
                hand.end(
                    WRITE_OUT,
                    End::Job(Box::new(JobEnd {
                        opened: Some(first_opened(&next_page, "B")),
                        seen: Some(DiskSeen::Text(new.clone())),
                        after: Some(After {
                            changes: vec![RecordChange::Record(Arc::new(known.clone()))],
                            ..After::default()
                        }),
                        ..JobEnd::default()
                    })),
                );
            }
            all_saved(&mut hand);
            assert_eq!(hand.running(FOLLOW).subject, "a.org", "{case}");
            let next_stands = write == "in time";
            let on_disk = if write == "none" { &old } else { &new };
            looks_end(&mut hand, on_disk);
            let stays = if next_stands { &known } else { &owing };
            assert_eq!(*hand.sync.records[&file()], *stays, "{case}");
            if follow_hangs {
                hangs(&mut hand, FOLLOW);
                looks_end(&mut hand, on_disk);
            }
            let end = good.then_some(()).ok_or(Reason("no".into()));
            hand.end(FOLLOW, End::Follow(end));
            all_saved(&mut hand);
            let told = hand.sync.told.follow_failed.contains_key(&file());
            assert_eq!(told, !next_stands && !good, "{case}");
            let followed = FileRecord {
                owes: BTreeSet::new(),
                ..stays.clone()
            };
            let now = if good { &followed } else { stays };
            assert_eq!(*hand.sync.records[&file()], *now, "{case}");
            if next_stands {
                hand.clock += 6;
                hand.event(Event::Due);
                assert_eq!(hand.started(FOLLOW), 1, "{case}\n{}", hand.table());
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum FirstEnd {
        Written,
        Refused,
        /// Its record says that a text stands at the path.
        RefusedInRecord,
        Failed,
        PathUnreadable,
        NothingToDo,
        /// The job stopped at its limit after the save of its record and
        /// before its first step on the disk: no file at the path.
        NotBegun,
        /// The same, and a program made a file at the path meanwhile.
        NotBegunBesideAFile,
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Meanwhile {
        Nothing,
        RecordAtThisPath,
        RecordAtAnotherPath,
        /// The page of that file could not be taken in.
        NamedByAnotherFile,
        OtherPageAtThisPath,
    }

    fn end_of_first_write(how: FirstEnd) -> JobEnd {
        let new = shown("B", 7);
        let nothing = JobEnd {
            seen: Some(DiskSeen::Text(new.clone())),
            path: Some(file()),
            after: Some(After::default()),
            ..JobEnd::default()
        };
        let changes = |record| {
            Some(After {
                changes: vec![RecordChange::Record(Arc::new(record))],
                ..After::default()
            })
        };
        match how {
            FirstEnd::Written => JobEnd {
                opened: Some(first_opened(&page(), "B")),
                after: changes(record(&new)),
                ..nothing
            },
            FirstEnd::Refused => JobEnd {
                refused: Some(crate::record::Cause::NoPath(Reason("no title".into()))),
                ..nothing
            },
            FirstEnd::RefusedInRecord => JobEnd {
                after: changes(refused(&new, Some("B"))),
                ..nothing
            },
            FirstEnd::Failed => JobEnd {
                failed: Some(Reason("no".into())),
                after: None,
                ..nothing
            },
            FirstEnd::PathUnreadable => JobEnd {
                seen: Some(DiskSeen::Unreadable(Reason("no".into()))),
                ..nothing
            },
            FirstEnd::NothingToDo => nothing,
            FirstEnd::NotBegun | FirstEnd::NotBegunBesideAFile => JobEnd {
                opened: Some(FileRecord {
                    open_write: None,
                    ..first_opened(&page(), "B")
                }),
                seen: Some(if how == FirstEnd::NotBegun {
                    DiskSeen::Gone(crate::file_port::GoneProof {
                        folder: String::new(),
                    })
                } else {
                    DiskSeen::Text(program_file())
                }),
                failed: Some(Reason("the job took too long".into())),
                after: None,
                ..nothing
            },
        }
    }

    fn program_file() -> Shown {
        shown("P", 9)
    }

    /// Ends each save and brings its records to `disk`.
    fn save_on(hand: &mut Hand, disk: &mut BTreeMap<FileKey, Arc<FileRecord>>) {
        while let Some((key, changes)) = hand.open.iter().find_map(|e| match &e.work {
            Work::SaveRecords(changes) => {
                Some((hand.sync.running[&e.id].subject.clone(), changes.clone()))
            }
            _ => None,
        }) {
            for change in changes {
                match change {
                    RecordChange::Record(record) => {
                        assert_eq!(record.file.as_str(), key, "a save of another file");
                        disk.insert(record.file.clone(), record);
                    }
                    RecordChange::End { file, .. } => {
                        disk.remove(&file);
                    }
                    other => panic!("no job made {other:?}"),
                }
            }
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        }
    }

    fn first_write_ends(
        how: FirstEnd,
        meanwhile: Meanwhile,
        [late, saved_first, newer]: [bool; 3],
    ) {
        let old = shown("A", 1);
        let taken_in = match meanwhile {
            Meanwhile::RecordAtThisPath | Meanwhile::OtherPageAtThisPath => file(),
            _ => FileKey::parse("q.org").expect("a path"),
        };
        let other_page = PageId::parse("block:b").expect("an id");
        let stores = |hand: &mut Hand, no| {
            while hand
                .open
                .iter()
                .any(|e| matches!(e.work, Work::SaveStore(_)))
            {
                hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(no))));
            }
        };
        let mut hand = Hand::start(Loaded::default());
        hand.end(
            SCAN,
            End::Scan(Ok(Listing {
                files: vec![Listed {
                    file: taken_in.clone(),
                    stamp: old.stamp,
                    kind: ListedKind::Page,
                }],
                still: true,
                ..Listing::default()
            })),
        );
        hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
        hangs(&mut hand, TAKE_IN);
        let take_in = hand.open.remove(hand.position(TAKE_IN)).id;
        hand.event(page_changed(1));
        stores(&mut hand, 1);
        assert_eq!(hand.running(WRITE_OUT).key, "block:a");
        if newer {
            hand.event(page_changed(2));
            stores(&mut hand, 2);
        }
        if late {
            hangs(&mut hand, WRITE_OUT);
        }

        let of_take_in = FileRecord {
            file: taken_in.clone(),
            page: if meanwhile == Meanwhile::OtherPageAtThisPath {
                other_page.clone()
            } else {
                page()
            },
            ..record(&old)
        };
        let end = end_of_first_write(how);
        let not_begun = matches!(how, FirstEnd::NotBegun | FirstEnd::NotBegunBesideAFile);
        // The job saved the record with its open write before it stopped.
        let mut disk: BTreeMap<_, _> = end
            .opened
            .iter()
            .map(|r| (r.file.clone(), Arc::new(r.clone())))
            .map(|(f, r)| {
                let saved = not_begun.then(|| Arc::new(first_opened(&page(), "B")));
                (f, saved.unwrap_or(r))
            })
            .collect();
        match meanwhile {
            Meanwhile::Nothing => {}
            Meanwhile::NamedByAnotherFile => hand.event(Event::Ended(
                take_in,
                Ended(End::Job(Box::new(JobEnd {
                    seen: Some(DiskSeen::Text(old.clone())),
                    page_seen: Some(crate::job::PageSeen {
                        page: page(),
                        absent: false,
                        damaged: None,
                    }),
                    after: Some(After::default()),
                    ..JobEnd::default()
                }))),
            )),
            _ => hand.event(Event::Ended(
                take_in,
                Ended(saves(&old, of_take_in.clone())),
            )),
        }
        if saved_first {
            save_on(&mut hand, &mut disk);
        }
        let had_file = hand.sync.home_of("block:a").is_some();
        assert_eq!(
            had_file,
            !matches!(
                meanwhile,
                Meanwhile::Nothing | Meanwhile::OtherPageAtThisPath
            )
        );
        hand.end(WRITE_OUT, End::Job(Box::new(end)));
        save_on(&mut hand, &mut disk);

        let table = hand.table();
        assert_eq!(disk, hand.sync.records, "disk and memory\n{table}");
        let refused = |hand: &Hand| {
            hand.sync
                .notices()
                .iter()
                .any(|n| matches!(n.what, What::Refused(_)))
        };
        if had_file {
            assert!(!refused(&hand), "a refusal is told\n{table}");
            assert!(hand.sync.told.failed.is_empty(), "a failure\n{table}");
            assert!(hand.sync.told.unreadable.is_empty(), "unreadable\n{table}");
        } else {
            let refusal = matches!(how, FirstEnd::Refused | FirstEnd::RefusedInRecord);
            assert_eq!(refused(&hand), refusal, "the refusal\n{table}");
            if !not_begun {
                assert_eq!(
                    hand.sync.told.failed.contains_key("block:a"),
                    matches!(how, FirstEnd::Failed | FirstEnd::PathUnreadable),
                    "the failure\n{table}"
                );
            }
        }
        // No file was made at the path, so no record of it stays.
        if how == FirstEnd::NotBegun && taken_in != file() {
            assert!(!disk.contains_key(&file()), "a record of no file\n{table}");
        }
        if meanwhile == Meanwhile::OtherPageAtThisPath && (late || how != FirstEnd::Written) {
            assert_eq!(*hand.sync.records[&file()], of_take_in, "the other page");
        }
        let own: Vec<_> = hand
            .sync
            .records
            .values()
            .filter(|r| r.page == page())
            .cloned()
            .collect();
        assert!(own.len() <= 1, "two files of one page {own:?}");

        let number = |place, of: &str, name| hand.sync.num_of(place, of, name).expect("a number");
        let owed = match own.first() {
            Some(r) if r.refusal.is_some() => newer,
            Some(r) => number(RECORD, r.file.as_str(), "taken") < number(PAGE_NOW, "block:a", "no"),
            // The file that names the page is taken in first.
            None => (newer || not_begun) && !had_file,
        };
        let home = own.first().map(|r| r.file.clone());
        let text_at = |at: &FileKey| {
            let written = home.as_ref() == Some(at) && own[0].base != record(&old).base;
            match how {
                FirstEnd::NotBegunBesideAFile if *at == file() => program_file(),
                _ if written => shown("B", 7),
                _ => old.clone(),
            }
        };
        for _ in 0..12 {
            while let Some(looked) = hand.open.iter().find_map(|e| match &e.work {
                Work::Look(file) => Some(file.clone()),
                _ => None,
            }) {
                hand.end(LOOK, sees_page(DiskSeen::Text(text_at(&looked))));
            }
            if runs(&hand, PROVE_SCAN) {
                hand.end(PROVE_SCAN, proves_nothing(&[&text_at(&file())]));
            }
            hand.clock += 1;
            hand.event(Event::Due);
        }
        let runs = hand.open.iter().any(|e| match &e.work {
            Work::Job(Job::WriteOut(of)) => *of == page(),
            Work::Job(Job::TakeIn(file)) => home.as_ref() == Some(file),
            _ => false,
        });
        assert!(
            runs || !owed,
            "the change of the store is lost\n{}",
            hand.table()
        );
    }

    // All cases, not drawn ones: a page without a record is written, and a
    // take-in that hung ends before this write does.
    #[test]
    fn a_first_write_concludes_nothing_for_a_page_that_got_a_file_meanwhile() {
        let mut wrong = Vec::new();
        for how in [
            FirstEnd::Written,
            FirstEnd::Refused,
            FirstEnd::RefusedInRecord,
            FirstEnd::Failed,
            FirstEnd::PathUnreadable,
            FirstEnd::NothingToDo,
            FirstEnd::NotBegun,
            FirstEnd::NotBegunBesideAFile,
        ] {
            for meanwhile in [
                Meanwhile::Nothing,
                Meanwhile::RecordAtThisPath,
                Meanwhile::RecordAtAnotherPath,
                Meanwhile::NamedByAnotherFile,
                Meanwhile::OtherPageAtThisPath,
            ] {
                for bits in 0..8 {
                    let flags = [bits & 1 != 0, bits & 2 != 0, bits & 4 != 0];
                    // A job stops only after its limit.
                    let stops = matches!(how, FirstEnd::NotBegun | FirstEnd::NotBegunBesideAFile);
                    if stops && !flags[0] {
                        continue;
                    }
                    let ends = std::panic::AssertUnwindSafe(|| {
                        first_write_ends(how, meanwhile, flags);
                    });
                    if let Err(why) = std::panic::catch_unwind(ends) {
                        let why = why
                            .downcast_ref::<String>()
                            .map_or_else(|| "a panic".to_string(), |s| s.replace('\n', " "));
                        wrong.push(format!(
                            "WRONG {how:?} {meanwhile:?} [late, saved first, newer] {flags:?}: {}",
                            why.chars().take(160).collect::<String>()
                        ));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    // Example, not a PBT: one order of the ends is the whole input. The page of
    // the old record has a higher number than the page that writes now.
    #[test]
    fn a_first_write_that_failed_at_the_path_of_another_page_is_still_owed() {
        let (old, edited) = (shown("A", 1), shown("C", 2));
        let owing = |on_disk: &Shown| FileRecord {
            owes: BTreeSet::from([crate::record::Owed::Rows]),
            ..record(on_disk)
        };
        let other = PageId::parse("block:b").expect("an id");
        let stores = |hand: &mut Hand, no| {
            while hand
                .open
                .iter()
                .any(|e| matches!(e.work, Work::SaveStore(_)))
            {
                hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(no))));
            }
        };
        let mut hand = Hand::start(Loaded {
            files: vec![owing(&old)],
            ..Loaded::default()
        });
        hand.end(FOLLOW, End::Follow(Err(Reason("no".into()))));
        hand.event(page_changed(1));
        hand.event(page_changed(2));
        stores(&mut hand, 2);
        hand.end(SCAN, listing(&[&old]));
        hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
        hand.end(WRITE_OUT, saves(&old, owing(&old)));
        all_saved(&mut hand);
        hand.end(FOLLOW, End::Follow(Err(Reason("no".into()))));
        hand.event(Event::FileTouched(file()));
        while hand.open.iter().any(|e| matches!(e.work, Work::Look(_))) {
            hand.end(LOOK, sees_page(DiskSeen::Text(edited.clone())));
        }
        hangs(&mut hand, TAKE_IN);
        let late = hand.open.remove(hand.position(TAKE_IN)).id;
        hand.event(Event::StoreChanged {
            doc: StoreDoc::Global,
            no: ChangeNo(3),
            pages: vec![other.clone()],
            from_device: false,
        });
        stores(&mut hand, 3);
        assert_eq!(hand.running(WRITE_OUT).subject, "block:b");
        let ended = Ended(saves(&edited, owing(&edited)));
        hand.event(Event::Ended(late, ended));
        all_saved(&mut hand);
        let number = |hand: &Hand, place, of: &str, name| {
            hand.sync.num_of(place, of, name).expect("a number")
        };
        let taken = number(&hand, RECORD, "a.org", "taken");
        assert!(
            taken > number(&hand, PAGE_NOW, "block:b", "no"),
            "{}",
            hand.table()
        );
        assert!(hand.sync.told.follow_failed.contains_key(&file()));

        let gone = || {
            DiskSeen::Gone(crate::file_port::GoneProof {
                folder: String::new(),
            })
        };
        let opened = first_opened(&other, "B");
        let not_done = FileRecord {
            open_write: None,
            ..opened.clone()
        };
        hand.end(
            WRITE_OUT,
            End::Job(Box::new(JobEnd {
                opened: Some(opened),
                seen: Some(gone()),
                failed: Some(Reason("no".into())),
                after: Some(After {
                    changes: vec![RecordChange::Record(Arc::new(not_done))],
                    ..After::default()
                }),
                ..JobEnd::default()
            })),
        );
        all_saved(&mut hand);
        assert!(hand.sync.told.follow_failed.is_empty());
        hand.clock += 6;
        hand.event(Event::Due);
        while hand.open.iter().any(|e| matches!(e.work, Work::Look(_))) {
            hand.end(LOOK, sees_page(gone()));
        }
        assert_eq!(hand.running(WRITE_OUT).subject, "block:b");
        assert_eq!(
            (hand.started(WRITE_OUT), hand.started(FOLLOW)),
            (3, 2),
            "{}",
            hand.table()
        );
    }

    // All cases, not drawn ones: which page writes to the path again, what its
    // write says, and if the save of the end runs before that write ends.
    #[test]
    fn the_end_of_a_late_first_write_takes_no_newer_record_of_its_path() {
        let gone = || {
            DiskSeen::Gone(crate::file_port::GoneProof {
                folder: String::new(),
            })
        };
        let on_disk = shown("A", 7);
        for (of_page, landed, end_saves_first) in ["block:a", "block:b"]
            .into_iter()
            .flat_map(|p| [false, true].map(|l| (p, l)))
            .flat_map(|(p, l)| [false, true].map(|e| (p, l, e)))
        {
            let case = format!("{of_page}, landed {landed}, end saves first {end_saves_first}");
            let opened = |page: &str| FileRecord {
                page: PageId::parse(page).expect("an id"),
                base: Base::None,
                open_write: Some(crate::record::OpenWrite {
                    change: FileChange::New {
                        path: file(),
                        text: "A".into(),
                    },
                    slot: SlotName("s1".into()),
                    lines: BTreeSet::new(),
                }),
                ..record(&on_disk)
            };
            let mut hand = Hand::start(Loaded::default());
            hand.end(SCAN, listing(&[]));
            hand.event(page_changed(1));
            hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
            hangs(&mut hand, WRITE_OUT);
            let late = hand.open.remove(hand.position(WRITE_OUT)).id;
            hand.event(Event::StoreChanged {
                doc: StoreDoc::Global,
                no: ChangeNo(2),
                pages: vec![PageId::parse(of_page).expect("an id")],
                from_device: false,
            });
            hand.event(Event::Ended(
                late,
                Ended(End::Job(Box::new(JobEnd {
                    opened: Some(opened("block:a")),
                    seen: Some(gone()),
                    failed: Some(Reason("too late".into())),
                    ..JobEnd::default()
                }))),
            ));
            hand.event(Event::FileTouched(file()));
            hand.end(LOOK, sees_page(gone()));

            let mut kinds = [WRITE_OUT, SAVE_STORE, SAVE_RECORDS];
            if end_saves_first {
                kinds.swap(0, 1);
            }
            let mut saved = None;
            let mut wrote = false;
            while let Some(kind) = kinds.into_iter().find(|kind| {
                let runs = |e: &Effect| &*hand.sync.running[&e.id].transition == *kind;
                (*kind != WRITE_OUT || !wrote) && hand.open.iter().any(runs)
            }) {
                if kind == SAVE_STORE {
                    hand.end(kind, End::SaveStore(Ok(ChangeNo(2))));
                    continue;
                }
                if kind == WRITE_OUT {
                    assert_eq!(hand.running(kind).subject, of_page, "{case}");
                    let known = FileRecord {
                        page: PageId::parse(of_page).expect("an id"),
                        ..record(&on_disk)
                    };
                    wrote = true;
                    // The job saves this record itself before it writes.
                    saved = Some(Arc::new(opened(of_page)));
                    hand.end(
                        kind,
                        End::Job(Box::new(JobEnd {
                            opened: Some(opened(of_page)),
                            seen: Some(DiskSeen::Text(on_disk.clone())),
                            failed: (!landed).then(|| Reason("no".into())),
                            after: landed.then(|| After {
                                changes: vec![RecordChange::Record(Arc::new(known))],
                                ..After::default()
                            }),
                            ..JobEnd::default()
                        })),
                    );
                    continue;
                }
                let Work::SaveRecords(changes) = &hand.running(kind).work else {
                    unreachable!("found by its kind")
                };
                let writes = hand.started(WRITE_OUT);
                let mut ends = false;
                for change in changes {
                    match change {
                        RecordChange::End { page, .. } => {
                            ends = true;
                            saved = saved.filter(|r| r.page != *page);
                        }
                        RecordChange::Record(record) => saved = Some(record.clone()),
                        other => panic!("{case}: {other:?}"),
                    }
                }
                hand.end(kind, End::SaveRecords(Ok(())));
                if ends && of_page == "block:a" {
                    assert_eq!(writes, 1, "{case}: a write before the end is saved");
                }
            }
            assert!(wrote, "{case}\n{}", hand.table());
            let now = hand.sync.records.get(&file());
            assert!(now.is_some(), "{case}\n{}", hand.table());
            assert_eq!(saved.as_ref(), now, "{case}");
        }
    }

    // All cases, not drawn ones: each two notes of a line that are not equal,
    // and the close on both sides of the end of the job.
    #[test]
    fn a_close_ends_only_the_note_that_the_user_read() {
        let (old, new) = (shown("A", 1), shown("B", 2));
        let line = LineId::parse("block:l1").expect("an id");
        let overruled = |what| LineNote::Overruled {
            line: line.clone(),
            what,
        };
        let kinds = [
            (
                LineNote::PutBack {
                    line: line.clone(),
                    seen: TextHash::of("x"),
                },
                What::PutBack,
            ),
            (
                overruled(crate::record::Overruled::Place),
                What::Overruled(crate::record::Overruled::Place),
            ),
            (
                overruled(crate::record::Overruled::Life),
                What::Overruled(crate::record::Overruled::Life),
            ),
        ];
        for (read, read_what) in &kinds {
            for (newer, newer_what) in kinds.iter().filter(|(note, _)| note != read) {
                for close_first in [true, false] {
                    let case =
                        format!("{read_what:?}, then {newer_what:?}, close first {close_first}");
                    let mut hand = Hand::start(Loaded {
                        files: vec![record(&old)],
                        notes: vec![read.clone()],
                        ..Loaded::default()
                    });
                    hand.end(LOOK, sees_page(DiskSeen::Text(new.clone())));
                    hand.end(SCAN, listing(&[&new]));
                    let close = |hand: &mut Hand, what: &What| {
                        hand.event(Event::Close(About::Line(line.clone()), what.clone()));
                    };
                    if close_first {
                        close(&mut hand, read_what);
                    }
                    hand.end(
                        TAKE_IN,
                        End::Job(Box::new(JobEnd {
                            seen: Some(DiskSeen::Text(new.clone())),
                            after: Some(After {
                                changes: vec![
                                    RecordChange::Record(Arc::new(record(&new))),
                                    RecordChange::Notes(vec![newer.clone()]),
                                ],
                                ..After::default()
                            }),
                            ..JobEnd::default()
                        })),
                    );
                    if !close_first {
                        close(&mut hand, read_what);
                    }
                    assert_eq!(hand.sync.notes_next, std::slice::from_ref(newer), "{case}");
                    close(&mut hand, newer_what);
                    assert_eq!(hand.sync.notes_next, [], "{case}");
                    let mut saved = None;
                    while hand
                        .open
                        .iter()
                        .any(|e| matches!(e.work, Work::SaveRecords(_)))
                    {
                        let Work::SaveRecords(changes) = &hand.running(SAVE_RECORDS).work else {
                            panic!("a save")
                        };
                        saved = changes
                            .iter()
                            .rev()
                            .find_map(|c| match c {
                                RecordChange::Notes(notes) => Some(notes.clone()),
                                _ => None,
                            })
                            .or(saved);
                        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
                    }
                    assert_eq!(saved, Some(Vec::new()), "{case}");
                }
            }
        }
    }

    // Example, not a PBT: what a slot can hold while its write hangs is a
    // closed list.
    #[test]
    fn a_text_in_the_slot_of_a_write_that_hangs_is_told_when_a_person_wrote_it() {
        let (old, own, saved) = (shown("A", 1), shown("C", 3), shown("D", 4));
        let slot = SlotName("s1".into());
        let opened = FileRecord {
            open_write: Some(crate::record::OpenWrite {
                change: FileChange::Exchange {
                    path: file(),
                    expect: old.clone(),
                    text: "C".into(),
                },
                lines: BTreeSet::new(),
                slot: slot.clone(),
            }),
            ..record(&old)
        };
        for (first, then) in [
            (None, &saved),
            (None, &old),
            (Some(&own), &saved),
            (Some(&own), &old),
        ] {
            let mut hand = Hand::start(Loaded {
                files: vec![record(&old)],
                ..Loaded::default()
            });
            hand.end(SCAN, listing(&[&old]));
            hand.event(page_changed(1));
            hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
            hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
            let given = hand.open[hand.position(WRITE_OUT)].given.clone();
            let given = given.expect("a job");
            *given.opened.lock().expect("no panic") = Some(opened.clone());
            hangs(&mut hand, WRITE_OUT);
            let told = |hand: &Hand| {
                let what = What::TextWaitsInSlot(slot.clone());
                hand.sync.notices().iter().any(|n| n.what == what)
            };
            let look = |hand: &mut Hand, text: Option<&Shown>| {
                let work = hand.open[hand.position(LOOK_SLOT)].work.clone();
                let reads = matches!(work, Work::LookSlot { text: true, .. });
                let end = match text {
                    None => End::LookSlot(SlotSeen::Empty),
                    Some(text) if reads => End::SlotText(DiskSeen::Text(text.clone())),
                    Some(text) => End::LookSlot(SlotSeen::Stamp(text.stamp)),
                };
                hand.end(LOOK_SLOT, end);
            };
            look(&mut hand, first);
            assert!(
                !told(&hand),
                "{first:?}: the exchange did not land\n{}",
                hand.table()
            );
            while hand
                .open
                .iter()
                .all(|e| !matches!(e.work, Work::LookSlot { .. }))
            {
                hand.clock += 1;
                assert!(
                    hand.clock < 60,
                    "{first:?}: no other look\n{}",
                    hand.table()
                );
                hand.event(Event::Due);
            }
            look(&mut hand, Some(then));
            assert_eq!(
                told(&hand),
                *then == saved,
                "{first:?} {then:?}\n{}",
                hand.table()
            );
        }
    }

    // Example, not a PBT: one order of the ends is the whole input.
    #[test]
    fn an_old_text_put_back_after_a_late_write_and_its_slot_is_a_change() {
        let (old, written, saved) = (shown("A", 1), shown("C", 3), shown("D", 4));
        let slot = SlotName("s1".into());
        let opened = FileRecord {
            open_write: Some(crate::record::OpenWrite {
                change: FileChange::Exchange {
                    path: file(),
                    expect: old.clone(),
                    text: "C".into(),
                },
                lines: BTreeSet::new(),
                slot,
            }),
            ..record(&old)
        };
        let row = row_of_open_write(&opened, at(1), &Words).expect("an exchange has a slot");
        let mut hand = Hand::start(Loaded {
            files: vec![record(&old)],
            ..Loaded::default()
        });
        hand.end(SCAN, listing(&[&old]));
        hand.event(page_changed(1));
        hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
        hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
        hangs(&mut hand, WRITE_OUT);
        // A program saves the page while the write hangs, so its text comes
        // off.
        hand.event(Event::FileTouched(file()));
        hand.end(
            WRITE_OUT,
            End::Job(Box::new(JobEnd {
                opened: Some(opened),
                opened_slot: Some(row.clone()),
                seen: Some(DiskSeen::Text(written.clone())),
                after: Some(After {
                    changes: vec![RecordChange::Record(Arc::new(record(&written)))],
                    ..After::default()
                }),
                ..JobEnd::default()
            })),
        );
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        while hand.started(TAKE_SLOT) == 0 {
            while hand.open.iter().any(|e| matches!(e.work, Work::Look(_))) {
                hand.end(LOOK, sees_page(DiskSeen::Text(written.clone())));
            }
            while hand
                .open
                .iter()
                .any(|e| matches!(e.work, Work::LookSlot { .. }))
            {
                hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Stamp(saved.stamp)));
            }
            hand.clock += 1;
            assert!(hand.clock < 60, "{}", hand.table());
            hand.event(Event::Due);
        }
        hand.end(
            TAKE_SLOT,
            End::Job(Box::new(JobEnd {
                after: Some(After {
                    changes: vec![RecordChange::Slot(SlotRow {
                        old: Base::Known {
                            text: "D".into(),
                            stamp: Some(saved.stamp),
                        },
                        decided: (saved.stamp, TextHash::of("D")),
                        ..row
                    })],
                    ..After::default()
                }),
                ..JobEnd::default()
            })),
        );
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        assert_eq!(hand.started(TAKE_IN), 0, "{}", hand.table());
        hand.event(Event::FileTouched(file()));
        while hand.open.iter().any(|e| matches!(e.work, Work::Look(_))) {
            hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
        }
        let given = hand.open[hand.position(TAKE_IN)]
            .given
            .clone()
            .expect("a job");
        assert_eq!(given.record, Some(Arc::new(record(&written))));
    }

    // All cases, not drawn ones: when the change of Holon comes, and if the
    // store refused the late one.
    #[test]
    fn an_edit_in_holon_beside_a_late_take_in_is_written_from_the_newest_base() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Edit {
            WhileItHangs,
            BeforeTheSave,
            AfterTheSave,
        }
        let (old, new) = (shown("A", 1), shown("B", 2));
        for edit in [Edit::WhileItHangs, Edit::BeforeTheSave, Edit::AfterTheSave] {
            for landed in [true, false] {
                let case = format!("{edit:?}, landed {landed}");
                let mut hand = Hand::start(Loaded {
                    files: vec![record(&old)],
                    ..Loaded::default()
                });
                hand.end(SCAN, listing(&[&new]));
                hand.end(LOOK, sees_page(DiskSeen::Text(new.clone())));
                let given = hand.open[hand.position(TAKE_IN)]
                    .given
                    .clone()
                    .expect("a job");
                *given.applying.lock().expect("no panic") =
                    Some(TakenText::Known(TextHash::of("B")));
                hangs(&mut hand, TAKE_IN);
                let edits = |hand: &mut Hand| {
                    hand.event(page_changed(2));
                    hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(2))));
                };
                if edit == Edit::WhileItHangs {
                    edits(&mut hand);
                }
                // What the page holds after the end: the user takes back a text
                // that the store refused.
                let on_disk = if landed { &new } else { &old };
                hand.end(
                    TAKE_IN,
                    End::Job(Box::new(JobEnd {
                        marked: Some(TakenText::Known(TextHash::of("B"))),
                        seen: Some(DiskSeen::Text(on_disk.clone())),
                        failed: (!landed).then(|| Reason("no".into())),
                        after: landed.then(|| After {
                            changes: vec![RecordChange::Record(Arc::new(record(&new)))],
                            ..After::default()
                        }),
                        ..JobEnd::default()
                    })),
                );
                if edit == Edit::BeforeTheSave {
                    edits(&mut hand);
                }
                while hand
                    .open
                    .iter()
                    .any(|e| matches!(e.work, Work::SaveRecords(_)))
                {
                    hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
                }
                if edit == Edit::AfterTheSave {
                    if hand.started(WRITE_OUT) == 1 {
                        hand.end(WRITE_OUT, waits());
                    }
                    edits(&mut hand);
                }
                let mut given = None;
                while given.is_none() {
                    while hand.open.iter().any(|e| matches!(e.work, Work::Look(_))) {
                        hand.end(LOOK, sees_page(DiskSeen::Text(on_disk.clone())));
                    }
                    given = hand
                        .open
                        .iter()
                        .find(|e| matches!(e.work, Work::Job(Job::WriteOut(_))))
                        .map(|e| e.given.clone());
                    hand.clock += 1;
                    assert!(hand.clock < 60, "{case}\n{}", hand.table());
                    hand.event(Event::Due);
                }
                let given = given.flatten().expect("a job");
                assert_eq!(given.record, Some(Arc::new(record(on_disk))), "{case}");
                assert_eq!(hand.started(TAKE_IN), 1, "{case}\n{}", hand.table());
            }
        }
    }

    // Example, not a PBT: the time is the whole input.
    #[test]
    fn a_follow_that_fails_is_told_until_a_good_one() {
        let on_disk = shown("A", 1);
        let owing = FileRecord {
            owes: BTreeSet::from([crate::record::Owed::Rows]),
            ..record(&on_disk)
        };
        let mut hand = Hand::start(Loaded {
            files: vec![owing],
            ..Loaded::default()
        });
        hand.end(LOOK, sees_page(DiskSeen::Text(on_disk.clone())));
        hand.end(SCAN, listing(&[&on_disk]));
        hand.end(FOLLOW, End::Follow(Err(Reason("no".into()))));
        hand.end(WRITE_OUT, waits());
        hand.clock += 5;
        hand.event(Event::Due);
        let told = Notice {
            about: crate::notice::About::File(file()),
            what: What::WriteWaits(Reason("no".into())),
            question: None,
        };
        for _ in 0..3 {
            hand.end(FOLLOW, End::Follow(Err(Reason("no".into()))));
            assert_eq!(
                hand.sync.notices(),
                std::slice::from_ref(&told),
                "{}",
                hand.table()
            );
            hand.clock += 5;
            hand.event(Event::Due);
        }
        hand.end(FOLLOW, End::Follow(Ok(())));
        assert!(hand.sync.notices().is_empty(), "{:?}", hand.sync.notices());
    }

    // Example, not a PBT: the time and the stamp of each take-in are the whole
    // input, and only the net has them.
    #[test]
    fn a_page_that_stays_cut_in_a_letter_is_told_to_a_take_in_five_seconds_later() {
        let old = shown("A", 1);
        let listed = Listed {
            file: file(),
            stamp: shown("B", 2).stamp,
            kind: ListedKind::Page,
        };
        let mut hand = Hand::start(Loaded {
            files: vec![record(&old)],
            ..Loaded::default()
        });
        hand.end(LOOK, sees_page(DiskSeen::CutInLetter(shown("B", 2))));
        hand.end(
            SCAN,
            End::Scan(Ok(Listing {
                files: vec![listed],
                still: true,
                ..Listing::default()
            })),
        );
        let told = |hand: &Hand| {
            let job = hand
                .open
                .iter()
                .find(|e| matches!(e.work, Work::Job(Job::TakeIn(_))));
            let job = job.unwrap_or_else(|| panic!("no take-in runs\n{}", hand.table()));
            job.given.as_ref().expect("a job has its input").cut_before
        };
        let sees = |hand: &mut Hand, cut: &Shown, refusal: Option<crate::record::Refusal>| {
            let changes = refusal.map(|refusal| {
                RecordChange::Record(Arc::new(FileRecord {
                    refusal: Some(refusal),
                    ..record(&old)
                }))
            });
            hand.end(
                TAKE_IN,
                End::Job(Box::new(JobEnd {
                    seen: Some(DiskSeen::CutInLetter(cut.clone())),
                    after: Some(After {
                        changes: changes.into_iter().collect(),
                        ..After::default()
                    }),
                    ..JobEnd::default()
                })),
            );
        };
        let (first, second) = (shown("B", 2), shown("B", 3));
        assert_eq!(told(&hand), None);
        sees(&mut hand, &first, None);
        hand.clock = 3;
        hand.event(page_changed(1));
        assert_eq!(
            told(&hand),
            None,
            "an edit in Holon does not make the wait shorter"
        );
        sees(&mut hand, &first, None);
        hand.clock = 8;
        hand.event(Event::Due);
        assert_eq!(told(&hand), Some((first.stamp, TextHash::of("B"))));
        sees(&mut hand, &second, None);
        hand.clock = 12;
        hand.event(page_changed(2));
        assert_eq!(told(&hand), None, "a new stamp starts again");
        sees(&mut hand, &second, None);
        hand.clock = 17;
        hand.event(Event::Due);
        assert_eq!(told(&hand), Some((second.stamp, TextHash::of("B"))));
        sees(
            &mut hand,
            &second,
            Some(crate::record::Refusal {
                cause: crate::record::Cause::CutInLetter,
                saw: Some(TextHash::of("B")),
                names: Default::default(),
                page: None,
            }),
        );
        hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(2))));
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        assert!(
            hand.sync.at_rest(),
            "{:?}\n{}",
            hand.sync.not_at_rest(),
            hand.table()
        );

        hand.event(Event::FileTouched(file()));
        let jobs = hand.started(TAKE_IN);
        hand.end(LOOK, sees_page(DiskSeen::Text(shown("B", 4))));
        assert_eq!(
            hand.started(TAKE_IN),
            jobs + 1,
            "the whole text is not the refused one\n{}",
            hand.table()
        );
    }

    // Example, not a PBT: the text that waits, the refused one and the path are
    // the whole input.
    #[test]
    fn a_text_that_was_read_waits_only_until_it_is_refused() {
        use crate::record::Cause;
        let refused = |cause: Cause| FileRecord {
            refusal: Some(crate::record::Refusal {
                cause,
                saw: Some(TextHash::of("B")),
                names: Default::default(),
                page: None,
            }),
            ..record(&shown("A", 1))
        };
        let no_page = || Cause::NoPage(Reason("no".into()));
        let gone = || DiskSeen::Gone(crate::file_port::GoneProof { folder: "".into() });
        let there = || DiskSeen::Text(shown("A", 1));
        for (cause, text, cut, disk, waits) in [
            (Cause::CutInLetter, "B", true, there(), false),
            (no_page(), "B", false, there(), false),
            (Cause::CutInLetter, "B", false, there(), true),
            (Cause::CutInLetter, "C", true, there(), true),
            (no_page(), "C", false, there(), true),
            // Nothing at the path holds the refused text: it needs its copy.
            (Cause::CutInLetter, "B", true, gone(), true),
            (no_page(), "B", false, gone(), true),
        ] {
            let case = format!("{cause:?} {text} {cut} {disk:?}");
            let mut hand = Hand::start(Loaded {
                files: vec![refused(cause)],
                ..Loaded::default()
            });
            hand.end(LOOK, sees_page(disk));
            let read = TextRead {
                shown: shown(text, 5),
                cut,
                broken: false,
                page: Some(page()),
                own: true,
                record: None,
                over: true,
                told: false,
                answered: false,
            };
            *hand.sync.texts_read.of(&file()) = vec![read];
            let given = hand.sync.read_before(&file());
            assert_eq!(given.is_some(), waits, "{case}");
        }
    }

    // Example, not a PBT: the cause, the look at the path and the notice are
    // the whole input.
    #[test]
    fn a_refused_text_is_decided_again_only_when_its_file_went() {
        use crate::record::Cause;
        let gone = || DiskSeen::Gone(crate::file_port::GoneProof { folder: "".into() });
        let no_page = || Cause::NoPage(Reason("no".into()));
        for (cause, now, told, decided) in [
            (Cause::Emptied, gone(), false, true),
            (Cause::Emptied, DiskSeen::Text(shown("A", 1)), false, false),
            (no_page(), gone(), false, true),
            (Cause::CutInLetter, gone(), false, true),
            (no_page(), gone(), true, true),
            (no_page(), DiskSeen::Text(shown("A", 1)), false, false),
            (Cause::SecondFile { home: file() }, gone(), false, true),
        ] {
            let case = format!("{cause:?} {now:?} {told}");
            let refusal = crate::record::Refusal {
                cause,
                saw: Some(TextHash::of("B")),
                names: Default::default(),
                page: None,
            };
            let mut hand = Hand::start(Loaded {
                files: vec![FileRecord {
                    refusal: Some(refusal),
                    ..record(&shown("A", 1))
                }],
                ..Loaded::default()
            });
            hand.end(LOOK, sees_page(now));
            let read = TextRead {
                shown: shown("B", 5),
                cut: false,
                broken: false,
                page: Some(page()),
                own: true,
                record: None,
                over: true,
                told,
                answered: false,
            };
            *hand.sync.texts_read.of(&file()) = vec![read];
            assert_eq!(hand.sync.read_before(&file()).is_some(), decided, "{case}");
        }
    }

    fn ends_saves(hand: &mut Hand, no: u64) {
        while let Some(save) = hand.open.iter().find_map(|e| {
            let kind = &*hand.sync.running[&e.id].transition;
            [SAVE_STORE, SAVE_RECORDS].into_iter().find(|k| *k == kind)
        }) {
            let end = if save == SAVE_STORE {
                End::SaveStore(Ok(ChangeNo(no)))
            } else {
                End::SaveRecords(Ok(()))
            };
            hand.end(save, end);
        }
    }

    // Example, not a PBT: whether the text of Holon can be written and how the
    // take-in ends are the whole input. The ends of the jobs are those of the
    // core for these inputs.
    #[test]
    fn a_refusal_beside_a_cut_text_of_the_last_sync_ends_in_a_write_after_an_edit_of_holon() {
        use crate::record::Cause;
        use crate::record::Refusal;
        let (base, cut) = (shown("A", 1), shown("A", 2));
        let refused = |why: &str| FileRecord {
            refusal: Some(Refusal {
                cause: Cause::CannotWrite(Reason(why.into())),
                saw: Some(TextHash::of("A")),
                page: Some(TextHash::of("A")),
                names: Default::default(),
            }),
            ..record(&base)
        };
        let job_end = |seen: DiskSeen, record: Option<FileRecord>| {
            End::Job(Box::new(JobEnd {
                seen: Some(seen),
                after: Some(After {
                    changes: record
                        .map(|r| RecordChange::Record(Arc::new(r)))
                        .into_iter()
                        .collect(),
                    ..After::default()
                }),
                ..JobEnd::default()
            }))
        };
        for (good, unrefuses) in [(true, true), (false, true), (true, false)] {
            let mut hand = Hand::start(Loaded {
                files: vec![refused("block:l ")],
                ..Loaded::default()
            });
            let mut jobs = Vec::new();
            let drive = |hand: &mut Hand, jobs: &mut Vec<String>| {
                for _ in 0..20 {
                    let Some(effect) = hand.open.first() else {
                        return;
                    };
                    let kind = hand.sync.running[&effect.id].transition.to_string();
                    let end = match kind.as_str() {
                        LOOK => sees_page(DiskSeen::CutInLetter(cut.clone())),
                        SCAN => listing(&[&cut]),
                        SAVE_STORE => End::SaveStore(Ok(ChangeNo(1))),
                        SAVE_RECORDS => End::SaveRecords(Ok(())),
                        TAKE_IN => job_end(
                            DiskSeen::CutInLetter(cut.clone()),
                            unrefuses.then(|| record(&base)),
                        ),
                        WRITE_OUT if good => {
                            let written = shown("B", 3);
                            job_end(DiskSeen::Text(written.clone()), Some(record(&written)))
                        }
                        WRITE_OUT => job_end(
                            DiskSeen::CutInLetter(cut.clone()),
                            Some(refused("block:m ")),
                        ),
                        other => panic!("{other}\n{}", hand.table()),
                    };
                    hand.end(&kind, end);
                    jobs.push(kind);
                }
                panic!("no rest\n{}", hand.table());
            };
            drive(&mut hand, &mut jobs);
            jobs.push("edit".into());
            hand.event(page_changed(1));
            drive(&mut hand, &mut jobs);
            let case = format!("good {good}, unrefuses {unrefuses}: {jobs:?}");
            assert!(hand.sync.at_rest(), "{case}\n{}", hand.table());
            let after_edit = &jobs[jobs.iter().position(|j| j == "edit").expect("an edit")..];
            assert!(after_edit.iter().any(|j| j == WRITE_OUT), "{case}");
            assert_eq!(hand.sync.notices().len(), usize::from(!good), "{case}");
        }
    }

    // Example, not a PBT: the order of the events is the whole input. The ends
    // of the jobs are those of the core for these inputs.
    #[test]
    fn a_cut_file_that_holon_cannot_rewrite_is_asked_about_again_after_an_edit_of_holon() {
        use crate::record::Cause;
        use crate::record::Refusal;
        let cut = shown("B", 2);
        let refusal = |cause| Refusal {
            cause,
            saw: Some(TextHash::of("B")),
            page: Some(TextHash::of("A")),
            names: Default::default(),
        };
        let of_cut = || Cause::CutInLetter;
        let asked = FileRecord {
            refusal: Some(refusal(of_cut())),
            ..record(&shown("A", 1))
        };
        let mut hand = Hand::start(Loaded {
            files: vec![asked.clone()],
            ..Loaded::default()
        });
        hand.end(LOOK, sees_page(DiskSeen::CutInLetter(cut.clone())));
        hand.end(SCAN, listing(&[&cut]));
        hand.event(Event::Answer(
            Asked::File(file()),
            Answer {
                choice: crate::notice::Choice::RewriteFromStore,
                saw: crate::notice::Versions {
                    file: Some(TextHash::of("B")),
                    page: Some(TextHash::of("A")),
                },
                by: crate::notice::By::User,
            },
        ));
        let ends = |hand: &mut Hand, kind: &str, record: &FileRecord, no: u64| {
            hand.end(
                kind,
                End::Job(Box::new(JobEnd {
                    seen: Some(DiskSeen::CutInLetter(cut.clone())),
                    after: Some(After {
                        changes: vec![RecordChange::Record(Arc::new(record.clone()))],
                        ..After::default()
                    }),
                    ..JobEnd::default()
                })),
            );
            ends_saves(hand, no);
        };
        let cannot = FileRecord {
            refusal: Some(refusal(Cause::CannotWrite(Reason("block:l ".into())))),
            ..asked.clone()
        };
        ends(&mut hand, GIVE_ANSWER, &cannot, 0);
        let told = |hand: &Hand| {
            let notices = hand.sync.notices();
            assert_eq!(notices.len(), 1, "{notices:?}\n{}", hand.table());
            let notice = notices.into_iter().next().expect("one");
            let What::Refused(cause) = notice.what.clone() else {
                panic!("{notice:?}")
            };
            (cause, notice.question.map(|q| q.choices))
        };
        assert!(matches!(told(&hand), (Cause::CannotWrite(_), None)));
        let jobs = hand.started(TAKE_IN);
        assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());

        hand.event(page_changed(1));
        hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
        assert_eq!(hand.started(TAKE_IN), jobs + 1, "{}", hand.table());
        let given = hand.open[hand.position(TAKE_IN)]
            .given
            .as_ref()
            .expect("a job has its input");
        assert_eq!(
            (given.cut_before, given.record.as_deref()),
            (None, Some(&cannot)),
            "the refusal of the record is the proof that the cut text stood"
        );
        ends(&mut hand, TAKE_IN, &asked, 1);
        assert!(
            hand.sync.at_rest(),
            "{:?}\n{}",
            hand.sync.not_at_rest(),
            hand.table()
        );
        assert_eq!(
            told(&hand),
            (
                of_cut(),
                Some(vec![crate::notice::Choice::RewriteFromStore])
            )
        );
    }

    // All cases, not drawn ones: what the first look and the first job of the
    // slot find.
    #[test]
    fn a_slot_taken_in_before_the_start_is_compared_once_and_stays_until_then() {
        let on_disk = shown("A", 1);
        // Old enough to go at once.
        let row = SlotRow {
            changed: Some(WallTime(1)),
            ..slot_row("s1", -SLOT_OLD_WALL_MS - 1)
        };
        let failure = Reason("no".into());
        let ends = |after, failed| {
            End::Job(Box::new(JobEnd {
                after,
                failed,
                ..JobEnd::default()
            }))
        };
        for way in [
            "ends well",
            "is empty",
            "cannot be read",
            "fails",
            "waits",
            "hangs",
            "stops",
        ] {
            let mut hand = Hand::start(Loaded {
                files: vec![record(&on_disk)],
                slots: vec![row.clone()],
                ..Loaded::default()
            });
            hand.end(LOOK, sees_page(DiskSeen::Text(on_disk.clone())));
            hand.end(SCAN, listing(&[&on_disk]));
            hand.end(WRITE_OUT, waits());
            let jobs = |hand: &Hand| (hand.started(TAKE_SLOT), hand.started(REMOVE_SLOT));
            let case = |hand: &Hand| format!("the slot {way}\n{}", hand.table());
            assert_eq!(jobs(&hand), (0, 0), "{}", case(&hand));
            let mut tries = 1;
            match way {
                "is empty" => {
                    hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Empty));
                    hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
                    assert_eq!(jobs(&hand), (0, 0), "{}", case(&hand));
                    assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());
                    continue;
                }
                "stops" => {
                    hand.event(Event::Stop);
                    hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(0))));
                    hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Stamp(row.decided.0)));
                    assert_eq!(jobs(&hand), (0, 0), "{}", case(&hand));
                    assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());
                    continue;
                }
                "cannot be read" => {
                    hand.end(
                        LOOK_SLOT,
                        End::LookSlot(SlotSeen::Unreadable(failure.clone())),
                    );
                    assert_eq!(jobs(&hand), (0, 0), "{}", case(&hand));
                    hand.clock += 6;
                    hand.event(Event::Due);
                }
                _ => {}
            }
            hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Stamp(row.decided.0)));
            assert_eq!(jobs(&hand), (1, 0), "{}", case(&hand));
            if way == "fails" || way == "waits" {
                hand.end(
                    TAKE_SLOT,
                    match way {
                        "fails" => ends(None, Some(failure.clone())),
                        _ => ends(Some(After::default()), None),
                    },
                );
                let told = |n: &Notice| n.what == What::WriteWaits(failure.clone());
                assert_eq!(
                    hand.sync.notices().iter().any(told),
                    way == "fails",
                    "{}",
                    case(&hand)
                );
                assert!(!hand.sync.at_rest(), "{}", case(&hand));
                hand.event(page_changed(1));
                hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
                // The page is not held back.
                hand.end(WRITE_OUT, waits());
                hand.clock += 6;
                hand.event(Event::Due);
                tries = 2;
            }
            if way == "hangs" {
                hangs(&mut hand, TAKE_SLOT);
            }
            assert_eq!(jobs(&hand), (tries, 0), "{}", case(&hand));
            hand.end(
                TAKE_SLOT,
                ends(
                    Some(After {
                        changes: vec![RecordChange::Slot(row.clone())],
                        ..After::default()
                    }),
                    None,
                ),
            );
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            assert_eq!(jobs(&hand), (tries, 1), "{}", case(&hand));
            assert!(hand.sync.notices().is_empty(), "{:?}", hand.sync.notices());
            hand.end(REMOVE_SLOT, End::RemoveSlot(SlotEnd::Removed));
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            assert_eq!(jobs(&hand), (tries, 1), "{}", case(&hand));
            assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());
        }
    }

    // The property of the tester sees only the end state: here each kind of
    // work starts exactly as often as one edit needs. Example, not a PBT: the
    // order of the ends is fixed by hand.
    #[test]
    fn one_edit_starts_each_kind_of_work_once_and_comes_to_rest() {
        let (old, edited, written) = (shown("A", 1), shown("B", 2), shown("C", 3));
        let synced = |on_disk: &Shown, store: &[(StoreDoc, ChangeNo)]| JobEnd {
            seen: Some(DiskSeen::Text(on_disk.clone())),
            after: Some(After {
                changes: vec![RecordChange::Record(Arc::new(record(on_disk)))],
                store: store.to_vec(),
                ..After::default()
            }),
            ..JobEnd::default()
        };
        let mut hand = Hand::start(Loaded {
            files: vec![record(&old)],
            ..Loaded::default()
        });

        hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
        let listed = Listed {
            file: file(),
            stamp: old.stamp,
            kind: ListedKind::Page,
        };
        hand.end(
            SCAN,
            End::Scan(Ok(Listing {
                files: vec![listed],
                still: true,
                ..Listing::default()
            })),
        );
        hand.end(WRITE_OUT, End::Job(Box::new(synced(&old, &[]))));
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        assert!(hand.sync.at_rest(), "{}", hand.table());

        hand.event(Event::FileTouched(file()));
        hand.end(LOOK, sees_page(DiskSeen::Text(edited.clone())));
        let changed = ChangeNo(5);
        hand.end(
            TAKE_IN,
            End::Job(Box::new(JobEnd {
                marked: Some(TakenText::Known(TextHash::of(&edited.text))),
                ..synced(&edited, &[(StoreDoc::Global, changed)])
            })),
        );
        assert!(
            !hand.starts.contains_key(FOLLOW) && hand.starts[SAVE_RECORDS] == 1,
            "{}",
            hand.table()
        );
        hand.event(page_changed(5));
        hand.end(SAVE_STORE, End::SaveStore(Ok(changed)));
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));

        let slot = SlotName(".holon/slots/1".into());
        let opened = FileRecord {
            open_write: Some(crate::record::OpenWrite {
                change: FileChange::Exchange {
                    path: file(),
                    expect: edited.clone(),
                    text: written.text.clone(),
                },
                lines: BTreeSet::new(),
                slot: slot.clone(),
            }),
            ..record(&edited)
        };
        let opened_slot = row_of_open_write(&opened, at(1), &Words);
        hand.end(
            WRITE_OUT,
            End::Job(Box::new(JobEnd {
                opened: Some(opened),
                opened_slot,
                came_off: Some(edited.clone()),
                ..synced(&written, &[])
            })),
        );
        hand.event(Event::FileTouched(file()));
        hand.end(LOOK, sees_page(DiskSeen::Text(written.clone())));
        hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Stamp(edited.stamp)));
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));

        assert!(
            hand.sync.at_rest() && hand.open.is_empty(),
            "{}",
            hand.table()
        );
        let expected = [
            (LOOK, 3),
            (LOOK_SLOT, 1),
            (SAVE_RECORDS, 3),
            (SAVE_STORE, 1),
            (SCAN, 1),
            (TAKE_IN, 1),
            (WRITE_OUT, 2),
        ];
        assert_eq!(
            hand.starts,
            expected.map(|(k, n)| (k.to_string(), n)).into(),
            "{}",
            hand.table()
        );
    }

    // All cases, not drawn ones: how the first take-in of a file ends, and if
    // its store change began.
    #[test]
    fn a_file_without_a_record_remembers_the_text_that_the_store_can_have() {
        let new = shown("B", 2);
        let mark = TakenText::Known(TextHash::of("B"));
        for (hangs, in_doubt) in [(false, false), (false, true), (true, false), (true, true)] {
            let case = format!("hangs {hangs}, in doubt {in_doubt}");
            let mut hand = Hand::start(Loaded::default());
            hand.end(SCAN, listing(&[&new]));
            hand.end(LOOK, sees_page(DiskSeen::Text(new.clone())));
            let given = |hand: &Hand| {
                hand.open[hand.position(TAKE_IN)]
                    .given
                    .clone()
                    .expect("a job")
            };
            assert_eq!(given(&hand).record, None, "{case}");
            if hangs {
                *given(&hand).applying.lock().expect("no panic") = Some(mark);
                hand.clock = 11;
                hand.event(Event::Due);
            }
            hand.end(
                TAKE_IN,
                End::Job(Box::new(JobEnd {
                    marked: Some(mark),
                    seen: Some(DiskSeen::Text(new.clone())),
                    failed: Some(Reason("no".into())),
                    apply_in_doubt: in_doubt.then_some(TextHash::of("B")),
                    ..JobEnd::default()
                })),
            );
            hand.clock += 6;
            hand.event(Event::Due);
            let next = given(&hand).record;
            let tried = next.as_ref().map(|r| (r.base.clone(), r.being_taken_in));
            assert_eq!(
                tried,
                in_doubt.then_some((Base::None, Some(mark))),
                "{case}\n{}",
                hand.table()
            );
            hand.end(TAKE_IN, synced(&new));
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            assert_eq!(*hand.sync.records[&file()], record(&new), "{case}");
            assert!(hand.sync.tried.is_empty(), "{case}");
        }
    }

    // All cases, not drawn ones: the page changed, or its file. What the jobs
    // see one after the other is the whole input.
    #[test]
    fn a_damaged_page_is_told_by_its_block_until_a_job_sees_it_whole() {
        let old = shown("A", 1);
        for (kind, on_disk) in [(WRITE_OUT, old.clone()), (TAKE_IN, shown("B", 2))] {
            let why = Reason("a bad value".into());
            let line = |id: &str| LineId::parse(id).expect("an id");
            let sees = |damaged: Option<Option<&str>>| {
                End::Job(Box::new(JobEnd {
                    page_seen: damaged.map(|block| crate::job::PageSeen {
                        page: page(),
                        absent: false,
                        damaged: block.map(|id| (line(id), why.clone())),
                    }),
                    seen: Some(DiskSeen::Text(on_disk.clone())),
                    after: Some(After::default()),
                    ..JobEnd::default()
                }))
            };
            let mut hand = Hand::start(Loaded {
                files: vec![record(&old)],
                ..Loaded::default()
            });
            hand.end(LOOK, sees_page(DiskSeen::Text(on_disk.clone())));
            hand.end(SCAN, listing(&[&on_disk]));
            hand.end(kind, sees(None));
            let steps = [
                (Some(Some("block:l")), Some("block:l")),
                (None, Some("block:l")),
                (Some(Some("block:m")), Some("block:m")),
                (Some(None), None),
            ];
            for (no, (seen, told)) in (1..).zip(steps) {
                hand.clock += 10;
                hand.event(if no == 1 {
                    Event::FeedRestarted {
                        pages: vec![page()],
                    }
                } else {
                    page_changed(no)
                });
                hand.end(kind, sees(seen));
                let told = Vec::from_iter(told.map(|id| Notice {
                    about: crate::notice::About::Line(line(id)),
                    what: What::CannotRead(why.clone()),
                    question: None,
                }));
                assert_eq!(hand.sync.notices(), told, "{kind}, change {no}");
                hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(no))));
                if kind == WRITE_OUT {
                    assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());
                }
            }
            assert_eq!(hand.started(SAVE_RECORDS), 0, "{kind}");
        }
    }

    // All cases, not drawn ones: each job that reads the page, with and without
    // a record. Only a change of the page or a new text starts the next try.
    #[test]
    fn a_damaged_page_rests_until_its_store_or_its_text_changes() {
        let old = shown("A", 1);
        let mut wrong = Vec::new();
        for (kind, has_record) in [
            (WRITE_OUT, true),
            (TAKE_IN, true),
            (TAKE_IN, false),
            (TAKE_SLOT, true),
        ] {
            let mut hand = Hand::start(Loaded {
                files: has_record.then(|| record(&old)).into_iter().collect(),
                slots: (kind == TAKE_SLOT)
                    .then(|| slot_row("s1", 0))
                    .into_iter()
                    .collect(),
                ..Loaded::default()
            });
            // Each call ends at once.
            let no = std::cell::Cell::new(0);
            let goes_on = |hand: &mut Hand, text: &Shown, damaged: bool, seconds: u64| {
                let on_disk = if kind == TAKE_IN { text } else { &old };
                for _ in 0..seconds {
                    while let Some(effect) = hand.open.first() {
                        let call = hand.sync.running[&effect.id].transition.to_string();
                        let end = match call.as_str() {
                            SCAN => listing(&[on_disk]),
                            LOOK => sees_page(DiskSeen::Text(on_disk.clone())),
                            LOOK_SLOT => End::LookSlot(SlotSeen::Stamp(text.stamp)),
                            SAVE_STORE => End::SaveStore(Ok(ChangeNo(no.get()))),
                            WRITE_OUT | TAKE_IN | TAKE_SLOT => {
                                End::Job(Box::new(job_that_saw(on_disk, damaged)))
                            }
                            other => panic!("{other} runs"),
                        };
                        hand.end(&call, end);
                    }
                    hand.clock += 1;
                    hand.event(Event::Due);
                }
            };
            let mut rests = |hand: &Hand, step: &str, tries: usize, expected: usize| {
                let why = hand.sync.not_at_rest();
                if tries != expected || why.is_some() {
                    wrong.push(format!(
                        "{kind}, record {has_record}, {step}: {tries} tries, {why:?}"
                    ));
                }
            };
            let mut text = shown("C", 3);
            hand.event(Event::FeedRestarted {
                pages: vec![page()],
            });
            goes_on(&mut hand, &text, true, 20);
            assert!(hand.started(kind) > 0, "{}", hand.table());
            for step in ["nothing", "store", "text", "store again"] {
                let before = hand.started(kind);
                match step {
                    "text" if kind == WRITE_OUT => continue,
                    "text" => {
                        text = shown("D", 4);
                        hand.event(Event::FileTouched(file()));
                    }
                    "nothing" => {}
                    _ => {
                        no.set(no.get() + 1);
                        hand.event(page_changed(no.get()));
                    }
                }
                // Only a look tells that the text of a slot is another one.
                let slot_text = step == "text" && kind == TAKE_SLOT;
                goes_on(&mut hand, &text, true, if slot_text { 600 } else { 20 });
                rests(
                    &hand,
                    step,
                    hand.started(kind) - before,
                    usize::from(step != "nothing"),
                );
            }
            let before = hand.started(kind);
            no.set(no.get() + 1);
            hand.event(page_changed(no.get()));
            goes_on(&mut hand, &text, false, 20);
            assert!(hand.started(kind) > before, "{kind}\n{}", hand.table());
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    // All cases, not drawn ones: what the wait held, and how the write ends.
    #[test]
    fn a_write_that_waits_for_another_file_goes_again_after_its_time_or_a_change() {
        let other = FileKey::parse("b.org").expect("a path");
        let old = shown("A", 1);
        for (held, fails) in [None, Some(TextHash::of("older"))]
            .map(crate::record::Held::from)
            .into_iter()
            .flat_map(|held| [true, false].map(|fails| (held, fails)))
        {
            let case = format!("held {held:?}, fails {fails}");
            let second = FileRecord {
                file: other.clone(),
                page: PageId::parse("block:b").expect("an id"),
                ..record(&old)
            };
            let first = FileRecord {
                waits: vec![crate::record::Wait {
                    row: crate::record::Row::Page(second.page.clone()),
                    held,
                }],
                ..record(&old)
            };
            let mut hand = Hand::start(Loaded {
                files: vec![first, second.clone()],
                ..Loaded::default()
            });
            let starts = Cell::new(0);
            let goes_on = |hand: &mut Hand, new: &Shown| {
                starts.set(0);
                for _ in 0..20 {
                    while let Some(effect) = hand.open.first() {
                        let call = hand.sync.running[&effect.id].transition.to_string();
                        let end = match &effect.work {
                            Work::Scan { .. } => End::Scan(Ok(Listing {
                                files: [(file(), &old), (other.clone(), new)]
                                    .map(|(file, s)| Listed {
                                        file,
                                        stamp: s.stamp,
                                        kind: ListedKind::Page,
                                    })
                                    .to_vec(),
                                still: true,
                                ..Listing::default()
                            })),
                            Work::Look(f) => {
                                let on_disk = if *f == other { new } else { &old };
                                sees_page(DiskSeen::Text(on_disk.clone()))
                            }
                            Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(0))),
                            Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                            Work::Job(Job::WriteOut(p)) if *p == page() => {
                                starts.set(starts.get() + 1);
                                assert!(starts.get() < 20, "{case}: a busy loop");
                                End::Job(Box::new(JobEnd {
                                    seen: (!fails).then(|| DiskSeen::Text(old.clone())),
                                    after: (!fails).then(After::default),
                                    failed: fails.then(|| Reason("no".into())),
                                    ..JobEnd::default()
                                }))
                            }
                            Work::Job(_) => End::Job(Box::new(JobEnd {
                                seen: Some(DiskSeen::Text(new.clone())),
                                after: Some(After {
                                    changes: vec![RecordChange::Record(Arc::new(FileRecord {
                                        file: other.clone(),
                                        page: second.page.clone(),
                                        ..record(new)
                                    }))],
                                    ..After::default()
                                }),
                                ..JobEnd::default()
                            })),
                            work => panic!("{case}: {work:?} runs"),
                        };
                        hand.end(&call, end);
                    }
                    hand.clock += 1;
                    hand.event(Event::Due);
                }
            };
            // A write that decided nothing goes once for each change.
            let right = if fails { 3..=6 } else { 1..=1 };
            goes_on(&mut hand, &old);
            assert!(right.contains(&starts.get()), "{case}: {}", starts.get());
            hand.event(Event::FileTouched(other.clone()));
            goes_on(&mut hand, &shown("B", 2));
            assert!(right.contains(&starts.get()), "{case}: {}", starts.get());
        }
    }

    // Example, not a PBT: one slot whose text changed under the same stamp,
    // which only the read before its removal sees.
    #[test]
    fn a_new_text_in_a_slot_names_its_lines_before_it_is_taken_in() {
        let row = slot_row("s1", 0);
        let old = shown("A", 1);
        let mut hand = Hand::start(Loaded {
            files: vec![record(&old)],
            slots: vec![row.clone()],
            ..Loaded::default()
        });
        let news = Shown {
            text: "N".into(),
            stamp: row.decided.0,
            young: false,
        };
        'read: loop {
            while let Some(effect) = hand.open.first() {
                let call = hand.sync.running[&effect.id].transition.to_string();
                let mut read = false;
                let end = match &effect.work {
                    Work::Scan { .. } => listing(&[&old]),
                    Work::Look(_) => sees_page(DiskSeen::Text(old.clone())),
                    Work::LookSlot { text: false, .. } => {
                        End::LookSlot(SlotSeen::Stamp(row.decided.0))
                    }
                    Work::LookSlot { text: true, .. } => {
                        read = true;
                        End::SlotText(DiskSeen::Text(news.clone()))
                    }
                    Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(0))),
                    Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                    Work::Job(Job::WriteOut(_)) => synced(&old),
                    // It reads the text itself; the last look comes after a
                    // removal that did not get to it.
                    Work::RemoveSlot(..) => End::RemoveSlot(SlotEnd::Failed(Reason("no".into()))),
                    work => panic!("{work:?} runs\n{}", hand.table()),
                };
                hand.end(&call, end);
                if read {
                    break 'read;
                }
            }
            hand.clock += 1;
            assert!(hand.clock < 2_000, "{}", hand.table());
            hand.event(Event::Due);
        }
        let slot = Holder::Slot(row.name);
        for taken_in in [0, 1] {
            let named = hand.sync.holders.get(&LineId::block("N"));
            assert!(
                named.is_some_and(|rows| rows.contains(&slot)),
                "{}",
                hand.table()
            );
            assert_eq!(hand.started(TAKE_SLOT), taken_in, "{}", hand.table());
            hand.clock += SLOT_QUIET_MS.unsigned_abs() / 1_000;
            hand.event(Event::Due);
        }
    }

    // Example, not a PBT: a whole listing and the two jobs are the only input.
    #[test]
    fn a_take_in_of_a_file_that_is_gone_ends_with_its_page() {
        let mut hand = Hand::start(Loaded {
            files: vec![record(&shown("A", 1))],
            ..Loaded::default()
        });
        hand.event(page_changed(1));
        let end = |hand: &Hand, work: &Work, _: u64| {
            let gone = || {
                DiskSeen::Gone(crate::file_port::GoneProof {
                    folder: String::new(),
                })
            };
            Some(match work {
                Work::Scan { .. } => listing(&[]),
                Work::Look(_) => sees_page(gone()),
                Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(2))),
                Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                Work::Job(Job::PageLost(page)) => loses(hand, page, 2),
                // The store lost the page.
                Work::Job(Job::WriteOut(page)) => End::Job(Box::new(JobEnd {
                    page_seen: Some(crate::job::PageSeen {
                        page: page.clone(),
                        absent: true,
                        damaged: None,
                    }),
                    after: Some(After::default()),
                    ..JobEnd::default()
                })),
                Work::Job(Job::TakeIn(_)) => End::Job(Box::new(JobEnd {
                    seen: Some(gone()),
                    after: Some(After::default()),
                    ..JobEnd::default()
                })),
                _ => panic!("{work:?} runs"),
            })
        };
        goes_on(&mut hand, 60, end);
        assert_eq!(hand.started(PAGE_LOST), 2, "{}", hand.table());
        assert_eq!(hand.sync.not_at_rest(), None, "{}", hand.table());
        assert_eq!(hand.sync.notices(), Vec::new());
        let tries = hand.started(TAKE_IN);
        goes_on(&mut hand, 300, end);
        assert_eq!(hand.started(TAKE_IN), tries, "{}", hand.table());
    }

    // Example, not a PBT: the ways of a page out of the store are a closed
    // list; proof.rs has the causes that let the job not start.
    #[test]
    fn a_page_that_goes_is_told_only_while_something_holds_it() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Way {
            Goes,
            JobFails,
            JobHangs,
            SaveFails,
            ListingFails,
        }
        for way in [
            Way::Goes,
            Way::JobFails,
            Way::JobHangs,
            Way::SaveFails,
            Way::ListingFails,
        ] {
            // After a stop between the two jobs the listing still has to come.
            let ended = way == Way::ListingFails;
            let mut hand = Hand::start(Loaded {
                files: Vec::from_iter((!ended).then(|| record(&shown("A", 1)))),
                no_file: Vec::from_iter(ended.then(|| NoFile {
                    page: page(),
                    why: WhyNoFile::Going { at: file() },
                    base: record(&shown("A", 1)).base,
                    lines: Default::default(),
                    base_file: file(),
                    store: None,
                    state: None,
                })),
                ..Loaded::default()
            });
            hand.event(page_changed(1));
            let told = std::cell::Cell::new(false);
            let failed = std::cell::Cell::new(matches!(way, Way::Goes | Way::JobHangs));
            goes_on(&mut hand, 60, |hand, work, runs| {
                let going = |n: &Notice| matches!(n.what, What::NoFile(WhyNoFile::Going { .. }));
                told.set(told.get() || hand.sync.notices().iter().any(going));
                let gone = || {
                    DiskSeen::Gone(crate::file_port::GoneProof {
                        folder: String::new(),
                    })
                };
                Some(match work {
                    Work::Scan { .. } if way == Way::ListingFails && !failed.replace(true) => {
                        End::Scan(Err(ListError::Unreadable(Reason("no".into()))))
                    }
                    Work::Scan { .. } => listing(&[]),
                    Work::Look(_) => sees_page(gone()),
                    Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(2))),
                    // The page left the store, only the end of its row waits.
                    Work::SaveRecords(changes)
                        if way == Way::SaveFails
                            && changes
                                .iter()
                                .any(|c| matches!(c, RecordChange::EndNoFile(_)))
                            && !failed.replace(true) =>
                    {
                        End::SaveRecords(Err(crate::record::RecordError(Reason("no".into()))))
                    }
                    Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                    Work::Job(Job::PageLost(page))
                        if hand.sync.home_of(page.as_str()).is_none() =>
                    {
                        let held = match way {
                            Way::Goes | Way::SaveFails => false,
                            Way::JobFails => failed.get(),
                            Way::JobHangs => runs >= 10,
                            Way::ListingFails => true,
                        };
                        assert_eq!(told.get(), held, "{way:?}\n{}", hand.table());
                        if way == Way::JobHangs && runs < 20 {
                            return None;
                        }
                        if way == Way::JobFails && !failed.replace(true) {
                            return Some(End::Job(Box::new(JobEnd {
                                failed: Some(Reason("no".into())),
                                ..JobEnd::default()
                            })));
                        }
                        loses(hand, page, 2)
                    }
                    Work::Job(Job::PageLost(page)) => loses(hand, page, 2),
                    Work::Job(_) => End::Job(Box::new(JobEnd {
                        seen: Some(gone()),
                        after: Some(After::default()),
                        ..JobEnd::default()
                    })),
                    _ => panic!("{work:?} runs"),
                })
            });
            assert!(failed.get(), "{way:?}: its fault did not come");
            let held = !matches!(way, Way::Goes | Way::SaveFails);
            assert_eq!(told.get(), held, "{way:?}\n{}", hand.table());
            assert_eq!(hand.sync.notices(), Vec::new(), "{way:?}");
        }
    }

    // All cases, not drawn ones: whether the net knows a change of the page
    // before, and what ends the wait. All within the 60 s of the closed folder
    // (UNREADABLE60-1987).
    #[test]
    fn a_take_in_of_a_file_that_is_gone_waits_for_the_file_or_its_page() {
        let nothing = || {
            End::Job(Box::new(JobEnd {
                page_seen: Some(crate::job::PageSeen {
                    page: page(),
                    absent: true,
                    damaged: None,
                }),
                seen: Some(DiskSeen::Gone(crate::file_port::GoneProof {
                    folder: String::new(),
                })),
                after: Some(After::default()),
                ..JobEnd::default()
            }))
        };
        for (known, last) in [(false, false), (true, false), (false, true), (true, true)] {
            for file_comes in [false, true] {
                let kept_files = Vec::from_iter((!last).then(kept));
                let mut hand = Hand::start(Loaded {
                    files: [vec![record(&shown("A", 1))], kept_files].concat(),
                    ..Loaded::default()
                });
                if known {
                    hand.event(page_changed(1));
                }
                let scan = move |listing| if last { listing } else { beside_kept(listing) };
                let end = |on_disk: Option<Shown>| {
                    move |hand: &Hand, work: &Work, _: u64| {
                        if let Some(end) = end_at_kept(work) {
                            return Some(end);
                        }
                        Some(match (work, &on_disk) {
                            (Work::Scan { .. }, None) => scan(proves_nothing(&[])),
                            (Work::Scan { .. }, Some(shown)) => scan(proves_nothing(&[shown])),
                            (Work::Look(_), None) => {
                                sees_page(DiskSeen::Gone(crate::file_port::GoneProof {
                                    folder: String::new(),
                                }))
                            }
                            (Work::Look(_), Some(shown)) => {
                                sees_page(DiskSeen::Text(shown.clone()))
                            }
                            (Work::SaveStore(_), _) => End::SaveStore(Ok(ChangeNo(2))),
                            (Work::SaveRecords(_), _) => End::SaveRecords(Ok(())),
                            (Work::Job(Job::TakeIn(file)), _) => {
                                let effect = hand.open.iter().find(|e| e.work == *work);
                                let given = effect.and_then(|e| e.given.as_ref());
                                let gone = DiskSeen::Gone(crate::file_port::GoneProof {
                                    folder: String::new(),
                                });
                                takes_in_before(file, given.expect("a job"), &gone, None)
                                    .map_or_else(nothing, |end| End::Job(Box::new(end)))
                            }
                            (Work::Job(_), _) => nothing(),
                            _ => panic!("{work:?} runs"),
                        })
                    }
                };
                goes_on(&mut hand, 20, end(None));
                let case = format!("known {known}, last {last}, the file comes {file_comes}");
                let tries = hand.started(TAKE_IN);
                // One at the start and one after each of the two listings. When
                // no file is left, the page's own job looks at the file too,
                // once.
                let lost = hand.started(PAGE_LOST);
                assert_eq!(lost, usize::from(last), "{case}\n{}", hand.table());
                assert!((1..=3 + lost).contains(&tries), "{case}\n{}", hand.table());
                assert_eq!(hand.sync.not_at_rest(), None, "{case}\n{}", hand.table());
                goes_on(&mut hand, 60, end(None));
                assert_eq!(hand.started(TAKE_IN), tries, "{case}\n{}", hand.table());
                if file_comes {
                    hand.event(Event::FileTouched(file()));
                    goes_on(&mut hand, 63, end(Some(shown("B", 2))));
                } else {
                    hand.event(page_changed(2));
                    goes_on(&mut hand, 63, end(None));
                }
                assert!(hand.started(TAKE_IN) > tries, "{case}\n{}", hand.table());
            }
        }
    }

    fn job_that_saw(on_disk: &Shown, damaged: bool) -> JobEnd {
        JobEnd {
            page_seen: Some(crate::job::PageSeen {
                page: page(),
                absent: false,
                damaged: damaged.then(|| {
                    (
                        LineId::parse("block:l").expect("an id"),
                        Reason("bad".into()),
                    )
                }),
            }),
            seen: Some(DiskSeen::Text(on_disk.clone())),
            after: Some(After::default()),
            ..JobEnd::default()
        }
    }

    // Example, not a PBT: the times of the looks are the whole output, and
    // they depend on nothing but the last change of the slot.
    #[test]
    fn a_slot_whose_text_waits_for_a_damaged_page_is_looked_at_less_and_less() {
        let old = shown("A", 1);
        let mut hand = Hand::start(Loaded {
            files: vec![record(&old)],
            slots: vec![slot_row("s1", 0)],
            ..Loaded::default()
        });
        let looks = std::cell::RefCell::new(Vec::new());
        let goes_on = |hand: &mut Hand, text: &Shown, damaged: bool, seconds: u64| {
            for _ in 0..seconds {
                while let Some(effect) = hand.open.first() {
                    let call = hand.sync.running[&effect.id].transition.to_string();
                    let end = match call.as_str() {
                        SCAN => listing(&[&old]),
                        LOOK => sees_page(DiskSeen::Text(old.clone())),
                        LOOK_SLOT => {
                            looks.borrow_mut().push(hand.clock);
                            End::LookSlot(SlotSeen::Stamp(text.stamp))
                        }
                        SAVE_STORE => End::SaveStore(Ok(ChangeNo(1))),
                        SAVE_RECORDS => End::SaveRecords(Ok(())),
                        TAKE_SLOT if !damaged => End::Job(Box::new(JobEnd {
                            after: Some(After {
                                changes: vec![RecordChange::Slot(SlotRow {
                                    decided: (text.stamp, TextHash::of(&text.text)),
                                    ..slot_row("s1", 0)
                                })],
                                ..After::default()
                            }),
                            ..job_that_saw(&old, false)
                        })),
                        WRITE_OUT | TAKE_SLOT => End::Job(Box::new(job_that_saw(&old, damaged))),
                        other => panic!("{other} runs"),
                    };
                    hand.end(&call, end);
                }
                hand.clock += 1;
                hand.event(Event::Due);
            }
        };
        goes_on(&mut hand, &shown("C", 3), true, 1_900);
        assert_eq!(looks.take(), [1, 2, 301, 601, 1_201, 1_801]);
        assert_eq!(hand.started(TAKE_SLOT), 1, "{}", hand.table());
        let newest = shown("D", 4);
        goes_on(&mut hand, &newest, true, 60);
        hand.event(page_changed(1));
        goes_on(&mut hand, &newest, false, 20);
        assert_eq!(hand.started(TAKE_SLOT), 2, "{}", hand.table());
        assert_eq!(hand.sync.not_at_rest(), None, "{}", hand.table());
        let decided = hand.sync.slots[&SlotName("s1".into())].decided;
        assert_eq!(decided, (newest.stamp, TextHash::of(&newest.text)));
        // The job saw the newest text at 1961 s, a change of the slot.
        assert_eq!(looks.take(), [1_962]);
    }

    // All cases, not drawn ones: when the store tells the change is the whole
    // input.
    #[test]
    fn a_page_with_a_line_out_of_reach_is_looked_at_after_a_change_of_another_page() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Told {
            Never,
            BesideTheJob,
            AfterTheJob,
        }
        let other = |no| Event::StoreChanged {
            doc: StoreDoc::Global,
            no: ChangeNo(no),
            pages: vec![PageId::parse("block:z").expect("an id")],
            from_device: false,
        };
        let text = shown("A", 1);
        for line_out_of_reach in [false, true] {
            for told in [Told::Never, Told::BesideTheJob, Told::AfterTheJob] {
                let mut hand = Hand::start(Loaded {
                    files: vec![record(&text)],
                    ..Loaded::default()
                });
                let drive = |hand: &mut Hand, line_out_of_reach: bool, mut beside: bool| {
                    let mut writes = 0;
                    while !hand.open.is_empty() {
                        assert!(writes < 10, "{}", hand.table());
                        let run = &hand.sync.running[&hand.open[0].id];
                        let kind = run.transition.to_string();
                        let of_file = kind == WRITE_OUT && run.key == file().as_str();
                        writes += usize::from(of_file);
                        if of_file && std::mem::take(&mut beside) {
                            hand.event(other(2));
                        }
                        let effect = hand.open.remove(0);
                        let end = match kind.as_str() {
                            SCAN | PROVE_SCAN => listing(&[&text]),
                            LOOK => sees_page(DiskSeen::Text(text.clone())),
                            SAVE_STORE => End::SaveStore(Ok(ChangeNo(2))),
                            SAVE_RECORDS => End::SaveRecords(Ok(())),
                            WRITE_OUT if of_file => End::Job(Box::new(JobEnd {
                                page_seen: Some(crate::job::PageSeen {
                                    page: page(),
                                    absent: false,
                                    damaged: None,
                                }),
                                line_out_of_reach,
                                seen: Some(DiskSeen::Text(text.clone())),
                                after: Some(After::default()),
                                ..JobEnd::default()
                            })),
                            WRITE_OUT | TAKE_IN => End::Job(Box::new(JobEnd {
                                after: Some(After::default()),
                                ..JobEnd::default()
                            })),
                            other => panic!("{other} runs\n{}", hand.table()),
                        };
                        hand.event(Event::Ended(effect.id, Ended(end)));
                    }
                    writes
                };
                // The job beside the change is the first one that finds the
                // line.
                drive(&mut hand, false, false);
                hand.event(page_changed(1));
                let beside = told == Told::BesideTheJob;
                let mut writes = drive(&mut hand, line_out_of_reach, beside);
                if told == Told::AfterTheJob {
                    hand.event(other(2));
                    writes += drive(&mut hand, line_out_of_reach, false);
                }
                let again = line_out_of_reach && told != Told::Never;
                assert_eq!(
                    writes,
                    1 + usize::from(again),
                    "out of reach {line_out_of_reach}, told {told:?}\n{}",
                    hand.table()
                );
            }
        }
    }

    // All cases, not drawn ones: what happens to the file of the damaged page
    // is the whole input.
    #[test]
    fn a_file_of_a_damaged_page_holds_back_the_first_file_of_this_page_only() {
        let id = |name: &str| PageId::parse(name).expect("an id");
        let key = |name: &str| FileKey::parse(name).expect("a path");
        let mut wrong = Vec::new();
        for case in [
            "good",
            "same text",
            "new text",
            "other page",
            "gone",
            "hangs",
            "two files",
        ] {
            let mut disk = BTreeMap::from([(file(), Some(shown("A", 1)))]);
            if case == "two files" {
                disk.insert(key("z.org"), Some(shown("Z", 2)));
            }
            let no = std::cell::Cell::new(0);
            let mut hand = Hand::start(Loaded::default());
            // Ends each call, a take-in only with `take_in`, and gives the
            // pages whose first write started.
            let ends = |hand: &mut Hand,
                        disk: &BTreeMap<FileKey, Option<Shown>>,
                        take_in: Option<&dyn Fn(&Shown) -> End>| {
                let mut written = Vec::new();
                let before = |hand: &Hand, e: &Effect| {
                    let given = e.given.as_ref()?;
                    let read = given.read_before.clone()?;
                    let file = key(&hand.sync.running[&e.id].subject);
                    let now = disk[&file].clone().map_or_else(
                        || {
                            DiskSeen::Gone(crate::file_port::GoneProof {
                                folder: String::new(),
                            })
                        },
                        DiskSeen::Text,
                    );
                    takes_in_before(&file, given, &now, hand.sync.names.get(&file))?;
                    Some(read)
                };
                while let Some(at) = hand.open.iter().position(|e| {
                    take_in.is_some()
                        || before(hand, e).is_some()
                        || &*hand.sync.running[&e.id].transition != TAKE_IN
                }) {
                    let read = before(hand, &hand.open[at]);
                    let effect = hand.open.remove(at);
                    let run = &hand.sync.running[&effect.id];
                    let gone = || {
                        DiskSeen::Gone(crate::file_port::GoneProof {
                            folder: String::new(),
                        })
                    };
                    let seen = |f: &FileKey| disk[f].clone().map_or_else(gone, DiskSeen::Text);
                    let end = match &*run.transition {
                        SCAN => End::Scan(Ok(Listing {
                            files: disk
                                .iter()
                                .filter_map(|(f, text)| {
                                    Some(Listed {
                                        file: f.clone(),
                                        stamp: text.as_ref()?.stamp,
                                        kind: ListedKind::Page,
                                    })
                                })
                                .collect(),
                            still: true,
                            ..Listing::default()
                        })),
                        LOOK => sees_page(seen(&key(&run.subject))),
                        SAVE_STORE => End::SaveStore(Ok(ChangeNo(no.get()))),
                        SAVE_RECORDS => End::SaveRecords(Ok(())),
                        WRITE_OUT => {
                            if run.key == run.subject {
                                written.push(run.subject.clone());
                            }
                            End::Job(Box::new(JobEnd {
                                after: Some(After::default()),
                                ..JobEnd::default()
                            }))
                        }
                        TAKE_IN if read.is_some() => {
                            assert_eq!(written, [""; 0], "{case}: a write before the text");
                            keeps_copy(&read.expect("just seen"))
                        }
                        TAKE_IN => {
                            let text = disk[&key(&run.subject)].as_ref().expect("a text");
                            take_in.expect("asked above")(text)
                        }
                        other => panic!("{other} runs"),
                    };
                    hand.event(Event::Ended(effect.id, Ended(end)));
                }
                written.sort();
                written
            };
            let changed = |hand: &mut Hand, page: &str| {
                no.set(no.get() + 1);
                hand.event(Event::StoreChanged {
                    doc: StoreDoc::Global,
                    no: ChangeNo(no.get()),
                    pages: vec![id(page)],
                    from_device: false,
                });
            };
            let damaged = |text: &Shown| {
                End::Job(Box::new(JobEnd {
                    page_seen: Some(crate::job::PageSeen {
                        page: page(),
                        absent: false,
                        damaged: Some((
                            LineId::parse("block:l").expect("an id"),
                            Reason("bad".into()),
                        )),
                    }),
                    seen: Some(DiskSeen::Text(text.clone())),
                    after: Some(After::default()),
                    ..JobEnd::default()
                }))
            };
            let mut check = |step: &str, written: Vec<String>, expected: &[&str]| {
                if written != expected {
                    wrong.push(format!(
                        "{case}, {step}: {written:?}, expected {expected:?}"
                    ));
                }
            };
            hand.event(Event::FeedRestarted {
                pages: vec![page()],
            });
            check("before the take-in", ends(&mut hand, &disk, None), &[]);
            check("damaged", ends(&mut hand, &disk, Some(&damaged)), &[]);
            changed(&mut hand, "block:b");
            check("a new page", ends(&mut hand, &disk, None), &["block:b"]);
            let touched = match case {
                "good" | "hangs" => None,
                "same text" => Some(Some(shown("A", 9))),
                "gone" | "two files" => Some(None),
                _ => Some(Some(shown("D", 9))),
            };
            if let Some(text) = touched {
                disk.insert(file(), text);
                hand.event(Event::FileTouched(file()));
            } else {
                changed(&mut hand, "block:a");
            }
            let first = ends(&mut hand, &disk, None);
            // The text that was read is taken in first, so the page a is
            // written only after the listing. The file that went can have been
            // at the path of the page b, so a listing tries all pages without
            // a file.
            check(
                "the change",
                first,
                match case {
                    "gone" => &["block:a", "block:b"],
                    "two files" => &["block:b"],
                    _ => &[],
                },
            );
            changed(&mut hand, "block:c");
            // One job at a time: the take-in that runs is before the first
            // write.
            let free = matches!(case, "gone" | "two files");
            check(
                "a page after the change",
                ends(&mut hand, &disk, None),
                if free { &["block:c"] } else { &[] },
            );
            match case {
                "good" => {
                    check(
                        "taken in",
                        ends(&mut hand, &disk, Some(&synced)),
                        &["block:c"],
                    );
                    assert_eq!(
                        hand.sync.home_of("block:a").as_deref(),
                        Some("a.org"),
                        "{}",
                        hand.table()
                    );
                }
                "same text" | "new text" => {
                    let fails = |text: &Shown| {
                        End::Job(Box::new(JobEnd {
                            seen: Some(DiskSeen::Text(text.clone())),
                            failed: Some(Reason("no".into())),
                            ..JobEnd::default()
                        }))
                    };
                    let (now, later): (&[_], &[_]) = if case == "same text" {
                        (&["block:c"], &[])
                    } else {
                        (&[], &["block:c"])
                    };
                    check("no page read", ends(&mut hand, &disk, Some(&fails)), now);
                    hand.clock += 6;
                    hand.event(Event::Due);
                    check(
                        "damaged again",
                        ends(&mut hand, &disk, Some(&damaged)),
                        later,
                    );
                }
                "other page" => {
                    let named = |text: &Shown| {
                        saves(
                            text,
                            FileRecord {
                                page: id("block:x"),
                                ..record(text)
                            },
                        )
                    };
                    check(
                        "taken in",
                        ends(&mut hand, &disk, Some(&named)),
                        &["block:a", "block:c"],
                    );
                }
                "hangs" => {
                    hand.clock += 11;
                    hand.event(Event::Due);
                    check(
                        "the limit",
                        ends(&mut hand, &disk, None),
                        &["block:a", "block:c"],
                    );
                }
                "two files" => {
                    disk.insert(key("z.org"), None);
                    hand.event(Event::FileTouched(key("z.org")));
                    check("both gone", ends(&mut hand, &disk, None), &["block:a"]);
                }
                _ => {}
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    // Example, not a PBT: the feed that names a page of which nothing else
    // tells is the whole input.
    #[test]
    fn a_page_that_only_the_feed_names_at_a_start_gets_one_file() {
        let mut hand = Hand::start(Loaded::default());
        hand.event(Event::FeedRestarted {
            pages: vec![page()],
        });
        hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(0))));
        hand.end(SCAN, listing(&[]));
        assert_eq!(hand.started(WRITE_OUT), 1, "{}", hand.table());
        let written = shown("A", 1);
        hand.end(
            WRITE_OUT,
            End::Job(Box::new(JobEnd {
                opened: Some(record(&written)),
                seen: Some(DiskSeen::Text(written.clone())),
                after: Some(After {
                    changes: vec![RecordChange::Record(Arc::new(record(&written)))],
                    ..After::default()
                }),
                ..JobEnd::default()
            })),
        );
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        assert_eq!(hand.started(WRITE_OUT), 1, "{}", hand.table());
    }

    // All cases, not drawn ones: the calls whose failure is told about a page
    // or a file.
    #[test]
    fn a_failure_is_not_told_beside_the_vault_that_is_not_there() {
        use crate::notice::About;
        let no = || Reason("no".into());
        let (old, new) = (shown("A", 1), shown("B", 2));
        let slot = slot_row("s1", -SLOT_OLD_WALL_MS - 1);
        for (kind, about) in [
            (WRITE_OUT, About::Page(page())),
            (TAKE_IN, About::File(file())),
            (LOOK_SLOT, About::Page(page())),
            (REMOVE_SLOT, About::Page(page())),
            (SAVE_RECORDS, About::Vault),
        ] {
            let fails = |hand: &mut Hand| {
                hand.end(
                    kind,
                    match kind {
                        LOOK_SLOT => End::LookSlot(SlotSeen::Unreadable(no())),
                        REMOVE_SLOT => End::RemoveSlot(SlotEnd::Failed(no())),
                        SAVE_RECORDS => End::SaveRecords(Err(crate::record::RecordError(no()))),
                        _ => End::Job(Box::new(JobEnd {
                            failed: Some(no()),
                            ..JobEnd::default()
                        })),
                    },
                )
            };
            let what = match kind {
                LOOK_SLOT => What::CannotRead(no()),
                SAVE_RECORDS => What::RecordNotSaved(no()),
                _ => What::WriteWaits(no()),
            };
            let has_file = [TAKE_IN, SAVE_RECORDS].contains(&kind);
            let failure = Notice {
                about,
                what,
                question: None,
            };
            let on_disk: Vec<&Shown> = has_file.then_some(&new).into_iter().collect();
            let has_slot = [LOOK_SLOT, REMOVE_SLOT].contains(&kind);
            let mut hand = Hand::start(Loaded {
                files: has_file.then(|| record(&old)).into_iter().collect(),
                slots: has_slot.then(|| slot.clone()).into_iter().collect(),
                ..Loaded::default()
            });
            if has_file {
                hand.end(LOOK, sees_page(DiskSeen::Text(new.clone())));
            }
            hand.end(SCAN, listing(&on_disk));
            if kind == SAVE_RECORDS {
                hand.end(TAKE_IN, synced(&new));
            }
            if kind == WRITE_OUT {
                hand.event(Event::FeedRestarted {
                    pages: vec![page()],
                });
            }
            if kind == REMOVE_SLOT {
                hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Stamp(slot.decided.0)));
            }
            fails(&mut hand);
            if kind == REMOVE_SLOT {
                hand.clock += 1;
                hand.event(Event::Due);
                hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Stamp(slot.decided.0)));
            }
            assert_eq!(
                hand.sync.notices(),
                std::slice::from_ref(&failure),
                "{kind}"
            );

            hand.event(Event::FileTouched(
                FileKey::parse("other.org").expect("a path"),
            ));
            hand.end(LOOK, sees_page(DiskSeen::FolderNotPresent));
            let gone = Notice {
                about: About::Vault,
                what: What::VaultNotThere,
                question: None,
            };
            assert_eq!(hand.sync.notices(), std::slice::from_ref(&gone), "{kind}");
            hand.clock += 6;
            hand.event(Event::Due);
            fails(&mut hand);
            assert_eq!(hand.sync.notices(), [gone], "{kind}");

            the_vault_is_back(&mut hand, &on_disk);
            // A removal is owed until its next end.
            let owed = (kind == REMOVE_SLOT).then(|| failure.clone());
            assert_eq!(
                hand.sync.notices(),
                Vec::from_iter(owed),
                "{kind}: no call failed since"
            );
            hand.clock += 6;
            hand.event(Event::Due);
            fails(&mut hand);
            assert_eq!(hand.sync.notices(), [failure], "{kind}");
        }
    }

    // All cases, not drawn ones: the first write that finds the vault gone
    // ends in its time limit or after it.
    #[test]
    fn a_first_write_that_finds_the_vault_gone_tells_the_vault_and_goes_on_when_it_is_back() {
        for late in [false, true] {
            let mut hand = Hand::start(Loaded::default());
            hand.event(Event::FeedRestarted {
                pages: vec![page()],
            });
            hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(0))));
            hand.end(SCAN, listing(&[]));
            if late {
                hangs(&mut hand, WRITE_OUT);
            }
            hand.end(
                WRITE_OUT,
                End::Job(Box::new(JobEnd {
                    seen: Some(DiskSeen::FolderNotPresent),
                    after: Some(After::default()),
                    ..JobEnd::default()
                })),
            );
            let gone = Notice {
                about: crate::notice::About::Vault,
                what: What::VaultNotThere,
                question: None,
            };
            assert_eq!(hand.sync.notices(), [gone], "late {late}");
            hand.clock += 6;
            hand.event(Event::Due);
            hand.end(SCAN, listing(&[]));
            assert_eq!(hand.sync.notices(), [], "late {late}");
            let written = shown("A", 1);
            hand.end(
                WRITE_OUT,
                End::Job(Box::new(JobEnd {
                    opened: Some(record(&written)),
                    seen: Some(DiskSeen::Text(written.clone())),
                    after: Some(After {
                        changes: vec![RecordChange::Record(Arc::new(record(&written)))],
                        ..After::default()
                    }),
                    ..JobEnd::default()
                })),
            );
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            assert_eq!(hand.started(WRITE_OUT), 2, "late {late}\n{}", hand.table());
            assert_eq!(hand.sync.notices(), [], "late {late}");
        }
    }

    // All cases, not drawn ones: no entry, one, two with the same reason, and
    // each beside damaged notes. The input is only copied into the notices.
    #[test]
    fn each_damaged_row_is_a_notice_of_the_vault_until_the_next_start() {
        let why = |s: &str| Reason(s.into());
        for damaged in [vec![], vec![why("row 1")], vec![why("row"), why("row")]] {
            for notes_lost in [None, Some(why("notes"))] {
                let mut hand = Hand::start(Loaded {
                    damaged: damaged.clone(),
                    notes_lost: notes_lost.clone(),
                    ..Loaded::default()
                });
                let told = Vec::from_iter(notes_lost.iter().chain(&damaged).map(|reason| Notice {
                    about: crate::notice::About::Vault,
                    what: What::CannotRead(reason.clone()),
                    question: None,
                }));
                assert_eq!(hand.sync.notices(), told);
                hand.end(SCAN, listing(&[]));
                assert_eq!(hand.sync.notices(), told, "after a good listing");
                assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());
            }
        }
    }

    // All cases, not drawn ones: the removal ends in its time limit or after
    // it.
    #[test]
    fn each_end_of_a_removal_counts_and_no_look_runs_beside_it() {
        let row = slot_row("s1", -SLOT_OLD_WALL_MS - 1);
        let looks = |hand: &Hand| {
            hand.open
                .iter()
                .any(|e| matches!(e.work, Work::LookSlot { .. }))
        };
        for lost in [false, true] {
            let mut hand = Hand::start(Loaded {
                slots: vec![row.clone()],
                ..Loaded::default()
            });
            hand.end(SCAN, listing(&[]));
            hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Stamp(row.decided.0)));
            hand.clock = 5;
            hand.event(Event::Due);
            hand.position(REMOVE_SLOT);
            assert!(!looks(&hand), "{}", hand.table());
            if !lost {
                let saved = shown("C", 3).stamp;
                hand.end(REMOVE_SLOT, End::RemoveSlot(SlotEnd::Changed(saved)));
                hand.clock = 7;
                hand.event(Event::Due);
                while looks(&hand) {
                    hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Stamp(saved)));
                }
                assert_eq!(hand.started(TAKE_SLOT), 1, "{}", hand.table());
                continue;
            }
            let why = Reason("the text could not be put back".into());
            hand.end(REMOVE_SLOT, End::RemoveSlot(SlotEnd::Failed(why.clone())));
            let waits = Notice {
                about: crate::notice::About::Page(page()),
                what: What::WriteWaits(why),
                question: None,
            };
            hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Empty));
            assert_eq!(hand.sync.notices(), [waits], "{}", hand.table());
            hand.clock = 11;
            hand.event(Event::Due);
            while looks(&hand) {
                hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Empty));
            }
            hand.end(REMOVE_SLOT, End::RemoveSlot(SlotEnd::Removed));
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            assert_eq!(hand.sync.notices(), []);
            assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());
        }
    }

    // All cases, not drawn ones: the calls that no job makes.
    #[test]
    fn a_call_that_failed_is_tried_again_five_seconds_later() {
        let no = || Reason("no".into());
        let (old, new) = (shown("A", 1), shown("B", 2));
        let slot = slot_row("s1", -SLOT_OLD_WALL_MS - 1);
        let mut wrong = Vec::new();
        for kind in [SCAN, LOOK_SLOT, REMOVE_SLOT, SAVE_STORE, SAVE_RECORDS] {
            let has_slot = [LOOK_SLOT, REMOVE_SLOT].contains(&kind);
            let mut hand = Hand::start(Loaded {
                files: (kind == SAVE_RECORDS)
                    .then(|| record(&old))
                    .into_iter()
                    .collect(),
                slots: has_slot.then(|| slot.clone()).into_iter().collect(),
                ..Loaded::default()
            });
            let end = match kind {
                SCAN => End::Scan(Err(ListError::Unreadable(no()))),
                LOOK_SLOT => End::LookSlot(SlotSeen::Unreadable(no())),
                REMOVE_SLOT => {
                    hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Stamp(slot.decided.0)));
                    End::RemoveSlot(SlotEnd::Failed(no()))
                }
                SAVE_STORE => {
                    hand.event(page_changed(1));
                    End::SaveStore(Err(no()))
                }
                _ => {
                    hand.end(LOOK, sees_page(DiskSeen::Text(new.clone())));
                    hand.end(SCAN, listing(&[&new]));
                    hand.end(TAKE_IN, synced(&new));
                    End::SaveRecords(Err(crate::record::RecordError(no())))
                }
            };
            let before = hand.started(kind);
            hand.end(kind, end);
            for (seconds, tries) in [(0, 0), (4, 0), (1, 1)] {
                hand.clock += seconds;
                hand.event(Event::Due);
                if (kind, seconds) == (REMOVE_SLOT, 4) {
                    hand.end(LOOK_SLOT, End::LookSlot(SlotSeen::Stamp(slot.decided.0)));
                }
                if hand.started(kind) - before != tries {
                    wrong.push((kind, hand.clock, hand.started(kind) - before));
                }
            }
        }
        assert!(wrong.is_empty(), "(call, second, tries): {wrong:?}");
    }

    // Example, not a PBT: if a save runs at the restart is the whole input.
    #[test]
    fn a_restart_of_the_feed_saves_the_store_once() {
        let old = shown("A", 1);
        for one_runs in [false, true] {
            let mut hand = Hand::start(Loaded {
                files: vec![record(&old)],
                ..Loaded::default()
            });
            if one_runs {
                hand.event(page_changed(1));
            }
            hand.event(Event::FeedRestarted {
                pages: vec![page()],
            });
            if one_runs {
                hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
            }
            assert_eq!(
                hand.started(SAVE_STORE),
                1 + usize::from(one_runs),
                "{}",
                hand.table()
            );
            hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
            assert_eq!(
                hand.started(SAVE_STORE),
                1 + usize::from(one_runs),
                "{}",
                hand.table()
            );
        }
    }

    fn sees(on_disk: Option<&Shown>) -> DiskSeen {
        match on_disk {
            Some(shown) => DiskSeen::Text(shown.clone()),
            None => DiskSeen::Gone(crate::file_port::GoneProof {
                folder: String::new(),
            }),
        }
    }

    /// The end of a write that the disk refused before the exchange.
    fn disk_refuses(on_disk: Option<&Shown>) -> End {
        let refused = FileRecord {
            base: on_disk.map_or(Base::None, |s| record(s).base),
            refusal: Some(crate::record::Refusal {
                cause: crate::record::Cause::DiskRefuses(Reason("read-only".into())),
                saw: None,
                names: Default::default(),
                page: None,
            }),
            ..record(&shown("", 0))
        };
        End::Job(Box::new(JobEnd {
            seen: Some(sees(on_disk)),
            after: Some(After {
                changes: vec![RecordChange::Record(Arc::new(refused))],
                ..After::default()
            }),
            ..JobEnd::default()
        }))
    }

    /// The disk refused the first write of a page change, and the net rests.
    fn refused_by_the_disk(on_disk: Option<&Shown>) -> Hand {
        let mut hand = Hand::start(Loaded {
            files: on_disk.map(record).into_iter().collect(),
            ..Loaded::default()
        });
        if let Some(old) = on_disk {
            hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
        }
        hand.end(SCAN, listing(&Vec::from_iter(on_disk)));
        // A start writes each page that has a file.
        if on_disk.is_none() {
            hand.event(page_changed(1));
            hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
        }
        hand.end(WRITE_OUT, disk_refuses(on_disk));
        assert_eq!(hand.started(WRITE_OUT), 1, "{}", hand.table());
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        assert!(
            hand.sync.at_rest(),
            "{:?}\n{}",
            hand.sync.not_at_rest(),
            hand.table()
        );
        assert_eq!(hand.sync.notices().len(), 1, "{:?}", hand.sync.notices());
        hand
    }

    // Example, not a PBT: if the page has a file is the whole input.
    #[test]
    fn a_write_that_the_disk_refused_is_tried_again_after_a_good_listing() {
        let old = shown("A", 1);
        for on_disk in [None, Some(&old)] {
            let mut hand = refused_by_the_disk(on_disk);
            let saw = sees(on_disk);
            hand.clock = 100;
            hand.event(Event::FileTouched(file()));
            hand.end(LOOK, sees_page(saw));
            while hand.started(SCAN) < 2 {
                assert!(hand.clock < 400, "{}", hand.table());
                hand.clock += 1;
                hand.event(Event::Due);
            }
            let failed = Err(crate::file_port::ListError::Unreadable(Reason("no".into())));
            hand.end(SCAN, End::Scan(failed));
            assert_eq!(hand.started(WRITE_OUT), 1, "{on_disk:?}\n{}", hand.table());
            for (tries, good) in [(2, false), (3, true)] {
                while hand.started(WRITE_OUT) < tries {
                    assert!(hand.clock < 1_200, "{on_disk:?}\n{}", hand.table());
                    hand.clock += 1;
                    hand.event(Event::Due);
                    if runs(&hand, SCAN) {
                        hand.end(SCAN, listing(&Vec::from_iter(on_disk)));
                        if on_disk.is_none() {
                            hand.end(LOOK, sees_page(sees(None)));
                        }
                    }
                }
                assert_eq!(hand.sync.notices().len(), 1, "{:?}", hand.sync.notices());
                hand.end(
                    WRITE_OUT,
                    if good {
                        synced(&shown("B", 2))
                    } else {
                        disk_refuses(on_disk)
                    },
                );
                hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
                assert_eq!(
                    hand.sync.notices().is_empty(),
                    good,
                    "{:?}",
                    hand.sync.notices()
                );
            }
        }
    }

    // Example, not a PBT: if the page has a file, and when another path is
    // touched, are the whole input.
    #[test]
    fn a_write_that_the_disk_refuses_is_tried_less_and_less() {
        let old = shown("A", 1);
        for (on_disk, by_the_try) in [
            (None, true),
            (None, false),
            (Some(&old), true),
            (Some(&old), false),
        ] {
            let mut hand = refused_by_the_disk(on_disk);
            hand.event(Event::Watching(false));
            let mut tries = vec![hand.clock];
            let other = || Event::FileTouched(FileKey::parse("b.org").expect("a path"));
            hand.event(other());
            while hand.clock < 1_200 {
                hand.clock += 1;
                hand.event(Event::Due);
                if !by_the_try {
                    hand.event(other());
                }
                while !hand.open.is_empty() {
                    let kind = hand.sync.running[&hand.open[0].id].transition.to_string();
                    let end = match &*kind {
                        LOOK => sees_page(sees(None)),
                        SCAN => listing(&Vec::from_iter(on_disk)),
                        SAVE_RECORDS => End::SaveRecords(Ok(())),
                        WRITE_OUT => disk_refuses(on_disk),
                        other => panic!("{other} has no reason to run"),
                    };
                    hand.end(&kind, end);
                    if kind == WRITE_OUT {
                        tries.push(hand.clock);
                        hand.event(other());
                    }
                }
            }
            let case = format!("{on_disk:?}, {by_the_try}: {tries:?}");
            // Without a watcher the next listing comes after a minute.
            let late = if by_the_try { 61 } else { 5 };
            for t in tries.windows(2) {
                let gap = (t[0] - tries[0] + 60).min(300);
                assert!((gap..=gap + late).contains(&(t[1] - t[0])), "{case}");
            }
            assert!(tries.len() >= 5, "{case}");
        }
    }

    // Example, not a PBT: the second at which the watcher goes is the whole
    // input.
    #[test]
    fn a_watcher_that_goes_brings_the_next_listing_within_a_minute() {
        for (goes, listed) in [(10, 70), (290, 301)] {
            let mut hand = Hand::start(Loaded::default());
            hand.event(Event::Watching(true));
            hand.end(SCAN, listing(&[]));
            hand.clock = goes;
            hand.event(Event::Watching(false));
            hand.clock = listed - 1;
            hand.event(Event::Due);
            assert_eq!(hand.started(SCAN), 1, "{}", hand.table());
            hand.clock = listed;
            hand.event(Event::Due);
            assert_eq!(hand.started(SCAN), 2, "{}", hand.table());
        }
    }

    // Example, not a PBT: the kind of the job and how long it takes are the
    // whole input.
    #[test]
    fn a_job_that_is_slow_each_time_ends_good_and_a_dead_one_holds_the_others_back_for_ten_seconds()
    {
        let other = FileKey::parse("b.org").expect("a path");
        let (old, new, fast) = (shown("A", 1), shown("B", 2), shown("D", 4));
        for (kind, takes) in [WRITE_OUT, TAKE_IN]
            .into_iter()
            .flat_map(|kind| [33, 66, 100].map(|t| (kind, t)))
        {
            let case = format!("{kind}, {takes} s");
            let second = PageId::parse("block:b").expect("an id");
            let records = vec![
                record(&old),
                FileRecord {
                    file: other.clone(),
                    page: second,
                    ..record(&old)
                },
            ];
            let mut hand = Hand::start(Loaded {
                files: records,
                ..Loaded::default()
            });
            let (newest, takes) = (Cell::new(&new), Cell::new(takes));
            let end = |hand: &Hand, work: &Work, ran: u64| {
                let new = newest.get();
                let done = matches!(&hand.sync.records[&file()].base, Base::Known { text, .. } if *text == new.text);
                let on_disk = if done || kind == TAKE_IN { new } else { &old };
                Some(match work {
                    Work::Look(f) => {
                        sees_page(sees(Some(if *f == file() { on_disk } else { &old })))
                    }
                    Work::Scan { .. } => End::Scan(Ok(Listing {
                        files: [(file(), on_disk), (other.clone(), &old)]
                            .map(|(file, s)| Listed {
                                file,
                                stamp: s.stamp,
                                kind: ListedKind::Page,
                            })
                            .to_vec(),
                        still: true,
                        ..Listing::default()
                    })),
                    Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(0))),
                    Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                    Work::Job(job)
                        if *job == Job::TakeIn(file()) || *job == Job::WriteOut(page()) =>
                    {
                        if ran < takes.get() {
                            return None;
                        }
                        let stopped = hand
                            .sync
                            .running
                            .values()
                            .any(|r| r.hung && r.work == *work);
                        if stopped {
                            End::Job(Box::new(JobEnd {
                                failed: Some(Reason("too late".into())),
                                ..JobEnd::default()
                            }))
                        } else {
                            synced(new)
                        }
                    }
                    Work::Job(_) => waits(),
                    other => panic!("{other:?} has no reason to run"),
                })
            };
            goes_on(&mut hand, 600, end);
            assert!(
                hand.sync.at_rest(),
                "{case}: {:?}\n{}",
                hand.sync.not_at_rest(),
                hand.table()
            );
            assert_eq!(hand.sync.notices(), [], "{case}");
            assert!(
                hand.started(kind) <= 5,
                "{case}: one of them is the other file\n{}",
                hand.table()
            );

            if kind == TAKE_IN {
                newest.set(&fast);
                takes.set(0);
                hand.event(Event::FileTouched(file()));
                goes_on(&mut hand, 620, end);
            }
            let before = hand.started(TAKE_IN);
            for f in [file(), other.clone()] {
                hand.event(Event::FileTouched(f));
                hand.end(LOOK, sees_page(sees(Some(&shown("C", 3)))));
            }
            assert_eq!(
                hand.started(TAKE_IN),
                before + 1,
                "{case}\n{}",
                hand.table()
            );
            for (seconds, started) in [(9, 1), (1, 2)] {
                hand.clock += seconds;
                hand.event(Event::Due);
                assert_eq!(
                    hand.started(TAKE_IN),
                    before + started,
                    "{case}\n{}",
                    hand.table()
                );
            }
        }
    }

    // All cases, not drawn ones: which kind of save hangs.
    #[test]
    fn a_good_save_ends_only_the_notice_of_its_own_document_or_file() {
        let other = FileKey::parse("b.org").expect("a path");
        let (old, new) = (shown("A", 1), shown("B", 2));
        for kind in [SAVE_STORE, SAVE_RECORDS] {
            let second = PageId::parse("block:b").expect("an id");
            let of_other = |on_disk: &Shown| FileRecord {
                file: other.clone(),
                page: second.clone(),
                ..record(on_disk)
            };
            let mut hand = Hand::start(Loaded {
                files: vec![record(&old), of_other(&old)],
                ..Loaded::default()
            });
            let edited = Cell::new(false);
            let on_disk = |f: &FileKey| {
                if *f == file() || edited.get() {
                    &new
                } else {
                    &old
                }
            };
            let end = |_: &Hand, work: &Work, ran: u64| {
                let hangs = match work {
                    Work::SaveStore(doc) => kind == SAVE_STORE && *doc == StoreDoc::Global,
                    Work::SaveRecords(changes) => {
                        kind == SAVE_RECORDS
                            && changes
                                .iter()
                                .any(|c| matches!(c, RecordChange::Record(r) if r.file == file()))
                    }
                    _ => false,
                };
                if hangs && ran < 200 {
                    return None;
                }
                Some(match work {
                    Work::Look(f) => sees_page(sees(Some(on_disk(f)))),
                    Work::Scan { .. } => End::Scan(Ok(Listing {
                        files: [file(), other.clone()]
                            .map(|f| Listed {
                                stamp: on_disk(&f).stamp,
                                file: f,
                                kind: ListedKind::Page,
                            })
                            .to_vec(),
                        still: true,
                        ..Listing::default()
                    })),
                    Work::SaveStore(StoreDoc::Global) => End::SaveStore(Ok(ChangeNo(1))),
                    Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(2))),
                    Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                    Work::Job(Job::TakeIn(f)) if *f == other => End::Job(Box::new(JobEnd {
                        seen: Some(sees(Some(&new))),
                        after: Some(After {
                            changes: vec![RecordChange::Record(Arc::new(of_other(&new)))],
                            ..After::default()
                        }),
                        ..JobEnd::default()
                    })),
                    Work::Job(Job::TakeIn(_)) => synced(&new),
                    Work::Job(_) => waits(),
                    other => panic!("{other:?} has no reason to run"),
                })
            };
            if kind == SAVE_STORE {
                hand.event(page_changed(1));
            }
            // The retry beside the hung save starts five seconds later.
            goes_on(&mut hand, 32, end);
            let told = hand.sync.notices();
            assert_eq!(told.len(), 1, "{kind} {told:?}\n{}", hand.table());
            let before = hand.started(kind);
            if kind == SAVE_STORE {
                hand.event(Event::StoreChanged {
                    doc: StoreDoc::Layout,
                    no: ChangeNo(2),
                    pages: Vec::new(),
                    from_device: false,
                });
            } else {
                edited.set(true);
                hand.event(Event::FileTouched(other.clone()));
            }
            goes_on(&mut hand, 34, end);
            assert!(hand.started(kind) > before, "{kind}\n{}", hand.table());
            assert_eq!(hand.sync.notices(), told, "{kind}\n{}", hand.table());
            goes_on(&mut hand, 700, end);
            assert_eq!(hand.sync.notices(), [], "{kind}");
            assert!(hand.sync.at_rest(), "{kind} {:?}", hand.sync.not_at_rest());
        }
    }

    // All cases, not drawn ones: a listing in time and a late one.
    #[test]
    fn a_listing_ends_no_notice_of_a_kept_copy_that_is_newer_than_its_start() {
        let old = shown("A", 1);
        let copy = FileKey::parse("a copy.org").expect("a path");
        for seconds in [50, 70] {
            let mut hand = Hand::start(Loaded {
                files: vec![record(&old)],
                ..Loaded::default()
            });
            hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
            hand.clock = 9;
            hand.end(
                WRITE_OUT,
                End::Job(Box::new(JobEnd {
                    kept: vec![KeptRow {
                        why: None,
                        at: copy.clone(),
                        lost: Vec::new(),
                        may_be_in: None,
                        saved: WallTime(1),
                        dismissed: false,
                    }],
                    after: Some(After::default()),
                    ..JobEnd::default()
                })),
            );
            let told = |hand: &Hand| {
                hand.sync.notices().iter().any(|n| {
                    n.what
                        == What::KeptCopy {
                            at: copy.clone(),
                            lost: Vec::new(),
                            page: None,
                            saved: Some(WallTime(1)),
                        }
                })
            };
            assert!(told(&hand), "{seconds}");
            hand.clock = seconds;
            hand.event(Event::Due);
            hand.end(SCAN, listing(&[&old]));
            assert!(told(&hand), "{seconds}");
            hand.event(Event::WatchLost);
            goes_on(&mut hand, 400, |_, work, _| match work {
                Work::Scan { .. } => Some(listing(&[&old])),
                _ => None,
            });
            assert!(!told(&hand), "{seconds}\n{}", hand.table());
        }
    }

    // One fixed order: each step is the only way to its state.
    #[test]
    fn the_notice_of_a_copy_names_all_values_that_it_lacks_until_the_copy_is_gone() {
        let old = shown("A", 1);
        let copy = FileKey::parse("a copy.org").expect("a path");
        let row = |value: &str, saved| KeptRow {
            why: None,
            at: copy.clone(),
            lost: vec![holon_api::RenderLoss {
                block: holon_api::EntityUri::block("l"),
                field: "p".into(),
                value: value.into(),
                kind: holon_api::LossKind::NoPlace,
            }],
            may_be_in: None,
            saved: WallTime(saved),
            dismissed: false,
        };
        let mut hand = Hand::start(Loaded {
            files: vec![record(&old)],
            kept: vec![row("before the start", 1)],
            ..Loaded::default()
        });
        hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
        hand.clock = 9;
        hand.end(
            WRITE_OUT,
            End::Job(Box::new(JobEnd {
                kept: vec![row("now", 2)],
                after: Some(After::default()),
                ..JobEnd::default()
            })),
        );
        let named = |hand: &Hand| {
            hand.sync.notices().iter().find_map(|n| match &n.what {
                What::KeptCopy { at, lost, .. } if *at == copy => {
                    Some(lost.iter().map(|l| l.value.clone()).collect::<Vec<_>>())
                }
                _ => None,
            })
        };
        let both = Some(vec!["before the start".to_string(), "now".to_string()]);
        assert_eq!(named(&hand), both);
        // The save of an end that began before the newer row lands after it.
        let late = RecordChange::EndKept {
            copy: copy.clone(),
            saved: WallTime(1),
        };
        hand.sync.apply(vec![late], &BTreeMap::new());
        assert_eq!(named(&hand), both);
        let saved = std::cell::RefCell::new(Vec::new());
        for (until, there) in [(400, true), (800, false)] {
            hand.event(Event::WatchLost);
            goes_on(&mut hand, until, |_, work, _| match work {
                Work::Scan { .. } => {
                    let page = Listed {
                        file: record(&old).file,
                        stamp: old.stamp,
                        kind: ListedKind::Page,
                    };
                    let kept = there.then(|| Listed {
                        file: copy.clone(),
                        stamp: old.stamp,
                        kind: ListedKind::KeptCopy,
                    });
                    Some(End::Scan(Ok(Listing {
                        files: std::iter::once(page).chain(kept).collect(),
                        still: true,
                        ..Listing::default()
                    })))
                }
                Work::SaveRecords(changes) => {
                    saved.borrow_mut().extend(changes.iter().cloned());
                    Some(End::SaveRecords(Ok(())))
                }
                _ => None,
            });
            assert_eq!(named(&hand), both.clone().filter(|_| there), "{there}");
            let ends = RecordChange::EndKept {
                copy: copy.clone(),
                saved: WallTime(2),
            };
            let saved = saved.borrow();
            assert_eq!(saved.contains(&ends), !there, "{saved:?}");
        }
        assert_eq!(hand.sync.lost_in_copies, BTreeMap::new());
    }

    /// SWITCHRUNS60-1987: "it ends like the row UNREADABLE60: 60 s". The lock
    /// file of a git that was killed stays, and the kept copy went beside it:
    /// its row can come back for that time, and then it ends. One fixed order:
    /// each step is the only way to its state.
    #[test]
    fn the_values_of_a_copy_that_went_beside_a_dead_lock_end_after_sixty_seconds() {
        let old = shown("A", 1);
        let copy = file_key("a.kept-1.org");
        let mut hand = Hand::start(Loaded {
            files: vec![record(&old)],
            kept: vec![KeptRow {
                why: None,
                at: copy.clone(),
                lost: Vec::new(),
                may_be_in: Some((record(&old).page, UnreadPlace::File(file_key("closed.org")))),
                saved: WallTime(1),
                dismissed: false,
            }],
            ..Loaded::default()
        });
        hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
        // The slow listing brings the last one.
        for (until, there, stays) in [(400, true, true), (455, false, true), (1_200, false, false)]
        {
            hand.event(Event::WatchLost);
            goes_on(&mut hand, until, |_, work, _| match work {
                Work::Scan { .. } => {
                    let listed = |file: &FileKey, kind| Listed {
                        file: file.clone(),
                        stamp: old.stamp,
                        kind,
                    };
                    let page = listed(&record(&old).file, ListedKind::Page);
                    let kept = there.then(|| listed(&copy, ListedKind::KeptCopy));
                    Some(End::Scan(Ok(Listing {
                        files: std::iter::once(page).chain(kept).collect(),
                        still: true,
                        switch_runs: (!there).then(|| "/repo/.git/index.lock".into()),
                        ..Listing::default()
                    })))
                }
                Work::SaveRecords(_) => Some(End::SaveRecords(Ok(()))),
                _ => None,
            });
            assert_eq!(
                hand.sync.lost_in_copies.contains_key(&copy),
                stays,
                "until {until}"
            );
        }
    }

    /// UNREADABLE60-1987: "The copy names the unreadable file as the place
    /// where the page may still be." and "the copy stays, its notice says that
    /// the page is back". All cases: the page is back or not, before a start
    /// and at a job.
    #[test]
    fn the_notice_of_a_copy_says_where_its_page_may_be_and_that_it_is_back() {
        let old = shown("A", 1);
        let copy = file_key("a.kept-1.org");
        let places = [
            UnreadPlace::File(file_key("closed.org")),
            UnreadPlace::Folder("closed".into()),
            UnreadPlace::LockFile("/repo/.git/index.lock".into()),
        ];
        let page_of = |hand: &Hand| {
            hand.sync.notices().into_iter().find_map(|n| match n.what {
                What::KeptCopy { at, page, .. } if at == copy => Some(page),
                _ => None,
            })
        };
        for (back, place) in [false, true]
            .into_iter()
            .flat_map(|b| places.iter().map(move |p| (b, p)))
        {
            for at_start in [true, false] {
                let page = if back {
                    record(&old).page
                } else {
                    holon_api::EntityUri::block("gone")
                };
                let row = KeptRow {
                    why: None,
                    at: copy.clone(),
                    lost: Vec::new(),
                    may_be_in: Some((page, place.clone())),
                    saved: WallTime(1),
                    dismissed: false,
                };
                let mut hand = Hand::start(Loaded {
                    files: vec![record(&old)],
                    kept: Vec::from_iter(at_start.then(|| row.clone())),
                    ..Loaded::default()
                });
                hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
                hand.clock = 9;
                hand.end(
                    WRITE_OUT,
                    End::Job(Box::new(JobEnd {
                        kept: vec![KeptRow {
                            why: None,
                            may_be_in: row.may_be_in.clone().filter(|_| !at_start),
                            ..row
                        }],
                        after: Some(After::default()),
                        ..JobEnd::default()
                    })),
                );
                let wanted = if back {
                    PageOfCopy::IsBack
                } else {
                    PageOfCopy::MayBeIn(place.clone())
                };
                assert_eq!(
                    page_of(&hand),
                    Some(Some(wanted)),
                    "back {back}, {place:?}, at start {at_start}"
                );
            }
        }
    }

    // All cases, not drawn ones: where the copy lies beside the folder that
    // cannot be read. A page beside the copy shows that both follow one rule.
    #[test]
    fn a_listing_that_cannot_read_a_folder_proves_nothing_gone_in_it() {
        let old = shown("A", 1);
        let mut wrong = Vec::new();
        for (unreadable, folder, can_be_there) in [
            ("Sub", "Sub", true),
            ("Sub", "Sub/Deep", true),
            ("Sub", "Other", false),
            ("Sub", "Subway", false),
            ("", "Sub", true),
        ] {
            let case = format!("{unreadable:?} cannot be read, the copy is in {folder:?}");
            let copy = FileKey::parse(&format!("{folder}/a copy.org")).expect("a path");
            let beside = FileKey::parse(&format!("{folder}/a.org")).expect("a path");
            let mut hand = Hand::start(Loaded {
                files: vec![FileRecord {
                    file: beside.clone(),
                    ..record(&old)
                }],
                ..Loaded::default()
            });
            let listed = |file: &FileKey, kind| Listed {
                file: file.clone(),
                stamp: old.stamp,
                kind,
            };
            let page = || listed(&beside, ListedKind::Page);
            let looks = Cell::new(0);
            let goes_on_with = |hand: &mut Hand, files: Vec<Listed>, folders: &[&str]| {
                let until = hand.clock + 400;
                let scans = hand.started(SCAN);
                looks.set(0);
                hand.event(Event::WatchLost);
                goes_on(hand, until, |_, work, _| {
                    Some(match work {
                        Work::Look(_) => {
                            looks.set(looks.get() + 1);
                            sees_page(sees(Some(&old)))
                        }
                        Work::Scan { .. } => End::Scan(Ok(Listing {
                            files: files.clone(),
                            still: true,
                            unreadable: folders
                                .iter()
                                .map(|folder| UnreadableFolder {
                                    folder: (*folder).to_string(),
                                    reason: Reason("no right".into()),
                                })
                                .collect(),
                            ..Listing::default()
                        })),
                        Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                        Work::Job(Job::WriteOut(_)) => End::Job(Box::new(JobEnd {
                            seen: Some(sees(Some(&old))),
                            after: Some(After::default()),
                            ..JobEnd::default()
                        })),
                        other => panic!("{other:?} has no reason to run"),
                    })
                });
                assert!(hand.started(SCAN) > scans, "{case}\n{}", hand.table());
            };
            let told = |hand: &Hand| {
                hand.sync.notices().iter().any(|n| {
                    n.what
                        == What::KeptCopy {
                            at: copy.clone(),
                            lost: Vec::new(),
                            page: None,
                            saved: None,
                        }
                })
            };
            goes_on_with(
                &mut hand,
                vec![page(), listed(&copy, ListedKind::KeptCopy)],
                &[],
            );
            assert!(told(&hand), "{case}");
            goes_on_with(&mut hand, Vec::new(), &[unreadable]);
            if told(&hand) != can_be_there {
                wrong.push(format!("{case}: the notice of the copy"));
            }
            if (looks.get() == 0) != can_be_there {
                wrong.push(format!("{case}: {} looks at the page", looks.get()));
            }
            goes_on_with(&mut hand, vec![page()], &[]);
            assert!(!told(&hand), "{case}, all folders read");
        }
        assert_eq!(wrong, Vec::<String>::new());
    }

    // Example, not a PBT: the page waits in its first file, and an outside move
    // gives it another one with the same number of looks.
    #[test]
    fn a_page_that_waits_in_one_file_is_compared_in_the_next_one() {
        let moved = FileKey::parse("b.org").expect("a path");
        let second = PageId::parse("block:b").expect("an id");
        let (old, new) = (shown("A", 1), shown("B", 2));
        let mut hand = Hand::start(Loaded {
            files: vec![record(&old)],
            ..Loaded::default()
        });
        let after_move = Cell::new(false);
        let writes = Cell::new(0);
        let end = |_: &Hand, work: &Work, _: u64| {
            let a = if after_move.get() { &new } else { &old };
            let takes = |r: FileRecord, on_disk: &Shown| {
                End::Job(Box::new(JobEnd {
                    seen: Some(sees(Some(on_disk))),
                    after: Some(After {
                        changes: vec![RecordChange::Record(Arc::new(r))],
                        ..After::default()
                    }),
                    ..JobEnd::default()
                }))
            };
            Some(match work {
                Work::Look(f) => sees_page(sees(Some(if *f == file() { a } else { &old }))),
                Work::Scan { .. } => End::Scan(Ok(Listing {
                    files: [(file(), a), (moved.clone(), &old)]
                        .into_iter()
                        .take(1 + usize::from(after_move.get()))
                        .map(|(file, s)| Listed {
                            file,
                            stamp: s.stamp,
                            kind: ListedKind::Page,
                        })
                        .collect(),
                    still: true,
                    ..Listing::default()
                })),
                Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(1))),
                Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                Work::Job(Job::TakeIn(f)) if *f == file() => takes(
                    FileRecord {
                        page: second.clone(),
                        ..record(&new)
                    },
                    &new,
                ),
                Work::Job(Job::TakeIn(_)) => takes(
                    FileRecord {
                        file: moved.clone(),
                        ..record(&old)
                    },
                    &old,
                ),
                Work::Job(Job::WriteOut(p)) => {
                    writes.set(writes.get() + u32::from(*p == page()));
                    End::Job(Box::new(JobEnd {
                        seen: Some(sees(Some(if after_move.get() && *p == page() {
                            &old
                        } else {
                            a
                        }))),
                        after: Some(After::default()),
                        ..JobEnd::default()
                    }))
                }
                other => panic!("{other:?} has no reason to run"),
            })
        };
        goes_on(&mut hand, 10, end);
        let before = writes.get();
        assert_eq!(before, 1, "{}", hand.table());
        after_move.set(true);
        hand.event(Event::FileTouched(file()));
        hand.event(Event::WatchLost);
        goes_on(&mut hand, 60, end);
        assert_eq!(
            hand.sync.home_of("block:a"),
            Some("b.org".into()),
            "{}",
            hand.table()
        );
        assert_eq!(writes.get(), before + 1, "{}", hand.table());
    }

    fn a_look_finds_the_vault_gone(hand: &mut Hand) {
        hand.event(Event::FileTouched(
            FileKey::parse("other.org").expect("a path"),
        ));
        hand.end(LOOK, sees_page(DiskSeen::FolderNotPresent));
    }

    /// The listing that runs began before the vault went: only the next one
    /// brings it back.
    fn the_vault_is_back(hand: &mut Hand, on_disk: &[&Shown]) {
        assert!(hand.running(SCAN).overtaken, "{}", hand.table());
        let told = hand.sync.notices();
        hand.end(SCAN, listing(on_disk));
        assert_eq!(hand.sync.notices(), told);
        hand.clock += 5;
        hand.event(Event::Due);
        hand.end(SCAN, listing(on_disk));
    }

    // All cases, not drawn ones: a call of a file and one of a slot, with and
    // without a failure before the call that hangs.
    #[test]
    fn a_call_that_hangs_is_not_told_beside_the_vault_that_is_not_there() {
        let gone = Notice {
            about: crate::notice::About::Vault,
            what: What::VaultNotThere,
            question: None,
        };
        let (old, new) = (shown("A", 1), shown("B", 2));
        for (kind, fails_first) in [
            (TAKE_IN, false),
            (TAKE_IN, true),
            (LOOK_SLOT, false),
            (LOOK_SLOT, true),
        ] {
            let take_in = kind == TAKE_IN;
            let mut hand = Hand::start(Loaded {
                files: take_in.then(|| record(&old)).into_iter().collect(),
                slots: (!take_in).then(|| slot_row("s1", 0)).into_iter().collect(),
                ..Loaded::default()
            });
            if take_in {
                hand.end(LOOK, sees_page(DiskSeen::Text(new.clone())));
            }
            let on_disk: Vec<&Shown> = take_in.then_some(&new).into_iter().collect();
            hand.end(SCAN, listing(&on_disk));
            if fails_first {
                let no = Reason("no".into());
                hand.end(
                    kind,
                    if take_in {
                        End::Job(Box::new(JobEnd {
                            failed: Some(no),
                            ..JobEnd::default()
                        }))
                    } else {
                        End::LookSlot(SlotSeen::Unreadable(no))
                    },
                );
                hand.clock += 6;
                hand.event(Event::Due);
            }
            hangs(&mut hand, kind);
            let told = hand.sync.notices();
            assert_eq!(told.len(), 1 + usize::from(fails_first), "{kind}: {told:?}");
            a_look_finds_the_vault_gone(&mut hand);
            assert_eq!(hand.sync.notices(), std::slice::from_ref(&gone), "{kind}");
            the_vault_is_back(&mut hand, &on_disk);
            assert_eq!(hand.sync.notices(), told, "{kind}: it still hangs");
        }
    }

    // All cases, not drawn ones: the save fails or hangs.
    #[test]
    fn a_failed_save_of_the_store_is_told_beside_the_vault_that_is_not_there() {
        use crate::notice::About;
        for hung in [false, true] {
            let mut hand = Hand::start(Loaded::default());
            hand.end(SCAN, listing(&[]));
            hand.event(page_changed(1));
            let reason = if hung {
                hand.clock = 32;
                hand.event(Event::Due);
                "SaveStore hangs"
            } else {
                hand.end(SAVE_STORE, End::SaveStore(Err(Reason("no".into()))));
                "no"
            };
            a_look_finds_the_vault_gone(&mut hand);
            let told =
                [What::VaultNotThere, What::WriteWaits(Reason(reason.into()))].map(|what| Notice {
                    about: About::Vault,
                    what,
                    question: None,
                });
            assert_eq!(hand.sync.notices(), told, "hung {hung}");
        }
    }

    // Example, not a PBT: the first write is the only job whose next one has
    // another key.
    #[test]
    fn a_first_write_that_ended_late_gives_its_file_more_time() {
        let written = shown("A", 1);
        let mut hand = Hand::start(Loaded::default());
        hand.end(SCAN, listing(&[]));
        hand.event(page_changed(1));
        hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
        hand.clock = 34;
        hand.event(Event::Due);
        hand.end(
            WRITE_OUT,
            End::Job(Box::new(JobEnd {
                opened: Some(record(&written)),
                seen: Some(DiskSeen::Text(written.clone())),
                failed: Some(Reason("too late".into())),
                ..JobEnd::default()
            })),
        );
        assert_eq!(hand.started(WRITE_OUT), 1, "{}", hand.table());
        while hand.started(WRITE_OUT) == 1 {
            if hand
                .open
                .iter()
                .any(|e| matches!(e.work, Work::SaveRecords(_)))
            {
                hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            }
            hand.clock += 1;
            assert!(hand.clock < 60, "{}", hand.table());
            hand.event(Event::Due);
        }
        hand.clock += 40;
        hand.event(Event::Due);
        assert!(!hand.running(WRITE_OUT).hung, "{}", hand.table());
    }

    // Example, not a PBT: two kinds of jobs of one file by turns, all slow.
    #[test]
    fn a_slow_take_in_in_time_leaves_the_write_of_its_file_its_time() {
        let texts = ["B", "C", "D", "E", "F", "G"]
            .map(|text| shown(text, 1 + u64::from(text.as_bytes()[0])));
        let mut hand = Hand::start(Loaded {
            files: vec![record(&shown("A", 1))],
            ..Loaded::default()
        });
        let edits = Cell::new(0);
        let written = Cell::new(false);
        goes_on(&mut hand, 700, |hand, work, ran| {
            let on_disk = &texts[edits.get()];
            Some(match work {
                Work::Look(_) => sees_page(sees(Some(on_disk))),
                Work::Scan { .. } => listing(&[on_disk]),
                Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(0))),
                Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                Work::Job(_) if ran < 33 => return None,
                Work::Job(job) => {
                    let write = matches!(job, Job::WriteOut(_));
                    let stopped = hand
                        .sync
                        .running
                        .values()
                        .any(|r| r.hung && r.work == *work);
                    if stopped && write {
                        edits.set((edits.get() + 1).min(texts.len() - 1));
                    }
                    written.set(written.get() || write && !stopped);
                    if stopped {
                        End::Job(Box::new(JobEnd {
                            seen: Some(sees(Some(&texts[edits.get()]))),
                            failed: Some(Reason("too late".into())),
                            ..JobEnd::default()
                        }))
                    } else {
                        synced(on_disk)
                    }
                }
                other => panic!("{other:?} has no reason to run"),
            })
        });
        assert!(edits.get() > 0, "no write was too late\n{}", hand.table());
        assert!(
            written.get() && hand.started(WRITE_OUT) <= 4,
            "{}",
            hand.table()
        );
        assert!(
            hand.sync.at_rest(),
            "{:?}\n{}",
            hand.sync.not_at_rest(),
            hand.table()
        );
        assert_eq!(hand.sync.notices(), []);
    }

    // Example, not a PBT: if the listing ends in time is the whole input.
    #[test]
    fn a_listing_from_before_the_vault_went_does_not_bring_it_back() {
        let gone = Notice {
            about: crate::notice::About::Vault,
            what: What::VaultNotThere,
            question: None,
        };
        let old = shown("A", 1);
        for hung in [false, true] {
            let mut hand = Hand::start(Loaded {
                files: vec![record(&old)],
                ..Loaded::default()
            });
            let look = hand.open.remove(hand.position(LOOK)).id;
            if hung {
                hand.clock = 61;
                hand.event(Event::Due);
                assert!(hand.running(SCAN).hung, "{}", hand.table());
            }
            hand.event(Event::Ended(
                look,
                Ended(sees_page(DiskSeen::FolderNotPresent)),
            ));
            assert_eq!(hand.sync.notices(), std::slice::from_ref(&gone), "{hung}");
            hand.end(SCAN, listing(&[&old]));
            assert_eq!(hand.sync.notices(), std::slice::from_ref(&gone), "{hung}");
            let before = hand.started(SCAN);
            hand.clock += 5;
            hand.event(Event::Due);
            assert_eq!(hand.started(SCAN), before + 1, "{hung}\n{}", hand.table());
            hand.end(SCAN, listing(&[&old]));
            assert_eq!(hand.sync.notices(), [], "{hung}");
        }
    }

    // All cases, not drawn ones: what the job found at the path of the page.
    #[test]
    fn a_page_without_a_file_is_tried_once_after_each_good_listing() {
        for found in [
            DiskSeen::Text(shown("B", 2)),
            DiskSeen::CutInLetter(shown("B", 2)),
        ] {
            let mut hand = Hand::start(Loaded::default());
            hand.end(SCAN, listing(&[]));
            hand.event(page_changed(1));
            hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
            let waits = || {
                End::Job(Box::new(JobEnd {
                    seen: Some(found.clone()),
                    after: Some(After::default()),
                    ..JobEnd::default()
                }))
            };
            hand.end(WRITE_OUT, waits());
            let next_listing = |hand: &mut Hand, end: End| {
                let (scans, tries) = (hand.started(SCAN), hand.started(WRITE_OUT));
                while hand.started(SCAN) == scans {
                    hand.clock += 1;
                    assert!(hand.clock < 1_000, "{}", hand.table());
                    hand.event(Event::Due);
                }
                assert_eq!(hand.started(WRITE_OUT), tries, "{}", hand.table());
                hand.end(SCAN, end);
                hand.started(WRITE_OUT) - tries
            };
            let bad = End::Scan(Err(ListError::Unreadable(Reason("no".into()))));
            assert_eq!(next_listing(&mut hand, bad), 0, "{}", hand.table());
            for _ in 0..2 {
                assert_eq!(
                    next_listing(&mut hand, listing(&[])),
                    1,
                    "{found:?}\n{}",
                    hand.table()
                );
                hand.end(WRITE_OUT, waits());
            }
        }
    }

    /// No listing helps a page that the store does not have, and the core
    /// rests. The next change of the page starts its write.
    #[test]
    fn a_page_that_the_store_does_not_have_waits_for_its_next_change() {
        let mut hand = Hand::start(Loaded::default());
        hand.end(SCAN, listing(&[]));
        hand.event(page_changed(1));
        hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
        let absent = JobEnd {
            page_seen: Some(crate::job::PageSeen {
                page: page(),
                absent: true,
                damaged: None,
            }),
            seen: Some(DiskSeen::Gone(crate::file_port::GoneProof {
                folder: String::new(),
            })),
            after: Some(After::default()),
            ..JobEnd::default()
        };
        hand.end(WRITE_OUT, End::Job(Box::new(absent)));
        assert!(hand.sync.at_rest(), "{}", hand.table());
        let tries = hand.started(WRITE_OUT);
        for _ in 0..2 {
            let scans = hand.started(SCAN);
            while hand.started(SCAN) == scans {
                hand.clock += 1;
                assert!(hand.clock < 1_000, "{}", hand.table());
                hand.event(Event::Due);
            }
            hand.end(SCAN, listing(&[]));
            assert_eq!(hand.started(WRITE_OUT), tries, "{}", hand.table());
        }
        hand.event(page_changed(2));
        hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(2))));
        assert_eq!(hand.started(WRITE_OUT), tries + 1, "{}", hand.table());
    }

    /// Each job ends with a page that waits for its path.
    fn no_page_gets_a_file(hand: &mut Hand, tried_at: &mut Vec<u64>) {
        while hand.open.iter().any(|e| matches!(e.work, Work::Job(_))) {
            tried_at.push(hand.clock);
            let waits = JobEnd {
                seen: Some(DiskSeen::Text(shown("B", 2))),
                after: Some(After::default()),
                ..JobEnd::default()
            };
            hand.end(WRITE_OUT, End::Job(Box::new(waits)));
        }
    }

    /// After the first listing, the first write of each of these pages runs.
    fn pages_that_write(pages: usize) -> Hand {
        let mut hand = Hand::start(Loaded::default());
        hand.end(SCAN, listing(&[]));
        hand.event(Event::StoreChanged {
            doc: StoreDoc::Global,
            no: ChangeNo(1),
            pages: (0..pages)
                .map(|n| PageId::parse(&format!("block:p{n}")).expect("an id"))
                .collect(),
            from_device: false,
        });
        hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
        hand
    }

    fn pages_without_a_file(pages: usize) -> Hand {
        let mut hand = pages_that_write(pages);
        let mut tried_at = Vec::new();
        no_page_gets_a_file(&mut hand, &mut tried_at);
        assert_eq!(tried_at.len(), pages, "{}", hand.table());
        hand
    }

    /// A touch of a file that is not there brings a listing.
    fn disk_for_one_second(hand: &mut Hand, touch: bool) {
        if touch {
            hand.event(Event::FileTouched(
                FileKey::parse("new.org").expect("a path"),
            ));
        }
        hand.clock += 1;
        hand.event(Event::Due);
        for kind in [SCAN, PROVE_SCAN] {
            if runs(hand, kind) {
                hand.end(kind, listing(&[]));
            }
        }
        while hand.open.iter().any(|e| matches!(e.work, Work::Look(_))) {
            let gone = crate::file_port::GoneProof {
                folder: String::new(),
            };
            hand.end(LOOK, sees_page(DiskSeen::Gone(gone)));
        }
    }

    fn one_second(hand: &mut Hand, touch: bool, tried_at: &mut Vec<u64>) {
        disk_for_one_second(hand, touch);
        no_page_gets_a_file(hand, tried_at);
    }

    // Example, not a PBT: only the times of the listings count.
    #[test]
    fn listings_that_come_each_second_try_the_pages_without_a_file_once_a_minute() {
        const PAGES: usize = 50;
        let mut hand = pages_without_a_file(PAGES);
        let mut tried_at = Vec::new();
        let scans = hand.started(SCAN);
        for _ in 0..130 {
            one_second(&mut hand, true, &mut tried_at);
        }
        assert!(
            hand.started(SCAN) - scans > 30,
            "the listings do not come fast"
        );
        let tries: Vec<&[u64]> = tried_at.chunks(PAGES).collect();
        assert!(
            tries.len() >= 2
                && tries
                    .iter()
                    .all(|t| t.len() == PAGES && t.iter().all(|at| *at == t[0]))
                && tries.windows(2).all(|t| t[1][0] - t[0][0] >= 60),
            "{tried_at:?}"
        );
    }

    // Not a PBT: the only input is the second of the listing, and each one
    // runs.
    #[test]
    fn a_page_without_a_file_that_a_listing_skips_is_tried_at_the_end_of_its_wait() {
        for skipped_after in 1..=50 {
            let mut hand = pages_without_a_file(1);
            hand.event(Event::Watching(true));
            let mut tried_at = Vec::new();
            for second in 0..5 {
                one_second(&mut hand, second == 0, &mut tried_at);
            }
            let [first] = tried_at[..] else {
                panic!("the minute began before a page waited: {tried_at:?}");
            };
            let mut listed_at = Vec::new();
            while hand.clock < first + 1_030 {
                let scans = hand.started(SCAN);
                let touch = hand.clock == first + 4 + skipped_after;
                one_second(&mut hand, touch, &mut tried_at);
                if hand.started(SCAN) > scans {
                    listed_at.push(hand.clock);
                }
            }
            let waits_end = [60, 180, 420, 720, 1_020].map(|s| first + s);
            assert_eq!(
                tried_at[1..],
                waits_end,
                "skipped after {skipped_after} s, listings at {listed_at:?}"
            );
            assert_eq!(
                listed_at[1..],
                waits_end,
                "skipped after {skipped_after} s: {listed_at:?}"
            );
        }
    }

    // Not a PBT: how the first write misses its path is the whole input.
    #[test]
    fn a_page_without_a_file_is_tried_less_and_less_and_at_once_after_news() {
        let gone = DiskSeen::Gone(crate::file_port::GoneProof {
            folder: String::new(),
        });
        let unreadable = DiskSeen::Unreadable(crate::types::Reason("no".into()));
        for (first, listed_in_job) in [(unreadable, false), (gone.clone(), true), (gone, false)] {
            let case = format!("{first:?}, listed in the job: {listed_in_job}");
            let mut hand = pages_that_write(1);
            let miss = |seen: &DiskSeen| {
                End::Job(Box::new(JobEnd {
                    seen: Some(seen.clone()),
                    path: Some(file()),
                    after: Some(After::default()),
                    ..JobEnd::default()
                }))
            };
            if listed_in_job {
                let scans = hand.started(SCAN);
                for second in 0..5 {
                    disk_for_one_second(&mut hand, second == 0);
                }
                assert!(hand.started(SCAN) > scans, "{case}: no listing");
            }
            hand.end(WRITE_OUT, miss(&first));
            let mut last = hand.clock;
            let began = hand.clock;
            while hand.clock < began + 700 {
                assert!(!hand.sync.at_rest(), "{case}: rests at {}", hand.clock);
                disk_for_one_second(&mut hand, false);
                while hand.open.iter().any(|e| matches!(e.work, Work::Job(_))) {
                    last = hand.clock;
                    hand.end(WRITE_OUT, miss(&first));
                }
                assert!(
                    hand.clock - last <= 301,
                    "{case}: no try from {last} to {}\n{}",
                    hand.clock,
                    hand.table()
                );
            }
            hand.event(Event::StoreChanged {
                doc: StoreDoc::Global,
                no: ChangeNo(2),
                pages: vec![PageId::parse("block:p0").expect("an id")],
                from_device: false,
            });
            if runs(&hand, SAVE_STORE) {
                hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(2))));
            }
            assert!(
                runs(&hand, WRITE_OUT),
                "{case}: no try after news\n{}",
                hand.table()
            );
        }
    }

    // Example, not a PBT: whose page the only file shows is the whole input. No
    // feed names the page b, as for a page that is newer than the last start.
    #[test]
    fn a_page_without_a_file_that_is_back_proves_that_the_vault_is_not_emptied() {
        for shows in ["block:b", "block:new"] {
            let row = NoFile {
                page: PageId::parse("block:b").expect("an id"),
                why: WhyNoFile::GoneWithNews,
                base: Base::None,
                lines: Default::default(),
                base_file: file_key("b.org"),
                store: None,
                state: None,
            };
            let mut hand = Hand::start(Loaded {
                files: vec![record(&shown("A", 1))],
                no_file: vec![row],
                ..Loaded::default()
            });
            let (at, text) = (file_key("c.org"), shown("C", 2));
            for _ in 0..20 {
                for kind in [SCAN, PROVE_SCAN] {
                    if runs(&hand, kind) {
                        let files = vec![Listed {
                            file: at.clone(),
                            stamp: text.stamp,
                            kind: ListedKind::Page,
                        }];
                        let (still, unreadable) = (true, Vec::new());
                        hand.end(
                            kind,
                            End::Scan(Ok(Listing {
                                files,
                                still,
                                unreadable,
                                ..Listing::default()
                            })),
                        );
                    }
                }
                while runs(&hand, LOOK) {
                    let end = if hand.running(LOOK).key == at.as_str() {
                        End::Look {
                            disk: DiskSeen::Text(text.clone()),
                            names: Some(Names::Page(Some(PageId::parse(shows).expect("an id")))),
                        }
                    } else {
                        let folder = String::new();
                        sees_page(DiskSeen::Gone(crate::file_port::GoneProof { folder }))
                    };
                    hand.end(LOOK, end);
                }
                hand.clock += 1;
                hand.event(Event::Due);
            }
            let told = |n: &Notice| matches!(n.what, What::GoneTogether { .. });
            assert_eq!(
                hand.sync.notices().iter().any(told),
                shows == "block:new",
                "{shows}: {:?}\n{}",
                hand.sync.notices(),
                hand.table()
            );
        }
    }

    fn a_synced_file(owner: &Shown, no_file: Vec<NoFile>) -> Hand {
        let mut hand = Hand::start(beside_a_second(Loaded {
            files: vec![record(owner)],
            no_file,
            ..Loaded::default()
        }));
        hand.end(LOOK, sees_page(DiskSeen::Text(owner.clone())));
        hand.end(SCAN, listing(&[owner]));
        if runs(&hand, PAGE_LOST) {
            // The question about the page without a file stays.
            hand.end(
                PAGE_LOST,
                End::Job(Box::new(JobEnd {
                    after: Some(After::default()),
                    ..JobEnd::default()
                })),
            );
        }
        hand.end(WRITE_OUT, synced(owner));
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        hand
    }

    /// The user wants the file of the page b back, and its path is the file of
    /// the page a.
    fn an_answer_writes_at_the_path_of_another(owner: &Shown) -> Hand {
        let page = PageId::parse("block:b").expect("an id");
        let state = Some(TextHash::of("b"));
        let row = NoFile {
            page: page.clone(),
            why: WhyNoFile::GoneWithNews,
            base: Base::None,
            lines: Default::default(),
            base_file: FileKey::parse("b.md").expect("a path"),
            store: None,
            state,
        };
        let mut hand = a_synced_file(owner, vec![row]);
        hand.event(Event::Answer(
            Asked::Page(page),
            Answer {
                choice: crate::notice::Choice::RewriteFromStore,
                saw: crate::notice::Versions {
                    file: None,
                    page: state,
                },
                by: crate::notice::By::User,
            },
        ));
        hand
    }

    /// The first write of the page b runs, and its path is the file of the
    /// page a.
    fn a_page_writes_at_the_path_of_another(owner: &Shown) -> Hand {
        let mut hand = a_synced_file(owner, Vec::new());
        hand.event(Event::StoreChanged {
            doc: StoreDoc::Global,
            no: ChangeNo(1),
            pages: vec![PageId::parse("block:b").expect("an id")],
            from_device: false,
        });
        hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
        hand
    }

    /// The first write of the page b found the file of the page a at its path.
    fn a_page_waits_for_the_path_of_another(owner: &Shown) -> Hand {
        let mut hand = a_page_writes_at_the_path_of_another(owner);
        hand.end(WRITE_OUT, finds(owner));
        hand
    }

    /// A first write that finds this text at its path.
    fn finds(text: &Shown) -> End {
        End::Job(Box::new(JobEnd {
            seen: Some(DiskSeen::Text(text.clone())),
            path: Some(file()),
            after: Some(After::default()),
            ..JobEnd::default()
        }))
    }

    fn runs(hand: &Hand, kind: &str) -> bool {
        hand.open
            .iter()
            .any(|e| &*hand.sync.running[&e.id].transition == kind)
    }

    // Example, not a PBT: the page that owns the path is the whole input.
    #[test]
    fn a_page_whose_path_belongs_to_another_page_rests_without_more_listings() {
        let mut hand = a_page_waits_for_the_path_of_another(&shown("A", 1));
        assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());
        let told = Notice {
            about: crate::notice::About::Page(PageId::parse("block:b").expect("an id")),
            what: What::Refused(crate::record::Cause::PathTaken {
                by: hand.sync.records[&file()].page.clone(),
            }),
            question: None,
        };
        assert_eq!(hand.sync.notices(), [told]);
        let scans = hand.started(SCAN);
        for _ in 0..200 {
            disk_for_one_second(&mut hand, false);
        }
        assert_eq!(hand.started(SCAN), scans, "{}", hand.table());
    }

    // Example, not a PBT: the page that owns the path is the whole input. Its
    // file went to a name where nobody can read it, or only a
    // placeholder of it is here.
    #[test]
    fn a_page_behind_a_file_that_went_unread_is_told_which_page_has_its_path() {
        for (unread, placeholder) in [(true, false), (false, true), (false, false)] {
            let mut hand = a_page_writes_at_the_path_of_another(&shown("A", 1));
            let by = hand.sync.records[&file()].page.clone();
            if unread {
                let new = FileKey::parse("new.org").expect("a path");
                hand.sync.unread.insert(new);
            }
            if placeholder {
                hand.sync.placeholders.insert(file());
            }
            let gone = DiskSeen::Gone(crate::file_port::GoneProof {
                folder: String::new(),
            });
            let end = End::Job(Box::new(JobEnd {
                seen: Some(gone),
                path: Some(file()),
                after: Some(After::default()),
                ..JobEnd::default()
            }));
            hand.end(WRITE_OUT, end);
            let told = Notice {
                about: crate::notice::About::Page(PageId::parse("block:b").expect("an id")),
                what: What::Refused(crate::record::Cause::PathTaken { by }),
                question: None,
            };
            // Two facts with two remedies (TWOFACTSTWONOTICES1987).
            let not_here = Notice {
                about: crate::notice::About::File(file()),
                what: What::NotOnThisDisk,
                question: None,
            };
            let wanted: Vec<_> = (placeholder.then_some(not_here).into_iter())
                .chain((unread || placeholder).then_some(told))
                .collect();
            assert_eq!(
                hand.sync.notices(),
                wanted,
                "unread {unread}, placeholder {placeholder}"
            );
        }
    }

    // Example, not a PBT: the order is the whole input. The write ends before
    // the look finds that the file with the new name cannot be read.
    #[test]
    fn a_page_is_tried_again_when_the_file_that_left_its_path_goes_unread_later() {
        let mut hand = a_page_writes_at_the_path_of_another(&shown("A", 1));
        let gone = || {
            DiskSeen::Gone(crate::file_port::GoneProof {
                folder: String::new(),
            })
        };
        hand.event(Event::FileTouched(file()));
        hand.end(LOOK, sees_page(gone()));
        let end = JobEnd {
            seen: Some(gone()),
            path: Some(file()),
            asks_path: Some(file()),
            after: Some(After::default()),
            ..JobEnd::default()
        };
        hand.end(WRITE_OUT, End::Job(Box::new(end)));
        assert!(!runs(&hand, WRITE_OUT), "it waits\n{}", hand.table());
        let new = FileKey::parse("new.org").expect("a path");
        hand.event(Event::FileTouched(new));
        let no = || DiskSeen::Unreadable(crate::types::Reason("no".into()));
        hand.end(LOOK, sees_page(no()));
        // The next listing that can prove that a file went tells the page.
        goes_on(&mut hand, 10, |_, work, _| match work {
            Work::Look(key) if *key == file() => Some(sees_page(gone())),
            Work::Look(_) => Some(sees_page(no())),
            Work::Scan { .. } => Some(End::Scan(Ok(Listing {
                files: vec![Listed {
                    file: FileKey::parse("new.org").expect("a path"),
                    stamp: shown("A", 1).stamp,
                    kind: ListedKind::Page,
                }],
                still: true,
                ..Listing::default()
            }))),
            Work::Job(Job::TakeIn(_)) => Some(End::Job(Box::new(JobEnd {
                seen: Some(gone()),
                path: Some(file()),
                after: Some(After::default()),
                ..JobEnd::default()
            }))),
            _ => None,
        });
        assert!(runs(&hand, WRITE_OUT), "{}", hand.table());
    }

    // All cases, not drawn ones: what tells that the file at the path went.
    #[test]
    fn a_page_gets_its_path_within_a_minute_after_the_file_of_another_page_went() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Went {
            No,
            /// The look at the file does not end.
            OnlyInTheListing,
            OnlyInTheLook,
        }
        let owner = shown("A", 1);
        let new = || FileKey::parse("new.org").expect("a path");
        let gone = || {
            DiskSeen::Gone(crate::file_port::GoneProof {
                folder: String::new(),
            })
        };
        for went in [Went::No, Went::OnlyInTheListing, Went::OnlyInTheLook] {
            let mut hand = a_page_waits_for_the_path_of_another(&owner);
            hand.clock = 100;
            hand.event(Event::FileTouched(new()));
            let mut tried_at = Vec::new();
            let mut scans = 0;
            while hand.clock < 400 {
                hand.clock += 1;
                match (hand.clock, went) {
                    (130, Went::OnlyInTheLook) => hand.event(Event::FileTouched(file())),
                    (130, _) => hand.event(Event::FileTouched(new())),
                    _ => hand.event(Event::Due),
                }
                let there = hand.clock < 130 || went != Went::OnlyInTheListing;
                if runs(&hand, SCAN) {
                    scans += 1;
                    let files: &[&Shown] = if there { &[&owner] } else { &[] };
                    hand.end(SCAN, listing(files));
                }
                if runs(&hand, PROVE_SCAN) {
                    let files: &[&Shown] = if there { &[&owner] } else { &[] };
                    hand.end(PROVE_SCAN, listing(files));
                }
                while let Some(at) = hand
                    .open
                    .iter()
                    .position(|e| matches!(&e.work, Work::Look(key) if *key != file() || there))
                {
                    let id = hand.open.remove(at).id;
                    let of_owner = hand.sync.running[&id].key == file().as_str();
                    let seen = if of_owner && (hand.clock < 130 || went != Went::OnlyInTheLook) {
                        DiskSeen::Text(owner.clone())
                    } else {
                        gone()
                    };
                    hand.event(Event::Ended(id, Ended(sees_page(seen))));
                }
                while runs(&hand, WRITE_OUT) {
                    tried_at.push(hand.clock);
                    hand.end(WRITE_OUT, finds(&owner));
                }
                let waits = went == Went::No && tried_at.len() == 1 && hand.clock > 135;
                assert!(
                    !(waits && hand.sync.at_rest()),
                    "{went:?}: rests at {} before the next try",
                    hand.clock
                );
            }
            let [first, second, ..] = tried_at[..] else {
                panic!("{went:?}: tried at {tried_at:?}\n{}", hand.table());
            };
            assert_eq!(second, first + 60, "{went:?}: {tried_at:?}");
            assert!(scans <= 6, "{went:?}: {scans} listings");
            if went == Went::No {
                assert_eq!(tried_at.len(), 2, "{tried_at:?}");
                assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());
            }
        }
    }

    // All cases, not drawn ones: what the looks find at the path in the end.
    #[test]
    fn a_page_whose_path_nobody_can_read_is_tried_when_the_file_shows_something_else() {
        let owner = shown("A", 1);
        let unread = || DiskSeen::Unreadable(Reason("no right to read".into()));
        let gone = DiskSeen::Gone(crate::file_port::GoneProof {
            folder: String::new(),
        });
        for then in [DiskSeen::Text(owner.clone()), gone] {
            let mut hand = a_page_writes_at_the_path_of_another(&owner);
            hand.event(Event::FileTouched(file()));
            hand.end(LOOK, sees_page(unread()));
            let end = JobEnd {
                seen: Some(unread()),
                path: Some(file()),
                after: Some(After::default()),
                ..JobEnd::default()
            };
            hand.end(WRITE_OUT, End::Job(Box::new(end)));
            let told = |hand: &Hand| {
                let about = |n: &Notice| matches!(&n.about, crate::notice::About::Page(p) if p.as_str() == "block:b");
                hand.sync.notices().iter().filter(|n| about(n)).count()
            };
            let mut looks = 0;
            let second = |hand: &mut Hand, disk: &DiskSeen, looks: &mut usize| {
                hand.clock += 1;
                hand.event(Event::Due);
                for kind in [SCAN, PROVE_SCAN] {
                    if runs(hand, kind) {
                        hand.end(kind, listing(&[&owner]));
                    }
                }
                while runs(hand, LOOK) {
                    *looks += 1;
                    hand.end(LOOK, sees_page(disk.clone()));
                }
            };
            for _ in 0..200 {
                second(&mut hand, &unread(), &mut looks);
                assert!(
                    !runs(&hand, WRITE_OUT),
                    "a try beside {then:?}\n{}",
                    hand.table()
                );
                assert_eq!(told(&hand), 1, "{:?}", hand.sync.notices());
            }
            assert!((4..=6).contains(&looks), "{looks} looks");
            let before = looks;
            while looks == before {
                second(&mut hand, &then, &mut looks);
            }
            // One change at a time: the take-in of the file that went is first.
            if runs(&hand, TAKE_IN) {
                let nothing = JobEnd {
                    seen: Some(then.clone()),
                    after: Some(After::default()),
                    ..JobEnd::default()
                };
                hand.end(TAKE_IN, End::Job(Box::new(nothing)));
            }
            assert!(
                runs(&hand, WRITE_OUT),
                "no try after {then:?}\n{}",
                hand.table()
            );
        }
    }

    // All cases, not drawn ones: if a look found the file gone before the first
    // try of the new page, and if the new file is the answer of a person.
    #[test]
    fn a_new_page_gets_the_path_of_a_file_that_went_when_its_record_ended() {
        let owner = shown("A", 1);
        let gone = || {
            DiskSeen::Gone(crate::file_port::GoneProof {
                folder: String::new(),
            })
        };
        for (looked, answers) in [(true, false), (false, false), (true, true), (false, true)] {
            let case = format!("looked {looked}, answers {answers}");
            let mut hand = if answers {
                an_answer_writes_at_the_path_of_another(&owner)
            } else {
                a_page_writes_at_the_path_of_another(&owner)
            };
            let writes = if answers { GIVE_ANSWER } else { WRITE_OUT };
            if looked {
                hand.event(Event::FileTouched(file()));
                hand.end(LOOK, sees_page(gone()));
            }
            let tries = std::cell::Cell::new(0);
            let first_write = |hand: &Hand| {
                let given = hand.open.iter().find_map(|e| match &e.work {
                    Work::Job(Job::WriteOut(page) | Job::Answer(Asked::Page(page), _))
                        if page.as_str() == "block:b" =>
                    {
                        e.given.clone()
                    }
                    _ => None,
                })?;
                let asks = given.asked_path != Some(file());
                if !asks && given.path_owner.is_none() {
                    return None;
                }
                tries.set(tries.get() + 1);
                Some(End::Job(Box::new(JobEnd {
                    seen: Some(gone()),
                    path: Some(file()),
                    asks_path: Some(file()),
                    after: (!asks && !answers).then(After::default),
                    ..JobEnd::default()
                })))
            };
            let end = |hand: &Hand, work: &Work, _: u64| {
                Some(match work {
                    Work::Scan { .. } => listing(&[]),
                    Work::Look(_) => sees_page(gone()),
                    Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(2))),
                    Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                    Work::Job(Job::PageLost(page)) => loses(hand, page, 2),
                    Work::Job(Job::WriteOut(page) | Job::Answer(Asked::Page(page), _))
                        if page.as_str() == "block:b" =>
                    {
                        return first_write(hand);
                    }
                    // The store lost the page.
                    Work::Job(Job::WriteOut(page)) => End::Job(Box::new(JobEnd {
                        page_seen: Some(crate::job::PageSeen {
                            page: page.clone(),
                            absent: true,
                            damaged: None,
                        }),
                        after: Some(After::default()),
                        ..JobEnd::default()
                    })),
                    Work::Job(Job::TakeIn(_)) => End::Job(Box::new(JobEnd {
                        seen: Some(gone()),
                        after: Some(After::default()),
                        ..JobEnd::default()
                    })),
                    _ => panic!("{work:?} runs"),
                })
            };
            // Only a write whose path is free stays open. Without a look, the
            // next listing finds the file gone.
            let start = hand.clock;
            loop {
                let next = hand.clock + 1;
                goes_on(&mut hand, next, end);
                if runs(&hand, writes) {
                    break;
                }
                assert!(next < start + 400, "{case}: no write\n{}", hand.table());
            }
            assert!(!hand.sync.records.contains_key(&file()), "{case}");
            // It asks, and each change at the path brings one try. An answer
            // is tried each 5 s.
            let most = if answers {
                2 + (hand.clock - start) / 5
            } else {
                5
            };
            assert!(
                (2..=most).contains(&tries.get()),
                "{case}: {} tries",
                tries.get()
            );
            // The question of the person stands until its file is written.
            let told = hand.sync.notices();
            assert_eq!(told.len(), usize::from(answers), "{case}: {told:?}");
        }
    }

    // All cases, not drawn ones: if the write is the first one of the page.
    #[test]
    fn a_page_is_tried_again_when_its_path_gets_free_during_a_refused_write() {
        let owner = shown("A", 1);
        let gone = || {
            sees_page(DiskSeen::Gone(crate::file_port::GoneProof {
                folder: String::new(),
            }))
        };
        for first in [true, false] {
            let mut hand = a_page_writes_at_the_path_of_another(&owner);
            if !first {
                hand.end(WRITE_OUT, finds(&owner));
                hand.event(Event::FileTouched(
                    FileKey::parse("new.org").expect("a path"),
                ));
                hand.end(LOOK, gone());
                while !runs(&hand, SCAN) {
                    hand.clock += 1;
                    hand.event(Event::Due);
                }
                hand.end(SCAN, listing(&[&owner]));
            }
            assert!(runs(&hand, WRITE_OUT), "first {first}\n{}", hand.table());
            hand.event(Event::FileTouched(file()));
            hand.end(LOOK, gone());
            let refused = FileRecord {
                page: PageId::parse("block:b").expect("an id"),
                ..refused(&owner, Some("the second"))
            };
            hand.end(
                WRITE_OUT,
                End::Job(Box::new(JobEnd {
                    seen: Some(DiskSeen::Text(owner.clone())),
                    path: Some(file()),
                    after: Some(After {
                        changes: vec![RecordChange::Record(Arc::new(refused))],
                        ..After::default()
                    }),
                    ..JobEnd::default()
                })),
            );
            let ended = hand.clock;
            while !runs(&hand, WRITE_OUT) && hand.clock < ended + 100 {
                disk_for_one_second(&mut hand, false);
            }
            assert!(
                runs(&hand, WRITE_OUT) && hand.clock <= ended + 60,
                "first {first}: no try after {} s\n{}",
                hand.clock - ended,
                hand.table()
            );
            assert_eq!(hand.running(WRITE_OUT).subject, "block:b");
        }
    }

    // Example, not a PBT: the order of the calls is the whole input.
    #[test]
    fn a_page_that_lost_the_file_of_a_take_in_is_told_only_after_a_new_listing() {
        let named = FileKey::parse("z.org").expect("a path");
        let (text, foreign) = (shown("Z", 3), shown("B", 2));
        let gone = || {
            DiskSeen::Gone(crate::file_port::GoneProof {
                folder: String::new(),
            })
        };
        let lists = || {
            End::Scan(Ok(Listing {
                files: vec![Listed {
                    file: named.clone(),
                    stamp: text.stamp,
                    kind: ListedKind::Page,
                }],
                still: true,
                ..Listing::default()
            }))
        };
        let mut hand = Hand::start(Loaded::default());
        hand.end(SCAN, lists());
        hand.end(LOOK, sees_page(gone()));
        hand.event(Event::StoreChanged {
            doc: StoreDoc::Global,
            no: ChangeNo(1),
            pages: vec![page()],
            from_device: false,
        });
        hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
        hand.end(WRITE_OUT, finds(&foreign));
        assert!(!hand.sync.at_rest());

        hand.event(Event::FileTouched(named.clone()));
        hand.end(LOOK, sees_page(DiskSeen::Text(text.clone())));
        // The first one does not know yet which page it has to read.
        for _ in 0..2 {
            hand.end(
                TAKE_IN,
                End::Job(Box::new(JobEnd {
                    page_seen: Some(crate::job::PageSeen {
                        page: page(),
                        absent: false,
                        damaged: Some((
                            LineId::parse("block:l").expect("an id"),
                            Reason("bad".into()),
                        )),
                    }),
                    seen: Some(DiskSeen::Text(text.clone())),
                    after: Some(After::default()),
                    ..JobEnd::default()
                })),
            );
        }
        assert!(!runs(&hand, TAKE_IN), "{}", hand.table());
        let home = hand.sync.home_of(page().as_str());
        assert_eq!(home.as_deref(), Some("z.org"));
        while !runs(&hand, SCAN) {
            hand.clock += 1;
            hand.event(Event::Due);
        }
        hand.end(SCAN, lists());
        while runs(&hand, LOOK) {
            hand.end(LOOK, sees_page(DiskSeen::Text(text.clone())));
        }

        hand.event(Event::FileTouched(named.clone()));
        hand.end(LOOK, sees_page(gone()));
        assert!(!runs(&hand, WRITE_OUT), "{}", hand.table());
        hand.end(TAKE_IN, keeps_copy(&text));
        hand.end(WRITE_OUT, finds(&foreign));
        assert!(
            !hand
                .sync
                .notices()
                .iter()
                .any(|n| matches!(n.what, What::Refused(_))),
            "{:?}",
            hand.sync.notices()
        );
        assert!(!hand.sync.at_rest());
    }

    // All cases, not drawn ones: how the text at the path is seen, and if a
    // look saw it too.
    #[test]
    fn a_page_whose_path_holds_a_file_that_no_listing_shows_is_told_and_rests() {
        let foreign = shown("B", 2);
        for (cut, looked_at) in [(false, false), (true, false), (false, true)] {
            let disk = || match cut {
                false => DiskSeen::Text(foreign.clone()),
                true => DiskSeen::CutInLetter(foreign.clone()),
            };
            let finds = || {
                End::Job(Box::new(JobEnd {
                    seen: Some(disk()),
                    path: Some(file()),
                    after: Some(After::default()),
                    ..JobEnd::default()
                }))
            };
            let case = format!("cut {cut}, looked at {looked_at}");
            let mut hand = pages_that_write(1);
            if looked_at {
                hand.event(Event::FileTouched(file()));
                hand.end(LOOK, sees_page(disk()));
            }
            hand.end(WRITE_OUT, finds());
            assert_eq!(hand.sync.notices(), [], "{case}: no listing looked for it");
            assert!(!hand.sync.at_rest(), "{case}");
            let mut told_at = None;
            let mut scans = 0;
            while hand.clock < 1_000 {
                hand.clock += 1;
                hand.event(Event::Due);
                if runs(&hand, SCAN) {
                    scans += usize::from(told_at.is_some());
                    hand.end(SCAN, listing(&[]));
                }
                while runs(&hand, WRITE_OUT) {
                    hand.end(WRITE_OUT, finds());
                    told_at.get_or_insert(hand.clock);
                }
                if told_at.is_none() {
                    continue;
                }
                let told = hand.sync.notices();
                assert!(
                    matches!(
                        &told[..],
                        [Notice {
                            about: crate::notice::About::Page(page),
                            what: What::Refused(crate::record::Cause::NoPath(why)),
                            ..
                        }] if page.as_str() == "block:p0" && why.0.contains("a.org")
                    ),
                    "{case}, second {}: {told:?}",
                    hand.clock
                );
                assert!(hand.sync.at_rest(), "{case}: {:?}", hand.sync.not_at_rest());
            }
            assert!(told_at.is_some_and(|at| at <= 65), "{case}: {told_at:?}");
            assert!(scans <= 4, "{case}: {scans} listings after the notice");
        }
    }

    // Example, not a PBT: one file in the one folder that cannot be listed.
    #[test]
    fn a_file_that_went_with_the_vault_is_told_when_only_its_folder_stays_unreadable() {
        let in_folder = FileRecord {
            file: FileKey::parse("Sub/f.org").expect("a path"),
            ..record(&shown("A", 1))
        };
        let mut hand = Hand::start(Loaded {
            files: vec![in_folder.clone()],
            ..Loaded::default()
        });
        hand.end(LOOK, sees_page(DiskSeen::FolderNotPresent));
        let without_folder = || {
            End::Scan(Ok(Listing {
                files: Vec::new(),
                still: true,
                unreadable: vec![crate::file_port::UnreadableFolder {
                    folder: "Sub".into(),
                    reason: Reason("no right".into()),
                }],
                ..Listing::default()
            }))
        };
        hand.end(SCAN, without_folder());
        hand.clock += 5;
        hand.event(Event::Due);
        hand.end(SCAN, without_folder());
        hand.end(
            LOOK,
            sees_page(DiskSeen::Unreadable(Reason("no right".into()))),
        );
        let folder = FileKey::parse("Sub").expect("a path");
        let told = |file: FileKey| Notice {
            about: crate::notice::About::File(file),
            what: What::CannotRead(Reason("no right".into())),
            question: None,
        };
        let mut notices = hand.sync.notices();
        notices.sort_by_key(|n| format!("{:?}", n.about));
        assert_eq!(
            notices,
            [told(folder), told(in_folder.file)],
            "{}",
            hand.table()
        );
    }

    // All cases, not drawn ones: whether the note of the first job is saved
    // when the job of the other file starts.
    #[test]
    fn a_job_ends_a_note_whose_save_did_not_end() {
        let of_b = |on_disk: &Shown| FileRecord {
            file: FileKey::parse("b.org").expect("a path"),
            page: PageId::parse("block:b").expect("an id"),
            ..record(on_disk)
        };
        let (a_old, a_new) = (shown("A", 1), shown("A cut", 2));
        let (b_old, b_new) = (shown("B", 3), shown("B pasted", 4));
        let note = LineNote::PutBack {
            line: LineId::block("l"),
            seen: TextHash::of("x"),
        };
        for saved in [true, false] {
            let mut hand = Hand::start(Loaded {
                files: vec![record(&a_old), of_b(&b_old)],
                ..Loaded::default()
            });
            let lands = |record: FileRecord, seen: &Shown, notes: Vec<LineNote>| {
                End::Job(Box::new(JobEnd {
                    seen: Some(DiskSeen::Text(seen.clone())),
                    after: Some(After {
                        changes: vec![
                            RecordChange::Record(Arc::new(record)),
                            RecordChange::Notes(notes),
                        ],
                        ..After::default()
                    }),
                    ..JobEnd::default()
                }))
            };
            // A start compares each page with the store. This ends before the
            // note comes: a file with an unsaved record gets no job.
            let old = [record(&a_old), of_b(&b_old)];
            until_runs(&mut hand, WRITE_OUT, "b.org", &old, None);
            assert_eq!(hand.started(WRITE_OUT), 2, "the one of a.org ended");
            hand.end(WRITE_OUT, lands(of_b(&b_old), &b_old, Vec::new()));
            saves_end(&mut hand);
            hand.event(Event::FileTouched(file()));
            let a_cut = [record(&a_new), of_b(&b_old)];
            until_runs(&mut hand, TAKE_IN, "a.org", &a_cut, None);
            hand.end(TAKE_IN, lands(record(&a_new), &a_new, vec![note.clone()]));
            let save = (!saved).then(|| hand.open.remove(hand.position(SAVE_RECORDS)));
            hand.event(Event::FileTouched(of_b(&b_new).file));
            let b_pasted = [record(&a_new), of_b(&b_new)];
            until_runs(&mut hand, TAKE_IN, "b.org", &b_pasted, None);
            assert_eq!(hand.sync.notes.contains(&note), saved);
            let given = (hand.open[hand.position(TAKE_IN)].given.as_ref()).expect("a job");
            assert_eq!(*given.notes, *std::slice::from_ref(&note), "saved {saved}");
            hand.open.extend(save);
            hand.end(TAKE_IN, lands(of_b(&b_new), &b_new, Vec::new()));
            saves_end(&mut hand);
            assert_eq!(*hand.sync.notes, [], "saved {saved}");
            assert_eq!(hand.sync.notes_next, [], "saved {saved}");
        }
    }

    // Example, not a PBT: the job answers as the rules do, which add a note
    // only when the job did not get it.
    #[test]
    fn a_note_that_comes_again_beside_the_save_of_its_close_is_told_again() {
        let (old, new) = (shown("A", 1), shown("B", 2));
        let what = crate::record::Overruled::Place;
        let line = LineId::parse("block:l").expect("an id");
        let note = LineNote::Overruled {
            line: line.clone(),
            what,
        };
        let mut hand = Hand::start(Loaded {
            files: vec![record(&old)],
            notes: vec![note.clone()],
            ..Loaded::default()
        });
        let told = hand.sync.notices();
        assert_eq!(told.len(), 1, "{told:?}");
        hand.event(Event::Close(About::Line(line), What::Overruled(what)));
        assert_eq!(hand.sync.notices(), []);
        hand.end(LOOK, sees_page(DiskSeen::Text(new.clone())));
        hand.end(SCAN, listing(&[&new]));
        let given = hand.open[hand.position(TAKE_IN)]
            .given
            .clone()
            .expect("a job");
        let mut changes = vec![RecordChange::Record(Arc::new(record(&new)))];
        if !given.notes.contains(&note) {
            changes.push(RecordChange::Notes(vec![note.clone()]));
        }
        hand.end(
            TAKE_IN,
            End::Job(Box::new(JobEnd {
                seen: Some(DiskSeen::Text(new)),
                after: Some(After {
                    changes,
                    ..After::default()
                }),
                ..JobEnd::default()
            })),
        );
        assert_eq!(hand.sync.notices(), told, "{}", hand.table());
        while hand
            .open
            .iter()
            .any(|e| matches!(e.work, Work::SaveRecords(_)))
        {
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        }
        assert_eq!(&*hand.sync.notes, [note]);
        assert_eq!(hand.sync.notices(), told);
    }
}
