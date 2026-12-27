//! Holon removes the file of a page that was deleted in Holon, or the user
//! moves files, so that a page gets another file.

use proptest::prelude::*;
use proptest::test_runner::TestRunner;

use super::*;
use crate::file_port::GoneProof;
use crate::record::Cause;
use crate::record::OpenWrite;
use crate::record::Owed;
use crate::record::Refusal;
use crate::record::WhyNoFile;

/// What happens next. A step that has nothing to do is left out.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Step {
    /// The first step of the job on the disk, with the save before it.
    JobLands,
    JobEnds,
    SaveEnds(bool),
    FollowEnds(bool),
    /// `false`: the write was made, but its end is not known.
    LateWriteEnds(bool),
    /// It saved its record, and then found the file of the second page.
    LateWriteLoses,
    /// The removal ends after its time limit, while another job runs.
    RemovalEnds,
    /// The job did its work, but its end is not known.
    JobEndsUnknown,
    LookEnds,
    /// The user makes a file at the path.
    NewFile,
    /// Holon makes a page whose file belongs at the path.
    NewPage,
    /// Holon makes one more page for the path.
    SecondPage,
    /// The user moves the file of one of [`paths`] over another one.
    Move(usize, usize),
    /// The look at one of [`paths`] ends.
    LookAt(usize),
    /// Holon changes the page of [`moving_pages`].
    Edit(usize),
    /// The user changes the text of one of [`paths`].
    Write(usize),
    /// A document of the store is on the disk.
    StoreSaves,
    /// A job that passed its time limit ends.
    HungJobEnds,
    /// Three seconds, so a call can reach its time limit.
    Wait,
    Crash,
}

use Step::*;

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        3 => Just(JobLands),
        4 => Just(JobEnds),
        4 => prop::bool::weighted(0.8).prop_map(SaveEnds),
        2 => any::<bool>().prop_map(FollowEnds),
        1 => any::<bool>().prop_map(LateWriteEnds),
        1 => Just(RemovalEnds),
        1 => Just(JobEndsUnknown),
        2 => Just(LookEnds),
        1 => Just(NewFile),
        1 => Just(NewPage),
        2 => Just(Wait),
        1 => Just(Crash),
    ]
}

fn step_with_moves() -> impl Strategy<Value = Step> {
    prop_oneof![
        3 => Just(JobLands),
        4 => Just(JobEnds),
        4 => prop::bool::weighted(0.7).prop_map(SaveEnds),
        1 => any::<bool>().prop_map(FollowEnds),
        1 => Just(HungJobEnds),
        1 => Just(JobEndsUnknown),
        2 => Just(LookEnds),
        2 => (0..3usize).prop_map(LookAt),
        3 => (0..3usize, 1..3usize).prop_map(|(from, by)| Move(from, (from + by) % 3)),
        2 => (0..2usize).prop_map(Edit),
        2 => (0..3usize).prop_map(Write),
        3 => Just(StoreSaves),
        2 => Just(Wait),
        1 => Just(Crash),
    ]
}

#[derive(Debug, Clone)]
struct Case {
    /// The user moves the files of two pages, and no page is deleted.
    moves: bool,
    /// The file owes rows, and the call that does them failed.
    follows: bool,
    /// The first write of the other page hangs since before the removal.
    late_write: bool,
    /// A take-in of the last text has left its mark.
    marked: bool,
    steps: Vec<Step>,
}

fn case() -> impl Strategy<Value = Case> {
    let steps = prop::collection::vec(step(), 0..14);
    (any::<bool>(), any::<bool>(), any::<bool>(), steps).prop_map(
        |(follows, late_write, marked, steps)| Case {
            moves: false,
            follows,
            late_write,
            marked,
            steps,
        },
    )
}

fn case_with_moves() -> impl Strategy<Value = Case> {
    let steps = prop::collection::vec(step_with_moves(), 0..24);
    (any::<bool>(), steps).prop_map(|(follows, steps)| Case {
        moves: true,
        follows,
        late_write: false,
        marked: false,
        steps,
    })
}

fn paths() -> [FileKey; 3] {
    ["a.org", "e.org", "z.org"].map(|path| FileKey::parse(path).expect("a path"))
}

fn moving_pages() -> [PageId; 2] {
    [page(), PageId::parse("block:e").expect("an id")]
}

/// With moves each text begins with the letter of its page.
fn page_of(text: &str) -> PageId {
    PageId::parse(&format!("block:{}", text[..1].to_lowercase())).expect("an id")
}

fn other_page() -> PageId {
    PageId::parse("block:b").expect("an id")
}

fn second_page() -> PageId {
    PageId::parse("block:d").expect("an id")
}

fn page_of_new_file() -> PageId {
    PageId::parse("block:c").expect("an id")
}

fn gone() -> DiskSeen {
    DiskSeen::Gone(GoneProof {
        folder: String::new(),
    })
}

fn job_end(seen: DiskSeen, changes: Vec<RecordChange>) -> JobEnd {
    JobEnd {
        seen: Some(seen),
        path: Some(file()),
        after: Some(After {
            changes,
            ..After::default()
        }),
        ..JobEnd::default()
    }
}

/// The disk with its records, and what the jobs do there.
struct World {
    hand: Hand,
    moves: bool,
    disk: BTreeMap<FileKey, Shown>,
    saved: BTreeMap<FileKey, FileRecord>,
    no_file: BTreeMap<PageId, NoFile>,
    /// With moves: what the pages have in Holon.
    in_holon: BTreeMap<PageId, String>,
    /// With moves: the change of the store that the text of a file came in
    /// with.
    came_with: BTreeMap<(FileKey, TextHash), Vec<(StoreDoc, ChangeNo)>>,
    /// The ends of the jobs that did their work on the disk.
    landed: BTreeMap<EffectId, JobEnd>,
    /// The first write of the other page that hangs.
    late: Option<EffectId>,
    /// The writes whose start is checked.
    started: BTreeSet<EffectId>,
    /// The page whose first write made the last file, and that file.
    made: Option<(PageId, Shown)>,
    stamp: u64,
    /// The page was deleted in Holon, and no edit of its file brought it back.
    deleted: bool,
    /// Its record ended.
    removed: bool,
}

