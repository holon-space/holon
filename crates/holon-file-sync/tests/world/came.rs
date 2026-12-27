//! O4 between the rests: each notice has its cause at the moment when it
//! comes.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::time::Duration;

use holon_api::EntityUri;
use holon_file_sync::decide::Asked;
use holon_file_sync::decide::Job;
use holon_file_sync::file_port::DiskSeen;
use holon_file_sync::file_port::Failure;
use holon_file_sync::file_port::FileEnd;
use holon_file_sync::file_port::ListError;
use holon_file_sync::file_port::SlotEnd;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::file_port::SlotSeen;
use holon_file_sync::net::EffectId;
use holon_file_sync::notice::About;
use holon_file_sync::notice::Answer;
use holon_file_sync::notice::By;
use holon_file_sync::notice::Notice;
use holon_file_sync::notice::What;
use holon_file_sync::record::Cause;
use holon_file_sync::record::Overruled;
use holon_file_sync::record::WhyNoFile;
use holon_file_sync::store_port::Applied;
use holon_file_sync::types::TextHash;

use super::calls::Holds;
use super::calls::Reply;
use super::case::Case;
use super::case::page_id;
use super::driver::World;
use super::driver::job_name;
use super::format::read_outline;
use super::notices::cause_fits;
use super::sides::Rows;
use super::store::DAMAGE;

