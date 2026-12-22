//! The simulated record store: what is on its disk is what the next start
//! loads. A save is one commit.

use std::collections::BTreeSet;

use holon_file_sync::file_port::SlotName;
use holon_file_sync::record::FileRecord;
use holon_file_sync::record::Loaded;
use holon_file_sync::record::RecordChange;
use holon_file_sync::record::RecordError;
use holon_file_sync::types::ChangeNo;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::PageId;
use holon_file_sync::types::Reason;

use super::calls::Call;
use super::calls::Reply;
use super::disk::Fault;

#[derive(Debug, Clone, Default)]
pub struct SimRecords {
    pub disk: Loaded,
    /// Files whose row has only the mark: a later load leaves them out.
    pub marked_without_record: BTreeSet<FileKey>,
    pub history: Vec<(PageId, ChangeNo)>,
    pub commits: usize,
    /// The rows of these slots cannot be read from the next start on.
    pub cut_slot_rows: BTreeSet<SlotName>,
    /// Since then a start came.
    pub slot_row_lost: bool,
    /// The slots without a row for ever: nothing may remove their files.
    pub lost_slot_rows: BTreeSet<SlotName>,
    /// The damaged rows that the last start found.
    pub damaged_at_start: Vec<Reason>,
}

impl SimRecords {
    fn commit(&mut self, changes: &[RecordChange]) {
        self.commits += 1;
        for change in changes {
            let disk = &mut self.disk;
            match change {
                RecordChange::Mark { file, text } => {
                    match disk.files.iter_mut().find(|r| r.file == *file) {
                        Some(record) => record.being_taken_in = Some(*text),
                        None => {
                            self.marked_without_record.insert(file.clone());
                        }
                    }
                }
                RecordChange::Record(record) => {
                    disk.files.retain(|r| r.file != record.file);
                    disk.files.push(FileRecord::clone(record));
                    self.marked_without_record.remove(&record.file);
                }
                RecordChange::End(file) => disk.files.retain(|r| r.file != *file),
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
                RecordChange::Notes(notes) => disk.notes = notes.clone(),
                RecordChange::History { page, no } => self.history.push((page.clone(), *no)),
            }
        }
    }

    /// What a start finds. `slots_on_disk` are the files in the slot folder.
    /// Damaged notes are moved aside at the load that finds them.
    pub fn load(&mut self, slots_on_disk: &[SlotName]) -> Result<Loaded, RecordError> {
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
        let mut loaded = self.disk.clone();
        self.disk.notes_lost = None;
        self.damaged_at_start = loaded.damaged.clone();
        loaded.lost_slots = slots_on_disk
            .iter()
            .filter(|slot| !loaded.slots.iter().any(|row| row.name == **slot))
            .cloned()
            .collect();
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
