//! An effect that does not come back holds back only its own
//! file. After its limit its pools come back and `Hangs` holds its file, so
//! nothing else changed the file at its late end, which counts as one in time.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use holon_net::exec::EffectRequest;

use super::EffectId;
use super::FileSync;
use super::Pending;
use super::Row;
use super::Running;
use super::Work;
use super::def::*;
use super::ends::RETRY_MS;
use super::ms;
use super::places::*;
use super::with;
use crate::file_port::DiskSeen;
use crate::file_port::ListError;
use crate::job::End;
use crate::job::JobEnd;
use crate::record::FileRecord;
use crate::record::OpenWrite;
use crate::types::FileKey;
use crate::types::Reason;

const JOB_MS: i64 = 10_000;
const SLOW_JOB_MS: i64 = 160_000;

pub(super) fn limit_ms(work: &Work) -> i64 {
    match work {
        Work::Scan { .. } => 60_000,
        Work::SaveStore(_) | Work::SaveRecords(_) => 30_000,
        Work::Look(_)
        | Work::LookSlot { .. }
        | Work::Job(_)
        | Work::RemoveSlot(..)
        | Work::Follow(..) => JOB_MS,
    }
}

/// The kind of job that a limit is for.
pub(super) fn limit_of(transition: &Arc<str>) -> Arc<str> {
    planted_faults::fault!(
        "holon-file-sync::all-kinds-of-jobs-of-a-file-share-one-limit",
        transition.clone(),
        Arc::from("")
    )
}

pub(super) fn hang_reason(run: &Running) -> Reason {
    Reason(format!("{} hangs", run.transition))
}

/// See [`NOT_KNOWN`]. No slot has such a name.
fn hung_write(id: EffectId) -> String {
    format!("write {}", id.0)
}

impl FileSync {
    /// The deadlines of the effects that run.
    pub(super) fn limits(&self) -> Vec<i64> {
        self.running
            .values()
            .filter(|r| !r.hung)
            .map(|r| r.started + r.limit)
            .collect()
    }

    pub(super) fn hang_due(&mut self, requests: &mut Vec<EffectRequest>) {
        let now = ms(self.now.awake);
        let due: Vec<EffectId> = self
            .running
            .iter()
            .filter(|(_, r)| !r.hung && r.started + r.limit <= now)
            .map(|(id, _)| *id)
            .collect();
        for id in due {
            let mut run = self.running.remove(&id).expect("listed above");
            run.hung = true;
            run.gave_up.store(true, Ordering::SeqCst);
            // Before the end: the executor drops an output into a row that
            // moved since the effect read it.
            let mut rows = self.hang_rows(&run);
            rows.extend(self.retry_hangs(&run, 1));
            self.put_rows(requests, rows);
            // Its exchange can have landed, and nobody knows what came off.
            if matches!(&*run.transition, WRITE_OUT | GIVE_ANSWER) {
                let name = hung_write(id);
                let holder = CanHold {
                    since: run.started,
                    page: run.subject.clone(),
                    name: name.clone(),
                };
                self.not_known(requests, &name, Some(holder));
            }
            self.complete(requests, &run, Vec::new());
            self.running.insert(id, run);
            let proof = self.proof_row();
            self.put_rows(requests, proof);
        }
    }

