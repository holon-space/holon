//! The lines of the net: which work goes first, and what one step costs.

use std::fmt::Debug;
use std::slice;

use echoes::Echo;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

use super::*;
use crate::record::Owed;

mod echoes;
mod pairing;

fn is_change(transition: &str) -> bool {
    pool_of(transition) == Some(ONE_CHANGE)
}

/// Longer than a slot must hold still, shorter than the time limit of a job.
const ROUND_S: u64 = 6;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Start {
    transition: String,
    subject: String,
    /// The number of jobs that had started when its subject began to wait.
    since: Option<usize>,
}

/// A vault and a store in which each call works. Only the job that changes
/// something waits until the test ends it.
struct World {
    hand: Hand,
    disk: BTreeMap<FileKey, Shown>,
    /// The pages that the store lost with their files.
    lost: BTreeSet<PageId>,
    slots: BTreeMap<SlotName, (SlotRow, Shown)>,
    store: u64,
    /// The feed tells each take-in as a change of its page.
    echo: Option<Echo>,
    /// While `false` the save of the store runs on.
    store_saves: bool,
    /// While `false` the follows run on.
    follows_end: bool,
    /// While `false` the looks and follows of a file that Holon only reads run
    /// on.
    only_read_ends: bool,
    /// Their texts name no page.
    without_id: BTreeSet<FileKey>,
    /// Each job in the order of the starts.
    jobs: Vec<Start>,
    /// Per subject: as [`Start::since`].
    waits: BTreeMap<String, usize>,
}

fn name(n: usize) -> String {
    format!("p{n:05}")
}

fn file_of(n: usize) -> FileKey {
    FileKey::parse(&format!("{}.org", name(n))).expect("a path")
}

/// Holon only reads it.
fn recipe_of(n: usize) -> FileKey {
    FileKey::parse(&format!("{}.cook", name(n))).expect("a path")
}

fn page_at(file: &FileKey) -> PageId {
    match file.as_str().ends_with(".cook") {
        true => crate::lines::page_of_file(file),
        false => page_of(number_of(file)),
    }
}

fn of_only_read(effect: &Effect) -> bool {
    match &effect.work {
        Work::Look(file) | Work::Follow(file, _) => file.as_str().ends_with(".cook"),
        _ => false,
    }
}

/// Its id is the one of its path, and a recipe with this path stands beside it.
const BESIDE_ITS_RECIPE: usize = 200;

fn page_of(n: usize) -> PageId {
    if n == BESIDE_ITS_RECIPE {
        return crate::lines::page_of_file(&file_of(n));
    }
    PageId::parse(&format!("block:{}", name(n))).expect("an id")
}

fn number_of(file: &FileKey) -> usize {
    let (_, name) = file
        .as_str()
        .rsplit_once('/')
        .unwrap_or(("", file.as_str()));
    name[1..6].parse().expect("the number of a page")
}

fn page_record(n: usize, on_disk: &Shown) -> FileRecord {
    FileRecord {
        file: file_of(n),
        page: page_of(n),
        ..record(on_disk)
    }
}

/// `slot` is the name of the slot, `n` its page.
fn slot_of(slot: &str, n: usize) -> SlotRow {
    SlotRow {
        file: file_of(n),
        page: page_of(n),
        ..slot_row(slot, 0)
    }
}

impl World {
    /// Pages with a file; the first `edited` files changed while Holon was off.
    /// Each start writes each other page once.
    fn start(pages: usize, edited: usize, slots: Vec<SlotRow>) -> Self {
        let before = shown("A", 1);
        let files = (0..pages).map(|n| page_record(n, &before)).collect();
        let text = |n| {
            if n < edited {
                shown("E", 9)
            } else {
                before.clone()
            }
        };
        let disk = (0..pages).map(|n| (file_of(n), text(n))).collect();
        let mut world = Self::loaded(files, disk, slots);
        world.waits = (edited..pages)
            .map(|n| (page_of(n).as_str().to_string(), 0))
            .collect();
        world.settle();
        world
    }

    /// Before the first call ends.
    fn loaded(files: Vec<FileRecord>, disk: BTreeMap<FileKey, Shown>, slots: Vec<SlotRow>) -> Self {
        let hand = Hand::start(Loaded {
            files,
            slots: slots.clone(),
            ..Loaded::default()
        });
        Self {
            hand,
            disk,
            slots: slots
                .into_iter()
                .map(|row| (row.name.clone(), (row, shown("B", 2))))
                .collect(),
            lost: BTreeSet::new(),
            store: 0,
            echo: None,
            store_saves: true,
            follows_end: true,
            only_read_ends: true,
            without_id: BTreeSet::new(),
            jobs: Vec::new(),
            waits: BTreeMap::new(),
        }
    }

    /// The jobs of the start ended.
    fn rested(mut self) -> Self {
        self.until_no_job_runs();
        assert!(self.waits.is_empty(), "{:?}", self.waits);
        self.jobs.clear();
        self
    }

    fn waits_from_now(&mut self, subject: &str) {
        self.waits
            .entry(subject.to_string())
            .or_insert(self.jobs.len());
    }

    fn event(&mut self, event: Event) {
        let from = self.hand.open.len();
        self.hand.event(event);
        LONGEST.with_borrow_mut(|longest| {
            if let Some(longest) = longest {
                self.count_the_lines(longest);
            }
        });
        for effect in &self.hand.open[from..] {
            let run = &self.hand.sync.running[&effect.id];
            if is_change(&run.transition) {
                let subject = run.subject.to_string();
                self.jobs.push(Start {
                    transition: run.transition.to_string(),
                    since: self.waits.remove(&subject),
                    subject,
                });
            }
        }
    }

    /// Keeps the most entries that each class of a line had after an event.
    fn count_the_lines(&self, longest: &mut BTreeMap<String, usize>) {
        let sync = &self.hand.sync;
        for line in LINES {
            for class in sync.subjects(line) {
                let entries = sync.exec.tokens().row(line, &class).count();
                let most = longest.entry(format!("{line} {class:?}")).or_default();
                *most = entries.max(*most);
            }
        }
    }

    fn pages_change(&mut self, pages: Vec<PageId>) {
        self.store += 1;
        for page in &pages {
            self.waits_from_now(page.as_str());
        }
        self.event(Event::StoreChanged {
            doc: StoreDoc::Global,
            no: ChangeNo(self.store),
            pages,
            from_device: false,
        });
    }

    fn slot_changes_beside_its_job(&mut self, n: usize, new: Shown) {
        let slot = format!("s{n}");
        let i = self.running_job();
        if i.is_some_and(|i| *self.hand.sync.running[&self.hand.open[i].id].subject == *slot) {
            self.slots.get_mut(&SlotName(slot)).expect("a slot").1 = new;
        }
    }

    fn edit_file(&mut self, n: usize, new: Shown) {
        self.disk.insert(file_of(n), new);
        self.waits_from_now(file_of(n).as_str());
        self.event(Event::FileTouched(file_of(n)));
    }

    fn recipe_that_runs(&self) -> Option<(usize, String)> {
        let i = self.hand.open.iter().position(of_only_read)?;
        let run = &self.hand.sync.running[&self.hand.open[i].id];
        Some((i, run.subject.clone()))
    }

    /// The files changed. After three seconds this job started.
    fn brings_the_job(&mut self, files: &[FileKey], job: &str, subject: &str) {
        let from = self.jobs.len();
        for file in files {
            self.event(Event::FileTouched(file.clone()));
        }
        for _ in 0..3 {
            for _ in 0..6 {
                self.settle();
                self.end_job();
            }
            self.hand.clock += 1;
            self.event(Event::Due);
        }
        self.settle();
        self.until_no_job_runs();
        let started = |j: &Start| j.transition == job && j.subject == subject;
        assert!(
            self.jobs[from..].iter().any(started),
            "no {job} of {subject} beside the recipes: {:?}\n{}",
            self.jobs,
            self.hand.table()
        );
    }