impl World {
    fn new(case: &Case) -> Self {
        if case.moves {
            return Self::with_moves(case);
        }
        let on_disk = shown("A", 1);
        let synced = FileRecord {
            owes: BTreeSet::from_iter(case.follows.then_some(Owed::Rows)),
            ..record(&on_disk)
        };
        let mut world = Self {
            hand: Hand::start(beside_a_second(Loaded {
                files: vec![synced.clone()],
                ..Loaded::default()
            })),
            moves: false,
            disk: BTreeMap::from([(file(), on_disk.clone())]),
            saved: BTreeMap::from([(file(), synced.clone())]),
            no_file: BTreeMap::new(),
            in_holon: BTreeMap::new(),
            came_with: BTreeMap::new(),
            landed: BTreeMap::new(),
            late: None,
            started: BTreeSet::new(),
            made: None,
            stamp: 1,
            deleted: true,
            removed: false,
        };
        world.hand.end(SCAN, listing(&[&on_disk]));
        world.hand.end(LOOK, sees_page(world.at_path()));
        world.follow_ends(false);
        // The page is there and has the text of its file.
        world.hand.end(
            WRITE_OUT,
            End::Job(Box::new(job_end(
                world.at_path(),
                vec![RecordChange::Record(Arc::new(synced))],
            ))),
        );
        world.save_ends(true);
        world.follow_ends(false);
        if case.late_write {
            world.store_changed(&other_page());
            while world.others_end() || world.look_ends() {}
            hangs(&mut world.hand, WRITE_OUT);
            world.late = Some(world.hand.open[world.hand.position(WRITE_OUT)].id);
            world.follow_ends(false);
        }
        if case.marked {
            world
                .hand
                .sync
                .marked
                .insert(file(), TakenText::Known(TextHash::of("A")));
        }
        world.store_changed(&page());
        assert!(world.find(&[WRITE_OUT]).is_some(), "{}", world.hand.table());
        world
    }

    fn with_moves(case: &Case) -> Self {
        let disk: BTreeMap<_, _> = [(0, "A"), (1, "E")]
            .map(|(n, text)| (paths()[n].clone(), shown(text, n as u64 + 1)))
            .into();
        let saved: BTreeMap<_, _> = (disk.iter())
            .map(|(file, on_disk)| {
                let synced = FileRecord {
                    file: file.clone(),
                    page: page_of(&on_disk.text),
                    owes: BTreeSet::from_iter(case.follows.then_some(Owed::Rows)),
                    ..record(on_disk)
                };
                (file.clone(), synced)
            })
            .collect();
        let mut world = Self {
            hand: Hand::start(beside_a_second(Loaded {
                files: saved.values().cloned().collect(),
                ..Loaded::default()
            })),
            moves: true,
            disk,
            saved,
            no_file: BTreeMap::new(),
            in_holon: moving_pages()
                .into_iter()
                .zip(["A".into(), "E".into()])
                .collect(),
            came_with: BTreeMap::new(),
            landed: BTreeMap::new(),
            late: None,
            started: BTreeSet::new(),
            made: None,
            stamp: 2,
            deleted: false,
            removed: false,
        };
        while world.others_end() || world.look_ends() {}
        for page in moving_pages() {
            world.store_changed(&page);
        }
        while world.store_saves() {}
        world
    }

    fn at(&self, file: &FileKey) -> DiskSeen {
        let on_disk = self.disk.get(file).cloned();
        on_disk.map_or_else(gone, DiskSeen::Text)
    }

    /// The path of the removed file.
    fn at_path(&self) -> DiskSeen {
        self.at(&file())
    }

    fn saved_at_path(&self) -> Option<&FileRecord> {
        self.saved.get(&file())
    }

    fn store_changed(&mut self, page: &PageId) {
        let doc = self.doc_of_page(page);
        let no = self.hand.sync.num_of(STORE_NOW, &doc_subject(&doc), "no");
        let no = no.map_or(1, |no| u64::try_from(no).expect("a number") + 1);
        self.hand.event(Event::StoreChanged {
            doc,
            no: ChangeNo(no),
            pages: vec![page.clone()],
            from_device: false,
        });
    }

    /// With moves each page is in its own document.
    fn doc_of_page(&self, page: &PageId) -> StoreDoc {
        if self.moves && *page != moving_pages()[0] {
            StoreDoc::Share("e".into())
        } else {
            StoreDoc::Global
        }
    }

    /// As [`crate::store_port::StoreView::holds`]: a record names the version
    /// of both documents.
    fn held_by_the_store(&self) -> Vec<(StoreDoc, ChangeNo)> {
        let docs: BTreeSet<_> = (moving_pages().iter())
            .map(|p| self.doc_of_page(p))
            .collect();
        let no = |doc: &StoreDoc| self.hand.sync.num_of(STORE_NOW, &doc_subject(doc), "no");
        let no = |doc: &StoreDoc| ChangeNo(u64::try_from(no(doc).unwrap_or(0)).expect("a number"));
        docs.into_iter()
            .map(|doc| (doc.clone(), no(&doc)))
            .collect()
    }

    fn store_saves(&mut self) -> bool {
        let Some(id) = self.find(&[SAVE_STORE]) else {
            return false;
        };
        let Work::SaveStore(doc) = &self.hand.sync.running[&id].work else {
            unreachable!("found by its kind")
        };
        let no = self.hand.sync.num_of(STORE_NOW, &doc_subject(doc), "no");
        let no = u64::try_from(no.expect("a change")).expect("a number");
        self.ends(id, End::SaveStore(Ok(ChangeNo(no))));
        true
    }

    /// No save of a record starts before the store has its text on the disk.
    fn saves_wait_for_the_store(&self) {
        let sync = &self.hand.sync;
        for effect in &self.hand.open {
            let Work::SaveRecords(changes) = &effect.work else {
                continue;
            };
            for change in changes {
                let RecordChange::Record(r) = change else {
                    continue;
                };
                let Base::Known { text, .. } = &r.base else {
                    continue;
                };
                let came = self.came_with.get(&(r.file.clone(), TextHash::of(text)));
                for (doc, no) in came.map(|held| needs_of(held)).unwrap_or_default() {
                    let saved = sync.num_of(STORE_SAVED, &doc, "no").unwrap_or(0);
                    assert!(saved >= no, "{doc}: {r:?}\n{}", self.hand.table());
                }
            }
        }
    }

    /// The save of the end must not take the next record. A write that runs
    /// already when the record ends is saved once more.
    fn first_writes_start_after_the_save_of_the_end(&mut self) {
        let unsaved = self.hand.sync.end_is_unsaved(&file());
        for effect in &self.hand.open {
            let Work::Job(Job::WriteOut(of)) = &effect.work else {
                continue;
            };
            let given = effect.given.as_ref().expect("a job's memory");
            let has_file = given.record.as_ref().is_some_and(|r| r.page == *of);
            if self.started.insert(effect.id) && !self.moves && *of != page() && !has_file {
                assert!(!unsaved, "{of:?} starts\n{}", self.hand.table());
            }
        }
    }

