//! What the end of each effect writes into the net. All of it goes out as
//! the outputs of the effect, so the executor commits it in one step.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use holon_net::exec::Content;

use super::EffectId;
use super::FileSync;
use super::Pending;
use super::Reached;
use super::Row;
use super::Running;
use super::Saved;
use super::TextRead;
use super::Work;
use super::def::*;
use super::file_key;
use super::is_repaired;
use super::is_written_over;
use super::ms;
use super::no_file_row;
use super::places::*;
use super::stamp_only;
use super::whereis::Told;
use super::whereis::WhereIs;
use super::whereis::the_one_with_stamp;
use super::with;
use crate::decide::After;
use crate::decide::Asked;
use crate::decide::Begun;
use crate::decide::Job;
use crate::decide::holon_took_off;
use crate::decide::known_text;
use crate::decide::new_text;
use crate::decide::refused_name;
use crate::decide::renamed;
use crate::decide::shown;
use crate::decide::slot_was_read;
use crate::file_port::DiskSeen;
use crate::file_port::FileChange;
use crate::file_port::ListError;
use crate::file_port::Listed;
use crate::file_port::ListedKind;
use crate::file_port::Listing;
use crate::file_port::SlotEnd;
use crate::file_port::SlotName;
use crate::file_port::SlotSeen;
use crate::job::Carried;
use crate::job::End;
use crate::job::JobEnd;
use crate::job::Names;
use crate::job::PageSeen;
use crate::job::TailBefore;
use crate::listing::Known;
use crate::notice::Choice;
use crate::record::Base;
use crate::record::Cause;
use crate::record::FileRecord;
use crate::record::Held;
use crate::record::Hidden;
use crate::record::Holds;
use crate::record::LineMark;
use crate::record::NoFile;
use crate::record::OtherMarks;
use crate::record::RecordChange;
use crate::record::Refusal;
use crate::record::Row as Holder;
use crate::record::SlotRow;
use crate::record::TakenText;
use crate::record::Wait;
use crate::record::WhyNoFile;
use crate::run::names_of;
use crate::store_port::StoreDoc;
use crate::types::ChangeNo;
use crate::types::FileKey;
use crate::types::LineId;
use crate::types::PageId;
use crate::types::Reason;
use crate::types::Shown;
use crate::types::Stamp;
use crate::types::TextHash;

/// The next try after a failure.
pub const RETRY_MS: i64 = 5_000;
/// The longest stop inside one save that was measured is 212 ms.
const TAIL_STANDS_MS: i64 = 1_000;
const TAIL_LATEST_MS: i64 = 5_000;

/// Times in ms awake.
#[derive(Debug, Clone, Copy)]
pub(super) struct TailWait {
    stamp: Stamp,
    text: TextHash,
    /// This text stands since then.
    since: i64,
    /// The last lines are missing since then.
    first: i64,
}

impl TailWait {
    fn until(&self) -> i64 {
        let latest = planted_faults::fault!(
            "holon-file-sync::a-page-without-its-last-lines-waits-as-long-as-a-program-writes",
            self.first + TAIL_LATEST_MS,
            i64::MAX
        );
        latest.min(self.since + TAIL_STANDS_MS)
    }

    pub(super) fn before(&self, now: i64) -> Option<TailBefore> {
        if planted_faults::fault!(
            "holon-file-sync::a-page-without-its-last-lines-waits-as-long-as-a-program-writes",
            now >= self.first + TAIL_LATEST_MS,
            false
        ) {
            return Some(TailBefore::Long);
        }
        planted_faults::fault!(
            "holon-file-sync::a-deletion-of-the-last-lines-never-comes",
            now >= self.since + TAIL_STANDS_MS,
            false
        )
        .then_some(TailBefore::Stood(self.text))
    }
}
/// How long a program can still write into a page that Holon wrote.
pub const SETTLE_MS: i64 = 1_000;
pub const SCAN_MS: i64 = 300_000;
pub const SCAN_UNWATCHED_MS: i64 = 60_000;
/// The least time between two tries of a write that the disk refused for good:
/// a try can touch the folder, and a touch can bring a listing. See [`rarer`].
const REFUSED_WRITE_MS: i64 = 60_000;
/// The least time between two tries of all pages without a file: while files
/// arrive, a listing comes each second. See [`FileSync::homeless_from`].
const HOMELESS_TRY_MS: i64 = 60_000;
/// Files that arrive one after the other share their listings.
pub const SCAN_AGAIN_MS: i64 = 1_000;
/// The looks at a slot after its last change; later ones come each
/// [`SLOT_KEPT_MS`].
const SLOT_LOOKS_MS: [i64; 3] = [1_000, 300_000, SLOT_KEPT_MS];
/// shortcut: when programs save into two slots of a page all the time, the
/// order of the saves counts no more after so many jobs; the order of the reads
/// of all slots in one job when a user loses a line by this.
pub(super) const SLOT_TURNS: u32 = 10;

/// The time to the next try: each one waits two times as long. `waited`: from
/// the first try to the last one.
fn rarer(waited: i64, least: i64) -> i64 {
    let longest = planted_faults::fault!(
        "holon-file-sync::the-tries-of-a-page-without-a-file-get-rarer-without-an-end",
        SCAN_MS,
        i64::MAX
    );
    (waited + least).min(longest)
}

fn disk_refuses(record: &FileRecord) -> bool {
    record
        .refusal
        .as_ref()
        .is_some_and(|r| matches!(r.cause, Cause::DiskRefuses(_)))
}

fn hint(file: &str) -> Row {
    (FILE_HINT, file.to_string(), Content::new())
}

pub(super) fn pool_of(transition: &str) -> Option<&'static str> {
    match transition {
        LOOK | LOOK_SLOT => Some(LOOKS),
        TAKE_IN | WRITE_OUT | TAKE_SLOT | GIVE_ANSWER | REMOVE_SLOT | PROVE_SCAN | PAGE_LOST => {
            Some(ONE_CHANGE)
        }
        SAVE_RECORDS => Some(SAVES),
        FOLLOW => Some(FOLLOWS),
        _ => None,
    }
}

/// How Holon knows a text of a page that a person saved.
#[derive(Clone, Copy)]
enum Newer<'a> {
    Look {
        by_holon: bool,
    },
    /// The write of Holon that made this record took it off the path.
    CameOff(Option<&'a FileRecord>),
}

/// The person put the last common text back over `read`, which has no word of
/// its own. The text can have the time of its first save.
fn last_common_is_back(read: &TextRead, back: &Shown) -> bool {
    let old = read.record.as_ref().and_then(|old| known_text(&old.base));
    let common = BTreeSet::from_iter(back.text.split_whitespace());
    old.as_ref() == Some(&back.text)
        && planted_faults::fault!(
            "holon-file-sync::a-text-that-was-read-ends-with-its-word-when-the-last-common-one-is-back",
            read.shown
                .text
                .split_whitespace()
                .all(|word| common.contains(word)),
            true
        )
}

/// With this record no line goes, and each replaced text is kept.
fn without_sync(record: Arc<FileRecord>) -> Arc<FileRecord> {
    Arc::new(FileRecord {
        base: Base::None,
        store: None,
        ..FileRecord::clone(&record)
    })
}

pub(super) fn is_below(file: &FileKey, folder: &str) -> bool {
    folder.is_empty()
        || (file.folder().strip_prefix(folder))
            .is_some_and(|below| below.is_empty() || below.starts_with('/'))
}

impl FileSync {
    pub(super) fn at_ms(&self, after_ms: i64) -> String {
        self.at(after_ms)
    }

    /// When a call that failed is made again.
    fn retry_at(&self) -> String {
        self.at(planted_faults::fault!(
            "holon-file-sync::a-call-that-failed-is-made-again-at-once",
            RETRY_MS,
            0
        ))
    }

    /// When a call that got no result is made again: each time it waits two
    /// times as long. `since`: the end of the first one that asked the same.
    fn try_at(&self, since: i64) -> String {
        let waited = planted_faults::fault!(
            "holon-file-sync::a-job-without-a-result-is-tried-each-5-seconds",
            ms(self.now.awake) - since,
            0
        );
        let longest = planted_faults::fault!(
            "holon-file-sync::the-tries-of-a-job-get-rarer-without-an-end",
            SCAN_MS,
            i64::MAX
        );
        self.at((waited + RETRY_MS).min(longest))
    }

    /// A look has the same rule as a job.
    fn look_again_at(&self, since: i64) -> String {
        planted_faults::fault!(
            "holon-file-sync::a-file-that-nobody-can-read-is-looked-at-each-5-seconds",
            planted_faults::fault!(
                "holon-file-sync::a-file-that-nobody-can-read-is-never-looked-at-again",
                self.try_at(since),
                i64::MAX.to_string()
            ),
            self.at(RETRY_MS)
        )
    }

    fn at(&self, after_ms: i64) -> String {
        (ms(self.now.awake) + after_ms).to_string()
    }

    /// Counts the file at the pages that its text names now.
    fn shows(&mut self, file: &FileKey, names: Option<Names>) -> Vec<Row> {
        let pages = |names: &Option<Names>| names.as_ref().map(Names::pages).unwrap_or_default();
        let now = pages(&names);
        let before = pages(&match names {
            Some(names) => self.names.insert(file.clone(), names),
            None => self.names.remove(file),
        });
        self.path_changed(file);
        let mut rows = Vec::new();
        for page in before.symmetric_difference(&now) {
            // Also when a file goes: a refused copy can have become the page's
            // file.
            if self.token(HELD, page.as_str()).is_some() {
                rows.push((
                    HELD,
                    page.as_str().to_string(),
                    content([("at", String::new())]),
                ));
            }
            let files = self.shown.entry(page.clone()).or_default();
            if now.contains(page) {
                files.insert(file.clone());
            } else {
                files.remove(file);
            }
            rows.push(self.shown_row(page));
        }
        rows
    }

    fn shown_row(&self, page: &PageId) -> Row {
        let files = self.shown.get(page).into_iter().flatten();
        // The text of a page names its own id too.
        let is_its_file = |file: &FileKey| {
            planted_faults::fault!(
                "holon-file-sync::a-copy-of-a-page-shows-it-as-a-line",
                self.shown
                    .get(page)
                    .is_some_and(|files| files.contains(file)),
                false
            )
        };
        let lines =
            self.holders
                .get(page)
                .into_iter()
                .flatten()
                .filter_map(|holder| match holder {
                    Holder::OnDisk(file) if !is_its_file(file) => Some(file.as_str()),
                    _ => None,
                });
        let row = [
            (
                "files",
                Vec::from_iter(files.map(FileKey::as_str)).join("\n"),
            ),
            ("lines", Vec::from_iter(lines).join("\n")),
        ];
        (SHOWN, page.as_str().to_string(), content(row))
    }

    /// The text of the file has these lines now. Only a page with a home can be
    /// asked for as a line.
    fn shows_lines(&mut self, file: &FileKey, lines: BTreeSet<LineId>) -> Vec<Row> {
        let holder = Holder::OnDisk(file.clone());
        let before = self.named_in.get(&holder).cloned().unwrap_or_default();
        self.names_lines(holder, lines.clone());
        (before.symmetric_difference(&lines))
            .filter(|line| self.token(HOME, line.as_str()).is_some())
            .map(|line| self.shown_row(line))
            .collect()
    }

    /// The file was there and is gone, or it is no file any more of a page that
    /// it named.
    fn leaves(&self, file: &FileKey, disk: &DiskSeen, names: Option<&Names>) -> bool {
        let pages = |names: Option<&Names>| names.map(Names::pages).unwrap_or_default();
        let was_there = || {
            let known =
                self.records.contains_key(file) || self.token(LISTED, file.as_str()).is_some();
            let gone_before =
                self.text_of(ON_DISK, file.as_str(), "seen").as_deref() == Some("gone");
            // A new file without an id can have another path now.
            let was_read = planted_faults::fault!(
                "holon-file-sync::a-new-file-without-an-id-that-went-is-looked-for-by-no-listing",
                self.texts_read.contains_key(file),
                false
            );
            (known || was_read) && !gone_before
                || planted_faults::fault!(
                    "holon-file-sync::a-new-file-that-goes-before-its-first-look-is-no-file-that-went",
                    self.unread.contains(file),
                    false
                )
        };
        // A look that names no page, or none before it in this run, leaves the
        // page to the record.
        let replaced = || match (self.names.get(file), names, self.records.get(file)) {
            (Some(Names::Page(Some(_))), ..) => false,
            (before, Some(Names::Page(Some(now))), Some(r)) => {
                !r.only_refused()
                    && r.page != *now
                    && planted_faults::fault!(
                        "holon-file-sync::a-file-that-showed-no-page-before-another-one-asks-for-no-proof",
                        true,
                        before.is_none()
                    )
            }
            _ => false,
        };
        !pages(self.names.get(file)).is_subset(&pages(names))
            || planted_faults::fault!(
                "holon-file-sync::a-file-that-got-another-page-while-the-app-was-off-asks-for-no-proof",
                replaced(),
                false
            )
            || matches!(disk, DiskSeen::Gone(_)) && was_there()
    }

    /// A page can have lost its last file now. The rows come before the ones
    /// that say so: a late end writes them one by one.
    pub(super) fn left_rows(&self) -> Vec<Row> {
        let left = content([("at", self.at(0))]);
        let is_newer = planted_faults::fault!(
            "holon-file-sync::the-time-of-a-lock-file-counts-from-the-start-of-the-switch",
            true,
            self.told.switch_runs.is_none()
        );
        let mut rows = Vec::from_iter(is_newer.then(|| (LAST_LEFT, VAULT.to_string(), left)));
        rows.extend(self.owe_proof(PROOF_MS));
        rows
    }

    /// The rows of pages without a file that end with the record of a file that
    /// came back. The base of such a row is not used: the take-in of the file
    /// that came back has no old text to compare with.
    fn pages_with_a_file_again(&self, after: &After) -> Vec<RecordChange> {
        if planted_faults::fault!(
            "holon-file-sync::a-page-that-has-a-file-again-is-told-as-one-without",
            false,
            true
        ) {
            return Vec::new();
        }
        let pages = after.changes.iter().filter_map(|c| match c {
            RecordChange::Record(r) if !matches!(r.base, Base::None) => Some(&r.page),
            _ => None,
        });
        pages
            .filter(|page| self.no_file.contains_key(page) || self.no_file_is_unsaved(page))
            .map(|page| RecordChange::EndNoFile(page.clone()))
            .collect()
    }

    /// The job read the records before another file got this page, and it does
    /// not touch that file: its row is about a time that is over.
    fn has_a_file_beside_the_job(&self, page: &PageId, changes: &[RecordChange]) -> bool {
        let Some(home) = self.home_of(page.as_str()).map(|home| file_key(&home)) else {
            return false;
        };
        let touched = changes.iter().any(|c| match c {
            RecordChange::Record(r) => r.file == home,
            RecordChange::End { file, page: ends } => *file == home && ends == page,
            _ => false,
        });
        let record = (self.unsaved_record(&home)).or_else(|| self.records.get(&home));
        planted_faults::fault!(
            "holon-file-sync::a-late-row-says-that-a-page-with-a-new-file-has-none",
            !touched && record.is_some_and(|r| r.page == *page && !r.only_refused()),
            false
        )
    }

    /// One that is owed already keeps its time.
    pub(super) fn owe_proof(&self, after_ms: i64) -> Option<Row> {
        self.token(PROOF_OWED, VAULT).is_none().then(|| {
            let at = content([("at", self.at(after_ms))]);
            (PROOF_OWED, VAULT.to_string(), at)
        })
    }

    /// For [`crate::listing::Walk`].
    pub(super) fn known_texts(&self) -> Known {
        let hung = self.running.values().filter(|run| run.hung);
        let hung = hung.filter_map(|run| match &run.work {
            Work::Look(file) => Some((file.clone(), None)),
            _ => None,
        });
        self.subjects(ON_DISK)
            .iter()
            .filter_map(|file| {
                let stamp = proof_of(&self.text_of(ON_DISK, file, "stamp")?)?;
                Some((file_key(file), Some(stamp)))
            })
            .chain(planted_faults::fault!(
                "holon-file-sync::a-record-counts-as-a-look-of-this-run",
                Vec::new(),
                (self.records.keys())
                    .filter_map(|file| Some((file.clone(), Some(self.stamp_of_record(file)?))))
                    .collect()
            ))
            .chain(hung)
            .chain(planted_faults::fault!(
                "holon-file-sync::a-listing-that-proves-reads-each-file-that-holon-only-reads",
                Vec::from_iter(
                    (self.subjects(ONLY_READ).iter()).map(|file| (file_key(file), None)),
                ),
                Vec::new()
            ))
            .collect()
    }

    fn stamp_of_record(&self, file: &FileKey) -> Option<Stamp> {
        self.records.get(file)?.sure_stamp()
    }

    /// The file has the text that Holon knows, whoever can read it now. Else it
    /// can be the file of any page. `stamp`: of the listing.
    fn has_known_text(&self, file: &FileKey, stamp: &str) -> bool {
        self.last_stamp(file).is_some_and(|read| read == stamp)
    }

    fn last_stamp(&self, file: &FileKey) -> Option<String> {
        (self.text_of(ON_DISK, file.as_str(), "stamp"))
            .filter(|read| !read.is_empty())
            .or_else(|| self.last_stamps.get(file).cloned())
            .or_else(|| self.stamp_of_record(file).as_ref().map(stamp_text))
    }

    /// See `had` of [`ON_DISK`].
    fn stamp_it_had(&self, file: &FileKey) -> Option<String> {
        let page = &self.records.get(file)?.page;
        let last = self.last_names.get(file).map(|(names, _)| names);
        (last.or_else(|| self.names.get(file)))
            .is_none_or(|names| names.pages().contains(page))
            .then(|| self.last_stamp(file))?
    }

    /// The texts of the listing that count as a look at their files, then the
    /// others: something looked at the file while the listing ran, so its text
    /// can be the older one, and the file gets a look of its own.
    pub(super) fn read_by_listing(
        &self,
        run: &Running,
        end: &mut End,
    ) -> (BTreeMap<FileKey, DiskSeen>, Vec<(FileKey, DiskSeen)>) {
        let End::Scan(Ok(listing)) = end else {
            return Default::default();
        };
        let mut late = std::mem::take(&mut listing.went);
        let listed: BTreeMap<&FileKey, &Stamp> =
            listing.files.iter().map(|l| (&l.file, &l.stamp)).collect();
        let (counts, others): (BTreeMap<_, _>, BTreeMap<_, _>) = std::mem::take(&mut listing.texts)
            .into_iter()
            .partition(|(file, disk)| {
                !run.overtaken
                    && !run.looked.contains(file)
                    && shown(disk).is_some_and(|shown| listed[file] == &shown.stamp)
            });
        listing.texts = counts;
        late.extend(others);
        (listing.texts.clone(), late)
    }

    /// See [`Self::late_text`].
    pub(super) fn listing_read_late(
        &mut self,
        run: &Running,
        file: &FileKey,
        disk: &DiskSeen,
    ) -> Vec<Row> {
        let names = shown(disk).map(|shown| names_of(self.format, file, &shown.text));
        planted_faults::fault!(
            "holon-file-sync::a-text-that-a-listing-read-beside-a-look-goes-with-its-file",
            self.late_text(run, file, disk, names),
            Vec::new()
        )
    }

    /// What a look at the file does, after the listing with this text counted.
    pub(super) fn listing_read(
        &mut self,
        id: EffectId,
        file: &FileKey,
        disk: &DiskSeen,
    ) -> Vec<Row> {
        let text = &shown(disk).expect("only a text counts").text;
        let names = names_of(self.format, file, text);
        self.read_beside(id, file.as_str(), disk, Some(&names));
        let mut rows: Vec<Row> = self.first_look_done(file).into_iter().collect();
        rows.extend(self.disk_seen(file.as_str(), disk, Some(names)));
        rows
    }

    /// What can still have a page. When nothing is left of it, a listing that
    /// began before proves nothing: the page can have a new path since.
    pub(super) fn proof_row(&mut self) -> Vec<Row> {
        let mut rows = Vec::from_iter(self.silent_row());
        let Some(unknown) = self.unknown_row() else {
            return rows;
        };
        let now = self.unknown();
        let before = self.text_of(UNKNOWN, VAULT, "files").unwrap_or_default();
        // It was not read in the listing, also when that one is clean.
        let read_now = (before.lines().map(Told::of_line))
            .any(|told| !told.is_read_soon() && !now.contains(&told));
        let proof = self.token(PROOF, VAULT);
        let clean = proof
            .as_ref()
            .is_none_or(|proof| field(proof, "clean") == "1");
        let spoiled = proof.filter(|_| clean && read_now);
        let owed = !clean || spoiled.is_some() || self.switch_holds();
        rows.extend(spoiled.map(|proof| {
            (
                PROOF,
                VAULT.to_string(),
                with(proof, [("clean", flag(false))]),
            )
        }));
        let read_all = !now.iter().any(Told::is_read_soon);
        self.holds_change |= read_all;
        if read_all && owed {
            rows.extend(planted_faults::fault!(
                "holon-file-sync::no-listing-comes-after-the-last-unread-file-was-read",
                self.owe_proof(0),
                None
            ));
        }
        rows.push(unknown);
        rows
    }

    /// `stamps` of [`UNKNOWN`].
    fn unread_stamps(&self) -> String {
        let stamp = |told: &Told| {
            let file = told.file().filter(|_| !told.is_read_soon());
            file.and_then(|file| self.listed_stamps.get(file))
                .cloned()
                .unwrap_or_default()
        };
        Vec::from_iter(self.unknown().iter().map(stamp)).join("\n")
    }

    /// The record goes to the unread file that is the one of its page
    /// (SAMESTAMP1987), so another page can have the free path. One save has
    /// both changes. A path with a record or a job of its own stays as it is.
    fn record_at_its_unread_file(&self, left: &FileKey) -> Vec<RecordChange> {
        let to = || {
            let record = self.records.get(left).filter(|r| r.open_write.is_none())?;
            let at = the_one_with_stamp(&self.stamp_it_had(left)?, &self.unread_stamps())?;
            let told = self
                .unknown()
                .into_iter()
                .nth(at)
                .expect("each has a stamp");
            // No job starts at a path where a look hangs, so there the page
            // could never go.
            if planted_faults::fault!(
                "holon-file-sync::a-record-goes-to-a-file-whose-read-hangs",
                matches!(told, Told::Hangs(_)),
                false
            ) {
                return None;
            }
            let to = told.file().expect("only a file has a stamp").clone();
            let is_free = self.path_owner(&to).is_none() && !self.job_runs(to.as_str());
            (is_free && self.where_is(&record.page) == WhereIs::MayBeIn(told))
                .then_some((record, to))
        };
        let Some((record, to)) = to() else {
            return Vec::new();
        };
        let page = record.page.clone();
        vec![
            RecordChange::Record(Arc::new(renamed(record, &to, None))),
            RecordChange::End {
                file: left.clone(),
                page,
            },
        ]
    }

    /// A page that Holon deleted claims no path where no file stands: a row
    /// keeps what its record knows, for the file that nobody can read. The job
    /// of the deleted page looks at its slot before.
    fn deleted_page_lets_go(&self, path: &FileKey, run: &Running) -> Option<NoFile> {
        let by = self.path_owner(path)?;
        let is_asked = |(page, asked): (&PageId, &FileKey)| *page != by && asked == path;
        let looked = *run.transition == *WRITE_OUT && run.subject == by.as_str()
            || !self.job_runs(path.as_str())
                && self.text_of(WAITED_PAGE, by.as_str(), "file").as_deref() == Some(path.as_str());
        let stays = match self.where_is(&by) {
            WhereIs::MayBeIn(told) => told.nobody_can_read(),
            WhereIs::Gone(proof) => proof.beside().is_some(),
            _ => false,
        };
        let record = self.records.get(path).filter(|r| super::is_removal(r))?;
        let wanted = self.asked_paths.iter().find(|asked| is_asked(*asked))?.0;
        (looked && stays && self.unsaved_record(path).is_none()).then(|| NoFile {
            page: by.clone(),
            why: WhyNoFile::Replaced {
                by: wanted.clone(),
                at: path.clone(),
            },
            base: record.base.clone(),
            base_file: record.base_file.as_ref().unwrap_or(path).clone(),
            lines: record.lines.clone(),
            // The open removal changes no text of the store.
            store: record
                .store
                .clone()
                .filter(|_| record.being_taken_in.is_none()),
            state: None,
        })
    }

    fn unknown_row(&self) -> Option<Row> {
        let files = Vec::from_iter(self.unknown().iter().map(Told::line));
        let now = [
            ("files", files.join("\n")),
            ("stamps", self.unread_stamps()),
        ];
        (now.iter())
            .any(|(name, now)| self.text_of(UNKNOWN, VAULT, name).unwrap_or_default() != *now)
            .then(|| (UNKNOWN, VAULT.to_string(), content(now)))
    }

    /// See [`UNKNOWN`].
    pub(super) fn unknown(&self) -> BTreeSet<Told> {
        let cannot = &self.told.unreadable;
        // A listing found nothing at the path of the call.
        let holds_nothing = |file: &FileKey| {
            planted_faults::fault!(
                "holon-file-sync::a-call-that-hangs-at-an-empty-path-can-have-a-page",
                self.told.went.contains(file) && self.look_hangs(file.as_str()),
                false
            )
        };
        let unread = (self.unread.iter())
            .filter(|file| !cannot.contains_key(*file) && !holds_nothing(file))
            .filter_map(|file| {
                if self.placeholders.contains(file) {
                    Some(Told::Placeholder(file.clone()))
                } else if self.look_hangs(file.as_str()) {
                    Some(Told::Hangs(file.clone()))
                } else {
                    self.can_have_an_id_of_another(file)
                        .then(|| Told::NotRead(file.clone()))
                }
            });
        let can_have_any = |file: &&FileKey| {
            let new = planted_faults::fault!(
                "holon-file-sync::an-unread-file-with-another-text-keeps-its-old-page",
                self.told.other_text.contains(*file),
                false
            );
            // Such a copy is no file of its page, so its take-in never gives a
            // line of it a place: the time of an unread place ends that wait.
            let copy_with_a_page_as_line = planted_faults::fault!(
                "holon-file-sync::a-page-waits-for-ever-for-the-line-in-a-copy-that-nobody-can-read",
                self.records.get(*file).is_some_and(|r| r.only_refused())
                    && self.shows_a_page_as_line(file),
                false
            );
            !self.sync_conflicts.contains(*file)
                && (new || copy_with_a_page_as_line || !self.records.contains_key(*file))
        };
        let closed = self
            .told
            .folders
            .iter()
            .map(|u| Told::Closed(u.folder.clone()));
        unread
            .chain(
                cannot
                    .keys()
                    .filter(can_have_any)
                    .cloned()
                    .map(Told::CannotRead),
            )
            .chain(closed)
            .chain(self.told.switch_runs.clone().map(Told::SwitchRuns))
            .collect()
    }

    /// The last text of the file has a page of another file as one of its
    /// lines.
    fn shows_a_page_as_line(&self, file: &FileKey) -> bool {
        let lines = self.named_in.get(&Holder::OnDisk(file.clone()));
        let own = self.names.get(file).map(Names::pages).unwrap_or_default();
        lines.into_iter().flatten().any(|line| {
            !own.contains(line)
                && (self.no_file.contains_key(line) || self.token(HOME, line.as_str()).is_some())
        })
    }

    /// The first listing of a run can find a placeholder, long before one
    /// proves anything.
    fn silent_row(&self) -> Option<Row> {
        let now = Vec::from_iter(self.silent().into_iter().map(FileKey::as_str)).join("\n");
        let before = self.text_of(SILENT_FILES, VAULT, "files");
        (before.unwrap_or_default() != now
            && planted_faults::fault!(
                "holon-file-sync::a-placeholder-is-known-only-after-a-listing-that-proves",
                true,
                self.token(PROOF, VAULT).is_some()
            ))
        .then(|| (SILENT_FILES, VAULT.to_string(), content([("files", now)])))
    }

    /// See [`crate::job::Given::silent`].
    fn silent(&self) -> BTreeSet<&FileKey> {
        let closed = |file: &&FileKey| self.told.folders.iter().any(|u| is_below(file, &u.folder));
        let in_closed = planted_faults::fault!(
            "holon-file-sync::a-line-waits-for-ever-for-a-file-in-a-folder-that-nobody-can-list",
            Some(self.records.keys().filter(closed)),
            None
        );
        (self.placeholders.iter())
            .chain(in_closed.into_iter().flatten())
            .collect()
    }

    /// The last listing has a file that shows this page.
    fn is_shown(&self, page: &PageId) -> bool {
        self.is_shown_in(&self.listing, page)
    }

    fn is_shown_in(&self, there: &BTreeSet<FileKey>, page: &PageId) -> bool {
        let shown = self.shown.get(page);
        shown.is_some_and(|files| !files.is_disjoint(there))
    }

    /// The ids of a file that Holon only reads come from its path.
    fn can_have_an_id_of_another(&self, file: &FileKey) -> bool {
        planted_faults::fault!(
            "holon-file-sync::a-page-that-goes-waits-for-the-files-that-holon-only-reads",
            self.format.writes(file),
            true
        )
    }