    /// Their pages stay, and the person is asked. A recipe that Holon knows
    /// shows that the vault is there, so then the files were deleted.
    fn all_files_go(&mut self) {
        let from = self.jobs.len();
        let (went, stay): (BTreeMap<_, _>, BTreeMap<_, _>) = std::mem::take(&mut self.disk)
            .into_iter()
            .partition(|(file, _)| !file.as_str().ends_with(".cook"));
        self.disk = stay;
        for file in went.into_keys() {
            self.event(Event::FileTouched(file));
        }
        let sync = &self.hand.sync;
        let knows_a_recipe = sync.records.keys().any(|f| f.as_str().ends_with(".cook"));
        // The job that starts then asks, or lets the page go.
        let mut calls = 0;
        while !self.jobs[from..].iter().any(|j| j.transition == PAGE_LOST) {
            self.settle();
            if !self.end_job() {
                self.hand.clock += 1;
                self.event(Event::Due);
            }
            calls += 1;
            assert!(calls < 40, "the pages wait\n{}", self.hand.table());
        }
        assert_eq!(
            self.hand.sync.gone_together.pages.is_empty(),
            knows_a_recipe,
            "{:?}\n{}",
            self.jobs,
            self.hand.table()
        );
    }

    /// Ends at most `calls` calls of recipes until this is so.
    fn after_calls(&mut self, calls: usize, is_so: impl Fn(&Self) -> bool, what: &str) {
        for _ in 0..calls {
            for _ in 0..2 {
                self.settle();
                self.until_no_job_runs();
                self.event(Event::Due);
            }
            self.settle();
            self.until_no_job_runs();
            if is_so(self) {
                return;
            }
            if let Some((i, _)) = self.recipe_that_runs() {
                self.end(i);
            }
            // A second, but no call may hang in all of them.
            self.hand.clock += 1;
        }
        panic!("{what} waits: {:?}\n{}", self.jobs, self.hand.table());
    }

    /// `news`: so many recipes changed or went, this one too. Each has an owed
    /// follow, a look and a follow, and one of the others goes between.
    fn a_recipe_goes(&mut self, file: FileKey, news: usize) {
        let known = self.hand.sync.records.contains_key(&file);
        let from = self.jobs.len();
        self.disk.remove(&file);
        self.event(Event::FileTouched(file.clone()));
        let page = page_at(&file);
        let goes = |world: &Self| {
            let of_page = |j: &Start| j.transition == PAGE_LOST && j.subject == page.as_str();
            !known || world.jobs[from..].iter().any(of_page)
        };
        self.after_calls(6 * news + 4, goes, "the page of a recipe that went");
    }

    /// See [`Self::a_recipe_goes`].
    fn a_recipe_changes_beside_a_backlog(&mut self, file: FileKey, new: Shown, news: usize) {
        let text = new.text.clone();
        self.disk.insert(file.clone(), new);
        self.event(Event::FileTouched(file.clone()));
        let follows = |world: &Self| {
            let taken_in = world.hand.sync.records.get(&file).is_some_and(
                |r| matches!(&r.base, Base::Known { text: base, .. } if *base == text),
            );
            taken_in
                && world
                    .hand
                    .open
                    .iter()
                    .any(|e| matches!(&e.work, Work::Follow(followed, _) if *followed == file))
        };
        self.after_calls(6 * news + 2, follows, "the follow of a changed recipe");
    }

    /// The backlog has more than `calls` calls.
    fn a_recipe_changes_all_the_time(&mut self, file: &FileKey, calls: usize) {
        let mut others = 0;
        for _ in 0..calls {
            self.event(Event::FileTouched(file.clone()));
            let (i, subject) = self.recipe_that_runs().expect("a recipe has work");
            others += usize::from(subject != file.as_str());
            self.end(i);
            self.settle();
            self.until_no_job_runs();
        }
        assert!(
            others + 1 >= calls / 2,
            "{others} of {calls} calls for the recipes that wait\n{}",
            self.hand.table()
        );
    }

    /// Ends all calls but the one job.
    fn settle(&mut self) {
        self.settle_with(|_, _| {});
    }

    fn settle_with(&mut self, mut before_look: impl FnMut(&SlotName, &mut Shown)) {
        while let Some(i) = self.call_that_ends() {
            if let Work::LookSlot { slot, .. } = &self.hand.open[i].work {
                let (_, text) = self.slots.get_mut(slot).expect("a slot of this vault");
                before_look(slot, text);
            }
            self.end(i);
        }
    }

    /// Not the one job, and no save of the store or follow that runs on.
    fn call_that_ends(&self) -> Option<usize> {
        let running = &self.hand.sync.running;
        let ends = |e: &Effect| {
            !is_change(&running[&e.id].transition)
                && (self.store_saves || !matches!(e.work, Work::SaveStore(_)))
                && (self.follows_end || !matches!(e.work, Work::Follow(..)))
                && (self.only_read_ends || !of_only_read(e))
        };
        self.hand.open.iter().position(ends)
    }

    fn running_job(&self) -> Option<usize> {
        let running = &self.hand.sync.running;
        self.hand
            .open
            .iter()
            .position(|e| is_change(&running[&e.id].transition))
    }

    fn end_job(&mut self) -> bool {
        let job = self.running_job();
        if let Some(i) = job {
            self.end(i);
        }
        job.is_some()
    }

    fn end(&mut self, i: usize) {
        let effect = self.hand.open.remove(i);
        let taken_in = match &effect.work {
            Work::Job(Job::TakeIn(file)) => Some(page_at(file)),
            _ => None,
        };
        if let (Some(Echo::BeforeTheEnd), Some(page)) = (self.echo, &taken_in) {
            self.pages_change(vec![page.clone()]);
        }
        if let Work::Scan {
            known: Some(known), ..
        } = &effect.work
        {
            let read = (self.disk.keys())
                .find(|file| file.as_str().ends_with(".cook") && !known.contains_key(*file));
            assert_eq!(read, None, "a listing that proves reads a recipe");
        }
        let end = match &effect.work {
            Work::Scan { .. } => End::Scan(Ok(Listing {
                files: self
                    .disk
                    .iter()
                    .map(|(file, text)| Listed {
                        file: file.clone(),
                        stamp: text.stamp,
                        kind: ListedKind::Page,
                    })
                    .collect(),
                still: true,
                ..Listing::default()
            })),
            Work::Look(file) => match self.disk.get(file) {
                Some(text) => End::Look {
                    disk: DiskSeen::Text(text.clone()),
                    names: Some(Names::Page(
                        (!file.as_str().ends_with(".cook") && !self.without_id.contains(file))
                            .then(|| page_at(file)),
                    )),
                },
                None => sees_page(DiskSeen::Gone(crate::file_port::GoneProof {
                    folder: String::new(),
                })),
            },
            Work::LookSlot { slot, text: false } => {
                End::LookSlot(SlotSeen::Stamp(self.slots[slot].1.stamp))
            }
            Work::LookSlot { slot, text: true } => {
                End::SlotText(DiskSeen::Text(self.slots[slot].1.clone()))
            }
            Work::Job(Job::TakeIn(file)) => self.synced_or_gone(file.clone()),
            // The store has no such page, so there is nothing to write.
            Work::Job(Job::WriteOut(page)) if self.lost.contains(page) => {
                End::Job(Box::new(JobEnd {
                    after: Some(After::default()),
                    ..JobEnd::default()
                }))
            }
            Work::Job(Job::WriteOut(page)) => {
                let home = self.hand.sync.home_of(page.as_str()).unwrap_or_else(|| {
                    let recipe = self.disk.keys().find(|file| page_at(file) == *page);
                    assert_eq!(recipe, None, "{page} gets a file beside its recipe");
                    let name = page.as_str().strip_prefix("block:").expect("a page");
                    format!("{name}.org")
                });
                self.synced_or_gone(file_key(&home))
            }
            Work::Job(Job::PageLost(page)) => {
                let record_ended = self.hand.sync.home_of(page.as_str()).is_none();
                self.store += u64::from(record_ended);
                if record_ended {
                    self.lost.insert(page.clone());
                }
                loses(&self.hand, page, self.store)
            }
            Work::Job(Job::TakeSlot(slot)) => {
                // It reads the last text of the slot.
                self.waits.remove(&slot.0);
                let (row, text) = self.slots.get_mut(slot).expect("a slot of this vault");
                row.decided = (text.stamp, TextHash::of(&text.text));
                row.old = Base::Known {
                    text: text.text.clone(),
                    stamp: Some(text.stamp),
                };
                End::Job(Box::new(JobEnd {
                    after: Some(After {
                        changes: vec![RecordChange::Slot(row.clone())],
                        ..After::default()
                    }),
                    ..JobEnd::default()
                }))
            }
            Work::RemoveSlot(slot, _) => {
                self.slots.remove(slot).expect("a slot of this vault");
                End::RemoveSlot(SlotEnd::Removed)
            }
            Work::Follow(..) => End::Follow(Ok(())),
            Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(self.store))),
            Work::SaveRecords(_) => End::SaveRecords(Ok(())),
            other => panic!("not in this vault: {other:?}"),
        };
        self.event(Event::Ended(effect.id, Ended(end)));
        if let (Some(Echo::AfterTheEnd), Some(page)) = (self.echo, taken_in) {
            self.pages_change(vec![page]);
        }
    }

    /// The last text of the file is the base now, so no take-in is owed.
    /// A job makes no file again that a person took away.
    fn synced_or_gone(&mut self, file: FileKey) -> End {
        if self.disk.contains_key(&file) || !self.hand.sync.records.contains_key(&file) {
            return self.synced(file);
        }
        End::Job(Box::new(JobEnd {
            seen: Some(DiskSeen::Gone(crate::file_port::GoneProof {
                folder: String::new(),
            })),
            after: Some(After::default()),
            ..JobEnd::default()
        }))
    }

    fn synced(&mut self, file: FileKey) -> End {
        self.waits.remove(file.as_str());
        let n = number_of(&file);
        // The first write of a page opens its record, then makes its file.
        let opened = (!self.disk.contains_key(&file)).then(|| FileRecord {
            base: Base::None,
            open_write: Some(crate::record::OpenWrite {
                change: crate::file_port::FileChange::New {
                    path: file.clone(),
                    text: "A".into(),
                },
                slot: SlotName("first".into()),
                lines: BTreeSet::new(),
            }),
            ..page_record(n, &shown("A", 1))
        });
        let on_disk = self
            .disk
            .entry(file.clone())
            .or_insert_with(|| shown("A", 1));
        let mut records = self.hand.sync.records.values();
        let home =
            records.find(|r| r.page == page_at(&file) && r.file != file && !r.only_refused());
        let synced = FileRecord {
            file: file.clone(),
            page: page_at(&file),
            owes: match self.hand.sync.format.writes(&file) {
                true => BTreeSet::new(),
                false => BTreeSet::from([Owed::Rows]),
            },
            ..page_record(n, on_disk)
        };
        let record = match home {
            Some(home) => FileRecord {
                base: Base::None,
                refusal: Some(crate::record::Refusal {
                    cause: crate::record::Cause::SecondFile {
                        home: home.file.clone(),
                    },
                    saw: Some(TextHash::of(&on_disk.text)),
                    names: BTreeSet::new(),
                    page: Some(TextHash::of("page")),
                }),
                ..synced
            },
            None => synced,
        };
        End::Job(Box::new(JobEnd {
            opened,
            seen: Some(DiskSeen::Text(on_disk.clone())),
            path: Some(file),
            after: Some(After {
                changes: vec![RecordChange::Record(Arc::new(record))],
                ..After::default()
            }),
            ..JobEnd::default()
        }))
    }

    /// The slots with a text that no job took in, wait.
    fn slots_with_news_wait(&mut self) {
        let news: Vec<String> = self
            .slots
            .iter()
            .filter(|(_, (row, text))| row.decided != (text.stamp, TextHash::of(&text.text)))
            .map(|(slot, _)| slot.0.clone())
            .collect();
        for slot in news {
            self.waits_from_now(&slot);
        }
    }

    fn time_goes_on(&mut self) {
        self.hand.clock += ROUND_S;
        self.event(Event::Due);
    }

    fn until_no_job_runs(&mut self) {
        while self.end_job() {
            self.settle();
        }
    }
}

