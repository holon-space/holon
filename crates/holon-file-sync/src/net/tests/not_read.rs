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
    let mut files = vec![bad_record, kept()];
    files.extend(world.page_file.then(|| record(&good)));
    let mut hand = Hand::start(Loaded {
        files,
        ..Loaded::default()
    });
    let there = std::cell::RefCell::new(at_start.clone());
    let page_file = Cell::new(world.page_file);
    let end = |_: &Hand, work: &Work, runs: u64| {
        if let Some(end) = end_at_kept(work) {
            return Some(end);
        }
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
                        // With the stamp of the page it would be its moved
                        // file.
                        ListedKind::Page if file == Odd::Closed.path() => shown("D", 4).stamp,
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
                beside_kept(End::Scan(Ok(Listing {
                    files,
                    still: true,
                    unreadable: Vec::from_iter(closed.then(|| UnreadableFolder {
                        folder: FOLDER.into(),
                        reason: no(),
                    })),
                    ..Listing::default()
                })))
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
        // UNREADABLE60-1987: "a page goes beside a place that cannot be read
        // only after 60 s", "same 60 s for the closed folder and the
        // placeholder".
        let can_hold = [Odd::Placeholder, Odd::Folder, Odd::Closed]
            .iter()
            .any(|odd| there.borrow().contains(odd));
        assert_eq!(
            hand.started(PAGE_LOST) == 0,
            can_hold,
            "the page goes, {world:?} beside {:?}\n{}",
            there.borrow(),
            hand.table()
        );
        if can_hold {
            let until = hand.clock + 50;
            goes_on(&mut hand, until, end);
        }
        assert_eq!(
            hand.started(PAGE_LOST),
            1,
            "the page goes after 60 s, {world:?} beside {:?}\n{}",
            there.borrow(),
            hand.table()
        );
        let goes = (hand.open.iter()).find(|e| matches!(e.work, Work::Job(Job::PageLost(_))));
        if let Some(goes) = goes {
            assert_eq!(
                goes.given.as_ref().expect("a job").may_be_in.is_some(),
                can_hold,
                "the page goes with a copy, {world:?} beside {:?}\n{}",
                there.borrow(),
                hand.table()
            );
        }
    }
}

