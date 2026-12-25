//! What the shell asks between events: when to come back, whether all is
//! done, and what the user is told.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::time::Duration;

use holon_net::exec::Content;

use super::FileSync;
use super::Running;
use super::def::PROVE_SCAN;
use super::def::SLOT_TOLD_MS;
use super::def::TAKE_IN;
use super::def::TAKE_SLOT;
use super::def::loss_look;
use super::going;
use super::hang::hang_reason;
use super::ms;
use super::note_told;
use super::places::*;
use crate::decide::Asked;
use crate::decide::Job;
use crate::decide::new_text;
use crate::file_port::FileChange;
use crate::file_port::SlotName;
use crate::net::Work;
use crate::notice::About;
use crate::notice::Choice;
use crate::notice::Notice;
use crate::notice::Question;
use crate::notice::Versions;
use crate::notice::What;
use crate::record::Cause;
use crate::record::FileRecord;
use crate::record::NoFile;
use crate::record::WhyNoFile;
use crate::types::FileKey;
use crate::types::PageId;
use crate::types::Phase;
use crate::types::TextHash;

impl FileSync {
    pub(super) fn subjects(&self, place: &str) -> Vec<String> {
        self.exec
            .tokens()
            .subjects(place)
            .into_iter()
            .map(|s| s.as_str().to_string())
            .collect()
    }

    fn field_of(&self, place: &str, subject: &str, name: &str) -> String {
        self.text_of(place, subject, name)
            .unwrap_or_else(|| panic!("{place}({subject}) has no {name}"))
    }

    /// When the next [`crate::Event::Due`] must come, on the awake clock.
    pub fn next_due(&self) -> Option<Duration> {
        let lost_slots = (!self.told.lost_slots.is_empty())
            .then(|| self.lost_slots_told_at())
            .filter(|at| *at > ms(self.now.awake));
        self.times
            .first()
            .map(|(at, _)| *at)
            .into_iter()
            .chain(self.limits())
            .chain(lost_slots)
            .min()
            .map(|at| Duration::from_millis(u64::try_from(at).expect("a time after the start")))
    }

    /// See [`Self::not_at_rest`].
    pub fn at_rest(&self) -> bool {
        self.not_at_rest().is_none()
    }

    /// The first thing that is not done yet, for a log. `None`: no job runs or
    /// can start, and nothing is owed. The slow listing and the looks at files
    /// that came off do not count. After [`crate::Event::Stop`]: nothing that
    /// is still owed can land in this run.
    pub fn not_at_rest(&self) -> Option<String> {
        let stopping = self.field_of(PHASE, VAULT, "phase") == "stopping";
        if let Some(run) = self
            .running
            .values()
            .find(|r| !matches!(r.work, Work::Scan { .. } | Work::LookSlot { .. }))
        {
            let hangs = if run.hung { "hangs" } else { "runs" };
            return Some(format!("{} of {} {hangs}", run.transition, run.subject));
        }
        let proves = |r: &Running| *r.transition == *PROVE_SCAN;
        let proof_owed = self
            .text_of(PROOF_OWED, VAULT, "at")
            .is_some_and(|at| !at.is_empty());
        if !stopping
            && planted_faults::fault!(
                "holon-file-sync::the-core-rests-before-it-knows-if-a-file-went-for-good",
                proof_owed || self.running.values().any(proves),
                false
            )
        {
            return Some("a listing must prove which files are gone".into());
        }
        if let Some(key) = self.pending.keys().chain(self.saving.keys()).next() {
            return Some(format!("the record of {key:?} is not saved"));
        }
        if let Some(doc) = self.subjects(STORE_SAVED).iter().find(|doc| {
            self.num_of(STORE_SAVED, doc, "no") < self.num_of(STORE_NOW, doc, "no")
                || self.num_of(STORE_SAVED, doc, "answered")
                    < self.num_of(STORE_SAVED, doc, "asked")
        }) {
            return Some(format!("the store document {doc} is not saved"));
        }
        for place in [ANSWER, FOLLOW_OWED] {
            // The next start asks again.
            if stopping && place == ANSWER {
                continue;
            }
            if let Some(file) = self
                .subjects(place)
                .iter()
                .find(|s| self.field_of(place, s, "pending") == "1")
            {
                return Some(format!("{place} of {file} is not carried out"));
            }
        }
        if let Some(why) = self
            .records
            .keys()
            .find_map(|file| self.record_moves(file, stopping))
        {
            return Some(why);
        }
        if !stopping
            && let Some(file) = self.subjects(LISTED).iter().find(|file| {
                !self.records.contains_key(&super::file_key(file)) && self.new_text_waits(file)
            })
        {
            return Some(format!("{file} is not taken in yet"));
        }
        // Only a look or a take-in can end this wait, and no take-in starts
        // after a stop.
        let no_first_files = stopping
            && (self.text_of(LEFT, VAULT, "n").as_deref() != Some("0")
                || self.text_of(HOME_WAITS, VAULT, "pending").as_deref() == Some("1"));
        if let Some(page) = self.subjects(PAGE_NOW).iter().find(|page| {
            !no_first_files
                && self.home_of(page).is_none()
                && !self.no_file.contains_key(&super::page_id(page))
                && self.text_of(PAGE_NOW, page, "no").as_deref() != Some(NO_PAGE)
                && !(self.page_waits(page, "")
                    && (stopping
                        || planted_faults::fault!(
                            "holon-file-sync::the-core-rests-while-a-page-without-a-file-waits-for-a-listing",
                            !self.homeless.contains_key(page.as_str()),
                            true
                        )))
        }) {
            return Some(format!("the page {page} has no file yet"));
        }
        if stopping {
            return None;
        }
        if let Some(why) = self.no_file.values().find_map(|row| self.page_moves(row)) {
            return Some(why);
        }
        for place in [FILE_HINT, LOOK_AGAIN, SETTLES] {
            if let Some(file) = self.subjects(place).first() {
                return Some(format!("{place} of {file} waits for its look"));
            }
        }
        if let Some(slot) = self.subjects(SLOT).iter().find(|slot| {
            let seen = self.field_of(SLOT, slot, "seen");
            self.field_of(SLOT, slot, "removed") == "0"
                && seen != SECOND_NAME
                && (seen != self.field_of(SLOT, slot, "decided") || self.compare_owed(slot))
                && !self.slot_waits_for_repair(slot)
        }) {
            return Some(format!(
                "the slot {slot} shows {}, and no job took it in or compared it",
                self.field_of(SLOT, slot, "seen")
            ));
        }
        if let Some(slot) = self
            .slots
            .keys()
            .find(|slot| self.told.failed.contains_key(&slot.0))
        {
            return Some(format!("the slot {} is not removed", slot.0));
        }
        if self.told.vault_not_there || self.told.scan_failed.is_some() {
            return Some("the vault waits for a good listing".into());
        }
        self.scan_asked.map(|_| "a listing is owed".to_string())
    }