/// The fixed cases first, then `cases` drawn ones.
fn for_each_case<C: Clone + Debug>(
    cases: u32,
    fixed: Vec<C>,
    drawn: impl Strategy<Value = C>,
    check: impl Fn(C),
) {
    for case in fixed {
        println!("fixed case {case:?}");
        check(case);
    }
    let cases = ProptestConfig::default().cases.min(cases);
    TestRunner::new(ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&drawn, |case| {
        check(case);
        Ok(())
    })
    .unwrap_or_else(|e| panic!("{e}"));
}

fn bit(mask: u8, n: usize) -> bool {
    mask >> n & 1 == 1
}

#[derive(Debug, Clone, Copy)]
enum Kind {
    Writes,
    TakeIns,
    Slots,
}

/// In each round some subjects change, also those that wait already, while one
/// job runs; then this job ends.
fn goes_after_at_most_one_job_of_each_other(kind: Kind, subjects: usize, rounds: &[u8]) {
    let slots = match kind {
        Kind::Slots => (0..subjects)
            .map(|n| slot_of(&format!("s{n}"), n))
            .collect(),
        Kind::Writes | Kind::TakeIns => Vec::new(),
    };
    let mut world = World::start(subjects, 0, slots).rested();
    let mut version = 10;
    let mut next_text = || {
        version += 1;
        shown(&format!("C{version}"), version)
    };
    let quiet = std::iter::repeat_n(0, subjects + 3);
    for mask in rounds.iter().copied().chain(quiet) {
        world.slots_with_news_wait();
        world.time_goes_on();
        world.settle_with(|slot, text| {
            let n = slot.0[1..].parse().expect("the number of a slot");
            if bit(mask, n) {
                *text = next_text();
            }
        });
        for n in (0..subjects).filter(|n| bit(mask, *n)) {
            match kind {
                Kind::Writes => world.pages_change(vec![page_of(n)]),
                Kind::TakeIns => world.edit_file(n, next_text()),
                // The job reads a newer text than the last look.
                Kind::Slots => world.slot_changes_beside_its_job(n, next_text()),
            }
            world.settle();
        }
        world.end_job();
        world.settle();
    }
    let table = || format!("{:?}\n{}", world.jobs, world.hand.table());
    assert!(
        world.waits.is_empty(),
        "{:?} wait\n{}",
        world.waits,
        table()
    );
    for (at, job) in world.jobs.iter().enumerate() {
        let before = &world.jobs[job.since.unwrap_or(at)..at];
        let others: BTreeSet<_> = before.iter().map(|j| (&j.transition, &j.subject)).collect();
        assert_eq!(others.len(), before.len(), "{job:?}\n{}", table());
    }
}

// With two subjects the save after a job lets the other one go first in any
// order.
#[test]
fn work_that_waits_goes_after_at_most_one_job_of_each_other_subject() {
    let all_the_time = |kind| (kind, 3, vec![0xff; 12]);
    for_each_case(
        32,
        vec![
            all_the_time(Kind::Writes),
            all_the_time(Kind::TakeIns),
            all_the_time(Kind::Slots),
            // The first slot has a new text again before the last one had its
            // turn.
            (Kind::Slots, 5, vec![0xff; 12]),
        ],
        (
            prop_oneof![Just(Kind::Writes), Just(Kind::TakeIns), Just(Kind::Slots)],
            3..=5_usize,
            prop::collection::vec(prop_oneof![Just(0xff), any::<u8>()], 1..16),
        ),
        |(kind, subjects, rounds)| {
            goes_after_at_most_one_job_of_each_other(kind, subjects, &rounds)
        },
    );
}

