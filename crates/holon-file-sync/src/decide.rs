//! What one job does. Everything here is pure: the same facts give the same
//! decision, whatever the order of their lists.

pub(crate) mod folder;
mod hidden;
mod homes;
mod moved;
mod name;
pub(crate) use moved::other_pages;
mod second;
mod take;
mod words;
mod write;

use std::borrow::Cow;
use std::cell::Cell;
use std::cell::LazyCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use folder::FolderPage;
use folder::path_of_page;
pub use hidden::is_live;
pub use hidden::proofs_wanted;
use holon_api::BlockWriteField;
use holon_api::LossKind;
use holon_api::RenderLoss;
use homes::conclude_home;
pub(crate) use homes::gets_its_file_again;
pub(crate) use homes::holon_took_off;
use homes::home_plan;
pub(crate) use homes::record_of_going;
#[cfg(test)]
pub(crate) use moved::on_the_whole_page;
use name::NameCase;
use name::name_case;
pub(crate) use name::refused_name;
use second::Place;
use second::place;
pub(crate) use second::record_now;
pub(crate) use second::renamed;
use take::answer_case;
use take::conclude_take;
pub(crate) use take::cut_in;
pub(crate) use take::in_doubt;
pub(crate) use take::known_text;
use take::last_text;
pub(crate) use take::new_text;
use take::refused;
pub(crate) use take::refused_slot;
use take::shown_alone;
use take::shown_blocks;
pub(crate) use take::slot_lost_id;
pub(crate) use take::synced_text;
use take::take_plan;
use write::conclude_write;
use write::files_of_lines;
use write::homes_of_lines;
use write::made_again;
pub(crate) use write::not_opened;
pub(crate) use write::opened;
use write::owe_removal;
use write::rewrite_case;
pub(crate) use write::row_of_slot;
#[cfg(test)]
pub(crate) use write::slot_holds;
pub(crate) use write::slot_row;
pub(crate) use write::slot_was_read;
use write::unless_renamed;
use write::write_case;
use write::write_plan;

use crate::file_port::DiskSeen;
use crate::file_port::FileChange;
use crate::file_port::FileEnd;
use crate::file_port::KeptCopy;
use crate::file_port::SlotName;
use crate::format::Format;
use crate::format::Merge;
use crate::format::Parsed;
use crate::lines;
use crate::moves;
use crate::net::whereis::WhereIs;
use crate::notice::Answer;
use crate::notice::Choice;
use crate::record::Base;
use crate::record::Cause;
use crate::record::FileRecord;
use crate::record::Hidden;
use crate::record::LineMark;
use crate::record::LineNote;
use crate::record::NewId;
use crate::record::NoFile;
use crate::record::OtherMarks;
use crate::record::Owed;
use crate::record::RecordChange;
use crate::record::Refusal;
use crate::record::Row;
use crate::record::SlotRow;
use crate::record::Wait;
use crate::record::WhyNoFile;
use crate::store_port::Applied;
use crate::store_port::EndNotKnown;
use crate::store_port::LineNow;
use crate::store_port::PageBelow;
use crate::store_port::PageView;
use crate::store_port::StoreChange;
use crate::store_port::StoreDoc;
use crate::store_port::StoreVersion;
use crate::store_port::StoreView;
use crate::store_port::StoredBlock;
use crate::store_port::WantedLine;
use crate::store_port::Wants;
use crate::types::ChangeNo;
use crate::types::FileKey;
use crate::types::LineId;
use crate::types::PageId;
use crate::types::Phase;
use crate::types::Reason;
use crate::types::Shown;
use crate::types::Stamp;
use crate::types::TextHash;
use crate::types::UnreadPlace;
use crate::types::WallTime;

/// The net runs one job at a time, so a job sees no half of another one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    /// A file whose text is not the one of its record, or with an open write.
    TakeIn(FileKey),
    /// A text that came off a page and was not the expected one.
    TakeSlot(SlotName),
    /// The store moved on: write the page, or remove the file of a page that
    /// left the store.
    WriteOut(PageId),
    /// The file of the page is gone, with proof.
    PageLost(PageId),
    Answer(Asked, Answer),
}

/// What a question of the user is about.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Asked {
    File(FileKey),
    /// A page without a file.
    Page(PageId),
}

/// The file that the net knows as the one of a page.
#[derive(Debug, Clone, PartialEq)]
pub struct Home {
    pub file: FileKey,
    pub record: Option<Arc<FileRecord>>,
}

/// All that a decision can use. The store view is read after the disk.
#[derive(Clone, Copy)]
pub struct Facts<'a> {
    /// The page; for [`Job::TakeSlot`] the text in the slot.
    pub disk: &'a DiskSeen,
    /// Only for [`Job::TakeSlot`].
    pub slot: Option<&'a SlotRow>,
    /// The other slots of the page.
    pub slots: &'a [SlotRow],
    /// See [`crate::job::Given`].
    pub page_saved: Option<Stamp>,
    /// See [`crate::job::Given`].
    pub removed: &'a BTreeSet<PageId>,
    /// See [`crate::job::Given`].
    pub stood: &'a BTreeSet<PageId>,
    /// The record from before the job: without the mark "is being taken in"
    /// that the job saved for itself, which can name a text that never reached
    /// the store. For the [`conclude`] of a write: the record with the open
    /// write.
    pub record: Option<&'a FileRecord>,
    /// See [`crate::job::Given`], as for the next two.
    pub no_file: Option<&'a NoFile>,
    /// See [`crate::job::Given`].
    pub unread_pages: &'a BTreeSet<PageId>,
    /// See [`crate::job::Given`].
    pub silent: &'a BTreeSet<FileKey>,
    /// The page whose path the page of this job takes with this decision.
    pub replaces: Option<&'a NoFile>,
    /// See [`second::Place::older_than`].
    pub older_than: Option<&'a FileRecord>,
    /// See [`crate::job::Given`].
    pub unwanted: &'a BTreeMap<PageId, (Stamp, TextHash)>,
    pub without_file: &'a BTreeMap<PageId, NoFile>,
    pub home: Option<&'a Home>,
    /// The folder that the pages above the page of `view` give its file.
    pub folder: Option<&'a str>,
    /// See [`folder::is_only_a_folder`].
    pub only_a_folder: bool,
    /// The answer to [`Needs::folder`].
    pub folder_page: Option<&'a FolderPage>,
    pub alone: bool,
    /// See [`crate::job::Given`].
    pub(crate) where_is: Option<&'a WhereIs>,
    /// See [`crate::job::Given::look_named`].
    pub look_named: Option<&'a PageId>,
    /// See [`crate::job::Given`], as for the next six.
    pub holders: &'a BTreeMap<LineId, BTreeSet<Row>>,
    pub unsaved: &'a BTreeMap<FileKey, PageId>,
    pub records: &'a BTreeMap<FileKey, Arc<FileRecord>>,
    pub holder_slots: &'a [SlotRow],
    pub other_files: &'a [FileKey],
    pub in_unread_slot: bool,
    pub may_be_in: Option<&'a UnreadPlace>,
    pub path_owner: Option<&'a PageId>,
    pub waited: Duration,
    /// See [`crate::job::Given`].
    pub hidden: &'a BTreeMap<LineId, Hidden>,
    /// The answers to [`proofs_wanted`]: `true` for a line that Holon deleted.
    pub proven: &'a BTreeMap<LineId, bool>,
    /// The answers to [`Plan::asks`]: `true` when the store has that version.
    pub contained: &'a HashMap<StoreVersion, bool>,
    /// See [`crate::job::Unsure::written`].
    pub written: &'a [StoredBlock],
    /// See [`crate::job::Unsure::brought`].
    pub brought: &'a [StoredBlock],
    /// See [`crate::job::Given`].
    pub gone_together: Option<&'a PageId>,
    /// When the job began. A decision reads no clock.
    pub now: WallTime,
    /// For the [`conclude`] of a take-in that changed the store: a view read
    /// after [`Applied::Done`]; only its version is used there.
    pub view: &'a StoreView,
    /// The page of the job is a line of this page now, and `view` is the one of
    /// [`line_as_page`].
    pub line_of: Option<&'a PageId>,
    pub others: &'a BTreeMap<FileKey, Other>,
    /// `disk` is a text that was read before. The path does not show it now:
    /// the file is gone, or it has another text.
    pub text_went: bool,
    /// `text_went`, and no file is at the path.
    pub file_went: bool,
    pub notes: &'a [LineNote],
    pub phase: Phase,
    /// With the page that this job itself saw.
    pub begun: &'a Begun,
    /// See [`crate::job::Given`].
    pub cut_before: Option<(Stamp, TextHash)>,
    /// See [`crate::job::Given`].
    pub tail_before: Option<crate::job::TailBefore>,
    pub took_off: TookOff,
    /// See [`crate::job::Given`].
    pub first_look: bool,
    /// See [`crate::job::Given`].
    pub came_back: bool,
    /// See [`crate::job::Given`].
    pub came_after_it: bool,
    /// See [`crate::job::Given::stood_beside`].
    pub stood_beside: bool,
    /// See [`crate::job::Given`].
    pub joined: bool,
    pub format: &'a dyn Format,
    pub merge: &'a dyn Merge,
    /// Why the file cannot get the name of its page in this job.
    /// With the path that it waits for.
    pub name_refused: Option<&'a (Cause, Option<FileKey>)>,
}