/// What the core tells after each of its steps, and what there was to tell
/// since the last rest.
#[derive(Default)]
pub struct Came {
    /// By the notice without its question: its kind and since when it stands.
    standing: BTreeMap<String, (String, Duration)>,
    /// Refusals and notices about lines, with the ids of the lines of Holon
    /// that the format could not write at that moment.
    since_rest: Vec<(Notice, Vec<String>)>,
    /// The questions about a page without its file that came while the page had
    /// a change that no file has.
    asked_with_news: Vec<Notice>,
    /// The last question about a page without a file came with news in Holon.
    pub asked_with_its_cause: bool,
    /// The refusals to write a line that came with their cause, each with the
    /// number of starts then.
    unwritable: BTreeMap<String, u64>,
    /// The texts that the page had, and if they were cut in a letter.
    texts: BTreeSet<(String, bool)>,
    /// The reasons of the calls that failed.
    failures: BTreeSet<String>,
    /// Each call of this process, with its begin.
    asked: BTreeMap<u64, (Holds, Duration)>,
    /// The jobs that run, with the name that a notice gives them, and since
    /// when.
    jobs: BTreeMap<EffectId, (&'static str, Duration)>,
    /// Held by a call that failed or did not come back in time.
    held: BTreeSet<Holds>,
    /// The slots with another text than the one that their saved row decided,
    /// and since when.
    not_stored: BTreeMap<SlotName, Duration>,
    /// The slots whose last read that ended failed.
    read_failed: BTreeSet<SlotName>,
    folder_gone: bool,
    damaged: bool,
    /// The slots whose last look found a second name.
    second_name: BTreeSet<SlotName>,
    deleted: BTreeSet<EntityUri>,
    /// The lines that a store change of Holon made again since the last rest.
    back: BTreeSet<EntityUri>,
    /// The pages and lines that Holon brought back since the last start and the
    /// last rest.
    back_since_start: BTreeSet<EntityUri>,
    /// The notices that the page went at a start, and at the next start it
    /// lived.
    went_then_lived: Vec<Notice>,
    /// The same, and the next start did not come yet.
    went_then_ended: Vec<Notice>,
    /// The lines that a take-in or an answer changed, or that a read showed
    /// edited in a slot, since the last note about them came.
    edited: BTreeSet<EntityUri>,
    /// A call was late.
    late: bool,
    /// A fault, a hang, a stop or damage since the begin of the case.
    troubled: bool,
}

pub const TITLE_ONLY_IN_SLOT: &str = "a slot without its row is told, and it has another title";
const NO_FOLDER: &str = "the folder of the vault is not there";

/// Reasons that no port gives: the core names what itself could not do.
const OF_THE_CORE: [&str; 6] = [
    "all the time",
    "the answer cannot be carried out now",
    "the job took too long",
    "cannot go: ",
    "has no path",
    "the page gets no file",
];

fn of_disk(seen: &DiskSeen) -> Option<String> {
    match seen {
        DiskSeen::Unreadable(why) => Some(why.0.clone()),
        DiskSeen::FolderNotPresent => Some(NO_FOLDER.into()),
        DiskSeen::Text(_) | DiskSeen::CutInLetter(_) | DiskSeen::Gone(_) => None,
    }
}

fn of_failure(failure: &Failure) -> String {
    match failure {
        Failure::Now(why) | Failure::Never(why) => why.0.clone(),
    }
}

fn of_applied(applied: &Applied) -> Option<String> {
    match applied {
        Applied::Never(refusal) => Some(refusal.to_string()),
        Applied::Done(_) | Applied::Stale(_) => None,
    }
}

/// Why the call did not do what it was asked for.
fn why_failed(reply: &Reply) -> Vec<String> {
    let one = match reply {
        Reply::Read(seen) | Reply::ReadSlot(seen) => of_disk(seen),
        Reply::List(Err(ListError::FolderNotPresent)) => Some(NO_FOLDER.into()),
        Reply::List(Err(ListError::Unreadable(why))) => Some(why.0.clone()),
        Reply::List(Ok(listing)) => {
            return (listing.unreadable.iter())
                .map(|folder| folder.reason.0.clone())
                .collect();
        }
        Reply::ListNeeds(_) => None,
        Reply::Change(FileEnd::Changed { now, .. }) => now.as_ref().and_then(of_disk),
        Reply::Change(FileEnd::NotNew) => None,
        Reply::Change(FileEnd::NotStarted(failure)) => Some(of_failure(failure)),
        Reply::Change(FileEnd::NotKnown(why)) => Some(why.0.clone()),
        Reply::FreeSlot(end) => end.as_ref().err().map(of_failure),
        Reply::LookAtSlot(SlotSeen::Unreadable(why)) => Some(why.0.clone()),
        Reply::LookAtSlot(_) => None,
        Reply::RemoveSlot(SlotEnd::Failed(why)) => Some(why.0.clone()),
        Reply::RemoveSlot(_) => None,
        Reply::Keep(end) => end.as_ref().err().map(|why| why.0.clone()),
        Reply::View(end) => end.as_ref().err().map(|why| why.0.clone()),
        Reply::Apply(Ok(applied)) | Reply::ApplyDecided(Ok(Some(applied))) => of_applied(applied),
        Reply::Apply(Err(why)) | Reply::ApplyDecided(Err(why)) => Some(why.0.clone()),
        Reply::ApplyDecided(Ok(None)) => None,
        Reply::Save(end) => end.as_ref().err().map(|why| why.0.clone()),
        Reply::SaveRecords(end) => end.as_ref().err().map(|why| why.0.0.clone()),
        Reply::Follow(end) => end.as_ref().err().map(|why| why.0.clone()),
    };
    one.into_iter().collect()
}

fn kind_of(what: &What) -> String {
    let name = format!("{what:?}");
    let ends = |c: char| !c.is_alphanumeric();
    match what {
        What::Refused(cause) => format!("Refused {}", kind_of_cause(cause)),
        _ => name.split(ends).next().expect("a first part").to_string(),
    }
}

fn kind_of_cause(cause: &Cause) -> String {
    let name = format!("{cause:?}");
    let first = name.split(|c: char| !c.is_alphanumeric()).next();
    first.expect("a first part").to_string()
}

/// After this time the core may say that a call or its job hangs.
fn limit_of(why: &str) -> Duration {
    Duration::from_secs(match why {
        "Scan hangs" => 60,
        "SaveStore hangs" | "SaveRecords hangs" => 30,
        _ => SHORTEST_LIMIT.as_secs(),
    })
}

/// SLOTTOLD1987: a text in a slot is told when it is not stored for so long.
const TOLD_AFTER: Duration = Duration::from_secs(10);

const SHORTEST_LIMIT: Duration = Duration::from_secs(10);

fn stood(time: Duration) -> &'static str {
    match time.as_millis() {
        0 => "0 s",
        1..1_000 => "below 1 s",
        1_000..=5_000 => "1 to 5 s",
        _ => "above 5 s",
    }
}

impl Came {
    pub fn clock_starts_again(&mut self) {
        self.not_stored.clear();
    }

    pub fn asked(&mut self, id: u64, holds: Holds, now: Duration) {
        self.asked.entry(id).or_insert((holds, now));
    }

    pub fn job_began(&mut self, id: EffectId, job: &Job, now: Duration) {
        let name = match job {
            Job::Answer(..) => "GiveAnswer",
            _ => job_name(job),
        };
        self.jobs.insert(id, (name, now));
    }

    pub fn job_ended(&mut self, id: EffectId) {
        self.jobs.remove(&id);
    }

    /// Several calls, each in its time, can take a job over its limit.
    fn job_hangs(&self, why: &str, now: Duration) -> bool {
        planted_faults::fault!(
            "holon-file-sync::judge-only-one-long-call-makes-a-job-hang",
            (self.jobs.values()).any(|(name, since)| {
                why.strip_suffix(" hangs") == Some(*name) && now - *since >= SHORTEST_LIMIT
            }),
            false
        )
    }