    /// Such a file does not tell that the vault is there: a drive that went can
    /// leave its placeholders.
    fn cannot_be_read(&self, file: &FileKey) -> bool {
        // Beside a job that hangs, a listing still reads the file.
        let hangs = |run: &Running| {
            run.hung
                && planted_faults::fault!(
                    "holon-file-sync::a-file-whose-write-hangs-counts-as-one-that-nobody-can-read",
                    matches!(&run.work, Work::Look(at) if at == file),
                    run.key == file.as_str()
                )
        };
        planted_faults::fault!(
            "holon-file-sync::a-file-that-nobody-can-read-shows-that-the-others-were-deleted",
            self.placeholders.contains(file)
                || self.told.unreadable.contains_key(file)
                || self.told.folders.iter().any(|u| is_below(file, &u.folder))
                || self.unread.contains(file) && self.running.values().any(hangs),
            false
        )
    }

    /// One of these files is the file of the page. At the path of a page that
    /// went with all others, only a look tells whose file stands there.
    fn known_is_there(&self, there: &BTreeSet<FileKey>, record: &FileRecord) -> bool {
        let of_other_page = matches!(self.names.get(&record.file),
            Some(Names::Page(Some(page))) if *page != record.page);
        let at_its_path = there.contains(&record.file)
            && planted_faults::fault!(
                "holon-file-sync::the-file-of-another-page-ends-the-emptied-vault",
                !of_other_page && !self.gone_together.pages.contains_key(&record.page),
                true
            );
        at_its_path || self.is_shown_in(there, &record.page)
    }

    fn known_records(&self) -> impl Iterator<Item = &FileRecord> {
        let any = planted_faults::fault!(
            "holon-file-sync::a-new-file-in-an-emptied-vault-proves-the-other-pages-gone",
            self.listing.is_empty(),
            true
        );
        (self.records.values().map(Arc::as_ref))
            .filter(|r| !matches!(r.base, Base::None))
            .filter(move |r| any || self.known_files.contains(&r.file))
    }

    fn a_known_one_is_there(&self) -> bool {
        // Also a page without a record: Holon deleted it with its file.
        // shortcut: only the memory has the pages of the last start, so a start
        // after the deletion does not know the page; a saved row when that is
        // met.
        let stood = self.stood.iter().filter(|page| {
            planted_faults::fault!(
                "holon-file-sync::a-new-page-of-an-emptied-vault-is-a-known-one-after-a-start",
                !self.new_in_emptied.contains(*page),
                true
            )
        });
        let stood = planted_faults::fault!(
            "holon-file-sync::a-page-that-went-with-its-file-and-is-back-is-no-known-one",
            Some(stood),
            None
        );
        let no_file = planted_faults::fault!(
            "holon-file-sync::a-page-without-a-file-that-is-back-at-another-path-is-no-known-one",
            Some(self.no_file.keys()),
            None
        );
        let mut there = self.listing.clone();
        there.retain(|file| !self.cannot_be_read(file));
        self.known_records().any(|r| self.known_is_there(&there, r))
            || (self.gone_together.pages.keys())
                .chain(no_file.into_iter().flatten())
                .chain(stood.into_iter().flatten())
                .any(|page| self.is_shown_in(&there, page))
    }

    /// Their records tell it only as long as they have a file.
    pub(super) fn came_into_emptied(&mut self) {
        if !self.gone_together.none_left {
            return;
        }
        let new = (self.records.values())
            .filter(|r| !self.known_files.contains(&r.file))
            .map(|r| r.page.clone());
        self.new_in_emptied = new.collect();
    }

    /// Files went together when a listing finds no file of a known page that
    /// can be read, and Holon itself did not take them off. Their pages stay.
    /// These rows come before the ones that let a page go.
    fn all_can_be_gone(&mut self) -> Vec<Row> {
        // With a file there, one that is read soon can be a known one.
        let read_soon = self.unread.iter().any(|file| {
            !self.cannot_be_read(file)
                && planted_faults::fault!(
                    "holon-file-sync::files-that-went-together-beside-unread-recipes-count-as-deleted",
                    self.can_have_an_id_of_another(file),
                    true
                )
        });
        if read_soon && !self.listing.is_empty() || self.a_known_one_is_there() {
            return Vec::new();
        }
        // Holon itself took the file off, also when it had the path of another
        // page.
        let by_holon = |r: &FileRecord| {
            r.open_write.is_some()
                || planted_faults::fault!(
                    "holon-file-sync::a-page-whose-file-holon-took-off-went-with-all",
                    self.slots
                        .values()
                        .any(|s| holon_took_off(s, &r.page, &r.base)),
                    false
                )
        };
        let unread = self.unread_stamps();
        let moved = |r: &FileRecord| {
            planted_faults::fault!(
                "holon-file-sync::unread-files-that-moved-together-count-as-gone",
                (self.stamp_it_had(&r.file))
                    .is_some_and(|had| the_one_with_stamp(&had, &unread).is_some()),
                false
            )
        };
        let mut went: Vec<(PageId, FileKey)> = (self.known_records())
            .filter(|r| !self.gone_together.pages.contains_key(&r.page) && !by_holon(r))
            .filter(|r| !self.known_is_there(&self.listing, r) && !moved(r))
            .map(|r| (r.page.clone(), r.file.clone()))
            .collect();
        if went.is_empty() {
            return Vec::new();
        }
        // The file of another page was seen at its path before this listing.
        let replaced = self.no_file.values().filter_map(|row| match &row.why {
            WhyNoFile::Replaced { at, .. } if !self.is_shown(&row.page) => {
                Some((row.page.clone(), at.clone()))
            }
            _ => None,
        });
        went.extend(planted_faults::fault!(
            "holon-file-sync::a-replaced-page-is-not-named-with-the-files-that-went-together",
            replaced.collect::<Vec<_>>(),
            Vec::new()
        ));
        self.gone_together.pages.extend(went);
        self.gone_together.none_left = true;
        self.save_gone_together()
    }

    fn save_gone_together(&mut self) -> Vec<Row> {
        let saved = planted_faults::fault!(
            "holon-file-sync::a-start-forgets-the-files-that-went-together",
            vec![RecordChange::GoneTogether(self.gone_together.clone())],
            Vec::new()
        );
        let mut rows = self.pending_rows(NOTES, saved.into());
        rows.push(self.none_left_row());
        rows
    }

    pub(super) fn none_left_row(&self) -> Row {
        let pages = Vec::from_iter(self.gone_together.pages.keys().map(PageId::as_str));
        let row = [
            ("pending", flag(self.gone_together.none_left)),
            ("pages", pages.join("\n")),
        ];
        (NONE_LEFT, VAULT.to_string(), content(row))
    }

    /// The page has no record and no row any more.
    pub(super) fn together_ends(&mut self, page: &PageId) -> Vec<Row> {
        if self.gone_together.pages.remove(page).is_none() {
            return Vec::new();
        }
        self.emptied_ends();
        self.save_gone_together()
    }

    /// The person deleted each page that went, so a new page gets a file. The
    /// mark of a deleted page stays until its file is back.
    fn emptied_ends(&mut self) -> bool {
        let ends = self.gone_together.none_left
            && planted_faults::fault!(
                "holon-file-sync::the-vault-stays-emptied-after-its-last-page-went",
                self.gone_together
                    .pages
                    .keys()
                    .all(|page| self.absent.contains(page)),
                false
            );
        self.gone_together.none_left &= !ends;
        ends
    }

    /// Files of these pages are there again. Their absence was decided, and a
    /// next one is a new one.
    fn together_no_more(&mut self, pages: BTreeSet<PageId>) -> Vec<Row> {
        let pages = planted_faults::fault!(
            "holon-file-sync::the-first-file-that-is-back-ends-the-mark-of-all-pages",
            pages,
            self.gone_together.pages.keys().cloned().collect()
        );
        let waits = pages
            .iter()
            .filter_map(|page| self.went_no_more(page))
            .collect();
        self.gone_together.none_left = false;
        self.mark_ends(waits)
    }

    fn went_no_more(&mut self, page: &PageId) -> Option<Row> {
        self.gone_together.pages.remove(page);
        let wait = self.token(WAITED_LOST, page.as_str())?;
        // It holds nothing: no page has this number of a change.
        let again = planted_faults::fault!(
            "holon-file-sync::the-wait-of-an-emptied-vault-holds-the-next-loss-of-the-page",
            with(wait, [("page_no", "-1".into())]),
            wait
        );
        Some((WAITED_LOST, page.as_str().to_string(), again))
    }

    /// A call that hung can tell only after the listing that Holon itself took
    /// the file off: its page did not go with all others, and gets a file
    /// again.
    fn holon_took_it(&mut self, slot: &SlotRow) -> Vec<Row> {
        let Holds::Other(page) = &slot.holds else {
            return Vec::new();
        };
        let by_holon =
            (self.records.values()).any(|r| r.page == *page && holon_took_off(slot, page, &r.base));
        if !self.gone_together.pages.contains_key(page)
            || planted_faults::fault!(
                "holon-file-sync::a-page-went-with-all-when-a-late-end-says-that-holon-took-its-file",
                !by_holon,
                true
            )
        {
            return Vec::new();
        }
        let waits = Vec::from_iter(self.went_no_more(page));
        self.gone_together.none_left &= !self.gone_together.pages.is_empty();
        self.mark_ends(waits)
    }

    /// A late end writes the rows one by one: with its mark and without its
    /// wait the page would go.
    fn mark_ends(&mut self, waits: Vec<Row>) -> Vec<Row> {
        let mark = self.save_gone_together();
        planted_faults::fault!(
            "holon-file-sync::a-page-loses-its-wait-before-its-mark",
            [mark, waits],
            [waits, mark]
        )
        .concat()
    }

    /// A listing found these files, or could not list their folder.
    fn vault_has(&mut self, files: BTreeSet<FileKey>) -> Vec<Row> {
        self.listing = files;
        let back: BTreeSet<PageId> = (self.gone_together.pages.keys())
            .filter(|page| self.is_shown(page))
            .cloned()
            .collect();
        let mut rows = Vec::new();
        if !back.is_empty() {
            rows.extend(self.together_no_more(back));
        }
        rows.extend(self.a_known_one_can_be_back());
        rows
    }

    fn a_known_one_can_be_back(&mut self) -> Vec<Row> {
        let mut rows = Vec::new();
        let none_known =
            self.gone_together.pages.is_empty() && self.known_records().next().is_none();
        if none_known || self.a_known_one_is_there() {
            let went = self.gone_together.pages.values();
            // The file of a page can have moved, and no look saw it there yet.
            self.known_files.retain(|file| {
                planted_faults::fault!(
                    "holon-file-sync::a-file-that-a-person-moved-is-no-known-one",
                    self.records.contains_key(file),
                    false
                )
            });
            (self.known_files).extend(self.listing.iter().chain(went).cloned());
            if self.gone_together.none_left {
                self.gone_together.none_left = false;
                rows.extend(self.save_gone_together());
            }
        }
        rows
    }

    fn disk_row(&self, file: &str, disk: &DiskSeen) -> Row {
        let look = self.num_of(ON_DISK, file, "look").unwrap_or(0) + 1;
        let backlog = look == 1
            && (self.phase() == crate::types::Phase::Start
                || planted_faults::fault!(
                    "holon-file-sync::a-recipe-read-after-the-start-goes-before-the-edits",
                    self.is_only_read(file),
                    false
                ));
        let page = match self.names.get(&file_key(file)) {
            Some(Names::Page(Some(page))) if shown(disk).is_some() => page.as_str().to_string(),
            _ => String::new(),
        };
        let key = file_key(file);
        let before = self.text_before(&key, &seen(disk), &stamp(disk), &page);
        let had = matches!(disk, DiskSeen::Gone(_))
            .then(|| self.stamp_it_had(&key))
            .flatten();
        let went = page.is_empty()
            && shown(disk).is_some()
            && (self.text_of(ON_DISK, file, "seen").as_deref() == Some("gone")
                || self.text_of(ON_DISK, file, "went").as_deref() == Some("1"));
        (
            ON_DISK,
            file.to_string(),
            with(
                content([
                    (
                        "seen",
                        planted_faults::fault!(
                            "holon-file-sync::a-text-that-was-refused-in-another-file-counts-as-synced",
                            seen(disk),
                            (self.records.values())
                                .filter(|r| r.only_refused() && r.file.as_str() != file)
                                .find(|r| {
                                    let saw = self.text_of(RECORD, r.file.as_str(), "refused_saw");
                                    saw == Some(seen(disk))
                                })
                                .and_then(|_| self.text_of(RECORD, file, "base"))
                                .unwrap_or_else(|| seen(disk))
                        ),
                    ),
                    ("stamp", stamp(disk)),
                    ("look", look.to_string()),
                    ("backlog", flag(backlog)),
                    ("page", page),
                    ("went", flag(went)),
                    ("had", had.unwrap_or_default()),
                ]),
                before,
            ),
        )
    }

