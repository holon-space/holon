//! The simulated record store: what is on its disk is what the next start
//! loads. A save is one commit.

use std::collections::BTreeSet;
use std::collections::VecDeque;

use holon_file_sync::file_port::SlotName;
use holon_file_sync::record::Cause;
use holon_file_sync::record::FileRecord;
use holon_file_sync::record::KeptRow;
use holon_file_sync::record::Loaded;
use holon_file_sync::record::LostSlot;
use holon_file_sync::record::RecordChange;
use holon_file_sync::record::RecordError;
use holon_file_sync::types::ChangeNo;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::PageId;
use holon_file_sync::types::Reason;

use super::calls::Call;
use super::calls::Reply;
use super::disk::Fault;

/// The records, the files marked without a record, and the history.
type Committed = (Loaded, BTreeSet<FileKey>, Vec<(PageId, ChangeNo)>);

#[derive(Debug, Clone, Default)]
pub struct SimRecords {
    pub disk: Loaded,
    /// Files whose row has only the mark: a later load leaves them out.
    pub marked_without_record: BTreeSet<FileKey>,
    pub history: Vec<(PageId, ChangeNo)>,
    pub commits: usize,
    /// The states before the last commits of this run, the oldest first.
    before: VecDeque<Committed>,
    /// The rows of these slots cannot be read from the next start on.
    pub cut_slot_rows: BTreeSet<SlotName>,
    /// Since then a start came.
    pub slot_row_lost: bool,
    /// The slots without a row for ever: nothing may remove their files.
    pub lost_slot_rows: BTreeSet<SlotName>,
    /// The rows of kept copies that went with lost commits.
    pub lost_kept: Vec<KeptRow>,
    /// The slots whose row went with the last commits.
    pub rows_gone: BTreeSet<SlotName>,
    /// Commits were lost since the last rest.
    pub went_back: bool,
    /// The refusals by the disk in the records that were left then.
    pub refused_before: Vec<(FileKey, Cause)>,
    /// The damaged rows that the last start found.
    pub damaged_at_start: Vec<Reason>,
}

/// How many commits a crash can take back.
pub const MOST_LOST: usize = 3;

impl SimRecords {
    pub fn commit(&mut self, changes: &[RecordChange]) {
        self.commits += 1;
        if self.before.len() == MOST_LOST {
            self.before.pop_front();
        }
        self.before.push_back((
            self.disk.clone(),
            self.marked_without_record.clone(),
            self.history.clone(),
        ));
        for change in changes {
            let disk = &mut self.disk;
            match change {
                RecordChange::Mark {
                    file,
                    text,
                    old_title,
                } => match disk.files.iter_mut().find(|r| r.file == *file) {
                    Some(record) => {
                        record.being_taken_in = Some(*text);
                        if old_title.is_some() {
                            record.old_title = old_title.clone();
                        }
                    }
                    None => {
                        self.marked_without_record.insert(file.clone());
                    }
                },
                RecordChange::Record(record) => {
                    disk.files.retain(|r| r.file != record.file);
                    disk.files.push(FileRecord::clone(record));
                    self.marked_without_record.remove(&record.file);
                }
                RecordChange::OtherMarks(other) => {
                    let row = disk.files.iter_mut().find(|r| r.file == other.file);
                    if let Some(record) = row {
                        record.learn(other);
                    }
                }
                RecordChange::End { file, page } => {
                    disk.files.retain(|r| r.file != *file || r.page != *page);
                }
                RecordChange::Slot(row) => {
                    disk.slots.retain(|s| s.name != row.name);
                    disk.slots.push(row.clone());
                }
                RecordChange::EndSlot(name) => disk.slots.retain(|s| s.name != *name),
                RecordChange::NoFile(row) => {
                    disk.no_file.retain(|n| n.page != row.page);
                    disk.no_file.push(row.clone());
                }
                RecordChange::EndNoFile(page) => disk.no_file.retain(|n| n.page != *page),
                RecordChange::Hidden(row) => {
                    let old = disk.hidden.iter().position(|h| h.line == row.line);
                    if old.is_none_or(|at| row.replaces(&disk.hidden[at])) {
                        disk.hidden.retain(|h| h.line != row.line);
                        disk.hidden.push(row.clone());
                    }
                }
                RecordChange::EndHidden { line, at } => {
                    disk.hidden.retain(|h| h.line != *line || h.at != *at);
                }
                RecordChange::JoinRead => disk.joined = false,
                RecordChange::GoneTogether(files) => disk.gone_together.clone_from(files),
                RecordChange::Kept(row) => {
                    let old = disk.kept.iter().find(|k| k.at == row.at);
                    let row = row.clone().over(old);
                    disk.kept.retain(|k| k.at != row.at);
                    disk.kept.push(row);
                }
                RecordChange::EndKept { copy, saved } => {
                    disk.kept.retain(|k| k.at != *copy || k.saved != *saved);
                }
                RecordChange::Notes(notes) => disk.notes = notes.clone(),
                RecordChange::History { page, no } => self.history.push((page.clone(), *no)),
            }
        }
    }