/// What the take-ins of a file did whose end no record tells. Only the memory
/// has it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Begun {
    /// The store took the text that the mark "is being taken in" names.
    pub landed: bool,
    /// The last store change makes a deleted page again.
    pub brings_back: bool,
    /// The lines that the store changes made.
    pub made: BTreeSet<LineId>,
    /// The lines that the store changes delete.
    pub deleted: BTreeSet<LineId>,
    /// [`Marks::written`] of the store changes.
    pub written: Vec<StoredBlock>,
    /// The same of a take-in of a file, with the time of the last text that it
    /// took in (ns since 1970). `None` for the text of a slot.
    pub brought: Option<(i128, Vec<StoredBlock>)>,
    /// The rows that the job saved with its marks and that no save ended. Only
    /// the copy in [`crate::job::Given`] has them.
    pub hidden: Vec<Hidden>,
    /// [`Marks::old_title`] of the last store change.
    pub old_title: Option<String>,
    /// The store had this page while the file showed this text.
    pub beside: Option<(PageId, TextHash)>,
    /// The file whose record the last store change goes by, when the page gets
    /// this file in its place.
    pub home: Option<FileKey>,
    /// The copies that the running job kept. Its end tells them.
    pub kept: Vec<FileKey>,
}

/// The exchange of the open write took the text from before it off the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TookOff {
    /// An old text in the page is then the save of an old buffer.
    Yes,
    /// Also when the page is still the file from before the write, or shows
    /// the whole new text: nobody asks then.
    No,
    NotKnown,
}

/// Another file that names a page or a line of this job. The job read it
/// before its last look at its own file, so both held their text at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct Other {
    pub record: Option<Arc<FileRecord>>,
    pub now: DiskSeen,
}

/// What must be read before the job can be decided.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Needs {
    pub store: Wants,
    pub files: BTreeSet<FileKey>,
    /// The page of the folder of the file.
    pub folder: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// The facts name a page, a line or a file that is not in them yet.
    More(Needs),
    Plan(Box<Plan>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// Saved before the act. If one cannot be saved, the act does not run.
    pub copies: Vec<KeptCopy>,
    pub act: Act,
    /// The new record, if the act ends as planned.
    pub marks: Marks,
    /// All notes, over all files, after the job.
    pub notes: Vec<LineNote>,
    /// The lines that the file and the page changed alike since the last sync;
    /// the page itself for its whole text, or as it is a page again. The file
    /// is read before the store, so it can have lost them since.
    pub met: BTreeSet<LineId>,
    /// The store must say first if it has these versions, then the plan is made
    /// again.
    pub asks: Vec<StoreVersion>,
}

/// Never the store and a file in one plan.
#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    Nothing,
    Store(StoreChange),
    File(FileChange),
    /// The record gets an open removal, and no step on the disk is done.
    OweRemoval,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Marks {
    /// See [`crate::job::TailBefore`].
    pub tail_waits: Option<(Stamp, TextHash)>,
    /// See [`TakeCase::WaitBeside`].
    pub waits_beside: Option<FileKey>,
    pub lines: BTreeMap<LineId, LineMark>,
    pub new_ids: Vec<NewId>,
    /// [`SlotRow::back`] of each slot of the page for which it changes.
    pub back: BTreeMap<SlotName, BTreeSet<LineId>>,
    /// [`SlotRow::pasted`] of the slot of the job.
    pub pasted: BTreeSet<LineId>,
    /// [`After::over`].
    pub over: BTreeMap<LineId, i128>,
    pub refusal: Option<Refusal>,
    pub waits: Vec<Wait>,
    pub owes: BTreeSet<Owed>,
    /// The base of the new record (for [`Job::TakeSlot`] the new old text of
    /// the slot). `None`: the job keeps the base and the row of the slot.
    pub base: Option<Base>,
    /// See [`FileRecord::base_file`].
    pub base_file: Option<FileKey>,
    /// See [`FileRecord::folder`].
    pub folder: Option<String>,
    /// See [`FileRecord::old_title`].
    pub old_title: Option<String>,
    /// The record of this file ends with the job: the new record takes its
    /// place.
    pub takes_over: Option<FileKey>,
    /// Saved before the store changes: other files that name a line which goes.
    pub forget: Vec<OtherMarks>,
    /// The same for the pages without a file.
    pub forget_rows: Vec<NoFile>,
    /// Saved with the new record of this file.
    pub others: Vec<OtherMarks>,
    /// [`After::rows_learn`].
    pub rows_learn: BTreeMap<PageId, BTreeMap<LineId, LineMark>>,
    pub no_file: Option<NoFile>,
    /// The page has a file again, or left the store.
    pub end_no_file: bool,
    /// The record of the file ends.
    pub ends: bool,
    /// The page of the record that ends gets its next file at this path.
    pub next_file: Option<FileKey>,
    /// See [`After::name_goes`].
    pub name_goes: Option<LineNote>,
    /// Saved before the act. One without values replaces an older row.
    pub hidden: Vec<Hidden>,
    /// The rows of the lines that live again.
    pub lives_again: Vec<Hidden>,
    /// Each gets a row without values in the save of the record.
    pub gone_in_holon: Vec<LineId>,
    /// The lines that the store change deletes.
    pub deleted: BTreeSet<LineId>,
    /// The lines that the store change makes or edits, as the file shows them.
    pub written: Vec<StoredBlock>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ActEnd {
    Nothing,
    Store(Result<Applied, EndNotKnown>),
    File(FileEnd),
    /// For [`Act::OweRemoval`].
    Slot(SlotName),
}

/// What a job leaves for the net.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct After {
    pub changes: Vec<RecordChange>,
    /// The note about the name of a new record in `changes`, for when another
    /// page has its path by then.
    pub name_goes: Option<LineNote>,
    /// Per document, the last store change that `changes` tell about. They are
    /// saved after each of them.
    pub store: Vec<(StoreDoc, ChangeNo)>,
    /// New marks in the rows of pages without a file, saved with `changes`.
    pub rows_learn: BTreeMap<PageId, BTreeMap<LineId, LineMark>>,
    /// The texts that the job read itself.
    pub seen: Vec<(FileKey, DiskSeen)>,
    /// What the take-in of a slot adds to [`FileRecord::over`]. A stop before
    /// that save leaves the mark `being_taken_in`, which keeps the word too.
    pub over: BTreeMap<LineId, i128>,
    /// The page of the record was deleted in Holon: the last sync of its file.
    pub unwanted: Option<(PageId, (Stamp, TextHash))>,
    /// The file holds the text of the page now, without these values: only the
    /// losses that a write tells. `None`: it does not hold that text.
    pub not_held: Option<Vec<RenderLoss>>,
    /// The page stays without its file: it is shared, and the share begins with
    /// this page.
    pub stays_shared: Option<PageId>,
}

/// What the job must see before the first [`decide`].
pub fn wants(
    job: &Job,
    disk: &DiskSeen,
    slot: Option<&SlotRow>,
    record: Option<&FileRecord>,
    format: &dyn Format,
) -> Needs {
    let (file, page) = match job {
        Job::TakeIn(file) | Job::Answer(Asked::File(file), _) => (file.clone(), None),
        Job::TakeSlot(_) => (slot.expect("a slot job has its slot").file.clone(), None),
        Job::WriteOut(page) | Job::PageLost(page) | Job::Answer(Asked::Page(page), _) => {
            match record {
                Some(r) => (r.file.clone(), Some(page.clone())),
                None => {
                    return Needs {
                        store: Wants {
                            pages: vec![page.clone()],
                            lines: Vec::new(),
                            known: None,
                        },
                        files: BTreeSet::new(),
                        folder: false,
                    };
                }
            }
        }
    };
    let parsed = page
        .is_none()
        // ALLOW(ok): a text that does not parse names no line; the job refuses it
        .then(|| shown(disk).and_then(|s| parse_shown(&file, &s.text, record, format).ok()))
        .flatten();
    let page = page.unwrap_or_else(|| page_for(&file, slot, record, parsed.as_ref()));
    let base = base_ids(&file, &page, record, Vec::new, None, format)
        .unwrap_or_default()
        .blocks;
    let mut lines: BTreeMap<LineId, bool> = base
        .iter()
        .skip(1)
        .map(|b| (b.block.id.clone(), true))
        .collect();
    // The text of an open write was made from the version of the record, the
    // one of a slot was not.
    let written = record
        .and_then(|r| r.open_write.as_ref())
        .filter(|_| !matches!(job, Job::TakeSlot(_)))
        // ALLOW(ok): a text of Holon that does not parse names no line
        .and_then(|write| format.parse(&file, last_text(write)).ok());
    let written = planted_faults::fault!(
        "holon-file-sync::a-line-that-only-an-open-write-has-is-not-known-to-the-record",
        written,
        None
    );
    if let Some(written) = written {
        let lines_of_holon = written.blocks.iter().skip(1).map(|b| &b.block.id);
        let with_id = lines_of_holon.filter(|id| !written.without_id.contains(*id));
        lines.extend(with_id.map(|id| (id.clone(), true)));
    }
    if let Some(parsed) = &parsed {
        let known = lines::Known {
            text: &base,
            text_without_id: record.map_or(&[], |r| &r.new_ids),
            ..Default::default()
        };
        for b in lines::with_ids(&file, &page, parsed, &known, true, None)
            .blocks
            .into_iter()
            .skip(1)
        {
            lines.entry(b.block.id).or_insert(false);
        }
    }
    // Only the proof of a line tells a deleted page from one that is absent.
    if slot.is_some() || record.is_some_and(|r| r.page == page && !r.only_refused()) {
        lines.insert(page.clone(), true);
    }
    Needs {
        store: Wants {
            pages: vec![page],
            lines: lines
                .into_iter()
                .map(|(line, in_base)| WantedLine { line, in_base })
                .collect(),
            known: planted_faults::fault!(
                "holon-file-sync::the-text-of-a-slot-is-asked-for-with-the-version-of-the-page",
                slot.and_then(|s| s.store.clone()),
                None
            )
            .or_else(|| record.and_then(|r| r.store.clone())),
        },
        files: BTreeSet::new(),
        folder: false,
    }
}

