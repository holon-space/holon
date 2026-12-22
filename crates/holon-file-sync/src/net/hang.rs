//! An effect that does not come back holds back only its own
//! file. After its limit its pools come back and `Hangs` holds its file, so
//! nothing else changed the file at its late end, which counts as one in time.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use holon_net::exec::EffectRequest;

use super::EffectId;
use super::FileSync;
use super::Reached;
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
use crate::record::RecordChange;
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
        | Work::RemoveSlot(_)
        | Work::Follow(..)
        | Work::LateEdit(_) => JOB_MS,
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
            self.complete(requests, &run, Vec::new());
            self.running.insert(id, run);
        }
    }

    fn hang_rows(&mut self, run: &Running) -> Vec<Row> {
        let subject = run.subject.as_str();
        let later = self.at_ms(RETRY_MS);
        let hangs = |key: String| (HANGS, key, content([("pending", flag(true))]));
        match &*run.transition {
            LOOK | TAKE_IN | WRITE_OUT | TAKE_SLOT | GIVE_ANSWER | REMOVE_SLOT | FOLLOW => {
                let mut rows = vec![hangs(run.key.clone())];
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
                if run.transition.as_ref() == FOLLOW {
                    rows.push((
                        FOLLOW_OWED,
                        subject.to_string(),
                        content([("pending", flag(true)), ("at", later)]),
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
            other => panic!("{other} has no time limit"),
        }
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
        let other_hangs = self
            .running
            .values()
            .any(|r| r.hung && r.key == run.key && *r.transition != *SAVE_RECORDS);
        let free = |key: String| (HANGS, key, content([("pending", flag(other_hangs))]));
        let mut rows = match end {
            End::Look(disk) => {
                let mut rows = self.look_ended(&run, disk);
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
                rows.sort_by_key(|(place, _, _)| *place != UNSAVED);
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
        rows.extend(self.retry_hangs(&run, 2));
        rows.extend(super::slot_free(&run));
        self.home_waits_rise(requests);
        self.put_rows(requests, rows);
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

    /// A page without a file: `Hangs` holds only the page, so its file or its
    /// path can have another record since the write began.
    fn overtaken(&self, run: &Running, end: &JobEnd) -> bool {
        let opened = end.opened.as_ref();
        *run.transition == *WRITE_OUT
            && run.key == run.subject
            && (self.home_of(&run.subject).is_some()
                || opened.is_some_and(|r| self.has_record(&r.file))
                || opened.is_some() && matches!(end.seen, Some(DiskSeen::Gone(_))))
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
        [&self.pending, &self.saving]
            .into_iter()
            .filter_map(|saves| saves.get(file.as_str()))
            .flat_map(|save| save.changes.iter().rev())
            .find_map(|change| match change {
                RecordChange::Record(r) if r.file == *file => Some(r),
                _ => None,
            })
    }

    /// `run` is not in `running`; `others`: so many calls that hang beside it
    /// leave no place for one more. All records go to one store, so their
    /// saves count together.
    fn retry_hangs(&self, run: &Running, others: usize) -> Option<Row> {
        let together = match &*run.transition {
            SAVE_STORE | SCAN => run.subject.as_str(),
            SAVE_RECORDS => SAVES,
            _ => return None,
        };
        let hung = self
            .running
            .values()
            .filter(|r| {
                r.hung
                    && r.transition == run.transition
                    && (together == SAVES || r.subject == run.subject)
            })
            .count();
        Some((
            RETRY_HANGS,
            together.to_string(),
            content([("pending", flag(hung >= others))]),
        ))
    }

    /// The disk can have another record of this file than the memory.
    pub(super) fn save_again(&mut self, key: &str) -> Row {
        let row = self.pending_row(key, Vec::new(), None, Reached::default());
        self.pending.get_mut(key).expect("just added").again = true;
        row
    }
}