    /// The first effect of these kinds, a job that does not hang before one
    /// that does.
    fn find(&self, kinds: &[&str]) -> Option<EffectId> {
        let runs = |e: &&Effect| {
            let run = &self.hand.sync.running[&e.id];
            Some(e.id) != self.late && kinds.contains(&&*run.transition)
        };
        let hangs = |e: &&Effect| {
            let run = &self.hand.sync.running[&e.id];
            matches!(run.work, Work::Job(_)) && run.hung
        };
        let found = self.hand.open.iter().filter(runs);
        found.min_by_key(hangs).map(|e| e.id)
    }

    fn ends(&mut self, id: EffectId, end: End) {
        self.hand.open.retain(|e| e.id != id);
        self.hand.event(Event::Ended(id, Ended(end)));
        self.first_writes_start_after_the_save_of_the_end();
    }

    fn save(&mut self, changes: &[RecordChange]) {
        for change in changes {
            match change {
                RecordChange::Record(record) => {
                    _ = self.saved.insert(record.file.clone(), (**record).clone());
                }
                RecordChange::End { file, page: of } => {
                    if self.saved.get(file).is_some_and(|r| r.page == *of) {
                        self.saved.remove(file);
                        self.removed |= !self.moves && *of == page();
                    }
                }
                RecordChange::NoFile(row) => _ = self.no_file.insert(row.page.clone(), row.clone()),
                RecordChange::EndNoFile(page) => _ = self.no_file.remove(page),
                RecordChange::Slot(_) | RecordChange::EndSlot(_) => {}
                other => panic!("{other:?}"),
            }
        }
        self.each_page_has_one_file();
    }

    /// What a start would find after each save.
    fn each_page_has_one_file(&self) {
        for page in moving_pages().iter().filter(|_| self.moves) {
            let of_page = self.saved.values().filter(|r| r.page == *page);
            let files: Vec<_> = of_page
                .filter(|r| !r.only_refused())
                .map(|r| r.file.as_str())
                .collect();
            assert!(
                files.len() < 2,
                "{page:?} has {files:?}\n{}",
                self.hand.table()
            );
            assert!(
                !files.is_empty() || self.no_file.contains_key(page),
                "{page:?} has no file and no row\n{}",
                self.hand.table()
            );
        }
    }

    fn save_ends(&mut self, good: bool) -> bool {
        let Some(id) = self.find(&[SAVE_RECORDS]) else {
            return false;
        };
        if good {
            let Work::SaveRecords(changes) = self.hand.sync.running[&id].work.clone() else {
                unreachable!("found by its kind")
            };
            self.save(&changes);
        }
        let end = good
            .then_some(())
            .ok_or(crate::record::RecordError(Reason("no".into())));
        self.ends(id, End::SaveRecords(end));
        true
    }

    fn write(&mut self, text: &str) -> Shown {
        self.stamp += 1;
        let written = shown(text, self.stamp);
        self.disk.insert(file(), written.clone());
        written
    }

    /// The first write of a page saves this before it makes the file.
    fn opened(page: PageId) -> FileRecord {
        FileRecord {
            page,
            base: Base::None,
            open_write: Some(OpenWrite {
                change: FileChange::New {
                    path: file(),
                    text: "B".into(),
                },
                slot: SlotName("s2".into()),
                lines: BTreeSet::new(),
            }),
            ..record(&shown("B", 0))
        }
    }

    /// The first write of a page at the path.
    fn first_write(&mut self, page: PageId) -> JobEnd {
        if self.at_path() != gone() {
            return job_end(self.at_path(), Vec::new());
        }
        let opened = Self::opened(page.clone());
        self.saved.insert(file(), opened.clone());
        let written = self.write("B");
        self.made = Some((page.clone(), written.clone()));
        let known = FileRecord {
            page,
            ..record(&written)
        };
        JobEnd {
            opened: Some(opened),
            ..job_end(self.at_path(), vec![RecordChange::Record(Arc::new(known))])
        }
    }

    /// The write of a page that is deleted.
    fn removal(&mut self, given: Option<&FileRecord>) -> JobEnd {
        let Some(synced) = given else {
            return JobEnd {
                seen: None,
                ..job_end(gone(), Vec::new())
            };
        };
        if !self.deleted {
            return job_end(self.at_path(), Vec::new());
        }
        let ended = vec![RecordChange::End {
            file: file(),
            page: page(),
        }];
        let Some(on_disk) = self.disk.get(&file()).cloned() else {
            return job_end(gone(), ended);
        };
        if synced.open_write.is_some() || synced.base != record(&on_disk).base {
            return job_end(self.at_path(), Vec::new());
        }
        let opened = FileRecord {
            open_write: Some(OpenWrite {
                change: FileChange::Remove {
                    path: file(),
                    expect: on_disk,
                },
                slot: SlotName("s1".into()),
                lines: BTreeSet::new(),
            }),
            ..synced.clone()
        };
        self.saved.insert(file(), opened.clone());
        self.disk.remove(&file());
        JobEnd {
            opened: Some(opened),
            ..job_end(gone(), ended)
        }
    }

    fn take_in(&mut self, given: Option<&FileRecord>) -> JobEnd {
        let Some(on_disk) = self.disk.get(&file()).cloned() else {
            return job_end(gone(), Vec::new());
        };
        // The text of a first write names its page, any other text no page.
        let made = self.made.as_ref().filter(|(_, made)| *made == on_disk);
        let named = made.map(|(of, _)| of.clone());
        let known = given.map(|r| r.page.clone());
        let of = named.or(known).unwrap_or_else(page_of_new_file);
        self.deleted &= of != page();
        let taken = FileRecord {
            page: of,
            ..record(&on_disk)
        };
        job_end(self.at_path(), vec![RecordChange::Record(Arc::new(taken))])
    }

    /// The end of a job at `file` in a vault whose files move.
    fn job_end_at(&self, file: &FileKey, changes: Vec<RecordChange>) -> JobEnd {
        let names = (self.disk.values())
            .map(|s| (TextHash::of(&s.text), Names::Page(Some(page_of(&s.text)))))
            .collect();
        JobEnd {
            path: Some(file.clone()),
            names,
            ..job_end(self.at(file), changes)
        }
    }