pub fn decide(job: &Job, facts: &Facts<'_>) -> Decision {
    if names_another_page(job, facts) {
        return Decision::Plan(Box::new(nothing(facts)));
    }
    let held = facts.view;
    let place = match place(job, facts) {
        Ok(place) => place,
        Err(file) => {
            return Decision::More(Needs {
                files: BTreeSet::from([file]),
                ..Needs::default()
            });
        }
    };
    let before = facts.record;
    let without_file = with_replaced(facts, place.as_ref());
    let facts = &Facts {
        without_file: &without_file,
        ..placed(facts, place.as_ref())
    };
    let ended = planted_faults::fault!(
        "holon-file-sync::a-line-that-holon-deleted-after-its-file-went-comes-back-without-a-note",
        homes::ended_record(job, facts),
        None
    );
    let record = facts.record.or(ended.as_ref());
    let mut needs = wants(job, facts.disk, facts.slot, record, facts.format);
    let files = moved::files_to_read(job, &needs.store, facts);
    if !files.is_empty() {
        return Decision::More(Needs {
            files,
            ..Needs::default()
        });
    }
    if facts.view.pages.is_empty() {
        // With the first look: a second one gives the file time to change.
        let copies = planted_faults::fault!(
            "holon-file-sync::the-id-of-a-copy-costs-one-more-look-at-the-store",
            copy_asks(job, facts),
            Vec::new()
        );
        (needs.store.lines).extend(copies.into_iter().map(|line| WantedLine {
            line,
            in_base: false,
        }));
        return Decision::More(needs);
    }
    let is_take = takes_in(job);
    let view = planted_faults::fault!(
        "holon-file-sync::a-take-in-and-a-write-say-another-page-of-the-same-line",
        true,
        !is_take
    )
    .then(|| moved::with_unmarked_pages(facts.view, facts.records));
    let facts = &Facts {
        view: view.as_deref().unwrap_or(facts.view),
        ..*facts
    };
    let mut where_only = asked_where(job, facts);
    for line in needs.store.lines.iter().map(|l| &l.line) {
        where_only.remove(line);
    }
    if !where_only.is_empty() {
        for line in new_line_asks(job, facts) {
            where_only.remove(&line);
        }
    }
    let mut other_pages = moved::other_pages(facts.view, &where_only);
    other_pages.extend(planted_faults::fault!(
        "holon-file-sync::a-cut-does-not-ask-for-the-document-of-its-paste",
        moved::pages_with_pastes(&needs.store.lines, facts),
        BTreeSet::new()
    ));
    if is_take {
        (needs.store.pages).extend(other_pages.iter().cloned());
    }
    let under = matches!(job, Job::WriteOut(_))
        .then(|| {
            let view = &moved::seen_from_own_page(facts.view);
            write::page_under_its_line(&Facts { view, ..*facts })
        })
        .flatten();
    let lacks_under = under.is_some() && facts.view.pages.len() == 1;
    needs.store.pages.extend(under);
    // With a synced record or a slot `wants` asks for it.
    let is_asked = planted_faults::fault!(
        "holon-file-sync::a-refused-copy-does-not-ask-whether-its-page-is-a-line",
        facts.record.is_some_and(|r| !r.only_refused()),
        facts.record.is_some()
    );
    if facts.slot.is_none()
        && !is_asked
        && let Some(line) = absent_page_of(job, facts)
    {
        needs.store.lines.push(WantedLine {
            line,
            in_base: false,
        });
    }
    // First the page of an old file is taken out of the page that has it as a
    // line; what is left there is another page.
    let as_page = line_as_page(job, facts);
    let facts = &with_line(facts, as_page.as_ref());
    let asked: BTreeSet<LineId> = needs.store.lines.iter().map(|l| l.line.clone()).collect();
    for line in new_line_asks(job, facts)
        .into_iter()
        .chain(where_only.clone())
    {
        if !asked.contains(&line) {
            needs.store.lines.push(WantedLine {
                line,
                in_base: false,
            });
        }
    }
    if needs
        .store
        .lines
        .iter()
        .any(|l| !facts.view.lines.contains_key(&l.line))
        || is_take && moved::lacks_a_page(facts.view, &other_pages)
        || lacks_under
    {
        return Decision::More(needs);
    }
    let view = counted(facts.view, &needs.store.lines);
    let facts = &Facts {
        view: &view,
        ..*facts
    };
    if let (Job::WriteOut(_), NameCase::Read(file)) = (job, name_case(facts)) {
        return Decision::More(Needs {
            files: BTreeSet::from([file]),
            ..Needs::default()
        });
    }
    if let (Job::PageLost(_), Some(file)) = (job, homes::path_to_read(facts)) {
        return Decision::More(Needs {
            files: BTreeSet::from([file]),
            ..Needs::default()
        });
    }
    if let Some(file) = take::other_file_to_read(job, facts) {
        return Decision::More(Needs {
            files: BTreeSet::from([file]),
            ..Needs::default()
        });
    }
    let view = moved::seen_from_own_page(facts.view);
    let facts = &Facts {
        view: &view,
        ..*facts
    };
    let writes = match job {
        Job::WriteOut(_) => true,
        Job::Answer(Asked::File(_), answer) => rewrites(answer),
        _ => false,
    };
    let files = if writes {
        files_of_lines(facts)
    } else if matches!(job, Job::Answer(Asked::Page(_), a) if a.choice == Choice::RewriteFromStore)
    {
        planted_faults::fault!(
            "holon-file-sync::a-new-file-of-a-page-does-not-look-at-the-pastes-of-its-lines",
            moved::files_with_pastes(facts),
            BTreeSet::new()
        )
        .into_iter()
        .filter(|file| !facts.others.contains_key(file))
        .collect()
    } else {
        let file = (facts.line_of).and_then(|page| Some(&file_of_page(page, facts)?.file));
        let homes = planted_faults::fault!(
            "holon-file-sync::a-take-in-does-not-read-the-file-of-the-page-that-has-its-line",
            homes_of_lines(facts),
            BTreeSet::new()
        );
        (homes.into_iter())
            .filter(|_| {
                is_take
                    && planted_faults::fault!(
                        "holon-file-sync::a-take-in-of-a-slot-does-not-read-the-file-of-the-page-that-has-its-line",
                        true,
                        facts.slot.is_none()
                    )
            })
            .chain(file.cloned())
            .filter(|file| !facts.others.contains_key(file))
            .collect()
    };
    if !files.is_empty() {
        return Decision::More(Needs { files, ..needs });
    }
    let second = place.as_ref().and_then(|p| p.refused.clone());
    let gets_page = second.is_none();
    let mut plan = if let Some((cause, waits)) = second {
        let mut plan = refused(cause, job, facts);
        plan.marks.waits = waits;
        plan
    } else {
        match job {
            Job::PageLost(_) | Job::Answer(Asked::Page(_), _) => home_plan(job, facts),
            Job::Answer(Asked::File(file), answer) if answer_is_late(answer, facts) => {
                asked_again(file, facts)
            }
            Job::WriteOut(_) => write_plan(&unless_renamed(write_case(facts), facts), facts),
            Job::Answer(Asked::File(_), answer) if rewrites(answer) => {
                write_plan(&rewrite_case(answer, facts), facts)
            }
            _ => planted_faults::fault!(
                "holon-file-sync::a-text-that-was-decided-before-gives-an-empty-plan",
                take_plan(job, facts),
                take_plan_once(job, facts)
            ),
        }
    };
    if let Job::TakeIn(_) | Job::Answer(Asked::File(_), _) = job {
        let page = &needs.store.pages[0];
        plan.marks.end_no_file = gets_page && facts.no_file.is_some_and(|row| row.page == *page);
    }
    if gets_page && matches!(job, Job::WriteOut(_) | Job::TakeIn(_)) {
        plan.notes.extend(made_again(&plan, facts));
    }
    hidden::add(&mut plan, job, facts);
    if let Some(place) = &place {
        // The record that this one takes over ends.
        let stays = |r: &OtherMarks| {
            planted_faults::fault!(
                "holon-file-sync::a-record-that-ends-is-saved-with-the-marks-of-another-file",
                place.takes_over.as_ref() != Some(&r.file),
                true
            )
        };
        plan.marks.forget.retain(stays);
        plan.marks.others.retain(stays);
        plan.marks.takes_over = place.takes_over.clone();
        plan.marks.no_file = place.replaced.clone().map(|row| {
            planted_faults::fault!(
                "holon-file-sync::a-page-stays-for-a-file-that-shows-another-page-after-its-load",
                goes_from_its_old_path(row),
                row
            )
        });
        if let Some(row) = &mut plan.marks.no_file {
            let rows = &mut plan.marks.forget_rows;
            if let Some(at) = rows.iter().position(|r| r.page == row.page) {
                row.lines = rows.remove(at).lines;
                // Until this job ends, the page still has its record.
                let before = before.expect("a file with a page has a record");
                plan.marks.forget.push(OtherMarks {
                    file: before.file.clone(),
                    page: before.page.clone(),
                    marks: row.lines.clone(),
                    first_at: None,
                });
            }
        }
    }
    if let (Act::Store(change), Some(_)) = (&mut plan.act, &as_page) {
        planted_faults::fault!(
            "holon-file-sync::a-line-behind-a-page-that-is-a-line-is-expected-at-no-place-of-the-store",
            moves::expect_places_of(held, change),
            ()
        );
    }
    let page = &needs.store.pages[0];
    let has_folder = match job {
        Job::TakeIn(file) | Job::Answer(Asked::File(file), _) if is_take && gets_page => {
            folder::follow(file, page, &mut plan, facts)
        }
        Job::PageLost(_) | Job::Answer(Asked::Page(_), _) => folder::leave(page, &mut plan, facts),
        _ => true,
    };
    if !has_folder {
        return Decision::More(Needs {
            folder: true,
            ..needs
        });
    }
    Decision::Plan(Box::new(plan))
}