/// The first `backlog` files changed while Holon was off; `writes` other pages
/// change while Holon runs. The first of these has `compared` slots that each
/// start compares with the store.
fn backlog_and_writes_take_turns(
    backlog: usize,
    compared: usize,
    writes: usize,
    rounds: &[u8],
    stop: bool,
) {
    let slots = (0..compared).map(|n| SlotRow {
        changed: Some(WallTime(0)),
        ..slot_of(&format!("s{n:03}"), backlog)
    });
    let mut world = World::start(backlog + writes, backlog, slots.collect());
    let first_write = backlog;
    let backlog = backlog + compared;
    let mut edits: Vec<(PageId, usize)> = Vec::new();
    let mut stopped_at = usize::MAX;
    for mask in rounds {
        world.time_goes_on();
        world.settle();
        for n in (0..writes).filter(|n| bit(*mask, *n)) {
            let page = page_of(first_write + n);
            edits.push((page.clone(), world.jobs.len()));
            world.pages_change(vec![page]);
            world.settle();
        }
        world.end_job();
        world.settle();
    }
    if stop {
        stopped_at = world.jobs.len();
        world.event(Event::Stop);
        world.settle();
    }
    world.until_no_job_runs();

    let table = || format!("{:?}\n{}", world.jobs, world.hand.table());
    let of_backlog = |j: &Start| [TAKE_IN, TAKE_SLOT].contains(&&*j.transition);
    let taken = |jobs: &[Start]| jobs.iter().filter(|j| of_backlog(j)).count();
    assert!(
        world.waits.is_empty(),
        "{:?} wait\n{}",
        world.waits,
        table()
    );
    assert!(stop || taken(&world.jobs) == backlog, "{}", table());
    let is_write = |(_, job): &(usize, &Start)| job.transition == WRITE_OUT;
    // The line of the writes gets shorter although each file adds a write.
    let edit_waits = |at: usize| {
        edits.iter().any(|(page, since)| {
            let written = |j: &Start| j.transition == WRITE_OUT && j.subject == page.as_str();
            *since <= at && !world.jobs[*since..at].iter().any(written)
        })
    };
    for (at, write) in world.jobs.iter().enumerate().filter(is_write) {
        let before = &world.jobs[..at];
        let files = before.iter().filter(|j| j.transition == TAKE_IN).count();
        // The slots of a page wait while the record of its write is saved.
        let written = before.last().map(|j| &*j.subject);
        let can_go = files < first_write || written != Some(page_of(first_write).as_str());
        if at < stopped_at && taken(before) < backlog && can_go {
            // The backlog waits for the first looks; one write can start
            // before.
            let in_a_row = before.iter().rev().take_while(|j| !of_backlog(j)).count();
            let most = if edit_waits(at) { 3 } else { 0 };
            assert!(
                in_a_row <= most,
                "{in_a_row} writes and one more before the backlog: {}",
                table()
            );
        }
        // The page is compared with its file after the take-in of the file.
        let since = write.since.or_else(|| {
            let taken_in = |j: &Start| {
                j.transition == TAKE_IN && write.subject == format!("block:{}", &j.subject[..6])
            };
            Some(before.iter().rposition(taken_in)? + 1)
        });
        let waited = &before[since.expect("only a page that changed")..];
        // The write waits while the record of its own slot is saved.
        let own_slot =
            |j: &Start| j.transition == TAKE_SLOT && write.subject == page_of(first_write).as_str();
        for two in waited.windows(2) {
            assert!(
                !of_backlog(&two[0]) || own_slot(&two[0]) || !of_backlog(&two[1]),
                "{write:?} waited for two jobs of the backlog in a row: {}",
                table()
            );
        }
    }
}

#[test]
fn the_backlog_of_the_start_and_the_writes_take_turns() {
    for_each_case(
        32,
        vec![
            (4, 0, 3, vec![0xff; 10], false),
            (6, 0, 3, vec![0xff; 3], true),
            (1, 20, 3, vec![0xff; 6], false),
        ],
        (
            1..=6_usize,
            0..=6_usize,
            1..=4_usize,
            prop::collection::vec(prop_oneof![Just(0xff), any::<u8>()], 1..12),
            any::<bool>(),
        ),
        |(backlog, compared, writes, rounds, stop)| {
            backlog_and_writes_take_turns(backlog, compared, writes, &rounds, stop);
        },
    );
}

/// `known` recipes owe their rows since the last run, `new` ones have no
/// record. None of their calls ends before the stop, or each does.
#[derive(Debug, Clone)]
struct Recipes {
    pages: usize,
    known: usize,
    new: usize,
    calls_end: bool,
    edits: Vec<(usize, Edit)>,
}

#[derive(Debug, Clone, Copy)]
enum Edit {
    Outside,
    InHolon,
    /// A person changes a recipe.
    OfARecipe,
    ARecipeGoes,
    AFileGoes,
    AFileMoves,
    /// All the files that Holon writes too.
    AllFilesGo,
    NewFileWithoutId,
    /// For example of a sync, and then a file of a person changes.
    ManyRecipesCome,
    /// See [`BESIDE_ITS_RECIPE`].
    BesideItsRecipe,
    /// A page that Holon made.
    NewPage,
    /// The store has the page of a recipe, for example since an older version.
    PageOfARecipe,
}

fn recipes_hold_back_no_edit_and_no_stop(case: &Recipes) {
    let before = shown("A", 1);
    let recipe = |n: usize| recipe_of(case.pages + n);
    let known = (0..case.known).map(|n| FileRecord {
        file: recipe(n),
        page: page_at(&recipe(n)),
        owes: BTreeSet::from([Owed::Rows]),
        ..page_record(case.pages + n, &before)
    });
    // Each edit has a file of its own that can go.
    let own = |i: usize| 300 + i;
    let pages = || {
        (0..case.pages)
            .chain([BESIDE_ITS_RECIPE])
            .chain((0..case.edits.len()).map(own))
    };
    let files = pages().map(|n| page_record(n, &before));
    let disk = pages()
        .map(file_of)
        .chain([recipe_of(BESIDE_ITS_RECIPE)])
        .chain((0..case.known + case.new).map(recipe))
        .map(|file| (file, before.clone()));
    let mut world = World::loaded(files.chain(known).collect(), disk.collect(), Vec::new());
    world.only_read_ends = case.calls_end;
    world.settle();
    assert!(
        world.hand.sync.first_looks_done(),
        "the start waits for a recipe\n{}",
        world.hand.table()
    );
    // The recipes that a sync brings take their turns beside a person's.
    let news = |i: usize| -> usize {
        let count = |e: &(usize, Edit)| match e.1 {
            Edit::OfARecipe | Edit::ARecipeGoes => 1,
            Edit::ManyRecipesCome => 12,
            _ => 0,
        };
        case.edits[..=i].iter().map(count).sum()
    };
    let recipes_run = |world: &World| world.hand.open.iter().filter(|e| of_only_read(e)).count();
    for (i, (n, edit)) in case.edits.iter().enumerate() {
        let (page, stamp) = (n % case.pages, 10 + i as u64);
        // With recipes that end, the edit comes beside their backlog.
        if !case.calls_end {
            world.until_no_job_runs();
            // Two edits together can last as long as the time limit of a call,
            // and a file that hangs holds back the pages of others for a while.
            if let Some((run, _)) = world.recipe_that_runs().filter(|_| i > 0) {
                world.end(run);
                world.settle();
                world.until_no_job_runs();
            }
        }
        match edit {
            Edit::Outside => world.edit_file(page, shown(&format!("E{i}"), stamp)),
            Edit::InHolon => world.pages_change(vec![page_of(page)]),
            Edit::BesideItsRecipe => world.pages_change(vec![page_of(BESIDE_ITS_RECIPE)]),
            Edit::AFileGoes | Edit::AFileMoves => {
                let (old, page) = (file_of(own(i)), page_of(own(i)));
                let text = world.disk.remove(&old).expect("its own file");
                if let Edit::AFileMoves = edit {
                    let new = FileKey::parse(&format!("moved/{}", old.as_str())).expect("a path");
                    world.disk.insert(new.clone(), text);
                    world.brings_the_job(&[old, new.clone()], TAKE_IN, new.as_str());
                } else {
                    world.brings_the_job(&[old], PAGE_LOST, page.as_str());
                }
                continue;
            }
            // With recipes that end, one can be known before the listing.
            Edit::AllFilesGo if case.calls_end => {}
            Edit::AllFilesGo => {
                // The stand-in of the next job cannot ask.
                world.all_files_go();
                return;
            }
            Edit::ManyRecipesCome => {
                for n in 0..12 {
                    let file = recipe_of(500 + 20 * i + n);
                    world.disk.insert(file.clone(), before.clone());
                    world.event(Event::FileTouched(file));
                }
                for _ in 0..2 {
                    world.settle();
                    world.hand.clock += 1;
                    world.event(Event::Due);
                }
                world.settle();
                world.edit_file(page, shown(&format!("E{i}"), stamp));
            }
            Edit::NewFileWithoutId => {
                let file = file_of(400 + i);
                world.disk.insert(file.clone(), shown(&format!("E{i}"), 0));
                world.without_id.insert(file.clone());
                world.brings_the_job(slice::from_ref(&file), TAKE_IN, file.as_str());
                continue;
            }
            Edit::OfARecipe | Edit::ARecipeGoes
                if case.calls_end || *n >= case.known + case.new => {}
            // shortcut: a page that the store has gets a file after its unread
            // recipe went, and this stand-in has no such file; draw it when the
            // page goes with its recipe.
            Edit::ARecipeGoes
                if !world.hand.sync.records.contains_key(&recipe(*n))
                    && (case.edits[..i].iter())
                        .any(|(m, e)| m == n && matches!(e, Edit::PageOfARecipe)) => {}
            Edit::ARecipeGoes => world.a_recipe_goes(recipe(*n), news(i)),
            Edit::OfARecipe => {
                let text = shown(&format!("E{i}"), stamp);
                world.a_recipe_changes_beside_a_backlog(recipe(*n), text, news(i));
            }
            Edit::NewPage => world.pages_change(vec![page_of(100 + i)]),
            Edit::PageOfARecipe if !world.disk.contains_key(&recipe(*n)) => {}
            Edit::PageOfARecipe => {
                let page = page_at(&recipe(*n));
                world.pages_change(vec![page.clone()]);
                world.waits.remove(page.as_str());
            }
        }
        world.settle();
        for _ in 0..2 {
            for _ in 0..3 {
                world.end_job();
                world.settle();
            }
            // A file that just changed must hold still first. All rounds
            // together stay below the time after which a call hangs.
            world.hand.clock += 1;
            world.event(Event::Due);
            world.settle();
        }
        let table = || format!("{:?}\n{}", world.jobs, world.hand.table());
        assert!(
            world.waits.is_empty(),
            "{:?} wait for the recipes: {}",
            world.waits,
            table()
        );
        let runs_on = |e: &&Effect| of_only_read(e) && !world.hand.sync.running[&e.id].hung;
        assert!(
            world.hand.open.iter().filter(runs_on).count() <= 1,
            "{}",
            table()
        );
    }
    let recipes = case.known + case.new;
    let unread = world.hand.sync.unread.iter();
    let unread = unread.filter(|f| f.as_str().ends_with(".cook")).count();
    let mut backlog = if case.calls_end {
        0
    } else {
        unread.saturating_sub(recipes_run(&world))
    };
    if backlog > 6 && recipes > 0 {
        world.until_no_job_runs();
        world.a_recipe_changes_all_the_time(&recipe(recipes - 1), 6);
        backlog -= 6;
    }
    if backlog > 0 {
        world.until_no_job_runs();
        // The one that runs hangs from now on, and the next one goes.
        world.hand.clock += 11;
        world.event(Event::Due);
        world.settle();
        world.until_no_job_runs();
        assert!(recipes_run(&world) >= 2, "{}", world.hand.table());
    }
    world.event(Event::Stop);
    world.settle();
    world.until_no_job_runs();
    for _ in 0..recipes_run(&world) {
        let i = world.hand.open.iter().position(of_only_read);
        world.end(i.expect("one runs"));
        world.settle();
        world.until_no_job_runs();
    }
    assert!(
        world.hand.sync.at_rest(),
        "the stop waits for more than the recipe that ran: {:?}\n{}",
        world.hand.sync.not_at_rest(),
        world.hand.table()
    );
}