    /// Nothing more can happen for the page before it or its file changes.
    fn page_waits(&self, page: &str, file: &str) -> bool {
        self.token(WAITED_PAGE, page).is_some_and(|c| {
            field(&c, "until").is_empty()
                && field(&c, "file") == file
                && Some(field(&c, "page_no")) == self.text_of(PAGE_NOW, page, "no")
                && self
                    .text_of(ON_DISK, file, "look")
                    .is_none_or(|look| look == field(&c, "look"))
        })
    }

    /// A take-in of this text ended at a damaged page that did not change
    /// since.
    fn damage_waits(&self, subject: &str, look: &str) -> bool {
        self.token(WAITED_FILE, subject).is_some_and(|c| {
            let no = self
                .text_of(PAGE_NOW, &field(&c, "damaged"), "no")
                .filter(|no| no != NO_PAGE);
            field(&c, "until").is_empty()
                && field(&c, "look") == look
                && field(&c, "damaged_no") == no.unwrap_or_else(|| "0".into())
        })
    }

    /// The highest folder without a file of a page, for each page that went with
    /// its file, with these pages.
    fn emptied_folders(&self) -> BTreeMap<&str, Vec<&PageId>> {
        fn folders(file: &FileKey) -> impl Iterator<Item = &str> {
            let path = file.as_str();
            path.match_indices('/').map(move |(end, _)| &path[..end])
        }
        let mut out = BTreeMap::<_, Vec<_>>::new();
        if self.told.went_pages.is_empty() {
            return out;
        }
        let going = self.no_file.values().filter_map(|row| match &row.why {
            WhyNoFile::Going { at } => Some(at),
            _ => None,
        });
        let there = self.records.keys().chain(going);
        let with_files: BTreeSet<&str> = there.flat_map(folders).collect();
        for (page, at) in &self.told.went_pages {
            if let Some(folder) = folders(at).find(|folder| !with_files.contains(folder)) {
                out.entry(folder).or_default().push(page);
            }
        }
        out
    }

    /// The user read that so many pages went with the folder. When more went
    /// since, the notice stands.
    pub(super) fn close_emptied_folder(&mut self, folder: &FileKey, pages: usize) {
        let emptied = self.emptied_folders();
        let went = emptied.get(folder.as_str()).filter(|went| {
            planted_faults::fault!(
                "holon-file-sync::a-close-ends-a-folder-notice-that-grew",
                went.len() == pages,
                true
            )
        });
        let went: Vec<PageId> = went.into_iter().flatten().copied().cloned().collect();
        for page in went {
            self.told.went_pages.remove(&page);
        }
    }

    /// The file of the page is there, and nothing is owed for it. A file that
    /// still has to go with its deleted page has its removal owed.
    pub(super) fn rests_with_its_file(&self, page: &PageId) -> bool {
        self.home_of(page.as_str()).is_some_and(|home| {
            // A file that only names the page can still be refused.
            (self.text_of(RECORD, &home, "base")).is_some_and(|base| base != "none")
                && self.text_of(ON_DISK, &home, "seen").as_deref() != Some("gone")
                && self.record_rests(&super::file_key(&home))
        })
    }

    /// A listing can find the copy of such a job before the job says why it
    /// made it.
    pub(super) fn first_look_runs(&self) -> bool {
        planted_faults::fault!(
            "holon-file-sync::a-copy-of-a-start-is-told-before-its-job-ends",
            self.running.values().any(|run| {
                matches!(&run.work, Work::Job(Job::WriteOut(page) | Job::PageLost(page))
                    if !run.hung && self.not_compared.contains(page))
            }),
            false
        )
    }

    /// The file shows a text that a take-in can read.
    fn new_text_waits(&self, file: &str) -> bool {
        self.text_of(ON_DISK, file, "seen")
            .is_some_and(|seen| seen.starts_with("t:") || seen.starts_with("cut:"))
            && !self.damage_waits(file, &self.field_of(ON_DISK, file, "look"))
    }

    /// The text in the slot can be taken in only after its page is repaired.
    fn slot_waits_for_repair(&self, slot: &str) -> bool {
        planted_faults::fault!(
            "holon-file-sync::the-core-rests-while-a-text-in-a-slot-can-be-taken-in",
            self.damage_waits(slot, &self.field_of(SLOT, slot, "seen")),
            true
        )
    }