    /// The folder can be back before the core gets the end of the call that
    /// did not find it.
    fn found_no_folder(&self) -> bool {
        let told = planted_faults::fault!(
            "holon-file-sync::judge-the-folder-was-there-when-it-is-back",
            self.failures.contains(NO_FOLDER),
            false
        );
        self.folder_gone || told
    }

    /// The call failed, or it did not come back in time.
    fn holds(&mut self, id: u64) {
        self.held.insert(self.asked[&id].0.clone());
    }

    /// The user answered the question that stands, not an older one.
    /// `true`: a question that came since the last rest ends with it.
    pub fn answered(&mut self, standing: &[Notice], asked: &Asked, answer: &Answer) -> bool {
        let before = self.since_rest.len();
        let stands = |n: &Notice| {
            (n.question.as_ref()).is_some_and(|q| q.asked == *asked && q.saw == answer.saw)
        };
        if answer.by == By::User && standing.iter().any(stands) {
            (self.since_rest)
                .retain(|(n, _)| n.question.as_ref().is_none_or(|q| q.asked != *asked));
        }
        self.since_rest.len() < before
    }

    /// A store change landed.
    pub fn landed<B: PartialEq>(
        &mut self,
        before: &BTreeMap<EntityUri, B>,
        now: &BTreeMap<EntityUri, B>,
    ) {
        let ids = before.keys().chain(now.keys());
        let changed = ids.filter(|id| before.get(id) != now.get(id));
        self.edited.extend(changed.cloned());
    }

    fn comes(&mut self, notice: &Notice, bad_lines: Vec<String>) {
        if let (About::Line(id), What::Overruled(Overruled::Life)) = (&notice.about, &notice.what) {
            self.edited.remove(id);
        }
        self.since_rest.push((notice.clone(), bad_lines));
    }

    /// A store change of Holon made the line live again, and a later edit of
    /// this line ended the note.
    fn note_had_its_end(&self, line: &EntityUri) -> bool {
        self.back.contains(line) && self.edited.contains(line)
    }

    /// An answer waits because its file has no page id: a program saved such a
    /// text since the last rest.
    fn lost_its_id(&self, why: &str) -> bool {
        why == OTHER_PAGE
            && (self.texts.iter())
                .any(|(text, _)| read_outline(text).is_ok_and(|outline| outline.page.is_none()))
    }

    /// Gives what came since the last rest.
    fn over_rest(&mut self) -> Came {
        let mut last = std::mem::take(self);
        self.standing = std::mem::take(&mut last.standing);
        self.troubled = last.troubled;
        self.asked_with_its_cause = last.asked_with_its_cause;
        self.unwritable = std::mem::take(&mut last.unwritable);
        self.asked = std::mem::take(&mut last.asked);
        self.jobs = std::mem::take(&mut last.jobs);
        self.second_name = std::mem::take(&mut last.second_name);
        self.deleted = std::mem::take(&mut last.deleted);
        self.read_failed = std::mem::take(&mut last.read_failed);
        self.not_stored = std::mem::take(&mut last.not_stored);
        last
    }

    /// A call read this text of the page.
    pub fn page_was_read(&mut self, text: &str, cut: bool) {
        self.texts.insert((text.to_string(), cut));
    }

    /// A program typed in these lines of a slot since the text came off the
    /// page. The core takes them in, or tells a copy with them.
    fn slot_was_read(&mut self, text: &str, came_off: &str) {
        let lines = |text: &str| -> BTreeMap<String, String> {
            let lines = read_outline(text).map_or(Vec::new(), |o| o.lines);
            let named = lines.into_iter().filter_map(|l| Some((l.id?, l.text)));
            named.collect()
        };
        let before = lines(came_off);
        let typed = lines(text).into_iter();
        let typed = typed.filter(|(id, text)| before.get(id).is_some_and(|old| old != text));
        self.edited
            .extend(typed.map(|(id, _)| EntityUri::block(&id)));
    }

    pub fn looked(
        &mut self,
        id: u64,
        reply: &Reply,
        came_off: impl Fn(&SlotName) -> Option<String>,
    ) {
        if let (Reply::ReadSlot(seen), Holds::Slot(slot)) = (reply, self.asked[&id].0.clone()) {
            if of_disk(seen).is_some() {
                self.read_failed.insert(slot.clone());
            } else {
                self.read_failed.remove(&slot);
            }
            if let (DiskSeen::Text(shown), Some(old)) = (seen, came_off(&slot)) {
                self.slot_was_read(&shown.text, &old);
            }
        }
        if let (Reply::LookAtSlot(seen), Holds::Slot(slot)) = (reply, &self.asked[&id].0) {
            match seen {
                SlotSeen::SecondName(_) if came_off(slot).is_none() => {
                    self.second_name.insert(slot.clone());
                }
                SlotSeen::SecondName(_) | SlotSeen::Stamp(_) | SlotSeen::Empty => {
                    self.second_name.remove(slot);
                }
                SlotSeen::Unreadable(_) => {}
            }
        }
    }

