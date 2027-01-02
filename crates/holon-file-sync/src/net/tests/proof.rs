//! When the net is sure that no file of a page is left.

use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::Config;
use proptest::test_runner::RngSeed;
use proptest::test_runner::TestRunner;

use super::*;
use crate::file_port::GoneProof;
use crate::notice::Question;

fn no() -> Reason {
    Reason("no".into())
}

fn gone() -> DiskSeen {
    DiskSeen::Gone(GoneProof {
        folder: String::new(),
    })
}

fn looked(disk: DiskSeen, names: Option<Names>) -> End {
    End::Look { disk, names }
}

fn page_of(n: u8) -> PageId {
    PageId::parse(&format!("block:p{n}")).expect("an id")
}

fn file_of(n: u8) -> FileKey {
    FileKey::parse(&format!("f{n}.org")).expect("a path")
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Sees {
    Page(u8),
    NoPage,
    /// A text that does not parse, with the ids of two pages in it.
    Damaged(u8, u8),
    Gone,
    Unreadable,
    NoVault,
}

fn sees_of() -> impl Strategy<Value = Sees> {
    prop_oneof![
        4 => (0..3u8).prop_map(Sees::Page),
        1 => Just(Sees::NoPage),
        1 => (0..3u8, 0..3u8).prop_map(|(a, b)| Sees::Damaged(a, b)),
        2 => Just(Sees::Gone),
        1 => Just(Sees::Unreadable),
        1 => Just(Sees::NoVault),
    ]
}

/// `Shown` holds the files whose last look that says something named the page.
fn the_files_of_each_page_are_known(looks: &[(u8, Sees)]) {
    let mut hand = Hand::start(Loaded::default());
    let mut now: BTreeMap<u8, Vec<u8>> = BTreeMap::new();
    for (n, (file, what)) in looks.iter().enumerate() {
        let text = || DiskSeen::Text(shown(&n.to_string(), n as u64));
        let (disk, names) = match what {
            Sees::Page(p) => (text(), Some(Names::Page(Some(page_of(*p))))),
            Sees::NoPage => (text(), Some(Names::Page(None))),
            Sees::Damaged(a, b) => {
                let ids = BTreeSet::from([page_of(*a), page_of(*b)]);
                (text(), Some(Names::Damaged(ids)))
            }
            Sees::Gone => (gone(), None),
            Sees::Unreadable => (DiskSeen::Unreadable(no()), None),
            Sees::NoVault => (DiskSeen::FolderNotPresent, None),
        };
        match what {
            Sees::Page(p) => _ = now.insert(*file, vec![*p]),
            Sees::Damaged(a, b) => _ = now.insert(*file, vec![*a, *b]),
            Sees::NoPage | Sees::Gone => _ = now.remove(file),
            Sees::Unreadable | Sees::NoVault => {}
        }
        hand.event(Event::FileTouched(file_of(*file)));
        hand.end(LOOK, looked(disk, names));
        for page in 0..3 {
            let files = hand.sync.text_of(SHOWN, page_of(page).as_str(), "files");
            let want: Vec<String> = now
                .iter()
                .filter(|(_, pages)| pages.contains(&page))
                .map(|(file, _)| file_of(*file).as_str().to_string())
                .collect();
            assert_eq!(files.unwrap_or_default(), want.join("\n"), "page {page}");
        }
        let named = match what {
            Sees::Page(p) => page_of(*p).as_str().to_string(),
            _ => String::new(),
        };
        let row = hand.sync.text_of(ON_DISK, file_of(*file).as_str(), "page");
        assert_eq!(row, Some(named));
    }
}

#[test]
fn the_files_of_each_page_follow_the_looks() {
    use Sees::*;
    // Each kind of look after a text that named a page, in the same file and
    // beside a second file of the page.
    for after in [
        Page(0),
        Page(1),
        NoPage,
        Damaged(0, 1),
        Gone,
        Unreadable,
        NoVault,
    ] {
        the_files_of_each_page_are_known(&[(0, Page(0)), (0, after), (0, Page(2))]);
        the_files_of_each_page_are_known(&[(0, Page(0)), (1, Page(0)), (0, after), (1, after)]);
    }
    TestRunner::default()
        .run(
            &prop::collection::vec((0..3u8, sees_of()), 0..12),
            |looks| {
                the_files_of_each_page_are_known(&looks);
                Ok(())
            },
        )
        .unwrap();
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Hidden {
    No,
    Unreadable,
    /// No text of the file is on this disk.
    Placeholder,
}

#[derive(Debug, Clone, PartialEq)]
struct OnDisk {
    names: Names,
    stamp: u64,
    hidden: Hidden,
}

/// What a file holds.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Holds {
    Page(u8),
    NoPage,
    /// It does not parse, and the id of the page stands in it.
    Damaged(u8),
}

/// `told`: the event of the change comes; each one can be lost.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Step {
    Write(u8, Holds, bool),
    Remove(u8, bool),
    /// In one step of the disk; one event for each path.
    Rename(u8, u8, bool, bool),
    Hide(u8, Hidden, bool),
    /// The folder of the files 2 and 3 cannot be listed.
    Close(bool),
    /// Holon deletes the page.
    DeletePage(u8),
    /// `early`: it read the file at its start.
    LookEnds(u8, bool),
    ListingEnds,
    AnyEnds(u8),
    /// Never drawn, as the job has to run.
    TakeInEnds(u8),
    /// All ends but the looks at this file. Never drawn.
    SettleBut(u8),
    Settle,
    /// Until the record of a page that lost its file ended on the disk.
    RecordEnds,
    Wait(u64),
    Restart,
    /// Checks how many jobs of a page that lost its file started. Never drawn.
    LostJobs(usize),
    /// Checks that a text at the old path of the page holds it. Never drawn.
    PathTaken(u8),
    /// Checks that the file is a refused second file. Never drawn.
    SecondFile(u8),
    /// Checks that the take-in of the file waits for a save, then ends the
    /// save. Never drawn.
    SaveEndsFirst(u8),
    /// Checks that another page took the file of the page, and if the user is
    /// told. Never drawn.
    Replaced(u8, bool),
}

use Step::*;

const FILES: u8 = 4;
const PAGES: u8 = 2;
const FOLDER: &str = "d";
/// Of 6 s: longer than the time between two slow listings.
const ROUNDS: usize = 55;

/// The files 0 and 2 are the files of the pages 0 and 1.
fn path_of(file: u8) -> FileKey {
    let folder = if file < 2 { "" } else { "d/" };
    FileKey::parse(&format!("{folder}f{file}.org")).expect("a path")
}

/// Each file has some of three lines.
fn text(stamp: u64) -> Shown {
    let lines = (0..3).filter(|line| stamp >> line & 1 == 1);
    let lines: String = lines.map(|line| format!(" block:line-{line}")).collect();
    shown(&format!("{stamp}{lines}"), stamp)
}

fn number_of(file: &FileKey) -> u8 {
    (0..FILES).find(|n| path_of(*n) == *file).expect("a file")
}

fn step() -> impl Strategy<Value = Step> {
    let told = || prop::bool::weighted(0.7);
    let holds = prop_oneof![
        4 => (0..PAGES).prop_map(Holds::Page),
        1 => Just(Holds::NoPage),
        1 => (0..PAGES).prop_map(Holds::Damaged),
    ];
    let hidden = prop_oneof![
        Just(Hidden::No),
        Just(Hidden::Unreadable),
        Just(Hidden::Placeholder)
    ];
    prop_oneof![
        2 => (0..FILES, holds, told()).prop_map(|(f, h, t)| Write(f, h, t)),
        2 => (0..FILES, told()).prop_map(|(f, t)| Remove(f, t)),
        4 => (0..FILES, 0..FILES, told(), told()).prop_map(|(a, b, s, t)| Rename(a, b, s, t)),
        1 => (0..FILES, hidden, told()).prop_map(|(f, h, t)| Hide(f, h, t)),
        1 => any::<bool>().prop_map(Close),
        1 => (0..PAGES).prop_map(DeletePage),
        3 => (0..FILES, any::<bool>()).prop_map(|(f, e)| LookEnds(f, e)),
        3 => Just(ListingEnds),
        3 => any::<u8>().prop_map(AnyEnds),
        4 => Just(Settle),
        1 => Just(RecordEnds),
        4 => prop_oneof![Just(1), Just(2), Just(6), Just(70)].prop_map(Wait),
        1 => Just(Restart),
    ]
}

/// What a job read in another file.
type Look = (FileKey, DiskSeen, Option<Names>);

/// As the core: a take-in that finds the home of its page gone, which the last
/// look did not, waits for the next listing.
fn home_that_went(
    given: &Given,
    names: Option<&Names>,
    read_before: bool,
    home: Option<&Look>,
) -> Option<(FileKey, DiskSeen)> {
    let page = given.look_named.as_ref()?;
    let record = given.home.as_ref()?.record.as_ref()?;
    let (file, now, _) = home?;
    let named = read_before || names == Some(&Names::Page(Some(page.clone())));
    (given.home_was_there && named && record.page == *page && matches!(now, DiskSeen::Gone(_)))
        .then(|| (file.clone(), now.clone()))
}

struct Vault {
    hand: Hand,
    /// The steps up to now, for the text of a red.
    steps: Vec<Step>,
    disk: BTreeMap<u8, OnDisk>,
    /// Each text that was in a file, with what it names.
    texts: BTreeMap<Arc<str>, Names>,
    closed: bool,
    /// Changes of the disk.
    changes: u64,
    /// Changes of a folder.
    moves: u64,
    /// The disk and `moves` at the start of each effect.
    starts: BTreeMap<EffectId, (BTreeMap<u8, OnDisk>, u64)>,
    /// `changes` when a file of the page came back to a disk without one.
    there_since: BTreeMap<u8, u64>,
    /// The same for the other files of the page, by the file and the page.
    others_since: BTreeMap<(u8, u8), u64>,
    /// Files with waits from before the start that no job decided since.
    /// Not a wait for another page: a write asks it again, by the hash in it.
    from_before: BTreeSet<FileKey>,
    /// The lines of the last text that this run read in each file, whether it
    /// still counts, and the last look.
    read_lines: BTreeMap<FileKey, (BTreeSet<LineId>, bool, Option<String>)>,
    /// The other files that the job which ends now found gone, or the file of
    /// the look which ends now.
    gone_in_job: BTreeSet<FileKey>,
    /// How many files lost their lines by such an end, without a new look in
    /// the table.
    ended_by_job: usize,
    /// The files that a call read since the start.
    read_once: BTreeSet<FileKey>,
    /// The files of the first listing whose look did not end and does not hang.
    unread: Option<BTreeSet<FileKey>>,
    /// `changes` at the end of the last listing that can prove something.
    proof_end: u64,
    saved: BTreeMap<FileKey, FileRecord>,
    /// The clock when the lines of the record began to wait for their time.
    lines_since: BTreeMap<FileKey, u64>,
    no_file: BTreeMap<PageId, NoFile>,
    /// The pages that the store has, in the memory and on the disk.
    store: BTreeSet<PageId>,
    store_on_disk: BTreeSet<PageId>,
    store_no: u64,
    /// `changes` when the user was told that another page has the file.
    replaced_told: BTreeMap<PageId, u64>,
    /// The clock when the net first knew that the file went.
    gone_since: BTreeMap<u8, u64>,
    /// The pages that went from Holon and the disk. The start of the job that
    /// lets a page go has its own check.
    removed: BTreeSet<PageId>,
    /// How many deleted pages came back with an edit in their file.
    came_back: usize,
}

impl Vault {
    fn new() -> Self {
        let mut disk = BTreeMap::new();
        let mut texts = BTreeMap::new();
        let mut saved = BTreeMap::new();
        for page in 0..PAGES {
            let file = 2 * page;
            let names = Names::Page(Some(page_of(page)));
            let stamp = u64::from(page) + 1;
            let hidden = Hidden::No;
            texts.insert(text(stamp).text, names.clone());
            disk.insert(
                file,
                OnDisk {
                    names,
                    stamp,
                    hidden,
                },
            );
            let record = FileRecord {
                file: path_of(file),
                page: page_of(page),
                ..record(&text(stamp))
            };
            saved.insert(path_of(file), record);
        }
        let mut vault = Self {
            hand: Hand::start(beside_a_second(Loaded {
                files: saved.values().cloned().collect(),
                ..Loaded::default()
            })),
            steps: Vec::new(),
            disk,
            texts,
            closed: false,
            changes: 10,
            moves: 0,
            starts: BTreeMap::new(),
            there_since: (0..PAGES).map(|page| (page, 0)).collect(),
            others_since: BTreeMap::new(),
            from_before: BTreeSet::new(),
            read_lines: BTreeMap::new(),
            gone_in_job: BTreeSet::new(),
            ended_by_job: 0,
            read_once: BTreeSet::new(),
            unread: None,
            proof_end: 0,
            saved,
            lines_since: BTreeMap::new(),
            no_file: BTreeMap::new(),
            store: (0..PAGES).map(page_of).collect(),
            store_on_disk: (0..PAGES).map(page_of).collect(),
            store_no: 0,
            replaced_told: BTreeMap::new(),
            gone_since: BTreeMap::new(),
            removed: BTreeSet::new(),
            came_back: 0,
        };
        vault.effects_started();
        vault
    }

    fn holds_page(&self, page: u8) -> bool {
        let page = page_of(page);
        self.disk.values().any(|f| f.names.pages().contains(&page))
    }

    fn only_unread_files_hold(&self, page: u8) -> bool {
        let id = page_of(page);
        (self.disk.iter())
            .filter(|(_, f)| f.names.pages().contains(&id))
            .all(|(n, _)| {
                matches!(
                    self.read(&path_of(*n), &self.disk).0,
                    DiskSeen::Unreadable(_)
                )
            })
    }

    /// A file beside this one names the page.
    fn others_hold(&self, file: u8, page: u8) -> bool {
        let page = page_of(page);
        (self.disk.iter()).any(|(n, f)| *n != file && f.names.pages().contains(&page))
    }

    /// The files that name each line on the disk, against a count over all.
    fn lines_named(&mut self) {
        let sync = &self.hand.sync;
        for n in 0..FILES {
            let file = path_of(n);
            let seen = sync
                .text_of(ON_DISK, file.as_str(), "seen")
                .unwrap_or_default();
            let look = sync.text_of(ON_DISK, file.as_str(), "look");
            if seen.starts_with("t:") {
                let same = |stamp: &u64| places::text_seen(&text(*stamp).text) == seen;
                let stamp = (0..=self.changes).find(same).expect("a text of this vault");
                let lines = Words.ids_in(&text(stamp).text);
                self.read_lines.insert(file, (lines, true, look));
            } else if let Some((_, counts, last)) = self.read_lines.get_mut(&file)
                && seen == "gone"
            {
                let same_look = std::mem::replace(last, look.clone()) == look;
                let counted = *counts && same_look;
                // "Gone" again is no new look, but after a placeholder it is
                // news. A job that concludes nothing leaves the lines.
                let ended = counted
                    && self.gone_in_job.contains(&file)
                    && !sync.named_in.contains_key(&Holder::OnDisk(file.clone()));
                *counts = sync.placeholders.contains(&file) || counted && !ended;
                self.ended_by_job += usize::from(ended && !*counts);
            } else if seen == "unreadable" && sync.records.contains_key(&file) {
                // Only the record names the lines of a file that this run never
                // read.
                let unread = (BTreeSet::new(), true, look);
                self.read_lines.entry(file).or_insert(unread);
            }
        }
        let mut slow: BTreeMap<LineId, BTreeSet<Holder>> = BTreeMap::new();
        let mut names = |holder: Holder, lines: BTreeSet<LineId>| {
            for line in lines {
                slow.entry(line).or_default().insert(holder.clone());
            }
        };
        for (file, (lines, counts, _)) in &self.read_lines {
            if *counts {
                names(Holder::OnDisk(file.clone()), lines.clone());
            }
        }
        let of_a_look = |row: &&Holder| matches!(row, Holder::OnDisk(_));
        let told = sync.holders.iter().filter_map(|(line, rows)| {
            let rows: BTreeSet<_> = rows.iter().filter(of_a_look).cloned().collect();
            (!rows.is_empty()).then(|| (line.clone(), rows))
        });
        assert_eq!(
            told.collect::<BTreeMap<_, _>>(),
            slow,
            "{}",
            self.hand.table()
        );
    }