    /// The take-in found no file and nothing to decide, and neither the file
    /// nor the page changed since.
    fn absence_waits(&self, file: &str, page_no: i64) -> bool {
        self.token(WAITED_FILE, file).is_some_and(|c| {
            field(&c, "until").is_empty()
                && field(&c, "damaged").is_empty()
                && field(&c, "look") == self.field_of(ON_DISK, file, "look")
                && num(&field(&c, "page_no")) == page_no
        })
    }

    /// What the job of a page without a file still has to do.
    pub(super) fn page_moves(&self, row: &NoFile) -> Option<String> {
        let page = row.page.as_str();
        if self.home_of(page).is_some() {
            return None;
        }
        let at = going(row).map_or("", |at| at.as_str());
        let owed = !at.is_empty() && !self.loss_waits(&row.page, at);
        planted_faults::fault!(
            "holon-file-sync::the-core-rests-before-a-page-left-the-store",
            owed || self.loss_fails(&row.page, at, self.num_of_page(page)),
            false
        )
        .then(|| format!("nothing is decided yet about {page}, which has no file"))
    }

    /// Only the user or a program can end this wait, and each has its notice.
    fn loss_waits(&self, page: &PageId, at: &str) -> bool {
        self.loss_needs_a_repair(page, at)
            || self.files_before_loss(page, at).next().is_some()
            || self.waiting_slots(page).next().is_some()
    }

    /// The wait of the job that decides about the page. `at`: the file that
    /// went, empty when the job only looks at the row.
    fn loss_wait(&self, page: &str, at: &str) -> Option<Content> {
        self.token(WAITED_LOST, page).filter(|c| {
            planted_faults::fault!(
                "holon-file-sync::a-page-that-goes-is-told-for-the-older-wait-of-its-row",
                field(c, "look") == loss_look(at),
                true
            )
        })
    }

    fn loss_needs_a_repair(&self, page: &PageId, at: &str) -> bool {
        let folder_closed = self.text_of(PROOF_OWED, VAULT, "at").as_deref() == Some("");
        let page = page.as_str();
        let damaged = || {
            self.loss_wait(page, at).is_some_and(|c| {
                field(&c, "until").is_empty()
                    && num(&field(&c, "page_no")) == self.num_of_page(page)
            })
        };
        folder_closed || !self.placeholders.is_empty() || damaged()
    }