/// SAMESTAMP1987: "when the file is read and shows another page, the normal
/// rule goes on from there." Nobody saw the page at this path, so its file went
/// from the old one.
fn goes_from_its_old_path(row: NoFile) -> NoFile {
    match row.why {
        WhyNoFile::Replaced { at, .. } if at != row.base_file => NoFile {
            why: WhyNoFile::Going {
                at: row.base_file.clone(),
            },
            ..row
        },
        _ => row,
    }
}

/// The pages without a file as this take-in leaves them: also the page that the
/// file had before.
fn with_replaced<'a>(
    facts: &Facts<'a>,
    place: Option<&Place>,
) -> Cow<'a, BTreeMap<PageId, NoFile>> {
    let mut rows = Cow::Borrowed(facts.without_file);
    let replaced = planted_faults::fault!(
        "holon-file-sync::a-replaced-page-does-not-hear-of-the-take-in-that-replaced-it",
        place.and_then(|place| place.replaced.as_ref()),
        None
    );
    if let Some(row) = replaced {
        rows.to_mut().insert(row.page.clone(), row.clone());
    }
    rows
}

/// The store was asked with the base of a row that [`place`] then takes away:
/// a line of it alone is no deleted one.
fn counted<'a>(view: &'a StoreView, wanted: &[WantedLine]) -> Cow<'a, StoreView> {
    let mut view = Cow::Borrowed(view);
    for l in wanted {
        if planted_faults::fault!(
            "holon-file-sync::a-line-of-a-base-that-does-not-count-comes-back-with-a-note",
            !l.in_base && view.lines[&l.line] == LineNow::Deleted,
            false
        ) {
            (view.to_mut().lines).insert(l.line.clone(), LineNow::NotHeld);
        }
    }
    view
}

/// The mutant of two planted faults: the first id goes to the first place.
fn in_their_order(new_ids: &[NewId]) -> Vec<NewId> {
    let mut places = new_ids.to_vec();
    places.sort_by(|a, b| a.place.cmp(&b.place));
    let ids = new_ids.iter().map(|n| n.id.clone());
    (places.into_iter().zip(ids))
        .map(|(n, id)| NewId { id, ..n })
        .collect()
}

/// The mutant of a planted fault: the line behind each new line goes.
fn drop_behind_new(now: &mut lines::WithIds) {
    let is_new = |b: &StoredBlock| now.new_ids.iter().any(|n| n.id == b.block.id);
    let gone: Vec<_> = (now.blocks.windows(2))
        .filter(|pair| is_new(&pair[0]) && !is_new(&pair[1]))
        .map(|pair| pair[1].block.id.clone())
        .collect();
    now.blocks.retain(|b| !gone.contains(&b.block.id));
}

/// The mutant of a planted fault: a line without an id has its old text.
fn with_old_texts(now: &mut lines::WithIds, old: &lines::WithIds) {
    let new_ids = &now.new_ids;
    let no_id = |b: &&mut StoredBlock| new_ids.iter().any(|n| n.id == b.block.id);
    for line in now.blocks.iter_mut().filter(no_id) {
        if let Some(old) = old.blocks.iter().find(|b| b.block.id == line.block.id) {
            line.block.content = old.block.content.clone();
        }
    }
}

/// The mutant of a planted fault: it keeps the text of the last call.
fn take_plan_once(job: &Job, facts: &Facts<'_>) -> Plan {
    thread_local! {
        static LAST: Cell<Option<TextHash>> = const { Cell::new(None) };
    }
    let text = shown(facts.disk).map(|s| TextHash::of(&s.text));
    if text.is_some() && LAST.replace(text) == text {
        return nothing(facts);
    }
    take_plan(job, facts)
}

/// The store has each line of the record, and each value of it in some form.
/// The reader before this sync took some names in the file for its own, so the
/// store can lack what a person typed.
fn store_has_all(facts: &Facts<'_>, record: &FileRecord) -> bool {
    let store = shown_page(facts, &record.file, &record.page);
    let lines = Some(&facts.view.lines);
    let (file, page) = (&record.file, &record.page);
    let base = base_ids(
        file,
        page,
        Some(record),
        || store.clone(),
        lines,
        facts.format,
    );
    let held: BTreeMap<_, _> = (store.iter())
        .map(|line| (&line.block.id, lines::fields(&line.block)))
        .collect();
    base.is_ok_and(|base| {
        base.blocks.iter().all(|line| {
            let values = lines::fields(&line.block);
            (held.get(&line.block.id))
                .is_some_and(|held| values.keys().all(|name| held.contains_key(name)))
        })
    })
}

/// The file shows the text of a record from before this sync. Such a record
/// knows no stamp and not how its last take-in ended, so only another text, or
/// one that the store can lack, is a sign of a later save. The reader before
/// this sync dropped empty braces.
fn shows_old_record(facts: &Facts<'_>, record: &FileRecord, shown: &Shown) -> bool {
    let same = planted_faults::fault!(
        "holon-file-sync::no-file-was-saved-after-its-record",
        !record.paired
            && matches!(&record.base, Base::Known { text, stamp: None } if *text == shown.text)
            && planted_faults::fault!(
                "holon-file-sync::a-value-that-the-old-reader-dropped-goes-without-a-copy",
                !["_{}", "^{}"]
                    .iter()
                    .any(|braces| shown.text.contains(braces))
                    && store_has_all(facts, record),
                true
            ),
        true
    );
    planted_faults::fault!(
        "holon-file-sync::a-file-with-the-text-of-its-old-record-counts-as-saved-later",
        same,
        false
    )
}

/// The first look after a start, and somebody saved the file after its last
/// sync: the record can be older than what Holon knew.
fn saved_after_the_record(facts: &Facts<'_>, shown: &Shown) -> bool {
    // A file with a new name was synced under its old one.
    let of_home = facts.home.and_then(|home| home.record.as_deref());
    let synced = |r: &FileRecord| {
        matches!(&r.base, Base::Known { stamp, .. } if *stamp == Some(shown.stamp))
            || shows_old_record(facts, r, shown)
    };
    // The write landed, and a stop came before its record.
    let is_own_write = planted_faults::fault!(
        "holon-file-sync::the-text-of-an-open-write-counts-as-a-save-of-a-person",
        (facts.record.and_then(|r| r.open_write.as_ref()))
            .and_then(take::new_text)
            .is_some_and(|text| *text == shown.text),
        false
    );
    facts.first_look && !is_own_write && !facts.record.into_iter().chain(of_home).any(synced)
}

/// The copy without which a whole page or a whole file does not go: at the
/// first look after a start no record proves that the user wants it away.
fn at_first_look(facts: &Facts<'_>) -> bool {
    planted_faults::fault!(
        "holon-file-sync::a-page-or-a-file-goes-at-a-start-without-a-copy",
        facts.first_look,
        false
    )
}

/// The last sync has each value of a text that came off its file. `ids` stand
/// in the text, see [`Format::ids_in`].
pub(crate) fn base_has(
    record: &FileRecord,
    text: &str,
    ids: &BTreeSet<LineId>,
    format: &dyn Format,
) -> bool {
    let (file, page) = (&record.file, &record.page);
    let Some(base) = take::known_text(&record.base) else {
        return false;
    };
    if *base == *text {
        return true;
    }
    // Each lost slot is asked for each file, and a parser can be slow.
    if planted_faults::fault!(
        "holon-file-sync::a-lost-slot-is-parsed-as-the-file-of-each-page",
        !ids.contains(page),
        false
    ) {
        return false;
    }
    let (Ok(base), Ok(parsed)) = (
        base_ids(file, page, Some(record), Vec::new, None, format),
        format.parse(file, text),
    ) else {
        return false;
    };
    let text = old_blocks(file, page, &parsed, &base.blocks);
    let held = |text: &[StoredBlock]| !lines::has_other_value(text, &[&base.blocks]);
    parsed.page.as_ref() == Some(page)
        && (held(&text)
            || planted_faults::fault!(
                "holon-file-sync::a-text-from-before-its-ids-is-not-the-one-of-the-last-sync",
                with_written_ids(file, page, &text, format).is_some_and(|text| held(&text)),
                false
            ))
}

/// The lines as the file shows them once Holon wrote their ids, which can
/// change the form of a line. `None`: more than an id would change.
fn with_written_ids(
    file: &FileKey,
    page: &PageId,
    blocks: &[StoredBlock],
    format: &dyn Format,
) -> Option<Vec<StoredBlock>> {
    // ALLOW(ok): a page that no file can show cannot get its ids
    let rendered = format.render(file, blocks).ok()?;
    let only_ids = (rendered.losses.iter()).all(|l| l.kind == LossKind::IdAdded);
    only_ids
        // ALLOW(ok): lines that cannot be read back are changed by more than an id
        .then(|| shown_blocks(format, file, page, blocks).ok())
        .flatten()
}

fn page_id(view: &PageView) -> Option<&PageId> {
    match view {
        PageView::Loaded { blocks, .. } => Some(&blocks[0].block.id),
        _ => None,
    }
}

/// The record of the file that has the page.
fn file_of_page<'a>(page: &PageId, facts: &Facts<'a>) -> Option<&'a FileRecord> {
    record_of_page(page, facts.records)
}

fn record_of_page<'a>(
    page: &PageId,
    records: &'a BTreeMap<FileKey, Arc<FileRecord>>,
) -> Option<&'a FileRecord> {
    (records.values())
        .map(|r| &**r)
        .find(|r| r.page == *page && !r.only_refused())
}