    /// The other rows of each line of the file, and their records.
    fn holders_told(&self, file: &FileKey, given: &Given) {
        let sync = &self.hand.sync;
        let own = [Holder::Record(file.clone()), Holder::OnDisk(file.clone())];
        let is_own = |rows: &BTreeSet<Holder>| own.iter().any(|row| rows.contains(row));
        let lines = sync.holders.iter();
        let row = given.no_file.iter();
        let of_row: BTreeSet<LineId> = row
            .flat_map(|row| {
                let marked = row.lines.keys().cloned();
                sync.lines_of_base(&row.base).into_iter().chain(marked)
            })
            .collect();
        // The file has a new name: the last sync of its page is at the old one.
        let old_name = |record: &&Arc<FileRecord>| {
            let home = sync.home_of(record.page.as_str());
            let named = Names::Page(Some(record.page.clone()));
            record.file != *file
                && sync.names.get(file) == Some(&named)
                && home.as_deref() == Some(record.file.as_str())
        };
        let of_old_name: BTreeSet<LineId> = (sync.records.values().filter(old_name))
            .flat_map(|record| sync.lines_of_record(record))
            .collect();
        // An older text of the path that no job took in yet.
        let of_read: BTreeSet<LineId> = (given.read_before.iter())
            .flat_map(|read| sync.format.ids_in(&read.text))
            .collect();
        let lines = lines.filter(|(l, rows)| {
            is_own(rows)
                || sync.no_file.contains_key(l)
                || of_row.contains(l)
                || of_old_name.contains(l)
                || of_read.contains(l)
        });
        let lines = lines.map(|(line, rows)| {
            let others = rows.iter().filter(|row| !own.contains(row)).cloned();
            (line.clone(), others.collect())
        });
        let lines: BTreeMap<LineId, BTreeSet<Holder>> = lines.collect();
        assert_eq!(*given.holders, lines, "{file:?}\n{}", self.hand.table());
        let waits = given.record.iter().flat_map(|r| &r.waits);
        let pages = waits.filter_map(|wait| match &wait.row {
            Holder::Page(page) => Some(file_key(&sync.home_of(page.as_str())?)),
            _ => None,
        });
        // The slot of a removal that a start found open.
        let slots = lines.values().flatten().filter_map(|row| match row {
            Holder::Slot(name) => Some(name),
            _ => None,
        });
        let given_slots = given.holder_slots.iter().map(|slot| &slot.name);
        assert_eq!(
            given_slots.collect::<BTreeSet<_>>(),
            slots.collect(),
            "{file:?}\n{}",
            self.hand.table()
        );
        let rows = lines.values().flatten().filter_map(|row| match row {
            Holder::Record(file) | Holder::OnDisk(file) => Some(file.clone()),
            Holder::Slot(_) => None,
            Holder::Page(_) | Holder::FreePath(_) | Holder::NoFile(_) => {
                panic!("{row:?} is no text")
            }
        });
        let taken_in = sync.marked.keys().filter(|f| *f != file).cloned();
        // The first record of a file counts from the end of its job on: the one
        // that lost its page to it is out of the memory then.
        let mut first: BTreeMap<FileKey, Arc<FileRecord>> = BTreeMap::new();
        let saves = sync.saving.values().chain(sync.pending.values());
        for change in saves.flat_map(|save| &save.changes) {
            match change {
                RecordChange::Record(r) => _ = first.insert(r.file.clone(), r.clone()),
                RecordChange::End { file, page } => {
                    first.retain(|f, r| f != file || r.page != *page);
                }
                _ => {}
            }
        }
        let rows = rows.filter_map(|f| {
            let record = sync.records.get(&f).or(first.get(&f))?;
            Some((f, record.clone()))
        });
        let others = pages.chain(taken_in);
        let others = others.filter_map(|f| Some((f.clone(), sync.records.get(&f)?.clone())));
        assert_eq!(
            *given.records,
            rows.chain(others).collect(),
            "{file:?}\n{}",
            self.hand.table()
        );
    }

    /// What a job hears of the deletions by files, against a count over all
    /// that the net knows. Each job that runs or ran beside it is there.
    fn unsure_told(&self, id: EffectId, given: &Given, starts: bool) {
        let sync = &self.hand.sync;
        let unsure = given.unsure.lock().expect("no panic");
        let is_job = |run: &&Running| matches!(run.work, Work::Job(_));
        let others = (sync.running.iter()).filter(|(other, _)| **other != id);
        let others = Vec::from_iter(others.map(|(_, run)| run).filter(is_job));
        for run in &others {
            let told = |begun: &&Arc<Mutex<Begun>>| Arc::ptr_eq(begun, &run.begun);
            let times = unsure.beside.iter().filter(told).count();
            assert_eq!(times, 1, "{}\n{}", run.key, self.hand.table());
        }
        if starts {
            let mut deleted = BTreeSet::new();
            for save in sync.pending.values().chain(sync.saving.values()) {
                deleted.extend(save.deleted.iter().cloned());
            }
            assert_eq!(unsure.deleted, deleted, "{}", self.hand.table());
            let stopped = BTreeSet::from_iter(sync.marked.keys().cloned());
            assert_eq!(unsure.stopped, stopped, "{}", self.hand.table());
        }
    }

    /// What the net tells a take-in, against a count over all that it knows.
    fn told_right(&self, file: &FileKey, given: &Given) {
        let sync = &self.hand.sync;
        let table = || format!("{file:?}: {given:?}\n{}", self.hand.table());
        let n = number_of(file);
        let named = match sync.names.get(file) {
            _ if given.read_before.is_some() => {
                let is_it = |read: &&TextRead| Some(&read.shown) == given.read_before.as_ref();
                let read = sync.texts_read[file].iter().find(is_it);
                read.expect("a kept text").page.clone()
            }
            Some(Names::Page(Some(page))) => Some(page.clone()),
            _ => None,
        };
        assert_eq!(given.look_named, named, "{}", table());
        let no_id = match &given.read_before {
            Some(_) => named.is_none(),
            None => matches!(sync.names.get(file), Some(Names::Page(None))),
        };
        assert_eq!(given.look_without_id, no_id, "{}", table());
        let waits = (given.record.as_ref()).is_some_and(|r| !lines_wait(r).is_empty());
        let waited = if waits {
            self.hand.clock - self.lines_since[file]
        } else {
            0
        };
        assert_eq!(given.waited, Duration::from_secs(waited), "{}", table());
        self.holders_told(file, given);
        let page = named.or_else(|| Some(given.record.as_ref()?.page.clone()));
        // Also a record that is not saved yet.
        let unsaved =
            (sync.pending.values().chain(sync.saving.values())).flat_map(|save| &save.changes);
        let unsaved = unsaved.filter_map(|change| match change {
            RecordChange::Record(record) => Some(record),
            _ => None,
        });
        let homes = (sync.records.values().chain(unsaved))
            .filter(|r| r.file != *file && Some(&r.page) == page.as_ref() && r.base != Base::None);
        let homes: Vec<_> = homes.map(|r| Some(&r.file)).collect();
        let home = given.home.as_ref().map(|h| &h.file);
        if homes.is_empty() {
            let own = given
                .record
                .as_ref()
                .filter(|r| Some(&r.page) == page.as_ref());
            let beside = own.and_then(|r| second_home(r));
            assert_eq!(home, beside, "{}", table());
        } else {
            assert!(homes.contains(&home), "{homes:?} {}", table());
        }
        if let Some(home) = &given.home {
            let record = sync.records.get(&home.file);
            assert_eq!(home.record.as_ref(), record, "{}", table());
        }
        let row = page.as_ref().and_then(|page| sync.no_file.get(page));
        assert_eq!(given.no_file.as_ref(), row, "{}", table());
        if !given.alone {
            return;
        }
        let page = page.expect("a refused copy has a page");
        // The page was deleted in Holon, so it has no first file any more: one
        // of the copies that the user is told of brings it back.
        if !self.store.contains(&page) {
            let told: BTreeSet<u8> = (self.copies_told().iter())
                .map(|(copy, _)| number_of(copy))
                .collect();
            let mut others = (self.disk.iter())
                .filter(|(other, f)| **other != n && f.names.pages().contains(&page));
            if others.all(|(other, _)| told.contains(other)) {
                return;
            }
        }
        let page = (0..PAGES).find(|p| page_of(*p) == page).expect("a page");
        let since = self.others_since.get(&(n, page)).copied();
        assert!(
            !self.others_hold(n, page) || since.is_some_and(|since| since > self.proof_end),
            "another file has page {page}: {:?} {}",
            self.disk,
            table()
        );
    }

    /// A text that names no page, or that cannot be read, stands at the old
    /// path of the page. It can be the file of the page, so the page waits for
    /// it.
    fn path_taken(&self, page: u8) -> bool {
        let id = page_of(page);
        let row = self.no_file.get(&id);
        let Some(WhyNoFile::Going { at }) = row.map(|row| &row.why) else {
            return false;
        };
        let n = number_of(at);
        let taken = self.disk.get(&n).is_some_and(|f| match f.hidden {
            Hidden::No => !matches!(f.names, Names::Page(Some(_))),
            Hidden::Unreadable => true,
            Hidden::Placeholder => false,
        });
        if taken {
            let notices = self.hand.sync.notices();
            let told = |about, of: fn(&What) -> bool| {
                notices.iter().any(|n| n.about == about && of(&n.what))
            };
            let table = || format!("page {page}: {notices:?}\n{}", self.hand.table());
            assert!(
                told(crate::notice::About::File(at.clone()), |what| {
                    matches!(what, What::Refused(_) | What::CannotRead(_))
                }),
                "{}",
                table()
            );
            assert!(
                told(crate::notice::About::Page(id), |what| {
                    matches!(what, What::NoFile(WhyNoFile::Going { .. }))
                }),
                "{}",
                table()
            );
            let moves = row.and_then(|row| self.hand.sync.page_moves(row));
            assert_eq!(moves, None, "{}", table());
        }
        taken
    }

    /// A page goes only when a listing found the disk without it.
    fn effects_started(&mut self) {
        for effect in &self.hand.open {
            if let (Work::Job(Job::TakeIn(_)), Some(given)) = (&effect.work, &effect.given) {
                self.unsure_told(effect.id, given, !self.starts.contains_key(&effect.id));
            }
            if self.starts.contains_key(&effect.id) {
                continue;
            }
            self.starts
                .insert(effect.id, (self.disk.clone(), self.moves));
            if let Work::Job(Job::TakeIn(file)) = &effect.work {
                self.from_before.remove(file);
                let given = effect.given.as_ref().expect("a job");
                let all_read = self.unread.as_ref().is_some_and(BTreeSet::is_empty);
                assert!(
                    all_read || given.record.is_none(),
                    "{file:?} is taken in before the first look at {:?}\n{}",
                    self.unread,
                    self.hand.table()
                );
                self.told_right(file, given);
            }
            let Work::Job(Job::PageLost(page)) = &effect.work else {
                continue;
            };
            // The page stays. Without it in the store, the job ends the row.
            if self.is_replaced(page) && self.store.contains(page) {
                continue;
            }
            let page = (0..PAGES).find(|p| page_of(*p) == *page).expect("a page");
            let given = effect.given.as_ref().expect("a job");
            assert!(
                !self.holds_page(page)
                    || self.there_since[&page] > self.proof_end
                    || given.may_be_in.is_some() && self.only_unread_files_hold(page),
                "page {page} goes, and it is in {:?}\n{}",
                self.disk,
                self.hand.table()
            );
        }
    }

    fn event(&mut self, event: Event) {
        self.hand.event(event);
        let sync = &self.hand.sync;
        if let Some(unread) = &mut self.unread {
            unread.retain(|f| sync.text_of(HANGS, f.as_str(), "pending").as_deref() != Some("1"));
        }
        self.lines_named();
        self.effects_started();
        self.replaced_notices_stay();
        self.no_copy_is_told_beside_a_file_that_just_went();
    }

    /// The files that the user is told of as a second one, with the first one.
    fn copies_told(&self) -> Vec<(FileKey, FileKey)> {
        (self.hand.sync.notices().into_iter())
            .filter_map(|n| match (n.about, n.what) {
                (crate::notice::About::File(file), What::SecondFile { home, .. }) => {
                    Some((file, home))
                }
                _ => None,
            })
            .collect()
    }

    fn no_copy_is_told_beside_a_file_that_just_went(&mut self) {
        let sync = &self.hand.sync;
        let gone = |n: &u8| {
            sync.text_of(ON_DISK, path_of(*n).as_str(), "seen")
                .as_deref()
                == Some("gone")
        };
        let gone: BTreeSet<u8> = (0..FILES).filter(gone).collect();
        self.gone_since.retain(|n, _| gone.contains(n));
        for n in gone {
            self.gone_since.entry(n).or_insert(self.hand.clock);
        }
        for (copy, home) in self.copies_told() {
            let since = self.gone_since.get(&number_of(&home));
            let page = self.hand.sync.text_of(ON_DISK, copy.as_str(), "page");
            let page = (page.filter(|page| !page.is_empty())).map_or_else(
                || self.hand.sync.records[&copy].page.clone(),
                |p| page_id(&p),
            );
            let third = (self.hand.sync.shown.get(&page))
                .is_some_and(|files| files.iter().any(|file| *file != copy));
            assert!(
                third || since.is_none_or(|since| self.hand.clock >= since + 5),
                "{copy:?} is told as a second file of {home:?}, which went\n{}",
                self.hand.table()
            );
        }
    }

    /// The memory has the row before the disk.
    fn is_replaced(&self, page: &PageId) -> bool {
        let row = self.hand.sync.no_file.get(page);
        row.is_some_and(|row| matches!(row.why, WhyNoFile::Replaced { .. }))
    }

    /// A notice that another page has the file goes only after a new change of
    /// the disk, with the page, or when the page has a file again.
    fn replaced_notices_stay(&mut self) {
        let told: BTreeSet<PageId> = (self.hand.sync.notices().into_iter())
            .filter_map(|n| match (n.about, n.what) {
                (crate::notice::About::Page(page), What::NoFile(WhyNoFile::Replaced { .. })) => {
                    Some(page)
                }
                _ => None,
            })
            .collect();
        for (page, since) in &self.replaced_told {
            let n = (0..PAGES).find(|p| page_of(*p) == *page).expect("a page");
            let has_file = self.hand.sync.home_of(page.as_str()).is_some() && self.holds_page(n);
            assert!(
                told.contains(page)
                    || self.changes > *since
                    || has_file
                    || !self.store.contains(page),
                "the notice of {page} went by itself\n{}",
                self.hand.table()
            );
        }
        self.replaced_told.retain(|page, _| told.contains(page));
        for page in told {
            assert!(
                self.replaced_told.contains_key(&page) || self.store.contains(&page),
                "the notice of {page} comes after the store lost the page\n{}",
                self.hand.table()
            );
            self.replaced_told.entry(page).or_insert(self.changes);
        }
    }

    fn changes(&mut self, moves: bool, change: impl FnOnce(&mut BTreeMap<u8, OnDisk>, u64)) {
        self.changes += 1;
        self.moves += u64::from(moves);
        let before: Vec<bool> = (0..PAGES).map(|p| self.holds_page(p)).collect();
        let pairs = || (0..FILES).flat_map(|f| (0..PAGES).map(move |p| (f, p)));
        let without: Vec<_> = pairs().filter(|(f, p)| !self.others_hold(*f, *p)).collect();
        change(&mut self.disk, self.changes);
        for pair in without {
            self.others_since.insert(pair, self.changes);
        }
        for page in 0..PAGES {
            if !before[usize::from(page)] {
                self.there_since.insert(page, self.changes);
            }
        }
    }

    fn told(&mut self, file: u8, told: bool) {
        if told {
            self.event(Event::FileTouched(path_of(file)));
        }
    }

    fn read(&self, file: &FileKey, disk: &BTreeMap<u8, OnDisk>) -> (DiskSeen, Option<Names>) {
        let n = number_of(file);
        if self.closed && n >= 2 {
            return (DiskSeen::Unreadable(no()), None);
        }
        match disk.get(&n) {
            None => (gone(), None),
            Some(f) => match f.hidden {
                Hidden::No => (DiskSeen::Text(text(f.stamp)), Some(f.names.clone())),
                Hidden::Unreadable => (DiskSeen::Unreadable(no()), None),
                Hidden::Placeholder => (gone(), None),
            },
        }
    }