    /// The files that can be the file of the page: each that names it, and a
    /// text without a page at the old path.
    fn files_before_loss<'a>(
        &'a self,
        page: &PageId,
        at: &'a str,
    ) -> impl Iterator<Item = &'a str> {
        let seen = self.text_of(ON_DISK, at, "seen");
        let taken = seen.is_some_and(|seen| seen != "gone")
            && self.field_of(ON_DISK, at, "page").is_empty();
        let named = self.shown.get(page).into_iter().flatten();
        named.map(|file| file.as_str()).chain(taken.then_some(at))
    }

    fn waiting_slots(&self, page: &PageId) -> impl Iterator<Item = &crate::record::SlotRow> {
        let slots = self.slots_of.get(page).into_iter().flatten();
        slots.map(|slot| &self.slots[slot]).filter(|row| {
            let field = |name| self.field_of(SLOT, &row.name.0, name);
            field("removed") == "0" && field("seen") != field("decided")
        })
    }

    /// The page does not go its normal way out of the store: its job failed or
    /// hangs, or a named cause lets it not start.
    fn loss_is_held(&self, page: &PageId, at: &str) -> bool {
        let file_is_held = |file: &str| {
            let look = self.text_of(ON_DISK, file, "look");
            self.work_is_held(file)
                || self.told.unreadable.contains_key(&super::file_key(file))
                || (self.records.get(&super::file_key(file)))
                    .is_some_and(|record| record.refusal.is_some())
                || look.is_some() && look == self.text_of(WAITED_FILE, file, "look")
        };
        let slot_is_held = |row: &crate::record::SlotRow| {
            self.slot_is_held(row)
                || self.work_is_held(&row.name.0)
                || self.told.slot_unreadable.contains_key(&row.name)
                || self.field_of(SLOT, &row.name.0, "seen") == SECOND_NAME
        };
        self.loss_needs_a_repair(page, at)
            || self.told.scan_failed.is_some()
            || self.loss_fails(page, at, self.num_of_page(page.as_str()))
            || [page.as_str(), at]
                .into_iter()
                .any(|key| self.work_is_held(key))
            || self.files_before_loss(page, at).any(file_is_held)
            || self.waiting_slots(page).any(slot_is_held)
    }

    /// The job of a page that lost its file failed and starts again. `at`: the
    /// file, empty when the job only ends a row.
    fn loss_fails(&self, page: &PageId, at: &str, page_no: i64) -> bool {
        let waits = planted_faults::fault!(
            "holon-file-sync::the-core-never-rests-while-a-page-waits-after-a-job-that-decided-nothing",
            !at.is_empty() && self.loss_waits(page, at),
            false
        );
        !waits
            && self.loss_wait(page.as_str(), at).is_some_and(|c| {
                !field(&c, "until").is_empty() && num(&field(&c, "page_no")) == page_no
            })
    }

    fn follow_done(&self, record: &FileRecord) -> bool {
        planted_faults::fault!(
            "holon-file-sync::a-follow-that-fails-is-told-to-nobody",
            record.owes.is_empty(),
            true
        )
    }

    pub(super) fn record_rests(&self, file: &FileKey) -> bool {
        self.record_moves(file, false).is_none()
    }

    fn compare_owed(&self, slot: &str) -> bool {
        planted_faults::fault!(
            "holon-file-sync::the-net-rests-before-a-slot-is-compared-with-the-store-of-now",
            self.field_of(SLOT, slot, "compare") == "1",
            false
        )
    }

    /// Why a job of this record can still start.
    fn record_moves(&self, file: &FileKey, stopping: bool) -> Option<String> {
        let f = file.as_str();
        let r = |name| self.field_of(RECORD, f, name);
        let Some(seen) = self.text_of(ON_DISK, f, "seen") else {
            return (!stopping).then(|| format!("{f} had no look yet"));
        };
        if !stopping
            && wait_ended(|place, s, name| self.text_of(place, s, name), f)
            && !self.damage_waits(f, &self.field_of(ON_DISK, f, "look"))
        {
            return Some(format!("{f} waited for a row that changed"));
        }
        let refused = r("refused_saw");
        if seen == "gone"
            && !stopping
            && !refused.is_empty()
            && r("base") == "none"
            && r("open") == "0"
            // A closed folder has its own notice.
            && self.text_of(PROOF_OWED, VAULT, "at").as_deref() != Some("")
        {
            return Some(format!("{f} went, and its refusal stays"));
        }
        // A record that only remembers a refusal names no page.
        let page_no = self
            .text_of(PAGE_NOW, &r("page"), "no")
            .filter(|no| no != NO_PAGE);
        let page_no = page_no.map(|no| num(&no));
        let refused_text = !refused.is_empty()
            && shows_refused(&refused, &seen)
            && num(&r("refused_page")) >= page_no.unwrap_or(0);
        let Some(page_no) = page_no else {
            return (!(stopping || refused_text || seen == "gone"))
                .then(|| format!("{f} shows another text than the refused one"));
        };
        let at_base = at_base(&seen, &r("base"));
        // A refused copy of the file of the page gets no write.
        let copy = r("base") == "none" && self.home_of(&r("page")).is_some_and(|home| home != f);
        let synced = pages_synced(|place, s, name| self.text_of(place, s, name), f);
        let page_refused = num(&r("refused_page")) >= page_no
            && refusal_counts(&refused, &seen)
            && !path_wait_ended(&synced);
        let written = num(&r("taken")) >= page_no && synced.is_empty()
            || page_refused
            || copy
            || self.page_waits(&r("page"), f)
                && self.text_of(WAITED_PAGE, &r("page"), "synced") == Some(synced);
        let open = r("open") == "1";
        let closed = !open && r("marked") == "0";
        let not_written = || {
            format!(
                "{f} lacks change {page_no} of its page, it has {}",
                r("taken")
            )
        };
        // The write that makes an absent file again.
        if open && seen == "gone" {
            return (!written).then(not_written);
        }
        if closed && at_base && !written {
            return (!stopping || self.token(SETTLES, f).is_none()).then(not_written);
        }
        if seen == "gone" && !stopping && self.loss_fails(&super::page_id(&r("page")), f, page_no) {
            return Some(format!("nothing is decided yet about {f}, which is gone"));
        }
        let slots = self.slots_of.get(&super::page_id(&r("page")));
        let slot_waits = || {
            slots
                .into_iter()
                .flatten()
                .any(|s| self.slot_waits_for_repair(&s.0))
        };
        if seen == "gone" && (self.absence_waits(f, page_no) || slot_waits()) {
            return None;
        }
        if stopping || refused_text || self.damage_waits(f, &self.field_of(ON_DISK, f, "look")) {
            return None;
        }
        if !closed {
            return Some(format!(
                "{f} has open = {}, marked = {}",
                r("open"),
                r("marked")
            ));
        }
        (!at_base).then(|| format!("{f} shows {seen}, its last sync is {}", r("base")))
    }

    /// The call holds back nothing that is still there. A file with a record
    /// waits for the end of the call also when it went: its page does. So does
    /// a text that was read there.
    fn subject_went(&self, run: &Running) -> bool {
        match &run.work {
            Work::Look(_) | Work::Job(_) => planted_faults::fault!(
                "holon-file-sync::a-call-that-hangs-is-told-after-its-file-went",
                self.file_went(&super::file_key(&run.key)),
                false
            ) && planted_faults::fault!(
                "holon-file-sync::a-text-that-was-read-waits-for-a-hang-that-is-not-told",
                !self.texts_read.contains_key(&super::file_key(&run.key)),
                true
            ),
            _ => false,
        }
    }

    /// A take-in can hang at the file that a line went to, after its own file
    /// went: then only the page still waits.
    fn about_hung(&self, run: &Running) -> About {
        let file = super::file_key(&run.key);
        match self.records.get(&file) {
            Some(record)
                if *run.transition == *TAKE_IN
                    && planted_faults::fault!(
                        "holon-file-sync::a-take-in-that-hangs-is-told-at-the-path-of-a-file-that-went",
                        self.told.went.contains(&file),
                        false
                    ) =>
            {
                About::Page(record.page.clone())
            }
            _ => super::about_of(run),
        }
    }

    fn file_went(&self, file: &FileKey) -> bool {
        !self.records.contains_key(file) && self.told.went.contains(file)
    }

    fn about_slot(&self, slot: &SlotName) -> About {
        self.slots
            .get(slot)
            .map_or(About::Vault, |row| About::Page(row.page.clone()))
    }

    /// The text in the slot does not go its normal way into the store: a job
    /// ended without it, or a fault holds its take-in back.
    fn slot_is_held(&self, row: &crate::record::SlotRow) -> bool {
        // A later save of the page waits for the earlier one.
        let ended_without = self.slots_of[&row.page].iter().any(|slot| {
            self.text_of(WAITED_FILE, &slot.0, "look")
                .is_some_and(|look| {
                    look == self.field_of(SLOT, &slot.0, "seen")
                        && look != self.field_of(SLOT, &slot.0, "decided")
                })
        });
        ended_without || self.work_is_held(self.file_of_slot(row).as_str())
    }

    /// A text in the slot that is not stored has its notice: something holds
    /// it, or its time is over. A take-in that began before that time can
    /// still store it.
    pub(super) fn slot_is_told(&self, slot: &str) -> bool {
        let tell_at = num(&self.field_of(SLOT, slot, "tell_at"));
        let waits_long = tell_at <= ms(self.now.awake)
            && !self.running.values().any(|run| {
                *run.transition == *TAKE_SLOT
                    && run.subject == slot
                    && !run.hung
                    && run.started <= tell_at
            })
            && planted_faults::fault!(
                "holon-file-sync::a-slot-text-that-the-store-has-is-told-until-its-row-is-saved",
                !self.is_stored_but_unsaved(slot),
                true
            );
        self.slot_is_held(&self.slots[&SlotName(slot.to_string())])
            || planted_faults::fault!(
                "holon-file-sync::a-text-in-a-slot-is-told-only-when-a-job-ended-without-it",
                waits_long,
                false
            )
    }

    /// Before the exchange lands, the slot holds the text that Holon writes.
    fn is_own_text(&self, slot: &str, seen: &str) -> bool {
        let write = self.hung_write_into(slot);
        (write.as_ref().and_then(new_text))
            .is_some_and(|text| seen.ends_with(&format!("|{}", hex(&TextHash::of(text)))))
    }

    /// The take-in of the text that the slot shows ended, and its row waits for
    /// a save.
    fn is_stored_but_unsaved(&self, slot: &str) -> bool {
        let stamp = |text: &str| text.split('|').next().map(str::to_string);
        let seen = self.field_of(SLOT, slot, "seen");
        self.unsaved_slots()
            .any(|row| row.name.0 == slot && stamp(&super::decided(row)) == stamp(&seen))
    }

    /// When the slots without a row are told although a take-in could still
    /// find their text.
    fn lost_slots_told_at(&self) -> i64 {
        self.started + SLOT_TOLD_MS
    }

    /// A fault holds back each job of this file, slot or page without a file.
    fn work_is_held(&self, key: &str) -> bool {
        let pending = |place| self.text_of(place, key, "pending").as_deref() == Some("1");
        let save_fails =
            !self.told.record_not_saved.is_empty() || !self.told.store_not_saved.is_empty();
        self.told.vault_not_there
            || pending(HANGS)
            || pending(UNSAVED) && save_fails
            || self.told.failed.contains_key(key)
            || self
                .told
                .follow_failed
                .keys()
                .any(|file| file.as_str() == key)
    }

    /// Holon can have taken a file off itself: the text of a slot tells it, and
    /// a call reads it soon.
    fn a_slot_is_read_soon(&self) -> bool {
        self.slots.values().filter(|row| row.read.is_none()).any(|row| {
            let slot = row.name.0.as_str();
            let of = |name| self.text_of(SLOT, slot, name);
            let hangs = |key| self.text_of(HANGS, key, "pending").as_deref() == Some("1");
            let news = of("seen").is_some_and(|seen| {
                seen == "unlooked" || !no_text(&seen) && of("decided") != Some(seen)
            });
            let refused = self.text_of(WAITED_FILE, slot, "until").as_deref() == Some("");
            news && !refused && !hangs(slot) && !hangs(row.file.as_str())
        })
    }

    /// The page that has the path which this file waits for. No job of the
    /// waiting file runs when another file comes to that path.
    fn page_at_free_path(&self, record: &FileRecord) -> Option<&PageId> {
        let path = record.waits.iter().find_map(|wait| match &wait.row {
            crate::record::Row::FreePath(path) => Some(path),
            _ => None,
        })?;
        self.records.get(path).map(|there| &there.page)
    }

    pub fn notices(&self) -> Vec<Notice> {
        let mut out = Vec::new();
        let mut tell = |about, what| {
            out.push(Notice {
                about,
                what,
                question: None,
            })
        };
        if self.told.vault_not_there {
            tell(About::Vault, What::VaultNotThere);
        }
        let files: BTreeSet<FileKey> = (self.gone_together.pages.values().cloned()).collect();
        let together = planted_faults::fault!(
            "holon-file-sync::files-that-went-together-are-told-to-nobody",
            !files.is_empty(),
            false
        );
        let waits = planted_faults::fault!(
            "holon-file-sync::files-that-went-together-are-told-before-the-slots-were-read",
            self.a_slot_is_read_soon(),
            false
        );
        if together && !waits {
            let none_left = self.gone_together.none_left;
            tell(About::Vault, What::GoneTogether { files, none_left });
        }
        let damaged = planted_faults::fault!(
            "holon-file-sync::a-damaged-row-is-told-to-nobody",
            self.told.damaged.as_slice(),
            &[]
        );
        // The vault that is not there is the cause of the other failures too.
        let own_cause = !self.told.vault_not_there
            || planted_faults::fault!(
                "holon-file-sync::a-failure-is-told-beside-the-vault-that-is-not-there",
                false,
                true
            );
        let scan_failed = self.told.scan_failed.as_ref().filter(|_| own_cause);
        for reason in scan_failed
            .into_iter()
            .chain(&self.told.notes_lost)
            .chain(damaged)
        {
            tell(About::Vault, What::CannotRead(reason.clone()));
        }
        for u in self.told.folders.iter().filter(|_| {
            own_cause
                && planted_faults::fault!(
                    "holon-file-sync::a-folder-that-cannot-be-listed-is-told-to-nobody",
                    true,
                    false
                )
        }) {
            let about = if u.folder.is_empty() {
                About::Vault
            } else {
                About::File(super::file_key(&u.folder))
            };
            tell(about, What::CannotRead(u.reason.clone()));
        }
        for file in self.placeholders.iter().filter(|_| {
            own_cause
                && planted_faults::fault!(
                    "holon-file-sync::a-placeholder-is-told-to-nobody",
                    true,
                    false
                )
        }) {
            tell(About::File(file.clone()), What::NotOnThisDisk);
        }
        for file in self.sync_conflicts.iter().filter(|_| {
            own_cause
                && planted_faults::fault!(
                    "holon-file-sync::a-sync-conflict-file-is-told-to-nobody",
                    true,
                    false
                )
        }) {
            tell(About::File(file.clone()), What::SyncConflictFile);
        }
        if let Some(reason) = self
            .told
            .record_not_saved
            .values()
            .next()
            .filter(|_| own_cause)
        {
            tell(About::Vault, What::RecordNotSaved(reason.clone()));
        }
        // The store is not below the folder of the vault.
        let store_told = planted_faults::fault!(
            "holon-file-sync::a-failed-save-of-the-store-is-not-told-beside-the-vault-that-is-not-there",
            true,
            own_cause
        );
        if let Some(reason) = self
            .told
            .store_not_saved
            .values()
            .next()
            .filter(|_| store_told)
        {
            tell(About::Vault, What::WriteWaits(reason.clone()));
        }
        let told_by_kind = |file: &FileKey| {
            planted_faults::fault!(
                "holon-file-sync::a-file-with-its-own-word-is-told-as-unreadable-too",
                self.placeholders.contains(file) || self.sync_conflicts.contains(file),
                false
            )
        };
        let told = planted_faults::fault!(
            "holon-file-sync::a-file-that-nobody-can-read-is-told-to-nobody",
            own_cause,
            false
        );
        for (file, reason) in
            (self.told.unreadable.iter()).filter(|(file, _)| told && !told_by_kind(file))
        {
            tell(About::File(file.clone()), What::CannotRead(reason.clone()));
        }
        for run in self
            .running
            .values()
            .filter(|run| own_cause && run.hung && !self.subject_went(run))
            .filter(|_| {
                planted_faults::fault!(
                    "holon-file-sync::a-call-that-hangs-is-told-to-nobody",
                    true,
                    false
                )
            })
        {
            let reason = hang_reason(run);
            match &run.work {
                Work::LookSlot { slot, .. } => {
                    tell(self.about_slot(slot), What::CannotRead(reason))
                }
                Work::Look(_) | Work::Job(_) | Work::RemoveSlot(_) | Work::Follow(..) => {
                    tell(self.about_hung(run), What::WriteWaits(reason))
                }
                // The next good call of the same kind ends the fault.
                Work::Scan { .. }
                | Work::SaveStore(_)
                | Work::SaveRecords(_)
                | Work::LateEdit(_) => {}
            }
        }
        for (about, reason) in self.told.failed.values().filter(|_| own_cause) {
            // A failure ends with its cause: the file is at rest again.
            let rests = matches!(about, About::File(f)
                if !self.slots.values().any(|s| self.file_of_slot(s) == *f && self.compare_owed(&s.name.0))
                    && (self.file_went(f)
                    || self.records.get(f).is_some_and(|_| self.record_rests(f))));
            if !rests {
                tell(about.clone(), What::WriteWaits(reason.clone()));
            }
        }
        // A removal makes no file, so no other one can be in its way.
        let makes_a_file = |record: &FileRecord| {
            (record.open_write.as_ref()).is_some_and(|write| {
                planted_faults::fault!(
                    "holon-file-sync::a-deleted-page-is-told-to-wait-for-a-file-that-can-be-its-own",
                    !matches!(write.change, FileChange::Remove { .. }),
                    true
                )
            })
        };
        for record in self.records.values().filter(|r| own_cause && makes_a_file(r)) {
            let (page, file) = (record.page.as_str(), record.file.as_str());
            let not_read = can_be_its_file(|place, s, name| self.text_of(place, s, name), page);
            // After a start no look says that an unreadable copy was refused.
            let is_not_read = |f: &FileKey| {
                planted_faults::fault!(
                    "holon-file-sync::a-page-that-waits-for-an-unreadable-copy-is-not-told-after-a-start",
                    not_read.iter().any(|other| other == f.as_str()),
                    false
                )
            };
            let waits = self.home_of(page).as_deref() == Some(file)
                && self.text_of(ON_DISK, file, "seen").as_deref() == Some("gone")
                && self.page_waits(page, file)
                && self.shown.get(&record.page).is_none_or(|files| {
                    let row = |place: &str, s: &str, name: &str| self.text_of(place, s, name);
                    (files.iter()).all(|f| is_refused_copy(row, f.as_str(), file) || is_not_read(f))
                })
                && planted_faults::fault!(
                    "holon-file-sync::a-page-without-a-file-waits-for-an-unreadable-one-without-a-notice",
                    true,
                    false
                );
            if waits {
                for other in not_read {
                    tell(
                        About::Page(record.page.clone()),
                        What::CanBeItsFile(super::file_key(&other)),
                    );
                }
            }
        }
        for (file, reason) in self.told.follow_failed.iter().filter(|_| own_cause) {
            if !self.file_went(file) && !self.follow_done(&self.records[file]) {
                tell(About::File(file.clone()), What::WriteWaits(reason.clone()));
            }
        }
        for (block, why) in self.told.damaged_pages.values().filter(|_| {
            planted_faults::fault!(
                "holon-file-sync::a-damaged-page-is-told-to-nobody",
                true,
                false
            )
        }) {
            tell(About::Line(block.clone()), What::CannotRead(why.clone()));
        }
        for (page, lost) in self.told.not_held.iter().filter(|(page, _)| {
            let home = self.home_of(page.as_str());
            home.is_some_and(|home| self.text_of(ON_DISK, &home, "seen").as_deref() != Some("gone"))
                && planted_faults::fault!(
                    "holon-file-sync::a-value-that-the-file-does-not-hold-is-told-to-nobody",
                    true,
                    false
                )
        }) {
            tell(About::Page(page.clone()), What::NotInFormat(lost.clone()));
        }
        for (page, cause) in &self.told.refused {
            tell(About::Page(page.clone()), What::Refused(cause.clone()));
        }
        let (gone, kept): (Vec<_>, Vec<_>) = (self.told.kept.keys().cloned()).partition(|at| {
            let page = self.told.gone_at_start.get(at);
            // A page that waits for a path lives without a file.
            page.is_some_and(|page| !self.told.refused.contains_key(page))
        });
        if !gone.is_empty() {
            tell(About::Vault, What::GoneAtStart { copies: gone });
        }
        for (folder, pages) in self.emptied_folders().into_iter().filter(|_| {
            planted_faults::fault!(
                "holon-file-sync::an-emptied-folder-is-told-to-nobody",
                true,
                false
            )
        }) {
            tell(
                About::File(super::file_key(folder)),
                What::FolderEmptied { pages: pages.len() },
            );
        }
        let at_start = self.first_look_runs();
        for at in kept.iter().filter(|_| {
            planted_faults::fault!(
                "holon-file-sync::a-kept-copy-is-told-to-nobody",
                true,
                false
            )
        }) {
            if at_start && self.told.kept_without_reason.contains(at) {
                continue;
            }
            let row = self.lost_in_copies.get(at);
            let lost = row.map(|row| row.lost.clone()).unwrap_or_default();
            tell(
                About::File(at.clone()),
                What::KeptCopy {
                    at: at.clone(),
                    lost,
                },
            );
        }
        // The first looks and the take-ins after them can still find its text.
        let text_comes = planted_faults::fault!(
            "holon-file-sync::a-lost-slot-is-told-before-the-take-in-that-can-find-its-text",
            self.subjects(LISTED).iter().any(|file| {
                let key = super::file_key(file);
                let owed = !self.records.contains_key(&key)
                    || planted_faults::fault!(
                        "holon-file-sync::a-lost-slot-is-told-before-the-take-in-of-a-file-with-an-older-record",
                        !self.record_rests(&key),
                        false
                    );
                owed && self.new_text_waits(file) && !self.work_is_held(file)
            }),
            false
        );
        let waited_long = planted_faults::fault!(
            "holon-file-sync::a-text-in-a-slot-is-told-only-when-a-job-ended-without-it",
            self.lost_slots_told_at() <= ms(self.now.awake),
            false
        );
        if waited_long || self.phase() != Phase::Start && !text_comes {
            for slot in &self.told.lost_slots {
                tell(About::Vault, What::TextWaitsInSlot(slot.name.clone()));
            }
        }
        for (slot, reason) in self.told.slot_unreadable.iter().filter(|_| own_cause) {
            tell(self.about_slot(slot), What::CannotRead(reason.clone()));
        }
        for row in self.slots.values() {
            let name = row.name.0.as_str();
            let seen = self.field_of(SLOT, name, "seen");
            let news = match seen.as_str() {
                "unlooked" | "empty" => false,
                SECOND_NAME => {
                    // Nobody knows if the second name is still there.
                    let hangs = planted_faults::fault!(
                        "holon-file-sync::a-slot-stays-refused-while-its-look-hangs",
                        self.text_of(HANGS, name, "pending").as_deref() == Some("1"),
                        false
                    );
                    if !hangs {
                        tell(
                            About::Page(row.page.clone()),
                            What::Refused(Cause::SecondNameOfSlot {
                                slot: row.name.clone(),
                            }),
                        );
                    }
                    false
                }
                "unreadable" => self.field_of(SLOT, name, "news_before") == "1",
                _ => {
                    seen != self.field_of(SLOT, name, "decided")
                        && planted_faults::fault!(
                            "holon-file-sync::the-own-text-of-a-write-that-hangs-is-told-in-its-slot",
                            !self.is_own_text(name, &seen),
                            true
                        )
                        && planted_faults::fault!(
                            "holon-file-sync::a-text-in-a-slot-is-told-before-its-take-in-had-its-turn",
                            self.slot_is_told(name),
                            true
                        )
                }
            };
            let news = planted_faults::fault!(
                "holon-file-sync::a-text-that-waits-in-a-slot-is-told-to-nobody",
                news,
                false
            );
            if news {
                tell(
                    About::Page(row.page.clone()),
                    What::TextWaitsInSlot(row.name.clone()),
                );
            }
        }
        let mut questions = Vec::new();
        for no_file in self.no_file.values().filter(|row| {
            planted_faults::fault!(
                "holon-file-sync::a-replaced-page-is-told-before-its-new-file-can-be-known",
                !self.told.loss_unproven.contains(&row.page),
                true
            ) && planted_faults::fault!(
                "holon-file-sync::a-page-with-news-that-lost-its-file-is-not-asked-about",
                true,
                !matches!(row.why, crate::record::WhyNoFile::GoneWithNews)
            ) && (matches!(row.why, crate::record::WhyNoFile::Going { .. })
                || !self.unread_file_can_have(&row.page)
                    && planted_faults::fault!(
                        "holon-file-sync::a-replaced-page-is-told-while-a-look-found-it-in-a-file",
                        !self.a_look_found(&row.page),
                        true
                    ))
        }) {
            let about = About::Page(no_file.page.clone());
            let what = What::NoFile(no_file.why.clone());
            let Some(state) = no_file.state else {
                let held = |at: &FileKey| {
                    planted_faults::fault!(
                        "holon-file-sync::a-page-that-goes-is-told-before-its-job-had-its-turn",
                        self.loss_is_held(&no_file.page, at.as_str()),
                        true
                    ) && planted_faults::fault!(
                        "holon-file-sync::a-page-that-went-is-told-until-its-row-is-saved",
                        self.unsaved_no_file(&no_file.page) != Some(false),
                        true
                    ) && planted_faults::fault!(
                        "holon-file-sync::a-page-that-cannot-go-is-told-to-nobody",
                        true,
                        false
                    )
                };
                if going(no_file).is_none_or(held) {
                    tell(about, what);
                }
                continue;
            };
            if !self.asks_about(&no_file.page) {
                continue;
            }
            questions.push(Notice {
                about,
                what,
                question: Some(Question {
                    asked: Asked::Page(no_file.page.clone()),
                    choices: vec![Choice::AcceptRemoval, Choice::RewriteFromStore],
                    saw: Versions {
                        file: None,
                        page: Some(state),
                    },
                }),
            });
        }
        for (line, what) in self.notes_next.iter().filter_map(note_told) {
            tell(About::Line(line.clone()), what);
        }
        out.extend(questions);
        for record in self.records.values() {
            let Some(refusal) = &record.refusal else {
                continue;
            };
            // The next take-in of this copy gives it the page.
            let home_went =
                matches!(&refusal.cause, Cause::SecondFile { home } if self.file_went(home));
            if planted_faults::fault!(
                "holon-file-sync::a-copy-is-told-as-refused-for-a-file-that-went",
                home_went,
                false
            ) {
                continue;
            }
            if planted_faults::fault!(
                "holon-file-sync::a-refusal-is-told-for-an-older-text-than-the-last-look",
                self.told.two_texts.contains_key(&record.file),
                false
            ) {
                continue;
            }
            // The file has its path or its name now, and only the save is owed.
            let path_came = refusal.saw.is_none()
                && (self.unsaved_record(&record.file)).is_some_and(|new| new.refusal.is_none());
            if planted_faults::fault!(
                "holon-file-sync::a-refused-path-is-told-again-until-the-record-of-its-file-is-saved",
                path_came,
                false
            ) {
                continue;
            }
            let file = record.file.as_str();
            // The next take-in gives this file its new page.
            let has_another_page = matches!(&refusal.cause, Cause::PathTaken { .. })
                && (self.text_of(ON_DISK, file, "page"))
                    .is_some_and(|page| !page.is_empty() && page != record.page.as_str());
            if planted_faults::fault!(
                "holon-file-sync::a-taken-path-is-told-for-a-file-that-has-another-page",
                has_another_page,
                false
            ) {
                continue;
            }
            // The file can have gone or changed while the app was off.
            if planted_faults::fault!(
                "holon-file-sync::a-refusal-of-the-last-run-is-told-before-a-look-at-its-file",
                self.told.refused_before.contains(&record.file)
                    && self.token(ON_DISK, file).is_none(),
                false
            ) {
                continue;
            }
            let saw = self.field_of(RECORD, file, "refused_saw");
            // A copy that went stands beside no file when that one went too.
            let beside_none = planted_faults::fault!(
                "holon-file-sync::a-copy-that-went-is-told-beside-a-file-that-went",
                matches!(&refusal.cause, Cause::SecondFile { home }
                    if !self.placeholders.contains(home)
                        && self.text_of(ON_DISK, home.as_str(), "seen").as_deref()
                            == Some("gone")),
                false
            );
            // A save can take the file away for a moment. Beside an unread file
            // the record of one that is gone for good waits.
            let away = |seen: &str| {
                let moment = planted_faults::fault!(
                    "holon-file-sync::a-refused-file-that-went-is-told-while-its-record-waits",
                    (self.num_of(LAST_LEFT, VAULT, "at"))
                        .is_some_and(|at| super::ms(self.now.awake) < at + super::ends::RETRY_MS)
                        && planted_faults::fault!(
                            "holon-file-sync::a-refused-file-that-went-while-the-app-was-off-is-told",
                            self.last_stamps.contains_key(&record.file),
                            true
                        ),
                    true
                );
                planted_faults::fault!(
                    "holon-file-sync::the-notice-of-a-refused-file-goes-while-it-is-away-for-a-moment",
                    record.only_refused() && seen == "gone" && moment && !beside_none,
                    false
                )
            };
            if self
                .text_of(ON_DISK, file, "seen")
                .is_some_and(|seen| !refusal_counts(&saw, &seen) && !away(&seen))
            {
                continue;
            }
            if let Cause::SecondFile { home } = &refusal.cause
                && planted_faults::fault!(
                    "holon-file-sync::a-copy-is-told-beside-a-file-that-went",
                    self.can_be_the_only_file(record, home),
                    false
                )
            {
                continue;
            }
            let mut choices = match &refusal.cause {
                Cause::Emptied => vec![Choice::AcceptRemoval, Choice::RewriteFromStore],
                Cause::NoPage(_) | Cause::CutInLetter => vec![Choice::RewriteFromStore],
                _ => Vec::new(),
            };
            // The store has no such page, for example of a new file.
            if refusal.page.is_none() {
                choices.retain(|choice| *choice != Choice::RewriteFromStore);
            }
            let cause = match &refusal.cause {
                Cause::PathTaken { by } => Cause::PathTaken {
                    by: planted_faults::fault!(
                        "holon-file-sync::a-taken-path-is-told-with-the-page-that-had-it-first",
                        self.page_at_free_path(record).unwrap_or(by),
                        by
                    )
                    .clone(),
                },
                cause => cause.clone(),
            };
            out.push(Notice {
                about: About::File(record.file.clone()),
                what: What::Refused(cause),
                question: (!choices.is_empty()).then(|| Question {
                    asked: Asked::File(record.file.clone()),
                    choices,
                    saw: Versions {
                        file: refusal.saw,
                        page: refusal.page,
                    },
                }),
            });
        }
        out
    }
}