    fn hang_rows(&mut self, run: &Running) -> Vec<Row> {
        let subject = run.subject.as_str();
        let later = self.at_ms(RETRY_MS);
        let write = *run.transition == *WRITE_OUT;
        let hangs = |key: String| {
            let row = [("pending", flag(true)), ("write", flag(write))];
            (HANGS, key, content(row))
        };
        match &*run.transition {
            LOOK | TAKE_IN | WRITE_OUT | PAGE_LOST | TAKE_SLOT | GIVE_ANSWER | REMOVE_SLOT
            | FOLLOW => {
                let mut rows = vec![hangs(run.key.clone())];
                // The hang holds the path: the page can have its file at
                // another one.
                rows.extend(planted_faults::fault!(
                    "holon-file-sync::a-write-that-hangs-at-the-old-path-of-a-page-holds-its-new-one-back",
                    None,
                    (write && run.key != subject).then(|| hangs(subject.to_string()))
                ));
                self.keep_begun(run);
                let applying = *run.applying.lock().expect("no panic holds it");
                rows.extend(
                    applying
                        .into_iter()
                        .flat_map(|text| self.in_doubt(run, text)),
                );
                if matches!(&*run.transition, LOOK | TAKE_IN) {
                    // A file that does not answer holds back no first file of a
                    // page.
                    rows.extend(self.no_home(&super::file_key(&run.key)));
                }
                if run.transition.as_ref() == LOOK {
                    rows.extend(self.first_look_done(&super::file_key(&run.key)));
                }
                rows.extend(self.slot_of_a_hung_write(run));
                if run.transition.as_ref() == FOLLOW {
                    rows.push(planted_faults::fault!(
                        "holon-file-sync::a-follow-that-hangs-is-owed-by-the-next-record-of-its-path",
                        self.follow_owed_row(&super::file_key(subject), later),
                        (
                            FOLLOW_OWED,
                            subject.to_string(),
                            content([("pending", flag(true)), ("at", later)]),
                        )
                    ));
                }
                rows
            }
            LOOK_SLOT => vec![hangs(run.key.clone())],
            SAVE_STORE => {
                let c = self
                    .token(STORE_SAVED, subject)
                    .expect("a saved doc has its row");
                if self.num_of(STORE_NOW, subject, "no") > Some(num(&field(&c, "no")))
                    || field(&c, "asked") != field(&c, "answered")
                {
                    self.told
                        .store_not_saved
                        .insert(subject.to_string(), hang_reason(run));
                }
                vec![(STORE_SAVED, subject.to_string(), with(c, [("at", later)]))]
            }
            SAVE_RECORDS if run.counted => Vec::new(),
            SAVE_RECORDS => {
                self.told
                    .record_not_saved
                    .insert(subject.to_string(), hang_reason(run));
                let c = self.token(UNSAVED, subject).expect("a save has its row");
                vec![(
                    UNSAVED,
                    subject.to_string(),
                    with(c, [("pending", flag(true)), ("at", later)]),
                )]
            }
            SCAN => {
                self.told.scan_failed = Some(hang_reason(run));
                // A late listing beside this one can have planned the next one.
                let planned = self.token(NEXT_SCAN, VAULT).is_some();
                Vec::from_iter(
                    (!planned).then(|| (NEXT_SCAN, VAULT.to_string(), content([("at", later)]))),
                )
            }
            PROVE_SCAN => {
                self.told.scan_failed = Some(hang_reason(run));
                // The read of one file can hang in it. A listing of names finds
                // this file, and the look at it hangs before the next proof.
                let names = (SCAN_OWED, VAULT.to_string(), super::Content::new());
                planted_faults::fault!(
                    "holon-file-sync::a-file-whose-read-hangs-holds-each-listing",
                    Vec::from_iter(self.owe_proof(JOB_MS + RETRY_MS).into_iter().chain([names])),
                    Vec::from_iter(self.owe_proof(RETRY_MS))
                )
            }
            other => panic!("{other} has no time limit"),
        }
    }

    /// Nobody told what came off, but its text can be in the slot already.
    fn slot_of_a_hung_write(&mut self, run: &Running) -> Vec<Row> {
        let opened = run.opened.lock().expect("no panic holds it").clone();
        let row =
            opened.and_then(|record| super::row_of_open_write(&record, self.now, self.format));
        let Some(row) = planted_faults::fault!(
            "holon-file-sync::a-text-that-came-off-in-a-write-that-hangs-is-not-looked-at",
            row,
            None
        ) else {
            return Vec::new();
        };
        self.slot_in(row.clone());
        let mut rows = self.slot_rows(&row, None);
        for (place, _, c) in &mut rows {
            // Only its hash tells the text of a person from the one of Holon.
            if *place == SLOT {
                *c = with(c.clone(), [("look_text", flag(true))]);
            }
        }
        rows
    }

    /// The write that hangs and has this slot.
    pub(super) fn hung_write_into(&self, slot: &str) -> Option<OpenWrite> {
        self.running
            .values()
            .filter(|run| run.hung)
            .find_map(|run| {
                let opened = run.opened.lock().expect("no panic holds it");
                let write = opened.as_ref()?.open_write.as_ref()?;
                (write.slot.0 == slot).then(|| write.clone())
            })
    }