/// The page of a take-in, when it is no page of the store any more.
fn absent_page_of(job: &Job, facts: &Facts<'_>) -> Option<PageId> {
    let takes = match job {
        Job::TakeIn(_) | Job::TakeSlot(_) => true,
        Job::Answer(Asked::File(_), answer) => !rewrites(answer),
        _ => false,
    };
    if !takes || !matches!(facts.view.pages[0], PageView::Absent) {
        return None;
    }
    match (facts.slot, facts.record) {
        (Some(slot), _) => Some(slot.page.clone()),
        (None, Some(record)) => Some(record.page.clone()),
        (None, None) => planted_faults::fault!(
            "holon-file-sync::an-old-file-of-a-line-that-comes-back-without-a-record-waits-for-ever",
            named_page(job, facts),
            None
        ),
    }
}

/// The page that the text of a file names. A git switch can bring the old file
/// of a line back after its record ended.
fn named_page(job: &Job, facts: &Facts<'_>) -> Option<PageId> {
    let (Job::TakeIn(file) | Job::Answer(Asked::File(file), _)) = job else {
        return None;
    };
    // ALLOW(ok): the take-in of this text refuses it with the reason
    facts
        .format
        .parse(file, &shown(facts.disk)?.text)
        .ok()?
        .page
}

/// The page on which the page of an old file is a line now.
fn page_of_line(job: &Job, facts: &Facts<'_>) -> Option<PageId> {
    let line = planted_faults::fault!(
        "holon-file-sync::a-save-into-the-old-file-of-a-line-waits-for-ever",
        absent_page_of(job, facts),
        None
    )?;
    match facts.view.lines.get(&line)? {
        LineNow::Elsewhere { page, .. } => Some(page.clone()),
        LineNow::Here(_) => (facts.view.pages[1..].iter())
            .find(|view| {
                matches!(view, PageView::Loaded { blocks, .. }
                    if blocks.iter().any(|b| b.block.id == line))
            })
            .and_then(page_id)
            .cloned(),
        _ => None,
    }
}

/// The store as an old file of a line sees it: the line with all below it is
/// the page of the file, and the page of the line lacks them.
fn line_as_page(job: &Job, facts: &Facts<'_>) -> Option<(PageId, StoreView)> {
    let line = absent_page_of(job, facts)?;
    let on = page_of_line(job, facts)?;
    let mut view = facts.view.clone();
    let at = (view.pages.iter()).position(|view| page_id(view) == Some(&on))?;
    let PageView::Loaded {
        doc,
        above,
        blocks,
        below,
        ..
    } = &view.pages[at]
    else {
        unreachable!("only a page that was read has its id")
    };
    let section = moves::section(blocks, &line);
    let inside: BTreeSet<&LineId> = section.iter().map(|b| &b.block.id).collect();
    let rest = moves::without(&lines::Side::new(blocks), &inside);
    let (below_line, below_rest): (Vec<PageBelow>, Vec<PageBelow>) =
        (below.iter().cloned()).partition(|p| inside.contains(&p.place.parent));
    let mut above_line = above.clone();
    let mut lines_above: Vec<_> =
        std::iter::successors(blocks.iter().find(|b| b.block.id == line), |b| {
            blocks.iter().find(|up| up.block.id == b.place.parent)
        })
        .skip(1)
        .map(|b| b.block.clone())
        .collect();
    lines_above.reverse();
    planted_faults::fault!(
        "holon-file-sync::the-old-file-of-a-line-does-not-know-the-lines-above-it",
        above_line.extend(lines_above),
        drop(lines_above)
    );
    let as_page = PageView::Loaded {
        doc: doc.clone(),
        mount: None,
        above: above_line,
        blocks: section,
        below: below_line,
    };
    let PageView::Loaded { blocks, below, .. } = &mut view.pages[at] else {
        unreachable!("it was read")
    };
    (*blocks, *below) = (rest, below_rest);
    view.pages[0] = as_page;
    Some((on, view))
}

fn with_line<'a>(facts: &Facts<'a>, line: Option<&'a (PageId, StoreView)>) -> Facts<'a> {
    match line {
        Some((on, view)) => Facts {
            view,
            line_of: Some(on),
            ..*facts
        },
        None => *facts,
    }
}

/// The lines of the last sync of another file and of `text`, its text now.
/// `None`: one of the two is no page.
fn base_and_text(
    record: &FileRecord,
    text: &str,
    facts: &Facts<'_>,
) -> Option<(Vec<StoredBlock>, Vec<StoredBlock>)> {
    let (file, page) = (&record.file, &record.page);
    let base = base_ids(file, page, Some(record), Vec::new, None, facts.format);
    // ALLOW(ok): a last sync that does not parse has no line to compare
    let base = base.ok()?.blocks;
    // ALLOW(ok): the job of that file refuses the text with the reason
    let parsed = facts.format.parse(file, text).ok()?;
    let text = old_blocks(file, page, &parsed, &base);
    Some((base, text))
}

/// The old file of a line lacks this line of its last sync, and the file of the
/// page of that line has it, or cannot be read.
fn newer_file_has(line: &LineId, facts: &Facts<'_>) -> bool {
    let Some(record) = facts.line_of.and_then(|page| file_of_page(page, facts)) else {
        return false;
    };
    let other = facts.others.get(&record.file);
    let has = |blocks: &[StoredBlock]| blocks.iter().any(|b| b.block.id == *line);
    let now = &other.expect("decide asked for this file").now;
    // ALLOW(ok): a text that does not parse names no other page
    let parsed = shown(now).and_then(|s| facts.format.parse(&record.file, &s.text).ok());
    let replaced = moved::other_page_now(record, parsed.as_ref()).is_some();
    match now {
        DiskSeen::Text(shown) if !replaced => {
            base_and_text(record, &shown.text, facts).is_none_or(|(_, text)| has(&text))
        }
        DiskSeen::Gone(_) => false,
        _ => base_ids(
            &record.file,
            &record.page,
            Some(record),
            Vec::new,
            None,
            facts.format,
        )
        .is_ok_and(|base| has(&base.blocks)),
    }
}

fn placed<'a>(facts: &Facts<'a>, place: Option<&'a Place>) -> Facts<'a> {
    Facts {
        record: place.map_or(facts.record, |p| p.record.as_ref()),
        replaces: place.and_then(|p| p.replaced.as_ref()),
        older_than: place.and_then(|p| p.older_than.as_ref()),
        ..*facts
    }
}

/// What ends or begins in the same save as the record of a file that got
/// another page, or a page without a file.
fn other_ends(marks: &Marks, saved: &FileRecord) -> Vec<RecordChange> {
    let mut changes = Vec::new();
    if let Some(home) = &marks.takes_over {
        changes.push(RecordChange::End {
            file: home.clone(),
            page: saved.page.clone(),
        });
    }
    changes.extend(marks.no_file.clone().map(RecordChange::NoFile));
    if marks.end_no_file {
        changes.push(RecordChange::EndNoFile(saved.page.clone()));
    }
    // Nothing moved when the store refused the text.
    if saved.refusal.is_none() {
        changes.extend(marks.others.iter().cloned().map(RecordChange::OtherMarks));
    }
    changes
}

/// The text of the file names another page than the last look, so the net gave
/// nothing about it. What the job read is the next look, and the file is due
/// again after it.
fn names_another_page(job: &Job, facts: &Facts<'_>) -> bool {
    let (Job::TakeIn(file) | Job::Answer(Asked::File(file), _)) = job else {
        return false;
    };
    // The page as the look reads it, else an unfinished id is never the same.
    // ALLOW(ok): such a text names no page, and its take-in refuses it
    let named = |text: &Shown| facts.format.parse(file, &text.text).ok()?.page;
    let own = facts.record.map(|r| &r.page);
    planted_faults::fault!(
        "holon-file-sync::a-text-that-names-another-page-than-the-look-is-decided",
        shown(facts.disk).is_some_and(|s| named(s).as_ref().or(own) != facts.look_named.or(own)),
        false
    )
}

