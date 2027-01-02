//! One effect, from its first read to what it leaves for the net. The shell
//! and the tests both call [`carry_out`], so neither has a copy of a job.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::Ordering;

#[cfg(test)]
use tests::twice::conclude;
#[cfg(test)]
use tests::twice::decide;

use crate::decide::Act;
use crate::decide::ActEnd;
use crate::decide::After;
use crate::decide::Asked;
use crate::decide::Begun;
use crate::decide::Decision;
use crate::decide::Facts;
use crate::decide::Home;
use crate::decide::Job;
use crate::decide::Marks;
use crate::decide::Needs;
use crate::decide::Other;
use crate::decide::Plan;
use crate::decide::TookOff;
use crate::decide::answer_ends_texts;
use crate::decide::answer_is_late;
use crate::decide::as_shipped;
#[cfg(not(test))]
use crate::decide::conclude;
#[cfg(not(test))]
use crate::decide::decide;
use crate::decide::folder::FolderPage;
use crate::decide::folder::bare_page;
use crate::decide::folder::empty_page;
use crate::decide::folder::file_of_folder;
use crate::decide::folder::folder_below;
use crate::decide::folder::folder_of;
use crate::decide::folder::is_only_a_folder;
use crate::decide::folder::last_below;
use crate::decide::folder::path_of_page;
use crate::decide::folder::same_folder;
use crate::decide::folder::stands_for;
use crate::decide::folder::without_ending;
use crate::decide::gets_its_file_again;
use crate::decide::known_text;
use crate::decide::not_opened;
use crate::decide::opened;
use crate::decide::other_pages;
use crate::decide::proofs_wanted;
use crate::decide::record_now;
use crate::decide::refused_slot;
use crate::decide::row_of_slot;
use crate::decide::shown;
use crate::decide::slot_lost_id;
use crate::decide::slot_row;
use crate::decide::slot_was_read;
use crate::decide::takes_in;
use crate::file_port::DiskSeen;
use crate::file_port::Failure;
use crate::file_port::FileChange;
use crate::file_port::FileEnd;
use crate::file_port::FilePort;
use crate::file_port::KeptCopy;
use crate::file_port::Scope;
use crate::file_port::SlotName;
use crate::file_port::SlotSeen;
use crate::format::Format;
use crate::format::Merge;
use crate::job::Carried;
use crate::job::End;
use crate::job::Given;
use crate::job::JobEnd;
use crate::job::Names;
use crate::job::PageSeen;
use crate::lines;
use crate::moves::marks_of_a_refused_change_go;
use crate::net::Effect;
use crate::net::Work;
use crate::net::doc_subject;
use crate::net::record_of_first_try;
use crate::net::whereis::WhereIs;
use crate::record::Base;
use crate::record::Cause;
use crate::record::FileRecord;
use crate::record::FollowPort;
use crate::record::Hidden;
use crate::record::KeptRow;
use crate::record::LineMark;
use crate::record::LineNote;
use crate::record::NoFile;
use crate::record::OtherMarks;
use crate::record::Overruled;
use crate::record::RecordChange;
use crate::record::RecordPort;
use crate::record::Row;
use crate::record::SlotRow;
use crate::record::TakenText;
use crate::record::WhyNoFile;
use crate::store_port::Applied;
use crate::store_port::BlockWrite;
use crate::store_port::DecideUnderLock;
use crate::store_port::EndNotKnown;
use crate::store_port::LineNow;
use crate::store_port::PageBelow;
use crate::store_port::PageView;
use crate::store_port::StoreChange;
use crate::store_port::StoreDoc;
use crate::store_port::StorePort;
use crate::store_port::StoreRefusal;
use crate::store_port::StoreVersion;
use crate::store_port::StoreView;
use crate::store_port::StoredBlock;
use crate::store_port::Wants;
use crate::types::ChangeNo;
use crate::types::FileKey;
use crate::types::LineId;
use crate::types::PageId;
use crate::types::Reason;
use crate::types::Shown;
use crate::types::Stamp;
use crate::types::TextHash;

#[derive(Clone, Copy)]
pub struct Ports<'a> {
    pub files: &'a dyn FilePort,
    pub store: &'a dyn StorePort,
    pub records: &'a dyn RecordPort,
    pub follow: &'a dyn FollowPort,
    pub format: &'static dyn Format,
    pub merge: &'static dyn Merge,
}

/// What an effect saw and did. Only the net reads it.
#[derive(Debug)]
pub struct Ended(pub(crate) End);

/// It is as Holon ships it, or its own title gives no name, or see
/// [`is_only_a_folder`]. Only a change of the page helps.
fn needs_no_file(
    page: &PageView,
    homes: &BTreeMap<PageId, Arc<FileRecord>>,
    format: &dyn Format,
) -> bool {
    match page {
        PageView::Loaded { above, blocks, .. } => {
            let folder = folder_below(format, above, homes);
            planted_faults::fault!(
                "holon-file-sync::a-page-whose-title-gives-no-name-is-tried-after-each-listing",
                (format.page_file(&[&blocks[0].block.title()])).is_err(),
                false
            ) || path_of_page(format, folder.as_deref(), above, blocks)
                .is_ok_and(|file| as_shipped(format, &file, blocks))
                || planted_faults::fault!(
                    "holon-file-sync::holon-waits-for-the-file-of-a-page-of-a-folder",
                    is_only_a_folder(format, page, homes),
                    false
                )
        }
        PageView::Absent
        | PageView::NotLoaded
        | PageView::OrderNotKnown
        | PageView::Damaged { .. } => false,
    }
}

/// It has no deadline of its own: the net goes on without an end that does not
/// come, and a late end still counts for what it says about the disk. A job
/// changes nothing more after its time limit (`Given::gave_up`). Dropping
/// the future at any point is what the end of the process does.
pub async fn carry_out(effect: Effect, ports: Ports<'_>) -> Ended {
    let Effect { work, given, .. } = effect;
    Ended(match work {
        Work::Scan { scope, known } => End::Scan(ports.files.list(&scope, known).await),
        Work::Look(file) => {
            let disk = ports.files.read(&file).await;
            End::Look {
                names: shown(&disk).map(|s| names_of(ports.format, &file, &s.text)),
                disk,
            }
        }
        Work::LookSlot { slot, text: false } => {
            End::LookSlot(ports.files.look_at_slot(&slot).await)
        }
        Work::LookSlot { slot, text: true } => End::SlotText(ports.files.read_slot(&slot).await),
        Work::RemoveSlot(slot) => {
            let row = given
                .and_then(|g| g.slot)
                .expect("the net gives the row of a slot it removes");
            End::RemoveSlot(ports.files.remove_slot(&slot, &row.decided).await)
        }
        Work::SaveStore(doc) => End::SaveStore(ports.store.save(&doc).await),
        Work::SaveRecords(changes) => End::SaveRecords(ports.records.save(&changes).await),
        Work::Follow(file, owed) => {
            let given = given.expect("the net gives the record of a file that owes work");
            End::Follow(match given.record.as_deref().map(|r| &r.base) {
                Some(Base::Known { text, .. }) => ports.follow.follow(&file, text, owed).await,
                other => Err(Reason(format!(
                    "{} owes {owed:?}, and the text it was taken in from is not known: {other:?}",
                    file.as_str()
                ))),
            })
        }
        Work::Job(job) => {
            let given = given.expect("the net gives its memory to each job");
            End::Job(Box::new(JobRun::new(job, given, ports).finish().await))
        }
    })
}

/// A decision outside the lock of the store that met another writer this
/// often goes under the lock.
const STALE_TRIES: usize = 3;

/// A file that changed this often while the job read other files is read again
/// later.
const READ_ROUNDS: usize = 3;

struct JobRun<'p> {
    job: Job,
    given: Given,
    ports: Ports<'p>,
    end: JobEnd,
    kept: Vec<KeptCopy>,
    took_off: TookOff,
    /// The other files that the decision asked for.
    others: BTreeMap<FileKey, Other>,
    /// See [`Facts::name_refused`].
    name_refused: Option<(Cause, Option<FileKey>)>,
    /// See [`Facts::folder`].
    folder: Option<String>,
    /// See [`Facts::only_a_folder`].
    only_a_folder: bool,
    /// See [`Facts::folder_page`].
    folder_page: Option<FolderPage>,
    /// The record that the net has of the file.
    own_record: Option<Arc<FileRecord>>,
    /// Without the store change that runs.
    begun: Begun,
    /// The title in the saved mark.
    marked_title: Option<String>,
    /// See [`Facts::proven`].
    proven: BTreeMap<LineId, bool>,
    /// See [`Facts::contained`].
    contained: HashMap<StoreVersion, bool>,
    /// See [`Facts::written`].
    written: Vec<StoredBlock>,
    /// See [`Facts::brought`].
    brought: Vec<StoredBlock>,
    /// See [`crate::job::Unsure::hidden`].
    hidden: Arc<BTreeMap<LineId, Hidden>>,
    /// Only the rows that a save has really written.
    saved_hidden: Vec<Hidden>,
    /// The lines of [`Plan::met`] after which the file still had its text.
    looked: BTreeSet<LineId>,
    /// The marks of the store change that the store has, or can have.
    changed: Option<Marks>,
    /// The take-in of another file brings the page of this text as a line, or
    /// decides about a line of its page: the net starts this job again after a
    /// time.
    line_comes: bool,
    /// The end of the record at a path that the titles do not give any more.
    left_path: Option<RecordChange>,
}

/// What `decide` gave under the lock, with the view it saw.
enum Locked {
    More(Needs),
    Plan(Box<Plan>, StoreView),
}

/// A page as the parent of others.
struct Stands {
    /// The place below it.
    gives: FolderPage,
    /// The page above it.
    up: Option<PageId>,
    blocks: Vec<StoredBlock>,
    below: Vec<PageBelow>,
}

/// One read of the disk and of the store, and what was decided on it.
struct Read {
    disk: DiskSeen,
    /// The file that `disk` is; `None` for a slot and a page without a path.
    path: Option<FileKey>,
    needs: Needs,
    view: StoreView,
    plan: Plan,
}

/// The records that can prove something about a line of the job: also the one
/// of its own file, which can be of the page that was there before.
fn named_by(
    given: &Given,
    plan: &Plan,
    disk: &DiskSeen,
    format: &dyn Format,
) -> Vec<Arc<FileRecord>> {
    let own = given.record.iter();
    let mut records: Vec<_> = given.records.values().chain(own).cloned().collect();
    if planted_faults::fault!(
        "holon-file-sync::a-deleted-line-that-no-look-saw-comes-back-without-a-note",
        makes_a_line_that_no_look_saw(given, plan, disk, format),
        false
    ) {
        let homes = given.homes.lock().expect("no panic holds it");
        records.extend(homes.values().cloned());
    }
    let unsure = given.unsure.lock().expect("no panic holds it");
    records.retain(|record| !unsure.stopped.contains(&record.file));
    drop(unsure);
    // Its file got the text of another page before the line could come in.
    if planted_faults::fault!(
        "holon-file-sync::a-line-that-holon-deleted-from-a-replaced-page-comes-back-without-a-note",
        true,
        false
    ) {
        let rows = given.without_file.values();
        let replaced = rows.filter(|row| matches!(row.why, WhyNoFile::Replaced { .. }));
        records.extend(
            replaced.map(|row| Arc::new(crate::decide::record_of_going(row, &row.base_file))),
        );
    }
    records
}

/// The text of the job names the line, but the look before the job did not, so
/// the net gave no record for it.
fn makes_a_line_that_no_look_saw(
    given: &Given,
    plan: &Plan,
    disk: &DiskSeen,
    format: &dyn Format,
) -> bool {
    let (DiskSeen::Text(shown), Act::Store(change)) = (disk, &plan.act) else {
        return false;
    };
    // Without a page the net gives no holders at all.
    if given.record.is_none() && given.look_named.is_none() {
        return false;
    }
    let new: Vec<_> = (change.writes.iter())
        .filter_map(|write| match write {
            BlockWrite::Create { block, .. } => Some(&block.block.id),
            _ => None,
        })
        .filter(|id| !given.holders.contains_key(*id))
        .collect();
    // A line that a person typed has no id in the text.
    !new.is_empty() && {
        let named = format.ids_in(&shown.text);
        new.into_iter().any(|id| named.contains(id))
    }
}

impl<'p> JobRun<'p> {
    fn new(job: Job, given: Given, ports: Ports<'p>) -> Self {
        let end = JobEnd {
            marked: given.marked,
            ..JobEnd::default()
        };
        let begun = given.begun.lock().expect("no panic holds it").clone();
        let of_home = given.home.as_ref().and_then(|home| home.record.as_ref());
        let marked_title = (given.record.as_ref().or(of_home)).and_then(|r| r.old_title.clone());
        Self {
            marked_title,
            own_record: given.record.clone(),
            hidden: given.hidden.clone(),
            begun,
            job,
            given,
            ports,
            end,
            kept: Vec::new(),
            took_off: TookOff::No,
            others: BTreeMap::new(),
            name_refused: None,
            folder: None,
            only_a_folder: false,
            folder_page: None,
            proven: BTreeMap::new(),
            contained: HashMap::new(),
            written: Vec::new(),
            brought: Vec::new(),
            saved_hidden: Vec::new(),
            looked: BTreeSet::new(),
            changed: None,
            line_comes: false,
            left_path: None,
        }
    }

    async fn finish(mut self) -> JobEnd {
        if self.given.leaves_with_its_top {
            return self.end;
        }
        match self.run().await {
            Ok(mut after) => {
                // The version in the record of a first write is on the disk,
                // and the net does not know it.
                if self.given.read_record.is_some() && self.end.read_before.is_some() {
                    self.keep_the_sync(&mut after);
                } else if self.given.record != self.own_record
                    && !after.changes.is_empty()
                    && after.store.is_empty()
                {
                    after.store.push((StoreDoc::Global, ChangeNo(0)));
                }
                after.changes.extend(self.left_path.take());
                let others = std::mem::take(&mut self.others);
                (after.seen).extend(others.into_iter().map(|(file, other)| (file, other.now)));
                self.end.after = Some(after);
            }
            Err(_) if self.end.asks_path.is_some() || self.line_comes => {}
            Err(reason) => self.end.failed = Some(reason),
        }
        self.take_marks_back();
        let own = self.end.seen.iter().map(|disk| {
            let file = self.end.path.as_ref();
            (file.expect("the job read the file at this path"), disk)
        });
        let others = self.end.after.iter().flat_map(|after| &after.seen);
        let reads = self.end.reads.iter().map(|(file, shown)| (file, shown));
        self.end.names = own
            .chain(others.map(|(file, disk)| (file, disk)))
            .filter_map(|(file, disk)| Some((file, shown(disk)?)))
            .chain(reads)
            .map(|(file, shown)| {
                let text = &shown.text;
                let names = names_of(self.ports.format, file, text);
                (TextHash::of(text), names)
            })
            .collect();
        self.end
    }

    fn take_marks_back(&mut self) {
        if !marks_of_a_refused_change_go() {
            self.end.take_back.clear();
            self.end.take_back_rows.clear();
            return;
        }
        let changed = self.changed.take().unwrap_or_default();
        let end = &mut self.end;
        (end.forgot).retain(|r| changed.forget.iter().any(|c| c.file == r.file));
        (end.forgot_rows).retain(|r| changed.forget_rows.iter().any(|c| c.page == r.page));
        (end.take_back).retain(|file, _| !end.forgot.iter().any(|r| r.file == *file));
        (end.take_back_rows).retain(|page| !end.forgot_rows.iter().any(|r| r.page == *page));
    }

    /// The net keeps the notice of a damaged page until a whole view of it.
    fn saw(&mut self, page: &PageId, view: &StoreView) {
        let seen = view.pages.first().expect("the job asked for its page");
        let damaged = match seen {
            PageView::Damaged { block, why } => Some((block.clone(), Reason(why.clone()))),
            PageView::OrderNotKnown => planted_faults::fault!(
                "holon-file-sync::a-page-that-stands-twice-in-the-store-waits-without-a-notice",
                Some((
                    page.clone(),
                    Reason("Holon has this page more than once".into())
                )),
                None
            ),
            PageView::Loaded { .. } | PageView::Absent => None,
            PageView::NotLoaded => {
                self.end.page_seen = None;
                return;
            }
        };
        self.end.line_out_of_reach = (view.lines.values())
            .any(|line| matches!(line, LineNow::NotLoaded | LineNow::NotReachable(_)));
        let homes = self.given.homes.lock().expect("no panic holds it");
        self.end.as_shipped = needs_no_file(seen, &homes, self.ports.format);
        drop(homes);
        self.end.page_seen = Some(PageSeen {
            page: page.clone(),
            absent: matches!(seen, PageView::Absent),
            damaged,
        });
    }

    fn carried(&self, disk: &DiskSeen, record: Option<&FileRecord>) -> Vec<Carried> {
        let (Job::TakeIn(file), Some(text), Some(unread)) =
            (&self.job, shown(disk), self.end.unread.first())
        else {
            return Vec::new();
        };
        let format = self.ports.format;
        let side = |file, text: &Shown, record: Option<&FileRecord>| {
            let synced = record.map_or_else(BTreeSet::new, |r| r.synced_ids(format));
            (file, text.text.clone(), format.ids_in(&text.text), synced)
        };
        let own = side(file, text, record);
        let others = (self.others.iter()).filter_map(|(file, other)| {
            Some(side(file, shown(&other.now)?, other.record.as_deref()))
        });
        let of_page = |file: &FileKey, record: Option<&FileRecord>| {
            record
                .is_some_and(|r| r.page == *unread)
                .then(|| file.as_str().to_string())
        };
        let unread = of_page(file, record)
            .or_else(|| {
                let mut others = self.others.iter();
                others.find_map(|(file, other)| of_page(file, other.record.as_deref()))
            })
            .unwrap_or_else(|| unread.to_string());
        let mut all = Vec::new();
        for other in others {
            for (from, to) in [(&own, &other), (&other, &own)] {
                let (from, _, shown, synced) = from;
                let (to, text, pasted, there) = to;
                let lines = Vec::from_iter(synced.iter().filter(|id| {
                    !shown.contains(*id) && pasted.contains(*id) && !there.contains(*id)
                }));
                let first = lines.iter().min_by_key(|id| text.find(id.id()));
                all.extend(first.map(|line| Carried {
                    from: (*from).clone(),
                    to: (*to).clone(),
                    line: (**line).clone(),
                    lines: lines.len(),
                    unread: unread.clone(),
                }));
            }
        }
        all
    }

    fn applying(&self, text: Option<TakenText>) {
        *self.given.applying.lock().expect("no panic holds it") = text;
    }

    /// The store shows the page, or took it in, while the file shows this text.
    fn beside(&mut self, page: &PageId, disk: &DiskSeen) {
        if let (Job::TakeIn(_), Some(text)) = (&self.job, text_hash(disk)) {
            self.begun.beside = Some((page.clone(), text));
        }
        self.not_begun();
    }

    fn not_begun(&self) {
        let mut begun = self.given.begun.lock().expect("no panic holds it");
        *begun = Begun {
            hidden: std::mem::take(&mut begun.hidden),
            kept: std::mem::take(&mut begun.kept),
            ..self.begun.clone()
        };
    }

    /// Before each call that changes something: after the time limit the texts
    /// that the job read are too old for it.
    fn go_on(&self) -> Result<(), Reason> {
        let gave_up = planted_faults::fault!(
            "holon-file-sync::a-job-goes-on-after-its-time-limit",
            self.given.gave_up.load(Ordering::SeqCst),
            false
        );
        if gave_up {
            return Err(Reason("the job took too long and starts again".to_string()));
        }
        Ok(())
    }

    async fn run(&mut self) -> Result<After, Reason> {
        let mut tries = 0;
        let mut rounds = 0;
        loop {
            let Read {
                disk,
                path,
                needs,
                view,
                mut plan,
            } = self.read().await?;
            self.end.slot_moved = self.newer_than_other_slot(&disk);
            if self.end.slot_moved.is_some() {
                return Ok(After::default());
            }
            self.end.slot_lost_id = self.lost_id_in_slot(&disk);
            if self.end.slot_lost_id.is_some() {
                return Ok(After::default());
            }
            if self.of_another_page(&disk) {
                return match &self.job {
                    // The answer stays for the next try.
                    Job::Answer(..) => Err(Reason("the file names another page now".to_string())),
                    _ => Ok(After::default()),
                };
            }
            self.end.home_went = self.home_that_went(&plan);
            if let Some((home, _)) = &self.end.home_went {
                return Err(Reason(format!("{} went a moment ago", home.as_str())));
            }
            if planted_faults::fault!(
                "holon-file-sync::a-line-goes-back-into-a-file-before-the-take-in-of-the-new-file-that-shows-it",
                self.new_file_shows_missing_line(&disk, &view),
                false
            ) {
                self.line_comes = true;
                return Err(Reason("a new file shows a line of the page".to_string()));
            }
            if planted_faults::fault!(
                "holon-file-sync::nobody-looks-for-the-file-of-a-line-that-a-stopped-take-in-brought",
                self.hears_of_brought_lines(&disk, &view),
                false
            ) {
                continue;
            }
            let act = plan.act.clone();
            if let Act::Store(_) = &act
                && let Some((page, comes)) = planted_faults::fault!(
                    "holon-file-sync::a-text-of-a-file-that-went-makes-a-page-beside-its-line",
                    self.page_is_line_in_file(&disk, &view),
                    None
                )
            {
                if planted_faults::fault!(
                    "holon-file-sync::a-text-that-was-read-waits-for-a-line-that-never-comes",
                    comes,
                    true
                ) {
                    self.line_comes = true;
                    return Err(Reason("the page of the text comes as a line".to_string()));
                }
                if self.other_file_shows_all(&disk, &page) {
                    // Decided: without this the text starts its take-in for
                    // ever.
                    return Ok(planted_faults::fault!(
                        "holon-file-sync::a-text-that-was-read-waits-for-ever-beside-a-file-that-shows-it",
                        After {
                            store: vec![(StoreDoc::Global, ChangeNo(0))],
                            ..After::default()
                        },
                        After::default()
                    ));
                }
                let copy = KeptCopy {
                    why: None,
                    beside: path,
                    page,
                    text: shown(&disk).expect("it names a page").text.clone(),
                    lost: Vec::new(),
                };
                self.keep(&[copy]).await?;
                return Ok(After::default());
            }
            if let Act::File(change) = &act
                && Some(change.path()) != path.as_ref()
            {
                // The title moved between the view that named the path and
                // the one that was decided on.
                tries += 1;
                if tries < STALE_TRIES {
                    continue;
                }
                return Err(Reason(
                    "the title of the page changes all the time".to_string(),
                ));
            }
            plan.copies.extend(planted_faults::fault!(
                "holon-file-sync::a-text-that-was-read-waits-for-a-damaged-page-without-its-record",
                self.new_text_of_damaged_page(&disk, &view, &plan),
                None
            ));
            plan.copies.extend(self.text_of_old_home(&disk, &plan));
            if let Some(refusal) = &plan.marks.refusal {
                let copy = self.refused_text_that_went(&disk, &refusal.cause, refusal.saw, &needs);
                plan.copies.extend(copy);
            }
            let ended = self.texts_that_end(&disk, &view, &mut plan);
            self.keep(&plan.copies).await?;
            self.end.texts_ended = ended;
            if self.second_file_went(&plan) {
                plan.marks.refusal = None;
                plan.marks.waits.clear();
                plan.marks.ends = true;
            }
            match act {
                Act::Nothing => {
                    let refusal = plan.marks.refusal.clone();
                    let after = self.without_act(plan, &disk, &view).await?;
                    // No record can hold the refusal of a page without a file.
                    if let (Job::WriteOut(_) | Job::Answer(Asked::Page(_), _), None, Some(refusal)) =
                        (&self.job, &self.given.record, refusal)
                        && after.changes.is_empty()
                    {
                        planted_faults::fault!(
                            "holon-file-sync::a-first-refusal-is-told-as-a-failure",
                            self.end.refused = Some(refusal.cause),
                            self.end.failed = Some(Reason(format!(
                                "the page gets no file: {:?}",
                                refusal.cause
                            )))
                        );
                    }
                    return Ok(after);
                }
                Act::File(change @ FileChange::Move { .. }) => {
                    if let Some(after) = self.rename(&change, plan, &disk, &view).await? {
                        return Ok(after);
                    }
                    tries += 1;
                    if tries == STALE_TRIES {
                        return Err(Reason("the new path changes all the time".to_string()));
                    }
                }
                Act::File(change) => {
                    let mut after = self.write(change, plan, &disk, &view).await?;
                    if !after.changes.is_empty() {
                        after.changes.extend(self.row_ends());
                    }
                    return Ok(after);
                }
                Act::OweRemoval => {
                    return self.owe_removal(plan, &disk, &view).await;
                }
                Act::Store(change) => {
                    if self.hears_of_pastes(&plan.marks.deleted) {
                        continue;
                    }
                    let marks = plan.marks.clone();
                    let late = planted_faults::fault!(
                        "holon-file-sync::the-values-of-a-deleted-line-are-saved-after-the-store-change",
                        false,
                        true
                    );
                    let first = if late {
                        Marks {
                            hidden: Vec::new(),
                            ..marks.clone()
                        }
                    } else {
                        marks.clone()
                    };
                    self.mark(&disk, &first).await?;
                    self.applying(Some(taken_text(&disk)));
                    begins(&self.given, &change, &plan, &disk);
                    self.go_on()?;
                    let applied = self.ports.store.apply(change).await;
                    if matches!(applied, Ok(Applied::Stale(_) | Applied::Never(_))) {
                        self.applying(None);
                        self.not_begun();
                    }
                    if !matches!(applied, Ok(Applied::Stale(_))) {
                        let after = self.applied(plan, applied, &disk, &needs, &view).await;
                        if late {
                            self.mark(&disk, &marks).await?;
                        }
                        return after;
                    }
                    tries += 1;
                    if tries < STALE_TRIES {
                        continue;
                    }
                    if planted_faults::fault!(
                        "holon-file-sync::f86-after-3-stale-the-job-decides-outside-the-lock-again",
                        false,
                        true
                    ) {
                        return Ok(After::default());
                    }
                    if let Some(after) = self.under_lock(disk, needs).await? {
                        return Ok(after);
                    }
                    rounds += 1;
                    if rounds == READ_ROUNDS {
                        return Err(Reason("the file changes all the time".to_string()));
                    }
                }
            }
        }
    }

    /// A listing has to say first if a placeholder stands for it.
    fn home_that_went(&self, plan: &Plan) -> Option<(FileKey, DiskSeen)> {
        let home = (plan.marks.takes_over.as_ref()).filter(|_| {
            matches!(self.job, Job::TakeIn(_))
                && planted_faults::fault!(
                    "holon-file-sync::a-copy-takes-the-page-of-a-file-that-went-since-its-last-look",
                    self.given.home_was_there,
                    false
                )
        })?;
        let now = &self.others.get(home)?.now;
        matches!(now, DiskSeen::Gone(_)).then(|| (home.clone(), now.clone()))
    }

    /// The store has a line on the page that neither the file nor its last sync
    /// has, and a new file shows it. A write now would put it into both files.
    fn new_file_shows_missing_line(&self, disk: &DiskSeen, view: &StoreView) -> bool {
        let (Job::TakeIn(_), Some(record), Some(text), Some(PageView::Loaded { blocks, .. })) = (
            &self.job,
            &self.given.record,
            shown(disk),
            view.pages.first(),
        ) else {
            return false;
        };
        let mut named = self.ports.format.ids_in(&text.text);
        if let Some(base) = known_text(&record.base) {
            named.extend(self.ports.format.ids_in(&base));
        }
        blocks
            .iter()
            .skip(1)
            .map(|b| &b.block.id)
            .any(|line| self.given.new_file_lines.contains(line) && !named.contains(line))
    }

    /// Whether another file names a line that perhaps the stopped take-in of
    /// this file brought, and this job did not know it. From now on it does.
    fn hears_of_brought_lines(&mut self, disk: &DiskSeen, view: &StoreView) -> bool {
        let (Job::TakeIn(_), Some(record), Some(PageView::Loaded { blocks, .. })) =
            (&self.job, &self.given.record, view.pages.first())
        else {
            return false;
        };
        if !crate::decide::in_doubt(Some(&**record), disk, view) {
            return false;
        }
        let files = &self.given.line_files;
        let other_file = |row: &Row| match row {
            Row::Record(file) | Row::OnDisk(file) if *file != record.file => {
                Some((file.clone(), files.records.get(file).cloned()))
            }
            _ => None,
        };
        let new: Vec<_> = (blocks.iter().skip(1).map(|b| &b.block.id))
            .filter(|line| !self.given.holders.contains_key(*line))
            .filter_map(|line| {
                let of_line = files.rows.get(line)?.iter().filter_map(other_file);
                Some((line.clone(), BTreeMap::from_iter(of_line)))
            })
            .filter(|(_, files)| !files.is_empty())
            .collect();
        let hears = !new.is_empty();
        for (line, files) in new {
            for (file, record) in files {
                let holders = Arc::make_mut(&mut self.given.holders);
                (holders.entry(line.clone()).or_default()).insert(Row::OnDisk(file.clone()));
                if let Some(record) = record {
                    let records = Arc::make_mut(&mut self.given.records);
                    records.entry(file).or_insert(record);
                }
            }
        }
        hears
    }

    /// Whether a look found one of these lines in a file that this job does not
    /// know of. From now on the job knows it.
    fn hears_of_pastes(&mut self, deleted: &BTreeSet<LineId>) -> bool {
        let own = self.given.record.as_ref().map(|r| r.file.clone());
        let unsure = self.given.unsure.lock().expect("no panic holds it");
        let mut new = Vec::new();
        for line in deleted {
            for file in unsure.shown.get(line).into_iter().flatten() {
                let row = Row::OnDisk(file.clone());
                let known = (self.given.holders.get(line)).is_some_and(|rows| rows.contains(&row));
                if !known && own.as_ref() != Some(file) {
                    let record = unsure.shown_records.get(file).cloned();
                    new.push((line.clone(), row, file.clone(), record));
                }
            }
        }
        drop(unsure);
        if planted_faults::fault!(
            "holon-file-sync::a-line-goes-that-a-look-found-in-another-file-since-the-start-of-the-job",
            new.is_empty(),
            true
        ) {
            return false;
        }
        for (line, row, file, record) in new {
            let holders = Arc::make_mut(&mut self.given.holders);
            holders.entry(line).or_default().insert(row);
            if let Some(record) = record {
                let records = Arc::make_mut(&mut self.given.records);
                records.entry(file).or_insert(record);
            }
        }
        true
    }

    /// The text names another page than the last look, and the net told the job
    /// nothing of that page: neither its file nor its last common text. Or it
    /// lost the id since the look: another file can have it.
    fn of_another_page(&self, disk: &DiskSeen) -> bool {
        let (Job::TakeIn(file) | Job::Answer(Asked::File(file), _), Some(text)) =
            (&self.job, shown(disk))
        else {
            return false;
        };
        let names = |text: &str| names_of(self.ports.format, file, text);
        // The cut can be in the id.
        if self.cut_that_went().is_some() {
            return false;
        }
        let page = match names(&text.text) {
            Names::Page(Some(page)) => page,
            Names::Page(None) => {
                let had_id = || {
                    let base = known_text(&self.own_record.as_ref()?.base)?;
                    Some(matches!(names(&base), Names::Page(Some(_))))
                };
                return planted_faults::fault!(
                    "holon-file-sync::a-text-that-lost-its-id-after-the-look-is-taken-in",
                    !self.given.look_without_id && had_id() == Some(true),
                    false
                );
            }
            Names::Damaged(_) => return false,
        };
        let told = (self.given.look_named.as_ref())
            .or_else(|| self.own_record.as_ref().map(|record| &record.page));
        planted_faults::fault!(
            "holon-file-sync::a-text-of-another-page-than-the-look-is-taken-in",
            told != Some(&page),
            false
        )
    }

    /// The text in the slot, when the one that waits in another slot is older:
    /// taken in first, the newer one would lose its lines to the older one.
    /// The job of a damaged page takes nothing in.
    fn newer_than_other_slot(&self, disk: &DiskSeen) -> Option<(Stamp, TextHash)> {
        let other = self.given.other_save?;
        let shown = shown(disk)?;
        let damaged = (self.end.page_seen.as_ref()).is_some_and(|page| page.damaged.is_some());
        planted_faults::fault!(
            "holon-file-sync::a-slot-text-is-taken-in-before-an-older-one-that-waits",
            !damaged && shown.stamp.modified_ns > other,
            false
        )
        .then(|| (shown.stamp, TextHash::of(&shown.text)))
    }

    /// The text in the slot, when it lost the page id and the net does not know
    /// it yet.
    fn lost_id_in_slot(&self, disk: &DiskSeen) -> Option<(Stamp, TextHash)> {
        let (Job::TakeSlot(_), DiskSeen::Text(shown)) = (&self.job, disk) else {
            return None;
        };
        let slot = self.given.slot.as_ref().expect("a slot job has its slot");
        planted_faults::fault!(
            "holon-file-sync::a-slot-text-that-lost-its-id-is-taken-in-at-once",
            !self.given.look_without_id && slot_lost_id(slot, &shown.text, self.ports.format),
            false
        )
        .then(|| (shown.stamp, TextHash::of(&shown.text)))
    }

    /// The disk first, then a view that holds all that the decision asks for.
    /// The other files are read between two equal looks at the own one, so all
    /// held their text at one moment.
    async fn read(&mut self) -> Result<Read, Reason> {
        for _ in 0..READ_ROUNDS {
            if let Some(read) = self.read_once().await? {
                return Ok(read);
            }
        }
        Err(Reason("the file changes all the time".to_string()))
    }

    /// `None`: the file changed while other files or the store were read.
    async fn read_once(&mut self) -> Result<Option<Read>, Reason> {
        self.leave_refused_path().await?;
        self.folder_page = None;
        let mut record = self.given.record.clone();
        planted_faults::fault!(
            "holon-file-sync::a-changed-file-is-decided-with-an-old-text-of-another-file",
            self.others.clear(),
            ()
        );
        let (disk, path) = self.read_own(&record).await?;
        // The look named the page of the text that was read before. A damaged
        // text at the path names none.
        if self.given.read_before.is_some()
            && self.end.read_before.is_none()
            && let (Some(file), Some(now)) = (&path, shown(&disk))
            && matches!(
                names_of(self.ports.format, file, &now.text),
                Names::Damaged(_)
            )
            && planted_faults::fault!(
                "holon-file-sync::a-damaged-text-over-one-that-was-read-is-of-another-page-for-ever",
                true,
                false
            )
        {
            self.given.look_named = None;
        }
        planted_faults::fault!(
            "holon-file-sync::the-mark-names-a-text-before-its-store-change",
            (),
            self.applying(Some(taken_text(&disk)))
        );
        if let (Job::TakeIn(_), Some(first)) = (&self.job, &self.given.first_write) {
            record = match shown(&disk) {
                Some(_) => Some(first.clone()),
                _ => self.own_record.clone(),
            };
            self.given.record = record.clone();
        }
        if self.given.read_record.is_some() {
            record = planted_faults::fault!(
                "holon-file-sync::a-text-that-holon-wrote-over-is-compared-with-the-new-text",
                (self.given.read_record.clone()).filter(|_| self.end.read_before.is_some()),
                None
            )
            .or_else(|| self.own_record.clone());
            self.given.record = record.clone();
        }
        if let (Job::TakeIn(file), Some(text)) = (self.job.clone(), shown(&disk))
            && record.as_ref().is_none_or(|r| r.is_first_try())
            && names_of(self.ports.format, &file, &text.text) == Names::Page(None)
        {
            let page = record.map_or_else(|| lines::page_of_file(&file), |r| r.page.clone());
            let page = self.page_of_new_file(&file, page).await?;
            record = Some(Arc::new(record_of_first_try(&file, page, None)));
            self.given.record = record.clone();
        }
        if path.is_some() {
            if self.end.read_before.is_none() {
                self.end.seen = Some(disk.clone());
            }
            self.end.path = path.clone();
        }
        self.end.slot_unread = match (&self.job, &disk) {
            (Job::TakeSlot(_), DiskSeen::Unreadable(reason)) => Some(reason.clone()),
            _ => None,
        };
        self.end.slot_gone = matches!((&self.job, &disk), (Job::TakeSlot(_), DiskSeen::Gone(_)));
        let mut view = StoreView {
            pages: Vec::new(),
            lines: BTreeMap::new(),
            version: StoreVersion(String::new()),
            holds: Vec::new(),
            has_shares: false,
            older_than_known: false,
        };
        let mut needs = Needs::default();
        loop {
            // After the answer of the store: it can have them by then.
            self.written = written_beside(&self.given);
            self.brought = brought_beside(&self.given, &disk);
            self.hidden = hidden_beside(&self.given, &view);
            self.folder = folder_beside(&self.given, &view, self.ports.format);
            self.only_a_folder = only_a_folder(&self.given, &view, self.ports.format);
            let more = match decide(&self.job, &self.facts(&disk, record.as_deref(), &view)) {
                Decision::More(more) => more,
                Decision::Plan(plan) => {
                    if self.prove(&plan, &disk, &view, &needs).await? {
                        continue;
                    }
                    self.looked.clear();
                    self.end.carried = Some(self.carried(&disk, record.as_deref()));
                    if planted_faults::fault!(
                        "holon-file-sync::a-line-that-both-sides-changed-alike-is-synced-without-a-second-look",
                        true,
                        false
                    ) && !self.still_shows(&plan, &disk).await?
                    {
                        return Ok(None);
                    }
                    self.end.tail_waits = plan.marks.tail_waits;
                    self.end.waits_beside = plan.marks.waits_beside.clone();
                    return Ok(Some(Read {
                        disk,
                        path,
                        needs,
                        view,
                        plan: *plan,
                    }));
                }
            };
            assert_ne!(more, needs, "the facts lack what was asked for");
            if !more.files.is_empty() {
                for file in &more.files {
                    let now = self.look(file).await;
                    let home = self.given.home.as_ref().filter(|h| h.file == *file);
                    let record = (home.and_then(|h| h.record.as_ref()))
                        .or_else(|| self.given.records.get(file))
                        .cloned();
                    self.others.insert(file.clone(), Other { record, now });
                }
                if planted_faults::fault!(
                    "holon-file-sync::two-other-files-are-read-at-two-moments",
                    self.others.len() > 1,
                    false
                ) {
                    // A line that goes from the one to the other can be in none
                    // of the texts of the first look.
                    for file in &more.files {
                        if self.look(file).await != self.others[file].now {
                            return Ok(None);
                        }
                    }
                }
                if self.read_own(&record).await?.0 != disk {
                    return Ok(None);
                }
                view.pages.clear();
                needs = more;
                continue;
            }
            if more.folder {
                self.folder_page = Some(self.page_of_folder(&more.store.pages[0]).await?);
            }
            let first = view.pages.is_empty();
            if first {
                let record = record_now(&self.job, &self.facts(&disk, record.as_deref(), &view));
                self.took_off = self.took_off(&disk, record.as_deref()).await;
            }
            needs = more;
            let fresh = self.ports.store.view(&needs.store).await.map_err(unknown)?;
            self.saw(&needs.store.pages[0], &fresh);
            for (page, seen) in needs.store.pages.iter().zip(&fresh.pages) {
                if matches!(seen, PageView::Loaded { .. } | PageView::Absent) {
                    self.end.unread.remove(page);
                } else {
                    self.end.unread.insert(page.clone());
                }
            }
            if matches!(fresh.pages[0], PageView::Loaded { .. }) {
                self.beside(&needs.store.pages[0], &disk);
            }
            self.hear_of_homes(&fresh);
            if first {
                self.find_unrecorded_home(&disk, &needs.store.pages[0], &fresh)
                    .await;
            }
            view = if first {
                fresh
            } else {
                planted_faults::fault!(
                    "holon-file-sync::f14-the-page-and-its-lines-come-from-two-snapshots",
                    fresh,
                    StoreView {
                        pages: view.pages,
                        ..fresh
                    }
                )
            };
        }
    }

    /// A line that the file lost after the read would go from the store as an
    /// old one, though the user gave it to Holon after that.
    async fn still_shows(&mut self, plan: &Plan, disk: &DiskSeen) -> Result<bool, Reason> {
        if plan.met.is_subset(&self.looked) {
            return Ok(true);
        }
        let record = self.given.record.clone();
        let had_gone = self.end.read_before.is_some();
        let same_text = self.read_own(&record).await?.0 == *disk;
        // `read_own` gives the text that was read before for a file that went.
        let shows = same_text
            && planted_faults::fault!(
                "holon-file-sync::a-file-that-went-since-the-plan-still-shows-its-text",
                self.end.read_before.is_some() == had_gone,
                true
            );
        self.looked.extend(plan.met.iter().cloned());
        Ok(shows)
    }

    /// `true`: the store told more about the lines of `plan`, so it is made
    /// again.
    async fn prove(
        &mut self,
        plan: &Plan,
        disk: &DiskSeen,
        view: &StoreView,
        needs: &Needs,
    ) -> Result<bool, Reason> {
        let wants = {
            let facts = self.facts(disk, self.given.record.as_deref(), view);
            let records = named_by(&self.given, plan, disk, self.ports.format);
            let records = records.iter().map(|record| &**record);
            proofs_wanted(&self.job, plan, &facts, &needs.store.pages, records)
        };
        for (_, wants) in &wants {
            let seen = self.ports.store.view(wants).await.map_err(unknown)?;
            // After the answer: a job that runs beside can have deleted them.
            let unsure = self.given.unsure.lock().expect("no panic holds it");
            for (line, now) in seen.lines {
                let proven = planted_faults::fault!(
                    "holon-file-sync::a-line-that-another-record-names-counts-as-deleted-without-a-proof",
                    now == LineNow::Deleted && !unsure.by_a_file(&line),
                    true
                );
                *self.proven.entry(line).or_default() |= proven;
            }
        }
        for version in &plan.asks {
            let wants = Wants {
                known: Some(version.clone()),
                ..Wants::default()
            };
            let seen = self.ports.store.view(&wants).await.map_err(unknown)?;
            // A store that went on since `view` can have got the version only
            // now, and the text in `view` is from before.
            let same_store = planted_faults::fault!(
                "holon-file-sync::a-store-that-went-on-proves-a-text-from-before",
                seen.version == view.version,
                true
            );
            (self.contained).insert(version.clone(), !seen.older_than_known && same_store);
        }
        Ok(!wants.is_empty() || !plan.asks.is_empty())
    }

    /// An older store can have a line on a page whose file and record do not
    /// name it, so the net did not give that record.
    fn hear_of_homes(&mut self, view: &StoreView) {
        if !takes_in(&self.job)
            || planted_faults::fault!(
                "holon-file-sync::a-take-in-does-not-hear-of-the-file-of-a-page-that-lost-its-line",
                false,
                true
            )
        {
            return;
        }
        let homes = self.given.homes.lock().expect("no panic holds it");
        let new: Vec<_> = (other_pages(view, &Default::default()).iter())
            .filter(|page| {
                !self
                    .given
                    .records
                    .values()
                    .any(|r| r.page == **page && !r.only_refused())
            })
            .filter_map(|page| homes.get(page).cloned())
            .collect();
        drop(homes);
        if !new.is_empty() {
            let records = Arc::make_mut(&mut self.given.records);
            records.extend(new.into_iter().map(|r| (r.file.clone(), r)));
        }
        self.hear_of_slots(view);
    }

    /// A text that came off a page that lost its line since the start of the
    /// job tells an old text of this line from an edit.
    fn hear_of_slots(&mut self, view: &StoreView) {
        let slots = self.given.slots_of_pages.lock().expect("no panic holds it");
        let new: Vec<SlotRow> = (other_pages(view, &Default::default()).iter())
            .filter_map(|page| slots.get(page))
            .flat_map(|of_page| of_page.values())
            .filter(|row| {
                self.given
                    .holder_slots
                    .iter()
                    .all(|known| known.name != row.name)
            })
            .cloned()
            .collect();
        drop(slots);
        if planted_faults::fault!(
            "holon-file-sync::a-take-in-does-not-hear-of-the-slots-of-a-page-that-lost-its-line",
            new.is_empty(),
            true
        ) {
            return;
        }
        let mut rows = [&self.given.holder_slots[..], &new].concat();
        rows.sort_by_key(|row| row.came_off.0);
        self.given.holder_slots = rows.into();
    }

    /// The text that was taken in is older than the write of Holon that made
    /// the record, so the text of that write stays the last common one.
    fn keep_the_sync(&self, after: &mut After) {
        let own = self.own_record.as_ref().expect("Holon wrote the file");
        for change in &mut after.changes {
            let RecordChange::Record(next) = change else {
                continue;
            };
            if next.file != own.file || next.page != own.page {
                continue;
            }
            *next = planted_faults::fault!(
                "holon-file-sync::a-text-that-holon-wrote-over-is-the-next-last-sync",
                Arc::new(FileRecord {
                    refusal: next.refusal.clone(),
                    waits: next.waits.clone(),
                    owes: next.owes.clone(),
                    ..FileRecord::clone(own)
                }),
                next.clone()
            );
        }
    }

    async fn look(&mut self, file: &FileKey) -> DiskSeen {
        let disk = self.ports.files.read(file).await;
        if let DiskSeen::Text(shown) = &disk {
            self.end.reads.push((file.clone(), shown.clone()));
        }
        disk
    }

    /// The job decided on a text that it read before, and the second file of
    /// the page is gone now: there is nothing to refuse.
    fn second_file_went(&self, plan: &Plan) -> bool {
        let gone = planted_faults::fault!(
            "holon-file-sync::a-second-file-that-is-still-there-is-not-told",
            self.end.read_before.is_some() && matches!(self.end.seen, Some(DiskSeen::Gone(_))),
            true
        );
        matches!(self.job, Job::TakeIn(_))
            && self.own_record.as_ref().is_none_or(|r| r.only_refused())
            && matches!(&plan.marks.refusal, Some(r) if matches!(r.cause, Cause::SecondFile { .. }))
            && planted_faults::fault!(
                "holon-file-sync::a-second-file-that-went-before-its-take-in-is-told",
                gone,
                false
            )
    }

    /// The path does not show the text any more, no record holds it, and nobody
    /// knows when its page can be read again. A second file of the page goes
    /// with its words.
    fn new_text_of_damaged_page(
        &self,
        disk: &DiskSeen,
        view: &StoreView,
        plan: &Plan,
    ) -> Option<KeptCopy> {
        self.end.read_before.as_ref()?;
        let refusal = plan.marks.refusal.as_ref();
        if planted_faults::fault!(
            "holon-file-sync::a-second-file-of-a-damaged-page-that-goes-is-kept",
            refusal.is_some_and(|r| matches!(r.cause, Cause::SecondFile { .. })),
            false
        ) {
            return None;
        }
        let (Job::TakeIn(file), Some(shown)) = (&self.job, shown(disk)) else {
            return None;
        };
        let PageView::Damaged { .. } = view.pages.first()? else {
            return None;
        };
        let Names::Page(Some(page)) = names_of(self.ports.format, file, &shown.text) else {
            return None;
        };
        let known = |r: &Arc<FileRecord>| r.page == page && !r.only_refused();
        (!self.own_record.as_ref().is_some_and(known)).then(|| KeptCopy {
            why: None,
            beside: Some(file.clone()),
            page,
            text: shown.text.clone(),
            lost: Vec::new(),
        })
    }

    /// See [`JobEnd::texts_ended`]. Adds the kept copies that these texts need.
    fn texts_that_end(&self, disk: &DiskSeen, view: &StoreView, plan: &mut Plan) -> Vec<Shown> {
        let facts = self.facts(disk, self.given.record.as_deref(), view);
        let texts = &self.given.texts_answered;
        if !answer_ends_texts(&self.job, texts, &mut plan.copies, &facts) {
            return Vec::new();
        }
        texts.clone()
    }

    /// A copy got the page after the read, and the file went before its text
    /// was taken in. No file and no page has the words that the copy lacks.
    fn text_of_old_home(&self, disk: &DiskSeen, plan: &Plan) -> Option<KeptCopy> {
        self.end.read_before.as_ref()?;
        let (Job::TakeIn(file), Some(shown)) = (&self.job, shown(disk)) else {
            return None;
        };
        let refusal = plan.marks.refusal.as_ref()?;
        let Cause::SecondFile { home } = &refusal.cause else {
            return None;
        };
        let there = self
            .others
            .get(home)
            .and_then(|other| self::shown(&other.now));
        let lacks = |line: &str| there.is_none_or(|s| s.text.lines().all(|l| l != line));
        let is_news = planted_faults::fault!(
            "holon-file-sync::a-text-that-the-copy-with-its-page-shows-is-kept",
            shown.text.lines().any(lacks)
                && planted_faults::fault!(
                    "holon-file-sync::a-text-is-kept-though-its-copy-has-each-word-in-the-same-line",
                    !there.is_some_and(|s| self.has_each_word(file, &s.text, &shown.text)),
                    true
                ),
            true
        );
        let is_kept = planted_faults::fault!(
            "holon-file-sync::the-text-of-a-file-goes-when-a-copy-got-its-page",
            self.given.read_at_old_home && is_news,
            false
        );
        let Names::Page(Some(page)) = names_of(self.ports.format, file, &shown.text) else {
            return None;
        };
        is_kept.then(|| KeptCopy {
            why: None,
            beside: Some(file.clone()),
            page,
            text: shown.text.clone(),
            lost: Vec::new(),
        })
    }

    /// `copy` has each line of `text` with its words and values, and can have
    /// more.
    fn has_each_word(&self, file: &FileKey, copy: &str, text: &str) -> bool {
        let format = self.ports.format;
        let (Ok(copy), Ok(text)) = (format.parse(file, copy), format.parse(file, text)) else {
            return false;
        };
        let has = |line: &StoredBlock| {
            (copy.blocks.iter().filter(|b| b.block.id == line.block.id)).any(|b| {
                planted_faults::fault!(
                    "holon-file-sync::a-text-goes-when-its-copy-has-the-line-without-its-word",
                    crate::moves::has_all_of(b, line, &|name| format.is_layout(name)),
                    true
                )
            })
        };
        text.without_id.is_empty() && text.blocks.iter().all(has)
    }

    /// The path does not show the refused text any more, and the record of the
    /// refusal has only its hash. A second file of the page goes with its
    /// words.
    fn refused_text_that_went(
        &self,
        disk: &DiskSeen,
        cause: &Cause,
        saw: Option<TextHash>,
        needs: &Needs,
    ) -> Option<KeptCopy> {
        self.end.read_before.as_ref()?;
        let (Job::TakeIn(file), Some(shown)) = (&self.job, shown(disk)) else {
            return None;
        };
        if matches!(cause, Cause::SecondFile { .. }) || saw != Some(TextHash::of(&shown.text)) {
            return None;
        }
        let synced = self
            .own_record
            .as_ref()
            .and_then(|r| crate::decide::synced_text(r));
        let is_synced =
            |line: &str| (synced.as_ref()).is_some_and(|text| text.lines().any(|old| old == line));
        let is_kept = planted_faults::fault!(
            "holon-file-sync::a-text-that-was-read-goes-when-it-is-refused-after-its-file-went",
            (shown.text.lines()).any(|line| !line.trim().is_empty() && !is_synced(line)),
            false
        );
        is_kept.then(|| KeptCopy {
            why: None,
            beside: Some(file.clone()),
            page: needs.store.pages[0].clone(),
            text: shown.text.clone(),
            lost: Vec::new(),
        })
    }

    /// Another file shows each line of this text with the same words and
    /// values.
    fn other_file_shows_all(&self, disk: &DiskSeen, page: &PageId) -> bool {
        let (Job::TakeIn(own), Some(text)) = (&self.job, shown(disk)) else {
            return false;
        };
        let Ok(parsed) = self.ports.format.parse(own, &text.text) else {
            return false;
        };
        planted_faults::fault!(
            "holon-file-sync::the-words-of-a-file-that-went-beside-its-line-go-without-a-copy",
            parsed.without_id.is_empty()
                && self.others.iter().any(|(at, other)| {
                    let there = shown(&other.now)
                        .and_then(|now| self.ports.format.parse(at, &now.text).ok());
                    there.is_some_and(|there| {
                        there.blocks.iter().any(|b| b.block.id == *page)
                            && (parsed.blocks.iter().filter(|b| b.block.id != *page))
                                .all(|b| there.blocks.iter().any(|t| t.block == b.block))
                    })
                }),
            true
        )
    }

    /// The page of a text of a file that went, when the store does not have it
    /// as a page and another file shows it as a line. `true`: the take-in of
    /// that file can still bring the line. A file that cannot be read brings
    /// none, and one that waits itself can wait for this text.
    fn page_is_line_in_file(&self, disk: &DiskSeen, view: &StoreView) -> Option<(PageId, bool)> {
        let (Job::TakeIn(file), Some(DiskSeen::Gone(_)), Some(_), None, Some(PageView::Absent)) = (
            &self.job,
            &self.end.seen,
            &self.end.read_before,
            &self.own_record,
            view.pages.first(),
        ) else {
            return None;
        };
        let Names::Page(Some(page)) = names_of(self.ports.format, file, &shown(disk)?.text) else {
            return None;
        };
        let line = page.clone();
        let is_line = matches!(
            view.lines.get(&line),
            Some(LineNow::Here(_) | LineNow::Elsewhere { .. })
        );
        let comes = |(at, other): (&FileKey, &Other)| match shown(&other.now) {
            Some(now) => {
                let shows = match self.ports.format.parse(at, &now.text) {
                    Ok(parsed) => {
                        parsed.page.as_ref() != Some(&page)
                            && parsed.blocks.iter().any(|b| b.block.id == line)
                    }
                    Err(_) => self.ports.format.ids_in(&now.text).contains(&line),
                };
                let is_decided = other.record.as_ref().is_some_and(|record| {
                    // With an open save `record` is the one before it.
                    let is_synced = known_text(&record.base).is_some_and(|base| *base == *now.text)
                        && planted_faults::fault!(
                            "holon-file-sync::a-file-with-an-open-save-is-decided",
                            !self.given.unsaved.contains_key(at),
                            true
                        );
                    let waits = planted_faults::fault!(
                        "holon-file-sync::a-text-that-was-read-waits-for-a-file-that-waits",
                        matches!(record.lines.get(&line), Some(LineMark::Waits { .. })),
                        false
                    );
                    is_synced
                        || waits
                        || (record.refusal.as_ref())
                            .is_some_and(|r| r.saw.is_none_or(|saw| saw == TextHash::of(&now.text)))
                });
                shows.then_some(!is_decided)
            }
            None => (!matches!(other.now, DiskSeen::Gone(_))
                && (self.given.holders.get(&line))
                    .is_some_and(|rows| rows.contains(&Row::OnDisk(at.clone()))))
            .then_some(false),
        };
        let comes = self.others.iter().filter_map(comes).reduce(|a, b| a || b)?;
        // The text can have a word for a line of the store, so it only waits.
        let waits = comes
            && planted_faults::fault!(
                "holon-file-sync::a-text-of-a-file-that-went-makes-a-page-of-a-line-of-the-store",
                true,
                false
            );
        (!is_line || waits).then_some((page, comes))
    }

    /// The file that the job is about, and its path.
    async fn read_own(
        &mut self,
        record: &Option<Arc<FileRecord>>,
    ) -> Result<(DiskSeen, Option<FileKey>), Reason> {
        Ok(match &self.job.clone() {
            Job::TakeIn(file) => {
                let now = self.look(file).await;
                // `seen` is what the last try of this job found there.
                if planted_faults::fault!(
                    "holon-file-sync::a-file-that-came-back-while-its-take-in-read-it-is-no-news",
                    matches!(self.end.seen, Some(DiskSeen::Gone(_))) && shown(&now).is_some(),
                    false
                ) {
                    self.given.came_back = true;
                }
                let before = self.text_read_before(file, &now);
                self.end.read_before = before
                    .as_ref()
                    .and_then(shown)
                    .map(|s| TextHash::of(&s.text));
                self.end.seen = Some(now.clone());
                (before.unwrap_or(now), Some(file.clone()))
            }
            Job::Answer(Asked::File(file), _) => (self.look(file).await, Some(file.clone())),
            Job::TakeSlot(slot) => (self.ports.files.read_slot(slot).await, None),
            Job::WriteOut(page) | Job::PageLost(page) | Job::Answer(Asked::Page(page), _) => {
                let path = match (record, &self.job, &self.given.no_file) {
                    (Some(r), ..) => Some(r.file.clone()),
                    (None, Job::PageLost(_), Some(row)) => match &row.why {
                        WhyNoFile::Going { at } => Some(at.clone()),
                        // Another file can have the page: a free path decides
                        // nothing.
                        WhyNoFile::Replaced { at, .. } => (self.given.where_is.as_ref())
                            .is_some_and(WhereIs::is_gone_for_sure)
                            .then(|| at.clone()),
                        WhyNoFile::GoneWithNews => None,
                    },
                    _ => self.page_path(&page.clone()).await?,
                };
                match &path {
                    Some(file) => (self.look(file).await, path),
                    // `decide` refuses or waits for such a page without a look
                    // at the disk.
                    None => (
                        DiskSeen::Unreadable(Reason("the page has no path".to_string())),
                        None,
                    ),
                }
            }
        })
    }

    /// The text to take in first, when `now` is no text of its page.
    fn text_read_before(&self, file: &FileKey, now: &DiskSeen) -> Option<DiskSeen> {
        let before = self.given.read_before.as_ref()?;
        let page_of = |text: &str| match names_of(self.ports.format, file, text) {
            Names::Page(named) => Ok(named),
            Names::Damaged(damage) => Err(damage),
        };
        // The net knows the page of a text that does not tell it.
        let page = match page_of(&before.text) {
            Ok(page) if !self.given.read_is_cut => page,
            _ => self.given.look_named.clone(),
        };
        let other = match now {
            DiskSeen::Gone(_) => true,
            DiskSeen::Text(now) | DiskSeen::CutInLetter(now) => {
                let written = self
                    .own_record
                    .as_deref()
                    .and_then(FileRecord::written_by_holon);
                self.given.read_is_over
                    && (written == Some(now.stamp)
                        || planted_faults::fault!(
                            "holon-file-sync::a-text-that-was-read-is-not-taken-in-beside-an-older-one",
                            !now.ends(before),
                            false
                        ))
                    || page_of(&now.text).is_ok_and(|named| {
                        named != page && !before.is_first_part_of(now)
                            || page.is_none() && now.text != before.text
                    })
            }
            DiskSeen::Unreadable(_) | DiskSeen::FolderNotPresent => false,
        };
        other.then(|| match self.given.read_is_cut {
            true => DiskSeen::CutInLetter(before.clone()),
            false => DiskSeen::Text(before.clone()),
        })
    }

    fn file_went(&self) -> bool {
        self.end.read_before.is_some() && matches!(self.end.seen, Some(DiskSeen::Gone(_)))
    }

    /// No program completes the letter of a cut text that is not at its path.
    fn cut_that_went(&self) -> Option<(Stamp, TextHash)> {
        let hash = self.end.read_before.filter(|_| self.given.read_is_cut)?;
        Some((self.given.read_before.as_ref()?.stamp, hash))
    }

    /// The row of the slot is saved before the exchange, so only the file in
    /// the slot is a proof.
    async fn took_off(&self, disk: &DiskSeen, record: Option<&FileRecord>) -> TookOff {
        let Some(open) = record.and_then(|r| r.open_write.as_ref()) else {
            return TookOff::No;
        };
        let expect = match (&self.job, disk, &open.change) {
            (
                Job::TakeIn(_) | Job::Answer(Asked::File(_), _),
                DiskSeen::Text(shown) | DiskSeen::CutInLetter(shown),
                FileChange::Exchange { expect, text, .. },
            ) if shown.stamp != expect.stamp && shown.text != *text => expect,
            // The write makes the file again only with this proof.
            (
                Job::WriteOut(_),
                DiskSeen::Gone(_),
                FileChange::Exchange { expect, .. } | FileChange::Remove { expect, .. },
            ) => expect,
            _ => return TookOff::No,
        };
        // A removal wants only the file that it knows, so a newer save of it is
        // another one.
        let removes = matches!(open.change, FileChange::Remove { .. });
        let looked = planted_faults::fault!(
            "holon-file-sync::an-old-text-over-an-open-write-is-decided-without-a-look-at-the-slot",
            self.ports.files.look_at_slot(&open.slot).await,
            SlotSeen::Empty
        );
        planted_faults::fault!(
            "holon-file-sync::the-row-of-a-slot-proves-that-the-write-landed",
            match looked {
                SlotSeen::Stamp(s) | SlotSeen::SecondName(s)
                    if s.inode == expect.stamp.inode && (!removes || s == expect.stamp) =>
                {
                    TookOff::Yes
                }
                SlotSeen::Empty => TookOff::No,
                // A disk without an exchange can put a copy into the slot, and
                // a stop can leave the new text there.
                SlotSeen::Stamp(_) | SlotSeen::SecondName(_) | SlotSeen::Unreadable(_) => {
                    // The take-in of the slot brings another text.
                    let is_news = removes
                        && planted_faults::fault!(
                            "holon-file-sync::a-new-text-in-a-slot-puts-the-old-one-back",
                            matches!(
                                self.ports.files.read_slot(&open.slot).await,
                                DiskSeen::Text(saved) if saved.text != expect.text
                            ),
                            false
                        );
                    if is_news {
                        TookOff::Yes
                    } else {
                        TookOff::NotKnown
                    }
                }
            },
            if self.given.slots.iter().any(|row| row.name == open.slot) {
                TookOff::Yes
            } else {
                TookOff::No
            }
        )
    }

    /// The disk made no file at the path of this record, so the file of the
    /// page goes where its titles are now.
    /// shortcut: titles that give no path keep the old record and its notice.
    async fn leave_refused_path(&mut self) -> Result<(), Reason> {
        let (Job::WriteOut(page), Some(record)) = (self.job.clone(), self.given.record.clone())
        else {
            return Ok(());
        };
        if !record.no_file_came() {
            return Ok(());
        }
        let path = self.page_path(&page).await?;
        if planted_faults::fault!(
            "holon-file-sync::a-page-that-the-disk-refused-keeps-the-path-of-its-old-titles",
            path.is_some_and(|path| path != record.file),
            false
        ) {
            self.left_path = Some(RecordChange::End {
                file: record.file.clone(),
                page: record.page.clone(),
            });
            self.given.record = None;
            self.own_record = None;
        }
        Ok(())
    }

    /// The path of a page without a record, from its titles.
    async fn page_path(&mut self, page: &PageId) -> Result<Option<FileKey>, Reason> {
        let wants = Wants {
            pages: vec![page.clone()],
            ..Wants::default()
        };
        let view = self.ports.store.view(&wants).await.map_err(unknown)?;
        self.saw(page, &view);
        let Some(PageView::Loaded { above, blocks, .. }) = view.pages.first() else {
            return Ok(None);
        };
        // ALLOW(ok): `decide` refuses the page with the reason of an error
        Ok(path_of_page(
            self.ports.format,
            folder_beside(&self.given, &view, self.ports.format).as_deref(),
            above,
            blocks,
        )
        .ok())
    }

    /// `page`, or the next id for this file while a page elsewhere has the id:
    /// a renamed page keeps its own. The page at the path itself has no file
    /// yet, as the one of the folder `a/b` before `a/b.org` came.
    async fn page_of_new_file(&self, file: &FileKey, mut page: PageId) -> Result<PageId, Reason> {
        while let Some(at) = self.stands_at(&page).await? {
            let has_file = (self.given.homes.lock().expect("no panic holds it"))
                .get(&page)
                .is_some_and(|home| home.file != *file);
            let is_here = same_folder(self.ports.format, &at.gives.folder, without_ending(file));
            if planted_faults::fault!(
                "holon-file-sync::a-new-file-gets-the-page-that-went-to-another-path",
                !has_file && is_here,
                true
            ) {
                break;
            }
            page = lines::page_after(file, &page);
        }
        Ok(page)
    }

    /// The page of the folder of the file, and those that are missing above it.
    async fn page_of_folder(&mut self, page: &PageId) -> Result<FolderPage, Reason> {
        let file = match self.job.clone() {
            Job::TakeIn(file) | Job::Answer(Asked::File(file), _) => file,
            // The page goes to no folder.
            _ => {
                let mut found = FolderPage::root();
                found.left = self.left(page, &found).await?;
                return Ok(found);
            }
        };
        let mut missing = Vec::new();
        let mut folder = folder_of(file.as_str());
        let mut found = loop {
            if folder.is_empty() {
                break FolderPage::root();
            }
            match self.find_folder(folder, page).await? {
                Ok(found) => break found,
                Err(page) => missing.push(page),
            }
            folder = folder_of(folder);
        };
        for page in missing.into_iter().rev() {
            found.push(page, self.ports.format)?;
        }
        found.left = self.left(page, &found).await?;
        Ok(found)
    }

    /// See [`FolderPage::left`].
    async fn left(
        &self,
        page: &PageId,
        to: &FolderPage,
    ) -> Result<Vec<(Vec<StoredBlock>, Vec<PageBelow>)>, Reason> {
        let keeps = to.creates.first().map_or(&to.place, |first| &first.place);
        let mut left = Vec::new();
        let mut up = self.stands_at(page).await?.and_then(|at| at.up);
        while let Some(above) = up {
            let at = self.stands_at(&above).await?;
            let at =
                at.ok_or_else(|| Reason(format!("the page {above} went since it was read")))?;
            let has_file =
                (self.given.homes.lock().expect("no panic holds it")).contains_key(&above);
            if has_file
                || keeps.parent == above
                || !stands_for(self.ports.format, &at.gives.folder, &at.blocks)
            {
                break;
            }
            up = at.up.filter(|_| at.below.len() == 1);
            left.push((at.blocks, at.below));
        }
        Ok(left)
    }

    /// `Err`: no page stands for this folder, and this one has to be made.
    /// `goes` is the page that comes below it.
    async fn find_folder(
        &mut self,
        folder: &str,
        goes: &PageId,
    ) -> Result<Result<FolderPage, StoredBlock>, Reason> {
        let format = self.ports.format;
        let file = file_of_folder(format, folder);
        // Its record can still be the one from before its file went into the
        // folder.
        let is_other = |page: &PageId| {
            planted_faults::fault!(
                "holon-file-sync::a-page-stands-for-the-folder-that-it-goes-into",
                page != goes,
                true
            )
        };
        let home = {
            let homes = self.given.homes.lock().expect("no panic holds it");
            let key = format.collision_key(&file);
            (homes.values())
                .find(|r| !r.only_refused() && format.collision_key(&r.file) == key)
                .filter(|r| is_other(&r.page))
                .cloned()
        };
        let is_lost = match &home {
            None => false,
            Some(record) => match self.stands_at(&record.page).await? {
                Some(at) => return Ok(Ok(at.gives)),
                None => planted_faults::fault!(
                    "holon-file-sync::the-folder-of-a-page-that-the-store-lost-gets-a-second-page",
                    planted_faults::fault!(
                        "holon-file-sync::a-page-that-holon-deleted-comes-back-with-its-folder",
                        self.store_is_older_than(record).await?,
                        true
                    ),
                    false
                ),
            },
        };
        // Its own take-in finds the page then, and brings the lines.
        let text = match &home {
            Some(_) if !is_lost => None,
            _ => planted_faults::fault!(
                "holon-file-sync::the-text-of-the-file-of-a-folder-names-no-page",
                shown(&self.look(&file).await).map(|s| s.text.clone()),
                None
            ),
        };
        let named = text.as_ref().and_then(|text| {
            // ALLOW(ok): its take-in refuses this text; the folder needs a page
            // all the same
            let parsed = format.parse(&file, text).ok()?;
            let known = home.as_ref().map(|record| record.page.clone());
            Some((parsed.page.or(known)).unwrap_or_else(|| lines::page_of_file(&file)))
        });
        if let Some(page) = &named
            && let Some(at) = self.stands_at(page).await?
        {
            return Ok(Ok(at.gives));
        }
        if let (Some(page), Some(text)) = (named, text) {
            return bare_page(format, &file, &text, page).map(Err);
        }
        let mut free = None;
        let id = lines::page_of_file(&file);
        let ids = [id.clone(), lines::page_after(&file, &id)];
        for id in ids {
            match self.stands_at(&id).await? {
                Some(at) if is_other(&id) && same_folder(format, &at.gives.folder, folder) => {
                    return Ok(Ok(at.gives));
                }
                Some(_) => {}
                None => {
                    free.get_or_insert(id);
                }
            }
        }
        let id =
            free.ok_or_else(|| Reason(format!("both ids of the folder {folder} are taken")))?;
        empty_page(format, &file, id).map(Err)
    }

    /// The store does not have the last sync of this file, so a page that it
    /// lacks need not be deleted.
    async fn store_is_older_than(&self, record: &FileRecord) -> Result<bool, Reason> {
        let wants = Wants {
            known: record.store.clone(),
            ..Wants::default()
        };
        let view = self.ports.store.view(&wants).await.map_err(unknown)?;
        Ok(view.older_than_known)
    }

    /// `None`: the store does not have the page.
    async fn stands_at(&self, page: &PageId) -> Result<Option<Stands>, Reason> {
        let wants = Wants {
            pages: vec![page.clone()],
            ..Wants::default()
        };
        let mut view = self.ports.store.view(&wants).await.map_err(unknown)?;
        match view.pages.swap_remove(0) {
            PageView::Absent => Ok(None),
            PageView::Loaded {
                doc: StoreDoc::Global,
                mut above,
                blocks,
                below,
                ..
            } => {
                let up = above
                    .iter()
                    .rev()
                    .find(|b| b.is_page())
                    .map(|b| b.id.clone());
                above.push(blocks[0].block.clone());
                let homes = self.given.homes.lock().expect("no panic holds it");
                let folder = folder_below(self.ports.format, &above, &homes);
                let gives = FolderPage {
                    place: last_below(page, &blocks, &below),
                    creates: Vec::new(),
                    left: Vec::new(),
                    folder: folder.ok_or_else(|| Reason(format!("{page} gives no folder")))?,
                };
                Ok(Some(Stands {
                    gives,
                    up,
                    blocks,
                    below,
                }))
            }
            // shortcut: a page below a shared page needs a change of two
            // documents, so its file stays in the folder and it has no parent.
            PageView::Loaded { blocks, below, .. } => Ok(Some(Stands {
                gives: FolderPage::root(),
                up: None,
                blocks,
                below,
            })),
            _ => Err(Reason(format!(
                "the page {page} of the folder cannot be read now"
            ))),
        }
    }

    /// No record and no row knows the page that the text names: the file at the
    /// path of the page is its file when it names the page too, so this one is
    /// a copy. `view` is the one of the decision: a look of its own could show
    /// a page that Holon deletes before the decision.
    async fn find_unrecorded_home(&mut self, disk: &DiskSeen, page: &PageId, view: &StoreView) {
        let (Job::TakeIn(file), Some(text)) = (&self.job, shown(disk)) else {
            return;
        };
        let known = self.given.record.as_ref().is_some_and(|r| r.page == *page);
        if known || self.given.home.is_some() || self.given.no_file.is_some() {
            return;
        }
        let named = Names::Page(Some(page.clone()));
        if names_of(self.ports.format, file, &text.text) != named {
            return;
        }
        let Some(PageView::Loaded { above, blocks, .. }) = view.pages.first() else {
            return;
        };
        // ALLOW(ok): `decide` refuses the page with the reason of an error
        let path = path_of_page(
            self.ports.format,
            folder_beside(&self.given, view, self.ports.format).as_deref(),
            above,
            blocks,
        )
        .ok();
        let Some(path) = path.filter(|path| path != file) else {
            return;
        };
        let now = self.ports.files.read(&path).await;
        let names_it = shown(&now)
            .is_some_and(|other| names_of(self.ports.format, &path, &other.text) == named);
        if planted_faults::fault!(
            "holon-file-sync::a-copy-gets-the-page-whose-record-is-lost",
            names_it,
            false
        ) {
            self.given.home = Some(Home {
                file: path,
                record: None,
            });
        }
    }

    fn facts<'a>(
        &'a self,
        disk: &'a DiskSeen,
        record: Option<&'a FileRecord>,
        view: &'a StoreView,
    ) -> Facts<'a> {
        Facts {
            disk,
            slot: self.given.slot.as_ref(),
            slots: &self.given.slots,
            page_saved: self.given.page_saved,
            removed: &self.given.removed,
            stood: &self.given.stood,
            record,
            no_file: self.given.no_file.as_ref(),
            unread_pages: &self.given.unread_pages,
            silent: &self.given.silent,
            replaces: None,
            older_than: None,
            unwanted: &self.given.unwanted,
            without_file: &self.given.without_file,
            home: self.given.home.as_ref(),
            folder: self.folder.as_deref(),
            only_a_folder: self.only_a_folder,
            folder_page: self.folder_page.as_ref(),
            alone: self.given.alone,
            where_is: self.given.where_is.as_ref(),
            look_named: self.given.look_named.as_ref(),
            holders: &self.given.holders,
            unsaved: &self.given.unsaved,
            records: &self.given.records,
            holder_slots: &self.given.holder_slots,
            other_files: &self.given.other_files,
            in_unread_slot: self.given.in_unread_slot,
            may_be_in: self.given.may_be_in.as_ref(),
            path_owner: self.given.path_owner.as_ref(),
            waited: self.given.waited,
            hidden: &self.hidden,
            proven: &self.proven,
            contained: &self.contained,
            written: &self.written,
            brought: &self.brought,
            gone_together: self.given.gone_together.as_ref(),
            now: self.given.now.wall,
            view,
            line_of: None,
            others: &self.others,
            text_went: self.end.read_before.is_some(),
            file_went: self.file_went(),
            notes: &self.given.notes,
            phase: self.given.phase,
            begun: &self.begun,
            cut_before: planted_faults::fault!(
                "holon-file-sync::a-cut-text-that-went-waits-for-its-letter",
                self.cut_that_went(),
                None
            )
            .or(self.given.cut_before),
            tail_before: self.given.tail_before,
            took_off: self.took_off,
            first_look: self.given.first_look,
            came_back: self.given.came_back,
            came_after_it: self.given.came_after_it,
            stood_beside: self.given.stood_beside,
            joined: self.given.joined,
            format: self.ports.format,
            merge: self.ports.merge,
            name_refused: self.name_refused.as_ref(),
        }
    }

    async fn keep(&mut self, copies: &[KeptCopy]) -> Result<(), Reason> {
        for copy in copies {
            if self.kept.contains(copy) {
                continue;
            }
            self.go_on()?;
            let saved = self.given.now.wall;
            let row = KeptRow {
                why: copy.why.clone(),
                at: self.ports.files.keep(copy, saved).await?,
                lost: planted_faults::fault!(
                    "holon-file-sync::a-kept-copy-does-not-name-the-values-that-it-lacks",
                    copy.lost.clone(),
                    Vec::new()
                ),
                may_be_in: (self.given.may_be_in.clone()).map(|place| (copy.page.clone(), place)),
                saved,
                dismissed: false,
            };
            (self.given.begun.lock().expect("no panic holds it").kept).push(row.at.clone());
            self.end.kept.push(row.clone());
            self.kept.push(copy.clone());
            self.go_on()?;
            let told = planted_faults::fault!(
                "holon-file-sync::the-row-of-a-kept-copy-is-not-saved",
                vec![RecordChange::Kept(row)],
                Vec::new()
            );
            let saved = self.ports.records.save(&told).await;
            saved.map_err(|error| error.0)?;
        }
        Ok(())
    }

    /// Before the store changes: a crash after it must not find a record
    /// whose base hides the new text, and must find the values of a deleted
    /// line and those that a kept copy lacks. Without the marks of `forget` it
    /// would leave files that say that the user deleted the line, or still has
    /// it.
    async fn mark(&mut self, disk: &DiskSeen, marks: &Marks) -> Result<(), Reason> {
        let takes_over = marks.takes_over.as_ref();
        let old_title = planted_faults::fault!(
            "holon-file-sync::a-stop-after-the-store-change-forgets-the-old-title",
            marks.old_title.as_ref(),
            None
        );
        let mark = self.mark_rows(disk, takes_over, old_title);
        // With the mark this file can be the side that deleted them, and a job
        // that hangs tells nothing at its end.
        let tells_gone = planted_faults::fault!(
            "holon-file-sync::a-take-in-that-stops-forgets-what-holon-deleted-before-it",
            mark.is_some(),
            false
        );
        let gone: Vec<Hidden> = (marks.gone_in_holon.iter())
            .filter(|_| tells_gone)
            .filter(|line| !self.saved_hidden.iter().any(|row| row.line == **line))
            .map(|line| Hidden {
                line: line.clone(),
                fields: Vec::new(),
                moved_off: Vec::new(),
                back: false,
                at: self.given.now.wall,
            })
            .collect();
        let rows = marks.hidden.iter();
        let hidden: Vec<Hidden> = rows
            .filter(|row| {
                planted_faults::fault!(
                    "holon-file-sync::the-values-of-a-deleted-line-are-never-saved",
                    !self.saved_hidden.contains(row),
                    false
                )
            })
            .cloned()
            .chain(gone)
            .collect();
        let forget = marks.forget.iter();
        let forget: Vec<OtherMarks> = forget
            .filter(|r| !self.end.forgot.contains(r))
            .cloned()
            .collect();
        let forget_rows = marks.forget_rows.iter();
        let forget_rows: Vec<NoFile> = forget_rows
            .filter(|row| !self.end.forgot_rows.contains(row))
            .cloned()
            .collect();
        let nothing = hidden.is_empty() && forget.is_empty() && forget_rows.is_empty();
        if mark.is_none() && nothing {
            return Ok(());
        }
        let (text, marks) = mark.unzip();
        let mut changes: Vec<RecordChange> = marks.unwrap_or_default();
        changes.extend(hidden.iter().cloned().map(RecordChange::Hidden));
        changes.extend(forget.iter().map(|other| {
            planted_faults::fault!(
                "holon-file-sync::a-job-saves-the-old-record-of-another-file-with-its-marks",
                RecordChange::OtherMarks(other.clone()),
                {
                    let mut old = FileRecord::clone(&self.given.records[&other.file]);
                    old.learn(other);
                    RecordChange::Record(Arc::new(old))
                }
            )
        }));
        changes.extend(forget_rows.iter().cloned().map(RecordChange::NoFile));
        self.go_on()?;
        // Also after a save that failed: it can be on the disk.
        (self.end.take_back).extend(forget.iter().map(|r| (r.file.clone(), r.page.clone())));
        (self.end.take_back_rows).extend(forget_rows.iter().map(|r| r.page.clone()));
        match self.ports.records.save(&changes).await {
            Ok(()) => {
                self.end.marked = text.or(self.end.marked);
                if let Some(title) = old_title {
                    self.marked_title = Some(title.clone());
                }
                let newer = |old: &Hidden| hidden.iter().any(|h| h.line == old.line);
                self.saved_hidden.retain(|old| !newer(old));
                let mut begun = self.given.begun.lock().expect("no panic holds it");
                begun.hidden.retain(|old| !newer(old));
                begun.hidden.extend(hidden.iter().cloned());
                drop(begun);
                self.saved_hidden.extend(hidden);
                let marked = |old: &OtherMarks| {
                    let same = |r: &OtherMarks| {
                        r.file == old.file && r.first_at.is_some() == old.first_at.is_some()
                    };
                    forget.iter().any(same)
                };
                self.end.forgot.retain(|old| !marked(old));
                self.end.forgot.extend(forget);
                let marked = |old: &NoFile| forget_rows.iter().any(|r| r.page == old.page);
                self.end.forgot_rows.retain(|old| !marked(old));
                self.end.forgot_rows.extend(forget_rows);
                Ok(())
            }
            Err(_)
                if self.given.record.is_none()
                    && takes_over.is_none()
                    && hidden.is_empty()
                    && forget.is_empty()
                    && forget_rows.is_empty()
                    && planted_faults::fault!(
                        "holon-file-sync::f41-a-new-file-is-taken-in-before-its-mark-is-saved-while-records-cannot-be-saved",
                        false,
                        true
                    ) =>
            {
                Ok(())
            }
            Err(error) => Err(error.0),
        }
    }

    /// `takes_over`: the file whose base the new record takes. Its record is
    /// the one that a crash leaves.
    fn mark_rows(
        &self,
        disk: &DiskSeen,
        takes_over: Option<&FileKey>,
        old_title: Option<&String>,
    ) -> Option<(TakenText, Vec<RecordChange>)> {
        // The page goes, and no record is left whose base could hide a text.
        if matches!(self.job, Job::PageLost(_) | Job::Answer(Asked::Page(_), _)) {
            return None;
        }
        // The mark guards the base of a record. The one at the path of the slot
        // can be of another page.
        if matches!(self.job, Job::TakeSlot(_))
            && planted_faults::fault!(
                "holon-file-sync::the-text-of-a-removed-file-marks-the-file-of-another-page",
                self.given.record.is_none(),
                false
            )
        {
            return None;
        }
        let text = text_hash(disk).expect("only a text changes the store");
        let text = TakenText::Known(text).over(self.end.marked);
        let title_saved = old_title.is_none() || old_title == self.marked_title.as_ref();
        if self.end.marked == Some(text) && title_saved
            || planted_faults::fault!(
                "holon-file-sync::f28-the-mark-is-being-taken-in-is-not-saved",
                false,
                true
            )
        {
            return None;
        }
        let file = match &self.job {
            Job::TakeIn(file) | Job::Answer(Asked::File(file), _) => file.clone(),
            Job::TakeSlot(_) => match &self.given.record {
                Some(record) => record.file.clone(),
                None => self
                    .given
                    .slot
                    .as_ref()
                    .expect("the net gives the row of the slot it takes in")
                    .file
                    .clone(),
            },
            other => unreachable!("{other:?} does not change the store"),
        };
        let mut marks = vec![RecordChange::Mark {
            file,
            text,
            old_title: old_title.cloned(),
        }];
        if let Some(home) = &self.given.home
            && takes_over == Some(&home.file)
        {
            let before = home.record.as_ref().and_then(|r| r.being_taken_in);
            marks.push(RecordChange::Mark {
                file: home.file.clone(),
                text: text.over(before),
                old_title: old_title.cloned(),
            });
        }
        Some((text, marks))
    }

    /// An answer of the user ends without an effect only when the user saw
    /// other texts than those of now.
    async fn without_act(
        &self,
        plan: Plan,
        disk: &DiskSeen,
        view: &StoreView,
    ) -> Result<After, Reason> {
        let facts = self.facts(disk, self.given.record.as_deref(), view);
        let after = conclude(&self.job, plan, ActEnd::Nothing, &facts);
        if let Job::Answer(_, answer) = &self.job
            && after == After::default()
            && !answer_is_late(answer, &facts)
        {
            return Err(Reason("the answer cannot be carried out now".to_string()));
        }
        Ok(after)
    }

    async fn owe_removal(
        &self,
        plan: Plan,
        disk: &DiskSeen,
        view: &StoreView,
    ) -> Result<After, Reason> {
        let record = self.given.record.as_deref();
        let file = &record.expect("the deleted page had a file").file;
        let slot = self.ports.files.free_slot(file).await;
        let slot = slot.map_err(|(Failure::Now(r) | Failure::Never(r))| r)?;
        let facts = self.facts(disk, record, view);
        Ok(conclude(&self.job, plan, ActEnd::Slot(slot), &facts))
    }

    /// `conclude` reads the version of a view that was read after `Done`.
    async fn applied(
        &mut self,
        plan: Plan,
        applied: Result<Applied, EndNotKnown>,
        disk: &DiskSeen,
        needs: &Needs,
        view: &StoreView,
    ) -> Result<After, Reason> {
        if !matches!(applied, Ok(Applied::Stale(_) | Applied::Never(_))) {
            self.changed = Some(plan.marks.clone());
        }
        if let (Job::TakeSlot(_), Ok(Applied::Never(_))) = (&self.job, &applied) {
            let plan = refused_slot(&self.facts(disk, self.given.record.as_deref(), view));
            self.keep(&plan.copies).await?;
            let facts = self.facts(disk, self.given.record.as_deref(), view);
            return Ok(conclude(&self.job, plan, ActEnd::Nothing, &facts));
        }
        if let (
            Job::PageLost(page) | Job::Answer(Asked::Page(page), _),
            Ok(Applied::Never(refusal)),
        ) = (&self.job, &applied)
        {
            if let StoreRefusal::SharedPage { top, .. } = refusal
                && planted_faults::fault!(
                    "holon-file-sync::a-shared-page-without-a-file-is-tried-for-ever",
                    true,
                    false
                )
            {
                let facts = self.facts(disk, self.given.record.as_deref(), view);
                let plan = gets_its_file_again(&facts);
                return Ok(After {
                    stays_shared: Some(top.clone()),
                    ..conclude(&self.job, plan, ActEnd::Nothing, &facts)
                });
            }
            return Err(Reason(format!("the page {page} cannot go: {refusal}")));
        }
        if let Ok(Applied::Never(refusal)) = &applied {
            let cause = Cause::NoPage(Reason(refusal.to_string()));
            let saw = shown(disk).map(|s| TextHash::of(&s.text));
            let copy = self.refused_text_that_went(disk, &cause, saw, needs);
            self.keep(copy.as_slice()).await?;
        }
        if let Ok(Applied::Done(_)) = &applied {
            let begun = self.given.begun.lock().expect("no panic holds it").clone();
            self.begun.landed = true;
            self.begun.brings_back = begun.brings_back;
            self.begun.made = begun.made;
            self.begun.old_title = begun.old_title;
            self.begun.home = planted_faults::fault!(
                "holon-file-sync::a-take-in-that-hangs-after-its-store-change-marks-only-the-new-name",
                begun.home,
                None
            );
            // The record of this job is not saved yet.
            self.begun.deleted = planted_faults::fault!(
                "holon-file-sync::a-landed-deletion-is-not-told-to-the-jobs-beside-it",
                begun.deleted,
                std::mem::take(&mut self.begun.deleted)
            );
            self.begun.written = planted_faults::fault!(
                "holon-file-sync::a-landed-text-is-not-told-to-the-jobs-beside-it",
                begun.written,
                std::mem::take(&mut self.begun.written)
            );
            self.begun.brought = begun.brought;
            self.beside(&needs.store.pages[0], disk);
        }
        let in_doubt = match &applied {
            // Until the end of this function: without its record it is not
            // known.
            Ok(Applied::Done(_)) => true,
            Ok(_) => false,
            Err(_) => {
                matches!(plan.act, Act::Store(_))
                    && plan.copies.iter().all(|c| self.kept.contains(c))
                    && (plan.marks.hidden.iter()).all(|h| self.saved_hidden.contains(h))
            }
        };
        self.end.apply_in_doubt = text_hash(disk).filter(|_| in_doubt);
        let applied = applied.map_err(unknown)?;
        let later;
        let view = match &applied {
            Applied::Done(_) => {
                later = self.ports.store.view(&needs.store).await.map_err(unknown)?;
                self.saw(&needs.store.pages[0], &later);
                &later
            }
            _ => view,
        };
        self.end.apply_in_doubt = None;
        let facts = self.facts(disk, self.given.record.as_deref(), view);
        Ok(conclude(
            &self.job,
            plan,
            ActEnd::Store(Ok(applied)),
            &facts,
        ))
    }

    /// The store reads, decides and applies in one piece. A plan that needs a
    /// copy that is not kept yet, or a line that the view lacks, gives no
    /// change: the copy is saved, or the needs grow, then the next call.
    /// `None`: the file changed while the store decided.
    async fn under_lock(
        &mut self,
        disk: DiskSeen,
        mut needs: Needs,
    ) -> Result<Option<After>, Reason> {
        for _ in 0..STALE_TRIES {
            let decided: Arc<Mutex<Option<Locked>>> = Arc::default();
            let decide_now: DecideUnderLock = {
                let job = self.job.clone();
                let disk = disk.clone();
                let given = self.given.clone();
                let kept = self.kept.clone();
                let forgot = self.end.forgot.clone();
                let forgot_rows = self.end.forgot_rows.clone();
                let rows = self.saved_hidden.clone();
                let took_off = self.took_off;
                let text_went = self.end.read_before.is_some();
                let file_went = self.file_went();
                let others = self.others.clone();
                let begun = self.begun.clone();
                let proven = self.proven.clone();
                let contained = self.contained.clone();
                let pages = needs.store.pages.clone();
                let decided = decided.clone();
                let looked = self.looked.clone();
                let folder_page = self.folder_page.clone();
                let (format, merge) = (self.ports.format, self.ports.merge);
                Box::new(move |view: &StoreView| {
                    let written = written_beside(&given);
                    let brought = brought_beside(&given, &disk);
                    let hidden = hidden_beside(&given, view);
                    let folder = folder_beside(&given, view, format);
                    let facts = Facts {
                        disk: &disk,
                        slot: given.slot.as_ref(),
                        slots: &given.slots,
                        page_saved: given.page_saved,
                        removed: &given.removed,
                        stood: &given.stood,
                        record: given.record.as_deref(),
                        no_file: given.no_file.as_ref(),
                        unread_pages: &given.unread_pages,
                        silent: &given.silent,
                        replaces: None,
                        older_than: None,
                        unwanted: &given.unwanted,
                        without_file: &given.without_file,
                        home: given.home.as_ref(),
                        folder: folder.as_deref(),
                        only_a_folder: only_a_folder(&given, view, format),
                        folder_page: folder_page.as_ref(),
                        alone: given.alone,
                        where_is: given.where_is.as_ref(),
                        look_named: given.look_named.as_ref(),
                        holders: &given.holders,
                        unsaved: &given.unsaved,
                        records: &given.records,
                        holder_slots: &given.holder_slots,
                        other_files: &given.other_files,
                        in_unread_slot: given.in_unread_slot,
                        may_be_in: given.may_be_in.as_ref(),
                        path_owner: given.path_owner.as_ref(),
                        waited: given.waited,
                        hidden: &hidden,
                        proven: &proven,
                        contained: &contained,
                        written: &written,
                        brought: &brought,
                        gone_together: given.gone_together.as_ref(),
                        now: given.now.wall,
                        view,
                        line_of: None,
                        others: &others,
                        text_went,
                        file_went,
                        notes: &given.notes,
                        phase: given.phase,
                        begun: &begun,
                        cut_before: given.cut_before,
                        tail_before: given.tail_before,
                        took_off,
                        first_look: given.first_look,
                        came_back: given.came_back,
                        came_after_it: given.came_after_it,
                        stood_beside: given.stood_beside,
                        joined: given.joined,
                        format,
                        merge,
                        name_refused: None,
                    };
                    let (change, locked) = match decide(&job, &facts) {
                        Decision::More(more) => (None, Locked::More(more)),
                        Decision::Plan(plan) => {
                            let records = named_by(&given, &plan, &disk, format);
                            let records = records.iter().map(|record| &**record);
                            let asks = proofs_wanted(&job, &plan, &facts, &pages, records);
                            let change = match &plan.act {
                                Act::Store(change)
                                    if asks.is_empty()
                                        && plan.asks.is_empty()
                                        && planted_faults::fault!(
                                            "holon-file-sync::a-line-that-both-sides-changed-alike-is-synced-under-the-lock-without-a-second-look",
                                            plan.met.is_subset(&looked),
                                            true
                                        )
                                        && plan.copies.iter().all(|c| kept.contains(c))
                                        && plan.marks.forget.iter().all(|r| forgot.contains(r))
                                        && (plan.marks.forget_rows.iter())
                                            .all(|r| forgot_rows.contains(r))
                                        && plan.marks.hidden.iter().all(|h| rows.contains(h)) =>
                                {
                                    begins(&given, change, &plan, &disk);
                                    Some(change.clone())
                                }
                                _ => None,
                            };
                            (change, Locked::Plan(plan, view.clone()))
                        }
                    };
                    *decided.lock().expect("no decision panicked") = Some(locked);
                    change
                })
            };
            self.applying(Some(taken_text(&disk)));
            self.go_on()?;
            let applied = self
                .ports
                .store
                .apply_decided(&needs.store, decide_now)
                .await;
            if matches!(
                applied,
                Ok(None | Some(Applied::Stale(_) | Applied::Never(_)))
            ) {
                self.applying(None);
                self.not_begun();
            }
            let decided = decided.lock().expect("no decision panicked").take();
            let Some(decided) = decided else {
                return Err(unknown(
                    applied.expect_err("the store applies only what decide gave"),
                ));
            };
            if let Locked::Plan(_, view) = &decided {
                self.folder = folder_beside(&self.given, view, self.ports.format);
            }
            if let (Locked::Plan(plan, _), Ok(None)) = (&decided, &applied)
                && planted_faults::fault!(
                    "holon-file-sync::a-line-that-both-sides-changed-alike-is-synced-under-the-lock-without-a-second-look",
                    true,
                    false
                )
                && !self.still_shows(plan, &disk).await?
            {
                return planted_faults::fault!(
                    "holon-file-sync::a-file-that-changed-while-the-store-decided-is-told-as-a-failure",
                    Ok(None),
                    Err(Reason(
                        "the file changed while the store decided".to_string(),
                    ))
                );
            }
            match (decided, applied) {
                (Locked::More(more), Ok(None)) => {
                    if !more.files.is_empty() {
                        return Err(Reason(
                            "Holon put a line of another file below a line that moves".to_string(),
                        ));
                    }
                    if more.folder {
                        self.folder_page = Some(self.page_of_folder(&more.store.pages[0]).await?);
                    }
                    needs = more;
                }
                // Another job made the page of the folder, or took it away.
                (Locked::Plan(..), Ok(Some(Applied::Stale(_)))) if self.folder_page.is_some() => {
                    self.folder_page = None;
                }
                (Locked::More(_), Err(error)) => return Err(unknown(error)),
                (Locked::More(_), Ok(Some(applied))) => {
                    panic!("the store applied {applied:?} though decide gave no change")
                }
                (Locked::Plan(plan, view), Ok(None)) => match &plan.act {
                    Act::Store(_) => {
                        self.keep(&plan.copies).await?;
                        self.mark(&disk, &plan.marks).await?;
                        self.prove(&plan, &disk, &view, &needs).await?;
                    }
                    Act::Nothing if !plan.asks.is_empty() => {
                        self.prove(&plan, &disk, &view, &needs).await?;
                    }
                    Act::Nothing => {
                        self.saw(&needs.store.pages[0], &view);
                        self.keep(&plan.copies).await?;
                        return self.without_act(*plan, &disk, &view).await.map(Some);
                    }
                    Act::OweRemoval => {
                        self.saw(&needs.store.pages[0], &view);
                        return self.owe_removal(*plan, &disk, &view).await.map(Some);
                    }
                    Act::File(_) => unreachable!("a job that changes the store changes no file"),
                },
                (Locked::Plan(plan, view), applied) => {
                    self.saw(&needs.store.pages[0], &view);
                    let applied = applied.map(|a| a.expect("the store gave the change of decide"));
                    let after = self.applied(*plan, applied, &disk, &needs, &view).await;
                    return after.map(Some);
                }
            }
        }
        // shortcut: each call under the lock needed another copy or line, so
        // the job waits for its next try.
        Err(Reason("the store changes all the time".to_string()))
    }

    /// `Err`: the next try knows who has the path.
    fn ask_path(&mut self, path: &FileKey) -> Result<(), Reason> {
        if self.given.asked_path.as_ref() == Some(path) {
            return Ok(());
        }
        self.end.asks_path = Some(path.clone());
        Err(Reason("the owner of the path is asked for".to_string()))
    }

    /// Store on the disk, row of the slot, then the new name. `None`: the file
    /// keeps its name now, and the job decides again.
    async fn rename(
        &mut self,
        change: &FileChange,
        plan: Plan,
        disk: &DiskSeen,
        view: &StoreView,
    ) -> Result<Option<After>, Reason> {
        let FileChange::Move { path, expect, to } = change else {
            unreachable!("only a move gives a new name")
        };
        self.ask_path(to)?;
        let owner = planted_faults::fault!(
            "holon-file-sync::a-file-gets-a-name-that-a-record-still-has",
            self.given.path_owner.clone(),
            None
        );
        if let Some(by) = owner {
            self.name_refused = Some((Cause::PathTaken { by }, Some(to.clone())));
            return Ok(None);
        }
        self.go_on()?;
        self.save_store(&StoreDoc::Global, view).await?;
        self.go_on()?;
        let slot = match self.ports.files.free_slot(path).await {
            Ok(slot) => slot,
            Err(Failure::Now(reason)) => return Err(reason),
            Err(Failure::Never(reason)) => {
                self.name_refused = Some((Cause::DiskRefuses(reason), None));
                return Ok(None);
            }
        };
        let record = self.given.record.clone().expect("a move has its record");
        let (now, was) = (self.given.now.wall, self.given.was_page_for);
        let row = row_of_slot(slot.clone(), &record, expect, now, was, self.ports.format);
        let saved = [RecordChange::Slot(row.clone())];
        if planted_faults::fault!(
            "holon-file-sync::a-file-moves-before-its-slot-has-a-row",
            true,
            false
        ) {
            self.ports.records.save(&saved).await.map_err(|e| e.0)?;
        }
        self.end.opened_slot = Some(row);
        self.go_on()?;
        let read_before = self.end.seen.take();
        let ended = self.ports.files.change(change, &slot).await;
        match &ended {
            FileEnd::Changed { came_off, .. } => self.it_came_off(came_off.as_ref()),
            FileEnd::NotNew => {
                self.no_move(&slot).await?;
                if planted_faults::fault!(
                    "holon-file-sync::a-name-that-the-disk-spells-in-another-way-is-tried-again-at-once",
                    true,
                    false
                ) && let Some(there) = self.other_spelling(to, path).await?
                {
                    let named = shown(&self.ports.files.read(&there).await)
                        // ALLOW(ok): the path is taken, also by a text that is no page
                        .and_then(|s| self.ports.format.parse(&there, &s.text).ok())
                        .and_then(|parsed| parsed.page);
                    let by = named.unwrap_or_else(|| lines::page_of_file(&there));
                    self.name_refused = Some((Cause::PathTaken { by }, Some(there)));
                }
                return Ok(None);
            }
            FileEnd::NotStarted(failure) => {
                self.end.seen = read_before;
                return match failure {
                    Failure::Now(reason) => Err(reason.clone()),
                    Failure::Never(reason) => {
                        self.no_move(&slot).await?;
                        self.name_refused = Some((
                            Cause::DiskRefuses(reason.clone()),
                            planted_faults::fault!(
                                "holon-file-sync::a-name-that-the-disk-refuses-waits-for-its-path",
                                None,
                                Some(to.clone())
                            ),
                        ));
                        planted_faults::fault!(
                            "holon-file-sync::a-file-that-gets-no-new-name-gets-no-text",
                            Ok(None),
                            Err(reason.clone())
                        )
                    }
                };
            }
            FileEnd::NotKnown(reason) => return Err(reason.clone()),
        }
        let facts = self.facts(disk, self.given.record.as_deref(), view);
        let after = conclude(&self.job, plan, ActEnd::File(ended), &facts);
        for file in [path, to] {
            let now = self.look(file).await;
            self.others
                .insert(file.clone(), Other { record: None, now });
        }
        Ok(Some(after))
    }

    /// The move did not start: its slot stays empty, and its row goes.
    async fn no_move(&mut self, slot: &SlotName) -> Result<(), Reason> {
        if planted_faults::fault!(
            "holon-file-sync::a-refused-name-leaves-the-row-of-its-slot",
            true,
            false
        ) {
            let ends = [RecordChange::EndSlot(slot.clone())];
            self.ports.records.save(&ends).await.map_err(|e| e.0)?;
            self.end.opened_slot = None;
        }
        Ok(())
    }

    /// The other file that has the name `to` in another spelling.
    async fn other_spelling(&self, to: &FileKey, own: &FileKey) -> Result<Option<FileKey>, Reason> {
        let key = |file: &FileKey| self.ports.format.collision_key(file);
        let scope = Scope::Folders(vec![to.folder().to_string()]);
        let there =
            (self.ports.files.list(&scope, None).await).map_err(|e| Reason(format!("{e:?}")))?;
        Ok((there.files.into_iter().map(|listed| listed.file))
            .find(|file| file != own && file != to && key(file) == key(to)))
    }

    /// The document of the page, and each other one whose change the view holds
    /// and the disk lacks: the saved record names the version of all of them.
    async fn save_store(&self, of_page: &StoreDoc, view: &StoreView) -> Result<(), Reason> {
        self.ports.store.save(of_page).await?;
        for (doc, no) in view.holds.iter().filter(|(doc, _)| doc != of_page) {
            let saved = self.given.store_saved.get(&doc_subject(doc)).copied();
            let lacks = saved.unwrap_or(0) < i64::try_from(no.0).expect("fits");
            if planted_faults::fault!(
                "holon-file-sync::a-write-saves-only-the-document-of-its-page",
                lacks,
                false
            ) {
                self.ports.store.save(doc).await?;
            }
        }
        Ok(())
    }

    /// Store on the disk, slot, open write with its row, then the first step
    /// on the disk: a stop between any two loses no text.
    async fn write(
        &mut self,
        change: FileChange,
        plan: Plan,
        disk: &DiskSeen,
        view: &StoreView,
    ) -> Result<After, Reason> {
        let doc = match (view.pages.first(), &change) {
            (Some(PageView::Loaded { doc, .. }), _) => Some(doc),
            // The view of a deleted page names no document but this one.
            (_, FileChange::Remove { .. }) => Some(&StoreDoc::Global),
            // The page that has the absent one as a line.
            (Some(PageView::Absent), FileChange::Exchange { .. }) => match view.pages.get(1) {
                Some(PageView::Loaded { doc, .. }) => Some(doc),
                page => unreachable!("an exchange beside {page:?}"),
            },
            // Its text is the one of an open write, not of the store.
            (Some(PageView::Absent), _) => None,
            (page, _) => unreachable!("a write of {page:?}"),
        };
        if let (
            Job::WriteOut(page) | Job::Answer(Asked::Page(page), _),
            None,
            FileChange::New { path, .. },
        ) = (&self.job, &self.given.record, &change)
        {
            let page = page.clone();
            let answers = matches!(self.job, Job::Answer(..));
            self.ask_path(path)?;
            let taken = self.given.path_owner.as_ref().is_some_and(|by| *by != page);
            if answers
                && planted_faults::fault!(
                    "holon-file-sync::an-answer-takes-the-path-of-a-file-that-just-went",
                    taken,
                    false
                )
            {
                self.end.asks_path = Some(path.clone());
                return Err(Reason("another page still has the path".to_string()));
            }
            if !answers
                && planted_faults::fault!(
                    "holon-file-sync::a-new-page-takes-the-path-of-a-file-that-just-went",
                    taken,
                    false
                )
            {
                self.end.asks_path = Some(path.clone());
                return Ok(After::default());
            }
        }
        let store_last = planted_faults::fault!(
            "holon-file-sync::f22-the-exchange-comes-before-the-save-of-the-store",
            false,
            true
        );
        self.go_on()?;
        if let Some(doc) = doc.filter(|_| !store_last) {
            self.save_store(doc, view).await?;
        }
        self.go_on()?;
        let slot = match self.ports.files.free_slot(change.path()).await {
            Ok(slot) => slot,
            Err(failure) => {
                let facts = self.facts(disk, self.given.record.as_deref(), view);
                let after = not_opened(&self.job, &plan, &facts, &failure);
                return match (after, failure) {
                    (Some(after), Failure::Now(reason)) => {
                        self.end.failed = Some(reason);
                        Ok(after)
                    }
                    (Some(after), Failure::Never(_)) => Ok(after),
                    (None, Failure::Now(reason) | Failure::Never(reason)) => Err(reason),
                };
            }
        };
        let mut opened = opened(
            &plan,
            &self.facts(disk, self.given.record.as_deref(), view),
            slot.clone(),
        );
        let row = slot_row(
            &opened,
            self.given.now.wall,
            self.given.was_page_for,
            self.ports.format,
        );
        let recorded = planted_faults::fault!(
            "holon-file-sync::f52-a-new-file-and-a-removal-have-no-open-write",
            true,
            matches!(change, FileChange::Exchange { .. })
        );
        let after_exchange = planted_faults::fault!(
            "holon-file-sync::f27-the-open-write-is-saved-after-the-exchange",
            false,
            true
        );
        self.go_on()?;
        if recorded && !after_exchange {
            self.open(&opened, row.clone(), true).await?;
        }
        // After the exchange this read is no longer what the file shows.
        let read_before = self.end.seen.take();
        let mut ended = match &change {
            FileChange::Exchange { expect, text, .. }
                if planted_faults::fault!(
                    "holon-file-sync::an-exchange-is-told-as-done-without-a-write",
                    false,
                    true
                ) =>
            {
                let text = text.clone();
                FileEnd::Changed {
                    came_off: Some(expect.clone()),
                    now: Some(DiskSeen::Text(Shown {
                        text,
                        ..expect.clone()
                    })),
                }
            }
            _ => self.ports.files.change(&change, &slot).await,
        };
        match &ended {
            FileEnd::Changed { came_off, now } => {
                self.it_came_off(came_off.as_ref());
                self.end.seen = planted_faults::fault!(
                    "holon-file-sync::f60-an-open-now-gives-the-look-from-before-the-exchange",
                    now.clone(),
                    now.clone().or(read_before)
                );
            }
            // Not one step was done on the disk.
            FileEnd::NotStarted(failure) => {
                self.end.seen = read_before;
                if let Failure::Now(reason) = failure {
                    self.end.failed = Some(reason.clone());
                }
            }
            FileEnd::NotNew | FileEnd::NotKnown(_) => {}
        }
        // A person saved the text that the write expected once more after the
        // last read, so it is decided again whether that save chose a word.
        // shortcut: a stop before this copy loses it; a row of the slot that
        // names the word would keep it.
        if let (
            FileEnd::Changed {
                came_off: Some(off),
                ..
            },
            FileChange::Exchange { expect, .. },
        ) = (&ended, &change)
            && off.text == expect.text
            && planted_faults::fault!(
                "holon-file-sync::a-save-of-the-same-text-just-before-the-exchange-chooses-no-word",
                off.stamp != expect.stamp,
                false
            )
        {
            let off = DiskSeen::Text(off.clone());
            let facts = self.facts(&off, self.given.record.as_deref(), view);
            if let Decision::Plan(again) = decide(&self.job, &facts) {
                self.keep(&again.copies).await?;
            }
        }
        // Another program saved this file, or the one that has its lines, after
        // the last read. Another text comes back from the slot. After a stop
        // here the open write says that the file is owed.
        let mut put_back = false;
        // SAMETEXTNONEWS1987: the same text again is no news for a page that
        // Holon deleted.
        let deleted = planted_faults::fault!(
            "holon-file-sync::a-deleted-page-comes-back-when-its-file-is-saved-again-unchanged",
            (self.given.record.as_ref())
                .is_some_and(|r| view.lines.get(&r.page) == Some(&LineNow::Deleted)),
            false
        );
        if let (
            FileEnd::Changed {
                came_off: Some(off),
                ..
            },
            FileChange::Remove { path, expect },
        ) = (&ended, &change)
            && off.text == expect.text
            && (planted_faults::fault!(
                "holon-file-sync::a-file-that-is-saved-just-before-its-removal-goes",
                off.stamp != expect.stamp && !deleted,
                false
            ) || planted_faults::fault!(
                "holon-file-sync::a-file-goes-though-the-file-with-its-lines-changed-beside-the-removal",
                self.others_changed().await,
                false
            ))
        {
            let back = FileChange::New {
                path: path.clone(),
                text: off.text.clone(),
            };
            let slot = self.ports.files.free_slot(path).await;
            let slot = slot.map_err(|(Failure::Now(reason) | Failure::Never(reason))| reason)?;
            match self.ports.files.change(&back, &slot).await {
                FileEnd::Changed { now, .. } => self.end.seen = now,
                // A newer file is there.
                FileEnd::NotNew => self.end.seen = Some(self.look(path).await),
                FileEnd::NotStarted(Failure::Now(reason) | Failure::Never(reason))
                | FileEnd::NotKnown(reason) => return Err(reason),
            }
            let why = Reason("a file was saved again beside the removal".to_string());
            ended = FileEnd::NotStarted(Failure::Now(why));
            put_back = true;
        }
        // The job is tried again, and nobody needs a notice of that.
        self.end.found_no_file =
            put_back || ended == FileEnd::NotNew && matches!(change, FileChange::Exchange { .. });
        if ended == FileEnd::NotNew
            && planted_faults::fault!(
                "holon-file-sync::a-write-that-meets-a-hidden-file-is-tried-each-second",
                true,
                false
            )
        {
            let look = self.look(change.path()).await;
            if matches!(look, DiskSeen::Gone(_))
                && planted_faults::fault!(
                    "holon-file-sync::an-exchange-that-finds-no-file-meets-a-hidden-one",
                    matches!(change, FileChange::New { .. }),
                    true
                )
            {
                // No later look brings the text of this file either.
                let path = change.path();
                let spelled = match planted_faults::fault!(
                    "holon-file-sync::a-file-in-another-spelling-is-told-as-one-that-holon-cannot-read",
                    true,
                    false
                ) {
                    true => self.other_spelling(path, path).await?,
                    false => None,
                };
                let why = match spelled {
                    Some(there) => format!(
                        "another file is at this path, with the same name in another \
                         spelling ({}), and this disk does not hold both",
                        there.as_str()
                    ),
                    None => "another file is at this path, and Holon cannot read it".to_string(),
                };
                ended = FileEnd::NotStarted(Failure::Never(Reason(why)));
            }
            self.end.seen = Some(look);
        }
        if recorded && after_exchange {
            self.open(&opened, row, false).await?;
        }
        if let Some(doc) = doc.filter(|_| store_last) {
            self.save_store(doc, view).await?;
        }
        if let FileEnd::NotKnown(reason) = ended {
            return Err(reason);
        }
        // Holon wrote this file, so a text that was read before it still waits.
        if put_back
            && let Some(DiskSeen::Text(back)) = &self.end.seen
            && let Base::Known { text, stamp } = &mut opened.base
            && **text == *back.text
            && planted_faults::fault!(
                "holon-file-sync::a-file-that-holon-puts-back-counts-as-a-newer-save",
                true,
                false
            )
        {
            *stamp = Some(back.stamp);
            if let Some(saved) = &mut self.end.opened {
                saved.base = opened.base.clone();
            }
        }
        let facts = self.facts(disk, Some(&opened), view);
        Ok(conclude(&self.job, plan, ActEnd::File(ended), &facts))
    }

    async fn others_changed(&mut self) -> bool {
        let read: Vec<_> = (self.others.iter())
            .map(|(file, other)| (file.clone(), other.now.clone()))
            .collect();
        for (file, before) in read {
            if self.look(&file).await != before {
                return true;
            }
        }
        false
    }

    fn it_came_off(&mut self, came_off: Option<&crate::types::Shown>) {
        self.end.came_off = came_off.cloned();
        if let Some(shown) = came_off {
            let row = self.end.opened_slot.take();
            self.end.opened_slot = row.map(|row| slot_was_read(row, shown, self.ports.format));
        }
    }

    /// With the record of its new file the page has a file again.
    fn row_ends(&self) -> Option<RecordChange> {
        match &self.job {
            Job::Answer(Asked::Page(page), _) => planted_faults::fault!(
                "holon-file-sync::a-page-that-gets-its-file-again-stays-a-page-without-a-file",
                Some(RecordChange::EndNoFile(page.clone())),
                None
            ),
            _ => None,
        }
    }

    /// `before_change`: a job that stops now did no step on the disk, so its
    /// write did not begin and the record it gives back has no open write. The
    /// same after a save that failed: it can be on the disk.
    async fn open(
        &mut self,
        opened: &FileRecord,
        row: Option<SlotRow>,
        before_change: bool,
    ) -> Result<(), Reason> {
        let mut changes = vec![RecordChange::Record(Arc::new(opened.clone()))];
        changes.extend(row.clone().map(RecordChange::Slot));
        changes.extend(self.row_ends());
        changes.extend(self.left_path.clone());
        let stop = match self.ports.records.save(&changes).await {
            Ok(()) => before_change.then(|| self.go_on().err()).flatten(),
            Err(error)
                if planted_faults::fault!(
                    "holon-file-sync::a-record-whose-save-ended-with-a-failure-counts-as-not-saved",
                    false,
                    true
                ) =>
            {
                return Err(error.0);
            }
            Err(error) => Some(error.0),
        };
        let begins = planted_faults::fault!(
            "holon-file-sync::a-write-that-was-given-up-before-its-first-step-stays-open",
            stop.is_none(),
            true
        );
        let opened = FileRecord {
            open_write: opened.open_write.clone().filter(|_| begins),
            ..opened.clone()
        };
        *self.given.opened.lock().expect("no panic holds it") = Some(opened.clone());
        self.end.opened = Some(opened);
        self.end.opened_slot = row;
        stop.map_or(Ok(()), Err)
    }
}

pub(crate) fn names_of(format: &dyn Format, file: &FileKey, text: &str) -> Names {
    match format.parse(file, text) {
        Ok(parsed) => Names::Page(parsed.page),
        Err(_) => planted_faults::fault!(
            "holon-file-sync::a-page-whose-file-got-damaged-counts-as-gone",
            Names::Damaged(format.ids_in(text)),
            Names::Page(None)
        ),
    }
}

fn written_beside(given: &Given) -> Vec<StoredBlock> {
    let unsure = given.unsure.lock().expect("no panic holds it");
    unsure.written()
}

fn brought_beside(given: &Given, disk: &DiskSeen) -> Vec<StoredBlock> {
    let unsure = given.unsure.lock().expect("no panic holds it");
    shown(disk).map_or_else(Vec::new, |text| unsure.brought(text))
}

/// See [`Facts::folder`].
fn folder_beside(given: &Given, view: &StoreView, format: &dyn Format) -> Option<String> {
    let Some(PageView::Loaded { above, .. }) = view.pages.first() else {
        return None;
    };
    folder_below(
        format,
        above,
        &given.homes.lock().expect("no panic holds it"),
    )
}

/// See [`Facts::only_a_folder`].
fn only_a_folder(given: &Given, view: &StoreView, format: &dyn Format) -> bool {
    let homes = given.homes.lock().expect("no panic holds it");
    let page = view.pages.first();
    page.is_some_and(|page| is_only_a_folder(format, page, &homes))
}

fn hidden_beside(given: &Given, view: &StoreView) -> Arc<BTreeMap<LineId, Hidden>> {
    let unsure = given.unsure.lock().expect("no panic holds it");
    unsure.hidden(&given.hidden, view)
}

/// Before the store change: a job that hangs in it says no more.
fn begins(given: &Given, change: &StoreChange, plan: &Plan, disk: &DiskSeen) {
    let life = |line: &LineId| {
        plan.notes.contains(&LineNote::Overruled {
            line: line.clone(),
            what: Overruled::Life,
        })
    };
    let mut begun = given.begun.lock().expect("no panic holds it");
    begun.landed = false;
    begun.deleted.extend(plan.marks.deleted.iter().cloned());
    begun.written.extend(plan.marks.written.iter().cloned());
    if let Some(text) = shown(disk).filter(|_| given.slot.is_none()) {
        let (saved, blocks) = begun.brought.get_or_insert_default();
        *saved = text.stamp.modified_ns;
        blocks.extend(plan.marks.written.iter().cloned());
    }
    begun
        .made
        .extend(change.writes.iter().filter_map(|w| match w {
            BlockWrite::Create { block, .. } => Some(block.block.id.clone()),
            _ => None,
        }));
    begun.old_title = plan.marks.old_title.clone();
    begun.home = plan.marks.takes_over.clone();
    begun.brings_back = change
        .writes
        .iter()
        .any(|w| matches!(w, BlockWrite::Create { block, .. } if block.block.is_page() && life(&block.block.id)));
}

/// `NotKnown`: the store change comes from no text.
fn taken_text(disk: &DiskSeen) -> TakenText {
    text_hash(disk).map_or(TakenText::NotKnown, TakenText::Known)
}

fn text_hash(disk: &DiskSeen) -> Option<TextHash> {
    shown(disk).map(|s| TextHash::of(&s.text))
}

fn unknown(error: EndNotKnown) -> Reason {
    Reason(error.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicBool;
    use std::task::Context;
    use std::task::Poll;
    use std::task::Waker;
    use std::time::Duration;

    use async_trait::async_trait;
    use holon_api::BlockWriteField;
    use holon_api::EntityUri;
    use holon_api::RenderLoss;
    use holon_api::Rendered;
    use holon_api::block::Block;

    use super::*;
    use crate::decide::Home;
    use crate::file_port::GoneProof;
    use crate::file_port::ListError;
    use crate::file_port::Listed;
    use crate::file_port::ListedKind;
    use crate::file_port::Listing;
    use crate::file_port::Scope;
    use crate::file_port::SlotEnd;
    use crate::file_port::SlotName;
    use crate::format::Follows;
    use crate::format::FormatVersion;
    use crate::format::Parsed;
    use crate::job::Unsure;
    use crate::lines::page_of_file;
    use crate::lines::second_id;
    use crate::lines::tests::NoMerge;
    use crate::listing::Known;
    use crate::net::EffectId;
    use crate::net::Event;
    use crate::net::FileSync;
    use crate::net::Now;
    use crate::net::whereis::Told;
    use crate::net::whereis::WhereIs;
    use crate::net::whereis::proven_gone;
    use crate::notice::Answer;
    use crate::notice::By;
    use crate::notice::Choice;
    use crate::notice::Versions;
    use crate::record::Holds;
    use crate::record::LineMark;
    use crate::record::LineNote;
    use crate::record::Loaded;
    use crate::record::NewId;
    use crate::record::NoFile;
    use crate::record::OpenWrite;
    use crate::record::Overruled;
    use crate::record::Owed;
    use crate::record::RecordError;
    use crate::store_port::BlockWrite;
    use crate::store_port::LineNow;
    use crate::store_port::MovedFrom;
    use crate::store_port::OldLine;
    use crate::store_port::PageBelow;
    use crate::store_port::Place;
    use crate::store_port::StoreChange;
    use crate::store_port::StoreRefusal;
    use crate::store_port::StoreVersion;
    use crate::store_port::StoredBlock;
    use crate::types::LineId;
    use crate::types::Phase;
    use crate::types::WallTime;

    mod away;
    mod carried;
    mod hidden;
    mod homes;
    mod lists;
    mod moves;
    mod old_mark;
    mod removal;
    mod second;
    mod title;
    pub(super) mod twice;

    fn page_ids(text: &str) -> BTreeSet<LineId> {
        let words = text.split_whitespace();
        let ids = words.filter(|w| w.starts_with("block:"));
        ids.map(|w| LineId::parse(w).expect("an id")).collect()
    }

    // All kinds of a text, not drawn ones.
    #[test]
    fn a_job_says_which_page_each_text_names() {
        for (on_disk, pages) in [
            ("page block:p1\n1", vec![p1()]),
            ("page\n1", vec![]),
            ("page block:p1\ntorn", vec![p1()]),
            ("no page", vec![]),
        ] {
            let world = World::new(text(on_disk), &[(p1(), "1")]);
            let end = world.run(Job::TakeIn(file()), None);
            let names = names_of(&PlainLines, &file(), on_disk);
            assert_eq!(names.pages(), BTreeSet::from_iter(pages), "{on_disk:?}");
            let all = BTreeMap::from([(TextHash::of(on_disk), names)]);
            assert_eq!(end.names, all, "{on_disk:?}");
        }
    }

    fn file() -> FileKey {
        FileKey::parse("a.org").expect("a path")
    }

    fn p1() -> PageId {
        EntityUri::block("p1")
    }

    /// A page with the lines l, m and so on. Each `>` before a line puts it one
    /// line deeper.
    fn blocks(page: &PageId, text: &str) -> Vec<StoredBlock> {
        let block = |id: &EntityUri, parent: EntityUri, after, text: &str| StoredBlock {
            // Two parses of one text are equal only without the time of now.
            block: Block {
                created_at: 0,
                updated_at: 0,
                ..Block::new_text(id.clone(), parent.clone(), text)
            },
            place: Place { parent, after },
        };
        let mut out = vec![block(page, EntityUri::block("root"), None, "a")];
        out[0].block.set_page(true);
        let mut above = vec![(page.clone(), None)];
        for (id, line) in ('l'..).zip(text.lines()) {
            let id = EntityUri::block(&id.to_string());
            // It has an id and is not there.
            if line == "gone" {
                continue;
            }
            let text = line.trim_start_matches('>');
            above.truncate(line.len() - text.len() + 1);
            let (parent, last) = above.last_mut().expect("the page is above each line");
            out.push(block(&id, parent.clone(), last.replace(id.clone()), text));
            above.push((id, None));
        }
        out
    }

    /// The first line of a text is `page <id>`, or `page` without an id; the
    /// other ones are the lines of the page. The line `bad` has no text in this
    /// format, and a text with the line `torn` cannot be read.
    struct PlainLines;

    impl Format for PlainLines {
        fn version(&self) -> FormatVersion {
            FormatVersion("1".into())
        }

        fn writes(&self, _: &FileKey) -> bool {
            true
        }

        fn parse(&self, file: &FileKey, text: &str) -> Result<Parsed, Reason> {
            // An empty file is a page too, and a half-written one is not.
            let text = if text.is_empty() { "page\n" } else { text };
            let (head, line) = text
                .split_once('\n')
                .ok_or_else(|| Reason("one line".into()))?;
            let id = head
                .strip_prefix("page")
                .ok_or_else(|| Reason("no page".into()))?
                .trim();
            let page = (!id.is_empty()).then(|| PageId::parse(id).expect("an id"));
            if line.lines().any(|l| l == "torn") {
                return Err(Reason("a torn line".into()));
            }
            Ok(Parsed {
                blocks: blocks(&page.clone().unwrap_or_else(|| page_of_file(file)), line),
                page,
                without_id: Default::default(),
                seconds: Default::default(),
            })
        }

        fn render(&self, _: &FileKey, blocks: &[StoredBlock]) -> Result<Rendered, Reason> {
            let lines: Vec<&str> = blocks[1..]
                .iter()
                .map(|b| b.block.content.as_str())
                .collect();
            if lines.contains(&"bad") {
                return Err(Reason("a bad line".into()));
            }
            Ok(Rendered::faithful(format!(
                "page {}\n{}",
                blocks[0].block.id,
                lines.join("\n")
            )))
        }

        fn ids_in(&self, text: &str) -> BTreeSet<LineId> {
            page_ids(text)
        }

        fn follows(&self, _: &FileKey, _: &str) -> Follows {
            Follows {
                rows: false,
                images: false,
            }
        }

        fn is_layout(&self, _: &str) -> bool {
            false
        }

        fn page_file(&self, titles: &[&str]) -> Result<FileKey, Reason> {
            Ok(FileKey::parse(&format!("{}.org", titles.join("/"))).expect("a path"))
        }

        fn collision_key(&self, file: &FileKey) -> String {
            file.as_str().to_string()
        }

        fn shipped(&self, _: &PageId) -> Option<Arc<str>> {
            None
        }
    }

    /// A text `line name=value` as a line with the property `name`.
    fn with_p(mut stored: StoredBlock) -> StoredBlock {
        let content = stored.block.content.clone();
        let named = content
            .split_once('=')
            .and_then(|(line, value)| Some((line.rsplit_once(' ')?, value)));
        if let Some(((line, name), value)) = named {
            stored.block.content = line.to_string();
            let ids = || value.split(',').map(EntityUri::block).collect();
            match name {
                "requires" => stored.block.requires = ids(),
                "advice_suppressed" => stored.block.advice_suppressed = ids(),
                "contributes_to" => stored.block.contributes_to = ids(),
                _ => {
                    let value = holon_api::Value::String(value.to_string());
                    stored.block.properties.insert(name.into(), value);
                }
            }
        }
        stored
    }

    /// As [`PlainLines`], but each line can have a property and ends with its
    /// id, `text p=value {id}`. It shows a value only up to the first `~`,
    /// and cannot write the line or the value `bad`.
    struct MarkedLines;

    impl Format for MarkedLines {
        fn version(&self) -> FormatVersion {
            FormatVersion("1".into())
        }

        fn writes(&self, _: &FileKey) -> bool {
            true
        }

        fn parse(&self, file: &FileKey, text: &str) -> Result<Parsed, Reason> {
            let mut parsed = PlainLines.parse(file, text)?;
            let mut ids = BTreeMap::new();
            let mut used = BTreeSet::from([parsed.blocks[0].block.id.clone()]);
            for (n, b) in parsed.blocks.iter_mut().enumerate().skip(1) {
                let marked = b
                    .block
                    .content
                    .strip_suffix('}')
                    .and_then(|l| l.split_once(" {"));
                let place = EntityUri::block(&format!("place-{n}"));
                let (line, id) = match marked.map(|(line, id)| (line, EntityUri::block(id))) {
                    Some((line, id)) if used.insert(id.clone()) => (line.to_string(), id),
                    Some((line, id)) => {
                        parsed.seconds.insert(place.clone(), id);
                        (line.to_string(), place)
                    }
                    None => {
                        parsed.without_id.insert(place.clone());
                        (b.block.content.clone(), place)
                    }
                };
                let written = |id: &EntityUri| ids.get(id).unwrap_or(id).clone();
                let Place { parent, after } = &b.place;
                b.place = Place {
                    parent: written(parent),
                    after: after.as_ref().map(written),
                };
                ids.insert(b.block.id.clone(), id.clone());
                b.block = Block::new_text(id, b.place.parent.clone(), line);
                *b = with_p(b.clone());
            }
            Ok(parsed)
        }

        fn render(&self, _: &FileKey, blocks: &[StoredBlock]) -> Result<Rendered, Reason> {
            let bad = holon_api::Value::String("bad".into());
            let is_bad = |b: &StoredBlock| {
                b.block.content == "bad" || b.block.properties.get("p") == Some(&bad)
            };
            if blocks[1..].iter().any(is_bad) {
                return Err(Reason("a bad line".into()));
            }
            let p = |b: &StoredBlock| match b.block.properties.get("p") {
                Some(holon_api::Value::String(p)) => match p.split('~').next() {
                    Some("") | None => String::new(),
                    Some(shown) => format!(" p={shown}"),
                },
                _ => String::new(),
            };
            let mut depths = BTreeMap::new();
            let mut lines = Vec::new();
            for b in &blocks[1..] {
                let depth = depths.get(&b.place.parent).map_or(0, |d| d + 1);
                depths.insert(b.block.id.clone(), depth);
                let depth = ">".repeat(depth);
                lines.push(format!(
                    "{depth}{}{} {{{}}}",
                    b.block.content,
                    p(b),
                    b.block.id.id()
                ));
            }
            let losses = blocks[1..]
                .iter()
                .filter_map(|b| match b.block.properties.get("p") {
                    Some(holon_api::Value::String(p)) if p.contains('~') => Some(RenderLoss {
                        block: b.block.id.clone(),
                        field: "p".into(),
                        value: p.clone(),
                        kind: holon_api::LossKind::NoPlace,
                    }),
                    _ => None,
                });
            Ok(Rendered {
                losses: losses.collect(),
                text: format!("page {}\n{}", blocks[0].block.id, lines.join("\n")),
            })
        }

        fn ids_in(&self, text: &str) -> BTreeSet<LineId> {
            let marked = text
                .lines()
                .filter_map(|l| l.strip_suffix('}')?.split_once(" {"));
            let marked = marked.map(|(_, id)| EntityUri::block(id));
            page_ids(text).into_iter().chain(marked).collect()
        }

        fn follows(&self, _: &FileKey, _: &str) -> Follows {
            Follows {
                rows: false,
                images: false,
            }
        }

        fn is_layout(&self, _: &str) -> bool {
            false
        }

        fn page_file(&self, titles: &[&str]) -> Result<FileKey, Reason> {
            PlainLines.page_file(titles)
        }

        fn collision_key(&self, file: &FileKey) -> String {
            file.as_str().to_string()
        }

        fn shipped(&self, _: &PageId) -> Option<Arc<str>> {
            None
        }
    }

    /// As [`MarkedLines`], and `_form` of a line is its text as the file wrote
    /// it. It refuses a page with the form `bad`.
    struct FormedLines;

    impl Format for FormedLines {
        fn version(&self) -> FormatVersion {
            MarkedLines.version()
        }

        fn writes(&self, file: &FileKey) -> bool {
            MarkedLines.writes(file)
        }

        fn parse(&self, file: &FileKey, text: &str) -> Result<Parsed, Reason> {
            let mut parsed = MarkedLines.parse(file, text)?;
            for b in &mut parsed.blocks[1..] {
                let form = holon_api::Value::String(b.block.content.clone());
                b.block.properties.insert("_form".into(), form);
            }
            Ok(parsed)
        }

        fn render(&self, file: &FileKey, blocks: &[StoredBlock]) -> Result<Rendered, Reason> {
            let bad = holon_api::Value::String("bad".into());
            if (blocks.iter()).any(|b| b.block.properties.get("_form") == Some(&bad)) {
                return Err(Reason("a bad form".into()));
            }
            MarkedLines.render(file, blocks)
        }

        fn ids_in(&self, text: &str) -> BTreeSet<LineId> {
            page_ids(text)
        }

        fn follows(&self, file: &FileKey, text: &str) -> Follows {
            MarkedLines.follows(file, text)
        }

        fn is_layout(&self, property: &str) -> bool {
            property == "_form"
        }

        fn page_file(&self, titles: &[&str]) -> Result<FileKey, Reason> {
            MarkedLines.page_file(titles)
        }

        fn collision_key(&self, file: &FileKey) -> String {
            file.as_str().to_string()
        }

        fn shipped(&self, _: &PageId) -> Option<Arc<str>> {
            None
        }
    }

    /// As [`PlainLines`], and a text of white space is a page without a title.
    struct BlankPages;

    impl Format for BlankPages {
        fn version(&self) -> FormatVersion {
            PlainLines.version()
        }

        fn writes(&self, file: &FileKey) -> bool {
            PlainLines.writes(file)
        }

        fn parse(&self, file: &FileKey, text: &str) -> Result<Parsed, Reason> {
            if !text.trim().is_empty() {
                return PlainLines.parse(file, text);
            }
            let mut parsed = PlainLines.parse(file, "page\n")?;
            parsed.blocks[0].block.content.clear();
            Ok(parsed)
        }

        fn render(&self, file: &FileKey, blocks: &[StoredBlock]) -> Result<Rendered, Reason> {
            PlainLines.render(file, blocks)
        }

        fn ids_in(&self, text: &str) -> BTreeSet<LineId> {
            page_ids(text)
        }

        fn follows(&self, file: &FileKey, text: &str) -> Follows {
            PlainLines.follows(file, text)
        }

        fn is_layout(&self, _: &str) -> bool {
            false
        }

        fn page_file(&self, titles: &[&str]) -> Result<FileKey, Reason> {
            PlainLines.page_file(titles)
        }

        fn collision_key(&self, file: &FileKey) -> String {
            file.as_str().to_string()
        }

        fn shipped(&self, _: &PageId) -> Option<Arc<str>> {
            None
        }
    }

    /// One file, and a store that refuses each change unless `lands` is set.
    struct World {
        format: &'static dyn Format,
        /// The store does not contain the version of the record.
        older: bool,
        joined: bool,
        disk: Mutex<DiskSeen>,
        /// The pages with their lines.
        pages: BTreeMap<PageId, &'static str>,
        /// The end of a store change is not known.
        apply_is_lost: bool,
        /// The next store changes find that the store moved.
        stale: Mutex<usize>,
        /// The call with this name that does not come back, and how many of its
        /// kind come back before.
        hangs: Mutex<Option<(&'static str, usize)>>,
        /// That call panics instead.
        panics: bool,
        saved: Mutex<Vec<RecordChange>>,
        /// The changes of the store, and how many of them are on the disk.
        changes: Mutex<u64>,
        on_disk: Mutex<u64>,
        /// A store change lands, and this many edits of Holon come directly
        /// after it.
        lands: Option<u64>,
        /// A program can still write into the file after the exchange.
        now_is_open: bool,
        /// A new file finds another one at its path, and the next read says
        /// this.
        not_new: Option<DiskSeen>,
        /// No copy can be written.
        keep_fails: bool,
        /// No record can be saved.
        records_fail: bool,
        /// The other slots of the page.
        slots: Vec<SlotRow>,
        /// The pages that have a slot and no file.
        removed: BTreeSet<PageId>,
        /// See [`Given::stood`].
        stood: BTreeSet<PageId>,
        /// See [`Given::unwanted`].
        unwanted: BTreeMap<PageId, (Stamp, TextHash)>,
        other_save: Option<i128>,
        /// The disk makes no slot.
        no_slot: Option<Failure>,
        in_slot: SlotSeen,
        /// The text there, when it is not the slot of the job.
        came_off: Option<&'static str>,
        /// The slot of the job, and the text in it.
        slot: Option<(SlotRow, &'static str)>,
        /// Nothing is in that slot any more.
        slot_went: bool,
        /// See [`Given::in_unread_slot`].
        in_unread_slot: bool,
        /// See [`Given::first_look`].
        first_look: bool,
        /// When that text was saved.
        slot_saved: i128,
        /// Nobody can read the first line of the page.
        damaged: bool,
        /// What the store says about the page and its lines when it lacks the
        /// page. `None`: what the record knows was deleted.
        lacking: Option<fn(&LineId) -> LineNow>,
        /// What the file is after a removal, when it is not gone.
        after_removal: Option<DiskSeen>,
        /// Another program renames the file just before its removal.
        renamed_away: bool,
        /// Another program saves this other file, or (`None`) the file itself,
        /// after the last read before its removal.
        saved_beside_removal: Mutex<Option<(Option<FileKey>, DiskSeen)>>,
        /// The disk refuses the removal.
        no_removal: Option<Failure>,
        /// The disk refuses the new name.
        no_move: Option<Failure>,
        /// The page of a record that has the new path.
        path_owner: Option<PageId>,
        /// The calls that change something, in their order.
        calls: Mutex<Vec<&'static str>>,
        /// The time limit of the job goes by after so many of them.
        time_for: Option<usize>,
        gave_up: Arc<AtomicBool>,
        /// See [`Given::unsure`].
        unsure: Arc<Mutex<Unsure>>,
        /// A job deletes this line while the store is asked about another page.
        deletes: Option<LineId>,
        /// The net says that the cut text on the disk stood 5 seconds before.
        cut_told: bool,
        /// See [`Given::begun`].
        begun: Arc<Mutex<Begun>>,
        /// The texts of the kept copies.
        copies: Mutex<Vec<Arc<str>>>,
        opened: Arc<Mutex<Option<FileRecord>>>,
        applied: Mutex<Vec<StoreChange>>,
        /// The row of the page.
        no_file: Option<NoFile>,
        /// The other files of the vault.
        other_files: Mutex<BTreeMap<FileKey, DiskSeen>>,
        /// At the end of each read of another file: what the file of the job
        /// and the other one are then.
        then: Mutex<VecDeque<(DiskSeen, DiskSeen)>>,
        /// What the file and the lines of the page are from the first view of
        /// the store after each read of the file on.
        typed: Mutex<VecDeque<(DiskSeen, &'static str)>>,
        /// The same, from the call that decides under the lock on.
        typed_at_lock: Mutex<Option<(DiskSeen, &'static str)>>,
        /// No view came since the last read of the file.
        was_read: AtomicBool,
        /// The lines of the page after such a change.
        page_now: Mutex<Option<&'static str>>,
        /// How often the file was read.
        own_reads: Mutex<usize>,
        home: Option<Home>,
        alone: bool,
        /// The document of the page.
        doc: StoreDoc,
        asked_path: Mutex<Option<FileKey>>,
        /// What the last look saw, when it is not the text of now.
        look: Option<&'static str>,
        /// The pages directly below the page.
        below: Vec<PageBelow>,
        /// A store change took the page away.
        page_went: Mutex<bool>,
    }

    impl World {
        async fn call(&self, name: &str) {
            let hangs = match &mut *self.hangs.lock().expect("no panic") {
                Some((at, 0)) => *at == name,
                Some((at, before)) if *at == name => {
                    *before -= 1;
                    false
                }
                _ => false,
            };
            if hangs {
                assert!(!self.panics, "the port panics in {name}");
                std::future::pending::<()>().await;
            }
        }

        fn person_types(&self, now: Option<(DiskSeen, &'static str)>) {
            if let Some((disk, page)) = now {
                *self.disk.lock().expect("no panic") = disk;
                *self.page_now.lock().expect("no panic") = Some(page);
            }
        }

        fn changes_something(&self, name: &'static str) {
            self.calls.lock().expect("no panic").push(name);
            self.time_goes_by();
        }

        fn time_goes_by(&self) {
            let calls = self.calls.lock().expect("no panic").len();
            if self.time_for == Some(calls) {
                self.gave_up.store(true, Ordering::SeqCst);
            }
        }
    }

    fn text(text: &str) -> DiskSeen {
        DiskSeen::Text(shown(text))
    }

    fn gone() -> DiskSeen {
        DiskSeen::Gone(GoneProof {
            folder: String::new(),
        })
    }

    fn shown_text(disk: &DiskSeen) -> Option<Shown> {
        crate::decide::shown(disk).cloned()
    }

    fn shown(text: &str) -> Shown {
        Shown {
            text: text.into(),
            stamp: Stamp {
                modified_ns: 1,
                size: 1,
                inode: 1,
            },
            young: false,
        }
    }

    #[async_trait]
    impl FilePort for World {
        async fn read(&self, file: &FileKey) -> DiskSeen {
            self.call("read").await;
            self.time_goes_by();
            let mut others = self.other_files.lock().expect("no panic");
            if let Some(other) = others.get_mut(file) {
                let seen = other.clone();
                if let Some((own, later)) = self.then.lock().expect("no panic").pop_front() {
                    *self.disk.lock().expect("no panic") = own;
                    *other = later;
                }
                return seen;
            }
            self.was_read.store(true, Ordering::SeqCst);
            *self.own_reads.lock().expect("no panic") += 1;
            self.disk.lock().expect("no panic").clone()
        }

        async fn list(&self, _: &Scope, _: Option<Known>) -> Result<Listing, ListError> {
            let disk = self.disk.lock().expect("no panic").clone();
            let others = self.other_files.lock().expect("no panic").clone();
            let files = (others.into_iter().chain([(file(), disk)]))
                .filter_map(|(file, disk)| match disk {
                    DiskSeen::Text(Shown { stamp, .. }) => Some(Listed {
                        file,
                        stamp,
                        kind: ListedKind::Page,
                    }),
                    DiskSeen::Gone(_) => None,
                    _ => panic!("{disk:?}"),
                })
                .collect();
            Ok(Listing {
                files,
                still: true,
                ..Listing::default()
            })
        }

        async fn change(&self, change: &FileChange, _: &SlotName) -> FileEnd {
            if let (FileChange::New { .. } | FileChange::Exchange { .. }, Some(look)) =
                (change, &self.not_new)
            {
                self.changes_something("change");
                *self.disk.lock().expect("no panic") = look.clone();
                return FileEnd::NotNew;
            }
            let (new, came_off) = match change {
                FileChange::Exchange { expect, text, .. } => (text, Some(expect.clone())),
                FileChange::New { text, .. } => (text, None),
                FileChange::Remove { .. } => {
                    if let Some(failure) = &self.no_removal {
                        return FileEnd::NotStarted(failure.clone());
                    }
                    self.changes_something("remove");
                    match self.saved_beside_removal.lock().expect("no panic").take() {
                        Some((Some(other), saved)) => {
                            self.other_files
                                .lock()
                                .expect("no panic")
                                .insert(other, saved);
                        }
                        Some((None, saved)) => *self.disk.lock().expect("no panic") = saved,
                        None => {}
                    }
                    let gone = self.after_removal.clone().unwrap_or_else(gone);
                    let came_off = (!self.renamed_away)
                        .then(|| shown_text(&self.disk.lock().expect("no panic")))
                        .flatten();
                    *self.disk.lock().expect("no panic") = gone.clone();
                    let now = (!self.now_is_open).then_some(gone);
                    return FileEnd::Changed { came_off, now };
                }
                FileChange::Move { to, .. } => {
                    if let Some(failure) = &self.no_move {
                        return FileEnd::NotStarted(failure.clone());
                    }
                    self.changes_something("move");
                    let mut others = self.other_files.lock().expect("no panic");
                    if others.get(to).and_then(shown_text).is_some() {
                        return FileEnd::NotNew;
                    }
                    let now = std::mem::replace(&mut *self.disk.lock().expect("no panic"), gone());
                    others.insert(to.clone(), now.clone());
                    return FileEnd::Changed {
                        came_off: None,
                        now: Some(now),
                    };
                }
            };
            self.changes_something("change");
            *self.disk.lock().expect("no panic") = text(new);
            self.call("change").await;
            let now = (!self.now_is_open).then(|| text(new));
            FileEnd::Changed { came_off, now }
        }

        async fn free_slot(&self, _: &FileKey) -> Result<SlotName, Failure> {
            self.changes_something("slot");
            match &self.no_slot {
                Some(failure) => Err(failure.clone()),
                None => Ok(SlotName("slot".into())),
            }
        }

        async fn look_at_slot(&self, _: &SlotName) -> SlotSeen {
            self.in_slot.clone()
        }

        async fn read_slot(&self, _: &SlotName) -> DiskSeen {
            if self.slot_went {
                return gone();
            }
            let Some((_, there)) = &self.slot else {
                return self.came_off.map_or_else(gone, text);
            };
            let mut shown = shown(there);
            shown.stamp.modified_ns = self.slot_saved;
            DiskSeen::Text(shown)
        }

        async fn remove_slot(&self, _: &SlotName, _: &(Stamp, TextHash)) -> SlotEnd {
            self.changes_something("remove");
            SlotEnd::Removed
        }

        async fn keep(&self, copy: &KeptCopy, _: WallTime) -> Result<FileKey, Reason> {
            self.changes_something("keep");
            if self.keep_fails {
                return Err(Reason("the disk is full".into()));
            }
            self.copies
                .lock()
                .expect("no panic")
                .push(copy.text.clone());
            Ok(FileKey::parse("kept.org").expect("a path"))
        }
    }

    #[async_trait]
    impl StorePort for World {
        async fn view(&self, wants: &Wants) -> Result<StoreView, EndNotKnown> {
            if let Some(line) = &self.deletes
                && !wants.pages.contains(&p1())
            {
                let begun = Begun {
                    deleted: BTreeSet::from([line.clone()]),
                    ..Begun::default()
                };
                let mut unsure = self.unsure.lock().expect("no panic");
                unsure.beside.push(Arc::new(Mutex::new(begun)));
            }
            if self.was_read.swap(false, Ordering::SeqCst) {
                self.person_types(self.typed.lock().expect("no panic").pop_front());
            }
            let changes = *self.changes.lock().expect("no panic");
            let page_now = *self.page_now.lock().expect("no panic");
            let held = wants
                .pages
                .iter()
                .find_map(|p| Some((p, page_now.or(self.pages.get(p).copied())?)));
            let went = *self.page_went.lock().expect("no panic");
            let held = held.filter(|_| !self.damaged && !went);
            Ok(StoreView {
                pages: match held {
                    _ if self.damaged => vec![PageView::Damaged {
                        block: EntityUri::block("l"),
                        why: "its values are cut off".into(),
                    }],
                    Some((page, line)) => vec![PageView::Loaded {
                        doc: self.doc.clone(),
                        mount: None,
                        above: Vec::new(),
                        blocks: blocks(page, line).into_iter().map(with_p).collect(),
                        below: self.below.clone(),
                    }],
                    None => vec![PageView::Absent],
                },
                lines: wants
                    .lines
                    .iter()
                    .map(|l| {
                        let gone = match self.lacking {
                            Some(lacking) if l.in_base => lacking(&l.line),
                            _ if l.in_base && (self.damaged || !self.older) => LineNow::Deleted,
                            _ => LineNow::NotHeld,
                        };
                        let now = held.map_or(gone, |(page, lines)| {
                            let mut held = blocks(page, lines).into_iter().map(with_p);
                            held.find(|b| b.block.id == l.line).map_or(
                                match self.lacking {
                                    Some(lacking) if l.in_base => lacking(&l.line),
                                    _ if l.in_base && !self.older => LineNow::Deleted,
                                    _ => LineNow::NotHeld,
                                },
                                |b| LineNow::Here(Box::new(b)),
                            )
                        });
                        (l.line.clone(), now)
                    })
                    .collect(),
                version: StoreVersion(changes.to_string()),
                has_shares: matches!(self.doc, StoreDoc::Share(_)),
                holds: [StoreDoc::Global, self.doc.clone()]
                    .into_iter()
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .map(|doc| (doc, ChangeNo(changes)))
                    .chain([(StoreDoc::Layout, ChangeNo(0))])
                    .collect(),
                older_than_known: wants.known.as_ref().is_some_and(|known| {
                    self.older || known.0.parse::<u64>().expect("a number") > changes
                }),
            })
        }

        async fn apply(&self, change: StoreChange) -> Result<Applied, EndNotKnown> {
            let page_goes = change.writes.last() == Some(&BlockWrite::Delete(p1()));
            assert!(!change.writes.is_empty(), "{change:?}");
            self.changes_something("apply");
            self.applied.lock().expect("no panic").push(change.clone());
            self.call("apply").await;
            {
                let mut stale = self.stale.lock().expect("no panic");
                if *stale > 0 {
                    *stale -= 1;
                    return Ok(Applied::Stale(Vec::new()));
                }
            }
            if self.apply_is_lost {
                return Err(EndNotKnown("no answer".into()));
            }
            let Some(edits) = self.lands else {
                return Ok(Applied::Never(StoreRefusal::Cycle(p1())));
            };
            let mut changes = self.changes.lock().expect("no panic");
            let no = *changes + 1;
            *changes = no + edits;
            *self.page_went.lock().expect("no panic") |= page_goes;
            Ok(Applied::Done(ChangeNo(no)))
        }

        async fn apply_decided(
            &self,
            wants: &Wants,
            decide: DecideUnderLock,
        ) -> Result<Option<Applied>, EndNotKnown> {
            self.person_types(self.typed_at_lock.lock().expect("no panic").take());
            let view = self.view(wants).await?;
            match decide(&view) {
                Some(change) => self.apply(change).await.map(Some),
                None => Ok(None),
            }
        }

        async fn save(&self, _: &StoreDoc) -> Result<ChangeNo, Reason> {
            self.changes_something("save");
            let changes = *self.changes.lock().expect("no panic");
            *self.on_disk.lock().expect("no panic") = changes;
            Ok(ChangeNo(changes))
        }

        async fn old_lines(&self, _: &[MovedFrom]) -> Result<Vec<OldLine>, EndNotKnown> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl RecordPort for World {
        async fn load(&self) -> Result<Loaded, RecordError> {
            unimplemented!()
        }

        async fn save(&self, changes: &[RecordChange]) -> Result<(), RecordError> {
            self.changes_something("record");
            self.call("mark").await;
            if self.records_fail {
                return Err(RecordError(Reason("the disk is full".into())));
            }
            self.saved
                .lock()
                .expect("no panic")
                .extend_from_slice(changes);
            Ok(())
        }
    }

    #[async_trait]
    impl FollowPort for World {
        async fn follow(&self, _: &FileKey, _: &str, _: Owed) -> Result<(), Reason> {
            unimplemented!()
        }
    }

    impl World {
        fn new(disk: DiskSeen, pages: &[(PageId, &'static str)]) -> Self {
            Self {
                format: &PlainLines,
                older: false,
                joined: false,
                disk: Mutex::new(disk),
                pages: pages.iter().cloned().collect(),
                apply_is_lost: false,
                stale: Mutex::default(),
                hangs: Mutex::default(),
                panics: false,
                saved: Mutex::default(),
                changes: Mutex::new(1),
                on_disk: Mutex::default(),
                lands: None,
                now_is_open: false,
                not_new: None,
                keep_fails: false,
                records_fail: false,
                slots: Vec::new(),
                removed: BTreeSet::new(),
                stood: BTreeSet::new(),
                unwanted: BTreeMap::new(),
                other_save: None,
                no_slot: None,
                in_slot: SlotSeen::Empty,
                came_off: None,
                slot_went: false,
                slot: None,
                in_unread_slot: false,
                first_look: false,
                slot_saved: shown("").stamp.modified_ns,
                damaged: false,
                lacking: None,
                after_removal: None,
                renamed_away: false,
                saved_beside_removal: Mutex::default(),
                no_removal: None,
                no_move: None,
                path_owner: None,
                calls: Mutex::default(),
                time_for: None,
                gave_up: Arc::default(),
                cut_told: true,
                begun: Arc::default(),
                copies: Mutex::default(),
                opened: Arc::default(),
                unsure: Arc::default(),
                deletes: None,
                applied: Mutex::default(),
                no_file: None,
                other_files: Mutex::default(),
                then: Mutex::default(),
                typed: Mutex::default(),
                typed_at_lock: Mutex::default(),
                was_read: AtomicBool::new(false),
                page_now: Mutex::default(),
                own_reads: Mutex::default(),
                home: None,
                alone: false,
                doc: StoreDoc::Global,
                asked_path: Mutex::default(),
                look: None,
                below: Vec::new(),
                page_went: Mutex::default(),
            }
        }

        fn run(&self, job: Job, record: Option<&FileRecord>) -> JobEnd {
            *self.on_disk.lock().expect("no panic") = 0;
            let known = record.and_then(|r| r.store.clone());
            let mut end = now(self.job(job.clone(), record).finish());
            if let Some(path) = end.asks_path.take() {
                *self.asked_path.lock().expect("no panic") = Some(path);
                end = now(self.job(job, record).finish());
            }
            // The net saves the store up to this change before the record.
            let told = end
                .after
                .iter()
                .find_map(|a| a.store.iter().map(|(_, no)| no.0).max());
            let saved = told
                .unwrap_or(0)
                .max(*self.on_disk.lock().expect("no panic"));
            for change in end.after.iter().flat_map(|a| &a.changes) {
                let store = match change {
                    RecordChange::Record(new) => &new.store,
                    RecordChange::Slot(new) => &new.store,
                    _ => continue,
                };
                let slot = self.slot.as_ref().and_then(|(row, _)| row.store.as_ref());
                let on_disk = |v: &StoreVersion| v.0.parse::<u64>().expect("a number") <= saved;
                assert!(
                    *store == known || store.as_ref().is_none_or(|v| Some(v) == slot || on_disk(v)),
                    "the version of the record is not on the disk: {end:?}"
                );
                let opened = end.opened.as_ref().map(|r| &r.store);
                // A renamed file takes the version of its old record.
                let home = self.home.as_ref().and_then(|h| h.record.as_ref());
                let home = home.map(|r| &r.store);
                // A new file takes over the version of the row of its page.
                let of_row = self.no_file.as_ref().map(|row| &row.store);
                assert!(
                    [Some(&None), Some(&known), opened, home, of_row].contains(&Some(store))
                        || store.as_ref() == slot
                        || told.is_some(),
                    "no store change goes with the new version: {end:?}"
                );
            }
            end
        }

        fn job(&self, job: Job, record: Option<&FileRecord>) -> JobRun<'_> {
            let cut_before = match &*self.disk.lock().expect("no panic") {
                DiskSeen::CutInLetter(s) if self.cut_told => Some((s.stamp, TextHash::of(&s.text))),
                _ => None,
            };
            let look = self.look.map(text);
            let look = look.unwrap_or_else(|| self.disk.lock().expect("no panic").clone());
            let looked = shown_text(&look).map(|s| names_of(self.format, &file(), &s.text));
            let look_without_id = matches!(looked, Some(Names::Page(None)));
            let where_is = match &looked {
                Some(Names::Page(Some(page))) if *page == p1() => WhereIs::At(file()),
                None if !matches!(look, DiskSeen::Gone(_)) => {
                    WhereIs::MayBeIn(Told::CannotRead(file()))
                }
                _ if !self.alone && matches!(job, Job::TakeIn(_) | Job::WriteOut(_)) => {
                    WhereIs::MayBeIn(Told::ListingOwed)
                }
                _ => proven_gone(&p1()),
            };
            let look_named = match looked {
                Some(Names::Page(page)) => page,
                _ => None,
            };
            let given = Given {
                store_saved: BTreeMap::new(),
                leaves_with_its_top: false,
                record: record.cloned().map(Arc::new),
                slot: self.slot.as_ref().map(|(row, _)| row.clone()),
                slots: self.slots.clone().into(),
                page_saved: record.and_then(|r| r.saved),
                removed: Arc::new(self.removed.clone()),
                stood: Arc::new(self.stood.clone()),
                unwanted: Arc::new(self.unwanted.clone()),
                no_file: self.no_file.clone(),
                without_file: Arc::default(),
                unread_pages: Arc::default(),
                silent: Arc::default(),
                home: self.home.clone(),
                alone: self.alone,
                where_is: Some(where_is),
                read_before: None,
                read_record: None,
                read_is_over: false,
                read_is_cut: false,
                read_at_old_home: false,
                texts_answered: Vec::new(),
                look_named,
                look_without_id,
                homes: Default::default(),
                slots_of_pages: Default::default(),
                holders: Arc::default(),
                unsaved: Arc::default(),
                records: Arc::default(),
                unsure: self.unsure.clone(),
                holder_slots: (self.slot.iter())
                    .filter(|(row, _)| {
                        matches!(&job, Job::PageLost(page) if row.holds == Holds::Other(page.clone()))
                    })
                    .map(|(row, _)| row.clone())
                    .collect(),
                other_files: (self.other_files.lock().expect("no panic").keys())
                    .filter(|_| matches!(job, Job::TakeSlot(_)))
                    .cloned()
                    .collect(),
                home_was_there: false,
                new_file_lines: Arc::default(),
                line_files: Arc::default(),
                in_unread_slot: self.in_unread_slot,
                may_be_in: None,
                path_owner: self.path_owner.clone(),
                asked_path: self.asked_path.lock().expect("no panic").clone(),
                waited: Duration::ZERO,
                hidden: Arc::default(),
                gone_together: None,
                other_save: self.other_save,
                notes: Arc::default(),
                phase: Phase::Running,
                first_look: self.first_look,
                came_back: false,
                came_after_it: false,
                stood_beside: false,
                joined: self.joined,
                now: Now {
                    awake: Duration::ZERO,
                    wall: WallTime(1),
                },
                was_page_for: Duration::ZERO,
                marked: record.and_then(|r| r.being_taken_in),
                cut_before,
                tail_before: Some(crate::job::TailBefore::Long),
                begun: self.begun.clone(),
                gave_up: self.gave_up.clone(),
                applying: Arc::default(),
                first_write: None,
                opened: self.opened.clone(),
            };
            JobRun::new(job, given, self.ports())
        }

        fn ports(&self) -> Ports<'_> {
            Ports {
                files: self,
                store: self,
                records: self,
                follow: self,
                format: self.format,
                merge: &NoMerge,
            }
        }
    }

    fn now<T>(job: impl Future<Output = T>) -> T {
        match std::pin::pin!(job).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(end) => end,
            Poll::Pending => panic!("no port of this world waits"),
        }
    }

    /// The last sync had this text; since then the mark was set.
    fn synced(base: &str, being_taken_in: Option<TakenText>) -> FileRecord {
        FileRecord {
            saved: None,
            base_young: false,
            over: BTreeMap::new(),
            file: file(),
            page: p1(),
            base: Base::Known {
                text: base.into(),
                stamp: None,
            },
            store: Some(StoreVersion("0".into())),
            stored: None,
            base_file: None,
            old_title: None,
            folder: None,
            paired: true,
            format: None,
            being_taken_in,
            open_write: None,
            lines: BTreeMap::new(),
            new_ids: Vec::new(),
            refusal: None,
            home_unread: false,
            waits: Vec::new(),
            owes: Default::default(),
        }
    }

    /// Each mark that a record can have, for a file that shows `text`, and
    /// whether the store can hold another text then.
    fn marks(text: &str) -> [(Option<TakenText>, bool); 4] {
        [
            (None, false),
            (Some(TakenText::Known(TextHash::of(text))), false),
            (Some(TakenText::Known(TextHash::of("another text"))), true),
            (Some(TakenText::NotKnown), true),
        ]
    }

    // All cases, not drawn ones: only which of the three texts of the line m
    // are there and equal counts.
    #[test]
    fn a_take_in_is_careful_only_when_the_store_can_hold_another_text() {
        const PAGES: [(&str, Option<&str>); 4] = [
            ("x", None),
            ("x\n1", Some("1")),
            ("x\n2", Some("2")),
            ("x\n3", Some("3")),
        ];
        for (base, b) in PAGES {
            for (in_file, f) in PAGES {
                for (in_store, s) in PAGES {
                    let on_disk = format!("page block:p1\n{in_file}");
                    let cases = marks(&on_disk).map(|mark| [false, true].map(|c| (mark, c)));
                    for ((mark, doubt), changed) in cases.into_iter().flatten() {
                        // A store of the version of the record lacks the text
                        // of the mark.
                        let doubt = doubt && (changed || mark == Some(TakenText::NotKnown));
                        let record = synced(&format!("page block:p1\n{base}"), mark);
                        let world = World {
                            changes: Mutex::new(u64::from(changed)),
                            ..World::new(text(&on_disk), &[(p1(), in_store)])
                        };
                        let plan = now(world.job(Job::TakeIn(file()), Some(&record)).read())
                            .expect("a plan")
                            .plan;
                        // What the store does with m, and how many texts are
                        // kept.
                        let expected = match (f, b, s) {
                            _ if f == s => ("", 0),
                            (None, None, _) => ("", 0),
                            (None, ..) if b == s && !doubt => ("delete", 0),
                            (None, ..) => ("", 0),
                            (Some(_), _, None) if f == b && !doubt => ("", 0),
                            (Some(_), _, None) => ("create", 0),
                            (Some(_), None, _) => ("set", 1),
                            _ if f == b => ("", usize::from(doubt)),
                            _ if b == s => ("set", usize::from(doubt)),
                            _ => ("", 1),
                        };
                        let act = match &plan.act {
                            Act::Nothing => "",
                            Act::Store(change) => match &change.writes[..] {
                                [BlockWrite::Delete(_)] => "delete",
                                [BlockWrite::Create { .. }] => "create",
                                [BlockWrite::SetField { .. }] => "set",
                                other => panic!("{other:?}"),
                            },
                            other => panic!("{other:?}"),
                        };
                        assert_eq!(
                            (act, plan.copies.len()),
                            expected,
                            "base {b:?}, file {f:?}, store {s:?}, mark {mark:?}, changed {changed}"
                        );
                        // Only the store has it: the text in doubt can have
                        // brought it.
                        let brought = b.is_none() && doubt;
                        let back = f.is_none()
                            && (b.is_some() || brought)
                            && s.is_some()
                            && act.is_empty();
                        let m = EntityUri::block("m");
                        let told: Vec<_> = (plan.notes.iter())
                            .filter_map(|n| match n {
                                LineNote::PutBack { line, .. } if *line == m => Some("put back"),
                                LineNote::Lacking { lines, .. } if lines.contains(&m) => {
                                    Some("stays")
                                }
                                _ => None,
                            })
                            .collect();
                        let expected = back.then_some(if doubt { "stays" } else { "put back" });
                        assert_eq!(
                            told,
                            Vec::from_iter(expected),
                            "base {b:?}, file {f:?}, store {s:?}, mark {mark:?}, changed {changed}"
                        );
                    }
                }
            }
        }
    }

    // All cases, not drawn ones: the input is a closed list.
    #[test]
    fn a_take_in_saves_the_mark_of_its_text_and_says_which_text_is_in_doubt() {
        let on_disk = "page block:p1\n2";
        let this = TextHash::of(on_disk);
        for (before, doubt) in marks(on_disk) {
            for apply_is_lost in [false, true] {
                let world = World {
                    apply_is_lost,
                    ..World::new(text(on_disk), &[(p1(), "1")])
                };
                let end = world.run(
                    Job::TakeIn(file()),
                    Some(&synced("page block:p1\n1", before)),
                );
                let mark = if doubt {
                    TakenText::NotKnown
                } else {
                    TakenText::Known(this)
                };
                let case = format!("{before:?}, lost {apply_is_lost}: {end:?}");
                assert_eq!(end.marked, Some(mark), "{case}");
                assert_eq!(end.apply_in_doubt, apply_is_lost.then_some(this), "{case}");
                let saved = world.saved.lock().expect("no panic").clone();
                let news = (before != Some(mark)).then(|| RecordChange::Mark {
                    file: file(),
                    text: mark,
                    old_title: None,
                });
                assert_eq!(end.kept.len(), usize::from(doubt), "{case}");
                let rows = end.kept.iter().cloned().map(RecordChange::Kept);
                assert_eq!(saved, Vec::from_iter(rows.chain(news)), "{case}");
            }
        }
    }

    // All cases, not drawn ones: each call of a take-in that can hang.
    #[test]
    fn a_take_in_that_hangs_names_its_text_only_while_its_store_change_runs() {
        let on_disk = "page block:p1\n2";
        for (call, before, stale, applies) in [
            ("read", 0, 0, false),
            ("mark", 0, 0, false),
            ("apply", 0, 0, true),
            ("read", 1, 1, false),
            ("apply", 1, 1, true),
        ] {
            let world = World {
                stale: Mutex::new(stale),
                hangs: Mutex::new(Some((call, before))),
                ..World::new(text(on_disk), &[(p1(), "1")])
            };
            let job = world.job(Job::TakeIn(file()), Some(&synced("page block:p1\n1", None)));
            let applying = job.given.applying.clone();
            let mut job = std::pin::pin!(job.finish());
            let polled = job.as_mut().poll(&mut Context::from_waker(Waker::noop()));
            assert!(polled.is_pending(), "{call} {before}");
            let text = applies.then(|| TakenText::Known(TextHash::of(on_disk)));
            assert_eq!(*applying.lock().expect("no panic"), text, "{call} {before}");
        }
    }

    // All cases, not drawn ones: the time limit goes by after the reads, or
    // after each call that changes something.
    #[test]
    fn a_job_changes_nothing_after_its_time_limit() {
        let writes = vec!["save", "slot", "record", "change"];
        // `first`: a page without a file, whose file is not on the disk.
        for (job, held, calls, first) in [
            (
                Job::TakeIn(file()),
                "1",
                vec!["keep", "record", "record", "apply"],
                false,
            ),
            (Job::WriteOut(p1()), "2", writes.clone(), false),
            (Job::WriteOut(p1()), "2", writes, true),
        ] {
            let on_disk = match job {
                _ if first => DiskSeen::Gone(GoneProof {
                    folder: String::new(),
                }),
                Job::TakeIn(_) => text("page block:p1\n3"),
                _ => text("page block:p1\n1"),
            };
            let mark = matches!(job, Job::TakeIn(_))
                .then(|| TakenText::Known(TextHash::of("another text")));
            let record = (!first).then(|| synced("page block:p1\n1", mark));
            let writes = matches!(job, Job::WriteOut(_));
            // A write also with the limit after its last call: no check
            // follows.
            let last = calls.len() + usize::from(writes);
            for time_for in (0..last).map(Some).chain([None]) {
                let world = World {
                    lands: Some(0),
                    time_for,
                    ..World::new(on_disk.clone(), &[(p1(), held)])
                };
                let end = world.run(job.clone(), record.as_ref());
                let done = world.calls.lock().expect("no panic").clone();
                let case = format!("{job:?}, time for {time_for:?}: {done:?}, {end:?}");
                let stops = time_for.filter(|n| *n < calls.len());
                assert_eq!(done, calls[..stops.unwrap_or(calls.len())], "{case}");
                assert_eq!(end.failed.is_some(), stops.is_some(), "{case}");
                if !writes {
                    continue;
                }
                // The write begins with the call `change`.
                let saved = done.contains(&"record");
                let begun = done.contains(&"change");
                let given = world.opened.lock().expect("no panic").clone();
                assert_eq!(given, end.opened, "{case}");
                assert_eq!(end.opened.is_some(), saved, "{case}");
                let open = end.opened.as_ref().is_some_and(|r| r.open_write.is_some());
                assert_eq!(open, begun, "{case}");
                if first && saved && !begun {
                    assert!(matches!(end.seen, Some(DiskSeen::Gone(_))), "{case}");
                }
            }
        }
    }

    // Example, not a PBT: the end of the store change is the whole input. Its
    // save reads this list after the end, and jobs beside it read it before.
    #[test]
    fn a_take_in_tells_which_line_it_deleted_until_its_save() {
        let line = EntityUri::block("m");
        for (lands, tells) in [(Some(0), true), (None, false)] {
            let world = World {
                format: &MarkedLines,
                lands,
                ..World::new(text("page block:p1\nstays {l}"), &[(p1(), "stays\none")])
            };
            let end = world.run(
                Job::TakeIn(file()),
                Some(&synced("page block:p1\nstays {l}\none {m}", None)),
            );
            let applied = world.applied.lock().expect("no panic").clone();
            let deletes = BlockWrite::Delete(line.clone());
            assert!(
                applied.iter().any(|c| c.writes.contains(&deletes)),
                "{applied:?} {end:?}"
            );
            let begun = world.begun.lock().expect("no panic").clone();
            assert_eq!(begun.deleted.contains(&line), tells, "{begun:?} {end:?}");
            assert_eq!(begun.landed, tells, "{begun:?} {end:?}");
        }
    }

    // Example, not a PBT: the record that a first write leaves when it stops
    // before its first step is the whole input. A program made the file
    // meanwhile, with or without the name of the page.
    #[test]
    fn a_take_in_beside_the_record_of_a_first_write_that_did_not_begin_deletes_nothing() {
        let left = FileRecord {
            base: Base::None,
            store: None,
            format: Some(PlainLines.version()),
            ..synced("", None)
        };
        for on_disk in ["x\ny", "page block:p1\n2"] {
            let world = World {
                lands: Some(0),
                ..World::new(text(on_disk), &[(p1(), "1")])
            };
            let end = world.run(Job::TakeIn(file()), Some(&left));
            let done = world.calls.lock().expect("no panic").clone();
            let applied = world.applied.lock().expect("no panic").clone();
            let case = format!("{on_disk:?}: {done:?}, {applied:?}, {end:?}");
            assert!(!done.contains(&"change"), "{case}");
            let deletes = applied
                .iter()
                .flat_map(|c| &c.writes)
                .any(|w| matches!(w, BlockWrite::Delete(_)));
            assert!(!deletes, "{case}");
        }
    }

    /// As [`PlainLines`], but Holon only reads it.
    struct OnlyRead;

    impl Format for OnlyRead {
        fn version(&self) -> FormatVersion {
            PlainLines.version()
        }

        fn writes(&self, _: &FileKey) -> bool {
            false
        }

        fn parse(&self, file: &FileKey, text: &str) -> Result<Parsed, Reason> {
            PlainLines.parse(file, text)
        }

        fn render(&self, _: &FileKey, _: &[StoredBlock]) -> Result<Rendered, Reason> {
            Err(Reason("Holon only reads this file".into()))
        }

        fn ids_in(&self, text: &str) -> BTreeSet<LineId> {
            page_ids(text)
        }

        fn follows(&self, file: &FileKey, text: &str) -> Follows {
            PlainLines.follows(file, text)
        }

        fn is_layout(&self, _: &str) -> bool {
            false
        }

        fn gives_id(&self, _: &FileKey, line: &LineId) -> bool {
            *line != EntityUri::block("n")
        }

        fn page_file(&self, titles: &[&str]) -> Result<FileKey, Reason> {
            PlainLines.page_file(titles)
        }

        fn collision_key(&self, file: &FileKey) -> String {
            file.as_str().to_string()
        }

        fn shipped(&self, _: &PageId) -> Option<Arc<str>> {
            None
        }
    }

    // All cases, not drawn ones: only counts which words the texts have.
    #[test]
    fn a_file_that_holon_only_reads_gets_the_kept_copies_of_one_that_it_writes() {
        let page = |lines: &str| format!("page block:p1\n{lines}");
        let mut met = BTreeSet::new();
        for on_disk in ["one", "two", "one two", "one\ntwo"] {
            for store in ["one", "two", "one two"] {
                for base in [None, Some("one"), Some("two"), Some("one two")] {
                    let mut record = synced(&page(base.unwrap_or_default()), None);
                    if base.is_none() {
                        record.base = Base::NotKnown(Reason("damaged".into()));
                    }
                    let plan = |format: &'static dyn Format| {
                        let world = World {
                            format,
                            first_look: true,
                            ..World::new(text(&page(on_disk)), &[(p1(), store)])
                        };
                        now(world.job(Job::TakeIn(file()), Some(&record)).read())
                            .expect("a plan")
                            .plan
                    };
                    let (written, read) = (plan(&PlainLines), plan(&OnlyRead));
                    let case = format!(
                        "file {on_disk:?}, store {store:?}, base {base:?}: {written:?}, {read:?}"
                    );
                    let file_alone = |copy: &KeptCopy| *copy.text == *page(on_disk);
                    // The text of the page is an older one of the file.
                    if !written.copies.iter().all(file_alone) {
                        assert!(read.marks.refusal.is_none(), "{case}");
                        assert!(read.copies.iter().all(file_alone), "{case}");
                        met.insert("no copy of the page");
                        continue;
                    }
                    assert_eq!(read.copies, written.copies, "{case}");
                    assert_eq!(read.act, written.act, "{case}");
                    if base == Some(store) {
                        assert!(read.copies.is_empty(), "{case}");
                        met.insert("an edit of the person");
                    }
                    if !read.copies.is_empty() {
                        met.insert("a text that the store lacks");
                    }
                }
            }
        }
        let all = [
            "a text that the store lacks",
            "an edit of the person",
            "no copy of the page",
        ];
        assert_eq!(met, BTreeSet::from(all));
    }

    // Assures that a page of an old vault takes the text that its file got
    // beside a closed app: no refusal, no copy, no note, and only a line that
    // the file did not bring stays. All cases, not drawn ones: which lines the
    // two texts have is the whole input.
    #[test]
    fn an_old_page_that_holon_only_reads_becomes_the_text_of_its_file() {
        let texts = [
            "one",
            "two",
            "one two",
            "one\ntwo",
            "two\none",
            "one\ntwo\nmine",
        ];
        let mut met = BTreeSet::new();
        for on_disk in &texts[..5] {
            for store in texts {
                let known = texts[..5].iter().map(|base| (false, false, Some(*base)));
                let without = [
                    (true, false, None),
                    (false, false, None),
                    (false, true, None),
                ];
                for (synced_before, deleted_before, base) in without.into_iter().chain(known) {
                    let mut record = synced("", None);
                    record.base = match base {
                        Some(base) => Base::Known {
                            text: format!("page block:p1\n{base}").into(),
                            stamp: None,
                        },
                        None => Base::NotKnown(Reason("damaged".into())),
                    };
                    if !synced_before {
                        record.store = None;
                    }
                    let world = World {
                        format: &OnlyRead,
                        first_look: true,
                        lacking: Some(match deleted_before {
                            true => |_| LineNow::Deleted,
                            false => |_| LineNow::NotHeld,
                        }),
                        ..World::new(text(&format!("page block:p1\n{on_disk}")), &[(p1(), store)])
                    };
                    let plan = now(world.job(Job::TakeIn(file()), Some(&record)).read())
                        .expect("a plan")
                        .plan;
                    let case = format!(
                        "file {on_disk:?}, store {store:?}, base {base:?}, {synced_before}, {deleted_before}: {plan:?}"
                    );
                    assert!(plan.marks.refusal.is_none(), "REFUSED {case}");
                    assert!(plan.copies.is_empty(), "COPY {case}");
                    let mine = BTreeSet::from([EntityUri::block("n")]);
                    let of_mine = |note: &LineNote| matches!(note, LineNote::Lacking { lines, .. } if *lines == mine);
                    let typed = store.lines().count() == 3;
                    assert_eq!(plan.notes.iter().any(of_mine), typed, "NOTE {case}");
                    assert!(plan.notes.iter().all(of_mine), "NOTE {case}");
                    let content = |b: StoredBlock| (b.block.id, b.block.content);
                    let lines = |text: &str| -> BTreeMap<LineId, String> {
                        blocks(&p1(), text)
                            .into_iter()
                            .skip(1)
                            .map(content)
                            .collect()
                    };
                    let mut page = lines(store);
                    let writes = match &plan.act {
                        Act::Nothing => Vec::new(),
                        Act::Store(change) => change.writes.clone(),
                        act => panic!("{act:?} {case}"),
                    };
                    for write in writes {
                        match write {
                            BlockWrite::Create { block, .. } => {
                                met.insert("a new line");
                                page.extend([content(*block)]);
                            }
                            BlockWrite::Delete(line) => {
                                met.insert("a line that went");
                                page.remove(&line);
                            }
                            BlockWrite::SetField {
                                block,
                                value: Some(holon_api::Value::String(new)),
                                ..
                            } => {
                                met.insert("another word");
                                page.insert(block, new);
                            }
                            write => panic!("{write:?} {case}"),
                        }
                    }
                    let mut wanted = lines(on_disk);
                    let mine = EntityUri::block("n");
                    if let Some(typed) = lines(store).remove(&mine) {
                        wanted.insert(mine, typed);
                    }
                    assert_eq!(page, wanted, "PAGE {case}");
                }
            }
        }
        let all = ["a new line", "a line that went", "another word"];
        assert_eq!(met, BTreeSet::from(all));
    }

    // Assures that the last synced text, which a look read before an edit and
    // which goes first, puts no old value over a newer one of the store and
    // takes no line away. All cases, not drawn ones: the three texts are the
    // whole input.
    #[test]
    fn the_synced_text_that_goes_before_an_edit_changes_no_value_in_the_store() {
        const TEXTS: [&str; 5] = ["one", "two", "one\ntwo", "two\none", "one\nmine"];
        for case in 0..TEXTS.len().pow(3) * 2 {
            let text_no = |place: u32| TEXTS[case / 2 / TEXTS.len().pow(place) % TEXTS.len()];
            let (synced_text, store, edit) = (text_no(0), text_no(1), text_no(2));
            if synced_text == edit {
                continue;
            }
            let of_file = |lines: &str| format!("page\n{lines}");
            let DiskSeen::Text(read) = text(&of_file(synced_text)) else {
                panic!("a text")
            };
            let world = World {
                format: &OnlyRead,
                first_look: case % 2 == 0,
                lands: Some(0),
                ..World::new(text(&of_file(edit)), &[(p1(), store)])
            };
            let mut job = world.job(
                Job::TakeIn(file()),
                Some(&synced(&of_file(synced_text), None)),
            );
            job.given.read_before = Some(read.clone());
            let end = now(job.finish());
            let case = format!("{synced_text:?}, store {store:?}, edit {edit:?}: {end:?}");
            assert_eq!(end.read_before, Some(TextHash::of(&read.text)), "{case}");
            let applied = world.applied.lock().expect("no panic");
            // A line that only the file has comes to the page.
            let of_the_file = |write: &BlockWrite| matches!(write, BlockWrite::Create { block, .. } if synced_text.lines().any(|line| line == block.block.content));
            let mut writes = applied.iter().flat_map(|change| &change.writes);
            assert!(writes.all(of_the_file), "{case}, {applied:?}");
            let changes = &end.after.as_ref().expect("no failure").changes;
            let is_base = |c: &RecordChange| matches!(c, RecordChange::Record(r) if known_text(&r.base).is_some_and(|t| *t == *read.text));
            assert!(changes.iter().any(is_base), "{case}");
        }
    }

    // Assures the way over two edits: a line that the first one took out comes
    // back with the second one's text, without a copy or a note, also when
    // another device brought the first edit to the store and this one's record
    // does not know it. That edit looks like one made in Holon, so a line that
    // it changed and the second one took out stays, with a note. All cases, not
    // drawn ones: the three texts are the whole input.
    #[test]
    fn a_line_that_is_back_in_a_file_that_holon_only_reads_has_no_copy_and_no_note() {
        const TEXTS: [&str; 4] = ["one", "two", "one\ntwo", "two\none"];
        let mut back = 0;
        for case in 0..TEXTS.len().pow(3) {
            let [first, short, again] = [case / 16, case / 4 % 4, case % 4].map(|i| TEXTS[i]);
            let mut hidden = BTreeMap::new();
            for (n, (base, store, on_disk)) in [
                (first, first, short),
                (first, short, again),
                (short, short, again),
            ]
            .into_iter()
            .enumerate()
            {
                let world = World {
                    format: &OnlyRead,
                    lacking: Some(|_| LineNow::Deleted),
                    ..World::new(text(&format!("page block:p1\n{on_disk}")), &[(p1(), store)])
                };
                let record = synced(&format!("page block:p1\n{base}"), None);
                let mut job = world.job(Job::TakeIn(file()), Some(&record));
                job.given.hidden = Arc::new(hidden.clone());
                let plan = now(job.read()).expect("a plan").plan;
                let case = format!("{first:?} -> {short:?} -> {again:?}, step {n}: {plan:?}");
                assert!(plan.copies.is_empty(), "COPY {case}");
                let [old, held, saved] = [base, store, on_disk].map(|text| {
                    let lines = blocks(&p1(), text).into_iter().skip(1);
                    BTreeMap::from_iter(lines.map(|b| (b.block.id, b.block.content)))
                });
                let edited = held.iter().filter_map(|(id, text)| {
                    let changed = old.get(id).is_some_and(|old| old != text);
                    (changed && !saved.contains_key(id)).then_some(id)
                });
                let told = plan.notes.iter().map(|note| match note {
                    LineNote::PutBack { line, .. } => line,
                    note => panic!("{note:?} NOTE {case}"),
                });
                assert_eq!(Vec::from_iter(told), Vec::from_iter(edited), "NOTE {case}");
                if let Act::Store(change) = &plan.act {
                    for write in &change.writes {
                        if let BlockWrite::Create { block, .. } = write {
                            let mut new = blocks(&p1(), on_disk).into_iter();
                            let new = new.find(|b| b.block.id == block.block.id);
                            let new = new.expect("a line").block.content;
                            assert_eq!(block.block.content, new, "{case}");
                            back += usize::from(hidden.contains_key(&block.block.id));
                        }
                    }
                }
                if n == 0 {
                    let rows = plan.marks.hidden.into_iter();
                    hidden = rows.map(|row| (row.line.clone(), row)).collect();
                }
            }
        }
        assert!(back > 0, "no line came back");
    }

    // Example, not a PBT: if the page has a file already is the whole input.
    #[test]
    fn a_page_whose_file_holon_cannot_write_is_refused_when_it_has_no_file() {
        let gone = DiskSeen::Gone(crate::file_port::GoneProof {
            folder: String::new(),
        });
        let world = World {
            format: &OnlyRead,
            ..World::new(gone, &[(p1(), "1")])
        };
        let end = world.run(Job::WriteOut(p1()), None);
        assert!(
            matches!(&end.refused, Some(Cause::NoPath(why)) if why.0.contains("a.org")),
            "{end:?}"
        );
        assert!(end.failed.is_none() && end.after.is_some(), "{end:?}");

        let base = "page block:p1\n1";
        let world = World {
            format: &OnlyRead,
            ..World::new(text(base), &[(p1(), "2")])
        };
        let end = world.run(Job::WriteOut(p1()), Some(&synced(base, None)));
        assert!(end.refused.is_none() && end.failed.is_none(), "{end:?}");
    }

    /// The row of a line that Holon deleted. These stores lack some lines of
    /// the last sync, so many jobs save such rows.
    fn is_empty_row(change: &RecordChange) -> bool {
        matches!(change, RecordChange::Hidden(row) if row.fields.is_empty())
    }

    fn new_record(end: &JobEnd) -> FileRecord {
        let after = end.after.as_ref().unwrap_or_else(|| panic!("{end:?}"));
        let changes = after.changes.iter().filter(|c| !is_empty_row(c));
        match &changes.collect::<Vec<_>>()[..] {
            [RecordChange::Record(record)] => (**record).clone(),
            _ => panic!("{end:?}"),
        }
    }

    fn rewrite(record: &FileRecord) -> Job {
        let refusal = record.refusal.as_ref().expect("a refused text");
        let saw = Versions {
            file: refusal.saw,
            page: refusal.page,
        };
        let answer = Answer {
            choice: Choice::RewriteFromStore,
            saw,
            by: By::User,
        };
        Job::Answer(Asked::File(file()), answer)
    }

    // Example, not a PBT: `World::run` checks the versions of each record.
    #[test]
    fn a_first_write_that_gets_no_slot_names_no_version_of_the_store() {
        let gone = DiskSeen::Gone(GoneProof {
            folder: String::new(),
        });
        let world = World {
            no_slot: Some(Failure::Never(Reason("no right".into()))),
            ..World::new(gone, &[(p1(), "1")])
        };
        let mut record = None;
        for _ in 0..2 {
            let refused = new_record(&world.run(Job::WriteOut(p1()), record.as_ref()));
            let cause = refused.refusal.as_ref().map(|r| &r.cause);
            assert!(matches!(cause, Some(Cause::DiskRefuses(_))), "{refused:?}");
            record = Some(refused);
        }
    }

    // All cases, not drawn ones: if the page had a file, and what the read
    // after the write says.
    #[test]
    fn a_new_file_that_meets_another_one_is_refused_only_when_no_read_shows_that_one() {
        let gone = DiskSeen::Gone(GoneProof {
            folder: String::new(),
        });
        let base = "page block:p1\n1";
        let went = FileRecord {
            open_write: Some(OpenWrite {
                change: FileChange::New {
                    path: file(),
                    text: base.into(),
                },
                lines: Default::default(),
                slot: SlotName("old slot".into()),
            }),
            ..synced(base, None)
        };
        for record in [None, Some(&went)] {
            for look in [
                gone.clone(),
                text("another text"),
                DiskSeen::Unreadable(Reason("no right".into())),
            ] {
                let world = World {
                    not_new: Some(look.clone()),
                    alone: true,
                    ..World::new(gone.clone(), &[(p1(), "1")])
                };
                let end = world.run(Job::WriteOut(p1()), record);
                let case = format!("{record:?}, {look:?}: {end:?}");
                assert_eq!(end.seen, Some(look.clone()), "{case}");
                assert_eq!(end.failed, None, "{case}");
                let new = new_record(&end);
                // Without the open write the absent file would delete the page.
                assert_eq!(new.open_write.is_some(), record.is_some(), "{case}");
                match new.refusal.map(|r| r.cause) {
                    Some(Cause::DiskRefuses(why)) => {
                        assert!(look == gone && why.0.contains("cannot read it"), "{case}")
                    }
                    cause => assert!(cause.is_none() && look != gone, "{case}"),
                }
            }
        }
    }

    // Not drawn: one state, a person takes the file away beside the write.
    #[test]
    fn a_write_at_a_path_that_a_person_emptied_makes_no_file_and_is_no_refusal() {
        let base = "page block:p1\n1";
        let gone = DiskSeen::Gone(GoneProof {
            folder: String::new(),
        });
        let world = World {
            not_new: Some(gone.clone()),
            ..World::new(text(base), &[(p1(), "2")])
        };
        let record = synced(base, None);
        let end = world.run(Job::WriteOut(p1()), Some(&record));
        assert_eq!(end.seen, Some(gone.clone()), "{end:?}");
        let left = new_record(&end);
        assert_eq!((&left.refusal, &left.open_write), (&None, &None), "{end:?}");
        assert_eq!(left.base, record.base, "{end:?}");
        for job in [Job::WriteOut(p1()), Job::TakeIn(file())] {
            let next = World::new(gone.clone(), &[(p1(), "2")]);
            let end = next.run(job, Some(&left));
            assert_eq!(*next.disk.lock().expect("no panic"), gone, "{end:?}");
        }
    }

    // All cases, not drawn ones: page or slot, and the times of the saves next
    // to the one of the text.
    #[test]
    fn a_slot_text_gives_way_to_the_value_of_a_slot_that_was_saved_later() {
        const SYNCED: &str = "page block:p1\n1";
        const HELD: &str = "page block:p1\n7";
        const NOW: &str = "page block:p1\n8";
        let saved = shown(NOW).stamp;
        let at = |ns| Stamp {
            modified_ns: saved.modified_ns + ns,
            ..saved
        };
        let other = |taken: i128, decided: i128| SlotRow {
            name: SlotName(format!("other{taken}")),
            old: Base::Known {
                text: HELD.into(),
                stamp: Some(at(taken)),
            },
            decided: (at(decided), TextHash::of(HELD)),
            changed: Some(WallTime(0)),
            ..slot_row(HELD)
        };
        for (slots, later) in [
            (vec![other(-1, -1)], false),
            (vec![other(0, 0)], false),
            (vec![other(1, 1)], true),
            (vec![other(-1, -1), other(1, 1)], true),
            (vec![other(1, 1), other(-1, -1)], true),
            // Its later text was put aside.
            (vec![other(-1, 1)], false),
        ] {
            let in_slot = World {
                slot: Some((slot_row(SYNCED), NOW)),
                ..World::new(text(SYNCED), &[(p1(), "7")])
            };
            let in_page = World::new(text(NOW), &[(p1(), "7")]);
            let take_slot = Job::TakeSlot(SlotName("slot".into()));
            for (world, job) in [(in_slot, take_slot), (in_page, Job::TakeIn(file()))] {
                // The later slot can show the value without an edit of it, so
                // an edit in the page stands.
                let later = later && matches!(job, Job::TakeSlot(_));
                let case = format!("{job:?}, {slots:?}");
                let world = World {
                    slots: slots.clone(),
                    ..world
                };
                let plan = now(world.job(job, Some(&synced(SYNCED, None))).read())
                    .expect("a plan")
                    .plan;
                assert_eq!(writes(&plan).is_empty(), later, "{case}: {plan:?}");
                let loser = if later { NOW } else { HELD };
                assert_eq!(copies(&plan), [loser], "{case}: {plan:?}");
            }
        }
    }

    /// The word of the page is the one of the last sync, so only the time of
    /// its save says that a person wrote it after the slot.
    #[test]
    fn a_slot_text_keeps_the_word_of_a_page_that_was_saved_later() {
        const SYNCED: &str = "page block:p1\n5";
        const LATE: &str = "page block:p1\n6";
        let saved = shown(LATE).stamp;
        let taken_in = Some(StoreVersion("0".into()));
        for (after, store, kept) in [
            (None, &taken_in, false),
            (Some(-1), &taken_in, false),
            (Some(0), &taken_in, false),
            (Some(1), &taken_in, true),
            (Some(1), &None, false),
        ] {
            let row = SlotRow {
                store: store.clone(),
                ..slot_row(SYNCED)
            };
            let record = FileRecord {
                saved: after.map(|ns| Stamp {
                    modified_ns: saved.modified_ns + ns,
                    ..saved
                }),
                ..synced(SYNCED, None)
            };
            let world = World {
                slot: Some((row, LATE)),
                ..World::new(text(SYNCED), &[(p1(), "5")])
            };
            let job = Job::TakeSlot(SlotName("slot".into()));
            let plan = now(world.job(job, Some(&record)).read())
                .expect("a plan")
                .plan;
            assert_eq!(writes(&plan).len(), 1, "{after:?} {store:?}: {plan:?}");
            let copy: &[&str] = if kept { &[SYNCED] } else { &[] };
            assert_eq!(copies(&plan), copy, "{after:?} {store:?}: {plan:?}");
        }
    }

    /// The slot brought 6 over the 5 of the last sync, then the page is read.
    // All cases, not drawn ones.
    #[test]
    fn a_word_that_the_page_was_saved_with_after_the_slot_goes_to_a_copy() {
        let page = |word: &str| format!("page block:p1\n{word}");
        let saved = shown("").stamp.modified_ns;
        let mut kept = 0;
        for bits in 0..8 {
            let [write_out, later, replaced] = [1, 2, 4].map(|b| bits & b != 0);
            let words: &[&str] = if write_out { &["5"] } else { &["5", "6", "7"] };
            for word in words {
                let on_disk = page(word);
                let plan = |over: bool| {
                    let mut record = synced(&page("5"), None);
                    record.base = Base::Known {
                        text: page("5").into(),
                        stamp: Some(Stamp {
                            modified_ns: saved - 9,
                            ..shown("").stamp
                        }),
                    };
                    if over {
                        let slot = saved - i128::from(later);
                        record.over = BTreeMap::from([(EntityUri::block("l"), slot)]);
                    }
                    let store = if replaced { "6" } else { "5" };
                    let world = World::new(text(&on_disk), &[(p1(), store)]);
                    let job = if write_out {
                        Job::WriteOut(p1())
                    } else {
                        Job::TakeIn(file())
                    };
                    now(world.job(job, Some(&record)).read())
                        .expect("a plan")
                        .plan
                };
                let case = format!("{word}, {write_out} {later} {replaced}");
                let (with, without) = (plan(true), plan(false));
                assert_eq!(writes(&with), writes(&without), "{case}");
                if *word == "5" && later && replaced {
                    assert_eq!(copies(&with), [&*on_disk], "{case}");
                    assert_eq!(copies(&without), [""; 0], "{case}");
                    kept += 1;
                } else {
                    assert_eq!(copies(&with), copies(&without), "{case}");
                }
            }
        }
        assert_eq!(kept, 2);
    }

    // All cases, not drawn ones: only which words the slot lacks counts.
    #[test]
    fn a_slot_names_a_line_only_when_a_word_of_it_goes() {
        let page = |words: &str| format!("page block:p1\n{words}");
        for (words, names) in [("5", true), ("7", true), ("5 6 7", false), ("5 6", false)] {
            let world = World {
                slot: Some((slot_row("page block:p1\n5 6"), page(words).leak())),
                ..World::new(text("page block:p1\n5 6"), &[(p1(), "5 6")])
            };
            let job = Job::TakeSlot(SlotName("slot".into()));
            let record = synced("page block:p1\n5 6", None);
            let plan = now(world.job(job, Some(&record)).read())
                .expect("a plan")
                .plan;
            let over = Vec::from_iter(plan.marks.over.keys().cloned());
            let named = if names {
                vec![EntityUri::block("l")]
            } else {
                vec![]
            };
            assert_eq!(over, named, "{words}: {plan:?}");
            assert_eq!(writes(&plan).is_empty(), words == "5 6", "{words}");
        }
    }

    /// Holon wrote 7 over the 2 that the slot holds. The person saves 2 in the
    /// page again, and then the slot brings a 5.
    #[test]
    fn an_edit_in_a_slot_gives_way_to_its_old_text_that_the_page_brought_back() {
        const OLD: &str = "page block:p1\n2";
        const SYNCED: &str = "page block:p1\n7";
        const LATE: &str = "page block:p1\n5";
        const NEW: &str = "page block:p1\n3";
        for (base, in_page, stands) in [(SYNCED, OLD, true), (SYNCED, NEW, true), (OLD, OLD, false)]
        {
            // The second try after a stop: the store has the text already.
            for in_store in ["7", &in_page[in_page.len() - 1..]] {
                let case = format!("{base:?}, {in_page:?}, store {in_store}");
                let world = World {
                    lands: Some(0),
                    slots: vec![slot_row(OLD)],
                    ..World::new(text(in_page), &[(p1(), in_store)])
                };
                let end = world.run(Job::TakeIn(file()), Some(&synced(base, None)));
                let after = end.after.expect("nothing failed");
                let row = after.changes.iter().find_map(|c| match c {
                    RecordChange::Slot(row) => Some(row.clone()),
                    _ => None,
                });
                let brought = (base, in_page) == (SYNCED, OLD);
                assert_eq!(row.is_some(), brought, "{case}: {:?}", after.changes);
                let world = World {
                    slot: Some((row.unwrap_or_else(|| slot_row(OLD)), LATE)),
                    ..World::new(text(in_page), &[(p1(), &in_page[in_page.len() - 1..])])
                };
                let job = Job::TakeSlot(SlotName("slot".into()));
                let record = synced(in_page, None);
                let plan = now(world.job(job, Some(&record)).read())
                    .expect("a plan")
                    .plan;
                assert_eq!(writes(&plan).is_empty(), stands, "{case}: {plan:?}");
                assert_eq!(copies(&plan) == [LATE], stands, "{case}: {plan:?}");
            }
        }
    }

    // One fixed case: the order of three saves.
    #[test]
    fn a_slot_text_that_is_saved_again_without_a_change_is_no_later_value() {
        const SYNCED: &str = "page block:p1\n1";
        const HELD: &str = "page block:p1\n7";
        const NOW: &str = "page block:p1\n8";
        let at = |modified_ns| Stamp {
            modified_ns,
            ..shown("").stamp
        };
        let taken = SlotRow {
            name: SlotName("other".into()),
            old: Base::Known {
                text: HELD.into(),
                stamp: Some(at(2)),
            },
            decided: (at(2), TextHash::of(HELD)),
            changed: Some(WallTime(0)),
            ..slot_row(HELD)
        };
        let record = synced(SYNCED, None);
        let again = World {
            slot: Some((taken.clone(), HELD)),
            slot_saved: 320,
            ..World::new(text(SYNCED), &[(p1(), "7")])
        };
        let end = again.run(Job::TakeSlot(taken.name.clone()), Some(&record));
        let after = end.after.as_ref().expect("nothing failed");
        let row = after.changes.iter().find_map(|c| match c {
            RecordChange::Slot(row) => Some(row.clone()),
            _ => None,
        });
        let row = row.expect("the text is decided");
        assert_eq!(row.decided, (at(320), TextHash::of(HELD)));

        let between = World {
            slot: Some((slot_row(SYNCED), NOW)),
            slot_saved: 310,
            slots: vec![row],
            ..World::new(text(SYNCED), &[(p1(), "7")])
        };
        let job = Job::TakeSlot(SlotName("slot".into()));
        let plan = now(between.job(job, Some(&record)).read())
            .expect("a plan")
            .plan;
        assert_eq!(writes(&plan).len(), 1, "{plan:?}");
        assert_eq!(copies(&plan), [HELD], "{plan:?}");
    }

    // All cases, not drawn ones: the times next to the one of the text.
    #[test]
    fn a_slot_text_newer_than_a_text_that_waits_in_another_slot_is_not_taken_in() {
        const SYNCED: &str = "page block:p1\n1";
        let read = shown("page block:p1\n2");
        let saved = read.stamp.modified_ns;
        for (other_save, damaged, moved) in [
            (None, false, false),
            (Some(saved + 1), false, false),
            (Some(saved), false, false),
            (Some(saved - 1), false, true),
            // Its job waits for the repair of the page and reads again then.
            (Some(saved - 1), true, false),
        ] {
            let world = World {
                other_save,
                damaged,
                slot: Some((slot_row(SYNCED), "page block:p1\n2")),
                ..World::new(text(SYNCED), &[(p1(), "1")])
            };
            let end = world.run(
                Job::TakeSlot(SlotName("slot".into())),
                Some(&synced(SYNCED, None)),
            );
            let case = format!("{other_save:?}, damaged {damaged}: {end:?}");
            let this = (read.stamp, TextHash::of(&read.text));
            assert_eq!(end.slot_moved, moved.then_some(this), "{case}");
            if moved {
                let after = end.after.as_ref().expect("nothing failed");
                assert!(after.changes.is_empty() && after.store.is_empty(), "{case}");
                let saved = world.saved.lock().expect("no panic");
                assert!(saved.is_empty() && end.kept.is_empty(), "{case}");
            }
        }
    }

    // All cases, not drawn ones: the input is a few closed lists.
    #[test]
    fn a_refused_first_take_in_names_the_page_of_its_text() {
        for (head, line) in [
            ("page block:p1", "new"),
            ("page", "new"),
            ("garbled", "new"),
        ] {
            for cut in [false, true] {
                for held in [None, Some("old"), Some("bad")] {
                    for by_path_held in [false, true] {
                        let shown = shown(&format!("{head}\n{line}"));
                        let disk = if cut {
                            DiskSeen::CutInLetter(shown)
                        } else {
                            DiskSeen::Text(shown)
                        };
                        let mut pages: Vec<_> = held.map(|line| (p1(), line)).into_iter().collect();
                        pages.extend(by_path_held.then(|| (page_of_file(&file()), "old")));
                        let end = World::new(disk, &pages).run(Job::TakeIn(file()), None);
                        let case = format!("{head}, cut {cut}, {held:?}, {by_path_held}: {end:?}");
                        let record = new_record(&end);
                        let refusal = record.refusal.expect(&case);
                        // The text of Holon that loses needs a copy.
                        let of_holon = head == "page block:p1" && !cut && held == Some("bad");
                        assert!(refusal.saw.is_some(), "{case}");
                        assert!(
                            match refusal.cause {
                                Cause::CannotWrite(_) => of_holon,
                                Cause::CutInLetter => cut,
                                Cause::NoPage(_) => !cut && !of_holon,
                                _ => false,
                            },
                            "{case}"
                        );
                        let (page, has_state) = match head {
                            "page block:p1" => (p1(), held.is_some()),
                            // The end of a cut text could name the page.
                            "page" => (page_of_file(&file()), by_path_held && !cut),
                            _ => (page_of_file(&file()), false),
                        };
                        assert_eq!(
                            (record.page, refusal.page.is_some()),
                            (page, has_state),
                            "{case}"
                        );
                    }
                }
            }
        }
    }

    // All cases, not drawn ones: a name of each kind that a line holds itself,
    // and one that it does not.
    #[test]
    fn a_property_with_the_name_of_a_field_is_refused_and_named() {
        for (name, is_refused) in [
            ("p", false),
            ("content", true),
            ("marks", true),
            ("collapsed", true),
            ("tags", true),
            ("parent_id", true),
        ] {
            let on_disk = format!("page block:p1\nline {name}=x {{l}}");
            let world = World {
                format: &MarkedLines,
                lands: Some(0),
                ..World::new(text(&on_disk), &[(p1(), "line")])
            };
            let record = synced("page block:p1\nline {l}", None);
            let end = world.run(Job::TakeIn(file()), Some(&record));
            let cause = new_record(&end).refusal.map(|r| r.cause);
            let named = matches!(
                &cause,
                Some(Cause::NoPage(Reason(why))) if why.contains(&format!("{name:?}"))
            );
            assert_eq!(named, is_refused, "{name}: {end:?}");
            let calls = world.calls.lock().expect("no panic").clone();
            assert_eq!(calls.contains(&"apply"), !is_refused, "{name}: {calls:?}");
        }
    }

    // All cases, not drawn ones: each job, with and without its record, with
    // each mark of the record, and with each edit of the file.
    #[test]
    fn a_damaged_page_changes_nothing_and_the_net_is_told_its_block() {
        const SYNCED: &str = "page block:p1\n1 {l}\n2 {m}";
        let refused = new_record(
            &World::new(text("garbled"), &[(p1(), "1\n2")])
                .run(Job::TakeIn(file()), Some(&synced(SYNCED, None))),
        );
        for on_disk in [
            SYNCED,
            "page block:p1\n5 {l}\n2 {m}",
            "page block:p1\n2 {m}",
            "page block:p1\n",
            "garbled",
        ] {
            for (mark, _) in marks(on_disk) {
                let record = synced(SYNCED, mark);
                let opened = FileRecord {
                    open_write: Some(exchange(SYNCED, "page block:p1\n3 {l}")),
                    ..record.clone()
                };
                for (job, record) in [
                    (Job::TakeIn(file()), Some(&record)),
                    (Job::TakeIn(file()), Some(&opened)),
                    (Job::TakeIn(file()), None),
                    (Job::TakeSlot(SlotName("slot".into())), Some(&record)),
                    (Job::WriteOut(p1()), Some(&record)),
                    (Job::WriteOut(p1()), Some(&opened)),
                    (Job::WriteOut(p1()), None),
                    (rewrite(&refused), Some(&refused)),
                ] {
                    let world = |damaged| World {
                        format: &MarkedLines,
                        lands: Some(0),
                        slot: matches!(job, Job::TakeSlot(_)).then(|| (slot_row(SYNCED), on_disk)),
                        damaged,
                        ..World::new(text(on_disk), &[(p1(), "1\n2")])
                    };
                    let damaged = world(true);
                    let end = damaged.run(job.clone(), record);
                    let case = format!("{job:?}, {on_disk:?}, {record:?}: {end:?}");
                    assert_eq!(
                        *damaged.disk.lock().expect("no panic"),
                        text(on_disk),
                        "{case}"
                    );
                    assert_eq!(*damaged.changes.lock().expect("no panic"), 1, "{case}");
                    assert_eq!(*damaged.saved.lock().expect("no panic"), [], "{case}");
                    assert!(end.kept.is_empty() && end.refused.is_none(), "{case}");
                    // The user learns that the answer did nothing.
                    let answer = matches!(job, Job::Answer(..));
                    assert_eq!(
                        (&end.after, end.failed.is_some()),
                        (&(!answer).then(After::default), answer),
                        "{case}"
                    );
                    // A new file that is no page does not name its page.
                    let page = if record.is_none()
                        && on_disk == "garbled"
                        && matches!(job, Job::TakeIn(_))
                    {
                        page_of_file(&file())
                    } else {
                        p1()
                    };
                    let block = (
                        EntityUri::block("l"),
                        Reason("its values are cut off".into()),
                    );
                    let told = |end: JobEnd| end.page_seen.map(|p| (p.page, p.damaged));
                    assert_eq!(told(end), Some((page.clone(), Some(block))), "{case}");
                    // The store of this world takes no deletion.
                    if on_disk.starts_with("page") && !on_disk.contains("{l}") {
                        continue;
                    }
                    let whole = world(false).run(job.clone(), record);
                    assert_eq!(told(whole), Some((page, None)), "{case}");
                }
            }
        }
    }

    /// The choices of the question that this record makes the net ask.
    /// After a look at the file: a loaded refusal is told only then.
    fn choices(disk: &DiskSeen, record: FileRecord) -> Vec<Choice> {
        let loaded = Loaded {
            files: vec![record],
            ..Loaded::default()
        };
        let start = Now {
            awake: Duration::ZERO,
            wall: WallTime(0),
        };
        let (mut sync, effects) = FileSync::start(loaded, &MarkedLines, start);
        let look = effects.iter().find(|e| matches!(e.work, Work::Look(_)));
        let names = match disk {
            DiskSeen::Text(shown) | DiskSeen::CutInLetter(shown) => {
                Some(names_of(&MarkedLines, &file(), &shown.text))
            }
            _ => None,
        };
        let seen = End::Look {
            disk: disk.clone(),
            names,
        };
        sync.step(Event::Ended(look.expect("a look").id, Ended(seen)), start);
        asked(&sync)
    }

    fn asked(sync: &FileSync) -> Vec<Choice> {
        let questions = sync.notices().into_iter().filter_map(|n| n.question);
        questions.flat_map(|q| q.choices).collect()
    }

    /// The reason names this line and no other one.
    fn names(cause: Option<&Cause>, line: &str) -> bool {
        matches!(cause, Some(Cause::CannotWrite(Reason(why)))
            if ["l", "m"].map(|l| why.contains(&format!("block:{l} "))) == ["l", "m"].map(|l| l == line))
    }

    // All cases, not drawn ones: each job that renders a text of Holon, which
    // of two lines the format cannot hold, and if it cannot write or not read
    // it.
    #[test]
    fn a_line_of_holon_that_the_format_cannot_hold_is_named_without_a_question() {
        let synced_with = |lines: &str| format!("page block:p1\n{lines}");
        for (line, base, edited, bad, torn) in [
            ("l", "old\nx", "new\nx", "bad\nx", "torn\nx"),
            ("m", "x\nold", "x\nnew", "x\nbad", "x\ntorn"),
        ] {
            let record = synced(&synced_with(base), None);
            for held in [bad, torn] {
                let world = |disk: &str| World {
                    lands: Some(0),
                    ..World::new(text(disk), &[(p1(), held)])
                };
                let end = world(&synced_with(base)).run(Job::WriteOut(p1()), Some(&record));
                let written = new_record(&end);
                let cause = written.refusal.as_ref().map(|r| &r.cause);
                assert!(names(cause, line), "write, {held:?}: {end:?}");
                assert_eq!(
                    choices(&text(&synced_with(base)), written),
                    [],
                    "write, {held:?}: {end:?}"
                );

                let gone = World::new(
                    DiskSeen::Gone(GoneProof {
                        folder: String::new(),
                    }),
                    &[(p1(), held)],
                );
                let end = gone.run(Job::WriteOut(p1()), None);
                assert!(
                    names(end.refused.as_ref(), line),
                    "first write, {held:?}: {end:?}"
                );

                let garbled = world("garbled");
                let refused = new_record(&garbled.run(Job::TakeIn(file()), Some(&record)));
                let cause = refused.refusal.as_ref().map(|r| &r.cause);
                assert!(matches!(cause, Some(Cause::NoPage(_))), "{refused:?}");
                assert_eq!(
                    choices(&text("garbled"), refused.clone()),
                    [Choice::RewriteFromStore]
                );
                let answered = new_record(&garbled.run(rewrite(&refused), Some(&refused)));
                let cause = answered.refusal.as_ref().map(|r| &r.cause);
                assert!(names(cause, line), "rewrite, {held:?}: {answered:?}");
                assert_eq!(choices(&text("garbled"), answered), [], "rewrite, {held:?}");
            }

            let world = |disk: &str| World {
                lands: Some(0),
                ..World::new(text(disk), &[(p1(), bad)])
            };
            let conflict = world(&synced_with(edited));
            let not_known = FileRecord {
                base: Base::NotKnown(Reason("damaged".into())),
                ..record.clone()
            };
            let taken = new_record(&conflict.run(Job::TakeIn(file()), Some(&not_known)));
            let cause = taken.refusal.as_ref().map(|r| &r.cause);
            assert!(names(cause, line), "take-in: {taken:?}");
            assert_eq!(choices(&text(&synced_with(edited)), taken), [], "take-in");

            let emptied = world("page block:p1\n");
            let refused = new_record(&emptied.run(Job::TakeIn(file()), Some(&not_known)));
            let Job::Answer(about, answer) = rewrite(&refused) else {
                unreachable!("an answer")
            };
            let accept = Answer {
                choice: Choice::AcceptRemoval,
                ..answer
            };
            let answered = new_record(&emptied.run(Job::Answer(about, accept), Some(&refused)));
            let cause = answered.refusal.as_ref().map(|r| &r.cause);
            assert!(names(cause, line), "removal: {answered:?}");
            assert_eq!(choices(&text("page block:p1\n"), answered), [], "removal");

            // A slot has no refusal: its text stays there, and a copy is kept.
            let row = slot_row(&synced_with(base));
            let slot = World {
                slot: Some((row.clone(), edited_page(line))),
                ..world(&synced_with(base))
            };
            let end = slot.run(Job::TakeSlot(row.name), Some(&record));
            assert_eq!((end.kept.len(), &end.refused), (1, &None), "slot: {end:?}");
            let changes = &end.after.as_ref().expect("an end").changes;
            assert!(
                !changes.iter().any(|c| matches!(c, RecordChange::Record(_))),
                "slot: {end:?}"
            );
            assert!(!slot.calls.lock().expect("no panic").contains(&"apply"));
        }

        // The store refuses a text of the file.
        let world = World::new(text("page block:p1\nnew"), &[(p1(), "old")]);
        let record = synced("page block:p1\nold", None);
        let refused = new_record(&world.run(Job::TakeIn(file()), Some(&record)));
        let cause = refused.refusal.as_ref().map(|r| &r.cause);
        assert!(matches!(cause, Some(Cause::NoPage(_))), "{refused:?}");
        assert_eq!(
            choices(&text("page block:p1\nnew"), refused),
            [Choice::RewriteFromStore]
        );
    }

    // All cases, not drawn ones: the input is a few closed lists. The next job
    // is a take-in: the net starts one for a file with a refusal after an edit
    // of Holon. The job that refused changed the record, so the net no longer
    // says that the cut text stood before.
    #[test]
    fn a_refusal_that_a_line_of_holon_cannot_be_written_goes_when_it_can() {
        const BASE: &str = "page block:p1\nold\nx";
        let files = [
            (
                "cut, not the last sync",
                DiskSeen::CutInLetter(shown("page block:p1\nnew\nx")),
            ),
            ("cut, the last sync", DiskSeen::CutInLetter(shown(BASE))),
            ("garbled", text("garbled")),
            ("edited", text("page block:p1\nnew\nx")),
            ("without lines", text("page block:p1\n")),
            (
                "unreadable",
                DiskSeen::Unreadable(Reason("no right".into())),
            ),
            (
                "gone",
                DiskSeen::Gone(GoneProof {
                    folder: String::new(),
                }),
            ),
        ];
        let not_known = FileRecord {
            base: Base::NotKnown(Reason("damaged".into())),
            ..synced(BASE, None)
        };
        let starts = [None, Some(synced(BASE, None)), Some(not_known)];
        let answer = |refused: &FileRecord, choice: Choice| {
            let Job::Answer(about, answer) = rewrite(refused) else {
                unreachable!("an answer")
            };
            Job::Answer(about, Answer { choice, ..answer })
        };
        let refusal_after = |end: &JobEnd, before: &FileRecord| {
            let changes = end.after.as_ref().map_or(&[][..], |a| &a.changes[..]);
            match changes {
                [] => before.clone(),
                [RecordChange::Record(record)] => (**record).clone(),
                _ => panic!("{end:?}"),
            }
        };
        let (mut reached, mut wrong) = (Vec::new(), Vec::new());
        // Each case runs to its end, so that one red names all wrong cases.
        let run = |world: &World, job: Job, record: Option<&FileRecord>| {
            let at = format!("{job:?} on {record:?}");
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| world.run(job, record)))
                .map_err(|_| at)
        };
        for (file_is, disk) in &files {
            // A take-in on a gone file that a sync had deletes the page.
            let deletes = |record: Option<&FileRecord>| {
                matches!(disk, DiskSeen::Gone(_))
                    && record.is_some_and(|r| !matches!(r.base, Base::None))
            };
            let world = |held: &'static str, cut_told: bool| World {
                lands: Some(0),
                cut_told,
                ..World::new(disk.clone(), &[(p1(), held)])
            };
            for start in &starts {
                let made = world("bad\nx", true);
                let asked = || {
                    let Ok(end) = run(&made, Job::TakeIn(file()), start.as_ref()) else {
                        return None;
                    };
                    match &end.after.as_ref()?.changes[..] {
                        [RecordChange::Record(r)] if r.refusal.is_some() => Some((**r).clone()),
                        _ => None,
                    }
                };
                let mut makers = vec![("write", run(&made, Job::WriteOut(p1()), start.as_ref()))];
                if !deletes(start.as_ref()) {
                    makers.push(("take-in", run(&made, Job::TakeIn(file()), start.as_ref())));
                }
                if !deletes(start.as_ref())
                    && let Some(refused) = asked()
                {
                    for (name, choice) in [
                        ("rewrite", Choice::RewriteFromStore),
                        ("removal", Choice::AcceptRemoval),
                    ] {
                        // This removal lands a store change that starts with a
                        // delete, which the World does not take.
                        if choice == Choice::AcceptRemoval
                            && matches!(refused.base, Base::Known { .. })
                        {
                            continue;
                        }
                        makers.push((name, run(&made, answer(&refused, choice), Some(&refused))));
                    }
                }
                for (maker, end) in makers {
                    let end = match end {
                        Ok(end) => end,
                        Err(at) => {
                            wrong.push(format!("{maker}, {file_is}: a panic in {at}"));
                            continue;
                        }
                    };
                    let Some(after) = &end.after else { continue };
                    let Some(RecordChange::Record(record)) = after.changes.first() else {
                        continue;
                    };
                    let record: &FileRecord = record;
                    let cause = record.refusal.as_ref().map(|r| &r.cause);
                    if !matches!(cause, Some(Cause::CannotWrite(_))) {
                        continue;
                    }
                    if deletes(Some(record)) {
                        continue;
                    }
                    reached.push((maker, *file_is));
                    for (next, bad) in [
                        ("good\nx", None),
                        ("bad\ny", Some("l")),
                        ("x\nbad", Some("m")),
                    ] {
                        let case = format!("{maker}, {file_is}, {start:?}, then {next:?}");
                        let end = match run(&world(next, false), Job::TakeIn(file()), Some(record))
                        {
                            Ok(end) => end,
                            Err(_) => {
                                wrong.push(format!("{case}: a panic"));
                                continue;
                            }
                        };
                        let mut now = refusal_after(&end, record);
                        // Nothing to take in: the net writes the page of Holon
                        // next.
                        let of_last_sync = matches!(
                            (disk, &record.base),
                            (DiskSeen::CutInLetter(s), Base::Known { text, .. }) if *text == s.text
                        );
                        if of_last_sync {
                            if now.refusal.is_some() {
                                wrong.push(format!("{case}: the take-in keeps {:?}", now.refusal));
                            }
                            match run(&world(next, false), Job::WriteOut(p1()), Some(&now)) {
                                Ok(end) => now = refusal_after(&end, &now),
                                Err(_) => {
                                    wrong.push(format!("{case}: a panic in the write"));
                                    continue;
                                }
                            }
                        }
                        let cause = now.refusal.as_ref().map(|r| &r.cause);
                        let right = match (cause, bad) {
                            // Tried again when the file can be read.
                            _ if matches!(disk, DiskSeen::Unreadable(_)) => {
                                now.refusal == record.refusal
                            }
                            (None, _) => true,
                            (Some(Cause::CannotWrite(_)), Some(line)) => names(cause, line),
                            (Some(Cause::CannotWrite(_)), None) => false,
                            (Some(_), _) => !choices(disk, now.clone()).is_empty(),
                        };
                        if !right {
                            wrong.push(format!("{case}: {cause:?}"));
                        }
                    }
                }
            }
        }
        assert_eq!(wrong, Vec::<String>::new(), "reached: {reached:?}");
        for maker in ["write", "take-in", "rewrite", "removal"] {
            assert!(
                reached.iter().any(|(m, _)| *m == maker),
                "{maker}: {reached:?}"
            );
        }
        assert!(
            reached.contains(&("rewrite", "cut, not the last sync")),
            "{reached:?}"
        );
    }

    fn edited_page(line: &str) -> &'static str {
        match line {
            "l" => "page block:p1\nnew\nx",
            _ => "page block:p1\nx\nnew",
        }
    }

    // Both cases, not drawn ones: the file is refused too, or not.
    #[test]
    fn an_edit_of_the_line_that_cannot_be_written_ends_its_notice() {
        for on_disk in ["page block:p1\nold", "garbled"] {
            let mut world = World::new(text(on_disk), &[(p1(), "bad")]);
            let settle = |world: &World, sync: &mut FileSync, mut due: Vec<Effect>, ms| {
                let mut done = Vec::new();
                while let Some(effect) = due.pop() {
                    done.push(effect.work.clone());
                    assert!(done.len() < 50, "{on_disk}: never at rest: {done:?}");
                    let id = effect.id;
                    let ended = now(carry_out(effect, world.ports()));
                    due.extend(sync.step(Event::Ended(id, ended), at(ms)));
                }
            };
            let changed = |no| Event::StoreChanged {
                doc: StoreDoc::Global,
                no: ChangeNo(no),
                pages: vec![p1()],
                from_device: false,
            };
            let loaded = Loaded {
                files: vec![synced("page block:p1\nold", None)],
                ..Loaded::default()
            };
            let (mut sync, due) = FileSync::start(loaded, &MarkedLines, at(0));
            settle(&world, &mut sync, due, 0);
            let due = sync.step(changed(1), at(0));
            settle(&world, &mut sync, due, 0);
            let question = sync.notices().into_iter().find_map(|n| n.question);
            assert_eq!(question.is_some(), on_disk == "garbled", "{on_disk}");
            if let Some(question) = question {
                let answer = Answer {
                    choice: Choice::RewriteFromStore,
                    saw: question.saw,
                    by: By::User,
                };
                let due = sync.step(Event::Answer(question.asked, answer), at(0));
                settle(&world, &mut sync, due, 0);
            }
            let told = sync.notices();
            assert!(
                matches!(&told[..], [n] if n.question.is_none()
                    && matches!(&n.what, crate::notice::What::Refused(cause) if names(Some(cause), "l"))),
                "{on_disk}: {told:?}"
            );

            world.pages.insert(p1(), "good");
            *world.changes.lock().expect("no panic") = 2;
            let due = sync.step(changed(2), at(1_000));
            settle(&world, &mut sync, due, 1_000);
            let due = sync.step(Event::Due, at(9_000));
            settle(&world, &mut sync, due, 9_000);
            let disk = world.disk.lock().expect("no panic").clone();
            if on_disk == "garbled" {
                assert_eq!(asked(&sync), [Choice::RewriteFromStore]);
                assert_eq!(disk, text("garbled"));
            } else {
                assert_eq!(sync.notices(), []);
                assert_eq!(disk, text("page block:p1\ngood"));
            }
        }
    }

    // All cases, not drawn ones: the input is a few closed lists.
    #[test]
    fn a_first_write_that_is_refused_is_no_failure() {
        for (line, disk) in [
            ("bad", None),
            ("old", Some("garbled")),
            ("bad", Some("garbled")),
        ] {
            let on_disk = disk.map_or_else(
                || {
                    DiskSeen::Gone(GoneProof {
                        folder: String::new(),
                    })
                },
                text,
            );
            let end = World::new(on_disk, &[(p1(), line)]).run(Job::WriteOut(p1()), None);
            let case = format!("{line} {disk:?}: {end:?}");
            assert_eq!(end.failed, None, "{case}");
            assert_eq!(end.refused.is_some(), disk.is_none(), "{case}");
            let changes = &end.after.as_ref().expect(&case).changes;
            assert_eq!(changes.len(), usize::from(line == "old"), "{case}");
        }
    }

    // All cases, not drawn ones: only whether the line, the base and the store
    // have it, and which text the mark names.
    #[test]
    fn a_line_that_holon_deleted_between_two_tries_of_one_text_comes_back_with_its_note() {
        let shows = "page block:p1\nold\npasted";
        let pasted = EntityUri::block("m");
        for (mark, _) in marks(shows) {
            let this_text = mark == Some(TakenText::Known(TextHash::of(shows)));
            for base in [None, Some("page block:p1\nold")] {
                for held in ["old", "old\npasted"] {
                    let record = FileRecord {
                        base: base.map_or(Base::None, |t| Base::Known {
                            text: t.into(),
                            stamp: None,
                        }),
                        ..synced("", mark)
                    };
                    let world = World::new(text(shows), &[(p1(), held)]);
                    let plan = now(world.job(Job::TakeIn(file()), Some(&record)).read())
                        .expect("a plan")
                        .plan;
                    let case = format!("{mark:?}, {base:?}, {held:?}: {plan:?}");
                    let comes_back = held == "old";
                    assert_eq!(matches!(plan.act, Act::Store(_)), comes_back, "{case}");
                    let note = LineNote::Overruled {
                        line: pasted.clone(),
                        what: Overruled::Life,
                    };
                    let expected = Vec::from_iter((this_text && comes_back).then_some(note));
                    assert_eq!(plan.notes, expected, "{case}");
                }
            }
        }
        // The page is not in the store: the first try did not land.
        let mark = Some(TakenText::Known(TextHash::of(shows)));
        let record = FileRecord {
            base: Base::None,
            ..synced("", mark)
        };
        let world = World::new(text(shows), &[]);
        let plan = now(world.job(Job::TakeIn(file()), Some(&record)).read())
            .expect("a plan")
            .plan;
        assert_eq!(plan.notes, [], "{plan:?}");
    }

    // All cases, not drawn ones: the input is a few closed lists.
    #[test]
    fn a_line_that_the_store_lacks_was_deleted_in_holon_only_if_the_store_changed_since_the_sync() {
        let version = |no: &str| StoreVersion(no.into());
        let mut wrong = Vec::new();
        for (typed, id) in [("new", None), ("new {m}", Some("m"))] {
            let shows = format!("page block:p1\nold {{l}}\n{typed}");
            for (mark, _) in marks(&shows) {
                for (of_record, newer) in [("0", true), ("1", false), ("2", false)] {
                    for edited in [false, true] {
                        for held in [false, true] {
                            let stored = match (edited, held) {
                                (false, false) => "old",
                                (false, true) => "old\nnew",
                                (true, false) => "of holon",
                                (true, true) => "of holon\nnew",
                            };
                            let record = FileRecord {
                                store: Some(version(of_record)),
                                ..synced("page block:p1\nold {l}", mark)
                            };
                            let world = World {
                                format: &MarkedLines,
                                lands: Some(0),
                                ..World::new(text(&shows), &[(p1(), stored)])
                            };
                            let mut job = world.job(Job::TakeIn(file()), Some(&record));
                            let plan = now(job.read()).expect("a plan").plan;
                            let end = world.run(Job::TakeIn(file()), Some(&record));

                            let this_text = mark == Some(TakenText::Known(TextHash::of(&shows)));
                            let comes_back = this_text && newer && !held;
                            let lives = |notes: &[LineNote]| {
                                let life = |n: &&LineNote| {
                                    matches!(n, LineNote::Overruled { line, what: Overruled::Life }
                                        if id.is_none_or(|id| line.id() == id))
                                };
                                notes.iter().filter(life).count()
                            };
                            let page = page_after(stored, &plan);
                            let new = page.values().filter(|(_, line)| line == "new").count();
                            let on_disk = world.disk.lock().expect("no panic").clone();
                            let after = end.after.as_ref().unwrap_or_else(|| panic!("{end:?}"));
                            let told = after.changes.iter().find_map(|c| match c {
                                RecordChange::Notes(notes) => Some(&notes[..]),
                                _ => None,
                            });
                            if lives(&plan.notes) != usize::from(comes_back)
                                || lives(told.unwrap_or_default()) != usize::from(comes_back)
                                || new != 1
                                || on_disk != text(&shows)
                            {
                                wrong.push(format!(
                                    "WRONG {typed:?}, {mark:?}, record {of_record}, store 1 \
                                     {stored:?}: {:?}, page {page:?}, disk {on_disk:?}",
                                    plan.notes
                                ));
                            }
                        }
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    // All cases, not drawn ones. `run` compares the version of the record with
    // what is on the disk when the net saves the record.
    #[test]
    fn a_take_in_names_no_version_that_a_crash_can_take_away() {
        for edits in [0, 1, 2] {
            for (record, held) in [
                (None, None),
                (Some(synced("page block:p1\nold", None)), Some("old")),
                (
                    Some(synced("page block:p1\nold", Some(TakenText::NotKnown))),
                    Some("old"),
                ),
            ] {
                let pages: Vec<_> = held.map(|line| (p1(), line)).into_iter().collect();
                let world = World {
                    lands: Some(edits),
                    ..World::new(text("page block:p1\nnew"), &pages)
                };
                let end = world.run(Job::TakeIn(file()), record.as_ref());
                let after = end.after.as_ref().unwrap_or_else(|| panic!("{end:?}"));
                assert!(
                    !after.store.is_empty(),
                    "the take-in changed no store: {end:?}"
                );
                assert_eq!(end.apply_in_doubt, None);
            }
        }
    }

    // All cases, not drawn ones: for each line only counts if the file and the
    // store have its value of the last sync.
    #[test]
    fn a_line_that_the_file_deleted_goes_from_an_older_store_only_with_its_value_of_the_last_sync()
    {
        let base = "page block:p1\n1 {l}\n2 {m}\n3 {n}";
        for older in [false, true] {
            for (stored, changed) in [
                ("1\n2\n3", ""),
                ("0\n2\n3", "l"),
                ("1\n2\n0", "n"),
                ("0\n2\n0", "ln"),
            ] {
                for (in_file, deleted) in [
                    ("1 {l}\n2 {m}\n3 {n}", ""),
                    ("2 {m}\n3 {n}", "l"),
                    ("1 {l}\n2 {m}", "n"),
                    ("2 {m}", "ln"),
                ] {
                    for mark in [None, Some(TakenText::NotKnown)] {
                        // On a store of now the doubt holds back each deletion.
                        if !older && mark.is_some() {
                            continue;
                        }
                        let record = synced(base, mark);
                        let world = World {
                            format: &MarkedLines,
                            older,
                            ..World::new(
                                text(&format!("page block:p1\n{in_file}")),
                                &[(p1(), stored)],
                            )
                        };
                        let mut job = world.job(Job::TakeIn(file()), Some(&record));
                        let plan = now(job.read()).expect("a plan").plan;
                        let (back, gone): (Vec<_>, Vec<_>) = deleted
                            .chars()
                            .map(|c| (c, EntityUri::block(&c.to_string())))
                            .partition(|(c, _)| changed.contains(*c));
                        let writes = match &plan.act {
                            Act::Store(change) => change.writes.clone(),
                            _ => Vec::new(),
                        };
                        let case =
                            format!("older {older}, store {stored:?}, file {in_file:?}: {plan:?}");
                        let deletes = writes.iter().filter_map(|w| match w {
                            BlockWrite::Delete(id) => Some(id),
                            _ => None,
                        });
                        assert!(deletes.eq(gone.iter().map(|(_, id)| id)), "{case}");
                        let put_back = plan.notes.iter().filter_map(|n| match n {
                            LineNote::PutBack { line, .. } => Some(line),
                            _ => None,
                        });
                        assert!(put_back.eq(back.iter().map(|(_, id)| id)), "{case}");
                    }
                }
            }
            let world = World {
                format: &MarkedLines,
                older,
                ..World::new(text("page block:p1\n"), &[(p1(), "1\n2\n3")])
            };
            let mut job = world.job(Job::TakeIn(file()), Some(&synced(base, None)));
            let plan = now(job.read()).expect("a plan").plan;
            let refusal = plan.marks.refusal.map(|r| r.cause);
            assert_eq!(refusal, Some(Cause::Emptied), "older {older}");
        }
    }

    // Example, not a PBT: a take-in that comes too early loses nothing, so only
    // the order of the calls shows it.
    #[test]
    fn a_file_that_changes_after_a_write_with_an_open_end_is_taken_in_after_its_rest() {
        let at = |ms: u64| Now {
            awake: Duration::from_millis(ms),
            wall: WallTime(i64::try_from(ms).expect("fits")),
        };
        let take_in = Work::Job(Job::TakeIn(file()));
        for edited_at in [0, 1, 999] {
            let world = World {
                now_is_open: true,
                ..World::new(text("page block:p1\nold"), &[(p1(), "new")])
            };
            // Carries out all that is due and gives back what was started. A
            // take-in stays open.
            let settle = |sync: &mut FileSync, mut due: Vec<Effect>, ms| {
                let mut started = Vec::new();
                while let Some(effect) = due.pop() {
                    started.push(effect.work.clone());
                    if effect.work != take_in {
                        let id = effect.id;
                        let ended = now(carry_out(effect, world.ports()));
                        due.extend(sync.step(Event::Ended(id, ended), at(ms)));
                    }
                }
                started
            };
            let loaded = Loaded {
                files: vec![synced("page block:p1\nold", None)],
                ..Loaded::default()
            };
            let (mut sync, due) = FileSync::start(loaded, &MarkedLines, at(0));
            let mut early = settle(&mut sync, due, 0);
            let due = sync.step(
                Event::StoreChanged {
                    doc: StoreDoc::Global,
                    no: ChangeNo(1),
                    pages: vec![p1()],
                    from_device: false,
                },
                at(0),
            );
            early.extend(settle(&mut sync, due, 0));
            assert!(early.contains(&Work::Job(Job::WriteOut(p1()))), "{early:?}");
            assert_eq!(
                *world.disk.lock().expect("no panic"),
                text("page block:p1\nnew")
            );

            let stamp = Stamp {
                modified_ns: 2,
                size: 1,
                inode: 1,
            };
            *world.disk.lock().expect("no panic") = DiskSeen::Text(Shown {
                stamp,
                ..shown("page block:p1\nuser")
            });
            for (ms, event) in [(edited_at, Event::FileTouched(file())), (999, Event::Due)] {
                let due = sync.step(event, at(ms));
                early.extend(settle(&mut sync, due, ms));
            }
            assert!(
                !early.contains(&take_in),
                "edited at {edited_at}: {early:?}"
            );
            let due = sync.step(Event::Due, at(1_000));
            let rested = settle(&mut sync, due, 1_000);
            assert!(
                rested.contains(&take_in),
                "edited at {edited_at}: {rested:?}"
            );
        }
    }

    fn at(ms: u64) -> Now {
        Now {
            awake: Duration::from_millis(ms),
            wall: WallTime(i64::try_from(ms).expect("fits")),
        }
    }

    /// Carries out all that is due, also what gets due later, up to the first
    /// job that hangs.
    fn settle(
        sync: &mut FileSync,
        due: Vec<Effect>,
        world: &World,
        ms: &mut u64,
    ) -> Option<(EffectId, Vec<Effect>)> {
        settle_with(sync, due, world, ms, |_| ())
    }

    /// `before` runs before each effect.
    fn settle_with(
        sync: &mut FileSync,
        mut due: Vec<Effect>,
        world: &World,
        ms: &mut u64,
        mut before: impl FnMut(&Work),
    ) -> Option<(EffectId, Vec<Effect>)> {
        for _ in 0..200 {
            let Some(effect) = due.pop() else {
                let next = sync.next_due()?;
                *ms = (*ms).max(u64::try_from(next.as_millis()).expect("fits"));
                due = sync.step(Event::Due, at(*ms));
                continue;
            };
            let id = effect.id;
            before(&effect.work);
            let run = std::panic::AssertUnwindSafe(|| {
                std::pin::pin!(carry_out(effect, world.ports()))
                    .poll(&mut Context::from_waker(Waker::noop()))
            });
            // Nobody hears an end of an effect that panics.
            let ended = match std::panic::catch_unwind(run) {
                Ok(Poll::Ready(ended)) => ended,
                Err(why) if !world.panics => std::panic::resume_unwind(why),
                Ok(Poll::Pending) | Err(_) => return Some((id, due)),
            };
            due.extend(sync.step(Event::Ended(id, ended), at(*ms)));
        }
        None
    }

    // All cases, not drawn ones: each call of a job that can panic.
    #[test]
    fn a_port_that_panics_is_told_at_its_file_and_does_not_end_the_net() {
        for (call, store) in [
            ("read", "2"),
            ("change", "2"),
            ("apply", "0"),
            ("mark", "0"),
        ] {
            let world = World {
                format: &MarkedLines,
                hangs: Mutex::new(Some((call, 0))),
                panics: true,
                changes: Mutex::new(1),
                lands: Some(0),
                ..World::new(text("page block:p1\n1 {l}"), &[(p1(), store)])
            };
            let loaded = Loaded {
                files: vec![synced("page block:p1\n0 {l}", None)],
                ..Loaded::default()
            };
            let mut ms = 0;
            let (mut sync, mut due) = FileSync::start(loaded, &MarkedLines, at(ms));
            due.extend(sync.step(
                Event::StoreChanged {
                    doc: StoreDoc::Global,
                    no: ChangeNo(1),
                    pages: vec![p1()],
                    from_device: false,
                },
                at(ms),
            ));
            let lost = settle(&mut sync, due, &world, &mut ms);
            assert!(lost.is_some(), "{call}: no call panicked");
            sync.step(Event::Due, at(ms + 10_001));
            let told = sync.notices();
            let own = |n: &crate::notice::Notice| {
                use crate::notice::About;
                n.about == About::File(file()) || n.about == About::Page(p1())
            };
            assert!(told.iter().any(own), "{call}: {told:?}");
        }
    }

    // All cases, not drawn ones: what Holon and the file have when the first
    // write of the page passed its time limit.
    #[test]
    fn a_first_write_that_hangs_is_known_to_the_take_in_of_its_file() {
        const NEW: &str = "page block:p1\n1 {l}\n2 {m}";
        let at = |ms: u64| Now {
            awake: Duration::from_millis(ms),
            wall: WallTime(i64::try_from(ms).expect("fits")),
        };
        let gone = DiskSeen::Gone(GoneProof {
            folder: String::new(),
        });
        for (store, on_disk) in [
            ("1\n2", NEW),
            ("", NEW),
            ("1", NEW),
            ("9\n2", NEW),
            ("bad\n2", NEW),
            ("9\n2", "no page"),
            ("9\n2", "page block:p2\n5 {x}"),
        ] {
            let case = format!("{store:?}, {on_disk:?}");
            let before = World {
                format: &MarkedLines,
                hangs: Mutex::new(Some(("change", 0))),
                ..World::new(gone.clone(), &[(p1(), "1\n2")])
            };
            let mut ms = 0;
            let (mut sync, mut due) = FileSync::start(Loaded::default(), &MarkedLines, at(ms));
            let changed = |no| Event::StoreChanged {
                doc: StoreDoc::Global,
                no: ChangeNo(no),
                pages: vec![p1()],
                from_device: false,
            };
            due.extend(sync.step(changed(1), at(ms)));
            let (hangs, mut due) =
                settle(&mut sync, due, &before, &mut ms).expect("the first write hangs");
            assert_eq!(*before.disk.lock().expect("no panic"), text(NEW), "{case}");

            let after = World {
                format: &MarkedLines,
                changes: Mutex::new(2),
                ..World::new(text(on_disk), &[(p1(), store)])
            };
            due.extend(sync.step(changed(2), at(ms)));
            due.extend(sync.step(Event::FileTouched(file()), at(ms)));
            settle(&mut sync, due, &after, &mut ms);
            let record = |world: &World| {
                let saved = world.saved.lock().expect("no panic");
                saved.iter().rev().find_map(|c| match c {
                    RecordChange::Record(r) => Some((**r).clone()),
                    _ => None,
                })
            };
            let taken = record(&after).unwrap_or_else(|| panic!("{case}: no take-in ended"));
            if on_disk != NEW {
                let of_p1 = on_disk == "no page";
                assert_eq!(taken.page == p1(), of_p1, "{case}: {taken:?}");
                assert_eq!(taken.open_write.is_some(), of_p1, "{case}: {taken:?}");
                continue;
            }
            let calls = after.calls.lock().expect("no panic").clone();
            assert!(!calls.contains(&"apply"), "{case}: {calls:?}");
            assert!(!calls.contains(&"keep"), "{case}: {calls:?}");
            let base = Base::Known {
                text: NEW.into(),
                stamp: Some(shown(NEW).stamp),
            };
            assert_eq!(taken.base, base, "{case}");
            assert_eq!(taken.open_write, None, "{case}");

            let late = JobEnd {
                opened: record(&before),
                seen: Some(text(NEW)),
                failed: Some(Reason("too late".into())),
                names: BTreeMap::from([(TextHash::of(NEW), names_of(&MarkedLines, &file(), NEW))]),
                ..JobEnd::default()
            };
            let due = sync.step(Event::Ended(hangs, Ended(End::Job(Box::new(late)))), at(ms));
            settle(&mut sync, due, &after, &mut ms);
            let of_holon = blocks(&p1(), store);
            let written = MarkedLines
                .render(&file(), &of_holon)
                .map_or(NEW.to_string(), |r| r.text);
            assert_eq!(
                *after.disk.lock().expect("no panic"),
                text(&written),
                "{case}"
            );
        }
    }

    // All cases, not drawn ones: a value that the text shows whole and one that
    // it does not, with a record store that takes the row and one that fails.
    #[test]
    fn the_values_that_a_kept_copy_lacks_are_saved_before_the_store_changes() {
        for (value, lacks) in [("a", false), ("a~b", true)] {
            for records_fail in [false, true] {
                let case = format!("{value}, the records fail: {records_fail}");
                let store: &'static str = format!("one p={value}").leak();
                let world = World {
                    format: &MarkedLines,
                    records_fail,
                    lands: Some(0),
                    ..World::new(text("page block:p1\none p=c {l}"), &[(p1(), store)])
                };
                let end = world.run(Job::TakeIn(file()), None);
                let lost = Vec::from_iter(lacks.then(|| RenderLoss {
                    block: EntityUri::block("l"),
                    field: "p".into(),
                    value: value.to_string(),
                    kind: holon_api::LossKind::NoPlace,
                }));
                let [row] = &end.kept[..] else {
                    panic!("{case}: {end:?}")
                };
                assert_eq!(row.lost, lost, "{case}");
                let saved = world.saved.lock().expect("no panic");
                let is_saved = saved.contains(&RecordChange::Kept(row.clone()));
                assert_eq!(is_saved, !records_fail, "{case}: {saved:?}");
                let applied = world.calls.lock().expect("no panic").contains(&"apply");
                assert_eq!(applied, !records_fail, "{case}: {end:?}");
            }
        }
    }

    // All cases, not drawn ones: both ways to a refusal without a sync, and
    // each text that the answer can meet afterwards.
    #[test]
    fn the_answer_rewrite_from_store_writes_the_page_that_the_refusal_names() {
        for (first, job) in [
            ("page block:p1\nnew", Job::TakeIn(file())),
            ("garbled", Job::WriteOut(p1())),
        ] {
            let world = World::new(text(first), &[(p1(), "old")]);
            let mut record = new_record(&world.run(job, None));
            for later in ["garbled again", "garbled\nagain"] {
                let end = world.run(rewrite(&record), Some(&record));
                assert_eq!(
                    *world.disk.lock().expect("no panic"),
                    text("page block:p1\nold"),
                    "{end:?}"
                );
                assert_eq!(end.kept.len(), 1, "{end:?}");
                let written = new_record(&end);
                assert_eq!(written.page, p1());
                assert!(
                    matches!(&written.base, Base::Known { text, .. } if **text == *"page block:p1\nold")
                );
                *world.disk.lock().expect("no panic") = text(later);
                record = new_record(&world.run(Job::TakeIn(file()), Some(&written)));
            }
        }
    }

    // All cases, not drawn ones: the input is a few closed lists.
    #[test]
    fn a_late_answer_decides_the_refused_text_on_the_page_of_now() {
        let mut taken = 0;
        for on_disk in ["page block:p1\nnew", "page block:p1\n", "garbled"] {
            for base in [
                Base::NotKnown(Reason("damaged".into())),
                Base::Known {
                    text: "page block:p1\nold".into(),
                    stamp: None,
                },
            ] {
                for (before, later) in [
                    ("bad", "old"),
                    ("bad", "new"),
                    ("bad", ""),
                    ("old", "older"),
                    ("old", ""),
                    ("old", "bad"),
                ] {
                    let record = FileRecord {
                        base: base.clone(),
                        ..synced("", None)
                    };
                    let mut world = World::new(text(on_disk), &[(p1(), before)]);
                    let plan = |world: &World, job, record: &FileRecord| {
                        now(world.job(job, Some(record)).read())
                            .expect("a plan")
                            .plan
                    };
                    let refusal = plan(&world, Job::TakeIn(file()), &record).marks.refusal;
                    if refusal.is_none() {
                        continue;
                    }
                    let record = FileRecord { refusal, ..record };
                    world.pages.insert(p1(), later);
                    let answered = plan(&world, rewrite(&record), &record);
                    let case =
                        format!("{on_disk:?}, {base:?}, {before:?}, {later:?}: {answered:?}");
                    assert_eq!(
                        answered,
                        plan(&world, Job::TakeIn(file()), &record),
                        "{case}"
                    );
                    if before == "bad" && on_disk.ends_with("new") {
                        assert_eq!(answered.marks.refusal, None, "{case}");
                        taken += 1;
                    }
                }
            }
        }
        assert!(taken > 0, "no text was refused because of the page");
    }

    // All cases, not drawn ones: the input is five closed lists.
    #[test]
    fn an_answer_goes_only_when_its_question_is_gone() {
        let cannot = Some(Reason("the answer cannot be carried out now".into()));
        let mut asked = 0;
        for base in [
            Base::NotKnown(Reason("damaged".into())),
            Base::Known {
                text: "page block:p1\nold".into(),
                stamp: None,
            },
        ] {
            let record = FileRecord {
                base,
                ..synced("", None)
            };
            let world = World::new(text("page block:p1\nnew"), &[(p1(), "bad")]);
            let take_in = now(world.job(Job::TakeIn(file()), Some(&record)).read());
            let Some(refusal) = take_in.expect("a plan").plan.marks.refusal else {
                continue;
            };
            let emptied = crate::record::Refusal {
                cause: Cause::Emptied,
                saw: Some(TextHash::of("")),
                ..refusal.clone()
            };
            let without_text = crate::record::Refusal {
                saw: None,
                ..refusal.clone()
            };
            for answered in [refusal, emptied, without_text] {
                let other = crate::record::Refusal {
                    saw: Some(TextHash::of("page block:p1\nother")),
                    ..answered.clone()
                };
                let saw = Versions {
                    file: answered.saw,
                    page: answered.page,
                };
                for choice in [Choice::AcceptRemoval, Choice::RewriteFromStore] {
                    let job = Job::Answer(
                        Asked::File(file()),
                        Answer {
                            choice,
                            saw,
                            by: By::User,
                        },
                    );
                    for on_disk in [
                        text("page block:p1\nnew"),
                        DiskSeen::CutInLetter(shown("page block:p1\nne")),
                        DiskSeen::CutInLetter(shown("page block:p1\nold")),
                        text("page block:p1\nne"),
                        text("page block:p1\n"),
                        text("page block:p1\nother"),
                        text("garbled"),
                        text(""),
                        DiskSeen::Gone(GoneProof {
                            folder: String::new(),
                        }),
                        DiskSeen::Unreadable(Reason("no access".into())),
                    ] {
                        let gone = matches!(on_disk, DiskSeen::Gone(_));
                        // An answer about no file on a gone file is a page
                        // deletion, which r1 does not have.
                        if gone && saw.file.is_none() {
                            continue;
                        }
                        let readable = !matches!(on_disk, DiskSeen::Unreadable(_));
                        let now_text = text_hash(&on_disk);
                        for in_record in [Some(answered.clone()), Some(other.clone()), None] {
                            // A refusal without a text is no question that
                            // a take-in can end.
                            let stands =
                                in_record.as_ref() == Some(&answered) && saw.file.is_some();
                            for (page, changed) in [("bad", false), ("old", true)] {
                                let world = World::new(on_disk.clone(), &[(p1(), page)]);
                                let record = FileRecord {
                                    refusal: in_record.clone(),
                                    ..record.clone()
                                };
                                let case = format!(
                                    "{answered:?}, {choice:?}, {on_disk:?}, {in_record:?}, {page:?}"
                                );
                                let other_text = now_text.is_some() && now_text != saw.file;
                                if stands && !changed && other_text {
                                    asked += 1;
                                    let end = world.run(job.clone(), Some(&record));
                                    assert_eq!(end.failed, cannot, "{case}: {end:?}");
                                    assert!(end.after.is_none(), "{case}: {end:?}");
                                    assert_eq!(
                                        *world.calls.lock().expect("no panic"),
                                        Vec::<&str>::new(),
                                        "{case}"
                                    );
                                    continue;
                                }
                                let plan = now(world.job(job.clone(), Some(&record)).read());
                                if !plan.is_ok_and(|read| read.plan.act == Act::Nothing) {
                                    continue;
                                }
                                let end = world.run(job.clone(), Some(&record));
                                // The answer is carried out on the texts that
                                // the user saw.
                                let saw_now = !changed && readable && now_text == saw.file;
                                if saw_now && now_text.is_some() {
                                    assert_ne!(end.failed, cannot, "{case}: {end:?}");
                                }
                                // No take-in decides a text that has no refusal
                                // of its own.
                                if saw.file.is_none() && now_text.is_some() {
                                    assert_ne!(end.failed, cannot, "{case}: {end:?}");
                                }
                                if end.failed.is_none() && !saw_now {
                                    assert!(!stands || gone || changed, "{case}: {end:?}");
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(asked > 0, "no text was refused because of the page");

        // The last sync, whole or plus half a letter, is no text that was
        // refused: its take-in ends the refusal, and the answer goes.
        let refused = FileRecord {
            refusal: Some(crate::record::Refusal {
                cause: Cause::Emptied,
                saw: Some(TextHash::of("")),
                page: None,
                names: Default::default(),
            }),
            folder: Some(String::new()),
            ..synced("page block:p1\nold", None)
        };
        let saw = Versions {
            file: Some(TextHash::of("")),
            page: None,
        };
        for on_disk in [
            DiskSeen::CutInLetter(shown("page block:p1\nold")),
            text("page block:p1\nold"),
        ] {
            let world = World::new(on_disk.clone(), &[(p1(), "bad")]);
            let taken = world.run(Job::TakeIn(file()), Some(&refused));
            assert_eq!(taken.seen, Some(on_disk.clone()), "{taken:?}");
            let unrefused = new_record(&taken);
            assert_eq!(unrefused.refusal, None, "{on_disk:?}");
            // The whole text is a take-in of the page; the cut one changes
            // nothing else.
            if matches!(on_disk, DiskSeen::CutInLetter(_)) {
                let without = FileRecord {
                    refusal: None,
                    ..refused.clone()
                };
                assert_eq!(unrefused, without);
            } else {
                assert_eq!(
                    unrefused.base,
                    Base::Known {
                        text: "page block:p1\nold".into(),
                        stamp: Some(shown("").stamp),
                    }
                );
            }
            for choice in [Choice::AcceptRemoval, Choice::RewriteFromStore] {
                let answer = Answer {
                    choice,
                    saw,
                    by: By::User,
                };
                let end = world.run(Job::Answer(Asked::File(file()), answer), Some(&unrefused));
                assert_eq!(end.failed, None, "{on_disk:?}, {choice:?}: {end:?}");
                let asks = end
                    .after
                    .iter()
                    .flat_map(|a| &a.changes)
                    .any(|c| matches!(c, RecordChange::Record(r) if r.refusal.is_some()));
                assert!(!asks, "{on_disk:?}, {choice:?}: {end:?}");
            }
        }
    }

    // Example, not a PBT: each answer about each place of the read word is the
    // whole input.
    #[test]
    fn an_answer_ends_the_texts_before_it_and_keeps_each_new_word() {
        const READ: &str = "page block:p1\nread";
        const OLD: &str = "page block:p1\nold";
        for (refused, read, news) in [
            ("garbled", READ, true),
            ("page block:p1\nread\ngarbled", READ, true),
            ("garbled", OLD, false),
        ] {
            let world = World::new(text(refused), &[(p1(), "old")]);
            let saw = |page| Versions {
                file: Some(TextHash::of(refused)),
                page,
            };
            let record = FileRecord {
                refusal: Some(crate::record::Refusal {
                    cause: Cause::NoPage(Reason("no page".into())),
                    saw: saw(None).file,
                    names: Default::default(),
                    page: None,
                }),
                ..synced(OLD, None)
            };
            let texts = |choice, saw| {
                let answer = Answer {
                    choice,
                    saw,
                    by: By::User,
                };
                let job = Job::Answer(Asked::File(file()), answer);
                let mut job = world.job(job, Some(&record));
                job.given.texts_answered = vec![shown(read)];
                let mut now = now(job.read()).expect("a plan");
                let facts = job.facts(&now.disk, job.given.record.as_deref(), &now.view);
                let page = crate::decide::page_hash(&facts, &file());
                let ended = job.texts_that_end(&now.disk, &now.view, &mut now.plan);
                let copies: Vec<String> =
                    copies(&now.plan).into_iter().map(str::to_string).collect();
                (page, ended, copies)
            };
            for choice in [Choice::AcceptRemoval, Choice::RewriteFromStore] {
                let case = format!("{choice:?}, {refused:?}, {read:?}");
                let (page, ended, copies) = texts(choice, saw(None));
                assert_eq!(ended, [], "late, {case}");
                assert!(
                    !copies.iter().any(|c| c == read),
                    "late, {case}: {copies:?}"
                );
                let (_, ended, copies) = texts(choice, saw(page));
                assert_eq!(ended, [shown(read)], "{case}");
                let holds = copies.iter().filter(|c| c.contains("read")).count();
                assert_eq!(holds, usize::from(news), "{case}: {copies:?}");
            }
        }
    }

    fn writes(plan: &Plan) -> &[BlockWrite] {
        match &plan.act {
            Act::Store(change) => &change.writes,
            _ => &[],
        }
    }

    fn copies(plan: &Plan) -> Vec<&str> {
        plan.copies.iter().map(|c| &*c.text).collect()
    }

    fn exchange(expect: &str, new: &str) -> OpenWrite {
        OpenWrite {
            change: FileChange::Exchange {
                path: file(),
                expect: shown(expect),
                text: new.into(),
            },
            lines: Default::default(),
            slot: SlotName("slot".into()),
        }
    }

    // Example, not a PBT: the slot is gone or there.
    #[test]
    fn a_take_in_tells_that_its_slot_is_gone() {
        const SYNCED: &str = "page block:p1\n5";
        for slot_went in [true, false] {
            let world = World {
                slot: Some((slot_row(SYNCED), SYNCED)),
                slot_went,
                ..World::new(text(SYNCED), &[(p1(), "5")])
            };
            let end = world.run(
                Job::TakeSlot(SlotName("slot".into())),
                Some(&synced(SYNCED, None)),
            );
            assert_eq!(end.slot_gone, slot_went);
            assert_eq!(world.applied.lock().expect("no panic").len(), 0);
        }
    }

    // All cases, not drawn ones: only counts which texts have a line of the
    // last sync.
    #[test]
    fn the_answer_rewrite_from_store_keeps_a_line_that_only_the_last_sync_has() {
        const SYNC: &str = "page block:p1\n1 {l}\n2 {m}";
        let mut answered = 0;
        for open in [false, true] {
            for older in [false, true] {
                for (held, has_l, has_m) in [
                    ("1\n2", true, true),
                    ("1", true, false),
                    ("3\n2", false, true),
                ] {
                    // The garbled text can say its line anywhere.
                    for on_disk in ["page block:p1\n", "garbled", "garbled\n2 {m}"] {
                        let world = World {
                            format: &MarkedLines,
                            older,
                            ..World::new(text(on_disk), &[(p1(), held)])
                        };
                        let record = match open {
                            false => synced(SYNC, None),
                            true => FileRecord {
                                open_write: Some(exchange("page block:p1\n0 {l}", SYNC)),
                                ..synced("page block:p1\n0 {l}", None)
                            },
                        };
                        let plan = |job, record: &FileRecord| {
                            now(world.job(job, Some(record)).read())
                                .expect("a plan")
                                .plan
                        };
                        let Some(refusal) = plan(Job::TakeIn(file()), &record).marks.refusal else {
                            continue;
                        };
                        let record = FileRecord {
                            refusal: Some(refusal),
                            ..record
                        };
                        let answer = plan(rewrite(&record), &record);
                        let lost = older && !(has_l && has_m);
                        let case = format!(
                            "open {open}, older {older}, {held:?}, {on_disk:?}: {answer:?}"
                        );
                        // A file without lines has nothing to keep.
                        let expected: Vec<&str> = (on_disk != "page block:p1\n")
                            .then_some(on_disk)
                            .into_iter()
                            .chain(lost.then_some(SYNC))
                            .collect();
                        assert_eq!(copies(&answer), expected, "{case}");
                        assert!(matches!(answer.act, Act::File(_)), "{case}");
                        answered += usize::from(lost);
                    }
                }
            }
        }
        assert!(answered > 0, "no case has a lost line");
    }

    // One state: the property is the rule for this proof of the slot alone.
    #[test]
    fn a_line_that_holon_deleted_and_a_later_save_has_comes_back_with_a_note() {
        let page = |lines: &str| format!("page block:p1\n{lines}");
        let before = page("1 {l}\n2 {m}");
        let record = FileRecord {
            open_write: Some(exchange(&before, &page("1 {l}"))),
            ..synced(&before, None)
        };
        let disk = DiskSeen::Text(Shown {
            stamp: Stamp {
                modified_ns: 2,
                ..shown("").stamp
            },
            ..shown(&page("9 {l}\n2 {m}"))
        });
        let world = World {
            format: &MarkedLines,
            in_slot: SlotSeen::Stamp(shown("").stamp),
            ..World::new(disk, &[(p1(), "1")])
        };
        let plan = now(world.job(Job::TakeIn(file()), Some(&record)).read())
            .expect("a plan")
            .plan;
        let life = LineNote::Overruled {
            line: EntityUri::block("m"),
            what: Overruled::Life,
        };
        assert_eq!(plan.notes, [life], "{plan:?}");
        assert_eq!(page_after("1", &plan).len(), 2, "{plan:?}");
    }

    // All cases, not drawn ones: only counts which of the texts are equal.
    #[test]
    fn an_old_text_over_a_write_that_landed_is_a_save_of_the_user() {
        let page = |lines: &str| format!("page block:p1\n{lines}");
        let (before, new) = (page("4 {l}\n2 {m}"), page("6 {l}\n2 {m}"));
        let record = FileRecord {
            open_write: Some(exchange(&before, &new)),
            ..synced(&before, None)
        };
        let slot = SlotRow {
            name: SlotName("slot".into()),
            page: p1(),
            file: file(),
            old: Base::Known {
                text: before.as_str().into(),
                stamp: Some(shown("").stamp),
            },
            new_ids: Vec::new(),
            decided: (shown("").stamp, TextHash::of(&before)),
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
        let taken_off = shown("").stamp;
        for (l, m) in [("4", "2"), ("4", "9"), ("6", "9"), ("6", "2")] {
            for held in ["6", "7"] {
                for (saved, in_slot, off) in [
                    (false, SlotSeen::Empty, TookOff::No),
                    (true, SlotSeen::Empty, TookOff::No),
                    (true, SlotSeen::Stamp(taken_off), TookOff::Yes),
                    (true, SlotSeen::SecondName(taken_off), TookOff::Yes),
                    (
                        true,
                        SlotSeen::Stamp(Stamp {
                            inode: 2,
                            ..taken_off
                        }),
                        TookOff::NotKnown,
                    ),
                    (
                        true,
                        SlotSeen::Unreadable(Reason("no".into())),
                        TookOff::NotKnown,
                    ),
                ] {
                    let on_disk = page(&format!("{l} {{l}}\n{m} {{m}}"));
                    // The page is the file of before the write, or another one.
                    if !saved && on_disk != before {
                        continue;
                    }
                    let modified_ns = if saved { 2 } else { 1 };
                    let stamp = Stamp {
                        modified_ns,
                        ..shown("").stamp
                    };
                    let disk = DiskSeen::Text(Shown {
                        stamp,
                        ..shown(&on_disk)
                    });
                    let lines = if held == "6" { "6\n2" } else { "7\n2" };
                    let world = World {
                        format: &MarkedLines,
                        in_slot,
                        slots: vec![slot.clone()],
                        ..World::new(disk, &[(p1(), lines)])
                    };
                    let plan = now(world.job(Job::TakeIn(file()), Some(&record)).read())
                        .expect("a plan")
                        .plan;
                    let case = format!("{on_disk:?}, {held}, saved {saved}, {off:?}: {plan:?}");
                    let old_saved = l == "4" && off == TookOff::Yes;
                    let mut expected = Vec::new();
                    if old_saved && held == "6" {
                        expected.push(("l", "4"));
                    }
                    if m == "9" {
                        expected.push(("m", "9"));
                    }
                    let writes = match &plan.act {
                        Act::Store(change) => change.writes.clone(),
                        _ => Vec::new(),
                    };
                    let expected: Vec<BlockWrite> = expected
                        .into_iter()
                        .map(|(line, value)| BlockWrite::SetField {
                            block: EntityUri::block(line),
                            field: BlockWriteField::Content,
                            value: Some(holon_api::Value::String(value.into())),
                        })
                        .collect();
                    assert_eq!(writes, expected, "{case}");
                    let loser = if held == "6" { &new } else { &on_disk };
                    let kept = match off {
                        _ if l != "4" => None,
                        TookOff::Yes => Some(loser.as_str()),
                        TookOff::NotKnown => Some(on_disk.as_str()),
                        TookOff::No => None,
                    };
                    assert_eq!(copies(&plan), Vec::from_iter(kept), "{case}");
                }
            }
        }
    }

    // All cases, not drawn ones.
    #[test]
    fn a_first_write_that_starts_again_keeps_its_text_only_when_the_store_went_back() {
        const FIRST: &str = "page block:p1\n1 {l}\n2 {m}";
        for older in [false, true] {
            for (held, lacks) in [
                ("1\n2", false),
                ("1\n2\n3", false),
                ("3\n2", true),
                ("1", true),
            ] {
                let gone = DiskSeen::Gone(GoneProof {
                    folder: String::new(),
                });
                let world = World {
                    format: &MarkedLines,
                    older,
                    alone: true,
                    ..World::new(gone, &[(p1(), held)])
                };
                let record = FileRecord {
                    base: Base::None,
                    open_write: Some(OpenWrite {
                        change: FileChange::New {
                            path: file(),
                            text: FIRST.into(),
                        },
                        ..exchange("", "")
                    }),
                    ..synced("", None)
                };
                let plan = now(world.job(Job::WriteOut(p1()), Some(&record)).read())
                    .expect("a plan")
                    .plan;
                let case = format!("older {older}, {held:?}: {plan:?}");
                assert!(
                    matches!(plan.act, Act::File(FileChange::New { .. })),
                    "{case}"
                );
                let kept = Vec::from_iter((older && lacks).then_some(FIRST));
                assert_eq!(copies(&plan), kept, "{case}");
            }
        }
    }

    // All cases, not drawn ones: what a crash leaves of a write on a store that
    // has the page or lost it, and each stop of the job after it. A store that
    // deleted the page after the last sync is not among them.
    #[test]
    fn a_page_that_only_an_open_write_has_comes_back_in_its_file() {
        const OLD: &str = "page block:p1\n1 {l}\n2 {m}";
        const OF_USER: &str = "page block:p1\nu {l}";
        const LATE: &str = "page block:p1\n1 {l}\n7 {m}";
        let gone = DiskSeen::Gone(GoneProof {
            folder: String::new(),
        });
        // The record that is saved when the job ends or hangs.
        let after = |world: &World, record: &FileRecord| {
            let ended = std::pin::pin!(world.job(Job::WriteOut(p1()), Some(record)).finish())
                .poll(&mut Context::from_waker(Waker::noop()));
            let mut saved = world.saved.lock().expect("no panic").clone();
            if let Poll::Ready(end) = ended {
                saved.extend(end.after.into_iter().flat_map(|a| a.changes));
            }
            let last = saved.into_iter().rev().find_map(|c| match c {
                RecordChange::Record(r) => Some((*r).clone()),
                _ => None,
            });
            last.unwrap_or_else(|| record.clone())
        };
        let look = |world: &World| world.disk.lock().expect("no panic").clone();
        let mut stops = vec![(None, None)];
        stops.extend((0..5).map(|calls| (Some(calls), None)));
        stops.extend(["mark", "change"].map(|call| (None, Some((call, 0)))));
        for new in ["page block:p1\n9 {l}\n2 {m}", "page block:p1\n1 {l}"] {
            let first = OpenWrite {
                change: FileChange::New {
                    path: file(),
                    text: new.into(),
                },
                ..exchange("", "")
            };
            let cut = &new[..new.len() - 1];
            let looks = [
                gone.clone(),
                text(OLD),
                text(new),
                text(cut),
                DiskSeen::CutInLetter(shown(cut)),
                DiskSeen::Unreadable(Reason("no right".into())),
                DiskSeen::FolderNotPresent,
            ];
            let mut cases = Vec::new();
            for base in [synced(OLD, None).base, Base::None] {
                for open in [None, Some(exchange(OLD, new)), Some(first.clone())] {
                    for disk in &looks {
                        for (held, older) in
                            [(None, true), (Some("1\n2"), true), (Some("1\n2"), false)]
                        {
                            for stop in &stops {
                                let record = FileRecord {
                                    base: base.clone(),
                                    open_write: open.clone(),
                                    ..synced(OLD, None)
                                };
                                cases.push((record, disk, held, older, *stop));
                            }
                        }
                    }
                }
            }
            for (record, disk, held, older, (time_for, hangs)) in cases {
                let case = format!("{held:?} {older} {disk:?} {time_for:?} {hangs:?} {record:?}");
                let world = |disk: &DiskSeen| World {
                    format: &MarkedLines,
                    older,
                    alone: true,
                    ..World::new(disk.clone(), &Vec::from_iter(held.map(|h| (p1(), h))))
                };
                let has_text = matches!(disk, DiskSeen::Text(_) | DiskSeen::CutInLetter(_));
                let comes_back = *disk == gone && record.open_write.is_some();
                let stopped = World {
                    time_for,
                    hangs: Mutex::new(hangs),
                    ..world(disk)
                };
                let left = after(&stopped, &record);
                if held.is_some() {
                    if comes_back && (time_for, hangs) == (None, None) {
                        assert_eq!(look(&stopped), text(OLD), "{case}");
                    }
                    if !has_text && *disk != gone {
                        assert_eq!(look(&stopped), *disk, "{case}");
                    }
                    continue;
                }
                if !comes_back {
                    assert_eq!(look(&stopped), *disk, "{case}");
                    assert_eq!(left.open_write, record.open_write, "{case}");
                    continue;
                }
                let on_disk = look(&stopped);
                if on_disk == gone {
                    let open = left.open_write.as_ref().map(|w| &w.change);
                    assert!(
                        matches!(open, Some(FileChange::New { text, .. } | FileChange::Exchange { text, .. })
                            if **text == *new),
                        "{case}: {left:?}"
                    );
                    assert_eq!(
                        (&left.base, &left.store),
                        (&record.base, &record.store),
                        "{case}"
                    );
                }

                let again = world(&on_disk);
                let left = after(&again, &left);
                assert_eq!(look(&again), text(new), "{case}");
                let take_in = |disk: &DiskSeen, record: &FileRecord| {
                    now(world(disk).job(Job::TakeIn(file()), Some(record)).read())
                        .expect("a plan")
                        .plan
                };
                let plan = take_in(&text(new), &left);
                let made: BTreeSet<_> = writes(&plan)
                    .iter()
                    .map(|w| match w {
                        BlockWrite::Create { block, .. } => block.block.id.clone(),
                        _ => panic!("{case}: {plan:?}"),
                    })
                    .collect();
                let parsed = MarkedLines.parse(&file(), new).expect("a page");
                let mut lines: BTreeSet<_> = parsed.blocks[1..]
                    .iter()
                    .map(|b| b.block.id.clone())
                    .collect();
                lines.insert(p1());
                assert_eq!(made, lines, "{case}");
                assert!(plan.copies.is_empty(), "{case}: {plan:?}");
                if left.open_write.is_none() {
                    assert!(left.being_taken_in.is_some(), "{case}: {left:?}");
                    let later = world(&text(new));
                    let left = after(&later, &left);
                    assert!(left.being_taken_in.is_some(), "{case}: {left:?}");
                    assert_eq!(look(&later), text(new), "{case}");
                }

                if (time_for, hangs) != (None, None) {
                    continue;
                }
                let meets = World {
                    not_new: Some(text(OF_USER)),
                    ..world(&gone)
                };
                let left = after(&meets, &record);
                assert_eq!(look(&meets), text(OF_USER), "{case}");
                assert_eq!(copies(&take_in(&text(OF_USER), &left)), [new], "{case}");

                let taken_in = SlotRow {
                    store: record.store.clone(),
                    changed: Some(WallTime(0)),
                    ..slot_row(LATE)
                };
                let saved_late = 2;
                for (slot, slot_saved) in [
                    (None, 1),
                    (Some((slot_row(OLD), OLD)), 1),
                    (Some((taken_in, LATE)), 1),
                    (Some((slot_row(OLD), LATE)), saved_late),
                ] {
                    let loaded = Loaded {
                        files: vec![record.clone()],
                        slots: slot.iter().map(|(row, _)| row.clone()).collect(),
                        ..Loaded::default()
                    };
                    let vault = World {
                        in_slot: slot.as_ref().map_or(SlotSeen::Empty, |(_, text)| {
                            SlotSeen::Stamp(Stamp {
                                modified_ns: slot_saved,
                                ..shown(text).stamp
                            })
                        }),
                        slot,
                        slot_saved,
                        ..world(disk)
                    };
                    let (mut sync, due) = FileSync::start(loaded, &MarkedLines, at(0));
                    let hangs = settle(&mut sync, due, &vault, &mut 0);
                    assert!(hangs.is_none(), "{case}");
                    assert_eq!(look(&vault), text(new), "{case}");
                    let calls = vault.calls.lock().expect("no panic").clone();
                    let first = |name| calls.iter().position(|call| *call == name);
                    let case = format!("{:?} {case}: {calls:?}", vault.slot);
                    // A page with the lines of the slot alone would be written
                    // over the one of the open write.
                    assert!(first("change") < first("apply"), "{case}");
                    // The store of this world refuses each text, so the late
                    // one is taken in or kept beside the page, as each such
                    // text.
                    if let Some((row, _)) = vault.slot.filter(|_| slot_saved != saved_late) {
                        assert!(first("apply") < first("remove"), "{case}");
                        assert_eq!(first("keep").is_some(), row.store.is_some(), "{case}");
                    }
                }
            }
        }
    }

    /// What the file shows after a stop at this byte.
    fn cut_at(new: &str, at: usize) -> DiskSeen {
        match std::str::from_utf8(&new.as_bytes()[..at]) {
            Ok(part) => text(part),
            Err(e) => DiskSeen::CutInLetter(shown(&new[..e.valid_up_to()])),
        }
    }

    // All cases, not drawn ones: what the look after the exchange and the slot
    // say about the write, before a program saves the old line l and a new m.
    #[test]
    fn a_write_without_a_look_after_it_is_not_done() {
        let page = |lines: &str| format!("page block:p1\n{lines}");
        let (before, new) = (page("4 {l}\n2 {m}"), page("6 {l}\n2 {m}"));
        let taken_off = SlotSeen::Stamp(shown("").stamp);
        for (now_is_open, in_slot, old_line_counts, kept) in [
            (false, SlotSeen::Empty, true, None),
            (true, SlotSeen::Empty, false, None),
            (true, taken_off, true, Some(new.as_str())),
        ] {
            let world = World {
                format: &MarkedLines,
                now_is_open,
                in_slot,
                ..World::new(text(&before), &[(p1(), "6\n2")])
            };
            let end = world.run(Job::WriteOut(p1()), Some(&synced(&before, None)));
            assert_eq!(*world.disk.lock().expect("no panic"), text(&new), "{end:?}");
            let changes = end.after.iter().flat_map(|a| &a.changes);
            let record = changes
                .filter_map(|c| match c {
                    RecordChange::Record(record) => Some((**record).clone()),
                    _ => None,
                })
                .next_back()
                .or(end.opened)
                .expect("a write has a record");

            let mut saved = shown(&page("4 {l}\n9 {m}"));
            saved.stamp.modified_ns = 2;
            *world.disk.lock().expect("no panic") = DiskSeen::Text(saved);
            let plan = now(world.job(Job::TakeIn(file()), Some(&record)).read())
                .expect("a plan")
                .plan;
            let case = format!("open {now_is_open}, {kept:?}: {record:?}, {plan:?}");
            let expected: Vec<BlockWrite> = [("l", "4"), ("m", "9")]
                .into_iter()
                .filter(|(line, _)| old_line_counts || *line == "m")
                .map(|(line, value)| BlockWrite::SetField {
                    block: EntityUri::block(line),
                    field: BlockWriteField::Content,
                    value: Some(holon_api::Value::String(value.into())),
                })
                .collect();
            assert_eq!(writes(&plan), expected, "{case}");
            assert_eq!(copies(&plan), Vec::from_iter(kept), "{case}");
        }
    }

    // Example, not a PBT: the equalities of the four texts are cases in
    // `lines`; this is the way of the values to it.
    #[test]
    fn an_edit_of_the_file_after_an_edit_of_holon_keeps_no_copy_for_an_old_form() {
        let page = |line: &str| format!("page block:p1\n{line} {{l}}");
        let before = page("1");
        let world = World {
            format: &FormedLines,
            ..World::new(text(&before), &[(p1(), "2 _form=1")])
        };
        let end = world.run(Job::WriteOut(p1()), Some(&synced(&before, None)));
        assert_eq!(
            *world.disk.lock().expect("no panic"),
            text(&page("2")),
            "{end:?}"
        );
        let record = new_record(&end);

        *world.disk.lock().expect("no panic") = text(&page("3"));
        let plan = now(world.job(Job::TakeIn(file()), Some(&record)).read())
            .expect("a plan")
            .plan;
        let written: Vec<_> = writes(&plan)
            .iter()
            .map(|w| match w {
                BlockWrite::SetField { value, .. } => value.clone(),
                other => panic!("{other:?}"),
            })
            .collect();
        let new = Some(holon_api::Value::String("3".into()));
        assert_eq!(written, [new.clone(), new], "{plan:?}");
        assert!(copies(&plan).is_empty(), "{plan:?}");
    }

    // All cases, not drawn ones: each place where a write can stop.
    #[test]
    fn a_half_written_text_changes_no_store_and_the_next_write_puts_the_whole_page() {
        const NEW: &str = "page block:p1\nwörd {l}\nnew ünd {m}";
        let old = "page block:p1\nold {l}";
        let write = |new: bool| match new {
            true => FileChange::New {
                path: file(),
                text: NEW.into(),
            },
            false => FileChange::Exchange {
                path: file(),
                expect: shown(old),
                text: NEW.into(),
            },
        };
        for (is_new, base) in [
            (
                false,
                Base::Known {
                    text: old.into(),
                    stamp: None,
                },
            ),
            (true, Base::None),
            (
                true,
                Base::Known {
                    text: old.into(),
                    stamp: None,
                },
            ),
        ] {
            // The older store has the text of the write, or lacks some of it.
            for (older, held) in [
                (false, "wörd\nnew ünd"),
                (true, "wörd\nnew ünd"),
                (true, "wörd\nnew"),
                (true, "old"),
            ] {
                for at in 0..NEW.len() {
                    let disk = cut_at(NEW, at);
                    let half = crate::decide::shown(&disk).expect("a text").text.clone();
                    let case = format!("{is_new}, {base:?}, older {older}, {held:?}, {disk:?}");
                    let mut world = World {
                        format: &MarkedLines,
                        older,
                        ..World::new(disk, &[(p1(), held)])
                    };
                    let open = FileRecord {
                        base: base.clone(),
                        open_write: Some(OpenWrite {
                            change: write(is_new),
                            lines: Default::default(),
                            slot: SlotName("slot".into()),
                        }),
                        ..synced(old, None)
                    };
                    let plan = now(world.job(Job::TakeIn(file()), Some(&open)).read())
                        .expect(&case)
                        .plan;
                    assert_eq!(plan.act, Act::Nothing, "{case}");
                    let kept: Vec<&str> = plan.copies.iter().map(|c| &*c.text).collect();
                    let lacks = held != "wörd\nnew ünd";
                    assert_eq!(kept, Vec::from_iter(lacks.then_some(NEW)), "{case}");

                    let closed = new_record(&world.run(Job::TakeIn(file()), Some(&open)));
                    assert_eq!(closed.open_write, None, "{case}");
                    assert_eq!(closed.refusal, None, "{case}");
                    assert!(
                        matches!(&closed.base, Base::Known { text, .. } if *text == half),
                        "{case}"
                    );

                    world.older = false;
                    let written = new_record(&world.run(Job::WriteOut(p1()), Some(&closed)));
                    let page = MarkedLines
                        .render(&file(), &blocks(&p1(), held))
                        .expect("a text")
                        .text;
                    assert_eq!(*world.disk.lock().expect("no panic"), text(&page), "{case}");
                    assert!(
                        matches!(&written.base, Base::Known { text, .. } if **text == *page),
                        "{case}"
                    );
                }
            }
        }
    }

    // All cases, not drawn ones: each place where a write can stop.
    #[test]
    fn a_half_written_text_with_one_more_byte_is_a_text_of_the_user() {
        const NEW: &str = "page block:p1\nword {l}\nnew {m}";
        let old = "page block:p1\nold {l}";
        let first = "page block:p1\n".len();
        for at in first..=NEW.len() {
            let world = World {
                format: &MarkedLines,
                ..World::new(
                    text(&format!("{}\nmine", &NEW[..at])),
                    &[(p1(), "word\nnew")],
                )
            };
            let open = FileRecord {
                open_write: Some(OpenWrite {
                    change: FileChange::Exchange {
                        path: file(),
                        expect: shown(old),
                        text: NEW.into(),
                    },
                    lines: Default::default(),
                    slot: SlotName("slot".into()),
                }),
                ..synced(old, None)
            };
            let plan = now(world.job(Job::TakeIn(file()), Some(&open)).read())
                .expect("a plan")
                .plan;
            let Act::Store(change) = &plan.act else {
                panic!("{at}: {plan:?}")
            };
            let mine = |w: &BlockWrite| match w {
                BlockWrite::Create { block, .. } => block.block.content == "mine",
                _ => false,
            };
            assert!(change.writes.iter().any(mine), "{at}: {change:?}");
        }
    }

    fn slot_row(old: &str) -> SlotRow {
        SlotRow {
            name: SlotName("slot".into()),
            page: p1(),
            file: file(),
            old: Base::Known {
                text: old.into(),
                stamp: None,
            },
            new_ids: Vec::new(),
            decided: (shown(old).stamp, TextHash::of(old)),
            came_off: WallTime(0),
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

    // Two cases, not drawn ones: only the record counts.
    #[test]
    fn a_file_whose_mark_cannot_be_saved_does_not_change_the_store() {
        let record = synced("page block:p1\n1 {l}", None);
        for record in [None, Some(&record)] {
            let world = World {
                format: &MarkedLines,
                lands: Some(0),
                records_fail: true,
                ..World::new(text("page block:p1\n5 {l}"), &[(p1(), "1")])
            };
            let end = world.run(Job::TakeIn(file()), record);
            assert_eq!(
                *world.changes.lock().expect("no panic"),
                1,
                "{record:?}: {end:?}"
            );
            assert!(
                end.after.is_none() && end.failed.is_some(),
                "{record:?}: {end:?}"
            );
        }
    }

    // Two cases, not drawn ones: with and without a new line of Holon.
    #[test]
    fn a_page_whose_last_sync_has_no_ids_is_written_when_holon_has_its_lines() {
        const SYNC: &str = "page block:p1\n1\n2";
        for (held, new, changed) in [
            ("1\n2\n7", "page block:p1\n1 {l}\n2 {m}\n7 {n}", &["n"][..]),
            ("1\n2", "page block:p1\n1 {l}\n2 {m}", &[]),
        ] {
            let world = World {
                format: &MarkedLines,
                ..World::new(text(SYNC), &[(p1(), held)])
            };
            let end = world.run(Job::WriteOut(p1()), Some(&synced(SYNC, None)));
            assert_eq!(
                *world.disk.lock().expect("no panic"),
                text(new),
                "{held}: {end:?}"
            );
            let saved = world.saved.lock().expect("no panic");
            let opened = saved.iter().find_map(|c| match c {
                RecordChange::Record(r) => r.open_write.clone(),
                _ => None,
            });
            let lines: Vec<_> = opened.expect("an open write").lines.into_iter().collect();
            let changed: Vec<_> = changed.iter().map(|id| EntityUri::block(id)).collect();
            assert_eq!(lines, changed, "{held}: {saved:?}");
        }
    }

    // Two fixed cases: which line gets which id is drawn at `with_ids`.
    #[test]
    fn a_new_line_above_two_equal_lines_without_ids_is_the_only_new_one() {
        // Holon edited the second one.
        let store = "1\n3";
        let new_ids = ["l", "m"]
            .map(EntityUri::block)
            .into_iter()
            .zip(1..)
            .map(|(id, n)| NewId {
                place: EntityUri::block(&format!("place-{n}")),
                id,
                text: TextHash::of("1"),
            });
        let page = (
            World::new(text("page block:p1\n2\n1\n1"), &[(p1(), store)]),
            FileRecord {
                new_ids: new_ids.collect(),
                ..synced("page block:p1\n1\n1", None)
            },
            Job::TakeIn(file()),
        );
        let slot = (
            World {
                slot: Some((slot_row("page block:p1\n1\n1"), "page block:p1\n2\n1\n1")),
                ..World::new(text("page block:p1\n1 {l}\n3 {m}"), &[(p1(), store)])
            },
            synced("page block:p1\n1 {l}\n1 {m}", None),
            Job::TakeSlot(SlotName("slot".into())),
        );
        for (world, record, job) in [page, slot] {
            let world = World {
                format: &MarkedLines,
                ..world
            };
            let plan = now(world.job(job, Some(&record)).read())
                .expect("a plan")
                .plan;
            let Act::Store(change) = &plan.act else {
                panic!("{plan:?}")
            };
            let [BlockWrite::Create { block, .. }] = &change.writes[..] else {
                panic!("{plan:?}")
            };
            assert_eq!(block.block.content, "2", "{plan:?}");
            assert_eq!(plan.copies, [], "{plan:?}");
        }
    }

    /// The page after the writes of a take-in, by ids: the parent of each line
    /// and its text.
    fn page_after(store: &str, plan: &Plan) -> BTreeMap<String, (String, String)> {
        let shown = |b: &StoredBlock| match b.block.properties.get("p") {
            Some(holon_api::Value::String(p)) => format!("{} p={p}", b.block.content),
            _ => b.block.content.clone(),
        };
        let mut page: BTreeMap<EntityUri, StoredBlock> = (blocks(&p1(), store).into_iter())
            .skip(1)
            .map(|b| (b.block.id.clone(), with_p(b)))
            .collect();
        for write in writes(plan) {
            match write {
                BlockWrite::Move { block, place } => {
                    page.get_mut(block).expect("a line of the page").place = place.clone();
                    let mut at = block;
                    while let Some(above) = page.get(at) {
                        at = &above.place.parent;
                        assert_ne!(at, block, "a line stands below itself: {plan:?}");
                    }
                }
                BlockWrite::SetField {
                    block,
                    field,
                    value,
                } => {
                    let line = &mut page.get_mut(block).expect("a line of the page").block;
                    if let ("content", Some(holon_api::Value::String(text))) =
                        (field.as_str(), value)
                    {
                        line.content = text.clone();
                        continue;
                    }
                    assert_eq!(field.as_str(), "p", "{plan:?}");
                    let properties = &mut line.properties;
                    match value {
                        Some(value) => properties.insert("p".into(), value.clone()),
                        None => properties.remove("p"),
                    };
                }
                BlockWrite::Create { block, .. } => {
                    page.insert(block.block.id.clone(), (**block).clone());
                }
                BlockWrite::Delete(id) => {
                    page.remove(id).expect("a line of the page");
                }
            }
        }
        let line = |b: &StoredBlock| (b.place.parent.id().to_string(), shown(b));
        (page.values())
            .map(|b| (b.block.id.id().to_string(), line(b)))
            .collect()
    }

    // Fixed cases: which line it is has its own test at `with_ids`. Here is
    // what follows from it: the notes, the lines below it, and an edit in the
    // file.
    #[test]
    fn a_kept_line_without_an_id_is_not_the_equal_line_that_holon_changed() {
        /// The last sync, the file and the store; if the file came off into a
        /// slot; the page after it, and the lines that come back.
        type Case<'a> = (
            &'a str,
            [&'static str; 3],
            bool,
            &'a [&'a str],
            &'a [&'a str],
        );
        const TWO: [&str; 3] = ["1 {l}\n1 {m}\n3 {n}", "1\n3 {n}", "8\n1\n3"];
        let two = ["l p1 8", "m p1 1", "n p1 3"];
        let cases: [Case<'_>; 10] = [
            ("page", TWO, false, &two, &["l"]),
            // A slot deletes no line, so none comes back.
            ("slot", TWO, true, &two, &[]),
            (
                "an equal line with a value stands nearer",
                ["1 {l}\n1 p=1 {m}\n2 {n}\n1 {o}", "1\n2", "8\n9 p=1\n2\n1"],
                false,
                &["l p1 8", "m p1 9 p=1", "n p1 2", "o p1 1"],
                &["l", "m"],
            ),
            (
                "a value typed in the file stands beside a new value of the other line",
                ["1 p=1 {l}\n2 {m}\n1 p=2 {n}", "1 p=2\n2", "8 p=1\n2\n1 p=5"],
                false,
                &["l p1 8 p=2", "m p1 2", "n p1 1 p=5"],
                &["n"],
            ),
            (
                "the other line stood below the changed one",
                ["1 {l}\n>2 {m}\n>1 {n}", "1\n>2 {m}", "8\n>2\n>1"],
                false,
                &["l p1 8", "m n 2", "n p1 1"],
                &["l"],
            ),
            (
                "the other line stood above the changed one",
                ["1 {l}\n>2 {m}\n>>1 {n}", "2 {m}\n>1", "1\n>2\n>>8"],
                false,
                &["l m 1", "m p1 2", "n m 8"],
                &["n"],
            ),
            (
                "the file changed the other line",
                ["1\n1", "1\n5", "8\n1"],
                false,
                &["l p1 8", "line p1 5", "m p1 1"],
                &["l"],
            ),
            (
                "the file changed the other line, which has its id",
                ["1 {l}\n1 {m}", "1\n5 {m}", "8\n1"],
                false,
                &["l p1 8", "m p1 5"],
                &[],
            ),
            (
                "two empty lines, one filled in the file",
                ["\n\n", "\n5", "8\n\n"],
                false,
                &["l p1 8", "m p1 5"],
                &[],
            ),
            (
                "two empty lines, one deleted in the file",
                ["\n\n", "\n", "8\n\n"],
                false,
                &["l p1 8"],
                &[],
            ),
        ];
        for (name, [sync, now_in_file, store], in_slot, after, back) in cases {
            let sync: &'static str = format!("page block:p1\n{sync}").leak();
            let now_in_file: &'static str = format!("page block:p1\n{now_in_file}").leak();
            let on_disk = if in_slot { sync } else { now_in_file };
            let world = World {
                format: &MarkedLines,
                slot: in_slot.then(|| (slot_row(sync), now_in_file)),
                ..World::new(text(on_disk), &[(p1(), store)])
            };
            let job = if in_slot {
                Job::TakeSlot(SlotName("slot".into()))
            } else {
                Job::TakeIn(file())
            };
            let last = MarkedLines.parse(&file(), sync).expect("a text");
            let without_id = |b: &&StoredBlock| last.without_id.contains(&b.block.id);
            let new_ids = (last.blocks[1..].iter().zip('l'..))
                .filter(|(b, _)| without_id(b))
                .map(|(b, id)| NewId {
                    place: b.block.id.clone(),
                    id: EntityUri::block(&id.to_string()),
                    text: TextHash::of(&b.block.content),
                });
            let record = FileRecord {
                new_ids: new_ids.collect(),
                ..synced(sync, None)
            };
            let plan = now(world.job(job, Some(&record)).read())
                .expect("a plan")
                .plan;
            assert_eq!(plan.copies, [], "{name}: {plan:?}");
            // An id that was made is told by its first word.
            let found: Vec<String> = (page_after(store, &plan).into_iter())
                .map(|(id, (parent, text))| {
                    let id = id.split('-').next().expect("a word");
                    format!("{id} {parent} {text}")
                })
                .collect();
            assert_eq!(found, after, "{name}: {plan:?}");
            let came_back: Vec<&str> = (plan.notes.iter())
                .filter(|n| !matches!(n, LineNote::Lacking { .. }))
                .map(|n| match n {
                    LineNote::PutBack { line, .. } => line.id(),
                    other => panic!("{name}: {other:?}"),
                })
                .collect();
            assert_eq!(came_back, back, "{name}: {plan:?}");
        }
    }

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum IdsOfEqual {
        Own,
        Same,
        No,
    }

    /// The equal lines of a page, below another line or not.
    #[derive(Debug)]
    struct EqualLines {
        below_another: bool,
        /// The ids that the last sync shows, and the ones that the file shows.
        ids: (IdsOfEqual, IdsOfEqual),
        /// What Holon has of each line, and if the file has it.
        lines: Vec<(&'static str, bool)>,
        /// Each equal line has a value that the file shows in part, and Holon
        /// has one more line, which no file can show.
        unwritable: bool,
    }

    fn equal_lines_stand(case: &EqualLines) {
        const HOLON: [&str; 4] = ["6", "7", "8", "9"];
        let others = usize::from(case.below_another);
        let ids: Vec<String> = ('l'..).take(4).map(String::from).collect();
        let (in_part, whole) = match case.unwritable {
            true => (" p=a", " p=a~b"),
            false => ("", ""),
        };
        let shown = |ids_shown: IdsOfEqual, has: &dyn Fn(usize) -> bool| -> &'static str {
            let mark = |n: usize| match ids_shown {
                IdsOfEqual::Own => format!(" {{{}}}", ids[n]),
                IdsOfEqual::Same => format!(" {{{}}}", ids[0]),
                IdsOfEqual::No => String::new(),
            };
            let other = case.below_another.then(|| format!("0{}", mark(0)));
            let equal = (0..case.lines.len())
                .filter(|n| has(*n))
                .map(|n| format!("1{in_part}{}", mark(n + others)));
            let lines: Vec<String> = other.into_iter().chain(equal).collect();
            format!("page block:p1\n{}", lines.join("\n")).leak()
        };
        let sync = shown(case.ids.0, &|_| true);
        let in_file = shown(case.ids.1, &|n| case.lines[n].1);
        let of_store = |n: usize| match case.lines[n].0 {
            "changed" => format!("{}{whole}", HOLON[n]),
            "gone" => "gone".into(),
            same => format!("{same}{whole}"),
        };
        let store: Vec<String> = (case.below_another.then(|| "0".into()).into_iter())
            .chain((0..case.lines.len()).map(of_store))
            .chain(case.unwritable.then(|| "bad".into()))
            .collect();
        let store: &'static str = store.join("\n").leak();
        let last = MarkedLines.parse(&file(), sync).expect("a text");
        let new_ids = (last.blocks[1..].iter().zip(&ids).enumerate())
            .filter(|(_, (b, id))| b.block.id.id() != id.as_str())
            .map(|(n, (b, id))| NewId {
                place: match case.ids.0 {
                    IdsOfEqual::Same => second_id(&EntityUri::block(&ids[0]), n),
                    _ => b.block.id.clone(),
                },
                id: EntityUri::block(id),
                text: TextHash::of(&b.block.content),
            });
        let record = FileRecord {
            new_ids: new_ids.collect(),
            ..synced(sync, None)
        };
        let world = World {
            format: &MarkedLines,
            ..World::new(text(in_file), &[(p1(), store)])
        };
        let plan = now(world.job(Job::TakeIn(file()), Some(&record)).read())
            .expect("a plan")
            .plan;
        let page = page_after(store, &plan);
        let count = |word: &str| {
            let words = |text: &str| text.split(" p=").next() == Some(word);
            page.values().filter(|(_, text)| words(text)).count()
        };
        let kept = case.lines.iter().filter(|l| l.1).count();
        let unchanged = case.lines.iter().filter(|l| l.0 == "1").count();
        let stand = match case.ids {
            // The ids tell which line went.
            (IdsOfEqual::Own, IdsOfEqual::Own) => {
                case.lines.iter().filter(|l| **l == ("1", true)).count()
            }
            // shortcut: this line is the first one, until the record remembers
            // which ids no person saved.
            (IdsOfEqual::Own, IdsOfEqual::Same) if (kept, others) == (1, 0) => {
                usize::from(case.lines[0].0 == "1")
            }
            _ => kept.min(unchanged),
        };
        assert_eq!(plan.marks.refusal, None, "{case:?}: {plan:?}");
        assert_eq!(count("1"), stand, "{case:?}: {page:?}, {plan:?}");
        assert_eq!(count("0"), others, "{case:?}: {page:?}, {plan:?}");
        for n in (0..case.lines.len()).filter(|n| case.lines[*n].0 == "changed") {
            assert_eq!(count(HOLON[n]), 1, "{case:?}: {page:?}, {plan:?}");
        }
        assert_eq!(plan.copies, [], "{case:?}: {plan:?}");
        let told = |n: &&LineNote| !matches!(n, LineNote::Lacking { .. });
        for note in plan.notes.iter().filter(told) {
            let LineNote::PutBack { line, .. } = note else {
                panic!("{case:?}: {plan:?}")
            };
            let n = ids.iter().position(|id| id == line.id()).expect("a line") - others;
            assert_eq!(case.lines[n].0, "changed", "{case:?}: {plan:?}");
        }
    }

    /// All pages of up to so many equal lines.
    fn pages_of_equal_lines(most: usize, unwritable: bool) -> Vec<EqualLines> {
        use IdsOfEqual::*;
        let states = ["1", "changed", "gone"].map(|holon| [(holon, true), (holon, false)]);
        let mut pages = vec![Vec::new()];
        let mut out = Vec::new();
        for _ in 0..most {
            pages = (pages.iter())
                .flat_map(|page| {
                    (states.iter().flatten()).map(move |line| [&page[..], &[*line]].concat())
                })
                .collect();
            for lines in &pages {
                for ids in [(Own, Own), (Own, No), (Own, Same), (Same, Same), (No, No)] {
                    for below_another in [false, true] {
                        // A file without a line is a question of its own.
                        if below_another || lines.iter().any(|l| l.1) {
                            out.push(EqualLines {
                                below_another,
                                ids,
                                lines: lines.clone(),
                                unwritable,
                            });
                        }
                    }
                }
            }
        }
        out
    }

    // First the fixed case, then all others, not drawn ones: there are only a
    // few hundred.
    #[test]
    fn equal_lines_stand_on_a_page_that_no_file_can_show() {
        equal_lines_stand(&EqualLines {
            below_another: false,
            ids: (IdsOfEqual::No, IdsOfEqual::No),
            lines: vec![("changed", false), ("1", true)],
            unwritable: true,
        });
        for case in pages_of_equal_lines(2, true) {
            equal_lines_stand(&case);
        }
    }

    // First two fixed cases, then all others, not drawn ones: there are only a
    // few thousand.
    #[test]
    fn as_many_equal_lines_stand_as_the_file_has_when_holon_left_enough_of_them() {
        use IdsOfEqual::*;
        for holon in ["changed", "gone"] {
            for ids in [(Same, Same), (Own, Same)] {
                // Two copies of a line, typed over; the first one goes.
                equal_lines_stand(&EqualLines {
                    below_another: true,
                    ids,
                    lines: vec![(holon, false), ("1", true)],
                    unwritable: false,
                });
                // A line and its copy; the upper one goes.
                equal_lines_stand(&EqualLines {
                    below_another: false,
                    ids,
                    lines: vec![(holon, false), ("1", true)],
                    unwritable: false,
                });
            }
        }
        for case in pages_of_equal_lines(3, false) {
            equal_lines_stand(&case);
        }
    }

    // All cases, not drawn ones: which value or place of a line differs, and if
    // the slot shows all of it.
    #[test]
    fn a_slot_whose_old_text_is_no_page_adds_its_new_line_and_changes_no_other_one() {
        for (lines, store, differs) in [
            ("1 {l}", "1", false),
            ("1 p=x {l}", "1 p=x~more", false),
            ("1 {l}", "5", true),
            ("1 {l}", "1 p=x", true),
            ("1 p=x {l}", "1", true),
            ("1 p=x {l}", "1 p=y", true),
            ("1 {l}\n2 {m}", "1\n2", false),
            ("1 {l}\n>2 {m}", "1\n>2", false),
            ("2 {m}\n1 {l}", "1\n2", true),
            ("1 {l}\n>2 {m}", "1\n2", true),
            ("1 {l}\n2 {m}", "1\n>2", true),
        ] {
            let slot_text: &str = format!("page block:p1\n{lines}\n7").leak();
            let world = World {
                format: &MarkedLines,
                slot: Some((slot_row("garbled"), slot_text)),
                ..World::new(text("page block:p1\n1 {l}"), &[(p1(), store)])
            };
            let mut job = world.job(
                Job::TakeSlot(SlotName("slot".into())),
                Some(&synced("page block:p1\n1 {l}", None)),
            );
            let note = |id: &str| LineNote::PutBack {
                line: EntityUri::block(id),
                seen: TextHash::of("1"),
            };
            let notes = [note("l"), note("m")];
            job.given.notes = notes.to_vec().into();
            let plan = now(job.read()).expect("a plan").plan;
            let [BlockWrite::Create { block, .. }] = writes(&plan) else {
                panic!("{lines} {store}: {plan:?}")
            };
            assert_eq!(block.block.content, "7", "{lines} {store}");
            assert_eq!(
                copies(&plan),
                Vec::from_iter(differs.then_some(slot_text)),
                "{lines} {store}"
            );
            assert_eq!(plan.notes, notes, "{lines} {store}");
        }
    }

    // All cases, not drawn ones: which line of the copy is changed, and page or
    // slot.
    #[test]
    fn a_section_that_is_pasted_above_itself_leaves_the_known_one_whole() {
        const SYNC: &str = "page block:p1\nS {l}\n>c {m}";
        for (now_in_file, copy) in [
            ("page block:p1\nN {l}\n>c {m}\nS {l}\n>c {m}", ["N", "c"]),
            ("page block:p1\nS {l}\n>c2 {m}\nS {l}\n>c {m}", ["S", "c2"]),
        ] {
            let page = World::new(text(now_in_file), &[(p1(), "S\n>7")]);
            let slot = Some((slot_row(SYNC), now_in_file));
            let in_slot = World {
                slot,
                ..World::new(text(SYNC), &[(p1(), "S\n>7")])
            };
            let take_slot = Job::TakeSlot(SlotName("slot".into()));
            for (world, job) in [(page, Job::TakeIn(file())), (in_slot, take_slot)] {
                let world = World {
                    format: &MarkedLines,
                    ..world
                };
                let plan = now(world.job(job, Some(&synced(SYNC, None))).read())
                    .expect("a plan")
                    .plan;
                let [
                    BlockWrite::Create { block: head, .. },
                    BlockWrite::Create { block: line, .. },
                ] = writes(&plan)
                else {
                    panic!("{now_in_file:?}: {plan:?}")
                };
                assert_eq!(
                    [&*head.block.content, &*line.block.content],
                    copy,
                    "{plan:?}"
                );
                assert_eq!(
                    head.place,
                    Place {
                        parent: p1(),
                        after: None
                    },
                    "{plan:?}"
                );
                assert_eq!(line.place.parent, head.block.id, "{plan:?}");
            }
        }
    }

    // All cases, not drawn ones: the text that the user had, the line that is
    // missing, and an edit of Holon after the write.
    #[test]
    fn a_line_that_goes_beside_an_open_write_is_deleted_when_both_texts_have_it() {
        const OLD: [&str; 3] = ["1 {l}", "2 {m}", "3 {n}"];
        const NEW: [&str; 3] = ["5 {l}", "2 {m}", "3 {n}"];
        let page = |lines: &[&str]| format!("page block:p1\n{}", lines.join("\n"));
        let open = FileRecord {
            open_write: Some(exchange(&page(&OLD), &page(&NEW))),
            ..synced(&page(&OLD), None)
        };
        for (had, store, missing) in [OLD, NEW]
            .into_iter()
            .flat_map(|had| ["5\n2\n3", "5\n7\n3"].map(|store| (had, store)))
            .flat_map(|(had, store)| (0..3).map(move |missing| (had, store, missing)))
        {
            let mut lines = had.to_vec();
            lines.remove(missing);
            let world = World {
                format: &MarkedLines,
                ..World::new(text(&page(&lines)), &[(p1(), store)])
            };
            let plan = now(world.job(Job::TakeIn(file()), Some(&open)).read())
                .expect("a plan")
                .plan;
            let m = EntityUri::block("m");
            let expected = match (missing, store) {
                (1, "5\n2\n3") => vec![BlockWrite::Delete(m)],
                _ => Vec::new(),
            };
            assert_eq!(writes(&plan), expected, "{lines:?}, {store:?}: {plan:?}");
            // The last line can be missing because the write stopped before it.
            let line = [Some("l"), (store == "5\n7\n3").then_some("m"), None][missing];
            let noted: Vec<_> = plan
                .notes
                .iter()
                .map(|n| match n {
                    LineNote::PutBack { line, .. } => line.clone(),
                    other => panic!("{other:?}"),
                })
                .collect();
            assert_eq!(
                noted,
                Vec::from_iter(line.map(EntityUri::block)),
                "{lines:?}, {store:?}"
            );
        }
    }

    // All cases, not drawn ones: each two orders and depths of three lines
    // before and after the open write, and each first part of either text, with
    // an edit of the user in its first line.
    #[test]
    fn a_first_part_of_a_text_beside_an_open_write_deletes_no_line() {
        const DEPTHS: [[usize; 3]; 5] = [[0, 0, 0], [0, 1, 1], [0, 1, 0], [0, 0, 1], [0, 1, 2]];
        const STORES: [&str; 5] = ["1\n2\n3", "1\n>2\n>3", "1\n>2\n3", "1\n2\n>3", "1\n>2\n>>3"];
        const LINES: [&str; 3] = ["1 {l}", "2 {m}", "3 {n}"];
        const ORDERS: [[usize; 3]; 6] = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        let text_of = |order: [usize; 3], depths: [usize; 3]| {
            [0, 1, 2].map(|at| format!("{}{}", ">".repeat(depths[at]), LINES[order[at]]))
        };
        let page = |lines: &[String]| format!("page block:p1\n{}", lines.join("\n"));
        for (new_depths, store) in DEPTHS.into_iter().zip(STORES) {
            for (order, depths) in ORDERS.into_iter().flat_map(|o| DEPTHS.map(|d| (o, d))) {
                let old = text_of(order, depths);
                let new = text_of(ORDERS[0], new_depths);
                if old == new {
                    continue;
                }
                let open = FileRecord {
                    open_write: Some(exchange(&page(&old), &page(&new))),
                    ..synced(&page(&old), None)
                };
                for (had, end) in [&old, &new]
                    .into_iter()
                    .flat_map(|had| (1..=3).map(move |end| (had, end)))
                {
                    let mut lines = had[..end].to_vec();
                    lines[0] = format!("7{}", lines[0]);
                    let world = World {
                        format: &MarkedLines,
                        ..World::new(text(&page(&lines)), &[(p1(), store)])
                    };
                    let plan = now(world.job(Job::TakeIn(file()), Some(&open)).read())
                        .expect("a plan")
                        .plan;
                    let deletes = writes(&plan)
                        .iter()
                        .any(|w| matches!(w, BlockWrite::Delete(_)));
                    assert!(!deletes, "{old:?}, {new:?}, {lines:?}: {plan:?}");
                }
            }
        }
    }

    // Fixed cases, not drawn ones: only the order of the moves tells a deletion
    // from a line that the save did not reach.
    #[test]
    fn a_line_beside_an_open_write_goes_only_when_the_file_shows_a_later_line_than_its_section() {
        let page = |lines: &str| format!("page block:p1\n{lines}");
        let open = FileRecord {
            open_write: Some(exchange(
                &page("1 {l}\n>2 {m}\n>3 {n}\n4 {o}"),
                &page("1 {l}\n>2 {m}\n>3 {n}\n5 {o}"),
            )),
            ..synced(&page("1 {l}\n>2 {m}\n>3 {n}\n4 {o}"), None)
        };
        for (lines, gone) in [
            ("2 {m}", None),
            ("2 {m}\n4 {o}", Some("l")),
            ("1 {l}\n>3 {n}\n4 {o}", Some("m")),
        ] {
            let world = World {
                format: &MarkedLines,
                ..World::new(text(&page(lines)), &[(p1(), "1\n>2\n>3\n5")])
            };
            let plan = now(world.job(Job::TakeIn(file()), Some(&open)).read())
                .expect("a plan")
                .plan;
            let deleted: Vec<_> = writes(&plan)
                .iter()
                .filter_map(|w| match w {
                    BlockWrite::Delete(line) => Some(line.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                deleted,
                Vec::from_iter(gone.map(EntityUri::block)),
                "{lines:?}: {plan:?}"
            );
        }
    }

    // All cases, not drawn ones: the lines of the last sync, those that Holon
    // still has, an edit of the last line in the file, and an older store.
    #[test]
    fn a_line_that_the_open_write_brought_and_holon_deleted_stays_deleted() {
        const NEW: [&str; 3] = ["1 {l}", "2 {m}", "3 {n}"];
        let page = |lines: &[&str]| format!("page block:p1\n{}", lines.join("\n"));
        for in_base in [None, Some(0), Some(1), Some(2)] {
            let base = in_base.map(|n| page(&["0 {l}", "2 {m}"][..n]));
            let open = match &base {
                Some(base) => FileRecord {
                    open_write: Some(exchange(base, &page(&NEW))),
                    ..synced(base, None)
                },
                None => FileRecord {
                    base: Base::None,
                    open_write: Some(OpenWrite {
                        change: FileChange::New {
                            path: file(),
                            text: page(&NEW).into(),
                        },
                        ..exchange("", "")
                    }),
                    ..synced("", None)
                },
            };
            for (n, store) in ["", "1", "1\n2", "1\n2\n3"].into_iter().enumerate() {
                for (last, older) in ["3 {n}", "7 {n}"]
                    .into_iter()
                    .flat_map(|l| [(l, false), (l, true)])
                {
                    let world = World {
                        format: &MarkedLines,
                        older,
                        ..World::new(text(&page(&[NEW[0], NEW[1], last])), &[(p1(), store)])
                    };
                    let plan = now(world.job(Job::TakeIn(file()), Some(&open)).read())
                        .expect("a plan")
                        .plan;
                    let made: Vec<_> = writes(&plan)
                        .iter()
                        .filter_map(|w| match w {
                            BlockWrite::Create { block, .. } => Some(block.block.id.clone()),
                            _ => None,
                        })
                        .collect();
                    let back = |at: usize| at >= n && (older || (at == 2 && last != NEW[2]));
                    let expected: Vec<_> = (0..3)
                        .filter(|at| back(*at))
                        .map(|at| EntityUri::block(["l", "m", "n"][at]))
                        .collect();
                    assert_eq!(
                        made, expected,
                        "{in_base:?}, {store:?}, {last:?}, older {older}: {plan:?}"
                    );
                }
            }
        }
    }

    // All cases, not drawn ones: what else the user did in the file.
    #[test]
    fn a_line_that_holon_and_the_file_deleted_stays_when_holon_brings_it_back() {
        const SYNC: &str = "page block:p1\n1 {l}\n2 {m}\n3 {n}";
        let open = FileRecord {
            open_write: Some(exchange(SYNC, "page block:p1\n1 {l}\n3 {n}")),
            ..synced(SYNC, None)
        };
        for lines in ["1 {l}\n3 {n}", "5 {l}\n3 {n}", "1 {l}\n3 {n}\n7"] {
            let on_disk = format!("page block:p1\n{lines}");
            let world = World {
                format: &MarkedLines,
                ..World::new(text(&on_disk), &[(p1(), "1\n2\n3")])
            };
            let plan = now(world.job(Job::TakeIn(file()), Some(&open)).read())
                .expect("a plan")
                .plan;
            let deletes = writes(&plan)
                .iter()
                .any(|w| matches!(w, BlockWrite::Delete(_)));
            assert!(!deletes, "{lines:?}: {plan:?}");
        }
    }

    // All cases, not drawn ones: how the write ended without a change, which
    // lines Holon took off the page, what came between, and what else the user
    // did in the file.
    #[test]
    fn a_line_that_a_failed_write_left_in_the_file_is_not_cut_when_it_is_gone_there() {
        const LINES: [&str; 3] = ["1 {l}", "2 {m}", "3 {n}"];
        const ALL: &str = "1\n2\n3";
        let page = |lines: &[&str]| format!("page block:p1\n{}", lines.join("\n"));
        let sync = page(&LINES);
        let world = |disk: &str, store: &'static str| World {
            format: &MarkedLines,
            lands: Some(0),
            ..World::new(text(disk), &[(p1(), store)])
        };
        let not_out = |record: &FileRecord| -> Vec<LineId> {
            (record.lines.iter())
                .filter(|(_, mark)| **mark == LineMark::NotOut)
                .map(|(id, _)| id.clone())
                .collect()
        };
        let deleted = |disk: &str, store: &'static str, record: &FileRecord| -> Vec<LineId> {
            let world = world(disk, store);
            let plan = now(world.job(Job::TakeIn(file()), Some(record)).read())
                .expect("a plan")
                .plan;
            (writes(&plan).iter())
                .filter_map(|w| match w {
                    BlockWrite::Delete(id) => Some(id.clone()),
                    _ => None,
                })
                .collect()
        };
        for (left, store) in [(1, "1"), (2, "1\n2")] {
            let gone: Vec<LineId> = ["l", "m", "n"][left..]
                .iter()
                .map(|id| EntityUri::block(id))
                .collect();
            let known = synced(&sync, None);
            let emptied =
                new_record(&world(&page(&[]), store).run(Job::TakeIn(file()), Some(&known)));
            let no = || Reason("no right".into());
            for (no_slot, rewrites) in [
                (None, false),
                (Some(Failure::Never(no())), false),
                (Some(Failure::Now(no())), false),
                (Some(Failure::Never(no())), true),
                (Some(Failure::Now(no())), true),
            ] {
                let (job, before, disk) = match rewrites {
                    true => (rewrite(&emptied), &emptied, page(&[])),
                    false => (Job::WriteOut(p1()), &known, sync.clone()),
                };
                let failed = World {
                    not_new: no_slot.is_none().then(|| text(&sync)),
                    no_slot: no_slot.clone(),
                    ..world(&disk, store)
                };
                let end = failed.run(job, Some(before));
                let record = new_record(&end);
                let case = format!("{store:?}, {no_slot:?}, rewrites {rewrites}: {record:?}");
                assert_eq!(record.open_write, None, "{case}");
                assert_eq!(not_out(&record), gone, "{case}");
                let edited = page(&["5 {l}", LINES[1], LINES[2]]);
                let before_undo =
                    new_record(&world(&edited, store).run(Job::TakeIn(file()), Some(&record)));
                assert_eq!(not_out(&before_undo), gone, "{case}, {before_undo:?}");
                // Another write that does not start: the user cut the lines
                // before it.
                let cut = page(&LINES[..left]);
                let raced = World {
                    not_new: Some(text(&cut)),
                    ..world(&sync, "9\n2\n3")
                };
                let raced = new_record(&raced.run(Job::WriteOut(p1()), Some(&record)));
                assert_eq!(deleted(&cut, "9\n2\n3", &raced), [], "{case}, {raced:?}");
                for record in [&record, &before_undo] {
                    for first in ["1 {l}", "5 {l}", "7\n5 {l}"] {
                        let lines = [&[first], &LINES[1..left]].concat();
                        assert_eq!(deleted(&page(&lines), ALL, record), [], "{first:?}, {case}");
                    }
                }

                // The mark ends when the line is on the page and in the file.
                let written =
                    new_record(&world(&sync, ALL).run(Job::WriteOut(p1()), Some(&record)));
                let taken =
                    new_record(&world(&edited, ALL).run(Job::TakeIn(file()), Some(&record)));
                for later in [written, taken] {
                    assert_eq!(not_out(&later), [], "{case}, {later:?}");
                    assert_eq!(
                        deleted(&page(&LINES[..left]), ALL, &later),
                        gone,
                        "{case}, {later:?}"
                    );
                }
            }
        }
    }

    // All cases, not drawn ones: what the store says about the line m, which
    // only the open write has, and if the last sync has it too.
    #[test]
    fn a_write_that_makes_the_file_again_has_the_line_that_only_the_open_write_has() {
        let short = "page block:p1\n1 {l}";
        let long = "page block:p1\n1 {l}\n2 {m}";
        #[expect(clippy::type_complexity, reason = "the columns of one table")]
        let says: [(fn(&LineId) -> LineNow, bool); 3] = [
            (|_| LineNow::Deleted, false),
            (|_| LineNow::NotLoaded, true),
            (
                |_| LineNow::NotReachable(Box::new(blocks(&p1(), "1\n2")[2].clone())),
                true,
            ),
        ];
        for (base, (lacking, stays)) in [short, long].into_iter().flat_map(|b| says.map(|s| (b, s)))
        {
            let open = FileRecord {
                open_write: Some(exchange(base, long)),
                ..synced(base, None)
            };
            let world = World {
                format: &MarkedLines,
                lacking: Some(lacking),
                alone: true,
                ..World::new(
                    DiskSeen::Gone(GoneProof {
                        folder: String::new(),
                    }),
                    &[(p1(), "1")],
                )
            };
            let end = world.run(Job::WriteOut(p1()), Some(&open));
            let disk = world.disk.lock().expect("no panic").clone();
            let written = crate::decide::shown(&disk)
                .unwrap_or_else(|| panic!("no file, {base:?}, stays {stays}: {end:?}"))
                .text
                .to_string();
            assert_eq!(
                written,
                if stays { long } else { short },
                "{base:?}, {end:?}"
            );
            assert!(
                world.copies.lock().expect("no panic").is_empty(),
                "{base:?}, {end:?}"
            );
        }
    }

    // All cases, not drawn ones: where the store has the line m that left the
    // page, what it has in it, and the line n below it.
    #[test]
    fn a_line_leaves_its_file_for_the_root_of_the_store_only() {
        fn stored(id: &LineId, text: &str, parent: EntityUri) -> LineNow {
            LineNow::NotReachable(Box::new(StoredBlock {
                block: Block::new_text(id.clone(), parent.clone(), text),
                place: Place {
                    parent,
                    after: None,
                },
            }))
        }
        /// m at the root, and n still below it.
        fn at_root(id: &LineId) -> LineNow {
            match id.id() {
                "n" => stored(id, "3", EntityUri::block("m")),
                _ => stored(id, "2", EntityUri::no_parent()),
            }
        }
        let run = |job: Job,
                   disk: &str,
                   record: &FileRecord,
                   lacking: fn(&LineId) -> LineNow,
                   on_page: &'static str| {
            let world = World {
                format: &MarkedLines,
                lacking: Some(lacking),
                alone: true,
                ..World::new(DiskSeen::Text(shown(disk)), &[(p1(), on_page)])
            };
            let end = world.run(job, Some(record));
            let disk = world.disk.lock().expect("no panic").clone();
            let text = crate::decide::shown(&disk)
                .expect("the file stays")
                .text
                .to_string();
            let copies = world.copies.lock().expect("no panic").clone();
            (text, copies, end)
        };
        let short = "page block:p1\n1 {l}";
        let long = "page block:p1\n1 {l}\n2 {m}";
        let with_n = "page block:p1\n1 {l}\n2 {m}\n>3 {n}";
        let without_m = "page block:p1\n3 {n}\n1 {l}";
        #[expect(clippy::type_complexity, reason = "the columns of one table")]
        let says: [(fn(&LineId) -> LineNow, &str, &str); 6] = [
            (at_root, long, short),
            (at_root, with_n, without_m),
            (|m| stored(m, "2 new", EntityUri::no_parent()), long, short),
            (|m| stored(m, "5", EntityUri::no_parent()), long, long),
            (
                |m| stored(m, "2", EntityUri::block("not-a-page")),
                long,
                long,
            ),
            (|_| LineNow::NotLoaded, long, long),
        ];
        for (lacking, before, wanted) in says {
            let (text, copies, end) = run(
                Job::WriteOut(p1()),
                before,
                &synced(before, None),
                lacking,
                "1",
            );
            assert_eq!(text, wanted, "{before:?}, {end:?}");
            assert!(copies.is_empty(), "{end:?}");
        }

        // The move is undone: the line is on the page again.
        let (_, _, end) = run(Job::WriteOut(p1()), long, &synced(long, None), at_root, "1");
        let left = new_record(&end);
        let (text, copies, end) = run(Job::WriteOut(p1()), short, &left, at_root, "1\n2");
        assert_eq!(text, long, "{end:?}");
        assert!(copies.is_empty(), "{end:?}");

        // An edit of m that only the file has stays in the file, also after it
        // was taken in.
        let edited = "page block:p1\n1 {l}\n9 {m}";
        let (text, _, end) = run(
            Job::WriteOut(p1()),
            edited,
            &synced(long, None),
            at_root,
            "1",
        );
        assert_eq!(text, edited, "{end:?}");
        let (text, copies, end) = run(
            Job::TakeIn(file()),
            edited,
            &synced(long, None),
            at_root,
            "1",
        );
        assert_eq!(text, edited, "{end:?}");
        assert_eq!(copies, [Arc::from(edited)], "{end:?}");
        let (text, _, end) = run(Job::WriteOut(p1()), edited, &new_record(&end), at_root, "1");
        assert_eq!(text, edited, "{end:?}");
    }

    // All cases, not drawn ones: what the open write does to the line m, what
    // Holon and the file have in this line now, an edit of another line in the
    // file, and if the text from before the write came off the page.
    #[test]
    fn a_line_that_holon_changes_beside_an_open_write_never_goes_without_a_trace() {
        let page = |l: &str, m: Option<&str>, n: Option<&str>| {
            let m = m.map(|m| format!("\n{m} {{m}}")).unwrap_or_default();
            let n = n.map(|n| format!("\n{n} {{n}}")).unwrap_or_default();
            format!("page block:p1\n{l} {{l}}{m}{n}")
        };
        let taken_off = SlotSeen::Stamp(shown("").stamp);
        for (before, new, n) in [
            (Some("4"), Some("6"), Some("5")),
            (Some("4"), None, Some("5")),
            (None, Some("6"), None),
        ] {
            let sync = page("1", before, n);
            let open = FileRecord {
                open_write: Some(exchange(&sync, &page("1", new, n))),
                ..synced(&sync, None)
            };
            for (holon, on_disk, l, in_slot) in [before, Some("7")]
                .into_iter()
                .flat_map(|h| [None, Some("9"), before, new].map(|f| (h, f)))
                .flat_map(|(h, f)| ["1", "8"].map(|l| (h, f, l)))
                .flat_map(|(h, f, l)| {
                    [SlotSeen::Empty, taken_off.clone()].map(|slot| (h, f, l, slot))
                })
            {
                let on_page = [Some("1"), holon, n].into_iter().flatten();
                let mut store: BTreeMap<EntityUri, String> = ["l", "m", "n"]
                    .into_iter()
                    .zip(on_page)
                    .map(|(id, text)| (EntityUri::block(id), text.to_string()))
                    .collect();
                let lines = |store: &BTreeMap<EntityUri, String>| -> &'static str {
                    let lines: Vec<&str> = store.values().map(String::as_str).collect();
                    lines.join("\n").leak()
                };
                let disk = page(l, on_disk, n);
                let world = World {
                    format: &MarkedLines,
                    in_slot: in_slot.clone(),
                    lands: Some(0),
                    ..World::new(text(&disk), &[(p1(), lines(&store))])
                };
                let plan = now(world.job(Job::TakeIn(file()), Some(&open)).read())
                    .expect("a plan")
                    .plan;
                let case = format!(
                    "{before:?} to {new:?}, Holon {holon:?}, file {disk:?}, {in_slot:?}: {plan:?}"
                );
                for write in writes(&plan) {
                    match write {
                        BlockWrite::SetField {
                            block,
                            field: BlockWriteField::Content,
                            value: Some(holon_api::Value::String(text)),
                        } => {
                            store.insert(block.clone(), text.clone());
                        }
                        BlockWrite::Create { block, .. } => {
                            store.insert(block.block.id.clone(), block.block.content.clone());
                        }
                        BlockWrite::Delete(line) => {
                            store.remove(line);
                        }
                        other => panic!("{other:?}, {case}"),
                    }
                }

                let m = EntityUri::block("m");
                assert!(holon.is_none() || store.contains_key(&m), "{case}");
                let typed = [
                    holon,
                    on_disk.filter(|text| *text == "9"),
                    Some(l).filter(|text| *text == "8"),
                ];
                for word in typed.into_iter().flatten() {
                    let kept = copies(&plan)
                        .iter()
                        .flat_map(|text| text.lines())
                        .any(|line| line.starts_with(&format!("{word} ")));
                    let held = store.values().any(|text| text == word);
                    assert!(held || kept, "{word} is lost, {case}");
                }
                let noted = plan
                    .notes
                    .iter()
                    .any(|note| matches!(note, LineNote::PutBack { line, .. } if *line == m));
                let deleted = before.is_some() && new.is_some() && on_disk.is_none();
                assert_eq!(noted, deleted, "{case}");

                let end = world.run(Job::TakeIn(file()), Some(&open));
                assert_eq!(end.kept.len(), plan.copies.len(), "{case}");
                let after = end.after.expect("the take-in ends");
                let record = after.changes.iter().find_map(|change| match change {
                    RecordChange::Record(record) => Some(&**record),
                    _ => None,
                });
                let world = World {
                    format: &MarkedLines,
                    changes: Mutex::new(9),
                    ..World::new(text(&disk), &[(p1(), lines(&store))])
                };
                let next = now(world.job(Job::WriteOut(p1()), record).read())
                    .expect("a plan")
                    .plan;
                let written = match &next.act {
                    Act::File(FileChange::Exchange { text, .. }) => text.to_string(),
                    Act::Nothing => disk,
                    other => panic!("{other:?}, {case}"),
                };
                let text = |line: &str| store.get(&EntityUri::block(line)).map(String::as_str);
                let l = text("l").expect("the line l stays");
                assert_eq!(written, page(l, text("m"), text("n")), "{case}");
            }
        }
    }

    // All cases, not drawn ones: page or slot, with or without an edit of
    // Holon.
    #[test]
    fn a_changed_line_without_an_id_is_an_edit_of_its_line() {
        const OLD: &str = "page block:p1\n1\n2";
        const NOW: &str = "page block:p1\n1\n5";
        let new_ids = [("l", "1"), ("m", "2")]
            .into_iter()
            .zip(1..)
            .map(|((id, text), n)| NewId {
                place: EntityUri::block(&format!("place-{n}")),
                id: EntityUri::block(id),
                text: TextHash::of(text),
            });
        let without_ids = FileRecord {
            new_ids: new_ids.collect(),
            ..synced(OLD, None)
        };
        let slot = Some((slot_row(OLD), NOW));
        for store in ["1\n2", "1\n3"] {
            let page = World::new(text(NOW), &[(p1(), store)]);
            let in_slot = World {
                slot: slot.clone(),
                ..World::new(text(OLD), &[(p1(), store)])
            };
            // The page has no line with a text of the old one.
            let with_its_ids = World {
                slot: Some((
                    SlotRow {
                        new_ids: without_ids.new_ids.clone(),
                        ..slot_row(OLD)
                    },
                    NOW,
                )),
                ..World::new(text(OLD), &[(p1(), store)])
            };
            let job = Job::TakeSlot(SlotName("slot".into()));
            for (world, record, job) in [
                (page, without_ids.clone(), Job::TakeIn(file())),
                (
                    in_slot,
                    synced("page block:p1\n1 {l}\n2 {m}", None),
                    job.clone(),
                ),
                (
                    with_its_ids,
                    synced("page block:p1\n8 {l}\n9 {m}", None),
                    job,
                ),
            ] {
                let world = World {
                    format: &MarkedLines,
                    ..world
                };
                let plan = now(world.job(job, Some(&record)).read())
                    .expect("a plan")
                    .plan;
                let writes = match &plan.act {
                    Act::Store(change) => change.writes.as_slice(),
                    _ => &[],
                };
                let m = EntityUri::block("m");
                let edits =
                    |w: &BlockWrite| matches!(w, BlockWrite::SetField { block, .. } if *block == m);
                assert!(writes.iter().all(edits), "{store:?}: {plan:?}");
                let written = format!("{writes:?}").contains("\"5\"");
                let kept = copies(&plan).concat();
                if store == "1\n2" {
                    assert!(written && kept.is_empty(), "{plan:?}");
                } else {
                    // One text stands, the other one is in a copy.
                    assert!(
                        kept.contains(if written { "3 {m}" } else { "1\n5" }),
                        "{plan:?}"
                    );
                }
            }
        }
    }

    // All cases, not drawn ones: how many lines of the last sync have an id in
    // the record, and each kind of edit in the file.
    #[test]
    fn the_lines_of_a_last_sync_without_ids_are_those_of_the_page() {
        let id = EntityUri::block;
        for given in 0..=2 {
            let new_ids = [("l", "1"), ("m", "2")]
                .into_iter()
                .zip(1..)
                .map(|((id, text), n)| NewId {
                    place: EntityUri::block(&format!("place-{n}")),
                    id: EntityUri::block(id),
                    text: TextHash::of(text),
                });
            let record = FileRecord {
                new_ids: new_ids.take(given).collect(),
                ..synced("page block:p1\n1\n2", None)
            };
            let run = |now_in_file: &str| {
                let world = World::new(text(now_in_file), &[(p1(), "1\n2")]);
                World {
                    format: &MarkedLines,
                    ..world
                }
            };
            let end = run("page block:p1\n").run(Job::TakeIn(file()), Some(&record));
            let cause = new_record(&end).refusal.map(|r| r.cause);
            assert_eq!(cause, Some(Cause::Emptied), "{given}: {end:?}");
            let writes = |now_in_file| {
                let world = run(now_in_file);
                let plan = now(world.job(Job::TakeIn(file()), Some(&record)).read());
                let plan = plan.expect("a plan").plan;
                let Act::Store(change) = plan.act else {
                    panic!("{given}: {plan:?}")
                };
                change.writes
            };
            assert_eq!(
                writes("page block:p1\n1"),
                [BlockWrite::Delete(id("m"))],
                "{given}"
            );
            assert_eq!(
                writes("page block:p1\n2"),
                [BlockWrite::Delete(id("l"))],
                "{given}"
            );
            let edited = writes("page block:p1\n1\n5");
            let edits = |w: &BlockWrite| matches!(w, BlockWrite::SetField { block, .. } if *block == id("m"));
            assert!(
                !edited.is_empty() && edited.iter().all(edits),
                "{given}: {edited:?}"
            );
        }
    }

    // All cases, not drawn ones: the line of the user, or the one that Holon
    // made with its text, stands first.
    #[test]
    fn a_line_of_a_slot_is_not_a_newer_line_of_holon_with_its_text() {
        const CAME_OFF: &str = "page block:p1\n1";
        for (own, page) in [
            ("l", "page block:p1\n1 {l}\n1 {n}"),
            ("m", "page block:p1\n1 {n}\n1 {m}"),
        ] {
            let id = NewId {
                place: EntityUri::block("place-1"),
                id: EntityUri::block(own),
                text: TextHash::of("1"),
            };
            let page = page.replace("{n}", if own == "l" { "{m}" } else { "{l}" });
            let opened = FileRecord {
                new_ids: vec![id],
                open_write: Some(exchange(CAME_OFF, &page)),
                ..synced(CAME_OFF, None)
            };
            let row = crate::decide::slot_row(&opened, WallTime(0), Duration::ZERO, &PlainLines)
                .expect("an exchange");
            let world = World {
                format: &MarkedLines,
                slot: Some((row, "page block:p1\n5")),
                ..World::new(text(&page), &[(p1(), "1\n1")])
            };
            let job = Job::TakeSlot(SlotName("slot".into()));
            let record = synced(page.leak(), None);
            let plan = now(world.job(job, Some(&record)).read())
                .expect("a plan")
                .plan;
            let Act::Store(change) = &plan.act else {
                panic!("{own}: {plan:?}")
            };
            let edits = |w: &BlockWrite| matches!(w, BlockWrite::SetField { block, .. } if *block == EntityUri::block(own));
            assert!(
                !change.writes.is_empty() && change.writes.iter().all(edits),
                "{own}: {plan:?}"
            );
        }
    }

    // All cases, not drawn ones: page or slot, with or without an edit of
    // Holon.
    #[test]
    fn a_line_without_an_id_that_moves_past_others_keeps_its_id() {
        const OLD: &str = "page block:p1\n1 {l}\n2\n3 {n}";
        const NOW: &str = "page block:p1\n1 {l}\n3 {n}\n2";
        let m = EntityUri::block("m");
        let new_id = NewId {
            place: EntityUri::block("place-2"),
            id: m.clone(),
            text: TextHash::of("2"),
        };
        let without_id = FileRecord {
            new_ids: vec![new_id],
            ..synced(OLD, None)
        };
        for store in ["1\n2\n3", "1\n5\n3"] {
            let page = World::new(text(NOW), &[(p1(), store)]);
            let in_slot = World {
                slot: Some((slot_row(OLD), NOW)),
                ..World::new(text(OLD), &[(p1(), store)])
            };
            let job = Job::TakeSlot(SlotName("slot".into()));
            for (world, record, job) in [
                (page, without_id.clone(), Job::TakeIn(file())),
                (
                    in_slot,
                    synced("page block:p1\n1 {l}\n2 {m}\n3 {n}", None),
                    job,
                ),
            ] {
                let world = World {
                    format: &MarkedLines,
                    ..world
                };
                let plan = now(world.job(job, Some(&record)).read())
                    .expect("a plan")
                    .plan;
                let Act::Store(change) = &plan.act else {
                    panic!("{store:?}: {plan:?}")
                };
                let moves = |w: &BlockWrite| matches!(w, BlockWrite::Move { .. });
                assert!(change.writes.iter().all(moves), "{store:?}: {plan:?}");
                assert_eq!(plan.copies, [], "{store:?}: {plan:?}");
            }
        }
    }

    // Two fixed cases: a slot with a pasted line, as its old text has it and
    // changed.
    #[test]
    fn a_pasted_line_in_a_slot_is_the_one_of_its_old_text() {
        const PASTED: &str = "page block:p1\n1 {l}\n4 {l}";
        let page = World {
            format: &MarkedLines,
            lands: Some(1),
            ..World::new(text(PASTED), &[(p1(), "1")])
        };
        let synced = synced("page block:p1\n1 {l}", None);
        let mut record = new_record(&page.run(Job::TakeIn(file()), Some(&synced)));
        let [pasted] = &mut record.new_ids[..] else {
            panic!("{record:?}")
        };
        pasted.id = EntityUri::block("m");
        for (now_in_slot, edits) in [(PASTED, 0), ("page block:p1\n1 {l}\n5 {l}", 1)] {
            let world = World {
                format: &MarkedLines,
                slot: Some((slot_row(PASTED), now_in_slot)),
                ..World::new(text(PASTED), &[(p1(), "1\n4")])
            };
            let job = Job::TakeSlot(SlotName("slot".into()));
            let plan = now(world.job(job, Some(&record)).read())
                .expect("a plan")
                .plan;
            let writes = match &plan.act {
                Act::Store(change) => change.writes.as_slice(),
                _ => &[],
            };
            let m = EntityUri::block("m");
            let edit =
                |w: &BlockWrite| matches!(w, BlockWrite::SetField { block, .. } if *block == m);
            assert!(
                writes.len() == edits && writes.iter().all(edit),
                "{now_in_slot:?}: {plan:?}"
            );
        }
    }

    #[test]
    fn a_lost_line_is_kept_though_another_line_has_its_text() {
        let world = World {
            format: &MarkedLines,
            older: true,
            ..World::new(text("page block:p1\n"), &[(p1(), "1")])
        };
        let record = synced("page block:p1\n1 {l}\n1 {m}", None);
        let plan = |job, record: &FileRecord| {
            now(world.job(job, Some(record)).read())
                .expect("a plan")
                .plan
        };
        let refusal = plan(Job::TakeIn(file()), &record).marks.refusal;
        assert!(refusal.is_some());
        let record = FileRecord { refusal, ..record };
        let answer = plan(rewrite(&record), &record);
        assert_eq!(
            copies(&answer),
            ["page block:p1\n1 {l}\n1 {m}"],
            "{answer:?}"
        );
    }

    // Two fixed cases: the line that cannot be written has the value, or not.
    #[test]
    fn a_value_shown_in_part_stands_when_its_page_cannot_be_written() {
        for store in ["bad p=w6~more\n2", "1 p=w6~more\nbad"] {
            let on_disk = "page block:p1\n1 {l}\n2 {m}";
            let world = World {
                format: &MarkedLines,
                ..World::new(text(on_disk), &[(p1(), store)])
            };
            let record = synced("page block:p1\n1 p=w6 {l}\n2 {m}", None);
            let plan = now(world.job(Job::TakeIn(file()), Some(&record)).read())
                .expect("a plan")
                .plan;
            assert_eq!(plan.act, Act::Nothing, "{store:?}: {plan:?}");
            assert_eq!(copies(&plan), [on_disk], "{store:?}: {plan:?}");
            assert_eq!(plan.marks.refusal, None, "{store:?}: {plan:?}");
        }
    }

    // All cases, not drawn ones: how much of the value the file shows, and
    // whether another line, or this one, cannot be written.
    #[test]
    fn a_line_with_a_value_that_holon_added_is_not_deleted_by_the_file() {
        for (m, goes) in [
            ("2", true),
            ("2 p=w6", false),
            ("2 p=w6~more", false),
            // Nothing of it was ever in the file.
            ("2 p=~more", true),
            ("bad", false),
            ("2 p=bad", false),
        ] {
            for l in ["1", "bad"] {
                for left in ["1 {l}\n3 {n}", "3 {n}"] {
                    let lines: &'static str = format!("{l}\n{m}\n3").leak();
                    let world = World {
                        format: &MarkedLines,
                        ..World::new(text(&format!("page block:p1\n{left}")), &[(p1(), lines)])
                    };
                    let record = synced("page block:p1\n1 {l}\n2 {m}\n3 {n}", None);
                    let plan = now(world.job(Job::TakeIn(file()), Some(&record)).read());
                    let plan = plan.expect("a plan").plan;
                    let id = EntityUri::block("m");
                    let gone = matches!(&plan.act, Act::Store(c)
                        if c.writes.contains(&BlockWrite::Delete(id.clone())));
                    let noted = plan
                        .notes
                        .iter()
                        .any(|n| matches!(n, LineNote::PutBack { line, .. } if *line == id));
                    let case = format!("{l:?}, {m:?}, {left:?}: {plan:?}");
                    assert_eq!((gone, noted), (goes, !goes), "{case}");
                }
            }
        }
    }

    // All cases, not drawn ones: which of the known texts has the word, and at
    // which version the store is. The page was synced at 1, and the row of
    // the slot names 3: its text and an edit of Holon after it.
    #[test]
    fn the_text_of_a_slot_that_an_older_store_lost_goes_to_one_copy() {
        const OLD: &str = "page block:p1\n1 {l}\n2 {m}";
        const IN_SLOT: &str = "page block:p1\n1 {l}\n5 {m}";
        let job = || Job::TakeSlot(SlotName("slot".into()));
        let version = |no: u64| Some(StoreVersion(no.to_string()));
        let row_of = |end: JobEnd| {
            let changes = end.after.expect("an end").changes;
            let [RecordChange::Slot(row)] = &changes[..] else {
                panic!("{changes:?}")
            };
            row.clone()
        };
        let world = |row: &SlotRow, lines, at| World {
            format: &MarkedLines,
            slot: Some((row.clone(), IN_SLOT)),
            changes: Mutex::new(at),
            ..World::new(text(OLD), &[(p1(), lines)])
        };
        let page = |base| FileRecord {
            store: version(1),
            ..synced(base, None)
        };
        let first = World {
            lands: Some(1),
            ..world(&slot_row(OLD), "1\n2", 1)
        };
        let taken_in = row_of(first.run(job(), Some(&page(OLD))));
        assert_eq!(taken_in.store, version(3));
        for row in [slot_row(IN_SLOT), taken_in] {
            for at in 0..=4 {
                for (in_store, in_base, in_write) in [
                    (false, false, false),
                    (true, false, false),
                    (false, true, false),
                    (false, false, true),
                ] {
                    let text_of = |has| if has { IN_SLOT } else { OLD };
                    let mut world = world(&row, if in_store { "1\n5" } else { "1\n2" }, at);
                    let record = FileRecord {
                        open_write: in_write.then(|| exchange(OLD, IN_SLOT)),
                        ..page(text_of(in_base))
                    };
                    let went_back = row.store.is_some() && at < 3;
                    let lost = went_back && !in_store && !in_base && !in_write;
                    let case = format!(
                        "{:?}, store at {at}, in store {in_store}, base {in_base}, write {in_write}",
                        row.store
                    );
                    let plan = now(world.job(job(), Some(&record)).read())
                        .expect("a plan")
                        .plan;
                    assert_eq!(plan.act, Act::Nothing, "{case}");
                    assert_eq!(
                        copies(&plan),
                        Vec::from_iter(lost.then_some(IN_SLOT)),
                        "{case}"
                    );
                    world.keep_fails = true;
                    assert_eq!(
                        world.run(job(), Some(&record)).after.is_none(),
                        lost,
                        "{case}"
                    );
                    world.keep_fails = false;
                    let next = row_of(world.run(job(), Some(&record)));
                    assert_eq!(next.changed, row.changed.filter(|_| !lost), "{case}");
                    let store = if went_back {
                        version(at)
                    } else {
                        row.store.clone()
                    };
                    assert_eq!(next.store, store.filter(|_| !lost), "{case}");
                    // The same start a second time.
                    world.slot = Some((next, IN_SLOT));
                    assert_eq!(world.run(job(), Some(&record)).kept, [], "{case}");
                }
            }
        }
    }

    // All cases, not drawn ones: the text that the store lost comes in the
    // second step of a program that empties the file first.
    #[test]
    fn a_blank_text_in_a_slot_does_not_hide_that_the_store_went_back() {
        const OLD: &str = "page block:p1\n1 {l}\n2 {m}";
        const IN_SLOT: &str = "page block:p1\n1 {l}\n5 {m}";
        let job = || Job::TakeSlot(SlotName("slot".into()));
        let version = |no: u64| Some(StoreVersion(no.to_string()));
        let taken_in = SlotRow {
            store: version(3),
            changed: Some(WallTime(1)),
            ..slot_row(IN_SLOT)
        };
        let page = FileRecord {
            store: version(1),
            ..synced(OLD, None)
        };
        for blank in ["", " \n\n"] {
            for at in 0..=4 {
                let mut world = World {
                    format: &MarkedLines,
                    slot: Some((taken_in.clone(), blank)),
                    changes: Mutex::new(at),
                    ..World::new(text(OLD), &[(p1(), "1\n2")])
                };
                let end = world.run(job(), Some(&page));
                assert_eq!(end.kept, [], "{blank:?}, store at {at}");
                let changes = end.after.expect("an end").changes;
                let [RecordChange::Slot(row)] = &changes[..] else {
                    panic!("{changes:?}")
                };
                world.slot = Some((row.clone(), IN_SLOT));
                let kept = world.run(job(), Some(&page)).kept;
                assert_eq!(kept.len(), usize::from(at < 3), "{blank:?}, store at {at}");
            }
        }
    }

    // All cases, not drawn ones: each last sync, with and without lines in the
    // store, on an older store too, and the slot.
    #[test]
    fn a_file_without_any_text_never_takes_the_title_away() {
        for blank in ["", " \n\n"] {
            let known = |text: &str| Base::Known {
                text: text.into(),
                stamp: None,
            };
            let bases = [
                Base::None,
                Base::NotKnown(Reason("damaged".into())),
                known("page block:p1\n1\n2"),
                known("page block:p1\n"),
                known(blank),
            ];
            for (base, older, held) in bases.iter().flat_map(|base| {
                [(false, ""), (false, "1\n2"), (true, ""), (true, "1\n2")]
                    .map(|(o, h)| (base, o, h))
            }) {
                let record = FileRecord {
                    base: base.clone(),
                    ..synced("", None)
                };
                let world = World {
                    format: &BlankPages,
                    older,
                    ..World::new(text(blank), &[(p1(), held)])
                };
                let case = format!("{blank:?}, {base:?}, older {older}, {held:?}");
                let end = world.run(Job::TakeIn(file()), Some(&record));
                let refused = new_record(&end);
                let cause = refused.refusal.as_ref().map(|r| r.cause.clone());
                if *base == known(blank) {
                    assert_eq!(cause, None, "{case}: {end:?}");
                    world.run(
                        Job::WriteOut(p1()),
                        Some(&FileRecord {
                            store: None,
                            ..record
                        }),
                    );
                    let page = format!("page block:p1\n{held}");
                    assert_eq!(*world.disk.lock().expect("no panic"), text(&page), "{case}");
                    continue;
                }
                assert_eq!(cause, Some(Cause::Emptied), "{case}: {end:?}");
                let Job::Answer(asked, answer) = rewrite(&refused) else {
                    unreachable!()
                };
                let accept = Answer {
                    choice: Choice::AcceptRemoval,
                    ..answer
                };
                let plan = now(world.job(Job::Answer(asked, accept), Some(&refused)).read());
                let plan = plan.expect("a plan").plan;
                let writes = match &plan.act {
                    Act::Store(change) => change.writes.as_slice(),
                    _ => &[],
                };
                assert!(
                    writes.iter().all(|w| matches!(w, BlockWrite::Delete(_))),
                    "{case}: {plan:?}"
                );
                assert_eq!(plan.marks.refusal, None, "{case}: {plan:?}");
                assert_eq!(
                    plan.marks.base.as_ref().and_then(|b| match b {
                        Base::Known { text, .. } => Some(&**text),
                        _ => None,
                    }),
                    Some(blank),
                    "{case}"
                );
            }
            let formats: [&'static dyn Format; 2] = [&BlankPages, &PlainLines];
            for (n, format) in formats.into_iter().enumerate() {
                let slot = World {
                    format,
                    slot: Some((slot_row("page block:p1\n1"), blank)),
                    ..World::new(text("page block:p1\n1"), &[(p1(), "1")])
                };
                let job = Job::TakeSlot(SlotName("slot".into()));
                let record = synced("page block:p1\n1", None);
                let plan = now(slot.job(job, Some(&record)).read())
                    .expect("a plan")
                    .plan;
                assert_eq!(
                    (&plan.act, copies(&plan)),
                    (&Act::Nothing, vec![]),
                    "{blank:?}, {n}"
                );
            }
        }
    }

    // All cases, not drawn ones: each way to have no base, and both answers.
    #[test]
    fn a_file_without_lines_and_without_a_base_asks_when_the_page_has_lines() {
        let empty = "page block:p1\n";
        let no_base = |base| {
            Some(FileRecord {
                base,
                ..synced("", None)
            })
        };
        let bases = [
            Base::None,
            Base::NotKnown(Reason("damaged".into())),
            Base::Known {
                text: "garbled".into(),
                stamp: None,
            },
        ];
        for record in std::iter::once(None).chain(bases.map(no_base)) {
            for older in [false, true] {
                for held in ["1\n2", ""] {
                    let mut world = World {
                        older,
                        ..World::new(text(empty), &[(p1(), held)])
                    };
                    let end = world.run(Job::TakeIn(file()), record.as_ref());
                    let case = format!("{record:?}, older {older}, {held:?}: {end:?}");
                    let refused = new_record(&end);
                    let cause = refused.refusal.as_ref().map(|r| r.cause.clone());
                    assert_eq!(
                        cause,
                        (!held.is_empty()).then_some(Cause::Emptied),
                        "{case}"
                    );
                    assert_eq!(*world.disk.lock().expect("no panic"), text(empty), "{case}");
                    if held.is_empty() {
                        continue;
                    }
                    let Job::Answer(asked, answer) = rewrite(&refused) else {
                        unreachable!()
                    };
                    let accept = Answer {
                        choice: Choice::AcceptRemoval,
                        ..answer.clone()
                    };
                    let plan = now(world
                        .job(Job::Answer(asked.clone(), accept), Some(&refused))
                        .read())
                    .expect("a plan")
                    .plan;
                    let Act::Store(change) = &plan.act else {
                        panic!("{case}: {plan:?}")
                    };
                    let gone = ["l", "m"].map(|id| BlockWrite::Delete(EntityUri::block(id)));
                    assert_eq!(change.writes, gone, "{case}");
                    world.lands = Some(0);
                    world.run(Job::Answer(asked, answer), Some(&refused));
                    assert_eq!(
                        *world.disk.lock().expect("no panic"),
                        text("page block:p1\n1\n2"),
                        "{case}"
                    );
                }
            }
        }
    }
}