    fn take_in_moved(&mut self, file: &FileKey, known: &Given) -> JobEnd {
        let given = known.record.as_deref();
        let names = (self.disk.get(file)).map(|s| Names::Page(Some(page_of(&s.text))));
        let before = takes_in_before(file, known, &self.at(file), names.as_ref());
        let read = known.read_before.clone().filter(|_| before.is_some());
        // Holon wrote the page after the read, so its record stays.
        let over = before.filter(|_| known.read_record.is_some());
        if let (Some(end), Some(read)) = (over, &read) {
            return self.comes_into_holon(file, read, None, end);
        }
        let read_before = read.as_ref().map(|read| TextHash::of(&read.text));
        let Some(on_disk) = read.or_else(|| self.disk.get(file).cloned()) else {
            let refused = given.filter(|r| r.only_refused());
            let ends = refused.map(|r| RecordChange::End {
                file: file.clone(),
                page: r.page.clone(),
            });
            return self.job_end_at(file, Vec::from_iter(ends));
        };
        let page = page_of(&on_disk.text);
        let had = given.filter(|r| !r.only_refused());
        let sync = &self.hand.sync;
        // What the job heard at its start.
        let home = known.home.as_ref();
        let other = home
            .filter(|home| home.file != *file && had.is_none_or(|r| r.page != page))
            .and_then(|home| home.record.as_ref());
        let hash = TextHash::of(&on_disk.text);
        let from = other.and_then(|r| self.came_with.get(&(r.file.clone(), hash)));
        let from = from.cloned();
        let taken = FileRecord {
            file: file.clone(),
            page: page.clone(),
            owes: other
                .map(Arc::as_ref)
                .or(had)
                .map(|r| r.owes.clone())
                .unwrap_or_default(),
            ..record(&on_disk)
        };
        let is_home = |r: &&Arc<FileRecord>| {
            let at_home = self.disk.get(&r.file);
            at_home.is_some_and(|s| page_of(&s.text) == page)
        };
        if let Some(home) = other.filter(is_home) {
            let refused = FileRecord {
                base: Base::None,
                refusal: Some(Refusal {
                    cause: Cause::SecondFile {
                        home: home.file.clone(),
                    },
                    saw: Some(TextHash::of(&on_disk.text)),
                    names: BTreeSet::new(),
                    page: None,
                }),
                owes: BTreeSet::new(),
                ..taken
            };
            let replaced = self.replaced(had, &page, file);
            let mut changes = vec![RecordChange::Record(Arc::new(refused))];
            changes.extend(replaced);
            return JobEnd {
                read_before,
                ..self.job_end_at(file, changes)
            };
        }
        let mut changes = vec![RecordChange::Record(Arc::new(taken))];
        changes.extend(other.map(|r| RecordChange::End {
            file: r.file.clone(),
            page: page.clone(),
        }));
        changes.extend(self.replaced(had, &page, file));
        if sync.no_file.contains_key(&page) {
            changes.push(RecordChange::EndNoFile(page.clone()));
        }
        let end = JobEnd {
            read_before,
            ..self.job_end_at(file, changes)
        };
        self.comes_into_holon(file, &on_disk, from, end)
    }

    /// `from`: the change of the store with which the text came at its old
    /// path.
    fn comes_into_holon(
        &mut self,
        file: &FileKey,
        on_disk: &Shown,
        from: Option<Vec<(StoreDoc, ChangeNo)>>,
        mut end: JobEnd,
    ) -> JobEnd {
        let page = page_of(&on_disk.text);
        let hash = TextHash::of(&on_disk.text);
        if self.in_holon[&page] != *on_disk.text {
            self.in_holon.insert(page.clone(), on_disk.text.to_string());
            self.store_changed(&page);
            let held = self.held_by_the_store();
            self.came_with.insert((file.clone(), hash), held.clone());
            end.after.as_mut().expect("made above").store = held;
        } else if let Some(from) = from {
            // The text of a renamed file came in at its old path.
            self.came_with.insert((file.clone(), hash), from);
        } else if let Some(held) = self.came_with.get(&(file.clone(), hash)) {
            // An earlier take-in changed the store, but its record did not
            // come. This one is the first to name that change.
            end.after.as_mut().expect("made above").store = held.clone();
        }
        end
    }

    /// A page that lost its file and is in no other one stays in Holon.
    fn page_lost(&mut self, page: &PageId) -> JobEnd {
        assert!(self.moves, "{page:?} is removed in Holon");
        let sync = &self.hand.sync;
        let home = sync.home_of(page.as_str()).map(|home| file_key(&home));
        let lost = home.as_ref().and_then(|home| sync.records.get(home));
        let changes = lost.map_or_else(Vec::new, |r| {
            let row = NoFile {
                page: page.clone(),
                why: WhyNoFile::GoneWithNews,
                base: r.base.clone(),
                base_file: r.file.clone(),
                store: r.store_without_file(),
                lines: r.lines.clone(),
                state: None,
            };
            let file = r.file.clone();
            let page = page.clone();
            vec![RecordChange::End { file, page }, RecordChange::NoFile(row)]
        });
        JobEnd {
            seen: home.as_ref().map(|home| self.at(home)),
            path: home,
            ..job_end(gone(), changes)
        }
    }

    /// The page that the file had before.
    fn replaced(
        &self,
        had: Option<&FileRecord>,
        by: &PageId,
        at: &FileKey,
    ) -> Option<RecordChange> {
        had.filter(|r| r.page != *by).map(|r| {
            RecordChange::NoFile(NoFile {
                page: r.page.clone(),
                why: WhyNoFile::Replaced {
                    by: by.clone(),
                    at: at.clone(),
                },
                base: r.base.clone(),
                base_file: r.file.clone(),
                store: r.store_without_file(),
                lines: r.lines.clone(),
                state: None,
            })
        })
    }

    /// Holon writes a page into the file that it has.
    fn write_moved(&mut self, synced: &FileRecord) -> JobEnd {
        let file = synced.file.clone();
        let text = self.in_holon[&synced.page].clone();
        let elsewhere =
            |(at, s): (&FileKey, &Shown)| *at != file && page_of(&s.text) == synced.page;
        let on_disk = self.disk.get(&file);
        let made_again = on_disk.is_none() && !self.disk.iter().any(elsewhere);
        let is_base = on_disk.is_some_and(|s| synced.base == record(s).base);
        if !(is_base || made_again) {
            return self.job_end_at(&file, Vec::new());
        }
        let mut opened = None;
        if on_disk.is_none_or(|s| *s.text != *text) {
            let open = FileRecord {
                open_write: Some(OpenWrite {
                    change: match on_disk {
                        Some(expect) => FileChange::Exchange {
                            path: file.clone(),
                            text: text.as_str().into(),
                            expect: expect.clone(),
                        },
                        None => FileChange::New {
                            path: file.clone(),
                            text: text.as_str().into(),
                        },
                    },
                    slot: SlotName(format!("w{}", self.stamp)),
                    lines: BTreeSet::new(),
                }),
                ..synced.clone()
            };
            self.saved.insert(file.clone(), open.clone());
            self.each_page_has_one_file();
            self.stamp += 1;
            self.disk.insert(file.clone(), shown(&text, self.stamp));
            opened = Some(open);
        }
        let written = FileRecord {
            open_write: None,
            being_taken_in: None,
            base: record(&self.disk[&file]).base,
            ..synced.clone()
        };
        let changes = vec![RecordChange::Record(Arc::new(written))];
        JobEnd {
            opened,
            ..self.job_end_at(&file, changes)
        }
    }