/// The only place that makes a new record.
pub fn conclude(job: &Job, mut plan: Plan, end: ActEnd, facts: &Facts<'_>) -> After {
    if names_another_page(job, facts) {
        return After::default();
    }
    let place = place(job, facts)
        .unwrap_or_else(|file| panic!("the plan was made without a look at {}", file.as_str()));
    let view = moved::with_unmarked_pages(facts.view, facts.records);
    let facts = &Facts {
        view: &view,
        ..placed(facts, place.as_ref())
    };
    let as_page = line_as_page(job, facts);
    let facts = &with_line(facts, as_page.as_ref());
    let view = moved::seen_from_own_page(facts.view);
    let facts = &Facts {
        view: &view,
        ..*facts
    };
    // The end of a write compares its plan with one that has no such rows.
    let back = std::mem::take(&mut plan.marks.lives_again);
    let gone_in_holon = std::mem::take(&mut plan.marks.gone_in_holon);
    let marks = plan.marks.clone();
    let told = hidden::told_pages(&plan, facts);
    let as_planned = !matches!(end, ActEnd::Store(Ok(Applied::Never(_))));
    let moves = matches!(&plan.act, Act::File(FileChange::Move { .. }));
    let mut after = conclude_job(job, plan, end, facts);
    for change in &mut after.changes {
        let RecordChange::Record(record) = change else {
            continue;
        };
        let lies_there = facts.folder.and_then(|above| {
            let title = match store_page(facts.view) {
                StorePage::Here { blocks, .. } => blocks[0].block.title(),
                StorePage::Absent | StorePage::NotNow => return None,
            };
            let own = folder::folder_of(record.file.as_str());
            folder::right_folder(facts.format, above, &title, own)
        });
        if moves || lies_there.is_some() || record.folder.is_none() || marks.folder.is_some() {
            let folder = planted_faults::fault!(
                "holon-file-sync::the-folder-of-a-taken-file-is-not-saved",
                (marks.folder.as_deref())
                    .or(lies_there.as_deref())
                    .or(facts.folder),
                None
            );
            Arc::make_mut(record).folder = folder.map(str::to_string);
        }
    }
    if as_planned && !after.changes.is_empty() {
        let back = back.into_iter().map(|row| {
            planted_faults::fault!(
                "holon-file-sync::the-hidden-values-of-a-line-end-as-soon-as-it-lives-again",
                RecordChange::Hidden(row.clone()),
                RecordChange::EndHidden {
                    line: row.line.clone(),
                    at: row.at,
                }
            )
        });
        let gone = gone_in_holon.into_iter().map(|line| {
            RecordChange::Hidden(Hidden {
                line,
                fields: Vec::new(),
                moved_off: Vec::new(),
                back: false,
                at: facts.now,
            })
        });
        after.changes.extend(back.chain(gone));
        let taken_in = after.changes.iter().find_map(|c| match c {
            RecordChange::Record(r) if r.being_taken_in.is_none() => Some(r.page.clone()),
            _ => None,
        });
        let told = told
            .into_iter()
            .filter(|row| Some(&row.line) == taken_in.as_ref());
        after
            .changes
            .extend(told.map(|row| RecordChange::EndHidden {
                line: row.line,
                at: row.at,
            }));
    }
    if let Job::TakeIn(_) | Job::Answer(Asked::File(_), _) = job {
        let saved = after.changes.iter().find_map(|c| match c {
            RecordChange::Record(record) => Some(other_ends(&marks, record)),
            _ => None,
        });
        after.changes.extend(saved.into_iter().flatten());
        let taken_in = (after.changes.iter())
            .any(|c| matches!(c, RecordChange::Record(r) if r.refusal.is_none()));
        if taken_in {
            let mut learn = marks.rows_learn;
            for change in &mut after.changes {
                if let RecordChange::NoFile(row) = change {
                    (row.lines).extend(learn.remove(&row.page).unwrap_or_default());
                }
            }
            after.rows_learn = learn;
        }
    }
    // Else the take-in of the old file puts a line back that this slot took.
    if let Job::TakeSlot(_) = job
        && !after.changes.is_empty()
    {
        after.changes.extend(planted_faults::fault!(
            "holon-file-sync::the-old-file-does-not-hear-of-a-line-that-a-slot-took",
            marks
                .others
                .into_iter()
                .map(RecordChange::OtherMarks)
                .collect(),
            Vec::new()
        ));
    }
    let store = planted_faults::fault!(
        "holon-file-sync::a-record-names-a-version-of-the-store-that-is-not-on-the-disk",
        store_of_version(&after, facts).unwrap_or(after.store),
        after.store
    );
    After {
        store,
        unwanted: match job {
            Job::WriteOut(_) => last_sync_of_deleted(facts),
            // The file has another name, and the look at the old one comes
            // first.
            Job::TakeIn(_) if matches!(facts.disk, DiskSeen::Gone(_)) => {
                planted_faults::fault!(
                    "holon-file-sync::the-last-sync-of-a-deleted-page-is-forgotten-by-the-look-at-its-old-path",
                    last_sync_of_deleted(facts),
                    None
                )
            }
            _ => None,
        },
        ..after
    }
}

/// The record of a page ends before Holon deletes the page because its file
/// went, so a page that is deleted beside its record was deleted by the user.
/// A line with a mark can have words that only the file has.
fn last_sync_of_deleted(facts: &Facts<'_>) -> Option<(PageId, (Stamp, TextHash))> {
    let record = facts.record.filter(|r| {
        r.being_taken_in.is_none()
            && r.open_write.is_none()
            && planted_faults::fault!(
                "holon-file-sync::the-last-sync-of-a-deleted-page-counts-as-unwanted-with-its-marks",
                r.lines.is_empty(),
                true
            )
    })?;
    let Base::Known {
        text,
        stamp: Some(stamp),
    } = &record.base
    else {
        return None;
    };
    // As for the removal of its own file: a line that the store does not show
    // can have its only text here.
    let unknown = planted_faults::fault!(
        "holon-file-sync::the-last-sync-of-a-deleted-page-counts-as-unwanted-with-a-line-that-the-store-lacks",
        facts.view.lines.values().any(|line| {
            matches!(
                line,
                LineNow::NotHeld | LineNow::NotLoaded | LineNow::NotReachable(_)
            )
        }),
        false
    );
    (page_is_deleted(facts) && !unknown)
        .then(|| (record.page.clone(), (*stamp, TextHash::of(text))))
}

/// The store changes that must be on the disk before a record or a slot row of
/// `after` names the version of the view: else a crash makes the store look
/// older at the next start. `None`: no record names it for the first time.
fn store_of_version(after: &After, facts: &Facts<'_>) -> Option<Vec<(StoreDoc, ChangeNo)>> {
    let version = Some(&facts.view.version);
    let names_it = after.changes.iter().any(|c| match c {
        RecordChange::Record(r) => r.store.as_ref() == version,
        RecordChange::Slot(s) => s.store.as_ref() == version,
        _ => false,
    });
    let named = [
        facts.record.and_then(|r| r.store.as_ref()),
        facts.slot.and_then(|s| s.store.as_ref()),
    ];
    if !names_it || named.contains(&version) {
        return None;
    }
    let mut held = planted_faults::fault!(
        "holon-file-sync::a-record-waits-for-the-change-of-the-first-document",
        facts.view.holds.clone(),
        facts.view.holds[..1].to_vec()
    );
    for (doc, landed) in &after.store {
        match held.iter_mut().find(|(d, _)| d == doc) {
            Some((_, no)) => *no = (*no).max(*landed),
            None => held.push((doc.clone(), *landed)),
        }
    }
    held.sort();
    Some(held)
}

fn conclude_job(job: &Job, plan: Plan, end: ActEnd, facts: &Facts<'_>) -> After {
    if let ActEnd::Slot(slot) = end {
        return owe_removal(slot, facts);
    }
    match job {
        Job::PageLost(_) | Job::Answer(Asked::Page(_), _) => conclude_home(plan, end, facts),
        // Also a late answer, which the change of the store makes no late one.
        _ if matches!(plan.act, Act::Store(_)) => conclude_take(job, plan, end, facts),
        // Without an act the facts are the ones of `decide`.
        Job::Answer(_, answer) if plan.act == Act::Nothing && answer_is_late(answer, facts) => {
            conclude_take(job, plan, end, facts)
        }
        // After the change the record has the open write of this plan.
        Job::WriteOut(_) if plan.act == Act::Nothing => {
            conclude_write(&unless_renamed(write_case(facts), facts), plan, end, facts)
        }
        Job::WriteOut(_) => conclude_write(&write_case(facts), plan, end, facts),
        Job::Answer(Asked::File(_), answer) if rewrites(answer) => {
            conclude_write(&rewrite_case(answer, facts), plan, end, facts)
        }
        _ => conclude_take(job, plan, end, facts),
    }
}

/// The job takes a text in; an answer can also be a write.
pub(crate) fn takes_in(job: &Job) -> bool {
    match job {
        Job::TakeIn(_) | Job::TakeSlot(_) => true,
        Job::Answer(Asked::File(_), answer) => !rewrites(answer),
        Job::WriteOut(_) | Job::PageLost(_) | Job::Answer(Asked::Page(_), _) => false,
    }
}

fn rewrites(answer: &Answer) -> bool {
    answer.choice == Choice::RewriteFromStore
}

/// The lines of the base of the record, with the ids that they had: those of
/// the record, then those of the page of the store. Empty without a known base.
/// `lines`: as `store` of [`lines::with_ids`]; `None` leaves the id of its
/// place to a line that is in neither of the two.
fn base_ids(
    file: &FileKey,
    page: &PageId,
    record: Option<&FileRecord>,
    store: impl FnOnce() -> Vec<StoredBlock>,
    lines: Option<&BTreeMap<LineId, LineNow>>,
    format: &dyn Format,
) -> Result<lines::WithIds, Reason> {
    let Some((r, text)) = record.and_then(|r| Some((r, known_text(&r.base)?))) else {
        return Ok(lines::WithIds::default());
    };
    let parsed = format.parse(r.base_file.as_ref().unwrap_or(&r.file), &text)?;
    let store = planted_faults::fault!(
        "holon-file-sync::a-last-sync-without-ids-has-the-ids-of-the-parser",
        if parsed.without_id.is_empty() {
            Vec::new()
        } else {
            store()
        },
        Vec::new()
    );
    let known = lines::Known {
        given: planted_faults::fault!(
            "holon-file-sync::the-new-ids-of-a-record-go-to-its-lines-in-their-order",
            &r.new_ids[..],
            in_their_order(&r.new_ids).leak()
        ),
        store: &store,
        ..Default::default()
    };
    Ok(lines::with_ids(
        file,
        page,
        &parsed,
        &known,
        lines.is_some(),
        lines,
    ))
}

/// [`base_ids`] for a take-in.
fn base_now(file: &FileKey, page: &PageId, facts: &Facts<'_>) -> Result<lines::WithIds, Reason> {
    let store = || shown_page(facts, file, page);
    base_ids(
        file,
        page,
        facts.record,
        store,
        Some(&facts.view.lines),
        facts.format,
    )
}

/// The page of the store as its file would show it, or as it is when no file
/// can show it.
fn shown_page(facts: &Facts<'_>, file: &FileKey, page: &PageId) -> Vec<StoredBlock> {
    match facts.view.pages.first() {
        Some(PageView::Loaded { blocks, .. }) => {
            shown_blocks(facts.format, file, page, blocks).unwrap_or_else(|_| blocks.clone())
        }
        _ => Vec::new(),
    }
}