    /// While a folder changes, a listing can miss each file that moves.
    fn listing(&mut self, id: EffectId) -> End {
        let (before, moves) = &self.starts[&id];
        let still = *moves == self.moves;
        let files = self
            .disk
            .iter()
            .filter(|(n, f)| !(self.closed && **n >= 2) && (still || before.get(n) == Some(f)));
        let files = files
            .map(|(n, f)| Listed {
                file: path_of(*n),
                stamp: shown("", f.stamp).stamp,
                kind: if f.hidden == Hidden::Placeholder {
                    ListedKind::Placeholder
                } else {
                    ListedKind::Page
                },
            })
            .collect::<Vec<_>>();
        let pages = files.iter().filter(|f| f.kind == ListedKind::Page);
        let listed = pages.map(|f| f.file.clone()).collect::<BTreeSet<_>>();
        let unread = || &listed - &self.read_once;
        self.unread.get_or_insert_with(unread);
        self.proof_end = self.changes;
        // UNREADABLE60-1987, 1: a page whose own last known file is a
        // placeholder never goes. After a start only the record knows its text.
        let sync = &self.hand.sync;
        for l in files.iter().filter(|l| l.kind == ListedKind::Placeholder) {
            if let Some(record) = sync.records.get(&l.file)
                && let Base::Known { text, stamp } = &record.base
                && *stamp == Some(l.stamp)
            {
                let look = sync.text_of(ON_DISK, l.file.as_str(), "look");
                let of_record = (Words.ids_in(text), true, look);
                self.read_lines.entry(l.file.clone()).or_insert(of_record);
            }
        }
        End::Scan(Ok(Listing {
            files,
            still,
            unreadable: Vec::from_iter(self.closed.then(|| UnreadableFolder {
                folder: FOLDER.into(),
                reason: no(),
            })),
            ..Listing::default()
        }))
    }

    fn ends(&mut self, i: usize, early: bool) {
        let effect = self.hand.open.remove(i);
        let job_and = |seen, names: Option<Names>, changes, home: Option<Look>| {
            let of = |(disk, names): (&DiskSeen, Option<Names>)| {
                Some((TextHash::of(&crate::decide::shown(disk)?.text), names?))
            };
            let home_names = home
                .as_ref()
                .and_then(|(_, disk, names)| of((disk, names.clone())));
            End::Job(Box::new(JobEnd {
                names: of((&seen, names)).into_iter().chain(home_names).collect(),
                seen: Some(seen),
                after: Some(After {
                    changes,
                    seen: home
                        .into_iter()
                        .map(|(file, disk, _)| (file, disk))
                        .collect(),
                    ..After::default()
                }),
                ..JobEnd::default()
            }))
        };
        let job = |seen, names, changes| job_and(seen, names, changes, None);
        let mut end = match &effect.work {
            Work::Scan { .. } => self.listing(effect.id),
            Work::Look(file) => {
                let disk = if early {
                    &self.starts[&effect.id].0
                } else {
                    &self.disk
                };
                let (disk, names) = self.read(file, disk);
                self.read_once.insert(file.clone());
                if let Some(unread) = &mut self.unread {
                    unread.remove(file);
                }
                looked(disk, names)
            }
            Work::Job(Job::TakeIn(file)) => {
                let (disk, names) = self.read(file, &self.disk);
                let given = effect.given.as_ref().expect("a job");
                let home = given.home.as_ref().map(|home| {
                    let (disk, names) = self.read(&home.file, &self.disk);
                    (home.file.clone(), disk, names)
                });
                let read_before = takes_in_before(file, given, &disk, names.as_ref()).is_some();
                let home_went = home_that_went(given, names.as_ref(), read_before, home.as_ref());
                let changes = match (&disk, &names) {
                    _ if home_went.is_some() => Vec::new(),
                    _ if read_before => {
                        let read = given.read_before.as_ref().expect("just seen");
                        let names = Names::Page(given.look_named.clone());
                        self.taken_in(file, read, &names, given, home.as_ref())
                    }
                    (DiskSeen::Text(text), Some(names)) => {
                        self.taken_in(file, text, names, given, home.as_ref())
                    }
                    (DiskSeen::Gone(_), _) => {
                        // As the core: a refusal ends with its text.
                        let refused = |r: &&Arc<FileRecord>| {
                            r.only_refused() && r.refusal.as_ref().is_some_and(|x| x.saw.is_some())
                        };
                        let ended = given.record.iter().filter(refused);
                        let ended = ended.map(|r| RecordChange::End {
                            file: r.file.clone(),
                            page: r.page.clone(),
                        });
                        ended.collect()
                    }
                    _ => Vec::new(),
                };
                let End::Job(mut end) = job_and(disk, names, changes, home) else {
                    unreachable!("made there")
                };
                end.read_before = (given.read_before.as_ref())
                    .filter(|_| read_before && home_went.is_none())
                    .map(|read| TextHash::of(&read.text));
                if home_went.is_some() {
                    end.after = None;
                    end.failed = Some(no());
                    end.home_went = home_went;
                }
                End::Job(end)
            }
            // As the core: the job goes on with the record that it got. The
            // page can have another home when it ends, also one without a
            // record.
            Work::Job(Job::WriteOut(page)) => match self.record_of_write(&effect, page) {
                Some(old) if !self.store.contains(page) => {
                    let given = effect.given.as_ref().expect("a job");
                    let where_is = given.where_is.as_ref().expect("the page has a file");
                    let is_nowhere = where_is.is_nowhere()
                        && (given.alone || !matches!(where_is, WhereIs::LineIn(_)));
                    self.deleted_page(page, &old.file, is_nowhere)
                }
                Some(old) => {
                    let file = old.file.clone();
                    let (disk, names) = self.read(&file, &self.disk);
                    let shown = crate::decide::shown(&disk).map(|s| places::text_seen(&s.text));
                    // As the core: the save says that the file has this page.
                    let settles = shown == Some(places::base(&old.base));
                    let new = settles.then(|| FileRecord {
                        waits: self.wait_of(page),
                        refusal: None,
                        ..(*old).clone()
                    });
                    if settles {
                        self.from_before.remove(&file);
                    }
                    let changes = new.map(|new| RecordChange::Record(Arc::new(new)));
                    job(disk, names, changes.into_iter().collect())
                }
                None => End::Job(Box::new(JobEnd {
                    page_seen: Some(crate::job::PageSeen {
                        page: page.clone(),
                        absent: !self.is_replaced(page) || !self.store.contains(page),
                        damaged: None,
                    }),
                    after: Some(After::default()),
                    ..JobEnd::default()
                })),
            },
            Work::Job(Job::PageLost(page))
                if !self.store.contains(page)
                    && self.hand.sync.home_of(page.as_str()).is_some() =>
            {
                let file = file_key(&self.hand.sync.running[&effect.id].key);
                self.deleted_page(page, &file, true)
            }
            // The user decides about the page. Without it the row ends.
            Work::Job(Job::PageLost(page)) if self.is_replaced(page) => {
                let ends = !self.store.contains(page);
                if ends {
                    self.removed.insert(page.clone());
                }
                // As the core: the job asks the store for the page.
                let page_seen = planted_faults::fault!(
                    "holon-file-sync::judge-the-job-of-a-replaced-page-tells-nothing-of-the-store",
                    Some(crate::job::PageSeen {
                        page: page.clone(),
                        absent: ends,
                        damaged: None,
                    }),
                    None
                );
                let ends = ends.then(|| RecordChange::EndNoFile(page.clone()));
                End::Job(Box::new(JobEnd {
                    page_seen,
                    after: Some(After {
                        changes: ends.into_iter().collect(),
                        ..After::default()
                    }),
                    ..JobEnd::default()
                }))
            }
            Work::Job(Job::PageLost(page)) => {
                let file = file_key(&self.hand.sync.running[&effect.id].key);
                let (disk, names) = self.read(&file, &self.disk);
                let record_ended = self.hand.sync.home_of(page.as_str()).is_none();
                let of_another = record_ended
                    && matches!(&names, Some(Names::Page(Some(other))) if other != page);
                if matches!(disk, DiskSeen::Gone(_)) || of_another {
                    if record_ended {
                        self.store_no += u64::from(self.store.remove(page));
                        self.removed.insert(page.clone());
                    }
                    let End::Job(mut end) = loses(&self.hand, page, self.store_no) else {
                        unreachable!("made there")
                    };
                    let hash = crate::decide::shown(&disk).map(|s| TextHash::of(&s.text));
                    end.names = hash.into_iter().zip(names).collect();
                    end.seen = Some(disk);
                    End::Job(end)
                } else {
                    job(disk, names, Vec::new())
                }
            }
            Work::SaveStore(_) => {
                self.store_on_disk = self.store.clone();
                End::SaveStore(Ok(ChangeNo(self.store_no)))
            }
            Work::SaveRecords(changes) => {
                for change in changes {
                    match change {
                        RecordChange::Record(r) => {
                            let old = self.saved.get(&r.file);
                            if old.is_none_or(|old| lines_wait(old) != lines_wait(r)) {
                                self.lines_since.insert(r.file.clone(), self.hand.clock);
                            }
                            self.saved.insert(r.file.clone(), (**r).clone());
                        }
                        RecordChange::End { file, .. } => _ = self.saved.remove(file),
                        RecordChange::NoFile(row) => {
                            self.no_file.insert(row.page.clone(), row.clone());
                        }
                        RecordChange::EndNoFile(page) => _ = self.no_file.remove(page),
                        // A start makes the row of an open removal again.
                        RecordChange::Slot(_) | RecordChange::EndSlot(_) => {}
                        other => panic!("not in this vault: {other:?}"),
                    }
                }
                End::SaveRecords(Ok(()))
            }
            // The removed text is gone.
            Work::LookSlot { .. } => End::LookSlot(crate::file_port::SlotSeen::Empty),
            other => panic!("not in this vault: {other:?}"),
        };
        if let End::Job(job) = &mut end {
            self.tells_homes(job);
        }
        if let End::Job(job) = &end {
            let others = job.after.iter().flat_map(|after| &after.seen);
            self.gone_in_job = others
                .filter(|(_, disk)| matches!(disk, DiskSeen::Gone(_)))
                .map(|(file, _)| file.clone())
                .collect();
        }
        // The look after a word of the watcher is no news when the file was
        // gone before, but it can end the lines of a placeholder that went.
        if let (
            Work::Look(file),
            End::Look {
                disk: DiskSeen::Gone(_),
                ..
            },
        ) = (&effect.work, &end)
            && planted_faults::fault!(
                "holon-file-sync::judge-a-touched-placeholder-that-went-holds-its-lines",
                true,
                false
            )
        {
            self.gone_in_job.insert(file.clone());
        }
        self.event(Event::Ended(effect.id, Ended(end)));
        self.gone_in_job.clear();
    }

    fn record_of_write(&self, effect: &Effect, page: &PageId) -> Option<Arc<FileRecord>> {
        let given = effect.given.as_ref().expect("a job").record.clone();
        let sync = &self.hand.sync;
        planted_faults::fault!(
            "holon-file-sync::judge-a-write-ends-with-the-home-of-its-end",
            given,
            sync.home_of(page.as_str()).map(|home| {
                let record = sync.records.get(&file_key(&home)).cloned();
                record.unwrap_or_else(|| {
                    panic!(
                        "{page} has the home {home} without a record\nit began with {given:?}\n{:?}\n{}",
                        self.steps,
                        self.hand.table()
                    )
                })
            })
        )
    }

    /// The next step for a page that Holon deleted, as the core: its file goes
    /// with the text of the last sync, and its record ends when no other file
    /// can have the page.
    fn deleted_page(&mut self, page: &PageId, file: &FileKey, is_nowhere: bool) -> End {
        let (mut disk, mut names) = self.read(file, &self.disk);
        let base = self.saved.get(file).map(|r| r.base.clone());
        let shows_base = crate::decide::shown(&disk)
            .is_some_and(|s| matches!(&base, Some(Base::Known { text, .. }) if *text == s.text));
        let mut changes = Vec::new();
        if shows_base {
            let n = (0..FILES).find(|n| path_of(*n) == *file).expect("a file");
            self.changes(true, |disk, _| _ = disk.remove(&n));
            self.removed.insert(page.clone());
            let expect = crate::decide::shown(&disk)
                .expect("it shows the base")
                .clone();
            (disk, names) = (gone(), None);
            changes.push(RecordChange::Record(Arc::new(FileRecord {
                open_write: Some(crate::record::OpenWrite {
                    change: FileChange::Remove {
                        path: file.clone(),
                        expect,
                    },
                    lines: BTreeSet::new(),
                    slot: SlotName(format!("removed-{n}")),
                }),
                ..self.saved[file].clone()
            })));
        } else if matches!(disk, DiskSeen::Gone(_)) && is_nowhere {
            self.removed.insert(page.clone());
            changes.push(RecordChange::End {
                file: file.clone(),
                page: page.clone(),
            });
        }
        let hash = crate::decide::shown(&disk).map(|s| TextHash::of(&s.text));
        End::Job(Box::new(JobEnd {
            page_seen: Some(crate::job::PageSeen {
                page: page.clone(),
                absent: true,
                damaged: None,
            }),
            names: hash.into_iter().zip(names).collect(),
            seen: Some(disk),
            after: Some(After {
                changes,
                ..After::default()
            }),
            ..JobEnd::default()
        }))
    }

    /// A page has one file. As the core: a file takes over from a home that is
    /// gone or names another page, a refused copy only when it is alone.
    fn taken_in(
        &mut self,
        file: &FileKey,
        text: &Shown,
        names: &Names,
        given: &Given,
        home: Option<&Look>,
    ) -> Vec<RecordChange> {
        // The memory was asked about the page of the look only.
        if matches!(names, Names::Page(Some(page)) if given.look_named.as_ref() != Some(page)) {
            return Vec::new();
        }
        let before = given.record.as_deref();
        let old = before.filter(|r| r.base != Base::None);
        if *names == Names::Page(None) && old.is_some() && !given.look_without_id {
            return Vec::new();
        }
        let (page, cause) = match names {
            Names::Page(Some(page)) => {
                let home_record = given.home.as_ref().and_then(|home| home.record.as_ref());
                let left = home.is_none_or(|(_, disk, names)| match names {
                    Some(Names::Page(Some(other))) => other != page,
                    // The id went from this text to the copy, or the file has
                    // another page now.
                    Some(Names::Page(None)) => home_record.is_some_and(|r| {
                        let named = crate::decide::known_text(&r.base).is_some_and(|text| {
                            self.texts[&text] == Names::Page(Some(page.clone()))
                        });
                        r.page != *page || named
                    }),
                    Some(Names::Damaged(_)) => false,
                    None => matches!(disk, DiskSeen::Gone(_)),
                });
                let second = before.is_some_and(|r| r.page == *page && second_home(r).is_some());
                let takes = left && (!second || given.alone);
                if takes {
                    let home_of_page = home_record.map(|r| &**r);
                    let row = (given.no_file.iter())
                        .find(|row| matches!(row.why, WhyNoFile::Replaced { .. }));
                    let row = row.map(|row| FileRecord {
                        page: row.page.clone(),
                        base: row.base.clone(),
                        ..record(text)
                    });
                    let known = [old, home_of_page, row.as_ref()].into_iter().flatten();
                    self.taken(page, text, known.into_iter().find(|r| r.page == *page));
                    let record = FileRecord {
                        file: file.clone(),
                        page: page.clone(),
                        waits: self.wait_of(page),
                        lines: self.marks_of(page, text, old),
                        ..record(text)
                    };
                    let ends = home_record.filter(|r| r.page == *page && r.base != Base::None);
                    let ends = ends.map(|r| RecordChange::End {
                        file: r.file.clone(),
                        page: page.clone(),
                    });
                    let other = old.filter(|r| r.page != *page);
                    let replaced = other.map(|r| {
                        RecordChange::NoFile(NoFile {
                            page: r.page.clone(),
                            why: WhyNoFile::Replaced {
                                by: page.clone(),
                                at: file.clone(),
                            },
                            base: r.base.clone(),
                            base_file: r.file.clone(),
                            store: r.store_without_file(),
                            lines: r.lines.clone(),
                            state: None,
                        })
                    });
                    let record = RecordChange::Record(Arc::new(record));
                    return ends.into_iter().chain([record]).chain(replaced).collect();
                }
                let home = home.map_or_else(|| file.clone(), |(home, ..)| home.clone());
                (page.clone(), Cause::SecondFile { home })
            }
            _ => (crate::lines::page_of_file(file), Cause::NoPage(no())),
        };
        let waits = home.filter(|_| matches!(cause, Cause::SecondFile { .. }));
        let waits = waits.map(|(home, disk, _)| {
            let of = |row, held| crate::record::Wait { row, held };
            let base = given
                .home
                .as_ref()
                .and_then(|h| h.record.as_ref()?.synced());
            [
                of(
                    crate::record::Row::OnDisk(home.clone()),
                    match given.silent.contains(home) {
                        true => crate::record::Held::Silent,
                        false => crate::record::Held::on_disk(disk),
                    },
                ),
                of(crate::record::Row::Record(home.clone()), base.into()),
            ]
        });
        let state = self.store.contains(&page).then(|| page.as_str());
        let new = FileRecord {
            file: file.clone(),
            page: page.clone(),
            ..refused(text, state)
        };
        let refusal = new.refusal.clone().map(|r| crate::record::Refusal {
            cause,
            names: Words.ids_in(&text.text),
            ..r
        });
        let record = FileRecord {
            refusal,
            waits: waits.into_iter().flatten().collect(),
            lines: BTreeMap::new(),
            ..old.cloned().unwrap_or(new)
        };
        vec![RecordChange::Record(Arc::new(record))]
    }

