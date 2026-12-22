//! What the shell asks between events: when to come back, whether all is
//! done, and what the user is told.

use std::time::Duration;

use super::FileSync;
use super::Running;
use super::hang::hang_reason;
use super::note_told;
use super::places::*;
use crate::decide::Asked;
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
use crate::types::FileKey;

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
        self.times
            .first()
            .map(|(at, _)| *at)
            .into_iter()
            .chain(self.limits())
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
                !self.records.contains_key(&super::file_key(file))
                    && self
                        .text_of(ON_DISK, file, "seen")
                        .is_some_and(|seen| seen.starts_with("t:") || seen.starts_with("cut:"))
                    && !self.damage_waits(file, &self.field_of(ON_DISK, file, "look"))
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
                && !self.damage_waits(slot, &seen)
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

    fn follow_done(&self, record: &FileRecord) -> bool {
        planted_faults::fault!(
            "holon-file-sync::a-follow-that-fails-is-told-to-nobody",
            record.owes.is_empty(),
            true
        )
    }

    fn record_rests(&self, file: &FileKey) -> bool {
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
        let refused = r("refused_saw");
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
        let page_refused = num(&r("refused_page")) >= page_no && refusal_counts(&refused, &seen);
        // A refused copy of the file of the page gets no write.
        let copy = r("base") == "none" && self.home_of(&r("page")).is_some_and(|home| home != f);
        let written =
            num(&r("taken")) >= page_no || page_refused || copy || self.page_waits(&r("page"), f);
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
    /// waits for the end of the call also when it went: its page does.
    fn subject_went(&self, run: &Running) -> bool {
        match &run.work {
            Work::Look(_) | Work::Job(_) => planted_faults::fault!(
                "holon-file-sync::a-call-that-hangs-is-told-after-its-file-went",
                self.file_went(&super::file_key(&run.key)),
                false
            ),
            _ => false,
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
        for (file, reason) in self.told.unreadable.iter().filter(|_| own_cause) {
            tell(About::File(file.clone()), What::CannotRead(reason.clone()));
        }
        for run in self
            .running
            .values()
            .filter(|run| own_cause && run.hung && !self.subject_went(run))
        {
            let reason = hang_reason(run);
            match &run.work {
                Work::LookSlot { slot, .. } => {
                    tell(self.about_slot(slot), What::CannotRead(reason))
                }
                Work::Look(_) | Work::Job(_) | Work::RemoveSlot(_) | Work::Follow(..) => {
                    tell(super::about_of(run), What::WriteWaits(reason))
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
                if !self.slots.values().any(|s| s.file == *f && self.compare_owed(&s.name.0))
                    && (self.file_went(f)
                    || self.records.get(f).is_some_and(|_| self.record_rests(f))));
            if !rests {
                tell(about.clone(), What::WriteWaits(reason.clone()));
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
        for (page, cause) in &self.told.refused {
            tell(About::Page(page.clone()), What::Refused(cause.clone()));
        }
        for at in self.told.kept.keys() {
            tell(About::File(at.clone()), What::KeptCopy { at: at.clone() });
        }
        for slot in &self.told.lost_slots {
            tell(About::Vault, What::TextWaitsInSlot(slot.clone()));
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
                _ => seen != self.field_of(SLOT, name, "decided"),
            };
            if news {
                tell(
                    About::Page(row.page.clone()),
                    What::TextWaitsInSlot(row.name.clone()),
                );
            }
        }
        for no_file in self.no_file.values() {
            tell(
                About::Page(no_file.page.clone()),
                What::NoFile(no_file.why.clone()),
            );
        }
        for (line, what) in self.notes_next.iter().filter_map(note_told) {
            tell(About::Line(line.clone()), what);
        }
        for record in self.records.values() {
            let Some(refusal) = &record.refusal else {
                continue;
            };
            let file = record.file.as_str();
            let saw = self.field_of(RECORD, file, "refused_saw");
            if self
                .text_of(ON_DISK, file, "seen")
                .is_some_and(|seen| !refusal_counts(&saw, &seen))
            {
                continue;
            }
            let mut choices = match &refusal.cause {
                Cause::Emptied => vec![Choice::AcceptRemoval, Choice::RewriteFromStore],
                Cause::NoPage(_) => vec![Choice::RewriteFromStore],
                _ => Vec::new(),
            };
            // The store has no such page, for example of a new file.
            if refusal.page.is_none() {
                choices.retain(|choice| *choice != Choice::RewriteFromStore);
            }
            out.push(Notice {
                about: About::File(record.file.clone()),
                what: What::Refused(refusal.cause.clone()),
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