/// Assures that each of the four is told with its own word, one time and only
/// while it stands, beside a refusal that stays, and that a page whose file
/// went goes beside a conflict file at once, and with a copy after 60 s beside
/// a placeholder, a closed folder or a file that nobody can read.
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
/// nobody can read, for ever when the record of this file names the page, and
/// that the text decides once it is read. A sure record of another page holds
/// nothing back. A young one, or one without a stamp, holds for 60 s: "a stamp
/// that was young is no proof that the text is known, so such a file is MayBeIn
/// for other pages" (lead, 25 December), UNREADABLE60-1987.
#[test]
fn a_page_waits_after_a_start_for_an_unread_file_that_had_it() {
    let (home, copy) = (shown("A", 1), shown("C", 3));
    let copy_file = Odd::Closed.path();
    let other = crate::lines::page_of_file(&copy_file);
    // The page of the record, and the page that the text names when it is read.
    let sure = record(&copy);
    let young = FileRecord {
        base_young: true,
        ..sure.clone()
    };
    for (had, names, of_copy, goes_at_once) in [
        (page(), None, refused(&copy, None), false),
        (page(), None, sure.clone(), false),
        (page(), Some(page()), refused(&copy, None), false),
        (page(), Some(other.clone()), refused(&copy, None), false),
        (other.clone(), None, sure, true),
        (other.clone(), None, young, false),
        (other.clone(), None, refused(&copy, None), false),
    ] {
        let copy_record = FileRecord {
            file: copy_file.clone(),
            page: had.clone(),
            ..of_copy
        };
        let kind = format!("{:?}, young {}", copy_record.base, copy_record.base_young);
        let mut hand = Hand::start(Loaded {
            files: vec![record(&home), copy_record, kept()],
            ..Loaded::default()
        });
        let readable = Cell::new(false);
        let end = |_: &Hand, work: &Work, _: u64| {
            if let Some(end) = end_at_kept(work) {
                return Some(end);
            }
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
                    return Some(beside_kept(End::Scan(Ok(Listing {
                        files: vec![Listed {
                            file: copy_file.clone(),
                            stamp: copy.stamp,
                            kind: ListedKind::Page,
                        }],
                        still: true,
                        ..Listing::default()
                    }))));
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
        let case = format!("record of {had:?} with {kind}, then {names:?}");
        let stays = |hand: &Hand, stays: bool| {
            assert_eq!(
                hand.started(PAGE_LOST) == 0,
                stays,
                "{case}\n{}",
                hand.table()
            );
        };
        stays(&hand, !goes_at_once);
        if names.is_none() {
            let until = hand.clock + 60;
            goes_on(&mut hand, until, end);
            stays(&hand, had == page());
        }
        if let Some(names) = &names {
            readable.set(true);
            hand.event(Event::FileTouched(copy_file.clone()));
            let until = hand.clock + 20;
            goes_on(&mut hand, until, end);
            stays(&hand, *names == page());
        }
    }
}

// Example, not a PBT: one file with the stamp of its record is the whole input.
/// "After a start the file is read again" (lead, 25 December): its record names
/// another page and has the stamp of the listing, but the text is the one of
/// the page whose file went.
#[test]
fn after_a_start_a_file_with_the_stamp_of_its_record_is_read_again() {
    let (home, copy) = (shown("A", 1), shown("C", 3));
    let copy_file = Odd::Closed.path();
    let copy_record = FileRecord {
        file: copy_file.clone(),
        page: crate::lines::page_of_file(&copy_file),
        ..record(&copy)
    };
    assert!(matches!(&copy_record.base, Base::Known { stamp: Some(s), .. } if *s == copy.stamp));
    let mut hand = Hand::start(Loaded {
        files: vec![record(&home), copy_record],
        ..Loaded::default()
    });
    let read = Cell::new(false);
    goes_on(&mut hand, 90, |_, work, _| {
        let gone = || {
            DiskSeen::Gone(GoneProof {
                folder: String::new(),
            })
        };
        Some(match work {
            Work::Look(at) if *at == copy_file => {
                read.set(true);
                End::Look {
                    disk: DiskSeen::Text(copy.clone()),
                    names: Some(Names::Page(Some(page()))),
                }
            }
            Work::Look(_) => End::Look {
                disk: gone(),
                names: None,
            },
            Work::Scan { .. } => End::Scan(Ok(Listing {
                files: vec![Listed {
                    file: copy_file.clone(),
                    stamp: copy.stamp,
                    kind: ListedKind::Page,
                }],
                still: true,
                ..Listing::default()
            })),
            Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(0))),
            Work::SaveRecords(_) => End::SaveRecords(Ok(())),
            Work::Job(Job::PageLost(_)) => return None,
            Work::Job(Job::TakeIn(at)) if *at == file() => End::Job(Box::new(JobEnd {
                seen: Some(gone()),
                after: Some(After::default()),
                ..JobEnd::default()
            })),
            Work::Job(_) => waits(),
            other => panic!("{other:?} has no reason to run"),
        })
    });
    assert!(read.get(), "nobody read it\n{}", hand.table());
    assert_eq!(hand.started(PAGE_LOST), 0, "{}", hand.table());
}

/// "After a start the stamp of a record can be not sure; then the file counts
/// as a returned file: the page comes back visibly, Holon never removes the
/// file silently" (lead, 25 December). YOUNGSAMESTAMP1987: saved again is
/// another stamp or another text than in the record. Fixed cases: the states of
/// a record.
#[test]
fn the_first_look_at_a_file_with_a_young_record_is_news() {
    let text = shown("A", 1);
    for (by_a_person, base_young, now, news) in [
        (true, true, shown("A", 2), true),
        (true, true, shown("B", 1), true),
        (true, true, shown("A", 1), false),
        (true, false, shown("A", 1), false),
        (false, true, shown("A", 1), false),
    ] {
        let of_file = FileRecord {
            base_young,
            saved: by_a_person.then_some(text.stamp),
            ..record(&text)
        };
        let mut hand = Hand::start(Loaded {
            files: vec![of_file, kept()],
            ..Loaded::default()
        });
        goes_on(&mut hand, 5, |_, work, _| {
            end_at_kept(work).or_else(|| match work {
                Work::Look(_) => Some(End::Look {
                    disk: DiskSeen::Text(now.clone()),
                    names: Some(Names::Page(Some(page()))),
                }),
                Work::Scan { .. } => Some(beside_kept(End::Scan(Ok(Listing {
                    files: vec![Listed {
                        file: file(),
                        stamp: now.stamp,
                        kind: ListedKind::Page,
                    }],
                    still: true,
                    ..Listing::default()
                })))),
                Work::SaveStore(_) => Some(End::SaveStore(Ok(ChangeNo(0)))),
                Work::SaveRecords(_) => Some(End::SaveRecords(Ok(()))),
                _ => None,
            })
        });
        assert_eq!(
            hand.sync.came_back(&file()),
            news,
            "saved by a person: {by_a_person}, young: {base_young}, now: {now:?}\n{}",
            hand.table()
        );
    }
}

