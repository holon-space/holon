//! What a listing shows and Holon does not read in: a conflict file of a
//! program that syncs folders, a placeholder, a folder that nobody can list, a
//! file that nobody can read.

use proptest::prelude::*;
use proptest::test_runner::TestRunner;

use super::*;
use crate::file_port::GoneProof;
use crate::notice::About;

const FOLDER: &str = "closed";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Odd {
    Conflict,
    Placeholder,
    Folder,
    Closed,
}

impl Odd {
    fn path(self) -> FileKey {
        let path = match self {
            Self::Conflict => "a.sync-conflict-1.org",
            Self::Placeholder => "c.org",
            Self::Folder => FOLDER,
            Self::Closed => "d.org",
        };
        FileKey::parse(path).expect("a path")
    }

    fn word(self) -> What {
        match self {
            Self::Conflict => What::SyncConflictFile,
            Self::Placeholder => What::NotOnThisDisk,
            Self::Folder | Self::Closed => What::CannotRead(no()),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct World {
    /// The file of the page that the conflict file names.
    page_file: bool,
    /// A look at a conflict file or a placeholder cannot read it.
    unreadable: bool,
    /// So many seconds a look takes: it ends before or after the listing.
    look: u64,
}

/// It comes or goes, and Holon hears of it or finds it with a slow listing.
#[derive(Debug, Clone, Copy)]
struct Turn(Odd, bool);

fn no() -> Reason {
    Reason("no".into())
}

fn turns(world: World, at_start: &BTreeSet<Odd>, turns: &[Turn]) {
    let good = shown("A", 1);
    let bad = shown("B", 2);
    let bad_file = FileKey::parse("b.org").expect("a path");
    let bad_record = FileRecord {
        file: bad_file.clone(),
        page: crate::lines::page_of_file(&bad_file),
        ..refused(&bad, None)
    };
    let cause = bad_record.refusal.clone().expect("a refused text").cause;
    let mut files = vec![bad_record];
    files.extend(world.page_file.then(|| record(&good)));
    let mut hand = Hand::start(Loaded {
        files,
        ..Loaded::default()
    });
    let there = std::cell::RefCell::new(at_start.clone());
    let page_file = Cell::new(world.page_file);
    let end = |_: &Hand, work: &Work, runs: u64| {
        let there = there.borrow();
        let gone = || {
            DiskSeen::Gone(GoneProof {
                folder: String::new(),
            })
        };
        let look = |disk, names| Some(End::Look { disk, names });
        let of_page = || Some(Names::Page(Some(page())));
        Some(match work {
            Work::Look(_) if runs < world.look => return None,
            Work::Look(at) if *at == file() && page_file.get() => {
                return look(DiskSeen::Text(good.clone()), of_page());
            }
            Work::Look(at) if *at == bad_file => {
                return look(DiskSeen::Text(bad.clone()), Some(Names::Page(None)));
            }
            Work::Look(at) => {
                let odd = there.iter().find(|odd| odd.path() == *at);
                return match odd {
                    Some(Odd::Closed) => look(DiskSeen::Unreadable(no()), None),
                    Some(_) if world.unreadable => look(DiskSeen::Unreadable(no()), None),
                    Some(Odd::Conflict) => look(DiskSeen::Text(shown("C", 3)), of_page()),
                    _ => look(gone(), None),
                };
            }
            Work::Scan { .. } => {
                let listed = |file: FileKey, kind| Listed {
                    stamp: match kind {
                        ListedKind::Page if file == bad_file => bad.stamp,
                        ListedKind::Page => good.stamp,
                        _ => shown("C", 3).stamp,
                    },
                    file,
                    kind,
                };
                let mut files = vec![listed(bad_file.clone(), ListedKind::Page)];
                files.extend(page_file.get().then(|| listed(file(), ListedKind::Page)));
                files.extend(there.iter().filter_map(|odd| match odd {
                    Odd::Conflict => Some(listed(odd.path(), ListedKind::SyncConflict)),
                    Odd::Placeholder => Some(listed(odd.path(), ListedKind::Placeholder)),
                    Odd::Closed => Some(listed(odd.path(), ListedKind::Page)),
                    Odd::Folder => None,
                }));
                let closed = there.contains(&Odd::Folder);
                End::Scan(Ok(Listing {
                    files,
                    still: true,
                    unreadable: Vec::from_iter(closed.then(|| UnreadableFolder {
                        folder: FOLDER.into(),
                        reason: no(),
                    })),
                }))
            }
            Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(0))),
            Work::SaveRecords(_) => End::SaveRecords(Ok(())),
            Work::Job(Job::WriteOut(_)) => waits(),
            Work::Job(Job::PageLost(_)) => return None,
            Work::Job(Job::TakeIn(at)) if *at == file() && !page_file.get() => {
                End::Job(Box::new(JobEnd {
                    seen: Some(gone()),
                    after: Some(After::default()),
                    ..JobEnd::default()
                }))
            }
            other => panic!("{other:?} has no reason to run"),
        })
    };
    let judge = |hand: &Hand, case: &str| {
        let mut told: Vec<_> = (hand.sync.notices().into_iter())
            .map(|n| format!("{:?} {:?}", n.about, n.what))
            .collect();
        let odd = there.borrow();
        let mut wanted: Vec<_> = (odd.iter())
            .map(|odd| (About::File(odd.path()), odd.word()))
            .chain([(About::File(bad_file.clone()), What::Refused(cause.clone()))])
            .map(|(about, what)| format!("{about:?} {what:?}"))
            .collect();
        told.sort();
        wanted.sort();
        assert_eq!(told, wanted, "{world:?} {case}\n{}", hand.table());
    };
    goes_on(&mut hand, 20, end);
    judge(&hand, "after the start");
    for Turn(odd, heard) in turns {
        let comes = there.borrow_mut().insert(*odd);
        if !comes {
            there.borrow_mut().remove(odd);
        }
        if *heard {
            hand.event(match odd {
                Odd::Folder => Event::WatchLost,
                _ => Event::FileTouched(odd.path()),
            });
        }
        let until = hand.clock + if *heard { 20 } else { 700 };
        goes_on(&mut hand, until, end);
        judge(&hand, &format!("{odd:?}, comes: {comes}, heard: {heard}"));
    }
    if world.page_file {
        page_file.set(false);
        hand.event(Event::FileTouched(file()));
        let until = hand.clock + 20;
        goes_on(&mut hand, until, end);
        let can_hold = [Odd::Placeholder, Odd::Folder].map(|odd| there.borrow().contains(&odd));
        assert_eq!(
            hand.started(PAGE_LOST) == 0,
            can_hold.contains(&true),
            "the page goes, {world:?} beside {:?}\n{}",
            there.borrow(),
            hand.table()
        );
        let goes = (hand.open.iter()).find(|e| matches!(e.work, Work::Job(Job::PageLost(_))));
        if let Some(goes) = goes {
            assert_eq!(
                goes.given.as_ref().expect("a job").in_unread_slot,
                there.borrow().contains(&Odd::Closed),
                "the page goes with a copy, {world:?} beside {:?}\n{}",
                there.borrow(),
                hand.table()
            );
        }
    }
}

/// Assures that each of the four is told with its own word, one time and only
/// while it stands, beside a refusal that stays, and that a page whose file
/// went stays beside a placeholder or a closed folder, goes beside a conflict
/// file, and goes with a copy beside a file that nobody can read.
#[test]
fn what_is_not_read_in_is_told_once_while_it_stands() {
    let all = [Odd::Conflict, Odd::Placeholder, Odd::Folder, Odd::Closed];
    let bools = [false, true];
    for (odd, heard) in all
        .into_iter()
        .flat_map(|odd| bools.map(|heard| (odd, heard)))
    {
        for (page_file, unreadable) in bools.into_iter().flat_map(|p| bools.map(|u| (p, u))) {
            for look in [0, 3] {
                let world = World {
                    page_file,
                    unreadable,
                    look,
                };
                turns(world, &BTreeSet::new(), &[Turn(odd, heard)]);
                turns(world, &BTreeSet::from([odd]), &[]);
                turns(world, &BTreeSet::from([odd]), &[Turn(odd, heard)]);
            }
        }
    }
    let world =
        (any::<bool>(), any::<bool>(), 0..4_u64).prop_map(|(page_file, unreadable, look)| World {
            page_file,
            unreadable,
            look,
        });
    let odd = || proptest::sample::select(all.to_vec());
    let turn = (odd(), any::<bool>()).prop_map(|(odd, heard)| Turn(odd, heard));
    TestRunner::default()
        .run(
            &(
                world,
                prop::collection::btree_set(odd(), 0..=4),
                prop::collection::vec(turn, 0..8),
            ),
            |(world, at_start, drawn)| {
                turns(world, &at_start, &drawn);
                Ok(())
            },
        )
        .unwrap();
}

/// Assures that after a start a page whose file went waits for a file that
/// nobody can read when the record of this file names the page, that a record of
/// another page holds nothing back, and that the text decides once it is read.
#[test]
fn a_page_waits_after_a_start_for_an_unread_file_that_had_it() {
    let (home, copy) = (shown("A", 1), shown("C", 3));
    let copy_file = Odd::Closed.path();
    let other = crate::lines::page_of_file(&copy_file);
    // The page of the record, and the page that the text names when it is read.
    for (had, names) in [
        (page(), None),
        (page(), Some(page())),
        (page(), Some(other.clone())),
        (other.clone(), None),
    ] {
        let copy_record = FileRecord {
            file: copy_file.clone(),
            page: had.clone(),
            ..refused(&copy, None)
        };
        let mut hand = Hand::start(Loaded {
            files: vec![record(&home), copy_record],
            ..Loaded::default()
        });
        let readable = Cell::new(false);
        let end = |_: &Hand, work: &Work, _: u64| {
            let gone = DiskSeen::Gone(GoneProof {
                folder: String::new(),
            });
            let (disk, names) = match work {
                Work::Look(at) if *at != copy_file => (gone, None),
                Work::Look(_) if readable.get() => (
                    DiskSeen::Text(copy.clone()),
                    Some(Names::Page(names.clone())),
                ),
                Work::Look(_) => (DiskSeen::Unreadable(no()), None),
                Work::Scan { .. } => {
                    return Some(End::Scan(Ok(Listing {
                        files: vec![Listed {
                            file: copy_file.clone(),
                            stamp: copy.stamp,
                            kind: ListedKind::Page,
                        }],
                        still: true,
                        unreadable: Vec::new(),
                    })));
                }
                Work::SaveStore(_) => return Some(End::SaveStore(Ok(ChangeNo(0)))),
                Work::SaveRecords(_) => return Some(End::SaveRecords(Ok(()))),
                Work::Job(Job::PageLost(_)) => return None,
                Work::Job(Job::TakeIn(at)) if *at == file() => {
                    return Some(End::Job(Box::new(JobEnd {
                        seen: Some(gone),
                        after: Some(After::default()),
                        ..JobEnd::default()
                    })));
                }
                Work::Job(_) => return Some(waits()),
                other => panic!("{other:?} has no reason to run"),
            };
            Some(End::Look { disk, names })
        };
        goes_on(&mut hand, 20, end);
        let case = format!("record of {had:?}, then {names:?}");
        let stays = |hand: &Hand, stays: bool| {
            assert_eq!(hand.started(PAGE_LOST) == 0, stays, "{case}\n{}", hand.table());
        };
        stays(&hand, had == page());
        if let Some(names) = &names {
            readable.set(true);
            hand.event(Event::FileTouched(copy_file.clone()));
            let until = hand.clock + 20;
            goes_on(&mut hand, until, end);
            stays(&hand, *names == page());
        }
    }
}