    fn job_lands(&mut self) -> bool {
        let Some(id) = self.find(&[WRITE_OUT, TAKE_IN]) else {
            return false;
        };
        if self.landed.contains_key(&id) {
            return false;
        }
        let run = &self.hand.sync.running[&id];
        assert!(!run.hung, "a job lands before it hangs");
        let (takes_in, subject) = (*run.transition == *TAKE_IN, run.subject.clone());
        // Another page has the path since the start of this job.
        let overtaken = self.hand.sync.other_page_has_file(run);
        let key = run.key.clone();
        let at = if self.moves { file_key(&key) } else { file() };
        let effect = self.hand.open.iter().find(|e| e.id == id);
        let given = effect
            .and_then(|e| e.given.as_ref())
            .expect("a job's memory");
        let record = given.record.clone();
        let known = given.clone();
        // Work that is done two times is harmless.
        let but_owes = |r: &FileRecord| FileRecord {
            owes: BTreeSet::new(),
            ..r.clone()
        };
        if record.is_none() {
            let on_disk = self.saved.get(&at).map(|r| &r.page);
            assert!(
                self.moves || !takes_in || on_disk != Some(&page()),
                "the old record"
            );
        } else if !overtaken {
            assert_eq!(
                record.as_deref().map(but_owes),
                self.saved.get(&at).map(but_owes),
                "{}",
                self.hand.table()
            );
        }
        if self.removed {
            assert_eq!(given.marked, None, "{}", self.hand.table());
            let page_of_record = record.as_ref().map(|r| &r.page);
            assert_ne!(page_of_record, Some(&page()), "the old record");
        }
        let end = if self.moves {
            let given = record.as_deref();
            match given.filter(|_| !takes_in) {
                Some(synced) => self.write_moved(synced),
                None => {
                    assert!(takes_in, "a page gets a new file\n{}", self.hand.table());
                    self.take_in_moved(&at, &known)
                }
            }
        } else if takes_in {
            self.take_in(record.as_deref())
        } else if subject == page().as_str() {
            self.removal(record.as_deref())
        } else if record.as_ref().is_some_and(|r| subject == r.page.as_str()) {
            // The file shows the text of its page, so the write only settles.
            self.take_in(record.as_deref())
        } else {
            let pages = [other_page(), second_page()];
            let page = pages.into_iter().find(|p| subject == p.as_str());
            self.first_write(page.expect("a page without a file"))
        };
        self.landed.insert(id, end);
        true
    }

    fn job_ends(&mut self) -> bool {
        self.job_lands();
        let Some(id) = self.find(&[WRITE_OUT, TAKE_IN]) else {
            return false;
        };
        let end = self.landed.remove(&id).expect("it landed above");
        self.ends(id, End::Job(Box::new(end)));
        true
    }

    fn job_ends_unknown(&mut self) -> bool {
        self.job_lands();
        let Some(id) = self.find(&[WRITE_OUT, TAKE_IN]) else {
            return false;
        };
        let end = JobEnd {
            after: None,
            failed: Some(Reason("no".into())),
            ..self.landed.remove(&id).expect("it landed above")
        };
        self.ends(id, End::Job(Box::new(end)));
        true
    }

    fn removal_ends(&mut self) -> bool {
        let hangs = |e: &&Effect| {
            let run = &self.hand.sync.running[&e.id];
            let of_page = self.moves || run.subject == page().as_str();
            matches!(run.work, Work::Job(_)) && run.hung && of_page
        };
        let id = self.hand.open.iter().find(hangs).map(|e| e.id);
        if let Some(id) = id {
            let end = self
                .landed
                .remove(&id)
                .expect("a job lands before it hangs");
            self.ends(id, End::Job(Box::new(end)));
        }
        id.is_some()
    }

    fn late_write_loses(&mut self) {
        let id = self.late.take().expect("a write that hangs");
        assert_ne!(self.at_path(), gone(), "the file of the second page");
        let end = JobEnd {
            opened: Some(Self::opened(other_page())),
            after: None,
            failed: Some(Reason("a file is there".into())),
            ..job_end(self.at_path(), Vec::new())
        };
        self.ends(id, End::Job(Box::new(end)));
    }

    fn look_ends(&mut self) -> bool {
        let id = self.find(&[LOOK]);
        if let Some(id) = id {
            self.look(id);
        }
        id.is_some()
    }

    fn look(&mut self, id: EffectId) {
        let at = file_key(&self.hand.sync.running[&id].key);
        let disk = self.at(&at);
        let text = self.disk.get(&at).filter(|_| self.moves);
        self.ends(
            id,
            End::Look {
                disk,
                names: text.map(|s| Names::Page(Some(page_of(&s.text)))),
            },
        );
    }

    fn look_at(&mut self, path: &FileKey) {
        let open = self.hand.open.iter().map(|e| e.id);
        let id = open.into_iter().find(|id| {
            let run = &self.hand.sync.running[id];
            *run.transition == *LOOK && run.key == path.as_str()
        });
        if let Some(id) = id {
            self.look(id);
        }
    }

    fn moves(&mut self, from: &FileKey, to: &FileKey) {
        if let Some(moved) = self.disk.remove(from) {
            self.disk.insert(to.clone(), moved);
            self.hand.event(Event::FileTouched(from.clone()));
            self.hand.event(Event::FileTouched(to.clone()));
        }
    }

    fn user_writes(&mut self, file: &FileKey) {
        if let Some(on_disk) = self.disk.get_mut(file) {
            self.stamp += 1;
            *on_disk = shown(&format!("{}{}", &on_disk.text[..1], self.stamp), self.stamp);
            self.hand.event(Event::FileTouched(file.clone()));
        }
    }

    fn edit(&mut self, page: &PageId) {
        self.stamp += 1;
        let text = format!("{}{}", &self.in_holon[page][..1], self.stamp);
        self.in_holon.insert(page.clone(), text);
        self.store_changed(page);
    }