/// How the file of a page ends that the person let go while the file was a
/// placeholder: each stamp is one readable look at the same words.
fn let_go_behind_a_placeholder(stamps: &[u64]) -> bool {
    let mut hand = Hand::start(Loaded {
        files: vec![kept()],
        ..Loaded::default()
    });
    let now = Cell::new(None);
    let there = Cell::new(false);
    let end = |_: &Hand, work: &Work, _: u64| {
        let text: Option<u64> = now.get();
        end_at_kept(work).or_else(|| match work {
            Work::Look(at) if *at == file() => Some(match text {
                Some(n) => End::Look {
                    disk: DiskSeen::Text(shown("A", n)),
                    names: Some(Names::Page(Some(page()))),
                },
                None => End::Look {
                    disk: DiskSeen::Gone(GoneProof {
                        folder: String::new(),
                    }),
                    names: None,
                },
            }),
            Work::Scan { .. } => Some(beside_kept(End::Scan(Ok(Listing {
                files: Vec::from_iter(there.get().then(|| Listed {
                    file: file(),
                    stamp: shown("A", text.unwrap_or(1)).stamp,
                    kind: match text {
                        Some(_) => ListedKind::Page,
                        None => ListedKind::Placeholder,
                    },
                })),
                still: true,
                ..Listing::default()
            })))),
            Work::SaveStore(_) => Some(End::SaveStore(Ok(ChangeNo(0)))),
            Work::SaveRecords(_) => Some(End::SaveRecords(Ok(()))),
            Work::Job(_) => Some(waits()),
            _ => None,
        })
    };
    hand.event(Event::FileTouched(file()));
    goes_on(&mut hand, 5, end);
    there.set(true);
    hand.event(Event::FileTouched(file()));
    let until = hand.clock + 700;
    goes_on(&mut hand, until, end);
    let let_go = hand.sync.free_before_placeholder.get_mut(&file());
    let let_go = let_go.expect("the placeholder came to a free path");
    let_go.insert(page());
    hand.sync.absent.insert(page());
    for stamp in stamps {
        now.set(Some(*stamp));
        hand.event(Event::FileTouched(file()));
        let until = hand.clock + 5;
        goes_on(&mut hand, until, end);
        let seen = hand.sync.text_of(ON_DISK, file().as_str(), "stamp");
        let is = crate::net::places::stamp_text(&shown("A", *stamp).stamp);
        assert_eq!(seen, Some(is), "nobody read it\n{}", hand.table());
    }
    hand.sync.came_back(&file())
}

// Example, not a PBT: the two looks are the whole input.
/// "The first readable look uses the mark up and the file goes"
/// (SAVEDAGAINAFTERLETGO1987 no. 1).
#[test]
fn the_first_look_at_a_file_whose_page_was_let_go_is_no_news() {
    assert!(!let_go_behind_a_placeholder(&[1]));
    assert!(!let_go_behind_a_placeholder(&[1, 1]));
}