/// As [`shown_page`], but when no file can show the page, each line has the
/// values that a file shows of it alone.
fn shown_lines(facts: &Facts<'_>, file: &FileKey, page: &PageId) -> Vec<StoredBlock> {
    let Some(PageView::Loaded { blocks, .. }) = facts.view.pages.first() else {
        return Vec::new();
    };
    shown_blocks(facts.format, file, page, blocks).unwrap_or_else(|_| {
        let alone: BTreeMap<LineId, StoredBlock> = shown_alone(facts.format, file, blocks)
            .into_iter()
            .map(|b| (b.block.id.clone(), b))
            .collect();
        let shown = |b: &StoredBlock| match alone.get(&b.block.id) {
            Some(line) => {
                let mut block = line.block.clone();
                block.parent_id = b.block.parent_id.clone();
                StoredBlock {
                    block,
                    place: b.place.clone(),
                }
            }
            None => b.clone(),
        };
        blocks.iter().map(shown).collect()
    })
}

/// The lines of another text of the file, with the ids that `known` has.
fn old_blocks(
    file: &FileKey,
    page: &PageId,
    parsed: &Parsed,
    known: &[StoredBlock],
) -> Vec<StoredBlock> {
    let known = lines::Known {
        text: known,
        ..Default::default()
    };
    lines::with_ids(file, page, parsed, &known, false, None).blocks
}

/// The text of a take-in with the ids of its lines, new ones checked against
/// the store, and the text that it is compared with, with the ids that this
/// text does not hold. For a slot it is the old text, which can be from before
/// the ids were written into the page.
fn ids_now(
    job: &Job,
    file: &FileKey,
    parsed: &Parsed,
    facts: &Facts<'_>,
) -> (lines::WithIds, Vec<StoredBlock>, Vec<NewId>) {
    let page = page_for(file, facts.slot, facts.record, Some(parsed));
    let base = base_now(file, &page, facts).unwrap_or_default();
    let store = LazyCell::new(|| shown_lines(facts, file, &page));
    let elsewhere: BTreeSet<LineId> = (facts.holders.iter())
        .filter(|(_, rows)| {
            rows.iter()
                .any(|row| matches!(row, Row::OnDisk(other) if other != file))
        })
        .map(|(id, _)| id.clone())
        .collect();
    let with_ids =
        |parsed: &Parsed, given: &[NewId], text: &[StoredBlock], text_without_id: &[NewId]| {
            let mut words = BTreeSet::new();
            let mut equal_lines = || text.iter().skip(1).any(|b| !words.insert(&b.block.content));
            let store = if planted_faults::fault!(
                "holon-file-sync::only-a-text-without-an-id-is-compared-with-the-equal-lines",
                !parsed.without_id.is_empty() || !parsed.seconds.is_empty() || equal_lines(),
                !parsed.without_id.is_empty()
            ) {
                &store
            } else {
                &[][..]
            };
            let known = lines::Known {
                given,
                text,
                text_without_id,
                store,
                elsewhere: elsewhere.clone(),
            };
            lines::with_ids(file, &page, parsed, &known, true, Some(&facts.view.lines))
        };
    if let Job::TakeSlot(_) = job
        && let Some(slot) = facts.slot
        && let Some(old) = known_text(&slot.old)
        && let Ok(old) = facts.format.parse(file, &old)
    {
        let given = planted_faults::fault!(
            "holon-file-sync::the-old-text-of-a-slot-has-the-ids-of-the-page",
            planted_faults::fault!(
                "holon-file-sync::the-new-ids-of-a-slot-go-to-its-lines-in-their-order",
                &slot.new_ids[..],
                in_their_order(&slot.new_ids).leak()
            ),
            &[]
        );
        let old = with_ids(&old, given, &base.blocks, &base.new_ids);
        let mut now = with_ids(parsed, &[], &old.blocks, &old.new_ids);
        planted_faults::fault!(
            "holon-file-sync::a-text-typed-over-a-line-without-an-id-in-a-slot-is-dropped",
            (),
            with_old_texts(&mut now, &old)
        );
        now.asked.extend(old.asked);
        now.asked.extend(base.asked);
        now.taken.extend(old.taken);
        return (now, old.blocks, old.new_ids);
    }
    let mut now = with_ids(parsed, &[], &base.blocks, &base.new_ids);
    now.asked.extend(base.asked);
    planted_faults::fault!(
        "holon-file-sync::a-line-behind-a-typed-line-without-an-id-is-dropped",
        (),
        drop_behind_new(&mut now)
    );
    (now, base.blocks, base.new_ids)
}

/// The lines of the old text of a slot: the text can lack one that is gone or
/// lives on another page. Only where they live is asked: a page that nobody can
/// read holds no slot back.
fn asked_where(job: &Job, facts: &Facts<'_>) -> BTreeSet<LineId> {
    let slot = facts.slot.filter(|_| matches!(job, Job::TakeSlot(_)));
    let old = planted_faults::fault!(
        "holon-file-sync::a-slot-does-not-ask-where-a-pasted-line-is-that-its-text-lacks",
        slot.and_then(|slot| known_text(&slot.old)),
        None
    );
    old.map(|old| facts.format.ids_in(&old)).unwrap_or_default()
}

/// The text that a take-in reads, with its ids, and the text of the last sync.
fn text_and_base(
    job: &Job,
    facts: &Facts<'_>,
) -> Option<(FileKey, lines::WithIds, Vec<StoredBlock>)> {
    let file = match job {
        Job::TakeIn(file) | Job::Answer(Asked::File(file), _) => file.clone(),
        Job::TakeSlot(_) => facts.slot.expect("a slot job has its slot").file.clone(),
        _ => return None,
    };
    let text = &shown(facts.disk)?.text;
    // ALLOW(ok): a text that does not parse names no line; the job refuses it
    let parsed = parse_shown(&file, text, facts.record, facts.format).ok()?;
    let (now, base, _) = ids_now(job, &file, &parsed, facts);
    Some((file, now, base))
}

/// The ids that the new lines of a take-in were checked against.
fn new_line_asks(job: &Job, facts: &Facts<'_>) -> Vec<LineId> {
    let mut asked = text_and_base(job, facts).map_or(Vec::new(), |(_, now, _)| now.asked);
    asked.extend(copy_asks(job, facts));
    asked
}

/// The ids that [`moves::own_id`] looks at. Before the first look at the store
/// `facts.view` has no line.
fn copy_asks(job: &Job, facts: &Facts<'_>) -> Vec<LineId> {
    let Some((file, now, base)) = planted_faults::fault!(
        "holon-file-sync::a-second-copy-of-a-line-has-the-id-of-the-first-one",
        text_and_base(job, facts),
        None
    ) else {
        return Vec::new();
    };
    let (text, base) = (lines::Side::new(&now.blocks), lines::Side::new(&base));
    let record = facts.record.filter(|_| facts.slot.is_none());
    let all = facts.slot.is_some() || record.is_some_and(|r| r.open_write.is_some());
    let marked = |id: &LineId| record.is_some_and(|r| r.lines.contains_key(id));
    let mut asked = Vec::new();
    for line in text.lines() {
        let id = &line.block.id;
        let known = facts.view.lines.get(id);
        let was = base.by_id.get(id);
        let new_or_edited =
            || was.is_none_or(|was| lines::fields(&was.block) != lines::fields(&line.block));
        let can_be_copy =
            known.is_none_or(moves::is_held) && (all || marked(id) || new_or_edited());
        if !can_be_copy {
            continue;
        }
        for own in moves::own_ids(&file, &text, line) {
            let taken = facts.hidden.contains_key(&own)
                || (facts.view.lines.get(&own)).is_some_and(moves::is_held);
            asked.push(own);
            if !taken {
                break;
            }
        }
    }
    asked
}

pub(crate) fn shown(disk: &DiskSeen) -> Option<&Shown> {
    match disk {
        DiskSeen::Text(s) | DiskSeen::CutInLetter(s) => Some(s),
        _ => None,
    }
}

fn page_for(
    file: &FileKey,
    slot: Option<&SlotRow>,
    record: Option<&FileRecord>,
    parsed: Option<&Parsed>,
) -> PageId {
    if let Some(slot) = slot {
        return planted_faults::fault!(
            "holon-file-sync::the-text-of-a-removed-file-goes-to-the-page-of-its-path",
            slot.page.clone(),
            lines::page_of_file(file)
        );
    }
    match (record, parsed.map(|p| p.page.clone())) {
        (Some(r), Some(Some(named))) if r.only_refused() => named,
        (Some(r), Some(None)) => r.page_without_id(),
        // Another page here is only possible for an answer that is late:
        // `place` gives each other job the record of the page that is named.
        (Some(r), _) => r.page.clone(),
        (None, Some(Some(named))) => named,
        (None, _) => lines::page_of_file(file),
    }
}

fn nothing(facts: &Facts<'_>) -> Plan {
    Plan {
        copies: Vec::new(),
        act: Act::Nothing,
        marks: facts.record.map(marks_of).unwrap_or_default(),
        notes: facts.notes.to_vec(),
        met: BTreeSet::new(),
        asks: Vec::new(),
    }
}

fn marks_of(record: &FileRecord) -> Marks {
    Marks {
        base_file: record.base_file.clone(),
        lines: record.lines.clone(),
        new_ids: record.new_ids.clone(),
        refusal: record.refusal.clone(),
        waits: planted_faults::fault!(
            "holon-file-sync::only-the-first-wait-stays",
            record.waits.clone(),
            record.waits.first().cloned().into_iter().collect()
        ),
        owes: record.owes.clone(),
        ..Marks::default()
    }
}