    /// The last `commits` commits of this run are gone. The notes stay: they
    /// are a file of their own. False when there were not so many.
    pub fn lose(&mut self, commits: usize) -> bool {
        let Some(kept) = self.before.len().checked_sub(commits) else {
            return false;
        };
        if let Some((older, marked, history)) = self.before.drain(kept..).next() {
            let now = std::mem::replace(&mut self.disk, older);
            let kept = now.kept.into_iter();
            self.lost_kept
                .extend(kept.filter(|row| !self.disk.kept.contains(row)));
            self.disk.notes = now.notes;
            self.disk.notes_lost = now.notes_lost;
            self.disk.damaged = now.damaged;
            self.marked_without_record = marked;
            self.history = history;
            self.went_back = true;
            self.refused_before = (self.disk.files.iter())
                .filter_map(|r| Some((r.file.clone(), r.refusal.as_ref()?.cause.clone())))
                .filter(|(_, cause)| matches!(cause, Cause::DiskRefuses(_)))
                .collect();
        }
        true
    }

    /// What a start finds. `slots_on_disk` are the files in the slot folder.
    /// Damaged notes are moved aside at the load that finds them.
    pub fn load(&mut self, slots_on_disk: &[LostSlot]) -> Result<Loaded, RecordError> {
        for slot in std::mem::take(&mut self.cut_slot_rows) {
            let rows = self.disk.slots.len();
            self.disk.slots.retain(|row| row.name != slot);
            assert_eq!(
                self.disk.slots.len() + 1,
                rows,
                "no saved row of {slot:?} to damage"
            );
            self.disk
                .damaged
                .push(Reason(format!("the row of {} is cut", slot.0)));
            self.slot_row_lost = true;
            self.lost_slot_rows.insert(slot);
        }
        self.before.clear();
        let mut loaded = self.disk.clone();
        self.disk.notes_lost = None;
        self.damaged_at_start = loaded.damaged.clone();
        loaded.lost_slots = slots_on_disk
            .iter()
            .filter(|slot| !loaded.slots.iter().any(|row| row.name == slot.name))
            .cloned()
            .collect();
        if self.went_back {
            let gone = loaded.lost_slots.iter().map(|slot| slot.name.clone());
            self.rows_gone.extend(gone);
        }
        Ok(loaded)
    }

    pub fn answer(&mut self, call: Call, fault: Fault) -> Reply {
        let failed = || RecordError(Reason("the record store did not take the commit".into()));
        match call {
            Call::SaveRecords(changes) => Reply::SaveRecords(match fault {
                Fault::None => {
                    self.commit(&changes);
                    Ok(())
                }
                Fault::After => {
                    self.commit(&changes);
                    Err(failed())
                }
                Fault::Before | Fault::Never | Fault::Hang | Fault::Late => Err(failed()),
            }),
            _ => panic!("not a call of the record port"),
        }
    }
}