    /// The first text of `texts_read` that the path does not show any more,
    /// also not as an older text of the same page.
    fn text_before(
        &self,
        file: &FileKey,
        now: &str,
        at: &str,
        page: &str,
    ) -> [(&'static str, String); 2] {
        // The job takes the later text of the path (`text_read_before`).
        let is_later = |read: &TextRead| {
            !at.is_empty()
                && read.shown.stamp.modified_ns < stamp_of(at).modified_ns
                && self.records.get(file).and_then(|r| r.written_by_holon()) != Some(stamp_of(at))
        };
        let damaged = matches!(self.names.get(file), Some(Names::Damaged(_)));
        // A damaged text can come back with an older time than the last sync.
        let over = |read: &TextRead| {
            read.over
                && planted_faults::fault!(
                    "holon-file-sync::an-earlier-text-is-asked-for-beside-a-later-cut-one-for-ever",
                    !is_later(read),
                    true
                )
                && planted_faults::fault!(
                    "holon-file-sync::a-damaged-old-text-at-its-path-is-taken-in-without-end",
                    !damaged || read.seen() != now,
                    true
                )
        };
        let before = self
            .texts_read
            .get(file)
            .into_iter()
            .flatten()
            .find(|read| {
                now == "gone"
                    || over(read)
                    || !damaged
                        && match &read.page {
                            Some(of) => of.as_str() != page,
                            None => !same_text(now, &read.seen()),
                        }
            });
        let of = before.and_then(|read| read.page.as_ref());
        [
            ("before", before.map_or_else(String::new, TextRead::seen)),
            (
                "before_page",
                of.map_or_else(String::new, |page| page.as_str().to_string()),
            ),
        ]
    }

    pub(super) fn is_refused(&self, file: &FileKey, text: &str) -> bool {
        self.text_of(RECORD, file.as_str(), "refused_saw")
            .is_some_and(|refused| shows_refused(&refused, text))
    }

    /// The row of [`FileSync::copies_untold`] is still the one of now.
    pub(super) fn copy_is_untold(&self, file: &FileKey) -> bool {
        self.copies_untold
            .get(file)
            .is_some_and(|row| self.records.get(file) == Some(row))
    }

    /// `file` went, and it is a refused copy whose home went too, or that home.
    fn copy_went_with_its_home(&mut self, file: &FileKey) {
        let went = |at: &FileKey| {
            at == file || self.text_of(ON_DISK, at.as_str(), "seen").as_deref() == Some("gone")
        };
        let both = (self.records.values()).filter(|record| {
            super::second_home(record).is_some_and(|home| {
                (*home == *file || record.file == *file)
                    && went(home)
                    && went(&record.file)
                    && !self.placeholders.contains(home)
            })
        });
        let both = Vec::from_iter(both.map(|record| (record.file.clone(), record.clone())));
        planted_faults::fault!(
            "holon-file-sync::a-copy-that-went-is-told-beside-a-file-that-went",
            self.copies_untold.extend(both),
            ()
        );
    }

    fn refused_texts_end(&mut self, files: &BTreeSet<FileKey>, ends: impl Fn(&Cause) -> bool) {
        let mut waiting = std::mem::take(&mut self.texts_read);
        for file in files {
            let refusal = self.records.get(file).and_then(|r| r.refusal.as_ref());
            if refusal.is_none_or(|refusal| ends(&refusal.cause)) {
                waiting.retain_in(file, |read| !self.is_refused(file, &read.seen()));
            }
        }
        self.texts_read = waiting;
    }

    /// At rest a person had the notice of each refused text. A deletion of its
    /// file is meant only after that, so a text that the path shows ends when a
    /// read or a listing from after the notice finds it there.
    pub(super) fn refused_texts_told(&mut self) {
        let is_listed = (self.running.values()).any(|run| matches!(run.work, Work::Scan { .. }));
        // Spares the walk over the texts while a job runs.
        if self.texts_read.is_empty() || self.running.values().any(Running::keeps_from_rest) {
            return;
        }
        // A row without a refusal spares the hash of each text.
        let some_refused = self.texts_read.iter().any(|(file, texts)| {
            self.text_of(RECORD, file.as_str(), "refused_saw")
                .filter(|refused| !refused.is_empty())
                .is_some_and(|refused| {
                    (texts.iter()).any(|read| shows_refused(&refused, &read.seen()))
                })
        });
        if !some_refused
            || !self.at_rest()
            || planted_faults::fault!(
                "holon-file-sync::a-listing-from-before-a-notice-ends-a-refused-text",
                is_listed,
                false
            )
        {
            return;
        }
        let mut waiting = std::mem::take(&mut self.texts_read);
        waiting.each(|file, texts| {
            let there = self.text_of(ON_DISK, file.as_str(), "seen");
            texts.retain_mut(|read| {
                let seen = read.seen();
                if !self.is_refused(file, &seen) {
                    return true;
                }
                read.told = true;
                planted_faults::fault!(
                    "holon-file-sync::a-refused-text-is-told-though-its-file-went-before-the-notice",
                    there.as_ref() == Some(&seen),
                    false
                )
            });
        });
        self.texts_read = waiting;
    }

    /// `true`: the text that the path shows was refused and told, and it ended
    /// here.
    fn told_text_ends(&mut self, file: &FileKey, is_it: impl Fn(&TextRead) -> bool) -> bool {
        let Some(texts) = self.texts_read.get_mut(file) else {
            return false;
        };
        let before = texts.len();
        texts.retain(|read| !(read.told && is_it(read)));
        texts.len() < before
    }

    /// The path shows a newer text of a person than a broken one that was read
    /// there. No job decides the broken one: only the record at its read told
    /// its page. An older text at the path can come from a look that began
    /// before.
    fn replaced_broken_texts_end(&mut self, files: &BTreeSet<FileKey>) {
        let mut waiting = std::mem::take(&mut self.texts_read);
        for file in files {
            let now = self.text_of(ON_DISK, file.as_str(), "seen");
            let Some(now) = now.filter(|now| hash_seen(now).is_some()) else {
                continue;
            };
            let stamp = stamp_of(
                &self
                    .text_of(ON_DISK, file.as_str(), "stamp")
                    .expect("a text has it"),
            );
            if !self.wrote(file, |text| text_seen(text) == now, stamp) {
                waiting.retain_in(file, |read| !is_repaired(read, &now, stamp));
            }
        }
        self.texts_read = waiting;
    }

    /// Each text of `texts_read` that still waits stands in the row of its
    /// path, whatever ended the one before it. All that the row is made from
    /// belongs to its file, so only the marked files can have a new one.
    pub(super) fn texts_read_rows(&mut self) -> Vec<Row> {
        let changed = self.texts_read.take_changed();
        // The tests outside this crate's library run it too.
        let of_all = cfg!(debug_assertions).then(|| self.rows_by_a_walk_over_all());
        let rows = self.rows_of_texts_read(&changed);
        if let Some(of_all) = of_all {
            assert_eq!(
                of_all,
                (rows.clone(), self.waiting_texts()),
                "a walk over all files against the one over {changed:?}"
            );
        }
        rows
    }

    /// The rows and the texts that still wait, and nothing changed.
    #[expect(clippy::type_complexity, reason = "read only by the check beside it")]
    fn rows_by_a_walk_over_all(&mut self) -> (Vec<Row>, Vec<(FileKey, Vec<(Shown, bool)>)>) {
        let before = self.texts_read.clone();
        let all = before.keys().cloned().collect();
        let rows = self.rows_of_texts_read(&all);
        let waiting = self.waiting_texts();
        self.texts_read = before;
        (rows, waiting)
    }

    fn waiting_texts(&self) -> Vec<(FileKey, Vec<(Shown, bool)>)> {
        let of = |read: &TextRead| (read.shown.clone(), read.over);
        (self.texts_read.iter())
            .map(|(file, texts)| (file.clone(), texts.iter().map(of).collect()))
            .collect()
    }

    fn rows_of_texts_read(&mut self, files: &BTreeSet<FileKey>) -> Vec<Row> {
        self.replaced_broken_texts_end(files);
        // A second file of a page goes with its words.
        self.refused_texts_end(files, |cause| {
            planted_faults::fault!(
                "holon-file-sync::a-refused-text-that-was-read-ends-before-a-person-is-told",
                matches!(cause, Cause::SecondFile { .. }),
                true
            )
        });
        let rows: Vec<Row> = (files.iter())
            .filter(|file| self.texts_read.contains_key(*file))
            .filter_map(|file| {
                let old = self.token(ON_DISK, file.as_str())?;
                let now = self.text_of(ON_DISK, file.as_str(), "seen")?;
                let page = self.text_of(ON_DISK, file.as_str(), "page")?;
                let at = field(&old, "stamp");
                let new = with(old.clone(), self.text_before(file, &now, &at, &page));
                (new != old).then(|| (ON_DISK, file.as_str().to_string(), new))
            })
            .collect();
        self.texts_read.drop_empty(files);
        let looked_for = rows
            .iter()
            .any(|(_, file, new)| self.is_looked_for(file, new));
        [self.look_for_text(looked_for), rows].concat()
    }

    /// The new row of the path has a text without an id from before, and the
    /// one until now does not have it: only a listing tells if it has another
    /// path now.
    fn is_looked_for(&self, file: &str, new: &Content) -> bool {
        let before = field(new, "before");
        !before.is_empty()
            && field(new, "before_page").is_empty()
            && self.token(RECORD, file).is_none()
            && self.text_of(ON_DISK, file, "before").as_ref() != Some(&before)
    }

    fn look_for_text(&self, looked_for: bool) -> Vec<Row> {
        if planted_faults::fault!(
            "holon-file-sync::a-text-without-an-id-under-a-newer-one-is-looked-for-by-no-listing",
            looked_for,
            false
        ) {
            self.left_rows()
        } else {
            Vec::new()
        }
    }

    pub(super) fn ended(&mut self, id: EffectId, run: &Running, end: End) -> Vec<Row> {
        let subject = run.subject.as_str();
        match &end {
            End::Look { disk, names } => self.read_beside(id, subject, disk, names.as_ref()),
            End::Job(job) if *run.transition == *TAKE_IN => {
                if let Some(disk @ DiskSeen::Text(shown)) = &job.seen {
                    let names = job.names.get(&TextHash::of(&shown.text));
                    self.read_beside(id, subject, disk, names);
                }
            }
            _ => {}
        }
        match end {
            End::Look { disk, names, .. } => self.look_ended(run, disk, names),
            End::Scan(listing) => self.scan_ended(id, run, listing),
            End::LookSlot(seen) => self.slot_seen(subject, seen),
            End::SlotText(disk) => self.slot_text(subject, disk),
            End::Job(job) => self.job_ended(run, *job),
            End::RemoveSlot(slot_end) => self.slot_removed(subject, slot_end),
            End::SaveStore(saved) => self.store_saved(run, saved),
            End::SaveRecords(saved) => self.records_saved(id, run, saved.map_err(|e| e.0)),
            End::Follow(followed) => self.followed(run, followed),
        }
    }

    /// The first listing waits for one look at each file it named.
    pub(super) fn first_look_done(&mut self, key: &FileKey) -> Option<Row> {
        let left = self.first_looks.as_mut()?;
        left.remove(key).then(|| {
            (
                LEFT,
                VAULT.to_string(),
                content([("n", left.len().to_string())]),
            )
        })
    }

    pub(super) fn look_ended(
        &mut self,
        run: &Running,
        disk: DiskSeen,
        names: Option<Names>,
    ) -> Vec<Row> {
        let file = run.subject.as_str();
        let key = file_key(file);
        let look = self
            .text_of(ON_DISK, file, "look")
            .unwrap_or_else(|| "0".into());
        let mut rows: Vec<Row> = self.first_look_done(&key).into_iter().collect();
        // A job of this file wrote OnDisk while the look ran: the look can be
        // older than that, or newer.
        let touch = field(&run.input, "touch");
        if look != field(&run.input, "look") {
            // Older or newer: a text at the next look came to a free path.
            if matches!(disk, DiskSeen::Gone(_))
                && planted_faults::fault!(
                    "holon-file-sync::a-look-that-found-no-file-beside-a-job-is-forgotten",
                    true,
                    false
                )
            {
                self.path_got_free(&key);
                self.comes_to_a_free_path(&key);
            }
            // The job can have refused an older text than this one.
            if planted_faults::fault!(
                "holon-file-sync::a-refusal-is-told-though-a-look-beside-its-job-read-another-text",
                shown(&disk).is_some()
                    && self.text_of(ON_DISK, file, "seen").as_ref() != Some(&seen(&disk)),
                false
            ) {
                self.told.two_texts.insert(key.clone(), seen(&disk));
            }
            rows.extend(planted_faults::fault!(
                "holon-file-sync::a-text-that-a-look-read-beside-a-job-goes-with-its-file",
                self.late_text(run, &key, &disk, names),
                Vec::new()
            ));
            let (place, file, hint) = hint(file);
            rows.push((place, file, with(hint, [("touch", touch)])));
            return rows;
        }
        let mut saw = self.disk_seen(file, &disk, names);
        // A listing can prove that the file is gone; a word of the watcher
        // proves nothing.
        saw.retain(|row| {
            planted_faults::fault!(
                "holon-file-sync::a-touch-of-a-file-that-is-still-gone-starts-its-take-in",
                touch != "1",
                true
            ) || !matches!(disk, DiskSeen::Gone(_))
                || planted_faults::fault!(
                    "holon-file-sync::a-text-that-was-read-between-two-looks-is-no-news",
                    !self.says_nothing_new(row),
                    row.0 != ON_DISK
                )
        });
        rows.extend(saw);
        rows
    }

    /// READTEXTOUTLIVESRECORD1987: the look or listing is too old for the row
    /// of the path, but no later look has to find the text that it read.
    fn late_text(
        &mut self,
        run: &Running,
        file: &FileKey,
        disk: &DiskSeen,
        names: Option<Names>,
    ) -> Vec<Row> {
        let Some((shown, names)) = shown(disk).zip(names) else {
            return Vec::new();
        };
        let cut = matches!(disk, DiskSeen::CutInLetter(_));
        let of_record = || self.records.get(file).map(|r| r.page.clone());
        let page = match names {
            Names::Page(page) if !cut => Some(page),
            _ => None,
        };
        let of = page.clone().unwrap_or_else(of_record);
        let is_over = run.read_since.iter().any(|((at, since_of), since)| {
            (at == file || since.stamp.inode == shown.stamp.inode)
                && (since.text == shown.text
                    || *since_of == of && shown.stamp.modified_ns < since.stamp.modified_ns)
        });
        if planted_faults::fault!(
            "holon-file-sync::a-look-beside-a-job-brings-back-a-text-that-is-over",
            is_over,
            false
        ) {
            return Vec::new();
        }
        self.read_late(file, shown, page, cut)
    }

    /// What a job saw at a file.
    fn job_saw(
        &mut self,
        file: &str,
        disk: &DiskSeen,
        end: &BTreeMap<TextHash, Names>,
    ) -> Vec<Row> {
        let names = shown(disk).map(|s| {
            end.get(&TextHash::of(&s.text))
                .expect("a job says what each text names")
                .clone()
        });
        let mut rows = self.disk_seen(file, disk, names);
        rows.retain(|(place, ..)| {
            planted_faults::fault!(
                "holon-file-sync::a-listing-from-before-a-removal-proves-the-page-gone",
                true,
                !matches!(disk, DiskSeen::Gone(_)) || !matches!(*place, LAST_LEFT | PROOF_OWED)
            )
        });
        rows
    }

    /// The row of a look that differs from the last one only in its number.
    fn says_nothing_new(&self, (place, file, new): &Row) -> bool {
        *place == ON_DISK
            && self
                .token(ON_DISK, file)
                .is_some_and(|old| with(old, [("look", field(new, "look"))]) == *new)
    }

    /// A look can read a copy while the job that kept it still runs.
    fn is_kept(&self, file: &FileKey) -> bool {
        let runs = |run: &Running| {
            let begun = run.begun.lock().expect("no panic holds it");
            begun.kept.contains(file)
        };
        self.told.kept.contains_key(file)
            || planted_faults::fault!(
                "holon-file-sync::a-copy-that-a-running-job-kept-is-a-file-of-its-page",
                self.running.values().any(runs),
                false
            )
    }

    /// No text of a kept copy or of a sync conflict file is taken in.
    fn holds_no_line(&self, file: &FileKey) -> bool {
        planted_faults::fault!(
            "holon-file-sync::a-kept-copy-holds-the-lines-that-it-shows",
            self.is_kept(file),
            false
        ) || planted_faults::fault!(
            "holon-file-sync::a-sync-conflict-file-holds-the-lines-that-it-shows",
            self.sync_conflicts.contains(file),
            false
        )
    }

    /// A look can have read the copy before its job or a listing told of it.
    fn copy_names_nothing(&mut self, copy: &FileKey) -> Vec<Row> {
        let rows = if self.holds_no_line(copy) {
            self.shows_lines(copy, BTreeSet::new())
        } else {
            Vec::new()
        };
        if let Some(texts) = self.texts_read.get_mut(copy) {
            planted_faults::fault!(
                "holon-file-sync::a-text-that-was-read-waits-at-a-file-that-is-not-taken-in",
                texts.clear(),
                ()
            );
        }
        rows
    }

    /// Holon saw nothing at the path of this file before the text that is there
    /// now, and its page did not change since.
    pub(super) fn came_back(&self, file: &FileKey) -> bool {
        if !self.came_back.contains_key(file) {
            return self.path_is_free(file)
                && planted_faults::fault!(
                    "holon-file-sync::a-file-that-is-back-at-a-new-name-is-no-news",
                    true,
                    self.records.contains_key(file)
                );
        }
        (self.page_at(file)).is_some_and(|page| self.came_since(file, page))
    }

    /// The file of this page came to the free path, and the page did not change
    /// since.
    pub(super) fn came_since(&self, file: &FileKey, page: &PageId) -> bool {
        (self.came_back.get(file)).is_some_and(|(of, no)| of == page && *no == self.page_no(page))
    }

    /// The page of this file that came back was deleted before the file came.
    pub(super) fn came_after_it(&self, file: &FileKey) -> bool {
        (self.came_after_it.get(file)).is_some_and(|from| *from <= ms(self.now.awake))
    }

    /// The event of the deletion of this page can still come, and then its file
    /// that came back is no news.
    fn deletion_is_owed(&self, page: &PageId) -> bool {
        (self.came_after_it.keys())
            .any(|file| !self.came_after_it(file) && self.came_since(file, page))
    }

    fn path_is_free(&self, file: &FileKey) -> bool {
        self.text_of(ON_DISK, file.as_str(), "seen").as_deref() == Some("gone")
    }

    fn path_got_free(&mut self, file: &FileKey) {
        if !self.placeholders.contains(file) {
            self.free_before_placeholder.remove(file);
            self.read_after_placeholder.remove(file);
            self.came_back.remove(file);
            self.came_after_it.remove(file);
        }
    }

    /// Somebody saved the file of a page that the user let go again, also with
    /// the same text.
    fn returned(&self, file: &FileKey, disk: &DiskSeen) -> bool {
        let Some(now) = shown(disk) else {
            return false;
        };
        let first_look = self.text_of(ON_DISK, file.as_str(), "stamp").is_none()
            && !self.last_stamps.contains_key(file);
        let Some(last) = self.last_stamp(file) else {
            // YOUNGSAMESTAMP1987: a save in the same clock step can keep the
            // stamp.
            let saved_since = |r: &FileRecord| match &r.base {
                Base::Known { text, stamp } => {
                    planted_faults::fault!(
                        "holon-file-sync::a-file-that-nobody-saved-since-a-stop-brings-its-deleted-page-back",
                        *stamp != Some(now.stamp),
                        true
                    ) || planted_faults::fault!(
                        "holon-file-sync::a-save-with-the-stamp-of-a-young-record-is-not-seen",
                        *text != now.text,
                        false
                    )
                }
                Base::None | Base::NotKnown(_) => false,
            };
            return planted_faults::fault!(
                "holon-file-sync::a-start-takes-a-file-with-a-young-record-for-the-last-sync",
                first_look
                    && (self.records.get(file)).is_some_and(|r| r.base_young && saved_since(r)),
                false
            );
        };
        let deleted = self.page_at(file).is_some_and(|page| {
            // The take-in of the file that shows it as a line says when it
            // goes.
            let is_line = (self.text_of(SHOWN, page.as_str(), "lines"))
                .is_some_and(|files| !files.is_empty());
            self.absent.contains(page) && !is_line
        });
        deleted
            && self.read_after_placeholder.contains(file)
            && last.trim_end_matches(NO_PROOF) != stamp_text(&now.stamp)
    }

    /// The file is there where Holon saw none, or somebody saved it again.
    fn comes_to_a_free_path(&mut self, file: &FileKey) {
        let Some(page) = self.page_at(file).cloned() else {
            return;
        };
        let behind = self.free_before_placeholder.get(file);
        if planted_faults::fault!(
            "holon-file-sync::a-page-that-holon-deleted-behind-a-placeholder-lives-again",
            behind.is_some_and(|changed| changed.contains(&page)),
            false
        ) {
            return;
        }
        // Only the old record named the page of a placeholder at a free path.
        if planted_faults::fault!(
            "holon-file-sync::a-page-that-comes-to-a-free-path-behind-a-placeholder-is-no-news",
            behind.is_some() && self.came_back.get(file).is_some_and(|(of, _)| *of != page),
            false
        ) {
            self.came_back.remove(file);
            self.came_after_it.remove(file);
        }
        if !self.came_back.contains_key(file) {
            let no = self.page_no(&page);
            if self.absent.contains(&page) {
                self.came_after_it.insert(file.clone(), 0);
            }
            self.came_back.insert(file.clone(), (page, no));
        }
    }

    /// A placeholder counts as its file: a deletion of the page after it is
    /// newer than the file.
    fn placeholder_comes(&mut self, file: &FileKey) {
        if self.path_is_free(file) && !self.came_back.contains_key(file) {
            self.free_before_placeholder
                .entry(file.clone())
                .or_default();
        }
        planted_faults::fault!(
            "holon-file-sync::the-file-of-a-placeholder-brings-a-page-back-that-holon-deleted-later",
            self.comes_to_a_free_path(file),
            ()
        );
    }

    /// The pages of the placeholders that a file of `pages` shows as a line: a
    /// change of such a line names only the page that it is on.
    pub(super) fn lines_with_a_placeholder(&self, pages: &[PageId]) -> Vec<PageId> {
        let homes = pages.iter().filter_map(|page| self.home_of(page.as_str()));
        let shown: Vec<_> = homes
            .filter_map(|home| self.named_in.get(&Holder::OnDisk(file_key(&home))))
            .collect();
        (self
            .placeholders
            .iter()
            .filter_map(|file| self.page_at(file)))
        .filter(|page| !pages.contains(page) && shown.iter().any(|lines| lines.contains(page)))
        .cloned()
        .collect()
    }

    /// The page that the text at the path names. The record can still have the
    /// page that was there before.
    fn page_at(&self, file: &FileKey) -> Option<&PageId> {
        let named = match self.names.get(file) {
            Some(Names::Page(page)) => page.as_ref(),
            _ => None,
        };
        planted_faults::fault!(
            "holon-file-sync::a-file-that-is-back-at-a-new-name-is-no-news",
            named,
            None
        )
        .or_else(|| self.records.get(file).map(|r| &r.page))
    }

    pub(super) fn page_no(&self, page: &PageId) -> Option<String> {
        self.text_of(PAGE_NOW, page.as_str(), "no")
    }

    /// What a look or a job saw at a file, and when to look again. `names`:
    /// there when `disk` is a text.
    fn disk_seen(&mut self, file: &str, disk: &DiskSeen, names: Option<Names>) -> Vec<Row> {
        let key = file_key(file);
        let of_holon = shown(disk).is_some_and(|shown| self.is_of_holon(&key, shown));
        let returned = !of_holon && self.returned(&key, disk);
        for run in self.running.values_mut() {
            run.looked.insert(key.clone());
            if let (DiskSeen::Text(shown), Some(Names::Page(page))) = (disk, &names)
                && !of_holon
            {
                run.reads_since(&key, page.clone(), shown);
            }
        }
        // The person deleted the file while a job read it: what the job says of
        // it stays untold until the file is back.
        let still_gone = matches!(disk, DiskSeen::Gone(_))
            && self
                .told
                .two_texts
                .get(&key)
                .is_some_and(|looked| looked == "gone");
        if planted_faults::fault!(
            "holon-file-sync::a-refusal-is-told-again-when-the-next-look-finds-the-file-gone",
            !still_gone,
            true
        ) {
            self.told.two_texts.remove(&key);
        }
        // The last text there was another one than the refused one, so its
        // notice went already.
        let newer = self.text_of(ON_DISK, file, "seen").is_some_and(|before| {
            before != "gone"
                && (self.text_of(RECORD, file, "refused_saw"))
                    .is_some_and(|saw| !super::places::refusal_counts(&saw, &before))
        });
        if planted_faults::fault!(
            "holon-file-sync::the-refusal-of-an-older-text-is-told-again-when-its-file-goes",
            newer && matches!(disk, DiskSeen::Gone(_)),
            false
        ) {
            self.told.two_texts.insert(key.clone(), "gone".into());
        }
        if shown(disk).is_some() {
            self.last_stamps.remove(&key);
            self.told.other_text.remove(&key);
        } else if let Some(stamp) = self.text_of(ON_DISK, file, "stamp")
            && !stamp.is_empty()
        {
            self.last_stamps.insert(key.clone(), stamp);
        }
        // A file that cannot be read can still hold its last text.
        let mut rows = match disk {
            DiskSeen::Gone(_)
                if planted_faults::fault!(
                    "holon-file-sync::a-placeholder-counts-as-a-file-that-went",
                    self.placeholders.contains(&key),
                    false
                ) =>
            {
                Vec::new()
            }
            DiskSeen::Text(_) | DiskSeen::CutInLetter(_) | DiskSeen::Gone(_) => {
                assert_eq!(names.is_some(), shown(disk).is_some(), "{file}: {disk:?}");
                let mut rows = if self.leaves(&key, disk, names.as_ref()) {
                    let mut rows = self.left_rows();
                    if planted_faults::fault!(
                        "holon-file-sync::only-the-own-file-of-a-page-asks-for-a-proof",
                        false,
                        !self.records.contains_key(&key)
                    ) {
                        rows.truncate(1);
                    }
                    rows
                } else {
                    Vec::new()
                };
                if names.is_some() {
                    self.last_names.remove(&key);
                } else if let Some(last) = self.names.get(&key) {
                    let lines = self.named_in.get(&Holder::OnDisk(key.clone()));
                    let last = (last.clone(), lines.cloned().unwrap_or_default());
                    self.last_names.insert(key.clone(), last);
                }
                let text = shown(disk).map(|s| &*s.text);
                if text.is_some()
                    || planted_faults::fault!(
                        "holon-file-sync::a-line-stays-named-by-a-file-that-went",
                        true,
                        false
                    )
                {
                    let text = text.filter(|_| !self.holds_no_line(&key));
                    let lines = text.map(|text| self.format.ids_in(text));
                    rows.extend(self.shows_lines(&key, lines.unwrap_or_default()));
                }
                let names = names.filter(|_| {
                    planted_faults::fault!(
                        "holon-file-sync::a-page-waits-for-ever-beside-its-kept-copy",
                        !self.is_kept(&key) && !self.sync_conflicts.contains(&key),
                        true
                    )
                });
                rows.extend(self.shows(&key, names));
                // A listing that found the file new while this look ran has
                // asked for the next one.
                if planted_faults::fault!(
                    "holon-file-sync::a-look-from-before-a-listing-counts-as-its-look",
                    self.token(FILE_HINT, file).is_none(),
                    true
                ) {
                    self.unread.remove(&key);
                }
                rows
            }
            DiskSeen::Unreadable(_) | DiskSeen::FolderNotPresent => {
                // After a start only the record says which page it had.
                let of_record = (self.records.get(&key))
                    .filter(|_| {
                        matches!(disk, DiskSeen::Unreadable(_))
                            && !self.names.contains_key(&key)
                            && !self.told.kept.contains_key(&key)
                            && !self.sync_conflicts.contains(&key)
                    })
                    .map(|record| Names::Page(Some(record.page.clone())));
                let mut rows = planted_faults::fault!(
                    "holon-file-sync::a-start-forgets-the-page-of-a-file-that-nobody-can-read",
                    of_record.map_or(Vec::new(), |names| self.shows(&key, Some(names))),
                    Vec::new()
                );
                rows.extend(planted_faults::fault!(
                    "holon-file-sync::a-file-that-cannot-be-read-is-no-file-of-its-page",
                    Vec::new(),
                    self.shows(&key, None)
                ));
                // `told.unreadable` has it now, a new stamp brings the next
                // look.
                if matches!(disk, DiskSeen::Unreadable(_)) && self.token(FILE_HINT, file).is_none()
                {
                    self.unread.remove(&key);
                }
                rows
            }
        };
        if let Some(now) = shown(disk) {
            self.listing.insert(key.clone());
            // A text without an id is the file of the page only as it was.
            let same = |page: &PageId| {
                let record = self.records.get(&key).filter(|r| r.page == *page);
                record.is_some_and(|r| known_text(&r.base).as_ref() == Some(&now.text))
            };
            let named = |page: &PageId| {
                self.shown
                    .get(page)
                    .is_some_and(|files| files.contains(&key))
                    || same(page)
            };
            let back: BTreeSet<PageId> = (self.gone_together.pages.keys())
                .filter(|page| named(page))
                .cloned()
                .collect();
            if !back.is_empty() {
                rows.extend(self.together_no_more(back));
            }
            // No listing comes after a file that was a placeholder. The file of
            // a page that Holon never had ends nothing.
            let known = (self.page_at(&key)).is_some_and(|page| self.stood.contains(page));
            if planted_faults::fault!(
                "holon-file-sync::only-a-listing-ends-an-emptied-vault-for-another-page",
                known && self.gone_together.none_left,
                false
            ) {
                rows.extend(self.a_known_one_can_be_back());
            }
        }
        match disk {
            DiskSeen::Unreadable(reason) => {
                let before = self.told.unreadable.insert(key.clone(), reason.clone());
                self.holds_change |= planted_faults::fault!(
                    "holon-file-sync::the-time-of-an-unreadable-file-begins-again-at-each-look",
                    false,
                    true
                );
                if before.as_ref() != Some(reason) {
                    self.unreadable_since
                        .insert(key.clone(), ms(self.now.awake));
                }
                rows.push((
                    LOOK_AGAIN,
                    file.to_string(),
                    content([("at", self.look_again_at(self.unreadable_since[&key]))]),
                ));
            }
            DiskSeen::FolderNotPresent => {
                if planted_faults::fault!(
                    "holon-file-sync::a-file-stays-unreadable-when-the-vault-went",
                    true,
                    false
                ) {
                    self.told.unreadable.remove(&key);
                }
                rows.extend(self.vault_went());
            }
            DiskSeen::Text(_) | DiskSeen::CutInLetter(_) => {
                self.told.unreadable.remove(&key);
                self.told.went.remove(&key);
                if returned {
                    self.came_back.remove(&key);
                    self.came_after_it.remove(&key);
                    if planted_faults::fault!(
                        "holon-file-sync::a-file-that-is-saved-again-after-the-user-let-its-page-go-goes-with-it",
                        self.read_after_placeholder.remove(&key),
                        false
                    ) {
                        self.free_before_placeholder.remove(&key);
                    }
                }
                if returned || self.path_is_free(&key) {
                    self.comes_to_a_free_path(&key);
                }
                if self.free_before_placeholder.contains_key(&key) {
                    self.read_after_placeholder.insert(key.clone());
                }
            }
            DiskSeen::Gone(_) => {
                self.told.unreadable.remove(&key);
                self.path_got_free(&key);
                if self.placeholders.contains(&key) {
                    self.placeholder_comes(&key);
                }
                self.copy_went_with_its_home(&key);
                self.told.went.insert(key);
                let went = self
                    .text_of(ON_DISK, file, "seen")
                    .is_some_and(|before| before != "gone");
                if planted_faults::fault!(
                    "holon-file-sync::a-file-that-goes-brings-no-try-of-a-page-that-waits-for-its-path",
                    went,
                    false
                ) {
                    rows.extend(self.try_waiting_pages());
                }
            }
        }
        rows.extend(self.proof_row());
        let key = file_key(file);
        rows.extend(self.count_home(&key, self.token(LISTED, file).is_some(), Some(&seen(disk))));
        rows.extend(self.stands_beside(&key, disk));
        match (disk, self.names.get(&key)) {
            (DiskSeen::Text(shown), Some(Names::Page(page))) => {
                self.text_read(&key, shown, page.clone(), None);
            }
            (DiskSeen::Text(shown), Some(Names::Damaged(_))) => {
                self.broken_text_read(&key, shown, false);
            }
            (DiskSeen::CutInLetter(shown), _) => self.broken_text_read(&key, shown, true),
            _ => {}
        }
        let row = self.disk_row(file, disk);
        rows.extend(self.look_for_text(self.is_looked_for(file, &row.2)));
        rows.push(row);
        rows
    }

    /// The text of a write of Holon that runs, or that made the record.
    fn is_of_holon(&self, file: &FileKey, shown: &Shown) -> bool {
        self.wrote(file, |text| *text == *shown.text, shown.stamp)
    }

    fn wrote(&self, file: &FileKey, is_it: impl Fn(&str) -> bool, stamp: Stamp) -> bool {
        let writes = |record: &FileRecord| {
            record.file == *file
                && (record.open_write.as_ref().and_then(new_text)).is_some_and(|t| is_it(t))
        };
        let runs = |run: &Running| {
            let opened = run.opened.lock().expect("no panic holds it");
            opened.as_ref().is_some_and(writes)
        };
        planted_faults::fault!(
            "holon-file-sync::a-text-that-was-read-ends-when-holon-writes-over-it",
            self.running.values().any(runs)
                || self
                    .records
                    .get(file)
                    .is_some_and(|r| { writes(r) || r.written_by_holon() == Some(stamp) }),
            false
        )
    }

    /// Only the record of the path tells the page of a text that does not parse
    /// or that is cut. A first part of the text that Holon knows has no new
    /// word.
    fn broken_text_read(&mut self, file: &FileKey, shown: &Shown, cut: bool) {
        let Some(record) = self.records.get(file).filter(|r| !r.only_refused()) else {
            return;
        };
        let base = known_text(&record.base);
        let written = record.open_write.as_ref().and_then(new_text);
        let mut known = base.iter().chain(written);
        if planted_faults::fault!(
            "holon-file-sync::a-broken-text-that-was-read-goes-with-its-file",
            !known.any(|text| text.starts_with(&*shown.text)),
            false
        ) {
            let page = record.page.clone();
            self.text_read(file, shown, Some(page), Some(cut));
        }
    }

    /// The path shows the same refused text as before, and the text ended
    /// there.
    fn was_told(&self, file: &FileKey, shown: &Shown, cut: bool) -> bool {
        let now = seen(&match cut {
            true => DiskSeen::CutInLetter(shown.clone()),
            false => DiskSeen::Text(shown.clone()),
        });
        self.is_refused(file, &now)
            && self.text_of(ON_DISK, file.as_str(), "seen").as_ref() == Some(&now)
            && (self.texts_read.get(file).into_iter().flatten()).all(|read| read.seen() != now)
    }

    /// See [`crate::job::Given::stood_beside`]. The proof is a look at the home
    /// after the one at the copy, or a text of the home that still waits for
    /// its take-in and was not in the same file.
    fn stands_beside(&mut self, file: &FileKey, disk: &DiskSeen) -> Vec<Row> {
        let shown = match disk {
            DiskSeen::Text(shown) => shown,
            DiskSeen::Gone(_) => {
                self.inode_read.remove(file);
                self.beside_ends(file);
                return Vec::new();
            }
            _ => return Vec::new(),
        };
        let Some(Names::Page(Some(page))) = self.names.get(file).cloned() else {
            return Vec::new();
        };
        let Some(home) = self.home_of(page.as_str()).map(|home| file_key(&home)) else {
            return Vec::new();
        };
        if home == *file {
            let copies = self.shown.get(&page).into_iter().flatten();
            // A job can end now with a text of the home from before its rename.
            let is_copy = |copy: &&FileKey| {
                planted_faults::fault!(
                    "holon-file-sync::an-old-look-at-a-renamed-file-makes-its-new-name-a-copy",
                    self.inode_read.get(*copy) != Some(&shown.stamp.inode),
                    true
                )
            };
            let copies = copies.filter(|copy| **copy != home).filter(is_copy);
            let copies = Vec::from_iter(copies.cloned());
            (self.stood_beside).extend(copies.iter().map(|copy| (copy.clone(), page.clone())));
            // Another page can be at the path of a copy whose text still waits.
            let was_copy = |read: &TextRead| {
                planted_faults::fault!(
                    "holon-file-sync::a-page-over-a-copy-before-the-look-at-the-home-makes-the-copy-a-new-name",
                    read.page.as_ref() == Some(&page)
                        && read.shown.stamp.inode != shown.stamp.inode,
                    false
                )
            };
            let read = self
                .texts_read
                .iter()
                .filter(|(at, reads)| **at != home && reads.iter().any(was_copy));
            (self.stood_beside).extend(read.map(|(at, _)| (at.clone(), page.clone())));
            let base = self.records.get(&home).map(|r| base(&r.base));
            if base.is_some_and(|base| at_base(&text_seen(&shown.text), &base)) {
                return Vec::new();
            }
            let rows = copies.iter().filter_map(|copy| {
                let saw = hash_seen(&self.text_of(ON_DISK, copy.as_str(), "seen")?)?;
                Some((copy, saw))
            });
            return Vec::from_iter(rows)
                .into_iter()
                .flat_map(|(copy, saw)| self.copy_row(copy, saw, &page, &home, shown))
                .collect();
        }
        let waits = (self.texts_read.get(&home).into_iter().flatten()).find(|read| {
            read.page.as_ref() == Some(&page) && read.shown.stamp.inode != shown.stamp.inode
        });
        let Some(there) = waits.map(|read| read.shown.clone()) else {
            return Vec::new();
        };
        self.stood_beside.insert((file.clone(), page.clone()));
        self.copy_row(file, TextHash::of(&shown.text), &page, &home, &there)
    }

    /// The home waits for the save of this row before its take-in, so a start
    /// after a stop knows the file as a copy (COPYROWFIRST1987).
    fn copy_row(
        &mut self,
        copy: &FileKey,
        saw: TextHash,
        page: &PageId,
        home: &FileKey,
        there: &Shown,
    ) -> Vec<Row> {
        // Without a last sync of the home no line goes for a new name.
        let Some(synced) = self.records.get(home).and_then(|r| r.synced()) else {
            return Vec::new();
        };
        let (at, beside) = (copy.as_str(), home.as_str());
        let mut saves = self.saving.values().chain(self.pending.values());
        let waits = saves.any(|save| save.of.contains(at) && save.of.contains(beside));
        let unsaved = self.unsaved_record(copy).cloned();
        let mut needs = self.needs_of_saves(at);
        needs.extend(self.needs_of_saves(beside));
        if planted_faults::fault!(
            "holon-file-sync::a-page-is-taken-in-before-the-row-of-its-copy-is-saved",
            waits
                // It can be a conflict file or a kept copy.
                || self.token(LISTED, at).is_none()
                || self.records.contains_key(copy)
                || unsaved.as_ref().is_some_and(|r| !r.only_refused())
                || self.job_runs(at)
                // Its end can wait for another document of the store.
                || self.job_runs(beside)
                || needs.len() > 1,
            true
        ) {
            return Vec::new();
        }
        let row = unsaved.unwrap_or_else(|| {
            let row = Arc::new(FileRecord {
                refusal: Some(Refusal {
                    cause: Cause::SecondFile { home: home.clone() },
                    saw: Some(saw),
                    names: BTreeSet::new(),
                    page: None,
                }),
                waits: vec![
                    Wait {
                        row: Holder::OnDisk(home.clone()),
                        held: Held::Text(TextHash::of(&there.text)),
                    },
                    Wait {
                        row: Holder::Record(home.clone()),
                        held: Held::Text(synced),
                    },
                ],
                ..super::record_of_first_try(copy, page.clone(), None)
            });
            self.copies_untold.insert(copy.clone(), row.clone());
            row
        });
        let save = Pending {
            changes: vec![RecordChange::Record(row)],
            needs,
            ..Pending::default()
        };
        self.pending_rows(beside, save)
    }

    /// The file is no copy any more.
    pub(super) fn beside_ends(&mut self, file: &FileKey) {
        self.stood_beside.retain(|(copy, _)| copy != file);
    }

    pub(super) fn hears_of(&mut self, file: &FileKey) {
        let now = EffectId(self.next_id);
        self.heard_of.entry(file.clone()).or_insert(now);
    }

    /// See [`crate::job::Given::stood_beside`]: the look at the home of the
    /// page began after Holon heard of this file. A file with the inode of the
    /// other one is that file under a new name.
    fn read_beside(&mut self, id: EffectId, file: &str, disk: &DiskSeen, names: Option<&Names>) {
        let key = file_key(file);
        let heard = self.heard_of.get(&key).copied().filter(|heard| *heard < id);
        if heard.is_some() {
            self.heard_of.remove(&key);
        }
        let (DiskSeen::Text(shown), Some(Names::Page(Some(page)))) = (disk, names) else {
            return;
        };
        let inode = shown.stamp.inode;
        self.inode_read.insert(key.clone(), inode);
        if (self.page_read.get(page)).is_some_and(|(_, other, was)| *other != key && *was == inode)
        {
            planted_faults::fault!(
                "holon-file-sync::a-file-that-gets-another-page-forgets-the-page-that-it-was-a-copy-of",
                _ = self.stood_beside.remove(&(key.clone(), page.clone())),
                self.stood_beside.retain(|(copy, _)| *copy != key)
            );
        }
        // Beside another copy, this file can be the new name of the home.
        let home = self.home_of(page.as_str()).map(|home| file_key(&home));
        let is_home = |other: &FileKey| {
            planted_faults::fault!(
                "holon-file-sync::a-file-that-stood-beside-a-copy-is-no-new-name-of-the-page",
                home.as_ref().is_none_or(|home| home == other),
                true
            )
        };
        let there = self.page_read.get(page).is_some_and(|(read, other, was)| {
            *other != key
                && *was != inode
                && heard.is_some_and(|heard| heard < *read)
                && is_home(other)
        });
        if planted_faults::fault!(
            "holon-file-sync::a-copy-that-holon-heard-of-before-it-read-the-page-is-a-new-name",
            there,
            false
        ) {
            self.stood_beside.insert((key, page.clone()));
        } else {
            (self.page_read).insert(page.clone(), (id, key, inode));
        }
    }

    /// See [`crate::job::Given::read_before`]. `broken`: Holon could not read
    /// it as a page, `Some(true)` because it is cut.
    fn text_read(
        &mut self,
        file: &FileKey,
        shown: &Shown,
        page: Option<PageId>,
        broken: Option<bool>,
    ) {
        let cut = broken == Some(true);
        if self.told_text_ends(file, |read| {
            read.cut == cut && read.shown.text == shown.text
        }) {
            return;
        }
        let record = self.records.get(file).filter(|r| !r.only_refused());
        if planted_faults::fault!(
            "holon-file-sync::a-text-that-was-read-at-a-path-without-a-record-is-not-kept",
            false,
            record.is_none()
        ) || planted_faults::fault!(
            "holon-file-sync::a-text-that-was-read-goes-to-the-page-of-its-path",
            false,
            record.is_some_and(|r| page.as_ref() != Some(&r.page))
        ) || planted_faults::fault!(
            "holon-file-sync::a-text-that-was-read-goes-with-its-file",
            false,
            true
        ) {
            return;
        }
        let now = text_seen(&shown.text);
        if planted_faults::fault!(
            "holon-file-sync::a-refused-text-that-was-told-is-read-as-a-new-one",
            self.was_told(file, shown, cut),
            false
        ) {
            return;
        }
        let own = page.is_some() && page.as_ref() == record.map(|r| &r.page);
        let home = page.as_ref().and_then(|page| self.home_of(page.as_str()));
        let base_at = |at: &FileKey| self.records.get(at).map(|r| base(&r.base));
        let synced_at = |at: &FileKey| base_at(at).is_some_and(|base| at_base(&now, &base));
        let at_home = |home: &String| {
            synced_at(&file_key(home))
                || home != file.as_str()
                    && (self.text_of(ON_DISK, home, "seen"))
                        .is_some_and(|there| same_text(&there, &now))
        };
        let synced = match own {
            true => synced_at(file),
            false => home.as_ref().is_some_and(at_home),
        };
        // A cut text lacks words of the whole one before it.
        if cut && let Some(texts) = self.texts_read.get_mut(file) {
            texts.retain(|read| !read.cut);
        }
        if let Some(page) = page.as_ref().filter(|_| !cut) {
            let by_holon = own && self.is_of_holon(file, shown);
            self.older_texts_end(page, file, shown, Newer::Look { by_holon });
        }
        if own && self.is_of_holon(file, shown) {
            // Nobody saved a newer text of the page. A person can have put this
            // file back over the text that was read.
            if let Some(texts) = self.texts_read.get_mut(file) {
                texts.retain(|read| read.page != page || read.over || !synced);
            }
            return;
        }
        if let Some(texts) = self.texts_read.get_mut(file) {
            texts.retain(|read| read.page == page || !read.shown.is_first_part_of(shown));
        }
        // The same text at the file of its page, or of a page that has no file
        // yet, is taken in there.
        if own || home.is_none() {
            self.texts_read.each(|at, texts| {
                texts.retain(|read| at == file || read.shown.text != shown.text);
            });
        }
        // A job can end with an older text than the one that Holon wrote.
        let now = self.records.get(file).filter(|_| own).cloned();
        let over = now
            .as_ref()
            .and_then(|r| r.written_by_holon())
            .is_some_and(|stamp| {
                planted_faults::fault!(
                    "holon-file-sync::a-text-that-was-read-ends-when-holon-writes-over-it",
                    shown.stamp.modified_ns < stamp.modified_ns,
                    false
                )
            });
        let old = match over {
            true => now.map(without_sync),
            false => now,
        };
        let texts = self.texts_read.of(file);
        planted_faults::fault!(
            "holon-file-sync::a-text-that-was-read-ends-the-one-of-another-page",
            (),
            texts.clear()
        );
        // Texts without a page id can be of different pages.
        let at = texts.iter().position(|read| {
            read.page.is_none() && page.is_none() && read.shown.text == shown.text
        });
        let read = (!synced).then(|| TextRead {
            shown: shown.clone(),
            cut,
            broken: broken.is_some(),
            page,
            own,
            record: old,
            over,
            told: false,
            answered: false,
        });
        match (at, read) {
            (Some(at), Some(read)) => texts[at] = read,
            (Some(at), None) => _ = texts.remove(at),
            (None, read) => texts.extend(read),
        }
    }

    /// READTEXTENDS1987: Holon knows `newer`, a text of `page` that a person
    /// saved in the file at `file`, so each older text of the page that was
    /// read there, or in the same file under another name, ends. The time of
    /// the save gives the order. A text that was read stays when an older one
    /// is at its path now: the next take-in decides it, and no line goes for
    /// it.
    fn older_texts_end(&mut self, page: &PageId, file: &FileKey, newer: &Shown, how: Newer<'_>) {
        self.texts_read.each(|at, texts| {
            let is_path = at == file;
            texts.retain_mut(|read| {
                let is_file = read.shown.stamp.inode == newer.stamp.inode;
                let older = newer.is_later_than(&read.shown);
                let older = planted_faults::fault!(
                    "holon-file-sync::a-text-that-was-read-ends-by-an-older-one",
                    older,
                    true
                );
                if read.page.as_ref() != Some(page) {
                    return true;
                }
                let ends = match how {
                    Newer::Look { by_holon: true } if is_path => return true,
                    Newer::Look { .. } if is_path => planted_faults::fault!(
                        "holon-file-sync::a-text-that-was-read-stays-after-a-later-look-at-its-path",
                        older || read.shown.text == newer.text,
                        false
                    ),
                    Newer::Look { .. } => planted_faults::fault!(
                        "holon-file-sync::a-text-that-was-read-waits-at-the-old-name-of-its-file",
                        is_file && older,
                        false
                    ),
                    Newer::CameOff(_) => planted_faults::fault!(
                        "holon-file-sync::a-text-that-was-read-stays-when-a-newer-one-came-off",
                        (is_path || is_file) && older,
                        false
                    ),
                };
                let is_replaced = is_path
                    && read.shown.text != newer.text
                    && match how {
                        Newer::Look { .. } => true,
                        Newer::CameOff(written) => {
                            written.is_some_and(|written| is_written_over(read, written))
                        }
                    };
                if ends || !is_replaced {
                    return !ends;
                }
                if planted_faults::fault!(
                    "holon-file-sync::a-text-that-was-read-stays-when-the-last-common-one-is-back",
                    last_common_is_back(read, newer),
                    false
                ) {
                    return false;
                }
                read.over = true;
                planted_faults::fault!(
                    "holon-file-sync::a-text-that-was-read-deletes-lines-of-an-older-one",
                    read.record = read.record.take().map(without_sync),
                    ()
                );
                true
            });
        });
    }

    /// A write took `shown` off the file. When a person saved it, it can be
    /// newer than a text that was read there.
    fn text_came_off(&mut self, row: &SlotRow, shown: &Shown, written: Option<&FileRecord>) {
        let record = self.records.get(&row.file);
        if row.holds != Holds::Own || record.and_then(|r| r.written_by_holon()) == Some(shown.stamp)
        {
            return;
        }
        if let Some(texts) = self.texts_read.get_mut(&row.file) {
            let came_off = text_seen(&shown.text);
            texts.retain(|read| !is_repaired(read, &came_off, shown.stamp));
        }
        self.older_texts_end(&row.page, &row.file, shown, Newer::CameOff(written));
    }

    /// The texts that a job read and that no later look can find: the program
    /// can have taken them away before the job ended (READISKEPT1987).
    fn job_read(&mut self, run: &Running, end: &JobEnd) -> Vec<Row> {
        let own = end.path.as_ref().zip(end.seen.as_ref().and_then(shown));
        let read = Vec::from_iter(end.reads.iter().filter_map(|(file, shown)| {
            let (page, broken) = match &end.names[&TextHash::of(&shown.text)] {
                Names::Page(page) => (page.clone(), false),
                Names::Damaged(_) => (Some(self.records.get(file)?.page.clone()), true),
            };
            let is_own = own.is_some_and(|(at, now)| at == file && now.text == shown.text);
            (!is_own).then_some((file, shown, page, broken))
        }));
        let mut rows = Vec::new();
        for (n, (file, shown, page, broken)) in read.iter().enumerate() {
            let later = |(at, text, of, _): &(&FileKey, &Shown, Option<PageId>, bool)| {
                text.text == shown.text || at == file && of == page
            };
            let since = run.read_since.get(&((*file).clone(), page.clone()));
            let newer =
                since.is_some_and(|since| since.stamp.modified_ns >= shown.stamp.modified_ns);
            if planted_faults::fault!(
                "holon-file-sync::a-text-that-only-a-job-read-goes-with-its-file",
                false,
                true
            ) || read[n + 1..].iter().any(later)
                || planted_faults::fault!(
                    "holon-file-sync::a-job-brings-back-a-text-from-before-a-newer-look",
                    newer,
                    false
                )
            {
                continue;
            }
            let page = (!broken).then(|| page.clone());
            rows.extend(self.read_late(file, shown, page, false));
        }
        rows
    }

    /// The path can show another text by now. `page`: `None` when the text is
    /// broken.
    fn read_late(
        &mut self,
        file: &FileKey,
        shown: &Shown,
        page: Option<Option<PageId>>,
        cut: bool,
    ) -> Vec<Row> {
        if self.told.kept.contains_key(file) || self.sync_conflicts.contains(file) {
            return Vec::new();
        }
        let Some(page) = page else {
            self.broken_text_read(file, shown, cut);
            return Vec::new();
        };
        let has_id = page.is_some();
        self.text_read(file, shown, page, None);
        // The look that found the file gone knew of no text, so it asked for
        // no listing, and without an id the text waits for one.
        let gone = || self.text_of(ON_DISK, file.as_str(), "seen").as_deref() == Some("gone");
        if !has_id
            && planted_faults::fault!(
                "holon-file-sync::a-text-without-an-id-that-a-job-read-is-looked-for-by-no-listing",
                gone(),
                false
            )
        {
            return self.left_rows();
        }
        Vec::new()
    }

    /// The listing finds the vault again and hints each file whose stamp
    /// differs, so no file asks on its own.
    fn vault_went(&mut self) -> Option<Row> {
        self.told.vault_not_there = true;
        for run in self
            .running
            .values_mut()
            .filter(|r| matches!(r.work, Work::Scan { .. }))
        {
            run.overtaken = true;
        }
        self.scan_by(ms(self.now.awake) + RETRY_MS)
    }

    /// The pages of the store that wait for a path: no look watches the path of
    /// a page without a file.
    fn waiting_pages(&self) -> Vec<(String, Content)> {
        let mut waiting = Vec::new();
        for page in self.subjects(WAITED_PAGE) {
            let wait = self.token(WAITED_PAGE, &page).expect("listed above");
            if field(&wait, "file").is_empty()
                && field(&wait, "until").is_empty()
                && field(&wait, "needs_no_file") == flag(false)
                && field(&wait, "path").is_empty()
            {
                waiting.push((page, wait));
            }
        }
        waiting
    }

    /// A path can be free now.
    fn try_waiting_pages(&mut self) -> Option<Row> {
        let waiting = self.waiting_pages();
        if waiting.is_empty() {
            return None;
        }
        for (page, _) in waiting {
            self.homeless.entry(page).or_insert(self.homeless_tried);
        }
        self.next_try()
    }

    /// The listing that tries the pages without a file again.
    fn next_try(&self) -> Option<Row> {
        let now = ms(self.now.awake);
        self.scan_by(self.homeless_from(&self.waiting_pages()).max(now))
    }

    /// When a listing can try these pages again: each time they wait two times
    /// as long. A page that no listing tried before waits the shortest time.
    fn homeless_from(&self, waiting: &[(String, Content)]) -> i64 {
        let Some(tried) = self.homeless_tried else {
            return ms(self.now.awake);
        };
        let (pages, since) = &self.homeless_since;
        let waited = planted_faults::fault!(
            "holon-file-sync::pages-without-a-file-are-tried-each-minute",
            if waiting.iter().all(|(page, _)| pages.contains(page)) {
                tried - since
            } else {
                0
            },
            0
        );
        tried + rarer(waited, HOMELESS_TRY_MS)
    }

    fn homeless_tried_now(&mut self, waiting: &[(String, Content)]) {
        let now = ms(self.now.awake);
        self.homeless_tried = Some(now);
        let (pages, since) = &mut self.homeless_since;
        for (page, _) in waiting {
            if pages.insert(page.clone()) {
                *since = now;
            }
        }
    }

    /// The next listing comes at `at` or before. While one is owed or runs
    /// there is no `NextScan`: its end plans the next one.
    pub(super) fn scan_by(&self, at: i64) -> Option<Row> {
        (self.num_of(NEXT_SCAN, VAULT, "at")? > at).then(|| {
            (
                NEXT_SCAN,
                VAULT.to_string(),
                content([("at", at.to_string())]),
            )
        })
    }

    /// The folder of the vault is there, but nobody can list it.
    pub(super) fn vault_unreadable(&mut self, run: &Running, reason: Reason) {
        self.told.scan_failed = Some(reason);
        if planted_faults::fault!(
            "holon-file-sync::a-vault-that-cannot-be-listed-is-told-as-not-there",
            !run.overtaken,
            false
        ) {
            self.vault_is_there(false);
        }
    }

    /// `listed`: each file gets a new look soon.
    fn vault_is_there(&mut self, listed: bool) {
        if !planted_faults::fault!(
            "holon-file-sync::f16-a-notice-has-a-flag-of-its-own-that-nobody-clears",
            std::mem::take(&mut self.told.vault_not_there),
            false
        ) || !planted_faults::fault!(
            "holon-file-sync::a-failure-from-before-the-vault-went-is-told-when-it-is-back",
            true,
            false
        ) {
            return;
        }
        // Each call that can start is tried again soon and tells its new
        // failure.
        let mut told = std::mem::take(&mut self.told);
        let pending = |place, key: &str| {
            self.text_of(place, key, "pending")
                .is_some_and(|p| p == "1")
        };
        let saves_hang = pending(RETRY_HANGS, SAVES);
        told.record_not_saved.retain(|key, _| {
            planted_faults::fault!(
                "holon-file-sync::a-listing-ends-the-notice-of-a-save-of-records-that-hangs",
                saves_hang
                    || self.running.values().any(|r| {
                        r.hung && !r.counted && *r.transition == *SAVE_RECORDS && r.subject == *key
                    }),
                false
            )
        });
        let blocked = |key: &str| {
            planted_faults::fault!(
                "holon-file-sync::a-failure-ends-though-no-new-try-can-start",
                pending(HANGS, key)
                    || pending(UNSAVED, key) && saves_hang
                    || !listed
                        && self
                            .text_of(ON_DISK, key, "seen")
                            .is_some_and(|s| s == "nofolder"),
                false
            )
        };
        told.slot_unreadable.retain(|slot, _| blocked(&slot.0));
        told.follow_failed.retain(|file, _| blocked(file.as_str()));
        // A removal is owed until its next end.
        told.failed
            .retain(|key, _| self.slots.contains_key(&SlotName(key.clone())) || blocked(key));
        self.told = told;
    }

    pub(super) fn scan_ended(
        &mut self,
        id: EffectId,
        run: &Running,
        listing: Result<Listing, ListError>,
    ) -> Vec<Row> {
        let proves = *run.transition == *PROVE_SCAN
            && planted_faults::fault!(
                "holon-file-sync::a-listing-that-hung-proves-a-page-gone",
                !run.hung,
                true
            );
        let ended = listing.is_ok();
        if let Ok(listing) = &listing {
            self.told.switch_runs = planted_faults::fault!(
                "holon-file-sync::a-listing-beside-a-running-git-proves-a-page-gone",
                listing.switch_runs.clone(),
                None
            );
        }
        let still = planted_faults::fault!(
            "holon-file-sync::a-listing-beside-a-change-of-a-folder-proves-a-page-gone",
            matches!(&listing, Ok(l) if l.still),
            true
        ) && !self.switch_holds();
        // ALLOW(ok): `listed` tells the error below
        let found = (listing.as_ref().ok())
            .filter(|_| !run.overtaken && !run.hung)
            .map(|l| {
                let page =
                    |l: &&Listed| matches!(l.kind, ListedKind::Page | ListedKind::Placeholder);
                let closed = |file: &&FileKey| {
                    planted_faults::fault!(
                        "holon-file-sync::a-listing-without-a-closed-folder-proves-a-page-gone",
                        l.unreadable.iter().any(|u| is_below(file, &u.folder)),
                        false
                    )
                };
                let closed = self.records.keys().filter(closed).cloned();
                l.files
                    .iter()
                    .filter(page)
                    .map(|l| l.file.clone())
                    .chain(closed)
                    .collect()
            });
        for listed in listing.iter().flat_map(|l| &l.files) {
            planted_faults::fault!(
                "holon-file-sync::a-refused-text-that-was-told-waits-after-a-listing",
                self.told_text_ends(&listed.file, |read| read.shown.stamp == listed.stamp),
                false
            );
        }
        let read: BTreeSet<FileKey> = listing
            .iter()
            .flat_map(|l| l.texts.keys().cloned())
            .collect();
        let mut rows = self.listed(id, run, listing);
        rows.extend(found.map_or_else(Vec::new, |files| self.vault_has(files)));
        rows.extend(self.old_hidden_ends());
        // It only brings the next plain listing forward.
        rows.retain(|(place, _, c)| {
            *run.transition != *PROVE_SCAN
                || *place != NEXT_SCAN
                || self.scan_by(num(&field(c, "at"))).is_some()
        });
        let owed = |at| (PROOF_OWED, VAULT.to_string(), content([("at", at)]));
        let mut proof = None;
        let waits = self.text_of(PROOF_OWED, VAULT, "at").as_deref() == Some("");
        if proves && !ended {
            // Else a closed vault is listed each 5 seconds.
            let at = planted_faults::fault!(
                "holon-file-sync::a-closed-folder-is-listed-each-5-seconds",
                String::new(),
                self.at(RETRY_MS)
            );
            rows.push(owed(at));
        } else if proves && still && !run.overtaken {
            // Its texts count right after these rows. With no known file there
            // the next listing says first if all files went.
            let read_all = planted_faults::fault!(
                "holon-file-sync::a-listing-that-read-a-new-text-proves-nothing",
                self.a_known_one_is_there(),
                false
            );
            let comes = |told: &Told| {
                told.is_read_soon()
                    && !(read_all && told.file().is_some_and(|file| read.contains(file)))
            };
            let row = [
                ("at", run.started.to_string()),
                ("clean", flag(!self.unknown().iter().any(comes))),
            ];
            proof = Some((PROOF, VAULT.to_string(), content(row)));
            self.holds_change = true;
        } else if proves {
            rows.extend(self.owe_proof(RETRY_MS));
        } else {
            rows.extend(self.proof_row());
            rows.extend((waits && ended && !run.overtaken).then(|| owed(self.at(0))));
        }
        if proves {
            rows.extend(self.silent_row());
            rows.extend(self.unknown_row());
        }
        if ended && still && !run.overtaken && !run.hung {
            rows.extend(self.all_can_be_gone());
        }
        // Last: a late end writes the rows one by one.
        rows.extend(proof);
        rows
    }

    /// Each listing looks for them, so they need no time of their own.
    fn old_hidden_ends(&mut self) -> Vec<Row> {
        let old = |h: &&Hidden| {
            planted_faults::fault!(
                "holon-file-sync::hidden-values-stay-for-ever",
                self.now.wall.0 - h.at.0 > SLOT_OLD_WALL_MS,
                false
            )
        };
        // The compare that the slot owes gives the line its values back.
        let in_slot = |h: &&Hidden| {
            planted_faults::fault!(
                "holon-file-sync::the-values-of-a-line-that-a-slot-has-as-pasted-end-after-a-day",
                self.slots
                    .values()
                    .any(|slot| slot.pasted.contains(&h.line)),
                false
            )
        };
        // A job that hangs tells its rows until they end.
        let told = self.running.values().flat_map(|run| {
            let begun = run.begun.lock().expect("no panic holds it");
            planted_faults::fault!(
                "holon-file-sync::the-rows-of-a-job-that-hangs-stay-for-ever",
                begun.hidden.clone(),
                Vec::new()
            )
        });
        let told = Vec::from_iter(told);
        let ends: Vec<RecordChange> = (self.hidden.values().chain(&told))
            .filter(|h| old(h) && !in_slot(h))
            .map(|h| RecordChange::EndHidden {
                line: h.line.clone(),
                at: h.at,
            })
            .collect();
        // A save that fails is tried again with its own rows.
        if ends.is_empty() || self.pending.contains_key(NOTES) {
            return Vec::new();
        }
        self.pending_rows(NOTES, ends.into())
    }

    /// The placeholders of this listing. A file whose text was read stays the
    /// file of its page while a placeholder stands for it. One with another
    /// stamp can be the file of any page.
    fn placeholders_listed(&mut self, now: BTreeSet<FileKey>) -> Vec<Row> {
        let mut rows = Vec::new();
        for file in &now {
            let other_text = self.told.other_text.contains(file);
            if planted_faults::fault!(
                "holon-file-sync::a-placeholder-of-another-file-counts-as-the-one-that-was-read",
                other_text,
                false
            ) {
                self.unread.insert(file.clone());
            }
            if let Some((names, lines)) = self.last_names.remove(file) {
                rows.extend(self.shows_lines(file, lines));
                rows.extend(self.shows(file, Some(names)));
            } else if !self.names.contains_key(file) {
                // After a start only the record says what it shows.
                let record = self.records.get(file).filter(|_| !other_text);
                if let Some((page, text)) =
                    record.and_then(|r| Some((r.page.clone(), known_text(&r.base)?)))
                {
                    let lines = self.format.ids_in(&text);
                    rows.extend(self.shows_lines(file, lines));
                    rows.extend(self.shows(file, Some(Names::Page(Some(page)))));
                } else {
                    self.unread.insert(file.clone());
                }
            }
        }
        let before = std::mem::replace(&mut self.placeholders, now);
        let new: Vec<_> = (self.placeholders.difference(&before))
            .filter(|file| self.path_is_free(file))
            .cloned()
            .collect();
        for file in &new {
            self.placeholder_comes(file);
        }
        let went: Vec<_> = before.difference(&self.placeholders).cloned().collect();
        planted_faults::fault!(
            "holon-file-sync::a-placeholder-that-left-the-listing-holds-no-line-before-its-look",
            (),
            for file in &went {
                self.names_lines(Holder::OnDisk(file.clone()), BTreeSet::new());
            }
        );
        rows.extend(went.iter().map(|file| hint(file.as_str())));
        rows
    }

    fn listed(
        &mut self,
        id: EffectId,
        run: &Running,
        listing: Result<Listing, ListError>,
    ) -> Vec<Row> {
        let next_try = |sync: &Self| {
            vec![(
                NEXT_SCAN,
                VAULT.to_string(),
                content([("at", sync.retry_at())]),
            )]
        };
        let listing = match listing {
            // It can have begun before the vault went.
            Ok(_)
                if planted_faults::fault!(
                    "holon-file-sync::a-listing-from-before-the-vault-went-brings-it-back",
                    run.overtaken,
                    false
                ) =>
            {
                return next_try(self);
            }
            Ok(listing) => listing,
            Err(error) => {
                match error {
                    ListError::FolderNotPresent => self.told.vault_not_there = true,
                    ListError::Unreadable(reason) => self.vault_unreadable(run, reason),
                }
                return next_try(self);
            }
        };
        self.vault_is_there(true);
        self.told.scan_failed = None;
        self.scan_asked = self.scan_asked.filter(|asked| *asked >= id);
        let in_unreadable =
            |file: &FileKey| (listing.unreadable.iter()).any(|u| is_below(file, &u.folder));
        let known: BTreeSet<FileKey> = self.told.kept.keys().cloned().collect();
        self.told.kept.retain(|copy, told| {
            planted_faults::fault!(
                "holon-file-sync::a-listing-ends-the-notice-of-a-newer-kept-copy",
                *told >= id,
                false
            ) || planted_faults::fault!(
                "holon-file-sync::a-listing-that-cannot-read-a-folder-ends-the-notice-of-a-copy-in-it",
                in_unreadable(copy),
                false
            )
        });
        let mut rows = Vec::new();
        for copy in listing
            .files
            .iter()
            .filter(|l| l.kind == ListedKind::KeptCopy)
        {
            let new = planted_faults::fault!(
                "holon-file-sync::the-notice-of-an-old-copy-goes-while-a-page-goes-at-a-start",
                !known.contains(&copy.file),
                true
            );
            if new && self.first_look_runs() {
                self.told.kept_without_reason.insert(copy.file.clone());
            }
            self.told
                .kept
                .entry(copy.file.clone())
                .or_insert(EffectId(0));
            rows.extend(self.copy_names_nothing(&copy.file));
        }
        let conflicts = (listing.files.iter())
            .filter(|l| l.kind == ListedKind::SyncConflict)
            .map(|l| l.file.clone());
        let hidden = (self.sync_conflicts.iter())
            .filter(|f| in_unreadable(f))
            .cloned();
        self.sync_conflicts = conflicts.chain(hidden).collect();
        for file in self.sync_conflicts.clone() {
            rows.extend(self.copy_names_nothing(&file));
        }
        // A switch can bring it back.
        let went = self.told.switch_runs.is_some()
            && planted_faults::fault!(
                "holon-file-sync::a-copy-that-goes-beside-a-lock-file-is-no-file-that-went",
                known.iter().any(|copy| !self.told.kept.contains_key(copy)),
                false
            );
        if went {
            rows.extend(self.left_rows());
        }
        let switch_holds = went || self.switch_holds();
        let ends: Vec<RecordChange> = (self.lost_in_copies.values())
            .filter(|row| {
                let there = self.told.kept.contains_key(&row.at)
                    || in_unreadable(&row.at)
                    || listing.files.iter().any(|l| l.file == row.at);
                listing.still && !switch_holds && !there
            })
            .map(|row| RecordChange::EndKept {
                copy: row.at.clone(),
                saved: row.saved,
            })
            .collect();
        let conflicts = (listing.files.iter())
            .filter(|l| l.kind == ListedKind::SyncConflict)
            .map(|l| l.file.clone());
        let hidden = (self.sync_conflicts.iter())
            .filter(|f| in_unreadable(f))
            .cloned();
        self.sync_conflicts = conflicts.chain(hidden).collect();
        // A save that fails is tried again with its own rows.
        if !ends.is_empty()
            && !self.pending.contains_key(NOTES)
            && planted_faults::fault!(
                "holon-file-sync::the-values-of-a-copy-that-is-gone-stay-for-ever",
                true,
                false
            )
        {
            rows.extend(self.pending_rows(NOTES, ends.into()));
        }
        // The text of such a file names a page, but it is never its file.
        for l in &listing.files {
            if planted_faults::fault!(
                "holon-file-sync::a-page-waits-for-ever-beside-its-kept-copy",
                matches!(l.kind, ListedKind::KeptCopy | ListedKind::SyncConflict),
                false
            ) {
                rows.extend(self.shows(&l.file, None));
            }
        }
        let listed: BTreeSet<&FileKey> = listing
            .files
            .iter()
            .filter(|l| l.kind == ListedKind::Page)
            .map(|l| &l.file)
            .collect();
        for l in &listing.files {
            if self.has_known_text(&l.file, &stamp_text(&l.stamp)) {
                self.told.other_text.remove(&l.file);
            } else {
                self.told.other_text.insert(l.file.clone());
            }
        }
        for l in listing.files.iter().filter(|l| l.kind == ListedKind::Page) {
            let file = l.file.as_str();
            let differs = planted_faults::fault!(
                "holon-file-sync::f24-a-save-with-the-same-text-is-not-seen",
                self.text_of(ON_DISK, file, "stamp") != Some(stamp_text(&l.stamp)),
                self.token(ON_DISK, file).is_none()
            ) && planted_faults::fault!(
                "holon-file-sync::a-record-counts-as-a-look-of-this-run",
                true,
                self.stamp_of_record(&l.file) != Some(l.stamp)
            );
            let read = listing.texts.contains_key(&l.file);
            if differs || read {
                self.unread.insert(l.file.clone());
                self.hears_of(&l.file);
                rows.extend((!read).then(|| hint(file)));
            }
            if self.token(LISTED, file).is_none() {
                rows.push((LISTED, file.to_string(), Content::new()));
                if !self.format.writes(&l.file) {
                    let page = crate::lines::page_of_file(&l.file).as_str().to_string();
                    rows.push((ONLY_READ_PAGE, page, content([("file", file.to_string())])));
                }
                // Its late end counts it.
                if self.look_hangs(file) {
                    continue;
                }
                let seen = self.text_of(ON_DISK, file, "seen");
                let named = self.count_home(&l.file, true, seen.as_deref());
                assert!(named.is_none(), "only a listed file is taken in: {named:?}");
            }
        }
        let placeholders = listing
            .files
            .iter()
            .filter(|l| l.kind == ListedKind::Placeholder)
            .map(|l| l.file.clone())
            .chain(
                self.placeholders
                    .iter()
                    .filter(|f| in_unreadable(f))
                    .cloned(),
            )
            .collect();
        rows.extend(self.placeholders_listed(placeholders));
        self.listed_stamps = (listing.files.iter())
            .filter(|l| matches!(l.kind, ListedKind::Page | ListedKind::Placeholder))
            .map(|l| (l.file.clone(), stamp_text(&l.stamp)))
            .collect();
        self.told.folders.clone_from(&listing.unreadable);
        let not_there = |file: &FileKey| !listed.contains(file) && !in_unreadable(file);
        // The vault is there now, so the next look tells what holds this file
        // back.
        let no_vault = |file: &FileKey| {
            planted_faults::fault!(
                "holon-file-sync::a-file-that-went-with-the-vault-waits-for-its-folder-without-a-notice",
                !listed.contains(file)
                    && self
                        .text_of(ON_DISK, file.as_str(), "seen")
                        .is_some_and(|seen| seen == "nofolder"),
                false
            )
        };
        for file in self
            .records
            .keys()
            .filter(|file| not_there(file) || no_vault(file))
        {
            rows.push(hint(file.as_str()));
        }
        let waiting = self.waiting_pages();
        let now = ms(self.now.awake);
        let mut homeless_at = None;
        if planted_faults::fault!(
            "holon-file-sync::a-page-without-a-file-waits-for-its-own-next-change-only",
            true,
            false
        ) && planted_faults::fault!(
            "holon-file-sync::a-listing-without-a-waiting-page-counts-as-a-try",
            !waiting.is_empty(),
            true
        ) {
            let from = self.homeless_from(&waiting);
            if planted_faults::fault!(
                "holon-file-sync::each-listing-tries-all-pages-without-a-file",
                from <= now,
                true
            ) {
                self.homeless_tried_now(&waiting);
                for (page, wait) in waiting {
                    rows.push((WAITED_PAGE, page, with(wait, [("until", "0".into())])));
                }
            } else if planted_faults::fault!(
                "holon-file-sync::a-listing-that-skips-a-page-with-a-taken-path-orders-no-try",
                true,
                waiting
                    .iter()
                    .any(|(page, _)| self.homeless.contains_key(page))
            ) {
                for (page, _) in waiting {
                    self.homeless.entry(page).or_insert(self.homeless_tried);
                }
                homeless_at = planted_faults::fault!(
                    "holon-file-sync::a-skipped-page-without-a-file-waits-for-the-slow-listing",
                    Some(from),
                    None
                );
            }
        }
        rows.extend(self.refused_writes());
        // A look or an event can be newer than a listing that ends late.
        if !run.hung {
            self.told.went.retain(|file| !listed.contains(file));
            let called = self
                .running
                .values()
                .filter(|run| matches!(run.work, Work::Look(_) | Work::Job(_)))
                .filter(|run| {
                    planted_faults::fault!(
                        "holon-file-sync::a-page-whose-first-write-hangs-counts-as-a-file-that-went",
                        !run.first_write(),
                        true
                    )
                })
                .map(|run| file_key(&run.key))
                .filter(not_there);
            self.told.went.extend(called);
        }
        if self.first_looks.is_none() {
            let left: BTreeSet<FileKey> = listed
                .iter()
                .filter(|f| {
                    let only_read = planted_faults::fault!(
                        "holon-file-sync::the-start-waits-for-files-that-holon-only-reads",
                        !self.format.writes(f),
                        false
                    );
                    !only_read
                        && self.token(ON_DISK, f.as_str()).is_none()
                        && !self.look_hangs(f.as_str())
                })
                .map(|f| (*f).clone())
                .collect();
            rows.push((
                LEFT,
                VAULT.to_string(),
                content([("n", left.len().to_string())]),
            ));
            self.first_looks = Some(left);
        }
        let period = if self.scan_asked.is_some() {
            SCAN_AGAIN_MS
        } else if self.watching {
            SCAN_MS
        } else {
            SCAN_UNWATCHED_MS
        };
        let next = homeless_at.map_or(now + period, |at| at.min(now + period));
        let lost = planted_faults::fault!(
            "holon-file-sync::f46-the-slow-listing-does-not-run-a-lost-event-is-never-found",
            false,
            true
        );
        rows.extend((!lost).then(|| {
            (
                NEXT_SCAN,
                VAULT.to_string(),
                content([("at", next.to_string())]),
            )
        }));
        rows
    }

    /// A look at the file runs or starts next, and nothing hangs there.
    pub(super) fn look_comes(&self, file: &FileKey) -> bool {
        let runs = |run: &Running| matches!(&run.work, Work::Look(f) if f == file) && !run.hung;
        self.running.values().any(runs)
            || self.token(FILE_HINT, file.as_str()).is_some() && !self.look_hangs(file.as_str())
    }

    /// The file holds back no first file of a page.
    fn look_hangs(&self, file: &str) -> bool {
        planted_faults::fault!(
            "holon-file-sync::the-first-listing-waits-for-a-look-that-hangs",
            self.text_of(HANGS, file, "pending").as_deref() == Some("1"),
            false
        )
    }

    /// The slot holds `now` (see `decided` in places.rs); the looks go on
    /// while it changes and thin out after its last change.
    fn slot_now(&mut self, slot: &str, now: String) -> Vec<Row> {
        let c = self
            .token(SLOT, slot)
            .expect("a looked-at slot has its row");
        let decided = field(&c, "decided");
        let before = field(&c, "seen");
        let t = ms(self.now.awake);
        let news = |seen: &str| seen != decided && !no_text(seen);
        // A look can end after its slot did.
        let told = news(&before)
            && self.slots.contains_key(&SlotName(slot.to_string()))
            && self.slot_is_told(slot);
        let mut c = c.clone();
        if now != "unreadable" {
            self.told
                .slot_unreadable
                .remove(&SlotName(slot.to_string()));
        }
        if now == "unreadable" {
            let was = news(&before) || (before == "unreadable" && field(&c, "news_before") == "1");
            c = with(c, [("news_before", flag(was))]);
        }
        if now != before {
            self.told.failed.remove(slot);
            c = with(c, [("since", t.to_string()), ("changed", t.to_string())]);
            if news(&now) && !news(&before) {
                c = with(c, [("first_diff", t.to_string())]);
                // The same text can have waited before a read of it failed.
                if !(before == "unreadable" && field(&c, "news_before") == "1") {
                    c = with(c, [("tell_at", (t + SLOT_TOLD_MS).to_string())]);
                }
            }
            if planted_faults::fault!(
                "holon-file-sync::a-newer-text-takes-the-notice-of-its-slot-away",
                told,
                false
            ) {
                let tell_at = num(&field(&c, "tell_at")).min(t);
                c = with(c, [("tell_at", tell_at.to_string())]);
            }
        }
        let changed = num(&field(&c, "changed"));
        let next = SLOT_LOOKS_MS.iter().map(|d| changed + d).find(|at| *at > t);
        let look_at = planted_faults::fault!(
            "holon-file-sync::a-slot-whose-text-waits-is-looked-at-each-second",
            next.unwrap_or(t + SLOT_KEPT_MS),
            if news(&now) {
                t + SLOT_LOOKS_MS[0]
            } else {
                next.unwrap_or(t + SLOT_KEPT_MS)
            }
        );
        // The job that takes a text in reads it itself.
        let text = !news(&now) && next.is_none_or(|at| at == changed + SLOT_KEPT_MS);
        let c = with(
            c,
            [
                ("seen", now),
                ("look_at", look_at.to_string()),
                ("look_text", flag(text)),
            ],
        );
        vec![(SLOT, slot.to_string(), c)]
    }

    /// The slot holds the page file that Holon took off. A backup program can
    /// have given it its second name before.
    fn is_old_page(&self, slot: &str, seen: &Stamp) -> bool {
        let row = &self.slots[&SlotName(slot.to_string())];
        let known = [Some(row.decided.0), row.read.map(|(stamp, _)| stamp)];
        planted_faults::fault!(
            "holon-file-sync::an-old-page-with-a-second-name-is-refused",
            (known.iter().flatten()).any(|stamp| stamp.inode == seen.inode),
            false
        )
    }

    pub(super) fn slot_seen(&mut self, slot: &str, seen: SlotSeen) -> Vec<Row> {
        match seen {
            SlotSeen::SecondName(stamp) if !self.is_old_page(slot, &stamp) => {
                let mut rows = self.slot_now(slot, SECOND_NAME.into());
                let (place, subject, c) = rows.pop().expect("one row");
                // A read of the text would not say if the second name is gone.
                rows.push((place, subject, with(c, [("look_text", flag(false))])));
                rows
            }
            SlotSeen::Stamp(stamp) | SlotSeen::SecondName(stamp) => {
                let c = self
                    .token(SLOT, slot)
                    .expect("a looked-at slot has its row");
                let prefix = format!("{}|", stamp_text(&stamp));
                let now = [field(&c, "seen"), field(&c, "decided")]
                    .into_iter()
                    .find(|known| known.starts_with(&prefix))
                    .unwrap_or_else(|| stamp_only(&stamp));
                self.slot_now(slot, now)
            }
            SlotSeen::Empty => self.slot_empty(slot),
            SlotSeen::Unreadable(reason) => {
                self.told
                    .slot_unreadable
                    .insert(SlotName(slot.to_string()), reason);
                let mut rows = self.slot_now(slot, "unreadable".into());
                let (place, subject, c) = rows.pop().expect("one row");
                rows.push((place, subject, with(c, [("look_at", self.retry_at())])));
                rows
            }
        }
    }

    pub(super) fn slot_text(&mut self, slot: &str, disk: DiskSeen) -> Vec<Row> {
        match &disk {
            DiskSeen::Text(shown) | DiskSeen::CutInLetter(shown) => {
                let lines = self.format.ids_in(&shown.text);
                let name = SlotName(slot.to_string());
                let text = TextHash::of(&shown.text);
                self.slot_texts.insert(name.clone(), (text, lines));
                let mut holds = None;
                let mut taken_off = Vec::new();
                if let Some(mut row) = self.slots.get(&name).cloned() {
                    if row.read.is_none() {
                        row = slot_was_read(row, shown, self.format);
                        holds = Some(super::holds(&row.holds));
                        taken_off = self.holon_took_it(&row);
                    }
                    self.slot_in(row);
                }
                let now = format!(
                    "{}|{}",
                    stamp_text(&shown.stamp),
                    hex(&crate::types::TextHash::of(&shown.text))
                );
                let mut rows = self.slot_now(slot, now);
                if let Some(holds) = holds {
                    let (place, subject, c) = rows.pop().expect("one row");
                    rows.push((place, subject, with(c, [("holds", holds)])));
                }
                rows.extend(taken_off);
                rows
            }
            DiskSeen::Gone(_) => self.slot_empty(slot),
            DiskSeen::FolderNotPresent | DiskSeen::Unreadable(_) => {
                let reason = match &disk {
                    DiskSeen::Unreadable(reason) => reason.clone(),
                    other => planted_faults::fault!(
                        "holon-file-sync::a-slot-without-its-folder-is-told-with-a-raw-word",
                        Reason(crate::file_port::ListError::FolderNotPresent.to_string()),
                        Reason(format!("{other:?}"))
                    ),
                };
                let mut rows = self.slot_seen(slot, SlotSeen::Unreadable(reason));
                let (place, subject, c) = rows.pop().expect("one row");
                // A stamp does not prove that the text can be read again.
                let text = planted_faults::fault!(
                    "holon-file-sync::a-stamp-ends-the-wait-for-a-slot-that-nobody-can-read",
                    flag(true),
                    field(&c, "look_text")
                );
                rows.push((place, subject, with(c, [("look_text", text)])));
                rows
            }
        }
    }

    /// A removal that failed can have lost a text: it is told until the next
    /// removal ends.
    fn slot_empty(&mut self, slot: &str) -> Vec<Row> {
        let c = self
            .token(SLOT, slot)
            .expect("a looked-at slot has its row");
        let owed = self.told.failed.contains_key(slot) && field(&c, "seen") == field(&c, "decided");
        // The exchange can still land and fill the slot.
        let can_fill = planted_faults::fault!(
            "holon-file-sync::an-empty-slot-ends-while-its-write-hangs",
            self.hung_write_into(slot).is_some(),
            false
        );
        if can_fill
            || planted_faults::fault!(
                "holon-file-sync::an-empty-slot-ends-the-notice-of-its-removal",
                owed,
                false
            )
        {
            return vec![(
                SLOT,
                slot.to_string(),
                with(c, [("look_at", self.at(RETRY_MS))]),
            )];
        }
        self.slot_ends(slot)
    }

    /// Nothing is in the slot any more: its row goes with the next save.
    fn slot_ends(&mut self, slot: &str) -> Vec<Row> {
        self.told
            .slot_unreadable
            .remove(&SlotName(slot.to_string()));
        self.told.failed.remove(slot);
        let c = self.token(SLOT, slot).expect("an ending slot has its row");
        assert_eq!(field(&c, "removed"), "0", "the slot {slot} ended twice");
        let name = SlotName(slot.to_string());
        self.slot_turns.remove(&name);
        let file = self.file_of_slot(&self.slots[&name]);
        let mut rows = vec![(SLOT, slot.to_string(), with(c, [("removed", flag(true))]))];
        let ends = vec![RecordChange::EndSlot(name)];
        rows.extend(self.pending_rows(file.as_str(), ends.into()));
        rows
    }

    pub(super) fn slot_removed(&mut self, slot: &str, end: SlotEnd) -> Vec<Row> {
        match end {
            SlotEnd::Removed => self.slot_ends(slot),
            // Only a read of the text tells what changed when the stamp is the
            // decided one.
            SlotEnd::Changed(stamp) => {
                let mut rows = Vec::from_iter(self.slot_held(slot, None));
                rows.extend(self.slot_now(slot, stamp_only(&stamp)));
                rows
            }
            SlotEnd::InUse(programs) => self.slot_stays(slot, Some(programs)),
            SlotEnd::NoAnswer => self.slot_stays(slot, None),
            SlotEnd::Failed(reason) => {
                let c = self
                    .token(SLOT, slot)
                    .expect("a slot to remove has its row");
                let about = crate::notice::About::Page(super::page_id(&field(&c, "page")));
                self.told.failed.insert(slot.to_string(), (about, reason));
                vec![(
                    SLOT,
                    slot.to_string(),
                    with(c, [("retry_at", self.retry_at())]),
                )]
            }
        }
    }

    /// The next removal asks again. Each other look at the slot goes on.
    fn slot_stays(&mut self, slot: &str, programs: Option<Vec<String>>) -> Vec<Row> {
        self.told.failed.remove(slot);
        let c = self
            .token(SLOT, slot)
            .expect("a slot to remove has its row");
        let retry_at = self.at(planted_faults::fault!(
            "holon-file-sync::a-held-file-is-asked-about-every-two-seconds",
            SLOT_KEPT_MS,
            2_000
        ));
        let mut rows = vec![(SLOT, slot.to_string(), with(c, [("retry_at", retry_at)]))];
        rows.extend(self.slot_held(slot, programs));
        rows
    }

    /// `None`: no program is known that can write into the slot.
    fn slot_held(&mut self, slot: &str, programs: Option<Vec<String>>) -> Option<Row> {
        let name = SlotName(slot.to_string());
        let page = self.slots.get(&name)?.page.clone();
        match programs {
            Some(programs) => self.held_slots.insert(name, programs),
            None => self.held_slots.remove(&name),
        };
        Some(self.page_slots_row(&page))
    }

    /// Gives each write that the disk refused for good its next try.
    fn refused_writes(&self) -> Vec<Row> {
        let now = ms(self.now.awake);
        let due = |file: &FileKey| {
            planted_faults::fault!(
                "holon-file-sync::a-write-that-the-disk-refused-is-tried-after-each-listing",
                self.disk_refused.get(file).is_none_or(|(first, last)| {
                    let waited = planted_faults::fault!(
                        "holon-file-sync::a-write-that-the-disk-refused-is-tried-each-minute",
                        last - first,
                        0
                    );
                    now - last >= rarer(waited, REFUSED_WRITE_MS)
                }),
                true
            )
        };
        self.records
            .values()
            .filter(|record| disk_refuses(record) && due(&record.file))
            .filter(|_| {
                planted_faults::fault!(
                    "holon-file-sync::a-write-that-the-disk-refused-gets-no-second-try",
                    true,
                    false
                )
            })
            .map(|record| {
                let file = record.file.as_str();
                let c = self.token(RECORD, file).expect("a record has its row");
                (
                    RECORD,
                    file.to_string(),
                    with(c, [("refused_page", "-1".into())]),
                )
            })
            .collect()
    }

    pub(super) fn store_saved(
        &mut self,
        run: &Running,
        end: Result<crate::types::ChangeNo, Reason>,
    ) -> Vec<Row> {
        let doc = run.subject.as_str();
        let c = self
            .token(STORE_SAVED, doc)
            .expect("a saved document has its row");
        let asked = num(&field(&c, "asked"));
        let before = Saved {
            no: num(&field(&c, "no")),
            asked: num(&field(&c, "answered")),
        };
        let of_start = |name| num(&field(&run.input, name));
        let own = Saved {
            no: end
                .as_ref()
                .map_or(of_start("no"), |no| i64::try_from(no.0).expect("fits")),
            asked: of_start("asked"),
        };
        let saved = if end.is_ok() { before.max(own) } else { before };
        let at = match end {
            Ok(_) => {
                planted_faults::fault!(
                    "holon-file-sync::a-good-save-ends-the-notice-of-another-document-or-file",
                    _ = self.told.store_not_saved.remove(doc),
                    self.told.store_not_saved.clear()
                );
                "0".to_string()
            }
            Err(reason) => {
                // The late end of a save whose retry was good is no news.
                if self.num_of(STORE_NOW, doc, "no") > Some(before.no) || asked > before.asked {
                    self.told.store_not_saved.insert(doc.to_string(), reason);
                }
                self.retry_at()
            }
        };
        let saved = planted_faults::fault!(
            "holon-file-sync::a-late-good-save-of-the-store-does-not-count",
            saved,
            if run.hung { before } else { saved }
        );
        vec![(
            STORE_SAVED,
            doc.to_string(),
            content([
                ("no", saved.no.to_string()),
                ("at", at),
                ("asked", asked.to_string()),
                ("answered", saved.asked.to_string()),
            ]),
        )]
    }

    pub(super) fn records_saved(
        &mut self,
        id: EffectId,
        run: &Running,
        saved: Result<(), Reason>,
    ) -> Vec<Row> {
        let key = run.subject.as_str();
        let Work::SaveRecords(held) = &run.work else {
            unreachable!("a save of records ended")
        };
        if saved.is_ok()
            && planted_faults::fault!(
                "holon-file-sync::a-late-good-save-brings-no-notes-into-the-memory",
                true,
                !run.hung
            )
        {
            self.notes_landed(id, held);
        }
        let newest = !run.overtaken
            && !self
                .running
                .range(id..)
                .any(|(_, r)| (&r.transition, &r.subject) == (&run.transition, &run.subject));
        if run.counted || !newest && !(saved.is_ok() && self.saved_all(key, held)) {
            return Vec::new();
        }
        // A newer save that failed gave the changes back.
        let done = self
            .saving
            .remove(key)
            .or_else(|| self.pending.remove(key))
            .unwrap_or_else(|| panic!("a save of {key:?} ended that did not run"));
        let unsaved = self
            .token(UNSAVED, key)
            .expect("a save has its Unsaved row");
        match saved {
            Ok(()) => {
                planted_faults::fault!(
                    "holon-file-sync::a-good-save-ends-the-notice-of-another-document-or-file",
                    _ = self.told.record_not_saved.remove(key),
                    self.told.record_not_saved.clear()
                );
                for newer in self.running.values_mut() {
                    newer.counted |= *newer.transition == *SAVE_RECORDS && newer.subject == key;
                }
                let mut rows = self.apply(held.clone(), &done.reached);
                for file in super::files_of_records(&done.changes) {
                    self.record_names(&file);
                }
                let left = self.pending.get(key);
                let freed = done.of.iter().filter(|of| {
                    planted_faults::fault!(
                        "holon-file-sync::a-save-of-two-files-frees-only-one",
                        true,
                        *of == key
                    )
                });
                rows.extend(freed.map(|of| {
                    let waits = left.is_some_and(|left| left.of.contains(of));
                    let row = with(unsaved.clone(), [("pending", flag(waits))]);
                    (UNSAVED, of.clone(), row)
                }));
                rows
            }
            Err(reason) => {
                self.told.record_not_saved.insert(key.to_string(), reason);
                let back = done.with_later(self.pending.remove(key));
                let row = with(unsaved, [("pending", flag(true)), ("at", self.retry_at())]);
                let rows = back.of.iter().map(|of| (UNSAVED, of.clone(), row.clone()));
                let rows = rows.collect();
                self.pending.insert(key.to_string(), back);
                rows
            }
        }
    }

    /// Saves land in the order of their starts. The notes are one list for all
    /// files, so also the save of another file can have written newer ones.
    fn notes_landed(&mut self, id: EffectId, held: &[RecordChange]) {
        let newer = planted_faults::fault!(
            "holon-file-sync::a-late-good-save-puts-its-older-notes-into-the-memory",
            id > self.notes_of,
            true
        );
        for change in held.iter().filter(|_| newer) {
            if let RecordChange::Notes(notes) = change {
                self.notes = notes.clone().into();
                self.notes_of = id;
            }
        }
    }

    /// The save held each change of its key that is not saved yet.
    fn saved_all(&self, key: &str, held: &[RecordChange]) -> bool {
        let all = planted_faults::fault!(
            "holon-file-sync::a-late-good-save-ends-changes-that-it-did-not-hold",
            match self.saving.get(key) {
                Some(newer) => newer.changes == held,
                None => self.to_save(key, &self.pending[key]) == held,
            },
            true
        );
        planted_faults::fault!(
            "holon-file-sync::a-late-good-save-of-records-does-not-count",
            all,
            false
        )
    }

    /// The record of this path ends, or `next` takes its place: the work that
    /// it owed goes with it. Its rows come before those of `next`.
    pub(super) fn record_goes(&mut self, file: &FileKey, next: Option<&FileRecord>) -> Vec<Row> {
        self.tried.remove(file);
        self.begun.remove(file);
        let Some(old) = self.records.get(file) else {
            return Vec::new();
        };
        // The same record can be saved again while its follow runs.
        if planted_faults::fault!(
            "holon-file-sync::the-end-of-a-follow-is-lost-when-its-record-is-saved-again",
            next.is_none_or(|n| (&n.page, &n.base) != (&old.page, &old.base)),
            true
        ) {
            for run in self.running.values_mut() {
                run.overtaken |= *run.transition == *FOLLOW && run.key == file.as_str();
            }
        }
        let same_page = next.is_some_and(|n| n.page == old.page);
        let goes_on = same_page && next.is_some_and(|n| !n.owes.is_empty());
        let owed = !old.owes.is_empty() && !goes_on;
        if !same_page {
            planted_faults::fault!(
                "holon-file-sync::a-new-file-at-the-path-of-a-removed-one-has-its-mark",
                _ = self.marked.remove(file),
                ()
            );
            self.cut_waits.remove(file);
            self.tail_waits.remove(file);
            // A text with news still goes to its page
            // (READTEXTOUTLIVESRECORD1987).
            let synced = base(&old.base);
            if let Some(texts) = self.texts_read.get_mut(file) {
                texts.retain_mut(|read| {
                    let own = std::mem::take(&mut read.own);
                    !own || planted_faults::fault!(
                        "holon-file-sync::a-text-that-was-read-goes-with-the-record-of-its-path",
                        !at_base(&read.seen(), &synced),
                        false
                    )
                });
            }
            self.disk_refused.remove(file);
        }
        if !owed {
            return Vec::new();
        }
        if planted_faults::fault!(
            "holon-file-sync::a-failed-follow-is-told-after-its-record-went",
            true,
            false
        ) {
            self.told.follow_failed.remove(file);
        }
        if planted_faults::fault!(
            "holon-file-sync::the-next-record-of-a-path-inherits-the-owed-work",
            false,
            true
        ) {
            return Vec::new();
        }
        vec![(
            FOLLOW_OWED,
            file.as_str().to_string(),
            content([("pending", flag(false)), ("at", "0".into())]),
        )]
    }

    /// What the row of the old record says, when it is of the same page: each
    /// page counts its changes alone.
    fn of_same_page(&self, record: &FileRecord, name: &str) -> Option<String> {
        let row = self.token(RECORD, record.file.as_str())?;
        planted_faults::fault!(
            "holon-file-sync::the-next-record-of-a-path-inherits-the-numbers-of-another-page",
            field(&row, "page") == record.page.as_str(),
            true
        )
        .then(|| field(&row, name))
    }

    fn row_known(&mut self, row: Hidden) {
        let old = self.hidden.get(&row.line);
        if old.is_none_or(|old| row.replaces(old)) {
            Arc::make_mut(&mut self.hidden).insert(row.line.clone(), row);
        }
    }

    /// The memory takes what is on the disk now.
    pub(super) fn apply(
        &mut self,
        changes: Vec<RecordChange>,
        reached: &BTreeMap<String, Reached>,
    ) -> Vec<Row> {
        let mut rows: Vec<Row> = Vec::new();
        let mut pages = BTreeSet::new();
        // A record whose end is in this save or the next one left the memory.
        let ended = |record: &FileRecord| {
            let next = (self.pending.values()).filter(|p| p.of.contains(record.file.as_str()));
            let all = changes.iter().chain(next.flat_map(|p| &p.changes));
            let mut ends = all.filter_map(|c| match c {
                RecordChange::Record(r) => {
                    (r.file == record.file && r.page == record.page).then_some(false)
                }
                RecordChange::End { file, page } => (*file == record.file
                    && planted_faults::fault!(
                        "holon-file-sync::the-end-of-a-page-takes-the-record-of-the-next-page-of-its-file",
                        *page == record.page,
                        true
                    ))
                .then_some(true),
                _ => None,
            });
            ends.next_back() == Some(true)
        };
        let ended: BTreeSet<(FileKey, PageId)> = (changes.iter())
            .filter_map(|c| match c {
                RecordChange::Record(r) if ended(r) => Some((r.file.clone(), r.page.clone())),
                _ => None,
            })
            .collect();
        let left_a_file: BTreeSet<PageId> = (changes.iter())
            .filter_map(|c| match c {
                RecordChange::End { page, .. } => Some(page.clone()),
                _ => None,
            })
            .collect();
        // Such a page had a file, so its next file is a known one at once.
        let replaced: BTreeSet<PageId> = (self.no_file.values())
            .filter(|row| matches!(row.why, WhyNoFile::Replaced { .. }))
            .map(|row| row.page.clone())
            .collect();
        for change in changes {
            match change {
                RecordChange::Record(r) if ended.contains(&(r.file.clone(), r.page.clone())) => {}
                RecordChange::Mark { file, .. } => {
                    unreachable!("the job saves the mark of {file:?} itself")
                }
                // The memory has them since the end of the job.
                RecordChange::OtherMarks(_) => {}
                RecordChange::Record(record) => {
                    let reached = reached.get(record.file.as_str());
                    let taken = reached
                        .and_then(|r| r.taken.clone())
                        .or_else(|| self.of_same_page(&record, "taken"))
                        .unwrap_or_else(|| "0".into());
                    let refused = reached
                        .and_then(|r| r.refused.clone())
                        .or_else(|| self.of_same_page(&record, "refused_page"))
                        .unwrap_or_else(|| "-1".into());
                    // An older record in this save gave the file to its page.
                    let older: BTreeSet<String> = (rows.iter())
                        .filter(|(place, page, c)| {
                            *place == HOME
                                && page != record.page.as_str()
                                && field(c, "file") == record.file.as_str()
                        })
                        .map(|(_, page, _)| page.clone())
                        .collect();
                    planted_faults::fault!(
                        "holon-file-sync::a-page-gets-the-file-back-that-a-later-record-of-the-save-took",
                        rows.retain(|(place, page, _)| {
                            !(matches!(*place, HOME | PAGE_NOW) && older.contains(page))
                        }),
                        ()
                    );
                    rows.extend(self.no_home(&record.file));
                    rows.extend(self.record_goes(&record.file, Some(&record)));
                    let mut own = self.record_rows(&record, &taken, &refused);
                    let alone = reached.is_some_and(|r| r.alone);
                    let row = &mut own[0].2;
                    *row = with(row.clone(), [("refused_alone", flag(alone))]);
                    rows.extend(own);
                    // The file of a new page is no known one before the next
                    // listing.
                    let of_other_page = (self.records.get(&record.file))
                        .is_some_and(|old| old.synced().is_some() && old.page != record.page);
                    if of_other_page && !left_a_file.contains(&record.page) {
                        self.known_files.remove(&record.file);
                    }
                    if planted_faults::fault!(
                        "holon-file-sync::the-next-file-of-a-replaced-page-is-no-known-one",
                        replaced.contains(&record.page),
                        false
                    ) {
                        self.known_files.insert(record.file.clone());
                    }
                    match record.being_taken_in {
                        Some(mark) => self.marked.insert(record.file.clone(), mark),
                        None => self.marked.remove(&record.file),
                    };
                    self.record_in(record);
                }
                // See `record_ends`: a record that the memory has now is newer.
                RecordChange::End { file, .. } => rows.extend(self.no_home(&file)),
                RecordChange::Slot(row) => {
                    pages.insert(row.page.clone());
                    // The save of a page changes only this, and compares
                    // nothing.
                    let of_page = self.slots.get(&row.name).is_some_and(|old| {
                        let back = old.back.clone();
                        old.back != row.back
                            && SlotRow {
                                back,
                                ..row.clone()
                            } == *old
                    });
                    let owed = self.text_of(SLOT, &row.name.0, "compare");
                    self.slot_in(row.clone());
                    rows.extend(self.holon_took_it(&row));
                    let needs = self.num_of(STORE_NOW, "Global", "no");
                    let mut slot_rows = self.slot_rows(&row, needs);
                    slot_rows.pop();
                    if planted_faults::fault!(
                        "holon-file-sync::a-save-of-the-page-ends-the-compare-that-its-slot-owes",
                        of_page,
                        false
                    ) && let Some(owed) = owed
                    {
                        let slot = &mut slot_rows[0].2;
                        *slot = with(slot.clone(), [("compare", owed)]);
                    }
                    rows.extend(slot_rows);
                }
                RecordChange::EndSlot(name) => {
                    if let Some(row) = self.slot_out(&name) {
                        pages.insert(row.page);
                    }
                }
                RecordChange::NoFile(no_file) => {
                    let page = no_file.page.clone();
                    let replaced = matches!(no_file.why, WhyNoFile::Replaced { .. });
                    let is_new = (self.no_file.get(&page)).is_none_or(|old| old.why != no_file.why);
                    // Its job had the proof.
                    if !replaced && is_new {
                        self.told.losses.insert(page.clone(), no_file.why.clone());
                    }
                    let unproven = is_new || self.is_unread_page(&page);
                    rows.push(no_file_row(&page, Some(&no_file), unproven));
                    // The page lives, so it can get a file again.
                    let lives = planted_faults::fault!(
                        "holon-file-sync::a-replaced-page-is-forgotten-with-its-record",
                        self.token(PAGE_NOW, page.as_str())
                            .filter(|now| replaced && field(now, "no") != NO_PAGE),
                        None
                    );
                    rows.extend(lives.map(|now| (PAGE_NOW, page.as_str().to_string(), now)));
                    // A page whose first write did not end has no row yet, and
                    // only a row can owe the question to the store.
                    let no_home = planted_faults::fault!(
                        "holon-file-sync::a-replaced-page-that-never-had-a-record-is-told-to-nobody",
                        self.token(HOME, page.as_str()).is_none()
                            && !rows
                                .iter()
                                .any(|(place, of, _)| { *place == HOME && of == page.as_str() }),
                        false
                    );
                    if no_home {
                        let none = content([("file", String::new())]);
                        rows.push((HOME, page.as_str().to_string(), none));
                    }
                    Arc::make_mut(&mut self.no_file).insert(page, no_file);
                }
                RecordChange::EndNoFile(page) => {
                    rows.extend(self.together_ends(&page));
                    rows.extend(self.no_file_ends(&page));
                }
                RecordChange::Hidden(row) => self.row_known(row),
                RecordChange::EndHidden { line, at } => {
                    // The job that ended this row knew the older ones too.
                    let named = self.hidden.get(&line).is_some_and(|h| h.at <= at);
                    if planted_faults::fault!(
                        "holon-file-sync::a-job-that-hangs-tells-a-row-that-ended",
                        true,
                        false
                    ) {
                        for run in self.running.values() {
                            let mut begun = run.begun.lock().expect("no panic holds it");
                            begun.hidden.retain(|h| h.line != line || h.at > at);
                        }
                    }
                    if planted_faults::fault!(
                        "holon-file-sync::the-end-of-an-old-row-ends-a-newer-row-of-the-line",
                        named,
                        true
                    ) {
                        Arc::make_mut(&mut self.hidden).remove(&line);
                    }
                }
                // The memory has it since it was asked to be saved.
                RecordChange::GoneTogether(_) | RecordChange::JoinRead | RecordChange::Kept(_) => {}
                RecordChange::EndKept { copy, saved } => {
                    let named = (self.lost_in_copies.get(&copy)).is_some_and(|r| r.saved == saved);
                    if planted_faults::fault!(
                        "holon-file-sync::the-end-of-an-older-copy-ends-the-values-of-a-newer-one",
                        named,
                        true
                    ) {
                        self.lost_in_copies.remove(&copy);
                    }
                }
                // See `notes_landed`.
                RecordChange::Notes(_) | RecordChange::History { .. } => {}
            }
        }
        rows.extend(pages.iter().map(|page| self.page_slots_row(page)));
        self.compare_pasted(&mut rows);
        rows
    }

    /// A line that went from the last file whose record names it can stand in a
    /// slot alone, which was taken in while the line lived there.
    fn compare_pasted(&mut self, rows: &mut Vec<Row>) {
        let gone = std::mem::take(&mut self.no_record_names);
        if gone.is_empty() && self.gone_beside.is_empty() {
            return;
        }
        let unsaved = (self.pending.values().chain(self.saving.values()))
            .flat_map(|p| &p.changes)
            .filter_map(|c| match c {
                RecordChange::Slot(row) => Some(row.name.clone()),
                _ => None,
            });
        // Their view can be older than the end of the line.
        let taken_in: BTreeSet<SlotName> = (self.running.values())
            .filter(|run| *run.transition == *TAKE_SLOT)
            .map(|run| SlotName(run.subject.clone()))
            .chain(unsaved)
            .collect();
        let taken_in = planted_faults::fault!(
            "holon-file-sync::a-line-that-goes-while-its-slot-is-taken-in-orders-no-compare",
            taken_in,
            BTreeSet::new()
        );
        for (name, row) in self.slots.iter().filter(|_| !gone.is_empty()) {
            if taken_in.contains(name) || !row.pasted.is_disjoint(&gone) {
                let beside = self.gone_beside.entry(name.clone()).or_default();
                beside.extend(gone.iter().cloned());
            }
        }
        let (wait, ready) = (std::mem::take(&mut self.gone_beside).into_iter())
            .partition::<BTreeMap<_, _>, _>(|(name, _)| taken_in.contains(name));
        self.gone_beside = wait;
        for (name, lines) in ready {
            let Some(slot) = self.slots.get(&name) else {
                continue;
            };
            if planted_faults::fault!(
                "holon-file-sync::a-line-that-goes-beside-its-paste-in-a-slot-orders-no-compare",
                slot.pasted.is_disjoint(&lines),
                true
            ) {
                continue;
            }
            let new = (rows.iter().rev())
                .find(|(place, subject, _)| *place == SLOT && *subject == name.0)
                .map(|(_, _, c)| c.clone());
            let row = new
                .or_else(|| self.token(SLOT, &name.0))
                .expect("a slot of the memory has its row");
            rows.push((SLOT, name.0, with(row, [("compare", flag(true))])));
        }
    }

    /// The record that the file has now says if a follow is owed.
    pub(super) fn follow_owed_row(&self, file: &FileKey, at: String) -> Row {
        let owes = |r: &Arc<FileRecord>| !r.owes.is_empty();
        let pending = flag(self.records.get(file).is_some_and(owes));
        (
            FOLLOW_OWED,
            file.as_str().to_string(),
            content([("pending", pending), ("at", at)]),
        )
    }

    pub(super) fn followed(&mut self, run: &Running, followed: Result<(), Reason>) -> Vec<Row> {
        let file = run.subject.as_str();
        let key = file_key(file);
        if planted_faults::fault!(
            "holon-file-sync::the-end-of-a-follow-counts-for-the-next-record-of-its-path",
            run.overtaken,
            false
        ) {
            return vec![self.follow_owed_row(&key, "0".into())];
        }
        match followed {
            Ok(()) => {
                assert!(!self.job_runs(file), "a job of {file} beside its follow");
                self.told.follow_failed.remove(&key);
                let mut record = (*self.records[&key]).clone();
                let Work::Follow(_, given) = &run.work else {
                    unreachable!("a follow ended")
                };
                record.owes.remove(given);
                let more = !record.owes.is_empty();
                // `Unsaved` first: once `FollowOwed` is back, only it keeps a
                // job from starting on the record of before the follow.
                let record = vec![RecordChange::Record(Arc::new(record))];
                let mut rows = self.pending_rows(file, record.into());
                rows.push((
                    FOLLOW_OWED,
                    file.to_string(),
                    content([("pending", flag(more)), ("at", "0".into())]),
                ));
                rows
            }
            Err(reason) => {
                self.told.follow_failed.insert(key, reason);
                vec![(
                    FOLLOW_OWED,
                    file.to_string(),
                    content([("pending", flag(true)), ("at", self.at(RETRY_MS))]),
                )]
            }
        }
    }

    /// At a late end: the mark that the hang left goes, the end itself says
    /// what is known now.
    pub(super) fn unhang_mark(&mut self, run: &Running) -> Vec<Row> {
        let file = file_key(&run.key);
        if !self.records.contains_key(&file) {
            match run.mark_before {
                Some(mark) => self.tried.insert(file, mark),
                None => self.tried.remove(&file),
            };
            return Vec::new();
        }
        let marked = self
            .records
            .get(&file)
            .is_some_and(|r| r.being_taken_in != run.mark_before);
        if marked
            && planted_faults::fault!(
                "holon-file-sync::a-refused-late-store-change-leaves-its-mark",
                true,
                false
            )
        {
            self.mark(&file, run.mark_before)
        } else {
            Vec::new()
        }
    }

    fn mark(&mut self, file: &FileKey, mark: Option<TakenText>) -> Vec<Row> {
        let mut record = (*self.records[file]).clone();
        record.being_taken_in = mark;
        let of = |name| {
            self.text_of(RECORD, file.as_str(), name)
                .expect("a record row")
        };
        let rows = self.record_rows(&record, &of("taken"), &of("refused_page"));
        self.record_in(Arc::new(record));
        rows
    }

    /// The disk gets the mark of the memory back.
    pub(super) fn mark_of_memory(&mut self, key: &str) -> Vec<Row> {
        let file = file_key(key);
        let (Some(on_disk), Some(record)) = (self.marked.get(&file), self.records.get(&file))
        else {
            return Vec::new();
        };
        if record.being_taken_in.as_ref() == Some(on_disk) {
            return Vec::new();
        }
        match self.pending.values_mut().find(|p| p.of.contains(key)) {
            Some(pending) => {
                pending.again.insert(key.to_string());
                Vec::new()
            }
            None => self.save_again(key),
        }
    }

    /// The take-in of a slot knows now what the store has of its text.
    fn slot_taken(&mut self, slot: &SlotRow, over: &BTreeMap<LineId, i128>) -> Vec<Row> {
        self.slot_turns.remove(&slot.name);
        let (_, hash) = slot.decided;
        let taken = matches!(&slot.old, Base::Known { text, .. } if TextHash::of(text) == hash);
        let file = self.file_of_slot(slot);
        let Some(record) = self.records.get(&file) else {
            return Vec::new();
        };
        let mark = record.being_taken_in;
        let ends = planted_faults::fault!(
            "holon-file-sync::a-take-in-of-a-slot-keeps-the-mark-of-its-text",
            taken && mark == Some(TakenText::Known(hash)),
            false
        );
        if !ends && over.is_empty() {
            return Vec::new();
        }
        let mut record = FileRecord::clone(record);
        record.over.extend(over.clone());
        self.record_in(Arc::new(record));
        self.mark(&file, mark.filter(|_| !ends))
    }

    pub(super) fn keep_begun(&mut self, run: &Running) {
        if matches!(&run.work, Work::Job(Job::TakeIn(_) | Job::TakeSlot(_))) {
            let begun = run.begun.lock().expect("no panic holds it").clone();
            // The job that saved them tells them, or it ended.
            let begun = Begun {
                hidden: Vec::new(),
                kept: Vec::new(),
                ..begun
            };
            self.begun.insert(file_key(&run.key), begun);
        }
    }

    /// The store can have the change of this take-in. `text`: what it read.
    pub(super) fn in_doubt(&mut self, run: &Running, text: TakenText) -> Vec<Row> {
        let takes_in = match &run.work {
            Work::Job(Job::TakeIn(_) | Job::TakeSlot(_)) => true,
            Work::Job(Job::Answer(asked, answer)) => {
                let of_file = planted_faults::fault!(
                    "holon-file-sync::a-removal-of-a-page-marks-a-file-with-the-name-of-the-page",
                    matches!(asked, Asked::File(_)),
                    true
                );
                of_file && answer.choice == Choice::AcceptRemoval
            }
            _ => false,
        };
        let file = file_key(&run.key);
        if !takes_in {
            return Vec::new();
        }
        // The file can get one more name before a take-in ends, and then only
        // the old record leads to the page.
        let home = run.begun.lock().expect("no panic holds it").home.clone();
        let mut rows = Vec::new();
        if let Some(home) = home.filter(|home| *home != file)
            && let Some(record) = self.records.get(&home)
            && planted_faults::fault!(
                "holon-file-sync::a-take-in-of-a-new-name-that-hangs-marks-only-the-new-name",
                true,
                false
            )
        {
            let mark = text.over(record.being_taken_in);
            rows = self.mark(&home, Some(mark));
        }
        let Some(record) = self.records.get(&file) else {
            if planted_faults::fault!(
                "holon-file-sync::a-file-without-a-record-forgets-its-first-try",
                true,
                false
            ) {
                let mark = text.over(self.tried.get(&file).copied());
                self.tried.insert(file, mark);
            }
            return rows;
        };
        if planted_faults::fault!(
            "holon-file-sync::a-take-in-whose-end-is-not-known-leaves-no-mark",
            true,
            false
        ) {
            let mark = text.over(record.being_taken_in);
            rows.extend(self.mark(&file, Some(mark)));
        }
        rows
    }

    fn no_file_ends(&mut self, page: &PageId) -> Vec<Row> {
        Arc::make_mut(&mut self.no_file).remove(page);
        self.page_has_file(page.as_str());
        vec![no_file_row(page, None, false)]
    }

    /// The file whose record a job changes, as the key of its save.
    fn job_key(&self, run: &Running, end: &JobEnd) -> String {
        let subject = run.subject.as_str();
        match &*run.transition {
            _ if run.first_write() || &*run.transition == WRITE_OUT => end
                .opened
                .as_ref()
                .map(|r| r.file.as_str().to_string())
                .or_else(|| self.home_of(subject))
                .or_else(|| {
                    end.after
                        .iter()
                        .flat_map(|a| &a.changes)
                        .find_map(|c| match c {
                            RecordChange::Record(r) => Some(r.file.as_str().to_string()),
                            _ => None,
                        })
                })
                .unwrap_or_else(|| subject.to_string()),
            TAKE_IN | GIVE_ANSWER | TAKE_SLOT | PAGE_LOST => run.key.clone(),
            other => panic!("{other} is no job"),
        }
    }

    /// What a job saw and saved on the disk. It counts also after the time
    /// limit of the job.
    pub(super) fn job_disk(&mut self, run: &Running, key: &str, end: &mut JobEnd) -> Vec<Row> {
        let mut rows = Vec::new();
        let key = end
            .opened
            .as_ref()
            .map_or_else(|| key.to_string(), |r| r.file.as_str().to_string());
        let key = key.as_str();
        // A job of a page without a file: its key is the page, no file.
        let lost = planted_faults::fault!(
            "holon-file-sync::the-path-of-a-lost-page-is-told-as-a-file-with-the-name-of-the-page",
            *run.transition == *PAGE_LOST,
            false
        );
        if (run.first_write() || lost) && key == run.subject {
            if planted_faults::fault!(
                "holon-file-sync::a-first-write-does-not-tell-that-the-vault-went",
                matches!(end.seen, Some(DiskSeen::FolderNotPresent)),
                false
            ) {
                rows.extend(self.vault_went());
            }
            end.seen = None;
        }
        if let Some(mark) = end.marked {
            self.marked.insert(file_key(key), mark);
        }
        self.keep_learned(run, end);
        self.jobs_hear_of_late_end(run, end);
        rows.extend(self.forgot(
            std::mem::take(&mut end.forgot),
            std::mem::take(&mut end.forgot_rows),
        ));
        rows.extend(self.marks_go_back(
            std::mem::take(&mut end.take_back),
            std::mem::take(&mut end.take_back_rows),
        ));
        self.keep_begun(run);
        // The record of a deleted page stands until a listing proves that its
        // file is gone, so only the open write tells that the file goes.
        let gone_page = (end.opened.as_ref())
            .or(self.records.get(&file_key(key)).map(|r| &**r))
            .filter(|record| {
                let change = record.open_write.as_ref().map(|open| &open.change);
                *run.transition == *WRITE_OUT && matches!(change, Some(FileChange::Remove { .. }))
            })
            .map(|record| record.page.clone());
        let homeless = run.first_write();
        // The job ended the row on the disk in the save of its open write.
        if planted_faults::fault!(
            "holon-file-sync::a-page-that-got-its-file-from-an-answer-is-still-asked-about",
            end.opened.is_some() && run.answers_about_a_page(),
            false
        ) {
            let page = super::page_id(&run.subject);
            rows.extend(self.together_ends(&page));
            rows.extend(self.no_file_ends(&page));
        }
        let page_moved = self.page_moved(run);
        let too_late = run.hung
            || page_moved
            || self.other_page_has_file(run)
            || self.has_other_file(run, end);
        if too_late
            && (homeless || self.other_page_has_file(run))
            && !self.wrote_over_a_removal(end)
            && end
                .opened
                .as_ref()
                .is_some_and(|r| self.has_record(&r.file))
        {
            // A take-in or a write of another page made a newer record while
            // the write ran.
            let record = end.opened.take().expect("checked above");
            let file = record.file.as_str();
            rows.extend(self.save_again(file));
        }
        // The page got another file meanwhile, or nothing was written.
        let other_home = self.home_of(&run.subject).is_some_and(|home| home != key);
        let not_there = matches!(end.seen, Some(DiskSeen::Gone(_)));
        let ends = planted_faults::fault!(
            "holon-file-sync::a-first-write-that-ends-late-keeps-its-record",
            page_moved || too_late && homeless && (other_home || not_there),
            false
        );
        let dropped = end.opened.take_if(|_| ends);
        let opened = end.opened.is_some();
        if let Some(record) = end.opened.take() {
            let file = record.file.as_str().to_string();
            let taken = self
                .of_same_page(&record, "taken")
                .unwrap_or_else(|| "0".into());
            // The save of the other record can land after the job saved this
            // one.
            let beside_another = planted_faults::fault!(
                "holon-file-sync::the-disk-keeps-the-record-that-landed-beside-a-first-write",
                homeless && self.has_record(&record.file),
                false
            );
            rows.extend(self.no_home(&record.file));
            rows.extend(self.record_goes(&record.file, Some(&record)));
            rows.extend(self.record_rows(&record, &taken, "-1"));
            rows.push((
                LAST_WRITE,
                record.page.as_str().to_string(),
                content([("at", self.at(0))]),
            ));
            // A write that ran already when the older record ended.
            let after_end = planted_faults::fault!(
                "holon-file-sync::the-end-of-an-older-record-takes-the-saved-one-of-a-newer-write",
                self.end_is_unsaved(&record.file),
                false
            );
            // The disk holds the open write of a job that stopped before its
            // first step on the disk.
            let not_begun = planted_faults::fault!(
                "holon-file-sync::a-write-that-did-not-begin-keeps-its-open-write-on-the-disk",
                record.open_write.is_none(),
                false
            );
            if after_end || not_begun {
                rows.extend(self.save_again(&file));
            }
            // The save that ended the row can have failed.
            if not_begun && run.answers_about_a_page() {
                let ends = vec![RecordChange::EndNoFile(record.page.clone())];
                rows.extend(self.pending_rows(&file, ends.into()));
            }
            let record = Arc::new(record);
            if let Some(row) = &end.opened_slot {
                self.jobs_hear_of_slot(row);
            }
            self.record_in(record.clone());
            if beside_another {
                let reached = Reached {
                    taken: Some(taken),
                    refused: Some("-1".into()),
                    alone: false,
                };
                let changes = Pending {
                    changes: vec![RecordChange::Record(record)],
                    reached: BTreeMap::from([(file.clone(), reached)]),
                    ..Pending::default()
                };
                rows.extend(self.pending_rows(&file, changes));
            }
        }
        if let Some(row) = end.opened_slot.take() {
            self.slot_in(row.clone());
            rows.extend(self.slot_rows(&row, None));
            rows.extend(self.holon_took_it(&row));
            let written =
                (end.after.iter().flat_map(|after| &after.changes)).find_map(|c| match c {
                    RecordChange::Record(record) if record.file == row.file => Some(record),
                    _ => None,
                });
            if let Some(shown) = &end.came_off {
                for run in self.running.values_mut() {
                    planted_faults::fault!(
                        "holon-file-sync::a-look-brings-back-the-text-that-a-write-took-off",
                        run.reads_since(&row.file, Some(row.page.clone()), shown),
                        ()
                    );
                }
                self.text_came_off(&row, shown, written.map(|record| &**record));
            }
        }
        match &end.seen {
            Some(disk) => {
                let looked = self.text_of(ON_DISK, key, "seen");
                let gone_before = looked.as_deref() == Some("gone");
                // The file can have been there between two looks, and a person
                // can have renamed it.
                if opened && gone_before && matches!(disk, DiskSeen::Gone(_)) {
                    rows.extend(self.left_rows());
                }
                let other = looked.filter(|looked| *looked != seen(disk));
                rows.extend(self.job_saw(key, disk, &end.names));
                // A look that ended during the job saw a text that may be
                // newer.
                if self.text_of(ON_DISK, key, "look") != run.look {
                    rows.push(hint(key));
                    if let Some(looked) = other {
                        self.told.two_texts.insert(file_key(key), looked);
                    }
                }
                // The job refused the text of a look, and found no file itself.
                // A refusal without a text is about a file that cannot come.
                let refused_now = end.after.iter().flat_map(|a| &a.changes).any(|c| {
                    let old = self.records.get(&file_key(key)).map(|r| &r.refusal);
                    matches!(c, RecordChange::Record(r) if r.file.as_str() == key
                        && planted_faults::fault!(
                            "holon-file-sync::a-name-that-the-disk-refused-is-not-told-before-its-file-comes",
                            r.refusal.as_ref().is_some_and(|refusal| refusal.saw.is_some()),
                            r.refusal.is_some()
                        )
                        && old != Some(&r.refusal))
                });
                if planted_faults::fault!(
                    "holon-file-sync::a-copy-is-told-though-the-job-that-refused-it-found-it-gone",
                    refused_now && matches!(disk, DiskSeen::Gone(_)),
                    false
                ) {
                    self.told.two_texts.insert(file_key(key), "gone".into());
                }
            }
            None if opened => rows.push((
                SETTLES,
                key.to_string(),
                content([(
                    "at",
                    self.at(planted_faults::fault!(
                        "holon-file-sync::the-last-look-does-not-wait-for-the-program-that-still-writes",
                        SETTLE_MS,
                        0
                    )),
                )]),
            )),
            None => {}
        }
        if let Some(FileRecord { file, page, .. }) = dropped {
            rows.extend(self.record_ends(&file, &page, None));
            let key = file.as_str().to_string();
            let ends = vec![RecordChange::End { file, page }];
            rows.extend(self.pending_rows(&key, ends.into()));
        }
        // A first write has the key of its page.
        for key in [run.key.as_str(), key] {
            if self.saved_again_later.contains(&file_key(key)) {
                rows.extend(self.save_again(key));
            }
        }
        let told = (run.begun.lock().expect("no panic holds it").hidden).clone();
        for row in told {
            self.row_known(row);
        }
        let lost_page = || {
            let changes = end.after.iter().flat_map(|a| &a.changes);
            changes.into_iter().find_map(|c| match c {
                RecordChange::EndNoFile(page) | RecordChange::End { page, .. }
                    if *run.transition == *PAGE_LOST && self.not_compared.contains(page) =>
                {
                    Some(page.clone())
                }
                _ => None,
            })
        };
        let went = gone_page.or_else(lost_page);
        // With a note about its name, the page gets a file again.
        if let Some(after) = (end.after.as_ref()).filter(|a| {
            *run.transition == *PAGE_LOST && !a.store.is_empty() && a.name_goes.is_none()
        }) {
            for change in &after.changes {
                if let RecordChange::EndNoFile(page) = change
                    && !self.not_compared.contains(page)
                    && let Some(WhyNoFile::Going { at }) =
                        self.no_file.get(page).map(|row| &row.why)
                {
                    self.told.went_pages.insert(page.clone(), at.clone());
                }
            }
        }
        for row in end.kept.drain(..) {
            let copy = row.at.clone();
            // The one notice of a start has no room for the place of a page.
            let has_place = planted_faults::fault!(
                "holon-file-sync::the-notice-of-a-start-hides-where-a-page-may-be",
                row.may_be_in.is_some(),
                false
            );
            if let Some(page) = went.as_ref().filter(|_| !has_place) {
                self.told.gone_at_start.insert(copy.clone(), page.clone());
            }
            self.told.kept.insert(copy.clone(), EffectId(self.next_id));
            rows.extend(self.copy_names_nothing(&copy));
            let row = row.over(self.lost_in_copies.get(&copy));
            self.lost_in_copies.insert(copy, row);
        }
        rows
    }

    /// The end of a job that hung is no news about a line that another job
    /// found out about since its start: such a line must not look cut from its
    /// file.
    fn keep_learned(&mut self, run: &Running, end: &mut JobEnd) {
        if run.learned.is_empty() {
            return;
        }
        let learns = |sync: &Self, record: &mut FileRecord| {
            let named = sync.lines_of_record(record);
            let marks = run.learned.iter().filter(|(id, _)| named.contains(*id));
            record.learn_marks(&marks.map(|(id, m)| (id.clone(), m.clone())).collect());
            let now = sync.records.get(&record.file);
            let same_sync = |now: &&Arc<FileRecord>| {
                now.page == record.page && known_text(&now.base) == known_text(&record.base)
            };
            if let Some(now) = now.filter(same_sync) {
                let stand = (run.learned.iter()).filter(|(id, m)| now.lines.get(*id) == Some(*m));
                record
                    .lines
                    .extend(stand.map(|(id, m)| (id.clone(), m.clone())));
            }
        };
        if let Some(record) = &mut end.opened {
            learns(self, record);
            self.saved_again_later.insert(record.file.clone());
        }
        let changes = end.after.iter_mut().flat_map(|a| &mut a.changes);
        let mut own = false;
        for change in changes {
            match change {
                // The record of the file itself is the first one.
                RecordChange::Record(record) if !own => {
                    own = true;
                    learns(self, Arc::make_mut(record));
                }
                RecordChange::Slot(row)
                    if planted_faults::fault!(
                        "holon-file-sync::a-line-that-went-during-a-hung-job-looks-cut-from-its-slot",
                        true,
                        false
                    ) =>
                {
                    let named = self.lines_of_base(&row.old);
                    let copies = run.learned.iter().filter(|(_, m)| **m == LineMark::Copy);
                    let copies = copies.map(|(id, _)| id).filter(|id| named.contains(*id));
                    row.pasted.extend(copies.cloned());
                }
                _ => {}
            }
        }
    }

    /// The jobs that run read the records from before this end.
    fn jobs_hear_of_late_end(&mut self, run: &Running, end: &JobEnd) {
        if planted_faults::fault!(
            "holon-file-sync::a-job-does-not-hear-that-a-job-that-hung-ended",
            !run.hung,
            true
        ) {
            return;
        }
        let changes = || end.after.iter().flat_map(|a| &a.changes);
        // The record of the file itself is the first one.
        let own = changes().find_map(|c| match c {
            RecordChange::Record(record) => Some(&record.file),
            _ => None,
        });
        let files = end.opened.iter().map(|r| &r.file).chain(own);
        let slots = changes().filter_map(|c| match c {
            RecordChange::Slot(row) => Some(Holder::Slot(row.name.clone())),
            _ => None,
        });
        let late = files.map(|f| Holder::Record(f.clone())).chain(slots);
        let late = BTreeSet::from_iter(late);
        for job in self.running.values_mut() {
            job.ended_late.extend(late.iter().cloned());
        }
    }

    /// The lines that a job took into its page. Lines that Holon wrote were not
    /// cut by anybody.
    fn lines_taken(&self, run: &Running, changes: &[RecordChange]) -> BTreeSet<LineId> {
        if planted_faults::fault!(
            "holon-file-sync::a-line-that-holon-wrote-counts-as-pasted-for-a-hung-job",
            matches!(&*run.transition, WRITE_OUT | PAGE_LOST),
            false
        ) {
            return BTreeSet::new();
        }
        let of_page = |record: &FileRecord| {
            let mut lines = self.lines_of_base(&record.base);
            lines.retain(|id| {
                planted_faults::fault!(
                    "holon-file-sync::a-copy-in-another-file-is-the-line-for-a-hung-job",
                    !matches!(
                        record.lines.get(id),
                        Some(LineMark::Copy | LineMark::CutCopy | LineMark::Waits { .. })
                    ),
                    true
                )
            });
            lines
        };
        let mut taken: BTreeSet<LineId> = BTreeSet::new();
        let own = changes.iter().find_map(|change| match change {
            RecordChange::Record(record) => Some(record),
            _ => None,
        });
        if let Some(record) = own {
            let before = self.records.get(&record.file).map(|r| of_page(r));
            let before = before.unwrap_or_default();
            taken.extend(of_page(record).difference(&before).cloned());
        }
        for change in changes {
            if let RecordChange::Slot(row) = change {
                let before = self.slots.get(&row.name).map(|old| &old.pasted);
                let new = |id: &&LineId| before.is_none_or(|before| !before.contains(*id));
                taken.extend(row.pasted.iter().filter(new).cloned());
            }
        }
        taken
    }

    /// A job that hangs can name the lines that another one took.
    fn hung_jobs_learn(&mut self, taken: &BTreeSet<LineId>) {
        if planted_faults::fault!(
            "holon-file-sync::a-line-that-another-file-took-during-a-hung-job-looks-cut",
            false,
            true
        ) {
            return;
        }
        for hung in self.running.values_mut().filter(|r| r.hung) {
            let marks = taken.iter().map(|id| (id.clone(), LineMark::Copy));
            hung.learned.extend(marks);
        }
    }

    /// The new marks of the pages without a file, put into the rows of now. A
    /// page can lose its file or get one while the job runs, so a mark of a
    /// record can go into a row, and the reverse: those records are given back.
    pub(super) fn rows_learn(&self, records: &[OtherMarks], after: &mut After) -> Vec<OtherMarks> {
        // Such a row has the marks that the job of its page was given.
        for change in &mut after.changes {
            let RecordChange::NoFile(row) = change else {
                continue;
            };
            let home = self.home_of(row.page.as_str());
            let record = home.and_then(|home| self.records.get(&file_key(&home)));
            let of_record = record.filter(|r| r.page == row.page).map(|r| &r.lines);
            let of_row = self.no_file.get(&row.page).map(|r| &r.lines);
            for lines in [of_record, of_row].into_iter().flatten() {
                row.lines.extend(copies(lines));
            }
        }
        let mut learn = std::mem::take(&mut after.rows_learn);
        for record in records {
            if !self.records.contains_key(&record.file) {
                let lines = learn.entry(record.page.clone()).or_default();
                lines.extend(copies(&record.marks));
            }
        }
        let mut out = Vec::new();
        let unsaved = self.unsaved_rows();
        for (page, marks) in learn {
            let row = unsaved.get(&page).copied();
            if let Some(row) = row.or_else(|| self.no_file.get(&page)) {
                let mut row = row.clone();
                row.lines.extend(planted_faults::fault!(
                    "holon-file-sync::the-net-forgets-the-marks-that-a-job-made-for-a-page-without-a-file",
                    marks,
                    BTreeMap::new()
                ));
                after.changes.push(RecordChange::NoFile(row));
            } else if let Some(home) = self.home_of(page.as_str())
                && let Some(record) = self.records.get(&file_key(&home))
                && record.page == page
            {
                let file = record.file.clone();
                out.push(OtherMarks {
                    file,
                    page,
                    marks,
                    first_at: None,
                });
            }
        }
        out
    }

    /// The marks that a job saved before its store change.
    pub(super) fn forgot(&mut self, records: Vec<OtherMarks>, saved: Vec<NoFile>) -> Vec<Row> {
        let mut after = After {
            rows_learn: (saved.iter())
                .map(|row| (row.page.clone(), copies(&row.lines).into_iter().collect()))
                .collect(),
            ..After::default()
        };
        let learn = self.rows_learn(&records, &mut after);
        let mut rows = self.other_files_learn(records, &[]);
        rows.extend(self.other_files_learn(learn, &[]));
        // The job wrote the row of a page that has none any more.
        let ended = saved.iter().map(|row| &row.page);
        let unsaved: BTreeSet<PageId> = self.unsaved_rows().into_keys().cloned().collect();
        let ended =
            ended.filter(|page| !self.no_file.contains_key(page) && !unsaved.contains(page));
        let ended: Vec<_> = ended.cloned().map(RecordChange::EndNoFile).collect();
        for change in after.changes.into_iter().chain(ended) {
            let page = match &change {
                RecordChange::NoFile(row) => {
                    // The older row of an open save would go over this one.
                    let is_open = planted_faults::fault!(
                        "holon-file-sync::a-mark-goes-with-the-older-row-of-an-open-save",
                        unsaved.contains(&row.page),
                        false
                    );
                    if !is_open {
                        Arc::make_mut(&mut self.no_file).insert(row.page.clone(), row.clone());
                        if saved.contains(row) {
                            continue;
                        }
                    }
                    row.page.clone()
                }
                RecordChange::EndNoFile(page) => page.clone(),
                other => unreachable!("{other:?} is no row of a page"),
            };
            rows.extend(self.pending_rows(page.as_str(), vec![change].into()));
        }
        rows
    }

    /// The memory never had these marks, so its records and rows of now go over
    /// the ones on the disk.
    fn marks_go_back(
        &mut self,
        files: BTreeMap<FileKey, PageId>,
        pages: BTreeSet<PageId>,
    ) -> Vec<Row> {
        let mut rows = Vec::new();
        for (file, page) in files {
            let key = file.as_str().to_string();
            if self.records.contains_key(&file) {
                rows.extend(self.save_again(&key));
            } else if !self.has_record(&file) {
                let changes = vec![RecordChange::End { file, page }];
                rows.extend(self.pending_rows(&key, changes.into()));
            }
        }
        for page in pages {
            let key = page.as_str().to_string();
            let now = self.no_file.get(&page).cloned();
            let change = now.map_or(RecordChange::EndNoFile(page), RecordChange::NoFile);
            rows.extend(self.pending_rows(&key, vec![change].into()));
        }
        rows
    }

    /// So can the records and slots of the jobs that ended late during this
    /// one.
    fn late_ends_learn(
        &mut self,
        run: &Running,
        taken: &BTreeSet<LineId>,
        store: &[(StoreDoc, ChangeNo)],
    ) -> Vec<Row> {
        let mut records = Vec::new();
        let mut rows = Vec::new();
        for holder in &run.ended_late {
            match holder {
                Holder::Record(file) => {
                    let unsaved = self.unsaved_record(file);
                    let Some(now) = unsaved.or_else(|| self.records.get(file)) else {
                        continue;
                    };
                    let named = self.lines_of_record(now);
                    let marks = taken.intersection(&named);
                    let marks: BTreeMap<_, _> =
                        marks.map(|id| (id.clone(), LineMark::Copy)).collect();
                    if !marks.is_empty() {
                        records.push(OtherMarks {
                            file: now.file.clone(),
                            page: now.page.clone(),
                            marks,
                            first_at: None,
                        });
                    }
                }
                Holder::Slot(name) => {
                    let unsaved = self.unsaved_slots().filter(|row| row.name == *name);
                    let Some(now) = unsaved.last().or_else(|| self.slots.get(name)) else {
                        continue;
                    };
                    let mut next = now.clone();
                    let named = self.lines_of_base(&now.old);
                    next.pasted.extend(taken.intersection(&named).cloned());
                    if next != *now {
                        let key = self.file_of_slot(now).as_str().to_string();
                        let changes = Pending {
                            changes: vec![RecordChange::Slot(next)],
                            needs: self.needs_of_saves(&key),
                            ..Pending::default()
                        };
                        rows.extend(self.pending_rows(&key, changes));
                    }
                }
                other => unreachable!("no job ends with {other:?}"),
            }
        }
        rows.extend(self.other_files_learn(records, store));
        rows
    }

    /// What the saves of this file that did not end yet wait for.
    fn needs_of_saves(&self, key: &str) -> BTreeMap<String, i64> {
        let saves = self.saving.values().chain(self.pending.values());
        let mut needs = BTreeMap::new();
        for (doc, no) in saves.filter(|s| s.of.contains(key)).flat_map(|s| &s.needs) {
            let most = needs.entry(doc.clone()).or_insert(*no);
            *most = (*most).max(*no);
        }
        needs
    }

    /// The marks that a job made in the records of other files, put into the
    /// records of now: one of them can be newer than the one that the job read.
    fn other_files_learn(
        &mut self,
        others: Vec<OtherMarks>,
        store: &[(StoreDoc, ChangeNo)],
    ) -> Vec<Row> {
        let mut rows = Vec::new();
        for mut other in others {
            let key = other.file.as_str().to_string();
            let unsaved = planted_faults::fault!(
                "holon-file-sync::a-save-that-runs-takes-the-marks-of-another-job-away",
                self.unsaved_record(&other.file).cloned(),
                None
            );
            planted_faults::fault!(
                "holon-file-sync::the-net-forgets-the-marks-that-a-job-made-in-another-file",
                (),
                other.marks.clear()
            );
            if let Some(unsaved) = unsaved {
                let mut next = FileRecord::clone(&unsaved);
                next.learn(&other);
                if next != *unsaved {
                    let changes = Pending {
                        changes: vec![RecordChange::Record(Arc::new(next))],
                        needs: self.needs_of_saves(&key),
                        ..Pending::default()
                    };
                    rows.extend(self.pending_rows(&key, changes));
                }
            }
            let Some(now) = self.records.get(&other.file) else {
                continue;
            };
            let mut next = FileRecord::clone(now);
            next.learn(&other);
            let new = (next.lines.iter())
                .filter(|(id, mark)| now.lines.get(*id) != Some(*mark))
                .map(|(id, mark)| (id.clone(), mark.clone()));
            let new: BTreeMap<_, _> = planted_faults::fault!(
                "holon-file-sync::a-job-that-hung-takes-the-marks-of-another-job-out-of-its-record",
                new.collect(),
                BTreeMap::new()
            );
            let jobs = self.running.values_mut();
            for job in jobs.filter(|r| matches!(r.work, Work::Job(_)) && r.key == key) {
                job.learned.extend(new.clone());
            }
            let of = |name| self.text_of(RECORD, &key, name).expect("a record row");
            rows.extend(self.record_rows(&next, &of("taken"), &of("refused_page")));
            self.record_in(Arc::new(next));
            // Also marks that the job saved: a save of the whole record can
            // have landed after them.
            rows.extend(self.save_again(&key));
            if !store.is_empty() && (self.pending.values()).any(|save| save.of.contains(&key)) {
                let waits = Pending {
                    needs: super::needs_of(store),
                    ..Pending::default()
                };
                rows.extend(self.pending_rows(&key, waits));
            }
        }
        rows
    }

    /// What the job did on the disk stays; what it decided is too old.
    pub(super) fn job_concludes_nothing(&mut self, run: &Running, end: &mut JobEnd) -> Vec<Row> {
        self.told.failed.remove(&run.key);
        let mut rows = self.job_disk(run, &run.key, end);
        if let Some(text) = end.marked.filter(|_| self.page_got_another_file(run, end)) {
            rows.extend(self.in_doubt(run, text));
        }
        rows.extend(self.mark_of_memory(&run.key));
        rows
    }

    /// The page of the file of this write has another file since.
    pub(super) fn page_moved(&self, run: &Running) -> bool {
        planted_faults::fault!(
            "holon-file-sync::a-late-write-brings-the-record-of-the-old-path-back",
            matches!(&*run.transition, WRITE_OUT | PAGE_LOST)
                && run.key != run.subject
                && self
                    .home_of(&run.subject)
                    .is_some_and(|home| home != run.key),
            false
        )
    }

    /// The take-in gives its file a page that another file has, and does not
    /// end that one: the other file got the page while the job ran, or the job
    /// read another page id than the last look.
    pub(super) fn page_got_another_file(&self, run: &Running, end: &JobEnd) -> bool {
        let changes = || end.after.iter().flat_map(|a| &a.changes);
        let ends = |home: &FileKey| {
            changes().any(|c| matches!(c, RecordChange::End { file, .. } if file == home))
        };
        planted_faults::fault!(
            "holon-file-sync::a-take-in-gives-its-file-a-page-that-another-file-has",
            matches!(&*run.transition, TAKE_IN | GIVE_ANSWER)
                && changes().any(|c| match c {
                    RecordChange::Record(r) if matches!(r.base, Base::Known { .. }) => self
                        .home_of(r.page.as_str())
                        .map(|home| file_key(&home))
                        .is_some_and(|home| {
                            home != r.file && self.has_record(&home) && !ends(&home)
                        }),
                    _ => false,
                }),
            false
        )
    }

    /// The late first write made its file where the one of a page that goes
    /// was, and no job read it since.
    fn wrote_over_a_removal(&self, end: &JobEnd) -> bool {
        let Some(new) = &end.opened else { return false };
        let on_disk = end.seen.as_ref().and_then(crate::decide::shown);
        let wrote = match new.open_write.as_ref().map(|open| &open.change) {
            Some(FileChange::New { text, .. }) => on_disk.is_some_and(|s| s.text == *text),
            _ => false,
        };
        let goes = self.records.get(&new.file).is_some_and(|r| {
            let change = r.open_write.as_ref().map(|open| &open.change);
            r.page != new.page && matches!(change, Some(FileChange::Remove { .. }))
        });
        planted_faults::fault!(
            "holon-file-sync::a-late-write-over-a-removed-page-loses-its-record",
            wrote && goes,
            false
        )
    }

    /// A take-in gave the page a file while its first write ran. A write that
    /// wrote loses only against a record.
    fn has_other_file(&self, run: &Running, end: &JobEnd) -> bool {
        run.first_write()
            && self.home_of(&run.subject).is_some_and(|home| {
                end.opened.as_ref().is_none_or(|record| {
                    record.file.as_str() != home && self.has_record(&file_key(&home))
                })
            })
    }

    pub(super) fn job_ended(&mut self, run: &Running, mut end: JobEnd) -> Vec<Row> {
        if run.first_write() {
            if self.has_other_file(run, &end) {
                planted_faults::fault!(
                    "holon-file-sync::a-refusal-without-a-record-counts-beside-a-record",
                    {},
                    self.told.refused.extend(
                        end.refused
                            .take()
                            .map(|cause| (super::page_id(&run.subject), cause))
                    )
                );
                return self.job_concludes_nothing(run, &mut end);
            }
            self.keep_record_of_other_page(&mut end);
        }
        if self.page_moved(run)
            || self.other_page_has_file(run)
            || self.page_got_another_file(run, &end)
        {
            return self.job_concludes_nothing(run, &mut end);
        }
        if let Some((home, seen)) = end.home_went.take() {
            let mut rows = self.job_concludes_nothing(run, &mut end);
            rows.extend(self.disk_seen(home.as_str(), &seen, None));
            return rows;
        }
        if let Some(top) = end
            .after
            .as_ref()
            .and_then(|after| after.stays_shared.clone())
        {
            let page = super::page_id(&run.subject);
            // The page leaves this device with the top of its share, so it gets
            // no file before the end of that is known.
            if planted_faults::fault!(
                "holon-file-sync::a-page-does-not-wait-for-the-top-of-its-share",
                self.is_leaving(&top),
                false
            ) {
                end.after = None;
            } else {
                self.told.stay_shared.entry(top).or_default().insert(page);
            }
        }
        let key = self.job_key(run, &end);
        // No look watches the path of a page without a file, so only the next
        // try finds out that it can be read again.
        let answers_about_a_page = run.answers_about_a_page();
        let homeless = (matches!(&*run.transition, WRITE_OUT | PAGE_LOST) || answers_about_a_page)
            && key == run.subject;
        let unread = self
            .unreadable_file_at_path(run, &end)
            .map(|(path, cause)| {
                end.refused = Some(cause);
                end.after = Some(After::default());
                path
            });
        let concluded = end.after.is_some();
        let leaves = end.asks_path.take_if(|_| concluded);
        let left = leaves.as_ref().is_some_and(|path| {
            self.path_owner(path)
                .is_none_or(|by| by.as_str() == run.subject)
        });
        let finds_nothing = end.failed.is_none()
            && end.refused.is_none()
            && matches!(end.seen, Some(DiskSeen::Gone(_)))
            && end.after.as_ref().is_some_and(|a| a.changes.is_empty());
        let let_go = leaves.clone().unwrap_or_else(|| file_key(&key));
        let wait_path = unread.or(leaves).map(|path| {
            let shows = path_shows(|place, s, name| self.text_of(place, s, name), path.as_str());
            (path, shows)
        });
        // Another page has the path: a file there that nobody can read is no
        // failure of this job. The wait of its row ends when the path is free.
        let taken = planted_faults::fault!(
            "holon-file-sync::a-replaced-page-fails-while-nobody-can-read-its-path",
            *run.transition == *PAGE_LOST && field(&run.input, "look") == loss_look(""),
            false
        );
        if homeless && !taken && end.failed.is_none() && end.refused.is_none() {
            end.failed = match &end.seen {
                Some(DiskSeen::Unreadable(reason)) => Some(reason.clone()),
                Some(DiskSeen::FolderNotPresent) => Some(Reason("the vault is not there".into())),
                _ => None,
            };
            if end.failed.is_some() {
                end.after = None;
            }
        }
        if homeless {
            // This job reads the path of a replaced page and wants no file
            // there: the notice of its row names the other page.
            let writes = *run.transition != *PAGE_LOST;
            if let Some(by) = planted_faults::fault!(
                "holon-file-sync::a-page-whose-path-is-the-file-of-another-page-is-told-nothing",
                self.page_at_path(run, &end),
                None
            )
            .filter(|_| {
                planted_faults::fault!(
                    "holon-file-sync::a-replaced-page-is-told-again-that-its-path-is-taken",
                    writes,
                    true
                )
            }) {
                end.refused = Some(Cause::PathTaken { by });
            }
            let waited = self.homeless.remove(&run.subject);
            let listed_since = waited.is_some_and(|tried| tried != self.homeless_tried);
            if end.failed.is_none()
                && end.refused.is_none()
                && writes
                && let Some(cause) = self.unlisted_file_at_path(&end)
                && (listed_since
                    // Nothing tries an answer again, so its reason is told now.
                    || planted_faults::fault!(
                        "holon-file-sync::an-answer-that-cannot-be-carried-out-says-no-reason",
                        answers_about_a_page,
                        false
                    )
                    || self.told.refused.get(&super::page_id(&run.subject)) == Some(&cause))
            {
                end.refused = Some(cause);
            }
        }
        // The file of the other page went while this write ran.
        let path_went = matches!(end.refused, Some(Cause::PathTaken { .. }))
            && planted_faults::fault!(
                "holon-file-sync::a-path-that-gets-free-during-a-refused-write-brings-no-try",
                end.path.as_ref().is_some_and(|path| {
                    self.text_of(ON_DISK, path.as_str(), "seen").as_deref() == Some("gone")
                }),
                false
            );
        let next_listing_helps = homeless
            && !answers_about_a_page
            && end.failed.is_none()
            && wait_path.is_none()
            && (path_went
                || end.refused.is_none() && end.seen.is_some() && !self.path_is_taken(&end));
        if planted_faults::fault!(
            "holon-file-sync::a-first-refusal-is-told-as-a-failure",
            false,
            end.refused.is_some()
        ) {
            end.failed = end.refused.take().map(|cause| Reason(format!("{cause:?}")));
            end.after = None;
        }
        let damaged_page = end
            .page_seen
            .as_ref()
            .filter(|p| p.damaged.is_some())
            .map(|p| p.page.clone());
        let page_read = end.page_seen.as_ref().map(|p| p.page.clone());
        let mut reach_changed = None;
        if let Some(page) = &page_read {
            if end.line_out_of_reach {
                self.line_out_of_reach.insert(page.clone());
                reach_changed = planted_faults::fault!(
                    "holon-file-sync::a-line-that-comes-into-reach-beside-a-job-is-not-looked-at",
                    run.store_changed,
                    false
                )
                .then(|| page.clone());
            } else {
                self.line_out_of_reach.remove(page);
            }
        }
        // Only a change of the store helps such a page, no listing.
        let absent = planted_faults::fault!(
            "holon-file-sync::a-page-that-the-store-does-not-have-is-tried-after-each-listing",
            end.page_seen.as_ref().is_some_and(|p| p.absent),
            false
        );
        let needs_no_file = absent
            || planted_faults::fault!(
                "holon-file-sync::a-page-that-holon-ships-is-tried-after-each-listing",
                end.as_shipped,
                false
            );
        // No try helps before the page is repaired, so the user is asked again.
        if *run.transition == *GIVE_ANSWER
            && planted_faults::fault!(
                "holon-file-sync::an-answer-that-meets-a-damaged-page-is-tried-again",
                damaged_page.is_some(),
                false
            )
        {
            end.failed = None;
            end.after.get_or_insert_default();
        }
        if let Some(PageSeen {
            page,
            absent,
            damaged,
        }) = end.page_seen.take()
        {
            // The take-in of a file that came back gives the page to the store
            // after its view.
            let lives = !absent
                || *run.transition == *TAKE_IN
                    && end.path.as_ref().is_some_and(|f| self.came_back(f));
            if lives {
                self.absent.remove(&page);
                let came_back = &self.came_back;
                self.came_after_it
                    .retain(|file, _| !matches!(came_back.get(file), Some((of, _)) if *of == page));
            } else {
                self.absent.insert(page.clone());
                // Its file behind a placeholder is older than this answer.
                let let_go = matches!(&run.work, Work::Job(Job::Answer(Asked::Page(_), answer))
                    if answer.choice == Choice::AcceptRemoval);
                if planted_faults::fault!(
                    "holon-file-sync::a-page-that-the-user-let-go-is-older-than-a-placeholder",
                    let_go,
                    false
                ) {
                    for changed in self.free_before_placeholder.values_mut() {
                        changed.insert(page.clone());
                    }
                }
                let from = ms(self.now.awake) + RETRY_MS;
                let beside: Vec<_> = (self.came_back.keys())
                    .filter(|file| self.came_since(file, &page))
                    .cloned()
                    .collect();
                for file in beside {
                    planted_faults::fault!(
                        "holon-file-sync::a-file-that-came-beside-the-deletion-of-its-page-waits-for-ever",
                        {
                            self.came_after_it.entry(file).or_insert(from);
                        },
                        ()
                    );
                }
            }
            if !absent && self.unwanted.contains_key(&page) {
                Arc::make_mut(&mut self.unwanted).remove(&page);
            }
            if planted_faults::fault!(
                "holon-file-sync::the-notice-of-a-damaged-page-stays-after-its-repair",
                true,
                damaged.is_some()
            ) {
                self.told.damaged_pages.remove(&page);
            }
            self.told
                .damaged_pages
                .extend(damaged.map(|block| (page, block)));
        }
        if let (Work::Job(Job::TakeIn(file)), Some(carried)) = (&run.work, end.carried.take()) {
            let before = self.told.carried.remove(file).unwrap_or_default();
            let now = ms(self.now.awake);
            let since = |new: &Carried| {
                (before.iter())
                    .find(|(_, old)| (&old.from, &old.to) == (&new.from, &new.to))
                    .map_or(now, |(since, _)| *since)
            };
            let carried = Vec::from_iter(carried.into_iter().map(|new| (since(&new), new)));
            self.told.carried.insert(file.clone(), carried);
        }
        let file = file_key(&key);
        // A take-in that only waited for its page decided nothing.
        let decided = (end.after.as_ref()).is_some_and(|after| {
            planted_faults::fault!(
                "holon-file-sync::a-text-that-was-read-ends-with-a-take-in-that-only-waited",
                !after.changes.is_empty() || !after.store.is_empty() || !end.kept.is_empty(),
                true
            )
        });
        // The second refusal of a text changes nothing in the record.
        let refused = end.after.is_some()
            && (self
                .records
                .get(&file)
                .and_then(|r| r.refusal.as_ref()?.saw))
                == end.read_before;
        if (decided || refused)
            && let Some(taken) = &end.read_before
            && let Some(texts) = self.texts_read.get_mut(&file)
        {
            texts.retain(|read| TextHash::of(&read.shown.text) != *taken);
        }
        if end.after.is_some()
            && end.failed.is_none()
            && let Some(texts) = self.texts_read.get_mut(&file)
        {
            texts.retain(|read| !end.texts_ended.contains(&read.shown));
        }
        // A write of Holon took the text off after a look had read it.
        let slot = (end.after.iter().flat_map(|after| &after.changes)).find_map(|c| match c {
            RecordChange::Slot(row) if row.name.0 == run.subject => Some(row),
            _ => None,
        });
        if *run.transition == *TAKE_SLOT
            && let Some(slot) = slot
            && let Some(texts) = self.texts_read.get_mut(&slot.file)
        {
            texts.retain(|read| {
                planted_faults::fault!(
                    "holon-file-sync::a-text-that-was-read-is-taken-in-again-after-its-slot",
                    TextHash::of(&read.shown.text) != slot.decided.1,
                    true
                )
            });
        }
        let read = self.job_read(run, &end);
        let mut rows = self.job_disk(run, &key, &mut end);
        if self.emptied_ends() {
            rows.extend(self.save_gone_together());
        }
        if let Some(page) = reach_changed {
            let old = self.token(PAGE_NOW, page.as_str());
            let no = self.num_of_page(page.as_str()) + 1;
            let edited = old.map_or_else(|| flag(false), |c| field(&c, "edited"));
            let row = content([("no", no.to_string()), ("edited", edited)]);
            rows.push((PAGE_NOW, page.to_string(), row));
        }
        rows.extend(read);
        let has_record = self.records.contains_key(&file_key(&key))
            || end
                .after
                .iter()
                .flat_map(|a| &a.changes)
                .any(|c| matches!(c, RecordChange::Record(_)));
        if *run.transition == *TAKE_IN
            && !has_record
            && let (Some(page), Some(disk @ DiskSeen::Text(_))) = (page_read, &end.seen)
            && planted_faults::fault!(
                "holon-file-sync::a-file-that-names-its-page-can-be-the-file-of-each-page",
                true,
                false
            )
        {
            rows.extend(self.names_page(&file_key(&key), page, seen(disk)));
        }
        let about = if homeless {
            crate::notice::About::Page(super::page_id(&key))
        } else {
            crate::notice::About::File(file_key(&key))
        };
        if let Some(text) = end.apply_in_doubt {
            rows.extend(self.in_doubt(run, TakenText::Known(text)));
        }
        if end.slot_moved.is_some() {
            let slot = SlotName(run.subject.clone());
            *self.slot_turns.entry(slot).or_default() += 1;
        }
        // The job read the slot after the look that started it.
        if *run.transition == *TAKE_SLOT
            && self.text_of(SLOT, &run.subject, "seen") == Some(field(&run.input, "seen"))
        {
            let read = end
                .after
                .iter()
                .flat_map(|a| &a.changes)
                .find_map(|c| match c {
                    RecordChange::Slot(row) if row.name.0 == run.subject => Some(row.decided),
                    _ => None,
                })
                .or(end.slot_moved)
                .or(end.slot_lost_id);
            if let Some((stamp, hash)) = read
                && stamp_only(&stamp) != field(&run.input, "seen")
            {
                rows.extend(self.slot_now(
                    &run.subject,
                    format!("{}|{}", stamp_text(&stamp), hex(&hash)),
                ));
            }
            if let Some(reason) = &end.slot_unread
                && planted_faults::fault!(
                    "holon-file-sync::a-slot-that-its-take-in-cannot-read-is-taken-in-each-5-seconds",
                    true,
                    false
                )
            {
                rows.extend(self.slot_text(&run.subject, DiskSeen::Unreadable(reason.clone())));
            }
            if planted_faults::fault!(
                "holon-file-sync::a-slot-that-its-take-in-found-gone-waits-for-its-next-look",
                end.slot_gone,
                false
            ) {
                let slot = self
                    .token(SLOT, &run.subject)
                    .expect("a slot of a job has its row");
                rows.push((
                    SLOT,
                    run.subject.clone(),
                    with(slot, [("look_at", self.at(0))]),
                ));
            }
        }
        if end.slot_lost_id.is_some() {
            let slot = &run.subject;
            let last = (rows.iter().rev())
                .find(|(place, subject, _)| *place == SLOT && subject == slot)
                .map(|(_, _, c)| c.clone())
                .or_else(|| self.token(SLOT, slot))
                .expect("a slot of a job has its row");
            rows.push((SLOT, slot.clone(), with(last, [("lost_id", flag(true))])));
            rows.extend(self.left_rows());
        }
        let input = &run.input;
        let (waited, look, page_no) = match &*run.transition {
            TAKE_IN => (
                Some(WAITED_FILE),
                field(input, "look"),
                field(input, "page_no"),
            ),
            WRITE_OUT => (
                Some(WAITED_PAGE),
                field(input, "look"),
                field(input, "page_no"),
            ),
            PAGE_LOST => (
                Some(WAITED_LOST),
                field(input, "look"),
                field(input, "page_no"),
            ),
            TAKE_SLOT => (Some(WAITED_FILE), field(input, "seen"), "0".to_string()),
            GIVE_ANSWER => (None, String::new(), field(input, "page_no")),
            other => panic!("{other} is no job"),
        };
        let last_look = |rows: &[Row], name: &str| {
            rows.iter()
                .rev()
                .find(|(place, subject, _)| *place == ON_DISK && *subject == key)
                .map(|(_, _, c)| field(c, name))
        };
        if run.transition.as_ref() == GIVE_ANSWER {
            let Work::Job(Job::Answer(asked, _)) = &run.work else {
                unreachable!("{:?} is no answer", run.work)
            };
            let done = end.after.is_some() && end.failed.is_none();
            let answers = self
                .answers
                .get_mut(asked)
                .expect("an answer job has its answer");
            if done {
                answers.pop_front();
            }
            let owed = !answers.is_empty();
            if !owed {
                self.answers.remove(asked);
            }
            let seen = last_look(&rows, "seen").unwrap_or_else(|| field(input, "seen"));
            // An answer that waits since then for the same file and page.
            let since = self
                .token(ANSWER, &run.subject)
                .filter(|last| {
                    !done
                        && field(last, "seen") == seen
                        && field(last, "page_no") == page_no
                        && !run.store_changed
                })
                .filter(|last| last.contains_key("since"))
                .map_or(ms(self.now.awake), |last| num(&field(&last, "since")));
            let asks_first = (end.asks_path.as_ref()).is_some_and(|path| {
                self.asked_paths.get(&super::page_id(&run.subject)) != Some(path)
            });
            let at = if done || asks_first {
                "0".into()
            } else {
                self.try_at(since)
            };
            rows.push((
                ANSWER,
                run.subject.clone(),
                content([
                    ("pending", flag(owed)),
                    ("at", at),
                    ("since", since.to_string()),
                    ("seen", seen),
                    ("page_no", page_no.clone()),
                ]),
            ));
        }
        // A read can find a page of which the net did not know before, so a
        // change beside the read is not seen: the next try starts at once.
        let damaged = planted_faults::fault!(
            "holon-file-sync::a-damaged-page-is-looked-at-each-5-seconds",
            damaged_page.filter(|_| matches!(&*run.transition, TAKE_IN | TAKE_SLOT | PAGE_LOST)),
            None
        )
        .map(|page| {
            (
                page.as_str().to_string(),
                field(input, "reads_no"),
                field(input, "reads"),
            )
        });
        let asked: BTreeSet<String> = (end.unread.iter())
            .map(|page| page.as_str().to_string())
            .chain((*run.transition == *TAKE_SLOT).then(|| {
                self.text_of(SLOT, &run.subject, "page")
                    .expect("a slot row has its page")
            }))
            .collect();
        let inputs: Vec<String> = (asked.iter())
            .map(|page| format!("{} {page}", self.num_of_page(page)))
            .collect();
        // Only the clock started this try, and nothing came beside it.
        let since = waited
            .and_then(|place| self.token(place, &run.subject))
            .filter(|last| !field(last, "since").is_empty())
            .filter(|last| {
                planted_faults::fault!(
                    "holon-file-sync::news-does-not-set-the-wait-of-a-job-back",
                    field(last, "look") == look
                        && field(last, "page_no") == page_no
                        && run.started >= num(&field(last, "until"))
                        && !run.store_changed,
                    true
                )
            })
            .map_or(ms(self.now.awake), |last| num(&field(&last, "since")));
        // The wait holds the look that the job itself wrote, else the guard
        // sees a new look at once and the job starts again.
        let next_try = self.try_at(since);
        // Without `until` it is tried again after a time that grows.
        let wait_row = |rows: &[Row], until: Option<String>| {
            let look = match &*run.transition {
                TAKE_SLOT | PAGE_LOST => look.clone(),
                // The guard compares a text from before by its hash.
                _ if look.starts_with("t:")
                    || planted_faults::fault!(
                        "holon-file-sync::a-cut-text-whose-file-went-starts-its-job-again-without-a-pause",
                        look.starts_with("cut:"),
                        false
                    ) =>
                {
                    look.clone()
                }
                _ => last_look(rows, "look").unwrap_or_else(|| look.clone()),
            };
            waited.map(|place| {
                (
                    place,
                    run.subject.clone(),
                    content([
                        (
                            "file",
                            if homeless && key == run.subject {
                                String::new()
                            } else {
                                key.clone()
                            },
                        ),
                        ("look", look),
                        ("page_no", page_no.clone()),
                        (
                            "since",
                            if until.as_deref() == Some("") {
                                String::new()
                            } else {
                                since.to_string()
                            },
                        ),
                        (
                            "inputs",
                            if until.is_none() {
                                inputs.join("\n")
                            } else {
                                String::new()
                            },
                        ),
                        ("until", until.unwrap_or_else(|| next_try.clone())),
                        ("needs_no_file", flag(needs_no_file)),
                        (
                            "can_come",
                            flag(
                                absent
                                    && input.contains_key("can_come")
                                    && field(input, "can_come") == flag(true),
                            ),
                        ),
                        (
                            "alone",
                            input
                                .get("alone")
                                .map_or_else(|| flag(false), |_| field(input, "alone")),
                        ),
                        (
                            "synced",
                            match &wait_path {
                                Some((_, shows)) => shows.clone(),
                                None if run.first_write() => String::new(),
                                None => planted_faults::fault!(
                                "holon-file-sync::the-wait-of-a-write-does-not-hold-the-file-of-the-other-page",
                                if *run.transition == *WRITE_OUT {
                                    field(input, "synced")
                                } else {
                                    String::new()
                                },
                                String::new()
                            ),
                            },
                        ),
                        (
                            "path",
                            wait_path
                                .as_ref()
                                .map_or_else(String::new, |(path, _)| path.as_str().to_string()),
                        ),
                        (
                            "damaged",
                            damaged.as_ref().map_or_else(String::new, |d| d.0.clone()),
                        ),
                        (
                            "beside",
                            (end.waits_beside.as_ref())
                                .map_or_else(String::new, |old| old.as_str().to_string()),
                        ),
                        (
                            "damaged_no",
                            damaged.as_ref().map_or_else(String::new, |d| d.1.clone()),
                        ),
                    ]),
                )
            })
        };
        if *run.transition == *TAKE_IN {
            self.cut_wait(&key, end.seen.as_ref(), end.after.as_ref());
            self.tail_wait(&key, &end);
        }
        let tail_until = (end.tail_waits.is_some() && *run.transition == *TAKE_IN)
            .then(|| self.tail_waits[&file_key(&key)].until().to_string());
        match end.after {
            Some(mut after) => {
                if (*run.transition == *WRITE_OUT || answers_about_a_page) && wait_path.is_none() {
                    self.asked_paths.remove(&super::page_id(&run.subject));
                }
                if let Some((page, last_sync)) = after.unwanted.take() {
                    Arc::make_mut(&mut self.unwanted).insert(page, last_sync);
                }
                // A page can get the path while the job runs.
                if *run.transition == *PAGE_LOST {
                    let is_taken = |c: &RecordChange| {
                        matches!(c, RecordChange::Record(r)
                            if self.path_owner(&r.file).is_some_and(|by| by != r.page))
                    };
                    let count = after.changes.len();
                    planted_faults::fault!(
                        "holon-file-sync::a-page-gets-a-path-that-another-page-took-meanwhile",
                        after.changes.retain(|c| !is_taken(c)),
                        ()
                    );
                    if after.changes.len() < count
                        && let Some(note) = after.name_goes.take()
                    {
                        let mut notes = run.given_notes.to_vec();
                        notes.push(note);
                        after.changes.push(RecordChange::Notes(notes));
                    }
                }
                let found_nothing =
                    after.changes.is_empty() && matches!(end.seen, Some(DiskSeen::Gone(_)));
                if *run.transition == *TAKE_IN && found_nothing {
                    after.changes = planted_faults::fault!(
                        "holon-file-sync::a-record-keeps-the-path-that-its-unread-file-left",
                        self.record_at_its_unread_file(&file_key(&key)),
                        Vec::new()
                    );
                }
                // A record that does not count says nothing about its page.
                let written = (after.changes.iter()).find_map(|c| match c {
                    RecordChange::Record(record) => Some(record.page.clone()),
                    _ => None,
                });
                if let (Some(page), Some(lost)) = (written, after.not_held.take()) {
                    if !lost.is_empty() {
                        self.told.not_held.insert(page, lost);
                    } else if planted_faults::fault!(
                        "holon-file-sync::the-notice-of-a-value-that-no-file-holds-stays-after-its-end",
                        true,
                        false
                    ) {
                        self.told.not_held.remove(&page);
                    }
                }
                let taken = self.lines_taken(run, &after.changes);
                self.hung_jobs_learn(&taken);
                let mut others = Vec::new();
                after.changes.retain(|change| match change {
                    RecordChange::OtherMarks(other) => {
                        others.push(other.clone());
                        // The save of that whole record waits for the job of its
                        // file, and a stop can come before that one ends.
                        planted_faults::fault!(
                            "holon-file-sync::a-mark-for-the-record-of-a-running-job-is-lost-at-a-stop",
                            self.job_runs(other.file.as_str()),
                            false
                        )
                    }
                    // Its row from before the late end, with a mark that is in
                    // `taken`.
                    RecordChange::Slot(row) => planted_faults::fault!(
                        "holon-file-sync::a-job-puts-the-old-row-of-a-slot-over-a-late-one",
                        !run.ended_late.contains(&Holder::Slot(row.name.clone())),
                        true
                    ),
                    _ => true,
                });
                others.extend(self.rows_learn(&others, &mut after));
                let store = after.store.clone();
                let learn: Vec<String> = others
                    .iter()
                    .map(|other| other.file.as_str().to_string())
                    .collect();
                rows.extend(self.other_files_learn(others, &store));
                // After a stop these marks hide what the notes tell.
                if planted_faults::fault!(
                    "holon-file-sync::a-stop-after-the-marks-of-another-file-takes-the-note-away",
                    after
                        .changes
                        .iter()
                        .any(|c| matches!(c, RecordChange::Notes(_))),
                    false
                ) {
                    let saves = self.pending.values_mut();
                    for save in saves.filter(|save| learn.iter().any(|key| save.of.contains(key))) {
                        save.notes = true;
                    }
                }
                rows.extend(self.late_ends_learn(run, &taken, &store));
                let back = self.pages_with_a_file_again(&after);
                after.changes.extend(back);
                let over: BTreeSet<_> = (after.changes.iter())
                    .filter_map(|c| match c {
                        RecordChange::NoFile(row) => Some(&row.page),
                        _ => None,
                    })
                    .filter(|page| self.has_a_file_beside_the_job(page, &after.changes))
                    .cloned()
                    .collect();
                (after.changes).retain(
                    |c| !matches!(c, RecordChange::NoFile(row) if over.contains(&row.page)),
                );
                // This job runs only when the page changed since the answer.
                let page_changed = planted_faults::fault!(
                    "holon-file-sync::a-refused-answer-is-told-after-the-page-changed",
                    *run.transition == *PAGE_LOST,
                    false
                );
                if *run.transition == *WRITE_OUT || answers_about_a_page || page_changed {
                    self.told.refused.remove(&super::page_id(&run.subject));
                }
                for change in &after.changes {
                    let RecordChange::Record(record) = change else {
                        continue;
                    };
                    if record.refusal.is_none() {
                        self.told.refused.remove(&record.page);
                    }
                    if disk_refuses(record) {
                        let now = ms(self.now.awake);
                        let tries = self.disk_refused.entry(record.file.clone());
                        tries.or_insert((now, now)).1 = now;
                    } else {
                        self.disk_refused.remove(&record.file);
                    }
                }
                if let Some(cause) = end.refused {
                    assert!(
                        homeless && after.changes.is_empty(),
                        "the record of {key:?} holds its refusal"
                    );
                    self.told
                        .refused
                        .insert(super::page_id(&run.subject), cause);
                }
                match &end.failed {
                    Some(reason) => {
                        self.told
                            .failed
                            .insert(key.clone(), (about, reason.clone()));
                    }
                    None => {
                        // A first write gives the page its file.
                        self.told.failed.remove(&run.key);
                        self.told.failed.remove(&key);
                        if planted_faults::fault!(
                            "holon-file-sync::a-good-job-of-a-file-ends-the-notice-of-its-follow",
                            false,
                            true
                        ) {
                            self.told.follow_failed.remove(&file_key(&key));
                        }
                    }
                }
                for (file, disk) in &after.seen {
                    let own = file.as_str() == key;
                    if !own
                        && planted_faults::fault!(
                            "holon-file-sync::a-job-puts-an-older-look-over-a-newer-one",
                            run.looked.contains(file),
                            false
                        )
                    {
                        // The look can be older than the read of the job, or
                        // newer. When both saw the same, a new look would only
                        // start the take-in of that file.
                        if planted_faults::fault!(
                            "holon-file-sync::a-job-asks-for-a-look-at-a-file-that-is-as-the-last-look-saw-it",
                            !self.says_nothing_new(&self.disk_row(file.as_str(), disk)),
                            true
                        ) {
                            rows.push(hint(file.as_str()));
                        }
                    } else if !own || end.seen.is_none() {
                        let mut saw = self.job_saw(file.as_str(), disk, &end.names);
                        // Two files that are gone would start each other for
                        // ever.
                        saw.retain(|row| {
                            own || planted_faults::fault!(
                                "holon-file-sync::a-job-that-saw-nothing-new-in-another-file-starts-its-take-in",
                                !self.says_nothing_new(row),
                                true
                            )
                        });
                        rows.extend(saw);
                    }
                }
                for (subject, no) in super::needs_of(&after.store) {
                    // No event told this document yet.
                    if self.token(STORE_SAVED, &subject).is_none() {
                        rows.push((STORE_SAVED, subject.clone(), super::not_saved()));
                    }
                    let told = self.num_of(STORE_NOW, &subject, "no").unwrap_or(0);
                    let no = told.max(no);
                    rows.push((STORE_NOW, subject, content([("no", no.to_string())])));
                }
                if after.changes.is_empty() {
                    // A page that Holon does not write would make a job each
                    // 5 s for ever; it waits until its look or page moves.
                    let until = match &damaged {
                        Some((page, _, read)) if page == read => Some(String::new()),
                        Some(_) => Some("0".into()),
                        // The path got free while this job ran.
                        None if left => Some("0".into()),
                        None if tail_until.is_some() => tail_until,
                        None if *run.transition == *WRITE_OUT
                            && self.deletion_is_owed(&super::page_id(&run.subject)) =>
                        {
                            None
                        }
                        None if *run.transition == *WRITE_OUT => Some(String::new()),
                        // The page stays, and the store still has it.
                        None if planted_faults::fault!(
                            "holon-file-sync::a-page-that-stays-without-a-file-is-read-each-5-seconds",
                            *run.transition == *PAGE_LOST && homeless,
                            false
                        ) =>
                        {
                            Some(String::new())
                        }
                        // Its next file ends the wait (`together_no_more`).
                        None if planted_faults::fault!(
                            "holon-file-sync::the-pages-of-an-emptied-vault-are-read-each-5-seconds",
                            *run.transition == *PAGE_LOST
                                && (self.gone_together.pages)
                                    .contains_key(&super::page_id(&run.subject)),
                            false
                        ) =>
                        {
                            Some(String::new())
                        }
                        // Only a file or a change of the page helps.
                        None if planted_faults::fault!(
                            "holon-file-sync::a-file-that-is-gone-is-taken-in-each-5-seconds",
                            *run.transition == *TAKE_IN
                                && end.read_before.is_none()
                                && matches!(end.seen, Some(DiskSeen::Gone(_))),
                            false
                        ) =>
                        {
                            Some(String::new())
                        }
                        None => None,
                    };
                    let wait = wait_row(&rows, until);
                    rows.extend(wait);
                    if next_listing_helps && !needs_no_file {
                        self.homeless
                            .insert(run.subject.clone(), self.homeless_tried);
                        let next = planted_faults::fault!(
                            "holon-file-sync::a-page-that-gets-no-file-orders-no-listing",
                            self.next_try(),
                            None
                        );
                        rows.extend(next);
                    }
                } else {
                    if *run.transition == *TAKE_SLOT && end.failed.is_none() {
                        for change in &after.changes {
                            if let RecordChange::Slot(slot) = change {
                                rows.extend(self.slot_taken(slot, &after.over));
                                let page = slot.page.as_str();
                                let no = self.num_of_page(page);
                                // The feed can tell what this job saw after the
                                // save of the slot, which says what the page
                                // needs.
                                if !after.store.is_empty() && no > 0 {
                                    let edited = self
                                        .text_of(PAGE_NOW, page, "edited")
                                        .unwrap_or_else(|| flag(false));
                                    let next =
                                        content([("no", (no + 1).to_string()), ("edited", edited)]);
                                    rows.push((PAGE_NOW, page.to_string(), next));
                                }
                            }
                        }
                    }
                    let (mut changes, notes) = self.notes_of_job(run, after.changes);
                    // A removal that hung ended beside this job. Only a slot
                    // that the job found has lines in `back`.
                    changes.retain(|change| match change {
                        RecordChange::Slot(row) if !row.back.is_empty() => planted_faults::fault!(
                            "holon-file-sync::a-take-in-brings-a-slot-back-that-was-removed-beside-it",
                            self.token(SLOT, &row.name.0)
                                .is_some_and(|c| field(&c, "removed") == "0"),
                            true
                        ),
                        _ => true,
                    });
                    // The save of the record waits for the store; until then
                    // no first write makes a second file for this page.
                    let first_write = planted_faults::fault!(
                        "holon-file-sync::a-refused-first-write-starts-again-before-its-record-is-saved",
                        run.first_write(),
                        false
                    );
                    let moved = moved(run, &changes);
                    let home = (*run.transition == *TAKE_IN || first_write || moved).then(|| {
                        changes.iter().find_map(|c| match c {
                            RecordChange::Record(r)
                                if (first_write && r.refusal.is_some())
                                    || (!first_write && matches!(r.base, Base::Known { .. })) =>
                            {
                                Some((
                                    HOME,
                                    r.page.as_str().to_string(),
                                    content([("file", r.file.as_str().to_string())]),
                                ))
                            }
                            _ => None,
                        })
                    });
                    let ended: Vec<_> = (changes.iter())
                        .filter_map(|c| match c {
                            RecordChange::End { file, page } => Some((file, page)),
                            _ => None,
                        })
                        .map(|(file, page)| {
                            let next = changes.iter().find_map(|c| match c {
                                RecordChange::Record(r) if r.page == *page && r.file != *file => {
                                    Some(r.clone())
                                }
                                _ => None,
                            });
                            (file.clone(), page.clone(), next)
                        })
                        .collect();
                    let written = changes
                        .iter()
                        .find_map(|c| match c {
                            RecordChange::Record(r) => self.of_same_page(r, "taken"),
                            _ => None,
                        })
                        .map_or(0, |no| num(&no));
                    let failed = end.failed.is_some()
                        || planted_faults::fault!(
                            "holon-file-sync::a-write-that-found-no-file-counts-as-written",
                            end.found_no_file,
                            false
                        );
                    let waits_for_path = (changes.iter()).any(|c| matches!(c, RecordChange::Record(r) if r.waits.iter().any(|wait| matches!(wait.row, Holder::FreePath(_)))));
                    let reached = Reached::of(run, &changes, &page_no, written, failed);
                    let reached = planted_faults::fault!(
                        "holon-file-sync::a-page-is-written-again-many-times-after-its-write",
                        reached,
                        Reached {
                            taken: (*run.transition == *WRITE_OUT && self.next_id % 64 < 60)
                                .then(|| "0".to_string())
                                .or(reached.taken),
                            refused: reached.refused,
                            alone: reached.alone,
                        }
                    );
                    let (changes, store) = planted_faults::fault!(
                        "holon-file-sync::f7-the-record-of-a-take-in-is-saved-before-its-store-change",
                        (changes, after.store),
                        if *run.transition == *TAKE_IN {
                            saved_too_early(changes, after.store)
                        } else {
                            (changes, after.store)
                        }
                    );
                    let begun = run.begun.lock().expect("no panic holds it").clone();
                    let changes = Pending {
                        changes,
                        reached: BTreeMap::from([(key.clone(), reached)]),
                        notes,
                        deleted: begun.deleted,
                        written: begun.written,
                        needs: super::needs_of(&store),
                        ..Pending::default()
                    };
                    rows.extend(self.pending_rows(&key, changes));
                    for (file, page, next) in &ended {
                        if let Some(next) = next {
                            self.copy_gets_the_page(file, next);
                        }
                        let next = next.as_ref().map(|r| &r.file);
                        rows.extend(self.record_ends(file, page, next));
                    }
                    // After the ends: the page of an old record has this file
                    // now.
                    rows.extend(home.flatten());
                    if end.failed.is_some() {
                        let wait = wait_row(&rows, None);
                        rows.extend(wait);
                    } else if waits_for_path
                        && planted_faults::fault!(
                            "holon-file-sync::a-line-pasted-into-a-file-that-waits-for-its-name-waits-for-ever",
                            *run.transition != *TAKE_IN,
                            true
                        )
                    {
                        rows.extend(wait_row(&rows, Some(String::new())));
                    }
                }
            }
            None => {
                if let Some(reason) = end.failed {
                    self.told.failed.insert(key.clone(), (about, reason));
                }
                let until = match end.asks_path {
                    Some(path) => {
                        let page = super::page_id(&run.subject);
                        self.asked_paths.insert(page, path);
                        Some("0".into())
                    }
                    None => None,
                };
                let wait = wait_row(&rows, until);
                rows.extend(wait);
            }
        }
        if finds_nothing
            && let Some(row) = planted_faults::fault!(
                "holon-file-sync::a-new-page-waits-for-the-path-of-a-page-that-holon-deleted",
                self.deleted_page_lets_go(&let_go, run),
                None
            )
        {
            let page = row.page.clone();
            rows.extend(self.record_ends(&let_go, &page, None));
            let ends = RecordChange::End {
                file: let_go.clone(),
                page,
            };
            let changes = vec![RecordChange::NoFile(row), ends];
            rows.extend(self.pending_rows(let_go.as_str(), changes.into()));
        }
        // This job did not change the store, or it ended well.
        if end.apply_in_doubt.is_none() {
            rows.extend(self.mark_of_memory(&key));
        }
        rows
    }

    /// Another page or a take-in has the file at the path of a page without a
    /// file.
    fn path_is_taken(&self, end: &JobEnd) -> bool {
        let Some(path) = &end.path else { return false };
        planted_faults::fault!(
            "holon-file-sync::a-taken-path-is-listed-each-minute",
            matches!(end.seen, Some(DiskSeen::Text(_) | DiskSeen::CutInLetter(_)))
                && self.token(FILE_HINT, path.as_str()).is_none()
                && self.is_known_file(path)
                && self.text_of(ON_DISK, path.as_str(), "seen") == end.seen.as_ref().map(seen),
            false
        )
    }

    /// The other page whose file stands at the path of a page without a file.
    fn page_at_path(&self, run: &Running, end: &JobEnd) -> Option<PageId> {
        let nothing_changes = end.after.as_ref().is_some_and(|a| a.changes.is_empty());
        if end.failed.is_some() || end.refused.is_some() || !nothing_changes {
            return None;
        }
        let path = end.path.as_ref()?;
        // The refusal of such a file has its own notice, and no page is known.
        let made_from_path = |by: &PageId| {
            *by == crate::lines::page_of_file(path)
                && (self.unsaved_record(path).or_else(|| self.records.get(path)))
                    .is_some_and(|r| r.only_refused())
        };
        let gone = matches!(end.seen, Some(DiskSeen::Gone(_)));
        self.path_owner(path).filter(|by| {
            // An unread file can be the one of the other page: only then the
            // record at this path stays.
            let went = planted_faults::fault!(
                "holon-file-sync::a-page-behind-a-file-that-went-unread-is-told-nothing",
                gone && (self.unread.iter()).any(|file| self.can_have_an_id_of_another(file)),
                false
            ) || planted_faults::fault!(
                "holon-file-sync::a-page-behind-a-placeholder-is-told-nothing",
                gone && self.placeholders.contains(path),
                false
            ) || planted_faults::fault!(
                "holon-file-sync::a-page-behind-a-file-that-went-with-all-is-told-nothing",
                gone && self.gone_together.pages.contains_key(by),
                false
            );
            by.as_str() != run.subject && !made_from_path(by) && (went || self.path_is_taken(end))
        })
    }

    fn is_known_file(&self, path: &FileKey) -> bool {
        self.token(LISTED, path.as_str()).is_some() || self.records.contains_key(path)
    }

    /// The path of a page without a file holds a text that no listing shows,
    /// and no listing is owed that can still find it.
    fn unlisted_file_at_path(&self, end: &JobEnd) -> Option<Cause> {
        let path = end.path.as_ref()?;
        let nothing_changes = end.after.as_ref().is_some_and(|a| a.changes.is_empty());
        planted_faults::fault!(
            "holon-file-sync::a-page-whose-path-holds-an-unlisted-file-is-tried-each-minute",
            matches!(end.seen, Some(DiskSeen::Text(_) | DiskSeen::CutInLetter(_)))
                && nothing_changes
                && self.scan_asked.is_none()
                && !self.is_known_file(path),
            false
        )
        .then(|| another_file_at(path))
    }

    /// The path of a page without a file holds a file that the looks watch and
    /// cannot read.
    fn unreadable_file_at_path(&self, run: &Running, end: &JobEnd) -> Option<(FileKey, Cause)> {
        let path = end.path.as_ref()?;
        let watched = *run.transition == *WRITE_OUT
            && run.first_write()
            && end.opened.is_none()
            && end.failed.is_none()
            && end.refused.is_none()
            && matches!(end.seen, Some(DiskSeen::Unreadable(_)))
            && self.text_of(ON_DISK, path.as_str(), "seen").as_deref() == Some("unreadable");
        if planted_faults::fault!(
            "holon-file-sync::a-page-whose-path-holds-an-unreadable-file-is-tried-each-5-seconds",
            !watched,
            true
        ) {
            return None;
        }
        let owner = self
            .unsaved_record(path)
            .or_else(|| self.records.get(path))
            .map(|record| record.page.clone())
            .filter(|by| by.as_str() != run.subject);
        let cause = owner.map_or_else(|| another_file_at(path), |by| Cause::PathTaken { by });
        Some((path.clone(), cause))
    }

    /// The end of a write of a page without a file. When the file at its path
    /// belongs to another page, its record stays, and the page gets no file.
    fn keep_record_of_other_page(&self, end: &mut JobEnd) {
        let owner = end
            .after
            .iter()
            .flat_map(|a| &a.changes)
            .find_map(|c| match c {
                RecordChange::Record(new) if new.refusal.is_some() && new.open_write.is_none() => {
                    self.unsaved_record(&new.file)
                        .or_else(|| self.records.get(&new.file))
                        .filter(|old| old.page != new.page && !super::path_only(old))
                }
                _ => None,
            });
        if let Some(owner) = planted_faults::fault!(
            "holon-file-sync::a-refused-first-write-takes-the-record-of-another-page",
            owner,
            None
        ) {
            end.refused = Some(Cause::PathTaken {
                by: owner.page.clone(),
            });
            end.after = Some(After::default());
        }
    }

    fn cut_wait(&mut self, key: &str, seen: Option<&DiskSeen>, after: Option<&After>) {
        let before = self.cut_waits.remove(&file_key(key));
        if let (Some(DiskSeen::CutInLetter(shown)), Some(after)) = (seen, after)
            && after.changes.is_empty()
        {
            let (stamp, hash) = (shown.stamp, TextHash::of(&shown.text));
            let since = before
                .filter(|(s, h, _)| (*s, *h) == (stamp, hash))
                .map_or(ms(self.now.awake), |(_, _, since)| since);
            self.cut_waits.insert(file_key(key), (stamp, hash, since));
        }
    }

    fn tail_wait(&mut self, key: &str, end: &JobEnd) {
        let before = self.tail_waits.remove(&file_key(key));
        let of_own_name = || {
            let Some(DiskSeen::Text(shown) | DiskSeen::CutInLetter(shown)) = &end.seen else {
                panic!("{key} waits for its last lines without a text");
            };
            (shown.stamp, TextHash::of(&shown.text))
        };
        let waits = planted_faults::fault!(
            "holon-file-sync::a-file-with-a-new-name-waits-for-its-last-lines-at-the-old-one",
            end.tail_waits,
            end.tail_waits.map(|_| of_own_name())
        );
        let Some((stamp, text)) = waits else {
            return;
        };
        let now = ms(self.now.awake);
        let same = before.filter(|b| (b.stamp, b.text) == (stamp, text));
        self.tail_waits.insert(
            file_key(key),
            TailWait {
                stamp,
                text,
                since: same.map_or(now, |b| b.since),
                first: before.map_or(now, |b| b.first),
            },
        );
    }

    /// The job's notes are a difference to the notes at its
    /// start; it goes onto the notes as they are now.
    fn notes_of_job(
        &mut self,
        run: &Running,
        changes: Vec<RecordChange>,
    ) -> (Vec<RecordChange>, bool) {
        let given = run.given_notes.clone();
        let mut notes = false;
        let mut rest = Vec::new();
        for change in changes {
            match change {
                RecordChange::Notes(list) => {
                    notes = true;
                    self.notes_next
                        .retain(|n| list.contains(n) || !given.contains(n));
                    for n in list {
                        if !given.contains(&n) && !self.notes_next.contains(&n) {
                            self.notes_next.push(n);
                        }
                    }
                }
                // The next job can make the line again before this save ends.
                RecordChange::Hidden(row) => {
                    if planted_faults::fault!(
                        "holon-file-sync::a-line-that-holon-deleted-is-known-only-after-the-save",
                        true,
                        false
                    ) {
                        self.row_known(row.clone());
                    }
                    rest.push(RecordChange::Hidden(row));
                }
                other => rest.push(other),
            }
        }
        (rest, notes)
    }
}

/// The mutant of a planted fault: with its version of the store the record
/// would tell the next start that the store is older.
fn saved_too_early(
    changes: Vec<RecordChange>,
    store: Vec<(StoreDoc, ChangeNo)>,
) -> (Vec<RecordChange>, Vec<(StoreDoc, ChangeNo)>) {
    let changes = changes
        .into_iter()
        .map(|change| match change {
            RecordChange::Record(record) => RecordChange::Record(Arc::new(FileRecord {
                store: None,
                ..(*record).clone()
            })),
            other => other,
        })
        .collect();
    (
        changes,
        store
            .into_iter()
            .map(|(doc, _)| (doc, ChangeNo(0)))
            .collect(),
    )
}

/// The write gave the file of the page a new name.
fn moved(run: &Running, changes: &[RecordChange]) -> bool {
    *run.transition == *WRITE_OUT
        && (changes.iter()).any(|c| matches!(c, RecordChange::Record(_)))
        && (changes.iter()).any(|c| matches!(c, RecordChange::End { .. }))
}

impl Reached {
    /// `written`: the page number that the file has. `failed`: the write did
    /// not start and is still owed.
    fn of(
        run: &Running,
        changes: &[RecordChange],
        page_no: &str,
        written: i64,
        failed: bool,
    ) -> Self {
        // The text of the page is still owed to the file with the new name.
        if failed || moved(run, changes) {
            return Self {
                taken: None,
                refused: Some("-1".into()),
                alone: false,
            };
        }
        let page_no = num(page_no);
        let taken = match &*run.transition {
            // The page shows the store only when its text is a base now.
            WRITE_OUT => changes
                .iter()
                .any(|c| {
                    matches!(c, RecordChange::Record(r) if matches!(r.base, Base::Known { .. })
                    && r.open_write.is_none()
                    && planted_faults::fault!(
                        "holon-file-sync::a-write-that-asks-for-a-take-in-first-is-done",
                        r.being_taken_in.is_none(),
                        true
                    )
                    && planted_faults::fault!(
                        "holon-file-sync::a-write-that-the-disk-refused-counts-as-written",
                        r.refusal.is_none(),
                        true
                    ))
                })
                .then_some(page_no),
            // The store can hold more than the file: the next write compares.
            _ => Some((page_no - 1).max(0).min(written)),
        };
        // Only the name is refused: what the take-in left to write is owed.
        let owes = *run.transition == *TAKE_IN
            && (changes.iter())
                .any(|c| matches!(c, RecordChange::Record(r) if refused_name(r).is_some()));
        let refused = if planted_faults::fault!(
            "holon-file-sync::a-take-in-of-a-file-that-waits-for-its-name-owes-no-write",
            owes,
            false
        ) {
            -1
        } else {
            page_no
        };
        Self {
            taken: taken.map(|no| no.to_string()),
            refused: Some(refused.to_string()),
            alone: *run.transition == *TAKE_IN && field(&run.input, "alone") == "1",
        }
    }
}

fn another_file_at(path: &FileKey) -> Cause {
    Cause::NoPath(Reason(format!(
        "the page belongs in {}, but another file is there",
        path.as_str()
    )))
}

/// The lines whose last sync does not count any more.
fn copies(lines: &BTreeMap<LineId, LineMark>) -> Vec<(LineId, LineMark)> {
    (lines.iter())
        .filter(|(_, mark)| **mark == LineMark::Copy)
        .map(|(id, mark)| (id.clone(), mark.clone()))
        .collect()
}