    pub fn failed(&mut self, id: u64, reply: &Reply) {
        let why = why_failed(reply);
        if !why.is_empty() {
            self.holds(id);
        }
        self.failures.extend(why);
    }

    /// The store of the start can be older than the one at the end.
    pub fn started(&mut self, live: bool) {
        let ended = std::mem::take(&mut self.went_then_ended);
        self.went_then_lived
            .extend(ended.into_iter().filter(|_| live));
    }

    /// The core that told them ended.
    pub fn crash(&mut self) {
        let page = page_id();
        let back = self.deleted.contains(&page) || self.back_since_start.contains(&page);
        if planted_faults::fault!(
            "holon-file-sync::judge-forgets-a-page-that-is-back-at-a-start",
            back,
            false
        ) {
            let told = (self.since_rest.iter().map(|(n, _)| n))
                .filter(|n| matches!(n.what, What::GoneAtStart { .. }));
            self.went_then_ended.extend(told.cloned());
        }
        self.standing.clear();
        self.held.clear();
        self.read_failed.clear();
        self.asked.clear();
        self.jobs.clear();
        self.second_name.clear();
        self.deleted.clear();
        self.back_since_start.clear();
        self.troubled = true;
    }

    /// `open`: how long the oldest call without an end is open.
    fn has_failed(&self, why: &str, open: Duration, now: Duration) -> bool {
        self.failures.iter().any(|failure| why.contains(failure))
            || self.job_hangs(why, now)
            || why.ends_with(" hangs") && open >= limit_of(why)
            || self.damaged && why.contains(DAMAGE)
            || OF_THE_CORE.iter().any(|own| why.contains(own))
    }

    /// What holds back the text of this slot.
    fn holds_slot(&self, slot: &SlotName, now: Duration) -> Option<&'static str> {
        if self.folder_gone {
            Some("no folder")
        } else if self.damaged {
            Some("a damaged page")
        } else if self.held.contains(&Holds::Slot(slot.clone())) {
            Some("a call about it")
        } else if self.read_failed.contains(slot) {
            Some("a read that failed")
        } else if self.held.contains(&Holds::Page) {
            Some("a call about its page")
        } else if planted_faults::fault!(
            "holon-file-sync::judge-a-job-of-short-calls-holds-no-slot",
            (self.jobs.values()).any(|(_, since)| now - *since >= SHORTEST_LIMIT),
            false
        ) {
            Some("a job of its page that hangs")
        } else {
            None
        }
    }

    fn trouble(&self) -> bool {
        self.folder_gone || self.damaged || self.late || !self.failures.is_empty()
    }
}