    /// A line of page 0 lives on page 1, and the file of page 0 keeps it until
    /// the other file has it.
    fn wait_of(&self, page: &PageId) -> Vec<crate::record::Wait> {
        let other = page_of(1);
        let is_gone = |(_, disk, _): &Look| matches!(disk, DiskSeen::Gone(_));
        let gone = self.look_at_home(&other).as_ref().is_some_and(is_gone);
        let wait = || crate::record::Wait {
            held: self.synced(&other).filter(|_| !gone).into(),
            row: crate::record::Row::Page(other.clone()),
        };
        (*page == page_of(0)).then(wait).into_iter().collect()
    }

    fn look_at_home(&self, page: &PageId) -> Option<Look> {
        let file = file_key(&self.hand.sync.home_of(page.as_str())?);
        let (disk, names) = self.read(&file, &self.disk);
        Some((file, disk, names))
    }

    /// As the core: a job that waits for the file of another page has read it,
    /// and says what it saw there.
    fn tells_homes(&self, end: &mut JobEnd) {
        let Some(after) = &mut end.after else {
            return;
        };
        let records = after.changes.iter().filter_map(|change| match change {
            RecordChange::Record(record) => Some(record),
            _ => None,
        });
        let pages = (records.flat_map(|r| &r.waits)).filter_map(|wait| match &wait.row {
            crate::record::Row::Page(page) => Some(page),
            _ => None,
        });
        let looks = Vec::from_iter(pages.filter_map(|page| self.look_at_home(page)));
        for (file, disk, names) in looks {
            let text = crate::decide::shown(&disk).map(|s| TextHash::of(&s.text));
            end.names.extend(text.zip(names));
            after.seen.push((file, disk));
        }
    }

    /// A new text of page 1 has a pasted line that waits; the next take-in of
    /// the same text makes it plain, so only the marks change.
    fn marks_of(
        &self,
        page: &PageId,
        text: &Shown,
        old: Option<&FileRecord>,
    ) -> BTreeMap<LineId, LineMark> {
        let same = old.is_some_and(|r| places::base(&r.base) == places::text_seen(&text.text));
        let pasted = LineId::parse("block:line-pasted").expect("an id");
        let left = Some(Duration::from_secs(3));
        let waits = LineMark::Waits {
            was: None,
            left,
            with_file: false,
            original: None,
        };
        let marked = *page == page_of(1) && !same;
        marked.then_some((pasted, waits)).into_iter().collect()
    }

    /// The last sync of the file of the page, with its marks.
    fn synced(&self, page: &PageId) -> Option<TextHash> {
        let sync = &self.hand.sync;
        let home = sync.home_of(page.as_str())?;
        sync.records.get(&file_key(&home))?.synced()
    }

    /// The record of the file has the text that the disk has.
    fn is_synced(&self, file: u8) -> bool {
        let (disk, _) = self.read(&path_of(file), &self.disk);
        let text = crate::decide::shown(&disk).map(|s| &s.text);
        (self.saved.get(&path_of(file))).is_some_and(
            |r| matches!(&r.base, Base::Known { text: base, .. } if Some(base) == text),
        )
    }

    /// Each wait of a file with a text holds what its row says now.
    fn waits_hold(&self) {
        let sync = &self.hand.sync;
        let there = |r: &&Arc<FileRecord>| {
            r.file != second_file() && self.disk.contains_key(&number_of(&r.file))
        };
        for record in sync.records.values().filter(there) {
            for wait in &record.waits {
                let now = match &wait.row {
                    crate::record::Row::OnDisk(file) => {
                        sync.text_of(ON_DISK, file.as_str(), "seen")
                    }
                    crate::record::Row::Record(file) => {
                        (sync.records.get(file).and_then(|r| r.synced()))
                            .map(|hash| format!("t:{}", hex(&hash)))
                    }
                    // A refused text gets no write.
                    crate::record::Row::Page(_) if record.refusal.is_some() => continue,
                    crate::record::Row::Page(page) => {
                        let seen = |home: String| sync.text_of(ON_DISK, &home, "seen");
                        let gone = sync.home_of(page.as_str()).and_then(seen);
                        (self
                            .synced(page)
                            .filter(|_| gone.as_deref() != Some("gone")))
                        .map(|hash| format!("t:{}", hex(&hash)))
                    }
                    other => panic!("not in this vault: {other:?}"),
                };
                let now = match now.as_deref() {
                    Some("nofolder") => Some("unreadable"),
                    now => now.filter(|now| now.starts_with("t:") || *now == "unreadable"),
                };
                let held = match &wait.held {
                    // `wait_ended` compares it with the row of the proof.
                    crate::record::Held::Silent => continue,
                    crate::record::Held::Text(hash) => Some(format!("t:{}", hex(hash))),
                    crate::record::Held::Unreadable => Some("unreadable".to_string()),
                    crate::record::Held::Nothing => None,
                };
                assert_eq!(
                    held.as_deref(),
                    now,
                    "{:?}: {wait:?}\n{}",
                    record.file,
                    self.hand.table()
                );
            }
        }
        let asked = |file: &FileKey| !self.disk.contains_key(&number_of(file));
        assert!(
            self.from_before.iter().all(asked),
            "{:?}\n{}",
            self.from_before,
            self.hand.table()
        );
    }

    /// A text without a page id keeps the page of its record.
    fn others_keep(&self, file: u8, page: u8) -> bool {
        let page = page_of(page);
        self.disk.iter().any(|(n, f)| {
            let record = self.saved.get(&path_of(*n));
            *n != file
                && !matches!(f.names, Names::Page(Some(_)))
                && record.is_some_and(|r| r.page == page && r.base != Base::None)
        })
    }

    /// The page of this text, which the store can lack. `known`: the record
    /// that its file has or takes over.
    fn taken(&mut self, page: &PageId, text: &Shown, known: Option<&FileRecord>) {
        if self.store.contains(page) {
            return;
        }
        let shows_base = known.is_some_and(
            |r| matches!(&r.base, Base::Known { text: base, .. } if *base == text.text),
        );
        if shows_base {
            return;
        }
        let n = (0..PAGES).find(|p| page_of(*p) == *page).expect("a page");
        assert!(
            known.is_some_and(|r| r.base != Base::None)
                || self.removed.contains(page)
                || self.there_since[&n] > self.proof_end,
            "{page} comes back as a new page, and no listing found the disk without it\n{}",
            self.hand.table()
        );
        self.came_back += 1;
        self.store.insert(page.clone());
    }

    /// The copies whose page has no other file any more.
    fn copies_left(&self) -> Vec<&FileKey> {
        let copies = self.saved.values().filter(|r| second_home(r).is_some());
        copies
            .filter(|r| {
                let n = number_of(&r.file);
                let page = (0..PAGES).find(|p| page_of(*p) == r.page).expect("a page");
                self.disk.contains_key(&n)
                    && !self.others_hold(n, page)
                    && !self.others_keep(n, page)
            })
            .map(|r| &r.file)
            .collect()
    }

    fn first(&self, of: impl Fn(&Work) -> bool) -> Option<usize> {
        self.hand.open.iter().position(|e| of(&e.work))
    }

    fn settle(&mut self) {
        self.settle_but(None);
    }

    fn settle_but(&mut self, slow: Option<Work>) {
        for _ in 0..1_000 {
            let Some(i) = self.first(|w| Some(w) != slow.as_ref()) else {
                return;
            };
            self.ends(i, false);
        }
        panic!(
            "the net never waits after {:?}\n{}",
            self.steps,
            self.hand.table()
        );
    }

    fn wait(&mut self, seconds: u64) {
        for _ in 0..seconds {
            self.hand.clock += 1;
            self.event(Event::Due);
        }
    }

    fn step(&mut self, step: Step) {
        self.steps.push(step);
        match step {
            Write(file, holds, told) => {
                let names = match holds {
                    Holds::Page(p) => Names::Page(Some(page_of(p))),
                    Holds::NoPage => Names::Page(None),
                    Holds::Damaged(p) => Names::Damaged(BTreeSet::from([page_of(p)])),
                };
                let mut new = None;
                self.changes(true, |disk, stamp| {
                    let hidden = Hidden::No;
                    new = Some((text(stamp).text, names.clone()));
                    disk.insert(
                        file,
                        OnDisk {
                            names,
                            stamp,
                            hidden,
                        },
                    );
                });
                self.texts.extend(new);
                self.told(file, told);
            }
            Remove(file, told) => {
                self.changes(true, |disk, _| _ = disk.remove(&file));
                self.told(file, told);
            }
            Rename(from, to, told_from, told_to) => {
                self.changes(true, |disk, _| {
                    if let Some(f) = disk.remove(&from) {
                        disk.insert(to, f);
                    }
                });
                self.told(from, told_from);
                self.told(to, told_to);
            }
            Hide(file, hidden, told) => {
                self.changes(true, |disk, _| {
                    if let Some(f) = disk.get_mut(&file) {
                        f.hidden = hidden;
                    }
                });
                self.told(file, told);
            }
            Close(closed) => {
                self.changes(true, |_, _| {});
                self.closed = closed;
            }
            DeletePage(page) => {
                if self.store.remove(&page_of(page)) {
                    self.store_no += 1;
                    self.event(Event::StoreChanged {
                        doc: StoreDoc::Global,
                        no: ChangeNo(self.store_no),
                        pages: vec![page_of(page)],
                        from_device: false,
                    });
                }
            }
            LookEnds(file, early) => {
                let look = Work::Look(path_of(file));
                if let Some(i) = self.first(|w| *w == look) {
                    self.ends(i, early);
                }
            }
            ListingEnds => {
                if let Some(i) = self.first(|w| matches!(w, Work::Scan { .. })) {
                    self.ends(i, false);
                }
            }
            AnyEnds(n) => {
                if let Some(i) = usize::from(n).checked_rem(self.hand.open.len()) {
                    self.ends(i, false);
                }
            }
            TakeInEnds(file) => {
                let take_in = Work::Job(Job::TakeIn(path_of(file)));
                let i = self.first(|w| *w == take_in);
                self.ends(i.unwrap_or_else(|| panic!("{}", self.hand.table())), false);
            }
            Settle => self.settle(),
            SettleBut(file) => self.settle_but(Some(Work::Look(path_of(file)))),
            RecordEnds => {
                while self.no_file.is_empty() && !self.hand.open.is_empty() {
                    self.ends(0, false);
                }
            }
            Wait(seconds) => self.wait(seconds),
            LostJobs(jobs) => {
                let started = self.hand.started(PAGE_LOST);
                assert_eq!(started, jobs, "{}", self.hand.table());
            }
            PathTaken(page) => assert!(self.path_taken(page), "{}", self.hand.table()),
            SecondFile(file) => {
                let record = &self.saved[&path_of(file)];
                assert!(second_home(record).is_some(), "{}", self.hand.table());
            }
            SaveEndsFirst(file) => {
                let take_in = Work::Job(Job::TakeIn(path_of(file)));
                let i = self.first(|w| matches!(w, Work::SaveRecords(_)));
                assert_eq!(self.first(|w| *w == take_in), None, "{}", self.hand.table());
                self.ends(i.unwrap_or_else(|| panic!("{}", self.hand.table())), false);
            }
            Replaced(page, told) => {
                let page = page_of(page);
                assert!(self.is_replaced(&page), "{}", self.hand.table());
                let is_told = self.replaced_told.contains_key(&page);
                assert_eq!(is_told, told, "{}", self.hand.table());
            }
            Restart => {
                self.replaced_told.clear();
                self.gone_since.clear();
                self.starts.clear();
                self.read_lines.clear();
                self.read_once.clear();
                self.unread = None;
                let of_take_in =
                    |w: &crate::record::Wait| !matches!(w.row, crate::record::Row::Page(_));
                let waiting = (self.saved.values()).filter(|r| r.waits.iter().any(of_take_in));
                self.from_before = waiting.map(|r| r.file.clone()).collect();
                self.proof_end = u64::MAX;
                self.store = self.store_on_disk.clone();
                self.store_no = 0;
                self.hand = Hand::start(beside_a_second(Loaded {
                    files: self.saved.values().cloned().collect(),
                    no_file: self.no_file.values().cloned().collect(),
                    ..Loaded::default()
                }));
                for since in self.lines_since.values_mut() {
                    // The clock of `Hand::start`.
                    *since = 0;
                }
                self.effects_started();
            }
        }
    }

    /// Each text can be read, and time goes on: each page without a file goes.
    /// Returns how many pages wait for the text at their old path.
    fn each_lost_page_goes(&mut self) -> usize {
        self.closed = false;
        for file in 0..FILES {
            self.step(Hide(file, Hidden::No, true));
        }
        self.settle();
        // Each half is longer than the time between two slow listings: a closed
        // folder that opens without an event is listed by the next slow one.
        let mut tries = 0;
        let mut lost = 0;
        for n in 0..2 * ROUNDS {
            self.wait(6);
            self.settle();
            if n == ROUNDS - 1 {
                tries = self.hand.started(TAKE_IN);
                lost = self.hand.started(PAGE_LOST);
            }
        }
        // One after each listing of a file that is gone.
        let tries = self.hand.started(TAKE_IN) - tries;
        assert!(tries <= 4, "{tries} take-ins\n{}", self.hand.table());
        let lost = self.hand.started(PAGE_LOST) - lost;
        assert_eq!(lost, 0, "{}", self.hand.table());
        assert_eq!(
            self.copies_left(),
            Vec::<&FileKey>::new(),
            "{}",
            self.hand.table()
        );
        self.waits_hold();
        let moves = self.hand.sync.not_at_rest();
        assert_eq!(moves, None, "{}", self.hand.table());
        let mut waits = 0;
        for page in (0..PAGES).filter(|page| !self.holds_page(*page)) {
            if self.path_taken(page) {
                waits += 1;
                continue;
            }
            let id = page_of(page);
            if self.is_replaced(&id) && self.store.contains(&id) {
                assert!(
                    self.replaced_told.contains_key(&id),
                    "nobody is told that {id} lost its file\n{}",
                    self.hand.table()
                );
                continue;
            }
            // Its own file, which names another page now, is no file that went.
            let own_file = (0..FILES).any(|n| {
                self.disk.contains_key(&n)
                    && (self.saved.get(&path_of(n)))
                        .is_some_and(|r| r.page == id && r.base != Base::None)
            });
            assert!(
                own_file || !self.store_on_disk.contains(&id) && !self.no_file.contains_key(&id),
                "page {page} never goes\n{}",
                self.hand.table()
            );
        }
        self.files_beside_a_deleted_page_go();
        for record in self.saved.values().filter(|r| r.base != Base::None) {
            let page = &record.page;
            assert!(
                self.store.contains(page) && !self.no_file.contains_key(page),
                "{page} has a file again\n{}",
                self.hand.table()
            );
        }
        waits
    }
}

impl Vault {
    /// A text that does not parse and names a deleted page can be its file, and
    /// the file of a deleted page can have a text that is not taken in. Each is
    /// told, and the record of the page stays as long as the text. Of two
    /// copies of a deleted page none is taken in: the user leaves one.
    fn files_beside_a_deleted_page_go(&mut self) {
        let of_deleted = |r: &FileRecord| r.base != Base::None && !self.store.contains(&r.page);
        let holds = |(n, f): &(&u8, &OnDisk)| {
            let names_it = |r: &FileRecord| matches!(&f.names, Names::Damaged(pages) if pages.contains(&r.page));
            self.saved.get(&path_of(**n)).is_some_and(of_deleted)
                || self.saved.values().any(|r| of_deleted(r) && names_it(r))
        };
        let mut refused: BTreeSet<u8> = self.disk.iter().filter(holds).map(|(n, _)| *n).collect();
        for record in self.saved.values().filter(|r| of_deleted(r)) {
            let copies = self.disk.iter().filter(|(n, f)| {
                f.names == Names::Page(Some(record.page.clone()))
                    && (self.saved.get(&path_of(**n))).is_some_and(|r| second_home(r).is_some())
            });
            refused.extend(copies.skip(1).map(|(n, _)| *n));
        }
        for n in &refused {
            let record = self.saved.get(&path_of(*n));
            assert!(
                record.is_some_and(|r| r.refusal.is_some()),
                "{:?} is not told\n{}",
                path_of(*n),
                self.hand.table()
            );
        }
        for n in &refused {
            self.step(Remove(*n, true));
        }
        if !refused.is_empty() {
            for _ in 0..ROUNDS {
                self.wait(6);
                self.settle();
            }
            assert_eq!(
                self.copies_left(),
                Vec::<&FileKey>::new(),
                "{}",
                self.hand.table()
            );
        }
    }
}