// Assures what no other test here draws: files that Holon only reads, whose
// calls take as long as they want.
#[test]
fn a_backlog_of_recipes_holds_back_no_start_no_edit_and_no_stop() {
    use Edit::*;
    let recipes = |(pages, known, new, calls_end, edits)| Recipes {
        pages,
        known,
        new,
        calls_end,
        edits,
    };
    for_each_case(
        64,
        vec![
            recipes((
                2,
                0,
                12,
                false,
                vec![(0, Outside), (1, InHolon), (0, NewPage)],
            )),
            recipes((1, 0, 12, false, vec![(0, AFileGoes), (0, AFileMoves)])),
            recipes((1, 0, 12, true, vec![(0, AFileGoes), (0, AFileMoves)])),
            recipes((1, 0, 12, false, vec![(0, AllFilesGo)])),
            recipes((1, 12, 0, false, vec![(0, AllFilesGo)])),
            recipes((2, 0, 4, true, vec![(0, AFileGoes), (0, ManyRecipesCome)])),
            recipes((1, 0, 12, false, vec![(0, NewFileWithoutId)])),
            recipes((1, 12, 0, false, vec![(11, ARecipeGoes)])),
            recipes((1, 0, 12, false, vec![(11, ARecipeGoes)])),
            recipes((1, 0, 12, false, vec![(11, OfARecipe)])),
            recipes((1, 12, 0, false, vec![(11, OfARecipe)])),
            recipes((1, 5, 0, false, vec![(3, OfARecipe), (2, OfARecipe)])),
            recipes((
                1,
                1,
                0,
                false,
                vec![(0, AFileGoes), (0, ManyRecipesCome), (0, AFileGoes)],
            )),
            recipes((1, 0, 0, false, vec![(0, ManyRecipesCome)])),
            recipes((1, 1, 0, false, vec![(0, ManyRecipesCome), (0, OfARecipe)])),
            recipes((2, 0, 12, false, vec![(3, PageOfARecipe), (0, NewPage)])),
            recipes((2, 0, 12, true, vec![(9, PageOfARecipe), (0, NewPage)])),
            recipes((
                1,
                0,
                2,
                false,
                vec![(0, BesideItsRecipe), (0, BesideItsRecipe)],
            )),
            recipes((
                1,
                0,
                0,
                true,
                vec![(0, BesideItsRecipe), (0, BesideItsRecipe)],
            )),
            recipes((2, 12, 0, false, vec![(0, InHolon), (1, Outside)])),
            recipes((2, 0, 12, true, vec![(0, InHolon), (1, Outside)])),
        ],
        (
            1..=4_usize,
            0..=12_usize,
            0..=12_usize,
            any::<bool>(),
            prop::collection::vec(
                (
                    0..12_usize,
                    prop::sample::select(vec![
                        Outside,
                        InHolon,
                        OfARecipe,
                        ARecipeGoes,
                        AFileGoes,
                        AFileMoves,
                        AllFilesGo,
                        ManyRecipesCome,
                        NewFileWithoutId,
                        BesideItsRecipe,
                        NewPage,
                        PageOfARecipe,
                    ]),
                ),
                0..4,
            ),
        )
            .prop_map(recipes),
        |case| recipes_hold_back_no_edit_and_no_stop(&case),
    );
}

/// Each start compares every page with its file. In each round the user edits
/// some pages, also those that wait already, while one job runs; then this job
/// ends. The first `backlog` files changed while Holon was off.
fn edits_and_the_pages_of_a_start_take_turns(pages: usize, backlog: usize, rounds: &[u8]) {
    let mut world = World::start(backlog + pages, backlog, Vec::new());
    world.event(Event::FeedRestarted { pages: Vec::new() });
    world.settle();
    let start = world.jobs.len();
    let mut edits: Vec<(PageId, usize)> = Vec::new();
    for mask in rounds {
        for n in (0..pages).filter(|n| bit(*mask, *n)) {
            let page = page_of(backlog + n);
            edits.push((page.clone(), world.jobs.len()));
            world.pages_change(vec![page]);
            world.settle();
        }
        world.time_goes_on();
        world.settle();
        world.end_job();
        world.settle();
    }
    world.until_no_job_runs();

    let table = || format!("{edits:?} {:?}\n{}", world.jobs, world.hand.table());
    assert!(
        world.waits.is_empty(),
        "{:?} wait\n{}",
        world.waits,
        table()
    );
    let is_edited = |page: &str, at: usize| {
        let mut edits = edits.iter();
        edits.any(|(edited, since)| edited.as_str() == page && *since <= at)
    };
    let writes: Vec<(usize, &str)> = (world.jobs.iter().enumerate())
        .filter(|(_, job)| job.transition == WRITE_OUT)
        .map(|(at, job)| (at, job.subject.as_str()))
        .collect();
    for (page, since) in &edits {
        let after = || writes.iter().filter(|(at, _)| at >= since);
        let waited: Vec<_> = after().take_while(|(_, of)| *of != page.as_str()).collect();
        assert!(
            waited.len() < after().count(),
            "no write of {page:?}: {}",
            table()
        );
        for two in waited.windows(2) {
            assert!(
                two.iter().any(|(at, of)| is_edited(of, *at)),
                "the edit of {page:?} waited for two pages of the start in a row: {}",
                table()
            );
        }
    }
    for two in writes.windows(2) {
        let [(first, _), (second, _)] = [two[0], two[1]];
        if first < start || two.iter().any(|(at, of)| !is_edited(of, *at)) {
            continue;
        }
        let waits = (backlog..backlog + pages).map(page_of).find(|page| {
            let written =
                |(at, of): &(usize, &str)| (start..second).contains(at) && *of == page.as_str();
            !is_edited(page.as_str(), second) && !writes.iter().any(written)
        });
        assert!(
            waits.is_none(),
            "two edits went before {waits:?} of the start: {}",
            table()
        );
    }
}

#[test]
fn an_edit_goes_before_the_pages_of_the_start_and_does_not_hold_them_back() {
    for_each_case(
        32,
        vec![
            // Two pages are edited all the time, six wait since the start.
            (8, 0, vec![0b11; 16]),
            // One edit of the page that waits last.
            (8, 0, vec![0, 0b1000_0000]),
            (6, 4, vec![0b11; 20]),
        ],
        (
            3..=8_usize,
            0..=4_usize,
            prop::collection::vec(prop_oneof![Just(0b11), any::<u8>(), Just(0)], 1..16),
        ),
        |(pages, backlog, rounds)| {
            edits_and_the_pages_of_a_start_take_turns(pages, backlog, &rounds);
        },
    );
}