    fn follow_ends(&mut self, good: bool) -> bool {
        let id = self.find(&[FOLLOW]);
        if let Some(id) = id {
            let of = self.hand.open.iter().find(|e| e.id == id);
            let given = of.and_then(|e| e.given.as_ref()).expect("its record");
            let page_of_given = given.record.as_ref().map(|r| r.page.clone());
            let at = file_key(&self.hand.sync.running[&id].key);
            let known = |sync: &FileSync| {
                let told = sync.told.follow_failed.contains_key(&at);
                (sync.records.get(&at).cloned(), told)
            };
            let before = known(&self.hand.sync);
            let is_old = given.record != before.0;
            let end = good.then_some(()).ok_or(Reason("no".into()));
            self.ends(id, End::Follow(end));
            // The write of the next page can end while the rows of the old one
            // are made: their end says nothing about the new file.
            if is_old {
                let page = before.0.as_ref().map(|r| r.page.clone());
                assert!(self.moves || page_of_given != page, "{}", self.hand.table());
                assert_eq!(known(&self.hand.sync), before, "{}", self.hand.table());
            }
        }
        id.is_some()
    }

    fn late_write_ends(&mut self, known: bool) -> bool {
        let id = self.late.take();
        if let Some(id) = id {
            let mut end = self.first_write(other_page());
            if !known {
                end.after = None;
                end.failed = Some(Reason("no".into()));
            }
            self.ends(id, End::Job(Box::new(end)));
        }
        id.is_some()
    }

    fn crash(&mut self) {
        let sync = &self.hand.sync;
        let unsaved = !sync.pending.is_empty()
            || !sync.saving.is_empty()
            || !sync.saved_again_later.is_empty();
        if !unsaved && self.landed.is_empty() {
            for key in paths() {
                // The disk can also have the record of a job whose end came
                // late.
                let on_disk = self.saved.get(&key).map(|r| &r.page);
                let known = sync.records.get(&key).map(|r| &r.page);
                assert!(
                    on_disk == known || !self.moves && known.is_none() && on_disk != Some(&page()),
                    "the start finds the record of {on_disk:?}, not of {known:?}\n{}",
                    self.hand.table()
                );
            }
        }
        self.hand = Hand::start(beside_a_second(Loaded {
            files: self.saved.values().cloned().collect(),
            no_file: self.no_file.values().cloned().collect(),
            ..Loaded::default()
        }));
        self.landed.clear();
        self.started.clear();
        self.came_with.clear();
        self.late = None;
    }

    fn does(&mut self, step: Step) {
        match step {
            JobLands => _ = self.job_lands(),
            JobEnds => _ = self.job_ends(),
            SaveEnds(good) => _ = self.save_ends(good),
            FollowEnds(good) => _ = self.follow_ends(good),
            LateWriteEnds(known) => _ = self.late_write_ends(known),
            LateWriteLoses => self.late_write_loses(),
            RemovalEnds | HungJobEnds => _ = self.removal_ends(),
            Move(from, to) => self.moves(&paths()[from], &paths()[to]),
            LookAt(path) => self.look_at(&paths()[path]),
            Edit(page) => self.edit(&moving_pages()[page]),
            Write(path) => self.user_writes(&paths()[path]),
            StoreSaves => _ = self.store_saves(),
            JobEndsUnknown => _ = self.job_ends_unknown(),
            LookEnds => _ = self.look_ends(),
            NewFile if self.at_path() == gone() => {
                self.write("N");
                self.hand.event(Event::FileTouched(file()));
            }
            NewFile => {}
            NewPage => self.store_changed(&other_page()),
            SecondPage => self.store_changed(&second_page()),
            Wait => {
                self.job_lands();
                self.hand.clock += 3;
                self.hand.event(Event::Due);
            }
            Crash => self.crash(),
        }
        self.saves_wait_for_the_store();
        self.first_writes_start_after_the_save_of_the_end();
        // What only a notice reads stands for each state.
        self.hand.sync.notices();
    }

    fn others_end(&mut self) -> bool {
        if !self.moves && self.store_saves() {
            return true;
        }
        let Some(id) = self.find(&[SCAN, PROVE_SCAN, LOOK_SLOT, PAGE_LOST]) else {
            return false;
        };
        let end = match &self.hand.sync.running[&id].work {
            Work::Scan { .. } => {
                let listed = self.disk.iter().map(|(file, on_disk)| Listed {
                    file: file.clone(),
                    stamp: on_disk.stamp,
                    kind: ListedKind::Page,
                });
                End::Scan(Ok(Listing {
                    files: listed.collect(),
                    still: true,
                    ..Listing::default()
                }))
            }
            Work::LookSlot { .. } => End::LookSlot(SlotSeen::Empty),
            Work::Job(Job::PageLost(page)) => {
                let page = page.clone();
                End::Job(Box::new(self.page_lost(&page)))
            }
            other => unreachable!("{other:?}"),
        };
        self.ends(id, end);
        true
    }

    /// Each call ends well until nothing is left to do.
    fn comes_to_rest(&mut self) {
        for _ in 0..12 {
            for ends in 0.. {
                assert!(ends < 120, "no rest\n{}", self.hand.table());
                let goes_on = self.others_end()
                    || self.store_saves()
                    || self.look_ends()
                    || self.job_ends()
                    || self.save_ends(true)
                    || self.follow_ends(true)
                    || self.late_write_ends(true);
                if !goes_on {
                    break;
                }
            }
            self.hand.clock += 3;
            self.hand.event(Event::Due);
        }
        assert!(self.hand.open.is_empty(), "{}", self.hand.table());
    }

    fn check(&self) {
        let sync = &self.hand.sync;
        let table = || self.hand.table();
        let in_memory: BTreeMap<_, _> = (sync.records.iter())
            .filter(|(file, _)| **file != second_file())
            .map(|(file, r)| (file.clone(), (**r).clone()))
            .collect();
        assert_eq!(in_memory, self.saved, "{}", table());
        if self.moves {
            return self.check_moves();
        }
        let has_row = sync.token(RECORD, "a.org").is_some();
        let saved = self.saved_at_path();
        assert_eq!(has_row, saved.is_some(), "{}", table());
        assert_eq!(saved.is_some(), self.at_path() != gone(), "{}", table());
        if let Some((of, made)) = &self.made
            && self.disk.get(&file()) == Some(made)
        {
            assert_eq!(saved.map(|r| &r.page), Some(of), "{}", table());
        }
        let owed = sync.text_of(FOLLOW_OWED, "a.org", "pending");
        assert_ne!(owed.as_deref(), Some("1"), "{}", table());
        assert!(saved.is_none_or(|r| r.owes.is_empty()));
        assert!(sync.can_be_home.is_empty(), "{}", table());
        if saved.is_none() {
            assert!(!sync.marked.contains_key(&file()), "{}", table());
            assert!(!sync.tried.contains_key(&file()), "{}", table());
            assert_eq!(sync.home_of(page().as_str()), None, "{}", table());
        }
        if self.removed {
            let page_of_file = saved.map(|r| &r.page);
            assert_ne!(page_of_file, Some(&page()), "{}", table());
        }
    }