    /// The end of an effect after its time limit.
    pub(super) fn late_end(
        &mut self,
        id: EffectId,
        run: Running,
        end: End,
        requests: &mut Vec<EffectRequest>,
    ) {
        let subject = run.subject.as_str();
        // A save of the records has the key of its file, but holds back no job.
        let others = (self.running.values())
            .filter(|r| r.hung && r.key == run.key && *r.transition != *SAVE_RECORDS);
        let others: Vec<bool> = others.map(|r| *r.transition == *WRITE_OUT).collect();
        let free = |key: String| {
            let pending = flag(!others.is_empty());
            let write = flag(others.contains(&true));
            (
                HANGS,
                key,
                content([("pending", pending), ("write", write)]),
            )
        };
        let mut end = end;
        let texts = match &mut end {
            End::Scan(Ok(listing)) => {
                let mut texts = std::mem::take(&mut listing.went);
                texts.extend(std::mem::take(&mut listing.texts));
                texts
            }
            _ => Vec::new(),
        };
        let mut rows = match end {
            End::Look { disk, names, .. } => {
                let mut rows = self.look_ended(&run, disk, names);
                rows.push(free(subject.to_string()));
                rows
            }
            End::Job(mut job) => {
                let key = run.key.clone();
                let concludes = planted_faults::fault!(
                    "holon-file-sync::the-conclusion-of-a-late-job-is-dropped",
                    !self.overtaken(&run, &job),
                    false
                );
                let mut rows = self.unhang_mark(&run);
                rows.extend(if concludes {
                    self.job_ended(&run, *job)
                } else {
                    self.job_concludes_nothing(&run, &mut job)
                });
                // Its pool is back, and `Hangs` of a first write does not hold
                // the new file: only `Unsaved` keeps a job from starting here.
                // A new proof is owed before a row lets a page go on the old
                // one.
                let owes_proof = |place: &str| {
                    planted_faults::fault!(
                        "holon-file-sync::a-late-end-lets-a-page-go-before-it-owes-a-listing",
                        matches!(place, LAST_LEFT | PROOF_OWED),
                        false
                    )
                };
                rows.sort_by_key(|(place, _, _)| *place != UNSAVED && !owes_proof(place));
                rows.push(free(key));
                rows
            }
            End::RemoveSlot(slot_end) => {
                let mut rows = self.slot_removed(subject, slot_end);
                rows.push(free(run.key.clone()));
                rows
            }
            End::Follow(followed) => {
                let counts = planted_faults::fault!(
                    "holon-file-sync::a-late-good-follow-does-not-count",
                    true,
                    false
                );
                let mut rows = match followed {
                    Ok(()) if counts => self.followed(&run, Ok(())),
                    Ok(()) => Vec::new(),
                    Err(_) if run.overtaken => Vec::new(),
                    Err(reason) => {
                        self.told
                            .follow_failed
                            .insert(super::file_key(subject), reason);
                        Vec::new()
                    }
                };
                rows.push(free(run.key.clone()));
                rows
            }
            End::LookSlot(seen) => {
                let mut rows = self.slot_seen(subject, seen);
                rows.push(free(run.key.clone()));
                rows
            }
            End::SlotText(disk) => {
                let mut rows = self.slot_text(subject, disk);
                rows.push(free(run.key.clone()));
                rows
            }
            End::SaveStore(saved) => self.store_saved(&run, saved),
            End::SaveRecords(saved) => self.records_saved(id, &run, saved.map_err(|e| e.0)),
            End::Scan(Ok(listing))
                if !run.overtaken
                    && planted_faults::fault!(
                        "holon-file-sync::a-late-good-listing-does-not-count",
                        true,
                        false
                    ) =>
            {
                self.scan_ended(id, &run, Ok(listing))
            }
            End::Scan(Err(ListError::Unreadable(reason))) if self.told.vault_not_there => {
                self.vault_unreadable(&run, reason);
                Vec::new()
            }
            End::Scan(_) => Vec::new(),
        };
        for (file, disk) in &texts {
            rows.extend(self.listing_read_late(&run, file, disk));
        }
        rows.extend(self.retry_hangs(&run, 2));
        rows.extend(super::slot_free(&run));
        self.home_waits_rise(requests);
        self.put_rows(requests, rows);
        self.not_known(requests, &hung_write(id), None);
        self.next_limit(&run);
    }

    /// A job gets twice the time of the last one of its kind, else a slow disk
    /// stops each try.
    pub(super) fn next_limit(&mut self, run: &Running) {
        if !matches!(run.work, Work::Job(_)) {
            return;
        }
        // The first write of a page can have given it a file.
        let home = planted_faults::fault!(
            "holon-file-sync::a-first-write-that-came-back-late-gives-its-file-no-more-time",
            (*run.transition == *WRITE_OUT)
                .then(|| self.home_of(&run.subject))
                .flatten(),
            None
        );
        let took = ms(self.now.awake) - run.started;
        let limit = planted_faults::fault!(
            "holon-file-sync::a-job-that-came-back-late-gets-no-more-time",
            (2 * took).clamp(JOB_MS, SLOW_JOB_MS),
            JOB_MS
        );
        let of = (
            home.unwrap_or_else(|| run.key.clone()),
            limit_of(&run.transition),
        );
        let before = self.slow.get(&of).copied().unwrap_or(JOB_MS);
        let limit = planted_faults::fault!(
            "holon-file-sync::a-job-that-ends-in-time-keeps-its-longer-limit",
            limit,
            limit.max(before)
        );
        self.slow.insert(of, limit);
    }