// Example, not a PBT: the two looks are the whole input.
/// "A LATER save (a stamp that Holon has not seen at that look) is a returned
/// file" (SAVEDAGAINAFTERLETGO1987 no. 1).
#[test]
fn a_file_that_is_saved_after_the_first_look_at_its_let_go_page_is_news() {
    assert!(let_go_behind_a_placeholder(&[1, 2]));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnDisk {
    Text(u64),
    /// Its stamp stays, so no listing shows when it is free again.
    Locked,
    /// Bytes that are no text.
    NoText,
}

#[derive(Debug, Clone, Copy)]
enum Learns {
    Hears,
    /// Of a lock that nobody hears of Holon knows nothing.
    Finds,
    Starts,
}

fn unread_and_back(steps: &[(OnDisk, Learns)]) {
    let text = |n: u64| shown(["A", "B", "C"][n as usize], n + 1);
    let disk = Cell::new(OnDisk::Text(0));
    let stamp = Cell::new(text(0).stamp);
    let synced = std::cell::RefCell::new(text(0));
    let start = || {
        Hand::start(Loaded {
            files: vec![record(&synced.borrow()), kept()],
            ..Loaded::default()
        })
    };
    let seen = || match disk.get() {
        OnDisk::Text(n) => DiskSeen::Text(text(n)),
        OnDisk::Locked | OnDisk::NoText => DiskSeen::Unreadable(no()),
    };
    let end = |_: &Hand, work: &Work, _: u64| {
        end_at_kept(work).or_else(|| {
            Some(match work {
                Work::Look(_) => End::Look {
                    disk: seen(),
                    names: matches!(disk.get(), OnDisk::Text(_)).then(|| Names::Page(Some(page()))),
                },
                Work::Scan { .. } => beside_kept(End::Scan(Ok(Listing {
                    files: vec![Listed {
                        file: file(),
                        stamp: stamp.get(),
                        kind: ListedKind::Page,
                    }],
                    still: true,
                    ..Listing::default()
                }))),
                Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(0))),
                Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                Work::Job(Job::WriteOut(_)) => waits(),
                Work::Job(Job::TakeIn(_)) => match disk.get() {
                    OnDisk::Text(n) => {
                        synced.replace(text(n));
                        saves(&text(n), record(&text(n)))
                    }
                    OnDisk::Locked | OnDisk::NoText => End::Job(Box::new(JobEnd {
                        seen: Some(seen()),
                        after: Some(After::default()),
                        ..JobEnd::default()
                    })),
                },
                other => panic!("{other:?} has no reason to run"),
            })
        })
    };
    let mut hand = start();
    goes_on(&mut hand, 20, end);
    for (nth, (now, learns)) in steps.iter().enumerate() {
        disk.set(*now);
        match now {
            OnDisk::Text(n) => stamp.set(text(*n).stamp),
            OnDisk::Locked => {}
            OnDisk::NoText => stamp.set(shown("", 9).stamp),
        }
        match learns {
            Learns::Hears => hand.event(Event::FileTouched(file())),
            Learns::Finds => {}
            Learns::Starts => hand = start(),
        }
        let until = hand.clock + 350;
        goes_on(&mut hand, until, end);
        let tries = hand.started(TAKE_IN);
        goes_on(&mut hand, until + 350, end);
        let case = format!("step {nth} of {steps:?}\n{}", hand.table());
        assert_eq!(
            hand.started(TAKE_IN),
            tries,
            "tries again and again: {case}"
        );
        let told: Vec<_> = hand
            .sync
            .notices()
            .into_iter()
            .map(|n| (n.about, n.what))
            .collect();
        let wanted = match now {
            OnDisk::Text(n) => {
                assert_eq!(synced.borrow().text, text(*n).text, "not taken in: {case}");
                vec![]
            }
            OnDisk::Locked | OnDisk::NoText => {
                vec![(About::File(file()), What::CannotRead(no()))]
            }
        };
        assert_eq!(format!("{told:?}"), format!("{wanted:?}"), "{case}");
        assert_eq!(hand.sync.not_at_rest(), None, "{case}");
    }
}

/// Assures that a file that nobody can read, locked or without a text, has its
/// notice and is at rest, also after a start, and that it syncs and its notice
/// goes when it can be read, also when nobody hears of it.
#[test]
fn an_unreadable_file_rests_with_its_notice_and_syncs_when_it_can_be_read() {
    use Learns::*;
    use OnDisk::*;
    for steps in [
        [(NoText, Hears), (Text(1), Hears)],
        [(NoText, Finds), (Text(1), Finds)],
        [(NoText, Hears), (Text(1), Starts)],
        [(NoText, Starts), (Text(1), Finds)],
        [(Locked, Hears), (Text(0), Finds)],
        [(Locked, Starts), (Text(0), Finds)],
    ] {
        unread_and_back(&steps);
    }
    let on_disk = prop_oneof![2 => (0..3_u64).prop_map(Text), 1 => Just(Locked), 1 => Just(NoText)];
    let step = (
        on_disk,
        proptest::sample::select(vec![Hears, Finds, Starts]),
    )
        .prop_map(|(now, learns)| match (now, learns) {
            (Locked, Finds) => (Locked, Hears),
            other => other,
        });
    TestRunner::default()
        .run(&prop::collection::vec(step, 1..8), |steps| {
            unread_and_back(&steps);
            Ok(())
        })
        .unwrap();
}