    fn check_moves(&self) {
        let sync = &self.hand.sync;
        let table = || self.hand.table();
        self.each_page_has_one_file();
        for (file, on_disk) in &self.disk {
            let saved = &self.saved[file];
            assert_eq!(saved.page, page_of(&on_disk.text), "{}", table());
            assert!(saved.owes.is_empty(), "{}", table());
            if !saved.only_refused() {
                assert_eq!(saved.base, record(on_disk).base, "{}", table());
                let in_holon = &self.in_holon[&saved.page];
                assert_eq!(*on_disk.text, **in_holon, "{}", table());
                let home = sync.home_of(saved.page.as_str());
                assert_eq!(home.as_deref(), Some(file.as_str()), "{}", table());
                assert!(!self.no_file.contains_key(&saved.page), "{}", table());
            }
        }
        let on_disk: Vec<_> = self.disk.keys().collect();
        assert_eq!(
            self.saved.keys().collect::<Vec<_>>(),
            on_disk,
            "{}",
            table()
        );
        for file in sync.subjects(UNSAVED) {
            let waits = sync.text_of(UNSAVED, &file, "pending");
            assert_eq!(waits.as_deref(), Some("0"), "{}", table());
        }
        assert!(sync.can_be_home.is_empty(), "{}", table());
    }
}

fn runs(case: &Case) {
    let mut world = World::new(case);
    for step in &case.steps {
        while world.others_end() {}
        world.does(*step);
    }
    world.comes_to_rest();
    world.check();
}

/// The cases that a drawn order finds seldom.
fn fixed() -> Vec<Case> {
    let case = |follows, late_write, marked, steps: &[Step]| Case {
        moves: false,
        follows,
        late_write,
        marked,
        steps: steps.to_vec(),
    };
    vec![
        case(false, false, false, &[JobEnds, SaveEnds(true), NewFile]),
        case(false, false, true, &[JobEnds, SaveEnds(true), NewFile]),
        case(false, false, false, &[JobLands, NewFile, LookEnds, JobEnds]),
        case(false, false, false, &[JobLands, Crash]),
        case(false, false, false, &[JobEnds, Crash]),
        case(false, false, false, &[JobEnds, SaveEnds(true), Crash]),
        // The rows that the old file owes are due while the new one comes.
        case(
            true,
            false,
            false,
            &[
                Wait,
                Wait,
                JobEnds,
                SaveEnds(true),
                NewFile,
                Wait,
                FollowEnds(true),
            ],
        ),
        case(
            true,
            false,
            false,
            &[
                JobEnds,
                Wait,
                Wait,
                SaveEnds(true),
                NewFile,
                LookEnds,
                JobEnds,
            ],
        ),
        // The other page takes the path while the end is not saved.
        case(false, true, false, &[JobEnds, LateWriteEnds(true)]),
        case(
            false,
            true,
            false,
            &[JobEnds, LateWriteEnds(false), SaveEnds(true), Crash],
        ),
        case(
            false,
            true,
            false,
            &[JobEnds, SaveEnds(true), LateWriteEnds(true)],
        ),
        // The late write orders a save of the old record.
        case(
            false,
            true,
            false,
            &[JobLands, LateWriteEnds(true), JobEnds, SaveEnds(true)],
        ),
        case(
            false,
            true,
            false,
            &[JobLands, LateWriteEnds(true), JobEnds, SaveEnds(false)],
        ),
        case(
            false,
            false,
            false,
            &[NewPage, JobEnds, JobLands, SaveEnds(true)],
        ),
        // The save of the old record fails after the removal ended, and its
        // retry must not take the record of the second page.
        case(
            false,
            true,
            false,
            &[
                JobLands,
                SecondPage,
                Wait,
                Wait,
                Wait,
                Wait,
                JobLands,
                LateWriteLoses,
                RemovalEnds,
                JobEndsUnknown,
                SaveEnds(false),
                Wait,
                Wait,
                SaveEnds(true),
                Crash,
            ],
        ),
        // The late write orders a save of the old record, and the removal has
        // saved a newer one. The save would end after its time limit. The first
        // unknown end is the one of the next try of the other page.
        case(
            false,
            true,
            false,
            &[
                JobLands,
                LateWriteEnds(false),
                Wait,
                Wait,
                Wait,
                Wait,
                Wait,
                Wait,
                Wait,
                Wait,
                Wait,
                Wait,
                Wait,
                SaveEnds(true),
                JobEndsUnknown,
                JobEndsUnknown,
            ],
        ),
        // The same, and the save ends in time.
        case(
            false,
            true,
            false,
            &[
                JobLands,
                LateWriteEnds(false),
                SaveEnds(true),
                JobEndsUnknown,
            ],
        ),
        // The new page writes its file while the old one still owes its rows.
        case(true, false, false, &[NewPage, JobEndsUnknown, JobLands]),
        // The rows of the old file are made when the new file is there.
        case(
            true,
            false,
            false,
            &[NewPage, JobEndsUnknown, JobEnds, FollowEnds(false)],
        ),
        case(
            true,
            false,
            false,
            &[NewPage, JobEndsUnknown, JobEnds, FollowEnds(true)],
        ),
        case(
            true,
            false,
            false,
            &[
                NewPage,
                JobEndsUnknown,
                JobEnds,
                Wait,
                Wait,
                Wait,
                Wait,
                FollowEnds(false),
            ],
        ),
        // The other page writes its file while the removal hangs.
        case(
            false,
            false,
            false,
            &[JobLands, NewPage, Wait, Wait, Wait, Wait, JobEnds, JobEnds],
        ),
        case(
            false,
            false,
            false,
            &[
                JobLands,
                NewPage,
                Wait,
                Wait,
                Wait,
                Wait,
                JobEnds,
                SaveEnds(true),
                JobEnds,
            ],
        ),
        // The removal ends while the first write of the next page runs already.
        case(
            false,
            false,
            false,
            &[Wait, Wait, Wait, LookEnds, NewPage, Wait, RemovalEnds],
        ),
        // The late write lands while the removal runs again.
        case(
            false,
            true,
            false,
            &[JobEndsUnknown, Wait, LookEnds, LateWriteEnds(false)],
        ),
        case(
            false,
            true,
            false,
            &[JobEndsUnknown, Wait, Wait, LateWriteEnds(false)],
        ),
        case(false, true, true, &[JobEndsUnknown, SaveEnds(false)]),
    ]
}