impl World<'_> {
    fn has_news_without_file(&self) -> bool {
        let there = self.disk.text(self.file.as_str()).is_some();
        let store = Rows::of_store(&self.store, &page_id());
        let synced = self
            .synced_text()
            .and_then(|t| Rows::of_old_text(t, &page_id()));
        let behind = self.removal.store_behind;
        super::no_file::question_has_its_cause(there, behind, &store, &synced.unwrap_or_default())
    }

    /// After each step of the core.
    pub fn look_at_notices(&mut self, notices: Vec<Notice>) {
        let file = self.file.as_str();
        let cut = self.disk.is_cut(file);
        if let Some(text) = self.disk.text(file) {
            self.came.texts.insert((text.to_string(), cut));
        }
        self.came.folder_gone |= self.disk.folder_gone;
        self.came.damaged |= self.store.damaged_page().is_some();
        let mut open = self.hub.open_ids();
        open.extend(self.hung.iter().map(|(id, _)| *id));
        let since = |id: &u64| self.now.awake - self.came.asked[id].1;
        let oldest = open.iter().map(since).max().unwrap_or_default();
        open.retain(|id| since(id) >= SHORTEST_LIMIT);
        self.came.late |= !open.is_empty();
        for id in open {
            self.came.holds(id);
        }
        self.came.troubled |= self.came.trouble();
        let rows = self.records.disk.slots.iter();
        let not_stored = rows.filter(|row| {
            (self.disk.text(&row.name.0)).is_some_and(|text| TextHash::of(text) != row.decided.1)
        });
        let since = |name: &SlotName| self.came.not_stored.get(name).copied();
        self.came.not_stored = not_stored
            .map(|row| {
                let since = since(&row.name).unwrap_or(self.now.awake);
                (row.name.clone(), since)
            })
            .collect();
        let deleted: BTreeSet<_> = self.store.mem.deleted.keys().cloned().collect();
        let before = std::mem::replace(&mut self.came.deleted, deleted);
        let back: Vec<_> = before.difference(&self.came.deleted).cloned().collect();
        self.came.back_since_start.extend(back.iter().cloned());
        self.came.back.extend(back);
        let key = |n: &Notice| format!("{:?} {:?}", n.about, n.what);
        for n in &notices {
            if self.came.standing.contains_key(&key(n)) {
                continue;
            }
            let since = (kind_of(&n.what), self.now.awake);
            if let What::Refused(_) = n.what {
                self.counts.add(format!("{} came", since.0));
            }
            self.came.standing.insert(key(n), since);
            let caused = match &n.what {
                What::VaultNotThere => self.came.found_no_folder(),
                // The rows that a start could not read.
                What::CannotRead(_) if n.about == About::Vault => true,
                What::WriteWaits(why) if self.came.lost_its_id(&why.0) => {
                    self.counts.add(ANSWER_WITHOUT_ID);
                    true
                }
                What::CannotRead(why) | What::WriteWaits(why) | What::RecordNotSaved(why) => {
                    self.came.has_failed(&why.0, oldest, self.now.awake)
                }
                What::TextWaitsInSlot(slot) => {
                    let by = if self.records.lost_slot_rows.contains(slot) {
                        Some("a lost row")
                    } else if self.row_is_lost(slot) {
                        if self.has_another_title(slot) {
                            self.counts.add(TITLE_ONLY_IN_SLOT);
                        }
                        Some("a row of the lost commits")
                    } else if (self.came.not_stored.get(slot))
                        .is_some_and(|since| self.now.awake - *since >= TOLD_AFTER)
                    {
                        Some("its time")
                    } else {
                        self.came.holds_slot(slot, self.now.awake)
                    };
                    let by_name = by.unwrap_or("nothing");
                    self.counts
                        .add(format!("a slot is told, held by {by_name}"));
                    by.is_some()
                }
                What::Refused(Cause::SecondNameOfSlot { slot })
                    if self.came.second_name.contains(slot) =>
                {
                    if self.disk.inode_of(&slot.0) != self.disk.planted {
                        self.counts.add(NAME_OF_LAST_LOOK);
                    }
                    true
                }
                What::Refused(Cause::NoPath(_)) if self.disk.inode_of(file).is_some() => true,
                What::Refused(Cause::DiskRefuses(why))
                    if self.came.has_failed(&why.0, oldest, self.now.awake)
                        || why.0.contains(OTHER_FILE) && self.disk.inode_of(file).is_some() =>
                {
                    true
                }
                What::NoFile(WhyNoFile::Going { .. }) => {
                    self.came.folder_gone
                        || self.came.damaged
                        || self.disk.inode_of(file).is_some()
                        || (self.came.held.iter()).any(|held| !matches!(held, Holds::Slot(_)))
                        // A failed call on a slot counts only while its text waits.
                        || notices.iter().any(|n| {
                            matches!(n.what, What::TextWaitsInSlot(_) | What::CannotRead(_))
                        })
                }
                _ => {
                    let bad = super::ends::bad_lines(&self.store);
                    let ids: Vec<String> = bad.iter().map(|l| l.block.id.to_string()).collect();
                    if let What::Refused(cause @ Cause::CannotWrite(_)) = &n.what
                        && ids.iter().any(|id| format!("{cause:?}").contains(id))
                    {
                        self.counts.add("a notice came with its cause");
                        self.came.unwritable.insert(key(n), self.starts);
                        continue;
                    }
                    // The record tells it at a start, before the core reads
                    // the page.
                    if planted_faults::fault!(
                        "holon-file-sync::judge-a-start-tells-the-refusal-of-its-record",
                        (self.came.unwritable.get(&key(n))).is_some_and(|at| *at < self.starts),
                        false
                    ) {
                        self.came.unwritable.remove(&key(n));
                        self.counts.add(TOLD_FROM_RECORD);
                        continue;
                    }
                    if matches!(n.what, What::NoFile(WhyNoFile::GoneWithNews)) {
                        self.came.asked_with_its_cause = self.has_news_without_file();
                        if self.came.asked_with_its_cause {
                            self.came.asked_with_news.push(n.clone());
                        }
                    }
                    self.came.comes(n, ids);
                    continue;
                }
            };
            if caused {
                self.counts.add("a notice came with its cause");
            } else {
                self.violations.push(format!(
                    "O4: a notice came without its cause (failed: {:?}): {n:?}",
                    self.came.failures
                ));
            }
        }
        let now: BTreeSet<String> = notices.iter().map(key).collect();
        let trouble = if self.came.troubled {
            "trouble in the case"
        } else {
            "no trouble in the case"
        };
        let gone = self.came.standing.extract_if(.., |n, _| !now.contains(n));
        for (_, (kind, since)) in gone {
            self.counts.add(format!(
                "notice {kind} stood {}, {trouble}",
                stood(self.now.awake - since)
            ));
        }
    }
}