fn a_page_goes_when_its_last_file_went(steps: &[Step]) -> usize {
    let mut vault = Vault::new();
    for step in steps {
        vault.step(*step);
    }
    vault.each_lost_page_goes()
}

/// The take-in at the new name finds the old one gone before a look there.
const PLACEHOLDER_IS_RENAMED: &[Step] = &[
    Remove(2, false),
    Settle,
    Rename(1, 0, false, false),
    Hide(0, Hidden::Placeholder, false),
    Wait(2),
    Settle,
    Rename(0, 1, false, false),
];

/// The orders in which a page can go too early or never.
const ORDERS: &[(&str, &[Step])] = &[
    (
        "Holon deletes a page with two copies whose file is out of reach, and one is asked again",
        &[
            Write(1, Holds::Page(0), false),
            Settle,
            Wait(1),
            Rename(0, 3, false, true),
            LookEnds(3, false),
            LookEnds(2, true),
            Hide(2, Hidden::No, true),
            Settle,
            Wait(2),
            Write(0, Holds::Page(0), false),
            Hide(2, Hidden::Unreadable, false),
            Rename(2, 2, false, false),
            RecordEnds,
            Close(false),
            DeletePage(0),
            LookEnds(2, true),
        ],
    ),
    (
        "Holon deletes a page with two copies, and both are asked again",
        &[
            Settle,
            Write(1, Holds::Page(1), true),
            Write(3, Holds::Page(1), true),
            Settle,
            DeletePage(1),
            Settle,
        ],
    ),
    (
        "Holon deletes a page whose file went, and later a listing finds a new file with it",
        &[
            Remove(2, false),
            DeletePage(1),
            Settle,
            Wait(2),
            Settle,
            Write(1, Holds::Page(1), false),
        ],
    ),
    (
        "a start finds a removal open, and a copy of the page has its lines",
        &[
            Write(1, Holds::Page(0), false),
            DeletePage(0),
            Settle,
            Restart,
            Write(2, Holds::Page(1), false),
        ],
    ),
    ("the file goes", &[Settle, Remove(0, true), Settle]),
    (
        "a listing finds the new name, and the file is renamed again before its first look",
        &[
            Settle,
            Rename(0, 1, true, false),
            Settle,
            Wait(2),
            ListingEnds,
            Rename(1, 3, false, false),
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "a copy that names the page goes after the file of the page",
        &[
            Settle,
            Write(1, Holds::Page(0), true),
            Settle,
            Remove(0, true),
            Settle,
            Wait(2),
            Settle,
            Remove(1, true),
        ],
    ),
    (
        "a rename in two steps, with a look between them",
        &[
            Settle,
            Remove(0, true),
            Settle,
            Wait(1),
            Write(1, Holds::Page(0), false),
            Settle,
            Wait(6),
            Settle,
        ],
    ),
    (
        "the file goes and is back before the proof",
        &[
            Settle,
            Remove(0, true),
            Settle,
            Write(0, Holds::Page(0), true),
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "two files name the page, and one goes",
        &[
            Settle,
            Write(1, Holds::Page(0), true),
            Settle,
            Remove(0, true),
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "a damaged file holds the page",
        &[
            Settle,
            Write(1, Holds::Damaged(0), true),
            Settle,
            Remove(0, true),
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "a rename in two steps, soon after another file went",
        &[
            Settle,
            Write(1, Holds::NoPage, true),
            Settle,
            Remove(1, true),
            Settle,
            Wait(1),
            Remove(0, true),
            Settle,
            Wait(1),
            ListingEnds,
            Settle,
            LostJobs(0),
            Write(1, Holds::Page(0), true),
            Settle,
            Wait(6),
            Settle,
        ],
    ),
    (
        "a listing that began before the file went ends after the look at it",
        &[
            Settle,
            Remove(2, true),
            Settle,
            Wait(2),
            Rename(0, 1, true, false),
            LookEnds(0, false),
            ListingEnds,
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "a file moves while the listing runs",
        &[
            Settle,
            Rename(0, 1, true, false),
            Settle,
            Wait(2),
            Rename(1, 3, false, false),
            Settle,
        ],
    ),
    (
        "a listing finds the new file, and its look comes later",
        &[
            Settle,
            Rename(0, 1, true, false),
            Settle,
            Wait(2),
            ListingEnds,
            Wait(1),
            Settle,
        ],
    ),
    (
        "a look read the file before the one that the listing found",
        &[
            Settle,
            Write(1, Holds::NoPage, true),
            Rename(0, 1, true, false),
            LookEnds(0, false),
            Wait(2),
            ListingEnds,
            LookEnds(1, true),
            Settle,
        ],
    ),
    (
        "a look read the file before the listing, and the job waits only for this file",
        &[
            Settle,
            Write(1, Holds::NoPage, true),
            Rename(0, 1, true, false),
            LookEnds(0, false),
            Wait(2),
            ListingEnds,
            ListingEnds,
            LookEnds(0, false),
            TakeInEnds(0),
            LookEnds(1, true),
            LostJobs(0),
            Settle,
        ],
    ),
    (
        "a file takes the path of another page, the look from before ends after the listing, and the next look is slow",
        &[
            Settle,
            Hide(2, Hidden::No, true),
            Rename(0, 2, true, false),
            SettleBut(2),
            Wait(2),
            SettleBut(2),
            LookEnds(2, true),
            SettleBut(2),
            Settle,
        ],
    ),
    (
        "a folder is closed at the listing that proves, and opens without an event",
        &[
            Write(0, Holds::Page(1), false),
            ListingEnds,
            Rename(0, 3, false, true),
            Settle,
            Close(true),
            Rename(2, 1, false, false),
            Wait(2),
            ListingEnds,
        ],
    ),
    (
        "a listing finds the file at a path that was gone, and it is renamed before its look",
        &[
            Settle,
            Write(1, Holds::NoPage, true),
            Settle,
            Remove(1, true),
            Settle,
            Wait(2),
            Settle,
            Rename(0, 1, true, false),
            Settle,
            Wait(2),
            ListingEnds,
            Rename(1, 3, false, false),
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "the file moved into a folder that cannot be listed",
        &[
            Settle,
            Close(true),
            Rename(0, 3, true, false),
            Settle,
            Wait(2),
            Settle,
            Wait(6),
            Settle,
        ],
    ),
    (
        "the file of the page cannot be read any more",
        &[
            Settle,
            Hide(0, Hidden::Unreadable, true),
            Settle,
            Remove(2, true),
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "a placeholder takes the place of a file that was read",
        &[
            Settle,
            Hide(0, Hidden::Placeholder, true),
            Settle,
            Wait(2),
            Settle,
            Wait(6),
            Settle,
        ],
    ),
    (
        "a placeholder takes the place of a file, and a look at a path without a file runs beside it",
        &[
            Settle,
            Hide(0, Hidden::Placeholder, true),
            Rename(1, 0, true, false),
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "a placeholder is read again, and a listing finds it before the look",
        &[
            Remove(0, false),
            Settle,
            Hide(2, Hidden::Placeholder, false),
            Wait(6),
            Settle,
        ],
    ),
    (
        "a listing finds the placeholder beside a look, and the file is there again",
        &[
            Settle,
            Hide(2, Hidden::Placeholder, false),
            Rename(1, 0, true, false),
            LookEnds(0, false),
            Wait(1),
            Settle,
        ],
    ),
    (
        "a file that is a placeholder takes the path of another page",
        &[
            Settle,
            Hide(2, Hidden::Placeholder, false),
            Rename(2, 0, true, true),
            LookEnds(2, false),
            LookEnds(0, false),
            Wait(2),
            Settle,
            Wait(6),
            Settle,
        ],
    ),
    (
        "a start finds a placeholder",
        &[
            Hide(0, Hidden::Placeholder, false),
            Restart,
            Settle,
            Wait(2),
            Settle,
            Wait(6),
            Settle,
        ],
    ),
    (
        "a stop after the proof, before the job starts",
        &[
            Settle,
            Remove(0, true),
            Settle,
            Wait(2),
            ListingEnds,
            LostJobs(0),
            Restart,
            Write(0, Holds::Page(0), false),
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "a stop after the proof, while the job runs",
        &[
            Settle,
            Remove(0, true),
            Settle,
            Wait(2),
            ListingEnds,
            LookEnds(0, false),
            AnyEnds(0),
            LostJobs(1),
            Restart,
            Write(0, Holds::Page(0), false),
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "a stop after the record ended, and the file comes back at its path",
        &[
            Settle,
            Remove(0, true),
            Settle,
            Wait(2),
            RecordEnds,
            Restart,
            Write(0, Holds::Page(0), false),
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "a stop after the record ended, and the file comes back under another name",
        &[
            Settle,
            Remove(0, true),
            Settle,
            Wait(2),
            RecordEnds,
            Restart,
            Write(1, Holds::Page(0), false),
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "a stop after the record ended, and the file comes back in a folder that cannot be listed",
        &[
            Settle,
            Remove(0, true),
            Settle,
            Wait(2),
            RecordEnds,
            Restart,
            Close(true),
            Write(3, Holds::Page(0), false),
            Settle,
            Wait(6),
            Settle,
        ],
    ),
    (
        "a stop after the record ended, and the file of another page comes to its path",
        &[
            Settle,
            Remove(0, true),
            Settle,
            Wait(2),
            RecordEnds,
            Restart,
            Rename(2, 0, false, false),
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "a stop before the save of the store that takes the page away",
        &[
            Settle,
            Remove(0, true),
            Settle,
            Wait(2),
            RecordEnds,
            AnyEnds(0),
            Restart,
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "a text without a page comes to the path after the record ended",
        &[
            Remove(2, false),
            Settle,
            Wait(2),
            RecordEnds,
            Write(2, Holds::NoPage, false),
        ],
    ),
    (
        "a file without a page is renamed to the path after the record ended",
        &[
            Remove(0, false),
            Write(1, Holds::NoPage, false),
            Settle,
            Wait(2),
            RecordEnds,
            Remove(0, false),
            Remove(2, false),
            Rename(1, 0, false, false),
        ],
    ),
    (
        "the text without a page at the path goes",
        &[
            Settle,
            Remove(0, true),
            Settle,
            Wait(2),
            RecordEnds,
            Write(0, Holds::NoPage, true),
            Settle,
            PathTaken(0),
            LostJobs(2),
            Wait(70),
            Settle,
            LostJobs(2),
            Remove(0, true),
            Settle,
            Wait(2),
            Settle,
            LostJobs(3),
        ],
    ),
    (
        "the text without a page at the path gets the page back",
        &[
            Settle,
            Remove(0, true),
            Settle,
            Wait(2),
            RecordEnds,
            Write(0, Holds::NoPage, true),
            Settle,
            PathTaken(0),
            LostJobs(2),
            Wait(70),
            Settle,
            LostJobs(2),
            Write(0, Holds::Page(0), true),
            Settle,
            LostJobs(2),
        ],
    ),
    (
        "the text without a page at the path gets another page",
        &[
            Settle,
            Remove(0, true),
            Settle,
            Wait(2),
            RecordEnds,
            Write(0, Holds::NoPage, true),
            Settle,
            PathTaken(0),
            LostJobs(2),
            Wait(70),
            Settle,
            LostJobs(2),
            Write(0, Holds::Page(1), true),
            Settle,
            LostJobs(3),
        ],
    ),
    (
        "the text at the path becomes readable and names another page",
        &[
            Settle,
            Remove(0, true),
            Settle,
            Wait(2),
            RecordEnds,
            Write(0, Holds::Page(1), false),
            Hide(0, Hidden::Unreadable, true),
            Settle,
            PathTaken(0),
            LostJobs(2),
            Wait(70),
            Settle,
            LostJobs(2),
            Hide(0, Hidden::No, true),
            Settle,
            LostJobs(3),
        ],
    ),
    (
        "a copy is refused, then the file of the page goes",
        &[
            Settle,
            Write(1, Holds::Page(0), true),
            Settle,
            Remove(0, true),
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "a file is renamed, and a text without a page comes to its old path",
        &[
            Rename(2, 1, false, false),
            Settle,
            Write(2, Holds::NoPage, false),
        ],
    ),
    // The copy is alone, but the text at its home can still be the page.
    (
        "a copy is refused, its page's file goes, and a damaged text of another page comes there",
        &[
            Settle,
            Write(1, Holds::Page(0), true),
            Settle,
            Remove(0, true),
            Settle,
            Write(0, Holds::Damaged(1), true),
            Settle,
            Wait(2),
            Settle,
            Wait(6),
            Settle,
        ],
    ),
    (
        "the file of a page goes, a damaged text of another page comes there, and goes",
        &[
            Settle,
            Write(1, Holds::Page(0), true),
            Settle,
            Remove(0, true),
            Settle,
            Write(0, Holds::Damaged(1), true),
            Settle,
            Wait(2),
            Settle,
            Remove(0, true),
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "a text that does not parse has the id of a page that Holon deletes",
        &[
            Settle,
            Write(2, Holds::Damaged(1), true),
            Settle,
            DeletePage(1),
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "two copies are refused, the file of the page goes, then one of the copies",
        &[
            Settle,
            Write(1, Holds::Page(0), true),
            Settle,
            Write(3, Holds::Page(0), true),
            Settle,
            Remove(0, true),
            Settle,
            Wait(2),
            Settle,
            Remove(1, true),
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "a copy is refused, then the file of the page is renamed without an event",
        &[
            Settle,
            Write(1, Holds::Page(0), true),
            Settle,
            Rename(0, 3, true, false),
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "the file of a page that has a refused copy goes while the app does not run",
        &[
            Settle,
            Write(1, Holds::Page(0), true),
            Settle,
            Remove(0, false),
            Restart,
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "a copy is refused, then the file of the page changes, and the app starts again",
        &[
            Settle,
            Write(1, Holds::Page(0), true),
            Settle,
            Write(0, Holds::Page(0), true),
            Settle,
            Restart,
            Settle,
        ],
    ),
    (
        "a copy is refused, then the file of the page changes, and the copy is renamed",
        &[
            Write(1, Holds::Page(0), false),
            Wait(70),
            Settle,
            Write(0, Holds::Page(0), false),
            Rename(1, 2, false, false),
        ],
    ),
    (
        "a refused file goes to the path of its home, which then names the other page",
        &[
            Write(2, Holds::Page(0), false),
            Settle,
            Write(2, Holds::NoPage, false),
            Rename(2, 0, false, false),
            Write(0, Holds::Page(1), false),
        ],
    ),
    (
        "a placeholder of a refused file is a file again, and its look runs",
        &[
            Write(2, Holds::Page(0), false),
            AnyEnds(9),
            Settle,
            Remove(0, false),
            Hide(2, Hidden::Placeholder, true),
            AnyEnds(0),
            Wait(70),
            Settle,
        ],
    ),
    (
        "a file is refused beside a file in a closed folder, which is gone when the folder opens",
        &[
            DeletePage(1),
            Settle,
            Close(true),
            Write(3, Holds::Page(1), false),
            Rename(3, 0, false, true),
            Settle,
            Close(false),
        ],
    ),
    (
        "a listing that hangs",
        &[
            Settle,
            Remove(0, true),
            Settle,
            Wait(70),
            ListingEnds,
            Settle,
        ],
    ),
    (
        "a file takes the page of another file, and that file goes",
        &[
            Write(1, Holds::Page(1), false),
            Settle,
            Remove(3, true),
            LookEnds(3, false),
            ListingEnds,
            Wait(1),
            Rename(0, 2, false, false),
            Write(3, Holds::Page(0), true),
            Settle,
            Remove(2, false),
        ],
    ),
    (
        "a chain of renames: the file that got the other page is read first",
        &[
            Settle,
            Rename(2, 3, false, false),
            Rename(0, 2, false, true),
            Settle,
            Replaced(1, false),
            Wait(2),
            Settle,
        ],
    ),
    (
        "a chain of renames, and the app starts again before it finds the last name",
        &[
            Settle,
            Rename(2, 3, false, false),
            Rename(0, 2, false, true),
            Settle,
            Restart,
            Replaced(1, false),
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "two files are exchanged: the last one is read first",
        &[
            Settle,
            Rename(0, 3, false, false),
            Rename(2, 0, false, true),
            Rename(3, 2, false, true),
            LookEnds(2, false),
            LookEnds(0, false),
            TakeInEnds(2),
            SaveEndsFirst(0),
            TakeInEnds(0),
            Settle,
        ],
    ),
    (
        "two files are exchanged: the first one is read first",
        &[
            Settle,
            Rename(0, 3, false, false),
            Rename(2, 0, false, true),
            Rename(3, 2, false, true),
            LookEnds(0, false),
            LookEnds(2, false),
            TakeInEnds(0),
            SaveEndsFirst(2),
            TakeInEnds(2),
            Settle,
        ],
    ),
    (
        "a file is replaced for good, and then another file goes",
        &[
            Settle,
            Write(1, Holds::NoPage, true),
            Settle,
            Remove(2, false),
            Rename(0, 2, false, true),
            Settle,
            Replaced(1, false),
            Wait(2),
            Settle,
            Replaced(1, true),
            Remove(1, true),
            Settle,
            Replaced(1, true),
        ],
    ),
    (
        "a file that does not parse names the page, and Holon deletes the page",
        &[Write(1, Holds::Damaged(1), false), DeletePage(1)],
    ),
    (
        "the file of the page does not parse, and Holon deletes the page",
        &[
            Settle,
            Write(2, Holds::Damaged(1), true),
            Settle,
            DeletePage(1),
        ],
    ),
    (
        "a copy is refused, then the file of the page loses its page id",
        &[
            Settle,
            Write(1, Holds::Page(0), true),
            Settle,
            Write(0, Holds::NoPage, true),
            Settle,
            Wait(70),
            Settle,
            SecondFile(1),
            Remove(0, true),
            Settle,
        ],
    ),
    (
        "a file gets a page that has no file while the app is off",
        &[
            Settle,
            Remove(0, true),
            Settle,
            Wait(2),
            Settle,
            Write(2, Holds::Page(0), false),
            Restart,
            Settle,
            Wait(2),
            Settle,
            Replaced(1, true),
        ],
    ),
    (
        "a file is replaced for good, and Holon deletes the page that lost it",
        &[
            Settle,
            Remove(2, false),
            Rename(0, 2, false, true),
            Settle,
            Wait(2),
            Settle,
            Replaced(1, true),
            DeletePage(1),
            Settle,
        ],
    ),
    (
        "Holon deletes a page, and its file gets another page",
        &[
            Remove(2, false),
            DeletePage(0),
            Write(0, Holds::Page(1), false),
        ],
    ),
    (
        "a start finds the removal of the file of a deleted page open",
        &[DeletePage(0), Settle, Restart],
    ),
    (
        "Holon deletes a page, and its file gets a text without a page",
        &[Settle, DeletePage(0), Write(0, Holds::NoPage, true)],
    ),
    (
        "a chain of renames, and Holon deletes the page before its new name is found",
        &[
            Settle,
            Rename(2, 3, false, false),
            Rename(0, 2, false, true),
            Settle,
            Replaced(1, false),
            DeletePage(1),
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "the same, and the renamed file is edited",
        &[
            Settle,
            Rename(2, 3, false, false),
            Rename(0, 2, false, true),
            Settle,
            Replaced(1, false),
            DeletePage(1),
            Write(3, Holds::Page(1), false),
            Settle,
            Wait(2),
            Settle,
        ],
    ),
    (
        "Holon deletes two pages, and a start finds both removals open",
        &[DeletePage(1), DeletePage(0), Settle, Restart, Settle],
    ),
    (
        "a file is replaced while the app is off",
        &[
            Settle,
            Remove(2, false),
            Rename(0, 2, false, false),
            Restart,
            Settle,
            Wait(2),
            Settle,
            Replaced(1, true),
        ],
    ),
    (
        "a placeholder is renamed, and the job at the new name finds the old one gone",
        PLACEHOLDER_IS_RENAMED,
    ),
    (
        "Holon deletes a page, its copy brings it back, and another page goes over the copy",
        COPY_OF_A_DELETED_PAGE_IS_REPLACED,
    ),
    (
        "the same, and the page of the other file is the first one",
        &[
            Write(1, Holds::Page(1), true),
            Close(false),
            AnyEnds(10),
            Rename(0, 1, false, true),
            DeletePage(1),
            LookEnds(1, true),
        ],
    ),
    (
        "a placeholder is renamed over a refused file, with an event",
        TOUCHED_PLACEHOLDER_IS_RENAMED,
    ),
    (
        "an old damaged text is put over the file of its page",
        OLD_DAMAGED_TEXT_IS_BACK,
    ),
    (
        "a chain of renames puts an old damaged text over the file of its page before a start",
        &[
            Write(2, Holds::Damaged(1), false),
            Rename(2, 1, true, true),
            Write(3, Holds::Page(1), true),
            ListingEnds,
            Wait(70),
            Rename(3, 0, false, true),
            AnyEnds(205),
            Settle,
            Wait(70),
            Rename(1, 0, false, true),
            Write(2, Holds::Page(0), false),
            Restart,
            Write(3, Holds::Page(0), false),
            Close(false),
            Settle,
            Settle,
            LookEnds(0, false),
            Rename(2, 1, false, true),
        ],
    ),
    (
        "a page gets a home without a record while its write runs",
        &[
            Rename(3, 0, true, true),
            ListingEnds,
            AnyEnds(143),
            ListingEnds,
            DeletePage(1),
            LookEnds(2, false),
            Rename(0, 1, false, true),
            ListingEnds,
            LookEnds(1, true),
            AnyEnds(2),
            Wait(70),
            LookEnds(0, true),
            Remove(3, false),
            Wait(6),
            Rename(0, 3, true, true),
            ListingEnds,
            Remove(3, true),
            Rename(3, 3, true, false),
            DeletePage(1),
            Rename(0, 2, true, true),
            Rename(0, 2, true, true),
            Wait(2),
            Rename(2, 0, true, true),
            Settle,
        ],
    ),
];

const COPY_OF_A_DELETED_PAGE_IS_REPLACED: &[Step] = &[
    AnyEnds(15),
    Rename(2, 1, true, true),
    Write(3, Holds::Page(0), true),
    Settle,
    DeletePage(0),
    Rename(1, 3, false, true),
];

const TOUCHED_PLACEHOLDER_IS_RENAMED: &[Step] = &[
    Hide(2, Hidden::Placeholder, true),
    ListingEnds,
    Write(1, Holds::NoPage, true),
    Settle,
    Wait(70),
    Rename(2, 1, true, true),
];

const OLD_DAMAGED_TEXT_IS_BACK: &[Step] = &[
    Write(3, Holds::Damaged(1), true),
    Write(2, Holds::Page(1), true),
    Settle,
    Rename(3, 2, true, true),
    Settle,
];

// Examples, not PBTs: they stand in ORDERS too, where a red before them hides
// them.
#[test]
fn a_page_that_a_copy_brought_back_is_told_when_another_page_has_its_path() {
    a_page_goes_when_its_last_file_went(COPY_OF_A_DELETED_PAGE_IS_REPLACED);
}

#[test]
fn a_touched_placeholder_that_went_holds_no_line() {
    let mut vault = Vault::new();
    for step in TOUCHED_PLACEHOLDER_IS_RENAMED {
        vault.step(*step);
    }
    vault.each_lost_page_goes();
    assert!(vault.ended_by_job > 0, "{}", vault.hand.table());
}

#[test]
fn the_net_rests_beside_an_old_damaged_text_at_its_path() {
    a_page_goes_when_its_last_file_went(OLD_DAMAGED_TEXT_IS_BACK);
}

// Example, not a PBT: the random orders reach this one too rarely.
#[test]
fn a_placeholder_that_a_job_finds_gone_holds_no_line() {
    let mut vault = Vault::new();
    for step in PLACEHOLDER_IS_RENAMED {
        vault.step(*step);
    }
    vault.each_lost_page_goes();
    assert_eq!(vault.ended_by_job, 1, "{}", vault.hand.table());
}

// Example, not a PBT: the random orders reach this one too rarely.
#[test]
fn the_net_rests_when_the_file_of_a_refused_text_went() {
    let steps = [Write(0, Holds::NoPage, false), Settle, Remove(0, false)];
    a_page_goes_when_its_last_file_went(&steps);
}

// Example, not a PBT: it stands in ORDERS too, where a red before it hides it.
#[test]
fn a_job_hears_of_the_first_record_of_a_file_with_its_line() {
    let name = "a look read the file before the one that the listing found";
    let (_, steps) = (ORDERS.iter())
        .find(|(what, _)| *what == name)
        .expect("an order with this name");
    a_page_goes_when_its_last_file_went(steps);
}

// Example, not a PBT: the filter of the fault of its rule.
#[test]
fn a_placeholder_after_a_start_holds_the_lines_of_its_record() {
    let mut vault = Vault::new();
    for step in [Hide(0, Hidden::Placeholder, false), Restart, Settle] {
        vault.step(step);
    }
    let holder = Holder::OnDisk(path_of(0));
    let lines = vault.hand.sync.named_in.get(&holder);
    assert_eq!(
        lines,
        Some(&Words.ids_in(&text(1).text)),
        "{}",
        vault.hand.table()
    );
    vault.each_lost_page_goes();
}

thread_local! {
    /// The panic of the case that runs, with its place.
    static RED: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The panic of the run, which does not stop the test.
fn red_of(run: impl FnOnce()) -> Option<String> {
    RED.set(Some(String::new()));
    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
    let why = RED.take().expect("set above");
    done.is_err().then_some(why)
}

/// The place, the first line and the two sides of a panic, without the table.
fn in_short(why: &str) -> String {
    let sides = |line: &&str| {
        ["left: ", "right: "]
            .iter()
            .any(|s| line.trim_start().starts_with(s))
    };
    let lines = why.lines().take(2).chain(why.lines().skip(2).filter(sides));
    let lines = lines.map(|line| line.chars().take(400).collect::<String>());
    lines.collect::<Vec<_>>().join("\n    ")
}

#[test]
fn a_page_goes_only_when_no_file_of_it_is_left() {
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let caught = RED.with_borrow_mut(|red| red.as_mut().map(|red| *red = info.to_string()));
        if caught.is_none() {
            before(info);
        }
    }));
    let mut reds: Vec<String> = Vec::new();
    let mut red = |name: &str, why: Option<String>| {
        if let Some(why) = why {
            println!("RED {name}\n{why}");
            reds.push(format!("{name}\n    {}", in_short(&why)));
        }
    };
    let mut waits = 0;
    for (what, steps) in ORDERS {
        println!("{what}");
        let mut run = || waits += a_page_goes_when_its_last_file_went(steps);
        red(what, red_of(&mut run));
    }
    let name = "pages that wait for the text at their old path";
    red(name, red_of(|| assert_eq!(waits, 2)));
    // The text at the old path lost the id of the page, so the only file that
    // names the page gets it. A damaged text can still be the page.
    let ways = [(Holds::NoPage, true), (Holds::Damaged(1), false)];
    for (at_old_path, gets_page) in ways {
        let run = || {
            let mut vault = Vault::new();
            for step in [
                Rename(2, 1, false, false),
                Settle,
                Write(2, at_old_path, false),
            ] {
                vault.step(step);
            }
            vault.each_lost_page_goes();
            let copy = &vault.hand.sync.records[&path_of(1)];
            assert_eq!(copy.page, page_of(1), "{at_old_path:?}");
            assert_eq!(!copy.only_refused(), gets_page, "{at_old_path:?}");
        };
        red(&format!("{at_old_path:?} at the old path"), red_of(run));
    }
    let closed = || {
        let mut vault = Vault::new();
        for step in [Close(true), Rename(2, 0, false, false), Settle] {
            vault.step(step);
        }
        let waits = &vault.hand.sync.records[&path_of(0)].waits;
        assert!(
            waits
                .iter()
                .any(|wait| wait.held == crate::record::Held::Silent),
            "{waits:?}"
        );
        vault.each_lost_page_goes();
    };
    let name = "a file with the page of one in a closed folder waits until it opens";
    red(name, red_of(closed));
    let seed = crate::moves::property::seed();
    println!("RANDOM_SEED={seed}");
    let config = Config {
        rng_seed: RngSeed::Fixed(seed),
        ..Config::default()
    };
    let cases = config.cases;
    let mut runner = TestRunner::new(config);
    let drawn_steps = prop::collection::vec(step(), 0..25);
    let mut drawn = 0;
    // A loop makes each smaller case slow, and a test that is stopped tells
    // nothing.
    let now = std::time::Instant::now;
    let end = now() + std::time::Duration::from_secs(30);
    for n in 1..=cases {
        let mut tree = drawn_steps.new_tree(&mut runner).expect("no filter");
        let mut smallest = tree.current();
        let first = red_of(|| drawn += a_page_goes_when_its_last_file_went(&smallest));
        let Some(mut why) = first else {
            continue;
        };
        let end = end.min(now() + std::time::Duration::from_secs(5));
        let mut goes_on = tree.simplify();
        while goes_on && now() < end {
            let steps = tree.current();
            goes_on = match red_of(|| _ = a_page_goes_when_its_last_file_went(&steps)) {
                Some(of_smaller) => {
                    (smallest, why) = (steps, of_smaller);
                    tree.simplify()
                }
                None => tree.complicate(),
            };
        }
        red(&format!("random case {n}: {smallest:?}"), Some(why));
    }
    println!("{cases} random cases, {drawn} drawn pages wait for the text at their old path");
    assert!(reds.is_empty(), "{} red:\n{}", reds.len(), reds.join("\n"));
}

// Fixed orders of the property above: Holon deletes a page that has no file any
// more, and later the user writes a new file with its id.
#[test]
fn a_deleted_page_comes_back_with_a_new_file_and_not_with_one_that_stayed() {
    let another_took_its_file = [
        Rename(2, 0, false, false),
        Settle,
        Wait(1),
        Remove(0, false),
        Wait(1),
        DeletePage(0),
        Settle,
    ];
    let its_record_ended = [
        Settle,
        Remove(0, true),
        Settle,
        Wait(2),
        RecordEnds,
        DeletePage(0),
        Settle,
    ];
    let mut wrong = Vec::new();
    for steps in [&another_took_its_file[..], &its_record_ended[..]] {
        let run = std::panic::catch_unwind(|| {
            let mut vault = Vault::new();
            for step in steps {
                vault.step(*step);
            }
            assert!(!vault.no_file.contains_key(&page_of(0)), "its row ended");
            vault.step(Write(1, Holds::Page(0), false));
            vault.each_lost_page_goes();
            assert_eq!(vault.came_back, 1);
        });
        if run.is_err() {
            wrong.push(steps);
        }
    }
    assert!(wrong.is_empty(), "{} of 2: {wrong:#?}", wrong.len());

    let stayed = std::panic::catch_unwind(|| {
        let mut vault = Vault::new();
        vault.step(Settle);
        vault.step(DeletePage(0));
        vault.taken(&page_of(0), &text(99), None);
    });
    let why = stayed.expect_err("its file was there all the time");
    let why = why.downcast_ref::<String>().expect("a message");
    assert!(why.contains("comes back as a new page"), "{why}");
}

// Fixed orders of the property above: after a start the file of page 1 shows a
// text that names no page, and then the page of another file.
#[test]
fn a_page_whose_file_showed_no_page_before_another_one_gets_its_copy_or_goes() {
    let copy = Write(1, Holds::Page(1), false);
    let mut wrong = Vec::new();
    for shows in [Holds::Damaged(0), Holds::NoPage] {
        for beside in [Some(copy), None] {
            let run = std::panic::catch_unwind(|| {
                let mut vault = Vault::new();
                vault.step(Write(2, shows, false));
                if let Some(step) = beside {
                    vault.step(step);
                }
                for step in [Restart, Settle, Write(2, Holds::Page(0), false)] {
                    vault.step(step);
                }
                vault.each_lost_page_goes();
            });
            if run.is_err() {
                wrong.push((shows, beside));
            }
        }
    }
    assert!(wrong.is_empty(), "{} of 4: {wrong:?}", wrong.len());
}

// Fixed orders of the property above: the take-in that gives page 0 its new
// file hangs, and the one of the page at its old path starts beside it, with
// the record from before, and ends last.
#[test]
fn a_page_with_a_new_file_is_not_told_as_replaced_at_its_old_one() {
    let the_other_page_comes_later = [
        Close(true),
        Write(0, Holds::Page(1), false),
        ListingEnds,
        Write(1, Holds::Page(0), true),
        Settle,
        Rename(2, 3, false, false),
        LookEnds(0, false),
        Rename(1, 0, true, true),
        LookEnds(0, false),
        Wait(70),
        Rename(3, 1, false, false),
    ];
    let two_pages_change_their_files = [
        Write(0, Holds::Page(1), false),
        Write(1, Holds::Page(0), false),
        Rename(1, 2, false, false),
        LookEnds(2, false),
        ListingEnds,
        Wait(70),
    ];
    let orders = [
        (&the_other_page_comes_later[..], "f0.org"),
        (&two_pages_change_their_files[..], "d/f2.org"),
    ];
    let page = page_of(0);
    let mut wrong = Vec::new();
    for (steps, home) in orders {
        let run = std::panic::catch_unwind(|| {
            let mut vault = Vault::new();
            for step in steps {
                vault.step(*step);
            }
            vault.each_lost_page_goes();
            assert_eq!(vault.hand.sync.home_of(page.as_str()), Some(home.into()));
            assert!(!vault.hand.sync.no_file.contains_key(&page));
            assert!(!vault.no_file.contains_key(&page), "the save has no row");
        });
        if run.is_err() {
            wrong.push(home);
        }
    }
    assert!(wrong.is_empty(), "{} of 2: {wrong:?}", wrong.len());
}

// Fixed orders of the property above, with a deletion in Holon: `back`: an edit
// in the file brings the page back.
#[test]
fn a_file_that_gets_another_name_beside_the_deletion_of_its_page_keeps_its_record() {
    let edit = Write(0, Holds::Page(0), true);
    let mut wrong = Vec::new();
    let mut edits_taken_in = 0;
    for back in [false, true] {
        for deleted_first in [false, true] {
            for (told_from, told_to) in [(true, true), (true, false), (false, true), (false, false)]
            {
                for between in [
                    &[][..],
                    &[AnyEnds(0)],
                    &[Settle],
                    &[Settle, Wait(2), Settle],
                ] {
                    let rename = Rename(0, 3, told_from, told_to);
                    let (first, second) = match deleted_first {
                        true => (DeletePage(0), rename),
                        false => (rename, DeletePage(0)),
                    };
                    let before: Vec<Step> = [Settle]
                        .into_iter()
                        .chain(back.then_some(edit))
                        .chain([first])
                        .chain(between.iter().copied())
                        .collect();
                    let run = std::panic::catch_unwind(|| {
                        let mut vault = Vault::new();
                        for step in &before {
                            vault.step(*step);
                        }
                        // A deletion takes only an edit that was taken in. A
                        // file with a new name waits for a listing first
                        // (RENAMEWAIT1987).
                        let taken_in = back && !deleted_first && vault.is_synced(3);
                        let back = back && !taken_in;
                        vault.step(second);
                        vault.step(Settle);
                        vault.each_lost_page_goes();
                        // A removal that ran before the rename took the file.
                        if !(deleted_first && between.contains(&Settle)) {
                            assert_eq!(vault.came_back, usize::from(back));
                            assert_eq!(vault.disk.contains_key(&3), back);
                        }
                        assert_eq!(vault.hand.sync.not_at_rest(), None);
                        taken_in
                    });
                    match run {
                        Ok(taken_in) => edits_taken_in += usize::from(taken_in),
                        Err(_) => wrong.push([before, vec![second, Settle]].concat()),
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} of 64: {:#?}", wrong.len(), wrong);
    // The event of the edit asks for the listing, also when none tells the
    // new name.
    assert_eq!(edits_taken_in, 4);
}

// Example, not a PBT: one start with one look that hangs. `effects_started`
// holds the rule for the drawn steps.
#[test]
fn a_file_waits_for_the_first_looks_and_not_for_one_that_hangs() {
    let mut vault = before_the_proof();
    let new = Write(1, Holds::NoPage, true);
    let again = |file, page| Write(file, Holds::Page(page), false);
    for step in [new, Settle, again(0, 0), again(2, 1), Restart, ListingEnds] {
        vault.step(step);
    }
    vault.step(LookEnds(0, false));
    vault.step(LookEnds(2, false));
    vault.step(Wait(3));
    let take_ins = |vault: &Vault| {
        let of = |w: &Work| matches!(w, Work::Job(Job::TakeIn(_)));
        vault.hand.open.iter().filter(|e| of(&e.work)).count()
    };
    assert_eq!(take_ins(&vault), 0, "{}", vault.hand.table());
    // The listing asked for a second look at the two.
    vault.step(LookEnds(0, false));
    vault.step(LookEnds(2, false));
    assert_eq!(take_ins(&vault), 0, "{}", vault.hand.table());
    // The look hangs after 10 s; a take-in that hangs too lets the next start.
    vault.step(Wait(9));
    assert_eq!(take_ins(&vault), 1, "{}", vault.hand.table());
    let first = u8::from(
        vault
            .first(|w| *w == Work::Job(Job::TakeIn(path_of(0))))
            .is_none(),
    ) * 2;
    vault.step(TakeInEnds(first));
    vault.step(TakeInEnds(2 - first));
}

/// A vault in which the file of page 0 went, before the listing that proves it.
fn before_the_proof() -> Vault {
    let mut vault = Vault::new();
    for step in [Settle, Wait(6), Settle] {
        vault.step(step);
    }
    assert_eq!(vault.hand.sync.not_at_rest(), None);
    vault
}

// Example, not a PBT: the moments between a loss and its end are the whole
// input.
#[test]
fn the_core_rests_after_the_page_that_lost_its_file_went() {
    let mut vault = before_the_proof();
    vault.step(Remove(0, true));
    vault.step(Settle);
    assert!(!vault.hand.sync.at_rest(), "no listing began");
    vault.step(Wait(2));
    assert!(!vault.hand.sync.at_rest(), "the listing runs");
    vault.step(RecordEnds);
    assert!(!vault.no_file.is_empty(), "the page still has to go");
    assert!(!vault.hand.sync.at_rest(), "the page still has to go");
    vault.step(Settle);
    assert_eq!(vault.hand.started(PAGE_LOST), 2);
    assert_eq!(vault.hand.sync.not_at_rest(), None);
    assert_eq!(vault.hand.sync.notices(), Vec::new());
}

/// The start after a stop between the end of the record and the end of the
/// page.
fn a_page_still_has_to_go(meanwhile: &[Step]) -> Vault {
    let mut vault = before_the_proof();
    for step in [Remove(0, true), Settle, Wait(2), RecordEnds] {
        vault.step(step);
    }
    assert_eq!(vault.no_file.len(), 1);
    for step in meanwhile {
        vault.step(*step);
    }
    vault.step(Restart);
    vault
}

// All cases, not drawn ones: the two orders of the two jobs. A take-in that
// fails gives the page its chance to go first.
#[test]
fn a_page_goes_after_the_take_in_of_a_file_that_shows_a_moved_line_again() {
    for fails in [0, 5] {
        let mut vault = before_the_proof();
        for step in [Remove(0, true), Settle, Wait(2), RecordEnds] {
            vault.step(step);
        }
        let line = LineId::parse("block:line-1").expect("an id");
        let other = vault.saved.get_mut(&path_of(2)).expect("a page");
        other.lines.insert(line, LineMark::Copy);
        vault.step(Restart);
        let take_in = Work::Job(Job::TakeIn(path_of(2)));
        for _ in 0..fails {
            vault.settle_but(Some(take_in.clone()));
            if vault.first(|w| *w == take_in).is_some() {
                let end = JobEnd {
                    failed: Some(Reason("the disk is slow".into())),
                    ..JobEnd::default()
                };
                vault.hand.end(TAKE_IN, End::Job(Box::new(end)));
            }
            vault.settle_but(Some(take_in.clone()));
            let table = vault.hand.table();
            assert_eq!(vault.hand.started(PAGE_LOST), 0, "{fails}\n{table}");
            vault.wait(1);
        }
        let failed = vault.hand.started(TAKE_IN);
        assert_eq!(failed > 0, fails > 0, "{}", vault.hand.table());
        for _ in 0..60 {
            vault.settle();
            vault.wait(1);
        }
        vault.settle();
        let table = vault.hand.table();
        // The mark ends with one take-in, and nothing starts it again.
        let last = vault.hand.started(TAKE_IN) - failed;
        assert!(last <= 1 && failed + last > 0, "{fails}: {last}\n{table}");
        assert_eq!(vault.hand.started(PAGE_LOST), 1, "{fails}\n{table}");
        assert_eq!(vault.hand.sync.not_at_rest(), None, "{table}");
    }
}

// All cases, not drawn ones: what the net waits for after a start.
#[test]
fn a_page_that_still_has_to_go_waits_for_a_listing_after_the_start() {
    let mut vault = a_page_still_has_to_go(&[]);
    vault.step(Settle);
    assert_eq!(vault.hand.started(PAGE_LOST), 0);
    assert!(!vault.hand.sync.at_rest(), "no listing proves it yet");
    vault.step(Wait(2));
    vault.step(Settle);
    assert_eq!(vault.hand.started(PAGE_LOST), 1);
    assert_eq!(vault.hand.sync.not_at_rest(), None);

    for (what, told) in [
        (Close(true), What::CannotRead(no())),
        (Write(0, Holds::Page(1), false), going_of(0)),
        (Write(3, Holds::Damaged(0), false), going_of(0)),
        (Write(0, Holds::Damaged(1), false), going_of(0)),
    ] {
        let goes = what == Write(0, Holds::Page(1), false);
        let mut vault = a_page_still_has_to_go(&[what]);
        for _ in 0..10 {
            vault.step(Settle);
            vault.step(Wait(6));
        }
        vault.step(Settle);
        let started = vault.hand.started(PAGE_LOST);
        assert_eq!(started, usize::from(goes), "{what:?}");
        let notices = vault.hand.sync.notices();
        assert_eq!(notices.iter().any(|n| n.what == told), !goes, "{what:?}");
        let row = vault.no_file.get(&page_of(0));
        assert_eq!(row.is_none(), goes, "{what:?}");
        let moves = row.and_then(|row| vault.hand.sync.page_moves(row));
        assert_eq!(moves, None, "{what:?}");
    }
}

fn going_of(file: u8) -> What {
    What::NoFile(WhyNoFile::Going { at: path_of(file) })
}

// All cases, not drawn ones: why a page stays without a file.
#[test]
fn a_page_without_a_file_is_read_once_for_each_change_until_the_store_lost_it() {
    let file = file();
    for why in [
        WhyNoFile::GoneWithNews,
        WhyNoFile::Replaced {
            by: page_of(1),
            at: file.clone(),
        },
    ] {
        let state = TextHash::of("seen");
        let mut hand = Hand::start(Loaded {
            no_file: vec![NoFile {
                page: page(),
                why: why.clone(),
                base: Base::None,
                base_file: file.clone(),
                store: None,
                lines: Default::default(),
                state: Some(state),
            }],
            ..Loaded::default()
        });
        let end = |ends: bool| {
            move |_: &Hand, work: &Work, _: u64| {
                Some(match work {
                    Work::Scan { .. } => listing(&[]),
                    Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(9))),
                    Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                    Work::Job(Job::PageLost(page)) => {
                        let ended = ends.then(|| RecordChange::EndNoFile(page.clone()));
                        End::Job(Box::new(JobEnd {
                            after: Some(After {
                                changes: Vec::from_iter(ended),
                                ..After::default()
                            }),
                            ..JobEnd::default()
                        }))
                    }
                    Work::Job(Job::WriteOut(page)) if ends => End::Job(Box::new(JobEnd {
                        page_seen: Some(crate::job::PageSeen {
                            page: page.clone(),
                            absent: true,
                            damaged: None,
                        }),
                        after: Some(After::default()),
                        ..JobEnd::default()
                    })),
                    _ => panic!("{work:?} runs"),
                })
            }
        };
        for (no, until) in [(1, 60), (2, 120)] {
            goes_on(&mut hand, until - 30, end(false));
            hand.event(page_changed(no));
            goes_on(&mut hand, until, end(false));
            let started = hand.started(PAGE_LOST);
            assert_eq!(started, 1 + usize::try_from(no).expect("small"));
            assert_eq!(hand.sync.not_at_rest(), None);
        }
        let question = Question {
            asked: Asked::Page(page()),
            choices: vec![
                crate::notice::Choice::AcceptRemoval,
                crate::notice::Choice::RewriteFromStore,
            ],
            saw: crate::notice::Versions {
                file: None,
                page: Some(state),
            },
        };
        let told = Notice {
            about: crate::notice::About::Page(page()),
            what: What::NoFile(why.clone()),
            question: Some(question),
        };
        assert_eq!(hand.sync.notices(), [told]);
        // A job that fails starts again, also the one that found the path free
        // and then could not read it. No look is owed at a file of that name.
        hand.event(page_changed(3));
        goes_on(&mut hand, 121, |_, work, _| {
            assert!(matches!(work, Work::Job(Job::PageLost(_))), "{work:?} runs");
            let replaced = matches!(why, WhyNoFile::Replaced { .. });
            Some(End::Job(Box::new(JobEnd {
                path: replaced.then(|| file.clone()),
                seen: replaced.then(|| DiskSeen::Unreadable(no())),
                failed: (!replaced).then(no),
                after: replaced.then(After::default),
                ..JobEnd::default()
            })))
        });
        let mut told = hand.sync.notices();
        told.retain(|n| matches!(n.about, crate::notice::About::File(_)));
        assert!(told.is_empty(), "{why:?}: {told:?}");
        let waits = hand.sync.not_at_rest().unwrap_or_default();
        assert!(
            waits.starts_with("nothing is decided yet"),
            "{why:?}: {waits:?}"
        );
        hand.event(page_changed(4));
        goes_on(&mut hand, 180, end(true));
        assert_eq!(hand.sync.notices(), Vec::new());
        assert_eq!(hand.sync.not_at_rest(), None);
    }
}

// Example, not a PBT: how often the disk is listed while the folder is closed
// has no other input than the time. UNREADABLE60-1987: "a page goes beside a
// place that cannot be read only after 60 s", "Same 60 s for the closed
// folder".
#[test]
fn a_folder_that_cannot_be_listed_is_told_and_brings_no_listing_each_5_seconds() {
    let mut vault = before_the_proof();
    vault.step(Close(true));
    vault.step(Remove(0, true));
    vault.step(Settle);
    for _ in 0..9 {
        vault.step(Wait(6));
        vault.step(Settle);
    }
    assert_eq!(vault.hand.started(PROVE_SCAN), 1);
    assert_eq!(vault.hand.started(PAGE_LOST), 0);
    let told = |vault: &Vault| {
        let folder = FileKey::parse(FOLDER).expect("a path");
        let about = crate::notice::About::File(folder);
        let notices = vault.hand.sync.notices();
        notices
            .iter()
            .any(|n| n.about == about && n.what == What::CannotRead(no()))
    };
    assert!(told(&vault));
    for _ in 0..11 {
        vault.step(Wait(6));
        vault.step(Settle);
    }
    assert_eq!(vault.hand.started(PROVE_SCAN), 1);
    assert!(vault.hand.started(PAGE_LOST) > 0);
    vault.each_lost_page_goes();
    assert!(!told(&vault));
}

// Example, not a PBT: the only input is the time.
#[test]
fn a_copy_beside_a_file_that_went_is_told_when_no_listing_proves_it() {
    let mut vault = Vault::new();
    for step in [
        Settle,
        Write(1, Holds::Page(0), true),
        Settle,
        SecondFile(1),
    ] {
        vault.step(step);
    }
    let told = [(path_of(1), path_of(0))];
    assert_eq!(vault.copies_told(), told);
    for step in [Close(true), Remove(0, true), Settle] {
        vault.step(step);
    }
    for _ in 0..4 {
        assert_eq!(vault.copies_told(), []);
        vault.step(Wait(1));
        vault.step(Settle);
    }
    vault.step(Wait(1));
    assert_eq!(vault.copies_told(), told, "{}", vault.hand.table());
    vault.step(Close(false));
    vault.each_lost_page_goes();
    assert_eq!(vault.copies_told(), []);
}

// Example, not a PBT: a placeholder has two states, read before or not.
#[test]
fn a_placeholder_is_told_while_it_stands() {
    let mut vault = before_the_proof();
    vault.step(Hide(0, Hidden::Placeholder, true));
    vault.step(Settle);
    for _ in 0..3 {
        vault.step(Wait(6));
        vault.step(Settle);
    }
    let told = |vault: &Vault| {
        let notices = vault.hand.sync.notices();
        notices.iter().any(|n| n.what == What::NotOnThisDisk)
    };
    assert!(told(&vault));
    assert_eq!(vault.hand.started(PROVE_SCAN), 1);
    assert_eq!(vault.hand.sync.not_at_rest(), None);
    vault.each_lost_page_goes();
    assert!(!told(&vault));
}

// Example, not a PBT: the late end is the whole input.
#[test]
fn a_listing_that_ends_after_its_time_limit_proves_nothing() {
    let mut vault = before_the_proof();
    vault.step(Remove(0, true));
    vault.step(Settle);
    vault.step(Wait(70));
    let hung = vault.first(|w| matches!(w, Work::Scan { known: Some(_), .. }));
    vault.ends(hung.expect("the listing hangs"), false);
    assert!(vault.hand.sync.token(PROOF, VAULT).is_none());
}

// Example, not a PBT: one file whose read hangs is the whole input.
/// No event told of the file. "A file whose read hung and that a notice names
/// must not hold each later listing for 60 s again" (order of the lead for part
/// 3 of C1).
#[test]
fn a_file_whose_read_hangs_holds_one_listing() {
    let mut vault = before_the_proof();
    vault.step(Remove(0, true));
    vault.step(Settle);
    vault.step(Wait(2));
    let of_proof = |w: &Work| matches!(w, Work::Scan { known: Some(_), .. });
    vault.first(of_proof).expect("the listing runs");
    vault.step(Write(2, Holds::Page(2), false));
    // The listing hangs in its read of this file.
    vault.step(Wait(61));
    let names = vault.first(|w| matches!(w, Work::Scan { known: None, .. }));
    vault.ends(names.expect("a listing of names runs"), false);
    let look = Work::Look(path_of(2));
    vault
        .first(|w| *w == look)
        .expect("a look at the file runs");
    vault.step(Wait(16));
    let last = (vault.hand.open.iter().rev()).find_map(|e| match &e.work {
        Work::Scan {
            known: Some(known), ..
        } => Some(known.get(&path_of(2)).cloned()),
        _ => None,
    });
    assert_eq!(vault.hand.started(PROVE_SCAN), 2);
    assert_eq!(last.expect("the next listing runs"), Some(None));
}

// Example, not a PBT: the one row is the whole input.
#[test]
fn a_page_that_stays_without_a_file_gets_none() {
    for stays in [true, false] {
        let mut hand = Hand::start(Loaded {
            no_file: Vec::from_iter(stays.then(|| NoFile {
                page: page(),
                why: crate::record::WhyNoFile::GoneWithNews,
                base: Base::None,
                base_file: file(),
                store: None,
                lines: Default::default(),
                state: None,
            })),
            ..Loaded::default()
        });
        hand.end(SCAN, listing(&[]));
        hand.event(page_changed(1));
        assert_eq!(hand.started(WRITE_OUT), usize::from(!stays));
        if stays {
            assert!(
                !hand
                    .sync
                    .not_at_rest()
                    .is_some_and(|w| w.contains("no file yet"))
            );
        }
    }
}

// Example, not a PBT: news in a slot or none is the whole input.
#[test]
fn a_page_stays_while_a_text_of_it_waits_in_a_slot() {
    for news in [true, false] {
        let on_disk = shown("A", 1);
        let slot = slot_row("s", 0);
        let mut hand = Hand::start(Loaded {
            files: vec![record(&on_disk)],
            slots: vec![slot.clone()],
            ..Loaded::default()
        });
        let mut lost = false;
        for _ in 0..200 {
            let Some(i) = (0..hand.open.len()).find(|i| {
                !matches!(
                    hand.open[*i].work,
                    Work::Job(Job::TakeSlot(_) | Job::PageLost(_))
                )
            }) else {
                hand.clock += 1;
                hand.event(Event::Due);
                lost |= hand.started(PAGE_LOST) > 0;
                // A job of the slot holds the pool, so it fails.
                if let Some(i) =
                    (hand.open.iter()).position(|e| matches!(e.work, Work::Job(Job::TakeSlot(_))))
                {
                    let id = hand.open.remove(i).id;
                    let failed = JobEnd {
                        failed: Some(no()),
                        ..JobEnd::default()
                    };
                    hand.event(Event::Ended(id, Ended(End::Job(Box::new(failed)))));
                }
                continue;
            };
            let effect = hand.open.remove(i);
            let end = match &effect.work {
                Work::Scan { .. } => listing(&[]),
                Work::Look(_) => sees_page(gone()),
                Work::LookSlot { text: false, .. } => End::LookSlot(SlotSeen::Stamp(if news {
                    shown("N", 9).stamp
                } else {
                    slot.decided.0
                })),
                Work::LookSlot { text: true, .. } => End::SlotText(DiskSeen::Text(shown("N", 9))),
                Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(0))),
                Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                _ => End::Job(Box::new(JobEnd {
                    seen: Some(gone()),
                    after: Some(After::default()),
                    ..JobEnd::default()
                })),
            };
            hand.event(Event::Ended(effect.id, Ended(end)));
        }
        assert_eq!(lost, !news, "{}", hand.table());
    }
}

// All cases, not drawn ones: a job that decides nothing, before and after the
// record of the file ended.
#[test]
fn a_job_that_decides_nothing_about_a_lost_page_starts_again_less_and_less() {
    for record_ended in [false, true] {
        let mut vault = before_the_proof();
        vault.step(Remove(0, true));
        vault.step(Settle);
        if record_ended {
            vault.step(Wait(2));
            vault.step(RecordEnds);
        }
        let before = vault.hand.started(PAGE_LOST);
        for _ in 0..20 {
            vault.step(Wait(1));
            while let Some(effect) = vault.hand.open.first() {
                if matches!(effect.work, Work::Job(Job::PageLost(_))) {
                    let end = End::Job(Box::new(JobEnd {
                        seen: Some(gone()),
                        after: Some(After::default()),
                        ..JobEnd::default()
                    }));
                    vault.hand.end(PAGE_LOST, end);
                    vault.effects_started();
                } else {
                    vault.ends(0, false);
                }
            }
            assert!(!vault.hand.sync.at_rest(), "{record_ended}");
        }
        let started = vault.hand.started(PAGE_LOST) - before;
        assert!((2..=3).contains(&started), "{record_ended}: {started} jobs");

        // Another file can be the file of the page, so no job starts again.
        for step in [Write(1, Holds::Damaged(0), true), Settle, Wait(6), Settle] {
            vault.step(step);
        }
        let moves = vault.hand.sync.not_at_rest();
        assert_eq!(moves, None, "{record_ended}\n{}", vault.hand.table());
    }
}

/// What holds back the job of a page that lost its file.
#[derive(Debug, Clone, Copy, PartialEq)]
enum HoldsBack {
    ClosedFolder,
    Placeholder,
    OtherFile,
    TextAtPath,
    Slot,
    DamagedPage,
}

/// How the take-in of the text in the slot ends.
#[derive(Clone, Copy, PartialEq)]
enum InSlot {
    Damaged,
    Undecided,
    Taken,
}

// All cases, not drawn ones: each reason to wait in `loss_waits`, before and
// after the record of the file ended. A closed folder and a placeholder hold
// the page of another file for 60 s (UNREADABLE60-1987).
#[test]
fn each_wait_of_a_page_that_lost_its_file_is_told_with_its_cause() {
    use HoldsBack::*;

    use crate::notice::About;
    let other = FileKey::parse("b.org").expect("a path");
    let line = LineId::parse("block:l").expect("an id");
    let text = shown("N", 9);
    let no_page = refused(&text, None);
    let refusal = no_page.refusal.clone().expect("a refused text").cause;
    for (why, about, what) in [
        (
            ClosedFolder,
            About::File(FileKey::parse(FOLDER).expect("a path")),
            What::CannotRead(no()),
        ),
        (Placeholder, About::File(other.clone()), What::NotOnThisDisk),
        (
            OtherFile,
            About::File(other.clone()),
            What::Refused(refusal.clone()),
        ),
        (TextAtPath, About::File(file()), What::Refused(refusal)),
        (
            DamagedPage,
            About::Line(line.clone()),
            What::CannotRead(no()),
        ),
        (
            Slot,
            About::Page(page()),
            What::TextWaitsInSlot(SlotName("s".into())),
        ),
    ] {
        for record_ended in [false, true] {
            // Only the path of a file without a record can hold another text.
            if why == TextAtPath && !record_ended {
                continue;
            }
            let base = record(&shown("A", 1)).base;
            let row = NoFile {
                page: page(),
                why: WhyNoFile::Going { at: file() },
                base,
                base_file: file(),
                store: None,
                lines: Default::default(),
                state: None,
            };
            let beside = matches!(why, ClosedFolder | Placeholder);
            let mut hand = Hand::start(Loaded {
                files: Vec::from_iter(
                    [
                        (!record_ended).then(|| record(&shown("A", 1))),
                        beside.then(kept),
                    ]
                    .into_iter()
                    .flatten(),
                ),
                no_file: Vec::from_iter(record_ended.then_some(row)),
                slots: Vec::from_iter((why == Slot).then(|| slot_row("s", 0))),
                ..Loaded::default()
            });
            let there = match why {
                Placeholder | OtherFile => Some(other.clone()),
                TextAtPath => Some(file()),
                _ => None,
            };
            let names = match why {
                OtherFile => Names::Damaged(BTreeSet::from([page()])),
                _ => Names::Page(None),
            };
            let is_there = |file: &FileKey| why != Placeholder && there.as_ref() == Some(file);
            let damaged = || {
                End::Job(Box::new(JobEnd {
                    seen: Some(gone()),
                    page_seen: Some(crate::job::PageSeen {
                        page: page(),
                        absent: false,
                        damaged: Some((line.clone(), no())),
                    }),
                    after: Some(After::default()),
                    ..JobEnd::default()
                }))
            };
            let slot = std::cell::Cell::new(InSlot::Damaged);
            let end = |hand: &Hand, work: &Work, _: u64| {
                if let Some(end) = end_at_kept(work) {
                    return Some(end);
                }
                let scan = |listing| match beside {
                    true => beside_kept(End::Scan(Ok(listing))),
                    false => End::Scan(Ok(listing)),
                };
                Some(match work {
                    Work::Scan { .. } => scan(Listing {
                        files: Vec::from_iter(there.as_ref().map(|file| Listed {
                            file: file.clone(),
                            stamp: text.stamp,
                            kind: if why == Placeholder {
                                ListedKind::Placeholder
                            } else {
                                ListedKind::Page
                            },
                        })),
                        still: true,
                        unreadable: Vec::from_iter((why == ClosedFolder).then(|| {
                            UnreadableFolder {
                                folder: FOLDER.into(),
                                reason: no(),
                            }
                        })),
                        ..Listing::default()
                    }),
                    Work::Look(file) if is_there(file) => {
                        looked(DiskSeen::Text(text.clone()), Some(names.clone()))
                    }
                    Work::Look(_) => looked(gone(), None),
                    Work::LookSlot { text: false, .. } => {
                        End::LookSlot(SlotSeen::Stamp(text.stamp))
                    }
                    Work::LookSlot { text: true, .. } => {
                        End::SlotText(DiskSeen::Text(text.clone()))
                    }
                    Work::Job(Job::TakeIn(file)) if is_there(file) => {
                        let record = FileRecord {
                            file: file.clone(),
                            page: crate::lines::page_of_file(file),
                            ..no_page.clone()
                        };
                        let End::Job(mut end) = saves(&text, record) else {
                            unreachable!("made there")
                        };
                        end.names = BTreeMap::from([(TextHash::of(&text.text), names.clone())]);
                        End::Job(end)
                    }
                    Work::Job(Job::TakeIn(_)) if why != DamagedPage => End::Job(Box::new(JobEnd {
                        seen: Some(gone()),
                        after: Some(After::default()),
                        ..JobEnd::default()
                    })),
                    Work::Job(Job::TakeIn(_)) => damaged(),
                    Work::Job(Job::TakeSlot(_)) => match slot.get() {
                        InSlot::Damaged => damaged(),
                        InSlot::Undecided => End::Job(Box::new(JobEnd {
                            after: Some(After::default()),
                            ..JobEnd::default()
                        })),
                        InSlot::Taken => End::Job(Box::new(JobEnd {
                            page_seen: Some(crate::job::PageSeen {
                                page: page(),
                                absent: false,
                                damaged: None,
                            }),
                            after: Some(After {
                                changes: vec![RecordChange::Slot(SlotRow {
                                    decided: (text.stamp, TextHash::of(&text.text)),
                                    ..slot_row("s", 0)
                                })],
                                ..After::default()
                            }),
                            ..JobEnd::default()
                        })),
                    },
                    // The page left the store, and the net does not know it
                    // yet.
                    Work::Job(Job::WriteOut(page))
                        if slot.get() == InSlot::Taken
                            && hand.sync.no_file.is_empty()
                            && hand.sync.home_of(page.as_str()).is_none() =>
                    {
                        End::Job(Box::new(JobEnd {
                            page_seen: Some(crate::job::PageSeen {
                                page: page.clone(),
                                absent: true,
                                damaged: None,
                            }),
                            after: Some(After::default()),
                            ..JobEnd::default()
                        }))
                    }
                    Work::RemoveSlot(..) => End::RemoveSlot(SlotEnd::Removed),
                    Work::Job(Job::PageLost(_)) if why == DamagedPage => damaged(),
                    Work::Job(Job::PageLost(page)) if slot.get() == InSlot::Taken => {
                        loses(hand, page, 9)
                    }
                    Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(9))),
                    Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                    _ => panic!("{why:?}: {work:?} runs"),
                })
            };
            let case = format!("{why:?}, the record ended: {record_ended}");
            let looks = match why {
                ClosedFolder | Placeholder => [20, 35, 50],
                _ => [20, 100, 200],
            };
            for until in looks {
                goes_on(&mut hand, until, end);
                let notices = hand.sync.notices();
                let told = |about: &About, what: &What| {
                    (notices.iter()).any(|n| n.about == *about && n.what == *what)
                };
                assert!(told(&about, &what), "{case}: {notices:?}");
                let damage = told(&About::Line(line.clone()), &What::CannotRead(no()));
                assert_eq!(damage, matches!(why, DamagedPage | Slot), "{case}");
                assert_eq!(hand.sync.not_at_rest(), None, "{case}\n{}", hand.table());
                let goes = |n: &crate::notice::Notice| {
                    n.what == What::NoFile(WhyNoFile::Going { at: file() })
                };
                assert_eq!(
                    notices.iter().any(goes),
                    record_ended,
                    "{case}: {notices:?}"
                );
            }
            if why != Slot {
                continue;
            }
            // The user repairs the page.
            slot.set(InSlot::Undecided);
            hand.event(page_changed(9));
            goes_on(&mut hand, 202, end);
            assert!(hand.open.is_empty(), "{case}\n{}", hand.table());
            assert!(!hand.sync.at_rest(), "{case}: the slot can be taken in");
            slot.set(InSlot::Taken);
            goes_on(&mut hand, 400, end);
            let jobs = if record_ended { 1 } else { 2 };
            assert_eq!(hand.started(PAGE_LOST), jobs, "{case}\n{}", hand.table());
            assert_eq!(hand.sync.not_at_rest(), None, "{case}\n{}", hand.table());
            assert_eq!(hand.sync.notices(), Vec::new(), "{case}");
        }
    }
}

fn marks() -> impl Strategy<Value = BTreeMap<u8, (u8, u64)>> {
    prop::collection::btree_map(0..2u8, (0..5u8, 0..3u64), 0..3)
}

fn record_with(text: u64, marks: &BTreeMap<u8, (u8, u64)>) -> FileRecord {
    let id = |n: &u8| LineId::parse(&format!("block:l{n}")).expect("an id");
    let mark = |n: &u8, (kind, left): &(u8, u64)| match kind {
        0 => LineMark::Copy,
        1 => LineMark::ReadOnly,
        2 => LineMark::NotOut,
        kind => LineMark::Waits {
            was: (*kind == 3).then(|| {
                Box::new(crate::store_port::StoredBlock {
                    block: holon_api::block::Block::new_text(id(n), page(), "text"),
                    place: crate::store_port::Place {
                        parent: page(),
                        after: None,
                    },
                })
            }),
            left: Some(Duration::from_secs(*left)),
            with_file: false,
            original: None,
        },
    };
    FileRecord {
        lines: marks.iter().map(|(n, m)| (id(n), mark(n, m))).collect(),
        ..record(&self::text(text))
    }
}

proptest! {
    /// A wait for a page ends when the text or a mark of its file changes, and
    /// not when only time goes by.
    #[test]
    fn a_page_is_synced_anew_with_each_other_text_or_mark(
        texts in (0..2u64, 0..2u64),
        before in marks(),
        other in marks(),
        same in any::<bool>(),
        later in 0..3u64,
    ) {
        let after = if same {
            before.iter().map(|(n, (kind, _))| (*n, (*kind, later))).collect()
        } else {
            other
        };
        let kinds = |marks: &BTreeMap<u8, (u8, u64)>| -> Vec<_> {
            marks.iter().map(|(n, (kind, _))| (*n, *kind)).collect()
        };
        let equal = texts.0 == texts.1 && kinds(&before) == kinds(&after);
        let (before, after) = (record_with(texts.0, &before), record_with(texts.1, &after));
        prop_assert_eq!(before.synced() == after.synced(), equal);
    }
}