/// The files of the first `lost` pages go after `before` jobs, while `writes`
/// other pages change all the time.
fn pages_whose_files_went_and_writes_take_turns(lost: usize, writes: usize, before: usize) {
    let mut world = World::start(lost + writes, 0, Vec::new()).rested();
    // Each page needs two jobs: the end of its record, the end in the store.
    // Between them the listings that prove the files gone. Four writes go
    // before each of the two.
    for round in 0..before + 10 * lost + 12 {
        if round == before {
            for n in 0..lost {
                world.disk.remove(&file_of(n)).expect("the file of a page");
                world.event(Event::FileTouched(file_of(n)));
            }
        }
        world.time_goes_on();
        world.settle();
        world.pages_change((lost..lost + writes).map(page_of).collect());
        world.settle();
        assert!(world.end_job(), "the writes never pause");
        world.settle();
    }
    let table = || format!("{:?}\n{}", world.jobs, world.hand.table());
    for n in 0..lost {
        let page = page_of(n);
        let of_page = |j: &&Start| j.transition == PAGE_LOST && j.subject == page.as_str();
        let started = world.jobs.iter().filter(of_page).count();
        assert_eq!(started, 2, "{page:?} waits behind the writes: {}", table());
    }
    for two in world.jobs.windows(2) {
        assert!(
            two.iter().any(|j| j.transition != PAGE_LOST),
            "a write waited for two pages that go: {}",
            table()
        );
    }
}

#[test]
fn a_page_whose_file_went_does_not_wait_for_a_pause_of_the_writes() {
    for_each_case(
        32,
        vec![(1, 2, 0), (3, 4, 2)],
        (1..=4_usize, 2..=5_usize, 0..=6_usize),
        |(lost, writes, before)| {
            pages_whose_files_went_and_writes_take_turns(lost, writes, before);
        },
    );
}

/// While `writes` other pages change all the time, the user edits page `edited`
/// of the backlog after `rounds` jobs. The feed names all pages at the start:
/// this is no edit.
fn an_edited_page_leaves_the_backlog(backlog: usize, edited: usize, writes: usize, rounds: usize) {
    let mut world = World::start(backlog + writes, backlog, Vec::new());
    world.event(Event::FeedRestarted { pages: Vec::new() });
    world.settle();
    let others: Vec<PageId> = (backlog..backlog + writes).map(page_of).collect();
    let mut edit_at = None;
    for round in 0..rounds + 2 * (backlog + writes) + 4 {
        if round == rounds {
            edit_at = Some(world.jobs.len());
            world.pages_change(vec![page_of(edited)]);
        }
        world.pages_change(others.clone());
        world.settle();
        world.end_job();
        world.settle();
    }
    let edit_at = edit_at.expect("a round of the edit");
    let table = || {
        format!(
            "edit at {edit_at}: {:?}\n{}",
            world.jobs,
            world.hand.table()
        )
    };
    let take_in = |j: &Start| j.subject == file_of(edited).as_str();
    let write = |j: &Start| j.subject == page_of(edited).as_str();
    let after = &world.jobs[edit_at..];
    if !world.jobs[..edit_at].iter().any(take_in) {
        assert!(take_in(&after[0]), "{}", table());
    }
    let jobs = after.iter().position(write);
    let jobs = jobs.unwrap_or_else(|| panic!("no write: {}", table()));
    let subjects = |transition| {
        let of_it = after[..jobs].iter().filter(|j| j.transition == transition);
        of_it.map(|j| &j.subject).collect::<Vec<_>>()
    };
    let written = subjects(WRITE_OUT);
    let once: BTreeSet<_> = written.iter().collect();
    assert_eq!(once.len(), written.len(), "a page went twice: {}", table());
    // One for each write, the one that ran, and its own.
    assert!(subjects(TAKE_IN).len() <= written.len() + 2, "{}", table());
}

#[test]
fn a_page_that_the_user_edits_takes_its_file_out_of_the_backlog() {
    for_each_case(
        32,
        vec![(10, 9, 3, 1)],
        (2..=8_usize, 1..=4_usize, 0..=10_usize).prop_flat_map(|(backlog, writes, rounds)| {
            (Just(backlog), 0..backlog, Just(writes), Just(rounds))
        }),
        |(backlog, edited, writes, rounds)| {
            an_edited_page_leaves_the_backlog(backlog, edited, writes, rounds);
        },
    );
}

/// `others` files have no record yet. File `saved` has one that owes a follow,
/// and another program saved it before its first look. With `holds` the follow
/// runs until each other file stands in the line before it.
fn a_saved_file_waits_for_the_line_at_most(others: usize, saved: usize, holds: bool) {
    let before = shown("A", 1);
    let new = shown("E", 9);
    let record = FileRecord {
        owes: BTreeSet::from([Owed::Rows]),
        ..page_record(saved, &before)
    };
    let mut disk: BTreeMap<_, _> = (0..=others).map(|n| (file_of(n), before.clone())).collect();
    disk.insert(file_of(saved), new.clone());
    let mut world = World::loaded(vec![record], disk, Vec::new());
    world.follows_end = !holds;
    for n in 0..=others {
        world.waits_from_now(file_of(n).as_str());
    }
    world.settle();
    if holds {
        let sync = &world.hand.sync;
        let entries = |class: &String| sync.exec.tokens().row("BacklogLine", class).count();
        let in_line: usize = sync.subjects("BacklogLine").iter().map(entries).sum();
        // One of them has the job.
        assert_eq!(in_line, others - 1, "{}", world.hand.table());
        assert!(
            sync.running.values().any(|run| *run.transition == *FOLLOW),
            "{}",
            world.hand.table()
        );
    }
    world.follows_end = true;
    world.settle();
    world.until_no_job_runs();

    let table = || format!("{:?}\n{}", world.jobs, world.hand.table());
    assert!(
        world.waits.is_empty(),
        "{:?} wait\n{}",
        world.waits,
        table()
    );
    let file = file_of(saved);
    let take_in = |j: &Start| j.transition == TAKE_IN && j.subject == file.as_str();
    let at = world.jobs.iter().position(take_in);
    let at = at.unwrap_or_else(|| panic!("the save is lost: {}", table()));
    let mut went = BTreeSet::new();
    for job in &world.jobs[..at] {
        assert!(
            went.insert((&job.transition, &job.subject)),
            "the save waited for two times {job:?}: {}",
            table()
        );
    }
    let base = Base::Known {
        text: new.text,
        stamp: Some(new.stamp),
    };
    assert_eq!(world.hand.sync.records[&file].base, base, "{}", table());
}

#[test]
fn a_file_saved_before_its_first_look_waits_for_the_line_of_the_start_at_most() {
    for_each_case(
        32,
        vec![(8, 0, true), (8, 0, false), (8, 8, true)],
        (1..=12_usize, any::<bool>())
            .prop_flat_map(|(others, holds)| (Just(others), 0..=others, Just(holds))),
        |(others, saved, holds)| a_saved_file_waits_for_the_line_at_most(others, saved, holds),
    );
}

/// Page 0 has `over` slots more than its limit; page 0 and `others` more pages
/// change while Holon runs. The write of the start goes before the first looks
/// at the slots; after them each slot can go.
fn no_write_while_the_page_has_too_many_slots(over: usize, others: usize, rounds: &[u8]) {
    let slots = (0..SLOTS_OF_PAGE + over)
        .map(|n| slot_of(&format!("s{n:03}"), 0))
        .collect();
    let mut world = World::start(1 + others, 0, slots);
    let of_start = world.jobs.len();
    let quiet = std::iter::repeat_n(0, over + others + 3);
    for mask in rounds.iter().copied().chain(quiet) {
        world.time_goes_on();
        world.settle();
        for n in (0..=others).filter(|n| bit(mask, *n)) {
            world.pages_change(vec![page_of(n)]);
            world.settle();
        }
        world.end_job();
        world.settle();
    }
    for (at, job) in world.jobs.iter().enumerate().skip(of_start) {
        if job.transition == WRITE_OUT && job.subject == page_of(0).as_str() {
            let before = &world.jobs[..at];
            let removed = before
                .iter()
                .filter(|j| j.transition == REMOVE_SLOT)
                .count();
            assert_eq!(removed, over, "{:?}\n{}", world.jobs, world.hand.table());
        }
    }
    assert_eq!(world.slots.len(), SLOTS_OF_PAGE, "{:?}", world.jobs);
}