impl Case<'_> {
    /// The notices that came since the last rest, are gone at this one, and
    /// had no cause of their own. The reasons of O4 judge them like the
    /// notices of the rest.
    pub fn went_before_rest(&mut self, now: &[Notice]) -> Result<Vec<Notice>, String> {
        let last = self.world.came.over_rest();
        let mut open: Vec<Notice> = Vec::new();
        for (n, bad_lines) in &last.since_rest {
            if now.contains(n) || self.notices_at_rest.contains(n) || open.contains(n) {
                continue;
            }
            self.world.counts.add(CAME_AND_WENT);
            if let Some(saw) = n.question.as_ref().and_then(|q| q.saw.file)
                && !self.world.page_read_texts.contains(&saw)
                && !last.texts.iter().any(|(t, _)| TextHash::of(t) == saw)
            {
                return Err(format!("O4: a question about a text that never was: {n:?}"));
            }
            let caused = match &n.what {
                What::Refused(cause @ Cause::DiskRefuses(_))
                    if planted_faults::fault!(
                        "holon-file-sync::judge-older-records-tell-no-refusal-of-the-disk",
                        self.world.records.went_back,
                        false
                    ) && (self.world.records.refused_before.iter())
                        .any(|(file, of)| n.about == About::File(file.clone()) && of == cause) =>
                {
                    self.world.counts.add(TOLD_FROM_OLDER);
                    continue;
                }
                What::Refused(cause) => last.texts.iter().any(|(text, cut)| {
                    let names = bad_lines.iter().any(|id| format!("{cause:?}").contains(id));
                    cause_fits(cause, &read_outline(text), *cut, self.never, names)
                }),
                // A later edit of the line ends the note.
                What::Overruled(Overruled::Life) => {
                    matches!(&n.about, About::Line(id) if last.note_had_its_end(id))
                }
                // The page went at the start, and Holon brought it back.
                What::GoneAtStart { .. }
                    if self.world.loaded_records && last.back_since_start.contains(&page_id()) =>
                {
                    self.world.counts.add(PAGE_IS_BACK);
                    continue;
                }
                What::GoneAtStart { .. } if last.went_then_lived.contains(n) => {
                    self.world.counts.add(PAGE_IS_BACK);
                    continue;
                }
                // A save made the file again, and that ended the question.
                What::NoFile(WhyNoFile::GoneWithNews) if last.asked_with_news.contains(n) => {
                    self.world.counts.add(QUESTION_ENDED);
                    continue;
                }
                _ => false,
            };
            if caused {
                self.world.counts.add(format!(
                    "{} that went had its cause",
                    if n.what == What::Overruled(Overruled::Life) {
                        "a note of a line that came back,"
                    } else {
                        "a refusal"
                    }
                ));
            } else {
                open.push(n.clone());
            }
        }
        Ok(open)
    }
}

const OTHER_PAGE: &str = "the file names another page now";

pub const ANSWER_WITHOUT_ID: &str = "an answer waits for a file whose text lost its page id";

pub const PAGE_IS_BACK: &str =
    "the notice that a page went at a start had its cause, and the page came back";

pub const QUESTION_ENDED: &str =
    "a question about a page without its file had its cause, and ended before the rest";

const OTHER_FILE: &str = "another file is at this path";

const NAME_OF_LAST_LOOK: &str = "a second name is told that the last look at the slot found";

pub const TOLD_FROM_OLDER: &str =
    "the records go back to one with a refusal of the disk, and the start tells it";

pub const TOLD_FROM_RECORD: &str =
    "a start tells the refusal of its record, and the page has no such line now";

pub const CAME_AND_WENT: &str = "a notice came and went before the rest";

pub const TOLD_AGAIN: &str = "a later notice names the same copy, and stands at the rest";

/// The copy of `went` has its notice in `now`, which is judged by itself.
pub fn told_again(went: &Notice, now: &[Notice]) -> bool {
    let copy = |n: &Notice| match &n.what {
        What::KeptCopy { at, .. } => Some(at.clone()),
        _ => None,
    };
    copy(went).is_some_and(|at| now.iter().any(|n| copy(n).as_ref() == Some(&at)))
}

#[cfg(test)]
mod tests {
    use holon_file_sync::notice::Choice;
    use holon_file_sync::notice::Question;
    use holon_file_sync::notice::Versions;
    use holon_file_sync::types::FileKey;
    use holon_file_sync::types::WallTime;

    use super::*;

    // Examples, not PBTs: the inputs of each excuse are a closed list.

    fn notice(about: About, what: What) -> Notice {
        Notice {
            about,
            what,
            question: None,
        }
    }