#[test]
fn a_removed_file_leaves_no_record_and_the_next_file_at_its_path_is_a_new_one() {
    for case in fixed() {
        println!("{case:?}");
        runs(&case);
    }
    let mut runner = TestRunner::default();
    runner
        .run(&case(), |case| {
            runs(&case);
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
}

/// Each start after a save finds each page with one file, or with the row that
/// says why it has none, and at rest the records are the ones of the files.
#[test]
fn a_page_that_gets_another_file_leaves_the_old_one_in_the_same_save() {
    let case = |follows, steps: &[Step]| Case {
        moves: true,
        follows,
        late_write: false,
        marked: false,
        steps: steps.to_vec(),
    };
    let settled = [JobEnds, SaveEnds(true), JobEnds, SaveEnds(true)];
    let after = |steps: &[Step]| case(false, &[&settled[..], steps].concat());
    // `mv e.org z.org; mv a.org e.org` in both orders of the looks, with a stop
    // after each save.
    let chain = |first: usize, second: usize, stop: usize| {
        let mut steps = vec![
            Move(1, 2),
            Move(0, 1),
            LookAt(0),
            LookAt(first),
            LookAt(second),
        ];
        for save in 0..3 {
            steps.extend([JobEnds, SaveEnds(true)]);
            steps.extend((save == stop).then_some(Crash));
        }
        after(&steps)
    };
    let mut cases: Vec<Case> = (0..4)
        .flat_map(|stop| [chain(1, 2, stop), chain(2, 1, stop)])
        .collect();
    let looked = [Move(0, 1), LookEnds, LookEnds, LookEnds];
    let replaced = |steps: &[Step]| after(&[&looked[..], steps].concat());
    let edited = [Edit(0), Edit(1)];
    // The second take-in starts while the save of the first one runs.
    let exchanged = [
        Move(0, 2),
        Move(1, 0),
        Move(2, 1),
        LookAt(1),
        JobEnds,
        LookAt(0),
        JobEnds,
    ];
    cases.extend([
        replaced(&[JobEnds, Crash]),
        replaced(&[JobEnds, SaveEnds(true), Crash]),
        replaced(&[
            JobEnds,
            SaveEnds(false),
            Edit(0),
            StoreSaves,
            SaveEnds(true),
            Crash,
        ]),
        // The first save of a record ends after the job that ends the record.
        case(false, &[Wait, Move(0, 1)]),
        // The page changes while the first save of the text that moves waits.
        case(false, &[JobEnds, Move(0, 1), Edit(0), JobEnds, Wait]),
        // Two writes stop between the disk and their end.
        case(false, &[Edit(0), Edit(1), JobEnds, JobLands, Crash]),
        // Two files change places.
        after(&exchanged),
        after(&[&edited[..], &exchanged].concat()),
        after(&[&edited[..], &exchanged, &settled].concat()),
        after(&[&edited[..], &exchanged, &settled, &[Crash]].concat()),
        // The save ends after its time limit.
        replaced(&[JobEnds, Wait, Wait, Wait, Wait, SaveEnds(true), Edit(0)]),
        // The save of the first text waits for the document of the page, and
        // the next one of the same page for another document.
        after(&[
            Write(1),
            LookAt(1),
            JobEnds,
            SaveEnds(true),
            JobEnds,
            Move(1, 2),
            LookAt(1),
            LookAt(2),
            JobEnds,
            StoreSaves,
            SaveEnds(true),
            Crash,
        ]),
        case(
            false,
            &[Move(0, 2), LookAt(2), JobEnds, JobLands, Move(2, 1)],
        ),
        case(false, &[Move(1, 0), JobEnds, JobLands, Move(0, 2)]),
        // The job reads the text of another page than the look before it.
        case(
            true,
            &[Write(0), LookEnds, Move(1, 0), FollowEnds(false), JobLands],
        ),
        // The first take-in changes the store, and its record does not come:
        // the net drops it, or the end of the job is not known.
        case(
            false,
            &[
                JobEnds,
                SaveEnds(true),
                JobEnds,
                Write(0),
                SaveEnds(true),
                JobLands,
                Move(1, 0),
                Edit(1),
                JobEnds,
                JobEnds,
                JobEnds,
            ],
        ),
        case(
            false,
            &[
                Write(1),
                JobEnds,
                JobEnds,
                JobEndsUnknown,
                SaveEnds(false),
                JobEnds,
            ],
        ),
        // The write of the old path ends late.
        after(&[
            Edit(0),
            StoreSaves,
            JobLands,
            Wait,
            Wait,
            Wait,
            Wait,
            Move(0, 2),
            LookEnds,
            LookEnds,
            LookEnds,
            JobEnds,
            SaveEnds(true),
            HungJobEnds,
            SaveEnds(true),
            Crash,
        ]),
        // The same while the first record of another page at the old path is
        // being saved.
        after(&[
            Edit(1),
            StoreSaves,
            JobLands,
            Wait,
            Wait,
            Wait,
            Wait,
            Move(1, 2),
            Move(0, 1),
            LookAt(2),
            JobEnds,
            SaveEnds(true),
            LookAt(0),
            LookAt(1),
            JobEnds,
            HungJobEnds,
            SaveEnds(true),
            Crash,
        ]),
        case(
            true,
            &[Move(0, 1), LookEnds, LookEnds, JobEnds, SaveEnds(true)],
        ),
        // The text that a look read at the other path is a second file.
        case(
            true,
            &[
                Write(1),
                Move(1, 0),
                LookEnds,
                LookEnds,
                Move(0, 1),
                Write(1),
            ],
        ),
    ]);
    for case in cases {
        println!("{case:?}");
        runs(&case);
    }
    let mut runner = TestRunner::default();
    runner
        .run(&case_with_moves(), |case| {
            runs(&case);
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
}

/// Closed and short, so all cases in place of drawn ones: the second record is
/// of the present text or of an older one, and its file is there or not.
#[test]
fn a_start_with_two_records_of_one_page_ends_one_of_them() {
    for old_text in [false, true] {
        for moved in [false, true] {
            for stop in [false, true] {
                let mut world = World::with_moves(&Case {
                    moves: true,
                    follows: false,
                    late_write: false,
                    marked: false,
                    steps: Vec::new(),
                });
                let [from, _, to] = paths();
                let second = FileRecord {
                    file: to.clone(),
                    base: match old_text {
                        true => record(&shown("A0", 0)).base,
                        false => world.saved[&from].base.clone(),
                    },
                    ..world.saved[&from].clone()
                };
                if moved {
                    let on_disk = world.disk.remove(&from).expect("the file of the page");
                    world.disk.insert(to.clone(), on_disk);
                }
                world.saved.insert(to, second);
                world.hand = Hand::start(beside_a_second(Loaded {
                    files: world.saved.values().cloned().collect(),
                    ..Loaded::default()
                }));
                if stop {
                    world.does(SaveEnds(true));
                    world.does(Crash);
                }
                world.comes_to_rest();
                world.check();
            }
        }
    }
}