#[test]
fn a_slot_over_the_limit_goes_before_the_next_write_of_its_page() {
    for_each_case(
        8,
        vec![(3, 1, vec![0xff; 6])],
        (
            1..=4_usize,
            0..=2_usize,
            prop::collection::vec(prop_oneof![Just(0xff), any::<u8>()], 1..8),
        ),
        |(over, others, rounds)| no_write_while_the_page_has_too_many_slots(over, others, &rounds),
    );
}

/// The pages that were written, in the order of the starts.
fn started(world: &World) -> Vec<PageId> {
    let page = |job: &Start| {
        assert_eq!(job.transition, WRITE_OUT);
        PageId::parse(&job.subject).expect("a write is of a page")
    };
    world.jobs.iter().map(page).collect()
}

#[test]
fn a_start_writes_each_page_without_a_file_once() {
    for_each_case(8, vec![40], 1..=12_usize, |pages| {
        let mut world = World::start(0, 0, Vec::new());
        world.event(Event::FeedRestarted {
            pages: (0..pages).map(page_of).collect(),
        });
        world.settle();
        assert_eq!(started(&world), [page_of(0)]);
        world.until_no_job_runs();
        assert_eq!(started(&world), (0..pages).map(page_of).collect::<Vec<_>>());
    });
}

// Example, not a PBT: the number of entries is the whole input, more than the
// executor fires in one step. The first of the line loses its work last, so all
// of them go at once.
#[test]
fn many_entries_that_lose_their_work_hold_nothing_back() {
    const MANY: usize = 1_100;
    let mut world = World::start(MANY, 0, Vec::new());
    assert_eq!(started(&world), [page_of(0)]);
    for n in (1..MANY - 1).rev() {
        world.event(Event::FileTouched(file_of(n)));
        let i = world.hand.position(LOOK);
        let id = world.hand.open.remove(i).id;
        let seen = sees_page(DiskSeen::Unreadable(Reason("no".into())));
        world.event(Event::Ended(id, Ended(seen)));
    }
    world.end_job();
    assert_eq!(started(&world), [page_of(0), page_of(MANY - 1)]);
}

// Example, not a PBT: the size of the vault is the input. A take-in or a
// deletion can start; which one goes first is the matter of other tests.
#[test]
fn a_large_vault_whose_files_all_went_ends_no_program() {
    let mut world = World::start(1_200, 0, Vec::new()).rested();
    world.disk.clear();
    world.event(Event::WatchLost);
    for _ in 0..3 {
        world.time_goes_on();
        world.settle();
    }
    assert!(
        world.hand.started(PROVE_SCAN) > 0 || !world.hand.sync.notices().is_empty(),
        "nothing started and nothing is told"
    );
}

/// No end of this effect comes: a port panicked, or its task was ended.
fn is_lost(world: &mut World, kind: &str, subject: &str) {
    let running = &world.hand.sync.running;
    let lost = |e: &Effect| {
        *running[&e.id].transition == *kind && running[&e.id].subject.as_str() == subject
    };
    let i = world.hand.open.iter().position(lost);
    let i = i.unwrap_or_else(|| panic!("no {kind} of {subject} runs"));
    world.hand.open.remove(i);
}

// All cases, not drawn ones: each kind of work of one file.
#[test]
fn a_file_whose_work_is_lost_is_told_and_holds_back_no_other_file() {
    for kind in [LOOK, TAKE_IN, WRITE_OUT] {
        let mut world = World::start(3, 0, Vec::new()).rested();
        let (file, page) = (file_of(0), page_of(0));
        let news = |world: &mut World, n: usize| match kind {
            WRITE_OUT => world.pages_change(vec![page_of(n)]),
            _ => world.edit_file(n, shown("C", 20)),
        };
        news(&mut world, 0);
        if kind != LOOK {
            world.settle();
        }
        let subject = if kind == WRITE_OUT {
            page.as_str()
        } else {
            file.as_str()
        };
        is_lost(&mut world, kind, subject);
        for n in 1..3 {
            news(&mut world, n);
        }
        for _ in 0..3 {
            world.time_goes_on();
            world.settle();
            world.until_no_job_runs();
        }
        let waits: Vec<_> = world.waits.keys().cloned().collect();
        let own = [file.as_str(), page.as_str()];
        assert!(
            waits.iter().all(|w| own.contains(&w.as_str())),
            "{kind}: {waits:?} wait"
        );
        let told = world.hand.sync.notices();
        assert!(
            matches!(&told[..], [n] if n.about == About::File(file.clone())
                || n.about == About::Page(page.clone())),
            "{kind}: {told:?}"
        );
    }
}

type Guards = BTreeMap<String, u64>;

fn guards() -> Guards {
    def::GUARDS.with_borrow_mut(std::mem::take)
}

/// The guards of a start and of one edit in Holon after it.
fn guards_of_one_edit(pages: usize) -> [Guards; 2] {
    guards();
    let mut world = World::start(pages, 0, Vec::new()).rested();
    let start = guards();
    world.pages_change(vec![page_of(pages / 2)]);
    world.settle();
    world.until_no_job_runs();
    assert_eq!(world.jobs.len(), 1);
    [start, guards()]
}

// Example, not a PBT: the number of pages is the whole input, and the count
// must not depend on it.
#[test]
fn one_edit_costs_the_same_guards_with_10_and_with_200_pages() {
    assert_eq!(guards_of_one_edit(10)[1], guards_of_one_edit(200)[1]);
}

// Example, not a PBT: as above, for the records that wait.
#[test]
fn a_save_of_the_store_costs_the_same_guards_with_10_and_with_200_records_that_wait() {
    assert_eq!(guards_of_one_save(10), guards_of_one_save(200));
}

/// All files change at once while Holon runs, as after a `git checkout`.
fn guards_of_a_bulk_take_in(files: usize) -> Guards {
    let mut world = World::start(files, 0, Vec::new()).rested();
    guards();
    for n in 0..files {
        world.edit_file(n, shown("C", 20));
    }
    world.settle();
    world.until_no_job_runs();
    // Each take-in is followed by one write of its page.
    assert_eq!(world.jobs.len(), 2 * files);
    guards()
}

/// Assures that one proof is enough for all files that go in one batch, also
/// when the looks at them take longer than a listing waits: a listing for each
/// file would read the whole vault 1,000 times.
// Example, not a PBT: the size of the batch is the input.
#[test]
fn a_thousand_files_that_go_at_once_need_at_most_two_listings() {
    const PAGES: usize = 1_200;
    const GONE: usize = 1_000;
    let mut world = World::start(PAGES, 0, Vec::new()).rested();
    world.time_goes_on();
    world.settle();
    let listings = |world: &World| -> usize {
        let kinds = [SCAN, SLOW_SCAN, PROVE_SCAN];
        kinds.iter().map(|kind| world.hand.started(kind)).sum()
    };
    let before = listings(&world);
    for n in 0..GONE {
        world.disk.remove(&file_of(n));
    }
    for n in 0..GONE {
        world.event(Event::FileTouched(file_of(n)));
    }
    let mut ended = 0;
    while let Some(i) = world.call_that_ends() {
        world.end(i);
        ended += 1;
        // Shorter than the wait of a proof after the last file that went.
        if ended % 100 == 0 {
            world.hand.clock += 1;
            world.event(Event::Due);
            world.end_job();
        }
    }
    assert!(ended >= GONE, "{ended} calls ended");
    for _ in 0..3 {
        world.until_no_job_runs();
        world.time_goes_on();
        world.settle();
    }
    world.until_no_job_runs();
    let sync = &world.hand.sync;
    assert_eq!(sync.records.len(), PAGES - GONE);
    assert_eq!(sync.no_file.len(), 0, "pages that still have to go");
    assert_eq!(sync.not_at_rest(), None);
    // The pages went with their files, as the person wanted.
    assert_eq!(world.hand.sync.notices(), Vec::new());
    let listed = listings(&world) - before;
    assert!((1..=2).contains(&listed), "{listed} listings");
}

/// Each page has one slot, and each slot has a new text.
fn guards_of_slots(slots: usize) -> Guards {
    let rows = (0..slots).map(|n| slot_of(&format!("s{n}"), n)).collect();
    let mut world = World::start(slots, 0, rows).rested();
    guards();
    world.time_goes_on();
    world.settle_with(|_, text| *text = shown("C", 20));
    world.time_goes_on();
    world.settle();
    world.until_no_job_runs();
    let taken = world.jobs.iter().filter(|j| j.transition == TAKE_SLOT);
    assert_eq!(taken.count(), slots);
    guards()
}