    #[test]
    fn a_notice_of_a_copy_is_told_again_only_by_one_about_the_same_copy() {
        let copy = |at: &str, saved| {
            let at = FileKey::parse(at).expect("a path");
            let what = What::KeptCopy {
                at: at.clone(),
                lost: Vec::new(),
                page: None,
                saved,
            };
            notice(About::File(at), what)
        };
        let life = || notice(About::Vault, What::Overruled(Overruled::Life));
        let went = copy("a.kept-1.outline", None);
        for (went, now, again) in [
            (&went, copy("a.kept-1.outline", Some(WallTime(5))), true),
            (&went, copy("a.kept-2.outline", Some(WallTime(5))), false),
            (&went, life(), false),
            (&life(), life(), false),
        ] {
            assert_eq!(
                told_again(went, std::slice::from_ref(&now)),
                again,
                "{now:?}"
            );
        }
        assert!(!told_again(&went, &[]));
    }

    #[test]
    fn only_an_edit_of_its_own_line_ends_a_note() {
        let (line, other) = (EntityUri::block("l1"), EntityUri::block("l2"));
        let store = |a: u8, b: u8| BTreeMap::from([(line.clone(), a), (other.clone(), b)]);
        let note = notice(About::Line(line.clone()), What::Overruled(Overruled::Life));
        for (back, before_note, after_note, ended) in [
            (true, store(0, 0), store(1, 0), true),
            (true, store(0, 0), store(0, 1), false),
            (true, store(1, 0), store(1, 0), false),
            (false, store(0, 0), store(1, 0), false),
        ] {
            let mut came = Came::default();
            came.back.extend(back.then(|| line.clone()));
            came.landed(&store(0, 0), &before_note);
            came.comes(&note, Vec::new());
            came.landed(&before_note, &after_note);
            assert_eq!(
                came.note_had_its_end(&line),
                ended,
                "{back} {before_note:?} {after_note:?}"
            );
        }
    }

    #[test]
    fn an_answer_waits_for_its_page_only_beside_a_text_without_an_id() {
        for (text, why, waits) in [
            ("", OTHER_PAGE, true),
            ("- w1\n", OTHER_PAGE, true),
            ("#+ID: p1\n- w1\n", OTHER_PAGE, false),
            ("", "no permission", false),
        ] {
            let mut came = Came::default();
            assert!(!came.lost_its_id(why));
            came.page_was_read(text, false);
            assert_eq!(came.lost_its_id(why), waits, "{text:?} {why}");
        }
    }

    #[test]
    fn a_page_is_back_only_until_the_next_start_and_the_next_rest() {
        for (start, rest) in [(false, false), (true, false), (false, true)] {
            let mut came = Came::default();
            came.back_since_start.insert(page_id());
            if start {
                came.crash();
            }
            if rest {
                came.over_rest();
            }
            let back = came.over_rest().back_since_start.contains(&page_id());
            assert_eq!(back, !start && !rest, "{start} {rest}");
        }
    }

    #[test]
    fn a_page_that_went_at_a_start_is_back_only_when_it_lives_at_the_next_one() {
        for form in 0..8 {
            let [deleted, back, live] = [1, 2, 4].map(|bit| form & bit != 0);
            let mut came = Came::default();
            let told = Notice {
                about: About::Vault,
                what: What::GoneAtStart { copies: Vec::new() },
                question: None,
            };
            came.comes(&told, Vec::new());
            if deleted {
                came.deleted.insert(page_id());
            }
            if back {
                came.back_since_start.insert(page_id());
            }
            came.crash();
            came.started(live);
            assert_eq!(
                !came.went_then_lived.is_empty(),
                live && (deleted || back),
                "{form}"
            );
        }
    }

    #[test]
    fn only_the_answer_of_the_user_to_the_standing_question_ends_it() {
        let saw = |text: &str| Versions {
            file: Some(TextHash::of(text)),
            page: None,
        };
        let asked = Asked::Page(EntityUri::block("p1"));
        let question = Notice {
            question: Some(Question {
                asked: asked.clone(),
                choices: vec![Choice::RewriteFromStore],
                saw: saw("a"),
            }),
            ..notice(
                About::Page(EntityUri::block("p1")),
                What::NoFile(WhyNoFile::GoneWithNews),
            )
        };
        for (by, text, stands, ended) in [
            (By::User, "a", true, true),
            (By::User, "b", true, false),
            (By::User, "a", false, false),
            (By::Agent("x".into()), "a", true, false),
        ] {
            let mut came = Came::default();
            came.comes(&question, Vec::new());
            let standing = Vec::from_iter(stands.then(|| question.clone()));
            let answer = Answer {
                choice: Choice::RewriteFromStore,
                saw: saw(text),
                by: by.clone(),
            };
            assert_eq!(
                came.answered(&standing, &asked, &answer),
                ended,
                "{by:?} {text} {stands}"
            );
        }
    }