    /// `Hangs` holds only the page or its file, so the path can have the record
    /// of another page since the write began.
    fn overtaken(&self, run: &Running, end: &JobEnd) -> bool {
        let opened = end.opened.as_ref();
        if self.other_page_has_file(run)
            || self.page_moved(run)
            || self.page_got_another_file(run, end)
        {
            return true;
        }
        run.first_write()
            && (self.home_of(&run.subject).is_some()
                || opened.is_some_and(|r| self.has_record(&r.file))
                || opened.is_some() && matches!(end.seen, Some(DiskSeen::Gone(_))))
    }

    /// The file went while its write hung, and another page took its path. A
    /// page that lost this path before has its own row for that.
    pub(super) fn other_page_has_file(&self, run: &Running) -> bool {
        planted_faults::fault!(
            "holon-file-sync::a-removal-that-ends-late-takes-the-record-of-the-next-file",
            matches!(&*run.transition, WRITE_OUT | PAGE_LOST)
                && run.key != run.subject
                && self
                    .records
                    .get(&super::file_key(&run.key))
                    .is_some_and(|r| r.page.as_str() != run.subject)
                && !self.goes_at(&run.subject, &run.key),
            false
        )
    }

    fn goes_at(&self, page: &str, path: &str) -> bool {
        let row = self.no_file.get(&super::page_id(page));
        row.and_then(super::going)
            .is_some_and(|at| at.as_str() == path)
    }

    /// Also a record whose save did not end yet.
    pub(super) fn has_record(&self, file: &FileKey) -> bool {
        self.records.contains_key(file)
            || planted_faults::fault!(
                "holon-file-sync::a-late-first-write-ends-a-record-whose-save-runs",
                self.unsaved_record(file).is_some(),
                false
            )
    }

    /// The newest record of this file whose save did not end yet.
    pub(super) fn unsaved_record(&self, file: &FileKey) -> Option<&Arc<FileRecord>> {
        let saves = [&self.saving, &self.pending].into_iter();
        let saves = saves.flat_map(|saves| saves.values());
        let of_file = saves.filter(|save| save.of.contains(file.as_str()));
        super::newest_record(of_file.flat_map(|save| &save.changes), file)
    }

    /// `run` is not in `running`; `others`: so many calls that hang beside it
    /// leave no place for one more. All records go to one store, so their
    /// saves count together.
    fn retry_hangs(&self, run: &Running, others: usize) -> Option<Row> {
        let together = match &*run.transition {
            SAVE_STORE | SCAN | PROVE_SCAN => run.subject.as_str(),
            SAVE_RECORDS => SAVES,
            _ => return None,
        };
        let lists = |r: &Running| matches!(r.work, Work::Scan { .. });
        let hung = self
            .running
            .values()
            .filter(|r| {
                r.hung
                    && (r.transition == run.transition || lists(r) && lists(run))
                    && (together == SAVES || r.subject == run.subject)
            })
            .count();
        Some((
            RETRY_HANGS,
            together.to_string(),
            content([("pending", flag(hung >= others))]),
        ))
    }

    /// A job of the file saves its open write itself, and the memory gets that
    /// only at its end: until then no save can hold the record of the memory.
    pub(super) fn job_runs(&self, key: &str) -> bool {
        self.running
            .values()
            .any(|r| matches!(r.work, Work::Job(_)) && r.key == key)
    }

    /// The disk can have another record of this file than the memory.
    pub(super) fn save_again(&mut self, key: &str) -> Vec<Row> {
        if planted_faults::fault!(
            "holon-file-sync::a-record-is-saved-again-beside-a-job-that-saved-a-newer-one",
            self.job_runs(key),
            false
        ) {
            self.saved_again_later.insert(super::file_key(key));
            return Vec::new();
        }
        self.saved_again_later.remove(&super::file_key(key));
        let again = Pending {
            again: BTreeSet::from([key.to_string()]),
            ..Default::default()
        };
        self.pending_rows(key, again)
    }
}