/// Records wait, each for another number of the store; then the first number
/// is saved. The guards of that save and of the one record that goes.
fn guards_of_one_save(waiting: usize) -> Guards {
    let mut world = World::start(waiting, 0, Vec::new()).rested();
    world.store_saves = false;
    for n in 0..waiting {
        world.pages_change(vec![page_of(n)]);
        world.settle();
        assert!(world.end_job());
        world.settle();
    }
    let before = world.hand.started(SAVE_RECORDS);
    guards();
    let i = world.hand.position(SAVE_STORE);
    let id = world.hand.open.remove(i).id;
    world.event(Event::Ended(id, Ended(End::SaveStore(Ok(ChangeNo(1))))));
    world.settle();
    assert_eq!(world.hand.started(SAVE_RECORDS), before + 1);
    guards()
}

#[test]
#[ignore = "a measurement: it prints"]
fn counts_of_guards() {
    let show = |what: &str, n: usize, guards: &Guards| {
        let sum: u64 = guards.values().sum();
        println!("{what}, {n}: {sum} guards\n    {guards:?}");
    };
    for n in [10, 100, 300] {
        let [start, edit] = guards_of_one_edit(n);
        show("start with pages", n, &start);
        show("one edit with pages", n, &edit);
        show("files that change at once", n, &guards_of_a_bulk_take_in(n));
        show("slots with a new text", n, &guards_of_slots(n));
    }
    let [start, edit] = guards_of_one_edit(1_000);
    show("start with pages", 1_000, &start);
    show("one edit with pages", 1_000, &edit);
    for n in [10, 200] {
        show("one save, records that wait", n, &guards_of_one_save(n));
    }
}

const LINES: [&str; 17] = [
    "LookLine",
    "OnlyReadLookLine",
    "LookSlotLine",
    "TakeLine",
    "BacklogLine",
    "SlotLine",
    "CompareLine",
    "WriteLine",
    "StartLine",
    "SaveWait",
    "SaveLine",
    "FollowLine",
    "OnlyReadFollowLine",
    "AnswerLine",
    "RemoveWait",
    "OverLine",
    "RemoveLine",
];

thread_local! {
    static LONGEST: std::cell::RefCell<Option<BTreeMap<String, usize>>> =
        const { std::cell::RefCell::new(None) };
}

#[test]
#[ignore = "a measurement: it prints"]
fn longest_lines() {
    let show = |what: &str, n: usize, work: &dyn Fn()| {
        LONGEST.set(Some(BTreeMap::new()));
        work();
        let longest = LONGEST.take().expect("set above");
        println!("longest lines, {what}, {n}: {longest:?}");
    };
    for n in [100, 300] {
        show("files that change at once", n, &|| {
            guards_of_a_bulk_take_in(n);
        });
        show("files that changed while Holon was off", n, &|| {
            World::start(n, n, Vec::new()).until_no_job_runs();
        });
        show("slots with a new text", n, &|| {
            guards_of_slots(n);
        });
        show("records that wait for one save of the store", n, &|| {
            guards_of_one_save(n);
        });
    }
}

struct Counting;

thread_local! {
    /// The allocations of this thread, their bytes, and the bytes given back.
    static ALLOCATED: std::cell::Cell<[u64; 3]> = const { std::cell::Cell::new([0; 3]) };
}

// SAFETY: each call goes to the allocator of the system as it is.
unsafe impl std::alloc::GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        let [calls, bytes, freed] = ALLOCATED.get();
        ALLOCATED.set([calls + 1, bytes + layout.size() as u64, freed]);
        unsafe { std::alloc::System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        let [calls, bytes, freed] = ALLOCATED.get();
        ALLOCATED.set([calls, bytes, freed + layout.size() as u64]);
        unsafe { std::alloc::System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// The guards, the allocations (each decision of the executor makes some,
/// also one that ends before its guard), their bytes, and the time.
struct Cost {
    guards: u64,
    allocations: u64,
    bytes: u64,
    ms: u128,
}

impl std::fmt::Display for Cost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            guards,
            allocations,
            bytes,
            ms,
        } = self;
        write!(
            f,
            "{guards} guards, {allocations} allocations, {bytes} bytes, {ms} ms"
        )
    }
}

type NamedCost = (&'static str, fn(usize) -> Cost);

fn cost_of(work: impl FnOnce()) -> Cost {
    guards();
    let before = ALLOCATED.get();
    let start = std::time::Instant::now();
    work();
    let ms = start.elapsed().as_millis();
    let after = ALLOCATED.get();
    Cost {
        guards: guards().values().sum(),
        allocations: after[0] - before[0],
        bytes: after[1] - before[1],
        ms,
    }
}

/// `records` wait for a store that saves nothing, each for its own number or
/// all for the same one; then the store saves all, and each record is saved.
fn cost_of_the_records_that_wait(records: usize, own_number: bool) -> Cost {
    let mut world = World::start(records, 0, Vec::new()).rested();
    world.store_saves = false;
    if own_number {
        for n in 0..records {
            world.pages_change(vec![page_of(n)]);
            world.settle();
            assert!(world.end_job());
            world.settle();
        }
    } else {
        world.pages_change((0..records).map(page_of).collect());
        world.settle();
        world.until_no_job_runs();
    }
    let before = world.hand.started(SAVE_RECORDS);
    world.store_saves = true;
    let cost = cost_of(|| world.settle());
    assert_eq!(world.hand.started(SAVE_RECORDS), before + records);
    cost
}

/// `slots` slots go at the same time, each after another number of the store.
fn cost_of_the_slots_that_go(slots: usize) -> Cost {
    let rows = (0..slots).map(|n| slot_of(&format!("s{n}"), n)).collect();
    let mut world = World::start(slots, 0, rows).rested();
    world.time_goes_on();
    world.settle_with(|_, text| *text = shown("C", 20));
    world.time_goes_on();
    world.settle();
    for _ in 0..slots {
        world.pages_change(Vec::new());
        world.settle();
        assert!(world.end_job());
        world.settle();
    }
    assert!(world.running_job().is_none());
    world.hand.clock += SLOT_KEPT_MS.unsigned_abs() / 1_000 + 1;
    world.event(Event::Due);
    world.settle();
    let cost = cost_of(|| world.until_no_job_runs());
    assert!(world.slots.is_empty(), "{:?}", world.slots);
    cost
}

// Example, not a PBT: the number of entries is the whole input. The end of one
// job must not make the executor decide each entry again, also not without a
// guard.
#[test]
fn twice_the_entries_that_wait_for_the_store_cost_twice() {
    let costs: [NamedCost; 3] = [
        ("numbers", |n| cost_of_the_records_that_wait(n, true)),
        ("one number", |n| cost_of_the_records_that_wait(n, false)),
        ("slots", cost_of_the_slots_that_go),
    ];
    for (what, cost) in costs {
        let [once, twice] = [25, 50].map(|n| cost(n).allocations);
        assert!(twice * 10 < once * 23, "{what}: {once}, then {twice}");
    }
}

// Alone, so it can also run in the release profile.
#[test]
#[ignore = "a measurement: it prints"]
fn the_cost_of_1000_records_that_wait() {
    let cost = cost_of_the_records_that_wait(1_000, true);
    println!("records, each its own number, 1000: {cost}");
}

#[test]
#[ignore = "a measurement: it prints"]
fn costs_of_the_lines() {
    for n in [100, 200, 300] {
        let cost = cost_of_the_records_that_wait(n, true);
        println!("records, each its own number, {n}: {cost}");
        let cost = cost_of_the_records_that_wait(n, false);
        println!("records, one number, {n}: {cost}");
        println!("slots that go, {n}: {}", cost_of_the_slots_that_go(n));
    }
    let mut world = World::start(1, 0, Vec::new()).rested();
    let kept = |world: &World| {
        let [_, bytes, freed] = ALLOCATED.get();
        [
            world.hand.sync.exec.occurrences().count() as u64,
            bytes - freed,
        ]
    };
    for _ in 0..3 {
        let before = kept(&world);
        for _ in 0..200 {
            world.pages_change(vec![page_of(0)]);
            world.settle();
            world.until_no_job_runs();
            world.jobs.clear();
        }
        let after = kept(&world);
        let [entries, bytes] = [after[0] - before[0], after[1] - before[1]];
        println!("200 edits of one page keep {entries} occurrences, {bytes} bytes");
    }
}