    #[test]
    fn a_slot_is_held_over_a_rest_only_until_a_read_of_it_is_good() {
        let slot = |name: &str| SlotName(format!(".holon/slots/{name}"));
        let why = holon_file_sync::types::Reason("no".into());
        let mut came = Came::default();
        came.asked(1, Holds::Slot(slot("s1")), Duration::ZERO);
        came.held.extend([Holds::Slot(slot("s2")), Holds::Page]);
        came.looked(1, &Reply::ReadSlot(DiskSeen::Unreadable(why)), |_| None);
        came.over_rest();
        assert!(came.holds_slot(&slot("s1"), Duration::ZERO).is_some());
        assert!(came.holds_slot(&slot("s2"), Duration::ZERO).is_none());
        let good = holon_file_sync::types::Shown {
            young: false,
            text: "".into(),
            stamp: holon_file_sync::types::Stamp {
                modified_ns: 1,
                size: 0,
                inode: 1,
            },
        };
        came.looked(1, &Reply::ReadSlot(DiskSeen::Text(good)), |_| None);
        assert!(came.holds_slot(&slot("s1"), Duration::ZERO).is_none());
    }

    #[test]
    fn a_job_over_its_limit_holds_a_slot_until_it_ends() {
        for (began, ended, holds) in [(5, false, true), (6, false, false), (5, true, false)] {
            let mut came = Came::default();
            let job = Job::WriteOut(page_id());
            came.job_began(EffectId(1), &job, Duration::from_secs(began));
            if ended {
                came.job_ended(EffectId(1));
            }
            let slot = SlotName(".holon/slots/s1".into());
            let held = came.holds_slot(&slot, Duration::from_secs(15));
            assert_eq!(held.is_some(), holds, "{began} {ended}");
        }
    }

    /// The kind of the job, its age and a job that ended.
    #[test]
    fn a_job_hangs_after_its_limit_also_without_one_long_call() {
        let page = || Job::WriteOut(page_id());
        let short = Duration::from_secs(5);
        let after = |why, began, ended| {
            let mut came = Came::default();
            came.job_began(EffectId(1), &page(), Duration::from_secs(began));
            if ended {
                came.job_ended(EffectId(1));
            }
            came.over_rest();
            came.has_failed(why, short, Duration::from_secs(15))
        };
        assert!(after("WriteOut hangs", 5, false));
        assert!(!after("WriteOut hangs", 6, false));
        assert!(!after("WriteOut hangs", 5, true));
        assert!(!after("GiveAnswer hangs", 5, false));
    }

    #[test]
    fn the_folder_was_gone_only_when_a_step_or_a_call_found_it_so() {
        let found = |seen: DiskSeen| {
            let mut came = Came::default();
            came.asked(1, Holds::Page, Duration::ZERO);
            came.failed(1, &Reply::Read(seen));
            came.found_no_folder()
        };
        let why = holon_file_sync::types::Reason("no".into());
        assert!(found(DiskSeen::FolderNotPresent));
        assert!(!found(DiskSeen::Unreadable(why)));
    }

    #[test]
    fn only_a_line_that_a_program_typed_in_a_slot_ends_its_note() {
        let page = |a: &str, b: &str| format!("#+ID: p1\n#+TITLE: a\n- {a} <<l1>>\n- {b} <<l2>>\n");
        let line = EntityUri::block("l1");
        for (now, ended) in [
            (page("w3", "w2"), true),
            (page("w1", "w3"), false),
            (page("w1", "w2"), false),
        ] {
            let mut came = Came::default();
            came.back.insert(line.clone());
            came.comes(
                &notice(About::Line(line.clone()), What::Overruled(Overruled::Life)),
                Vec::new(),
            );
            came.slot_was_read(&now, &page("w1", "w2"));
            assert_eq!(came.note_had_its_end(&line), ended, "{now}");
        }
    }

    #[test]
    fn a_second_name_stands_until_a_look_finds_it_gone() {
        let slot = SlotName(".holon/slots/s1".into());
        let why = || holon_file_sync::types::Reason("no".into());
        for (next, stands) in [
            (SlotSeen::Unreadable(why()), true),
            (SlotSeen::Empty, false),
        ] {
            let mut came = Came::default();
            came.asked(1, Holds::Slot(slot.clone()), Duration::ZERO);
            assert!(!came.second_name.contains(&slot));
            let stamp = holon_file_sync::types::Stamp {
                modified_ns: 1,
                size: 1,
                inode: 1,
            };
            came.looked(1, &Reply::LookAtSlot(SlotSeen::SecondName(stamp)), |_| None);
            came.looked(1, &Reply::LookAtSlot(next), |_| None);
            assert_eq!(came.second_name.contains(&slot), stands);
        }
    }
}
