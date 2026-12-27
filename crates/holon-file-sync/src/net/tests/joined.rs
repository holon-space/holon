//! The store came from a join: the fact ends when the record of each file that
//! was read since is on the disk.

use std::cell::Cell;

use proptest::prelude::*;
use proptest::test_runner::TestRunner;

use super::*;

#[derive(Debug, Clone, Copy)]
enum Step {
    /// One of the open calls ends.
    Ends(usize),
    /// The same, and a save of records fails.
    Fails(usize),
    /// Another program writes the file.
    Edit(usize),
    /// The next start has only what is on the disk.
    Stop,
}

struct World {
    hand: Hand,
    joined: bool,
    saved: BTreeMap<FileKey, FileRecord>,
    /// For each file: Holon can read it.
    readable: Vec<bool>,
    read: BTreeSet<FileKey>,
    edits: Vec<u64>,
    /// The base of the last take-in of each file that was read.
    taken: BTreeMap<FileKey, Base>,
}

fn path(n: usize) -> FileKey {
    file_key(&format!("f{n}.org"))
}

fn page_of(n: usize) -> PageId {
    PageId::parse(&format!("block:f{n}")).expect("an id")
}

impl World {
    fn new(readable: Vec<bool>) -> Self {
        let mut world = Self {
            hand: Hand::start(Loaded::default()),
            joined: true,
            saved: BTreeMap::new(),
            edits: vec![0; readable.len()],
            readable,
            read: BTreeSet::new(),
            taken: BTreeMap::new(),
        };
        world.start();
        world
    }

    fn start(&mut self) {
        self.hand = Hand::start(Loaded {
            joined: self.joined,
            files: self.saved.values().cloned().collect(),
            ..Loaded::default()
        });
        let read = self.saved.values().filter(|r| !r.only_refused());
        self.taken = read.map(|r| (r.file.clone(), r.base.clone())).collect();
        self.read = self.taken.keys().cloned().collect();
    }

    fn event(&mut self, event: Event) {
        let joined = self.hand.sync.joined;
        self.hand.event(event);
        if joined && !self.hand.sync.joined {
            for (file, base) in &self.taken {
                let on_disk = self.saved.get(file).map(|r| &r.base);
                assert_eq!(
                    on_disk,
                    Some(base),
                    "the join ends before {file:?} is saved"
                );
            }
        }
    }

    fn text(&self, n: usize) -> Shown {
        let good = self.readable[n];
        let edits = self.edits[n];
        let text = if good {
            format!("A{edits}")
        } else {
            "bad".into()
        };
        shown(&text, 100 * edits + 2 * n as u64 + u64::from(good) + 1)
    }

    fn number(&self, file: &FileKey) -> usize {
        let mut all = 0..self.readable.len();
        all.find(|n| path(*n) == *file).expect("a file of the test")
    }

    fn record(&self, n: usize) -> FileRecord {
        let text = self.text(n);
        FileRecord {
            file: path(n),
            page: page_of(n),
            ..if self.readable[n] {
                record(&text)
            } else {
                refused(&text, None)
            }
        }
    }

    fn take_in(&mut self, file: &FileKey) -> End {
        assert_eq!(
            self.hand.sync.given(Some(file), None).joined,
            self.joined && !self.read.contains(file),
            "the job of {file:?} is told that the file was not read since the join"
        );
        let n = self.number(file);
        let record = self.record(n);
        if self.readable[n] {
            self.read.insert(file.clone());
            self.taken.insert(file.clone(), record.base.clone());
        }
        saves(&self.text(n), record)
    }

    fn save(&mut self, changes: Vec<RecordChange>) {
        let mut join_read = false;
        for change in changes {
            match change {
                RecordChange::Record(record) => {
                    self.saved.insert(record.file.clone(), (*record).clone());
                }
                RecordChange::End { file, .. } => {
                    self.saved.remove(&file);
                }
                RecordChange::JoinRead => join_read = true,
                _ => {}
            }
        }
        if join_read {
            for n in 0..self.readable.len() {
                let on_disk = self.saved.get(&path(n));
                assert!(
                    on_disk.is_some_and(|r| !r.only_refused()),
                    "the join ends, and the record of {:?} on the disk is {on_disk:?}",
                    path(n)
                );
            }
            self.joined = false;
        }
    }

    fn ends(&mut self, n: usize, fails: bool) {
        if self.hand.open.is_empty() {
            return;
        }
        let effect = self.hand.open.remove(n % self.hand.open.len());
        let end = match effect.work {
            Work::Scan { .. } => {
                let listed = (0..self.readable.len()).map(|n| Listed {
                    file: path(n),
                    stamp: self.text(n).stamp,
                    kind: ListedKind::Page,
                });
                End::Scan(Ok(Listing {
                    files: listed.collect(),
                    still: true,
                    ..Listing::default()
                }))
            }
            Work::Look(file) => {
                let n = self.number(&file);
                End::Look {
                    disk: DiskSeen::Text(self.text(n)),
                    names: Some(Names::Page(Some(page_of(n)))),
                }
            }
            Work::Job(Job::TakeIn(file)) => self.take_in(&file),
            Work::Job(_) => waits(),
            Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(1))),
            Work::SaveRecords(_) if fails => {
                End::SaveRecords(Err(crate::record::RecordError(Reason("no".into()))))
            }
            Work::SaveRecords(changes) => {
                self.save(changes);
                End::SaveRecords(Ok(()))
            }
            other => unreachable!("{other:?}"),
        };
        self.event(Event::Ended(effect.id, Ended(end)));
    }

    /// Longer than the wait after a failed save.
    fn rests(&mut self) {
        for _ in 0..3 {
            for _ in 0..200 {
                self.ends(0, false);
            }
            assert!(
                self.hand.open.is_empty(),
                "work without end\n{}",
                self.hand.table()
            );
            self.hand.clock += 61;
            self.event(Event::Due);
        }
    }
}

#[test]
fn a_join_ends_only_when_the_record_of_each_file_is_saved() {
    use Step::*;
    let stops_between = Cell::new(0);
    let runs = |readable: Vec<bool>, steps: &[Step]| {
        let mut world = World::new(readable);
        for step in steps {
            match *step {
                Ends(n) => world.ends(n, false),
                Fails(n) => world.ends(n, true),
                Edit(n) => {
                    let n = n % world.edits.len();
                    world.edits[n] += 1;
                    world.event(Event::FileTouched(path(n)));
                }
                Stop => {
                    let read = world.saved.values().filter(|r| !r.only_refused()).count();
                    if (1..world.readable.len()).contains(&read) {
                        stops_between.set(stops_between.get() + 1);
                    }
                    world.start();
                }
            }
        }
        world.rests();
        let unread = world.readable.contains(&false);
        assert_eq!(
            world.joined,
            unread,
            "a file is unread: {unread}\n{}",
            world.hand.table()
        );
        world.readable.fill(true);
        world.start();
        world.rests();
        assert!(!world.joined, "each file was read\n{}", world.hand.table());
    };
    let step = prop_oneof![
        12 => (0..8usize).prop_map(Ends),
        2 => (0..8usize).prop_map(Fails),
        2 => (0..4usize).prop_map(Edit),
        1 => Just(Stop),
    ];
    let case = (
        proptest::collection::vec(proptest::bool::weighted(0.8), 1..=4),
        proptest::collection::vec(step, 0..=30),
    );
    TestRunner::default()
        .run(&case, |(readable, steps)| {
            runs(readable, &steps);
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
    println!(
        "stops with a part of the files saved: {}",
        stops_between.get()
    );
    assert!(stops_between.get() > 0, "no case stops between the files");
}