/// The page in the store, or `None` when it is not there.
enum StorePage<'a> {
    Here {
        doc: &'a StoreDoc,
        above: &'a [holon_api::block::Block],
        blocks: &'a [StoredBlock],
        below: &'a [PageBelow],
    },
    Absent,
    NotNow,
}

fn store_page(view: &StoreView) -> StorePage<'_> {
    match view.pages.first().expect("the job asked for its page") {
        PageView::Loaded {
            doc,
            above,
            blocks,
            below,
            ..
        } => StorePage::Here {
            doc,
            above,
            blocks,
            below,
        },
        PageView::Absent => StorePage::Absent,
        PageView::Damaged { .. } => planted_faults::fault!(
            "holon-file-sync::a-damaged-page-counts-as-absent",
            StorePage::NotNow,
            StorePage::Absent
        ),
        PageView::NotLoaded | PageView::OrderNotKnown => StorePage::NotNow,
    }
}

/// Where the page of the slot or the record is, when the store does not show it
/// as a page. `None`: no sync had this page.
fn absent_page<'a>(facts: &Facts<'a>) -> Option<&'a LineNow> {
    let page = match facts.slot {
        Some(slot) => planted_faults::fault!(
            "holon-file-sync::a-removed-page-that-is-not-loaded-counts-as-deleted",
            &slot.page,
            &facts.record?.page
        ),
        None => &facts.record?.page,
    };
    match (store_page(facts.view), facts.view.lines.get(page)) {
        (StorePage::Absent, Some(LineNow::Here(_))) => {
            panic!("the store view has the page {page}, and says that it is absent")
        }
        (StorePage::Absent, Some(LineNow::Deleted))
            if facts.slot.is_none() && facts.record.is_some_and(FileRecord::only_refused) =>
        {
            None
        }
        (StorePage::Absent, line) => line,
        _ => None,
    }
}

fn page_is_deleted(facts: &Facts<'_>) -> bool {
    matches!(absent_page(facts), Some(LineNow::Deleted))
}

fn render(format: &dyn Format, file: &FileKey, blocks: &[StoredBlock]) -> Result<Arc<str>, Reason> {
    format.render(file, blocks).map(|r| r.text.into())
}

/// Such a page has no file.
pub(crate) fn as_shipped(format: &dyn Format, file: &FileKey, blocks: &[StoredBlock]) -> bool {
    let shipped = format.shipped(&blocks[0].block.id);
    shipped.is_some_and(|text| render(format, file, blocks).is_ok_and(|now| now == text))
}

pub(crate) fn page_hash(facts: &Facts<'_>, file: &FileKey) -> Option<TextHash> {
    match store_page(facts.view) {
        // A page that cannot be rendered is told apart by the reason.
        StorePage::Here { blocks, .. } => Some(match render(facts.format, file, blocks) {
            Ok(text) => TextHash::of(&text),
            Err(reason) => TextHash::of(&reason.0),
        }),
        _ => None,
    }
}

/// The state of the page that a refused text is about. `None` also when only
/// the path gave the page its id.
fn refused_page(facts: &Facts<'_>, file: &FileKey) -> Option<TextHash> {
    // ALLOW(ok): the refusal has the reason; here only the page counts
    let parsed = shown(facts.disk).and_then(|s| facts.format.parse(file, &s.text).ok());
    // The name of the page can be in the part that a cut text lacks.
    let whole = !matches!(facts.disk, DiskSeen::CutInLetter(_));
    let known = parsed.is_some_and(|p| p.page.is_some() || whole)
        || facts.record.is_some_and(|r| {
            !matches!(r.base, Base::None)
                || r.open_write.is_some()
                || r.refusal.as_ref().is_some_and(|r| r.page.is_some())
        });
    known.then(|| page_hash(facts, file)).flatten()
}

/// The user answered about other texts than those of now, and the question is
/// gone: the record has another refusal or one without a text, the file is
/// gone, or the page changed. Another text of a file whose refusal stands
/// waits for its take-in. `false` while one of the two texts cannot be read.
pub(crate) fn answer_is_late(answer: &Answer, facts: &Facts<'_>) -> bool {
    let asked = facts.record.is_some_and(|r| {
        r.refusal
            .as_ref()
            .is_some_and(|r| r.saw.is_some() && r.saw == answer.saw.file)
            && page_hash(facts, &r.file) == answer.saw.page
    });
    !matches!(store_page(facts.view), StorePage::NotNow)
        && !matches!(
            facts.disk,
            DiskSeen::Unreadable(_) | DiskSeen::FolderNotPresent
        )
        && answer_case(answer, facts).is_none()
        && planted_faults::fault!(
            "holon-file-sync::an-answer-during-a-save-of-the-file-goes",
            !asked || matches!(facts.disk, DiskSeen::Gone(_)),
            true
        )
}

/// The job carries the answer out, so the `texts` that were read before it end.
/// Adds a copy of each one with a word that is in no copy and not in the store.
pub(crate) fn answer_ends_texts(
    job: &Job,
    texts: &[Shown],
    copies: &mut Vec<KeptCopy>,
    facts: &Facts<'_>,
) -> bool {
    let (Job::Answer(Asked::File(file), answer), Some(record)) = (job, facts.record) else {
        return false;
    };
    let view = moved::with_unmarked_pages(facts.view, facts.records);
    let view = moved::seen_from_own_page(&view);
    let facts = &Facts {
        view: &view,
        ..*facts
    };
    if answer_case(answer, facts).is_none() {
        return false;
    }
    let page = shown_page(facts, file, &record.page);
    for text in texts.iter().map(|read| &read.text) {
        let is_news = facts.format.parse(file, text).map_or(true, |parsed| {
            !parsed.without_id.is_empty() || lines::has_other_value(&parsed.blocks, &[&page])
        });
        let in_copy = |copy: &KeptCopy| {
            let mut lines = text.lines().filter(|line| !line.trim().is_empty());
            lines.all(|line| copy.text.lines().any(|kept| kept == line))
        };
        if planted_faults::fault!(
            "holon-file-sync::an-answer-ends-a-text-that-was-read-without-a-copy",
            is_news && !copies.iter().any(in_copy),
            false
        ) {
            copies.push(KeptCopy {
                why: None,
                beside: Some(file.clone()),
                page: record.page.clone(),
                text: text.clone(),
                lost: Vec::new(),
            });
        }
    }
    true
}

/// The refused text is decided again on the page of now, which can take it. If
/// it does not, the question stands again. Another text of the file is decided
/// by a take-in.
fn asked_again(file: &FileKey, facts: &Facts<'_>) -> Plan {
    let saw = facts.record.and_then(|r| r.refusal.as_ref()?.saw);
    if saw.is_none() || saw != shown(facts.disk).map(|s| TextHash::of(&s.text)) {
        return nothing(facts);
    }
    let mut plan = planted_faults::fault!(
        "holon-file-sync::a-late-answer-leaves-the-refusal-without-a-new-decision",
        take_plan(&Job::TakeIn(file.clone()), facts),
        nothing(facts)
    );
    if let Some(refusal) = &mut plan.marks.refusal {
        refusal.page = refused_page(facts, file);
    }
    plan
}

/// The page in the store has a line of the last sync. `true` also while the
/// store does not show the page.
fn holds_base_lines(file: &FileKey, facts: &Facts<'_>) -> bool {
    let StorePage::Here { blocks, .. } = store_page(facts.view) else {
        return true;
    };
    let page = &blocks[0].block.id;
    // A base that does not parse names no line that could be asked about.
    let base = base_now(file, page, facts).unwrap_or_default().blocks;
    planted_faults::fault!(
        "holon-file-sync::a-removal-that-landed-is-asked-about-again",
        base.iter()
            .skip(1)
            .any(|b| blocks.iter().any(|s| s.block.id == b.block.id)),
        true
    )
}

/// A property of the file that Holon cannot keep under its name: it would be
/// written as a field with another meaning, or not at all.
fn typed_name(parsed: &Parsed) -> Option<Reason> {
    let typed = |key: &str| {
        // A format gives the keyword of a line as the property `task_state`.
        !matches!(
            BlockWriteField::parse(key),
            Ok(BlockWriteField::Property(_) | BlockWriteField::TaskState)
        )
    };
    let found = parsed.blocks.iter().find_map(|b| {
        let key = b.block.properties.keys().find(|k| typed(k.as_str()))?;
        Some(Reason(format!(
            "the line {:?} has the property {key:?}, a name that Holon keeps for itself; another name repairs this",
            b.block.content
        )))
    });
    planted_faults::fault!(
        "holon-file-sync::a-property-with-the-name-of-a-field-is-written-as-the-field",
        found,
        None
    )
}

/// A first part of the text of an open write can end inside the page id, so the
/// record names its page.
fn parse_shown(
    file: &FileKey,
    text: &str,
    record: Option<&FileRecord>,
    format: &dyn Format,
) -> Result<Parsed, Reason> {
    let mut parsed = format.parse(file, text)?;
    let can_be_cut = record.is_some_and(|r| {
        let starts = |w| last_text(w).starts_with(text);
        r.open_write.as_ref().is_some_and(starts)
            && planted_faults::fault!(
                "holon-file-sync::a-whole-page-id-at-the-start-of-an-open-write-counts-as-cut",
                parsed.page.as_ref() != Some(&r.page),
                true
            )
    });
    if can_be_cut {
        parsed.page = None;
    }
    Ok(parsed)
}

fn parse_page(file: &FileKey, text: &str, facts: &Facts<'_>) -> Result<Parsed, Reason> {
    let parsed = parse_shown(file, text, facts.record, facts.format)?;
    match typed_name(&parsed) {
        Some(reason) => Err(reason),
        None => Ok(parsed),
    }
}
