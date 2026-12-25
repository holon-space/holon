//! A slot of one page, and the file of another page that can have come off into
//! it.

use super::*;
use crate::decide::slot_was_read;
use crate::record::WhyNoFile;

fn gone() -> DiskSeen {
    DiskSeen::Gone(crate::file_port::GoneProof {
        folder: String::new(),
    })
}

fn second_page() -> PageId {
    PageId::parse("block:b").expect("an id")
}

fn second_file() -> FileKey {
    FileKey::parse("b.org").expect("a path")
}

/// [`page`] at [`file`] and a second page with its own file. The slot is of the
/// second page.
fn beside_a_slot(holds: Holds) -> Loaded {
    let slot = SlotRow {
        file: second_file(),
        page: second_page(),
        holds,
        ..slot_row("s", 0)
    };
    let second = FileRecord {
        file: second_file(),
        page: second_page(),
        ..record(&shown("C", 3))
    };
    Loaded {
        files: vec![record(&shown("A", 1)), second],
        slots: vec![slot],
        ..Loaded::default()
    }
}

/// The disk with the file of the second page, and with [`file`] or without it.
fn with_the_second_file(work: &Work, first: bool) -> Option<End> {
    let files = [(file(), shown("A", 1)), (second_file(), shown("C", 3))];
    let mut files = files
        .into_iter()
        .filter(|(path, _)| first || *path != file());
    Some(match work {
        Work::Scan { .. } => End::Scan(Ok(Listing {
            files: files
                .map(|(file, on_disk)| Listed {
                    file,
                    stamp: on_disk.stamp,
                    kind: ListedKind::Page,
                })
                .collect(),
            still: true,
            unreadable: Vec::new(),
        })),
        Work::Look(path) => {
            let on_disk = files.find(|(file, _)| file == path);
            sees_page(on_disk.map_or_else(gone, |(_, on_disk)| DiskSeen::Text(on_disk)))
        }
        Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(0))),
        Work::SaveRecords(_) => End::SaveRecords(Ok(())),
        _ => return None,
    })
}

// All cases, not drawn ones: when a text that no job read lies in the slot of
// another page is the whole input.
#[test]
fn a_page_goes_only_after_the_slots_of_other_pages_were_read() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Slot {
        Read,
        /// A job read the text, and it is the one of the lost page.
        OfPage,
        /// Its first look has not ended.
        NoLook,
        /// The job that reads its new text has not ended.
        News,
    }
    use Slot::*;
    let news = shown("N", 9);
    for case in [Read, OfPage, NoLook, News] {
        let holds = match case {
            OfPage => Holds::Other(page()),
            _ => Holds::Own,
        };
        let loaded = beside_a_slot(holds);
        let slot = loaded.slots[0].clone();
        let mut hand = Hand::start(loaded);
        let is_read = std::cell::Cell::new(matches!(case, Read | OfPage));
        let end = |hand: &Hand, work: &Work, _: u64| match work {
            Work::LookSlot { .. } if case == NoLook && !is_read.get() => None,
            Work::LookSlot { text: true, .. } => Some(End::SlotText(DiskSeen::Text(match case {
                News => news.clone(),
                _ => shown("B", 2),
            }))),
            Work::LookSlot { .. } => Some(End::LookSlot(SlotSeen::Stamp(match case {
                News => news.stamp,
                _ => slot.decided.0,
            }))),
            Work::Job(Job::TakeSlot(_)) => is_read.get().then(|| {
                let row = SlotRow {
                    decided: (news.stamp, TextHash::of(&news.text)),
                    ..slot.clone()
                };
                End::Job(Box::new(JobEnd {
                    after: Some(After {
                        changes: vec![RecordChange::Slot(row)],
                        ..After::default()
                    }),
                    ..JobEnd::default()
                }))
            }),
            // It decides nothing.
            Work::Job(Job::PageLost(_)) => {
                let given = hand.open[hand.position(PAGE_LOST)].given.as_ref();
                let slots = &given.expect("a job has its rows").holder_slots;
                assert_eq!(slots.len(), usize::from(case == OfPage), "{case:?}");
                Some(End::Job(Box::new(JobEnd {
                    seen: Some(gone()),
                    after: Some(After::default()),
                    ..JobEnd::default()
                })))
            }
            _ => with_the_second_file(work, false).or_else(|| Some(waits())),
        };
        // Less than the time limit of a look.
        goes_on(&mut hand, 9, end);
        assert_eq!(
            hand.started(PAGE_LOST) > 0,
            is_read.get(),
            "{case:?}\n{}",
            hand.table()
        );
        is_read.set(true);
        goes_on(&mut hand, 40, end);
        assert!(hand.started(PAGE_LOST) > 0, "{case:?}\n{}", hand.table());
    }
}

// Example, not a PBT: the order is the whole input. The second page is written
// again and again, and its text of now is no file that the listing missed.
#[test]
fn a_slot_that_came_after_the_proof_holds_no_other_page_back() {
    let mut loaded = beside_a_slot(Holds::Own);
    let slot = loaded.slots.remove(0);
    let mut hand = Hand::start(loaded);
    let written = shown("D", 4);
    let end = |_: &Hand, work: &Work, _: u64| match work {
        Work::LookSlot { .. } => None,
        Work::Look(path) if *path == second_file() => {
            Some(sees_page(DiskSeen::Text(written.clone())))
        }
        Work::Job(Job::TakeIn(path)) if *path == second_file() => {
            let second = FileRecord {
                file: second_file(),
                page: second_page(),
                ..record(&written)
            };
            Some(End::Job(Box::new(JobEnd {
                seen: Some(DiskSeen::Text(written.clone())),
                after: Some(After {
                    changes: vec![
                        RecordChange::Slot(slot.clone()),
                        RecordChange::Record(Arc::new(second)),
                    ],
                    ..After::default()
                }),
                ..JobEnd::default()
            })))
        }
        Work::Job(Job::PageLost(_)) => Some(End::Job(Box::new(JobEnd {
            seen: Some(gone()),
            after: Some(After::default()),
            ..JobEnd::default()
        }))),
        _ => with_the_second_file(work, false).or_else(|| Some(waits())),
    };
    let first = |hand: &Hand, work: &Work, seconds: u64| match work {
        Work::Look(_) => with_the_second_file(work, false),
        Work::Job(Job::TakeIn(_)) => Some(waits()),
        _ => end(hand, work, seconds),
    };
    goes_on(&mut hand, 9, first);
    let before = hand.started(PAGE_LOST);
    assert!(before > 0, "{}", hand.table());
    hand.event(Event::FileTouched(second_file()));
    goes_on(&mut hand, 18, end);
    assert!(!hand.sync.slots.is_empty(), "{}", hand.table());
    assert!(!hand.sync.not_known.is_empty(), "{}", hand.table());
    let with_slot = hand.started(PAGE_LOST);
    goes_on(&mut hand, 40, end);
    assert!(hand.started(PAGE_LOST) > with_slot, "{}", hand.table());
}

// All cases, not drawn ones: what became of the page whose text is in the slot
// of another page.
#[test]
fn a_slot_stays_until_the_page_of_its_text_has_a_file() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Page {
        HasItsFile,
        HasNoFile,
        LeftTheStore,
        /// It stays without a file, and the user is asked.
        IsAsked,
    }
    use Page::*;
    for case in [HasItsFile, HasNoFile, LeftTheStore, IsAsked] {
        let mut loaded = beside_a_slot(Holds::Other(page()));
        if case != HasItsFile {
            loaded.files.remove(0);
        }
        if case == IsAsked {
            loaded.no_file.push(NoFile {
                page: page(),
                why: WhyNoFile::GoneWithNews,
                base: record(&shown("A", 1)).base,
                lines: Default::default(),
                base_file: file(),
                store: None,
                state: Some(TextHash::of("A")),
            });
        }
        let decided = loaded.slots[0].decided.0;
        let mut hand = Hand::start(loaded);
        let mut pages = vec![second_page()];
        if case != LeftTheStore {
            pages.push(page());
        }
        hand.event(Event::FeedRestarted { pages });
        let end = |_: &Hand, work: &Work, _: u64| match work {
            Work::LookSlot { text: true, .. } => Some(End::SlotText(DiskSeen::Text(shown("B", 2)))),
            Work::LookSlot { .. } => Some(End::LookSlot(SlotSeen::Stamp(decided))),
            Work::RemoveSlot(_) => Some(End::RemoveSlot(SlotEnd::Removed)),
            _ => with_the_second_file(work, case == HasItsFile).or_else(|| Some(waits())),
        };
        goes_on(&mut hand, 590, end);
        assert_eq!(hand.started(REMOVE_SLOT), 0, "{case:?}\n{}", hand.table());
        goes_on(&mut hand, 700, end);
        let goes = usize::from(case != HasNoFile);
        assert_eq!(
            hand.started(REMOVE_SLOT),
            goes,
            "{case:?}\n{}",
            hand.table()
        );
    }
}

// Both cases, not drawn ones: the page gets its next file at a path that is
// free, or that another page got while the job ran.
#[test]
fn a_page_whose_new_path_is_taken_meanwhile_loses_the_name_with_a_note() {
    let free = FileKey::parse("c.org").expect("a path");
    for (path, notes) in [(free, 0), (second_file(), 1)] {
        let note = LineNote::OldTitle {
            page: page(),
            title: "name".into(),
        };
        let mut hand = Hand::start(beside_a_slot(Holds::Other(page())));
        let end = |_: &Hand, work: &Work, _: u64| match work {
            Work::LookSlot { text: true, .. } => Some(End::SlotText(DiskSeen::Text(shown("B", 2)))),
            Work::LookSlot { .. } => {
                let decided = slot_row("s", 0).decided.0;
                Some(End::LookSlot(SlotSeen::Stamp(decided)))
            }
            Work::Job(Job::PageLost(_)) => Some(End::Job(Box::new(JobEnd {
                seen: Some(gone()),
                after: Some(After {
                    changes: vec![
                        RecordChange::End {
                            file: file(),
                            page: page(),
                        },
                        RecordChange::Record(Arc::new(FileRecord {
                            file: path.clone(),
                            base: Base::None,
                            store: None,
                            ..record(&shown("A", 1))
                        })),
                    ],
                    name_goes: Some(note.clone()),
                    ..After::default()
                }),
                ..JobEnd::default()
            }))),
            _ => with_the_second_file(work, false).or_else(|| Some(waits())),
        };
        goes_on(&mut hand, 20, end);
        assert!(hand.started(PAGE_LOST) > 0, "{path:?}\n{}", hand.table());
        let owner = match notes {
            0 => page(),
            _ => second_page(),
        };
        assert_eq!(hand.sync.path_owner(&path), Some(owner), "{path:?}");
        assert_eq!(hand.sync.notes_next, vec![note; notes], "{path:?}");
    }
}

// All cases, not drawn ones: how long the looks at the slot take after a stop
// is the whole input. Holon stopped before it saved that the file of `page`
// came off the path of the second page. A listing can end before the slot is
// read.
#[test]
fn after_a_stop_a_slot_tells_that_holon_took_the_file_that_went_with_all() {
    let text = format!("page {}", page().as_str());
    let in_slot = shown(&text, 9);
    for late in [0, 1, 3] {
        let mut loaded = beside_a_slot(Holds::Own);
        let slot = loaded.slots[0].name.clone();
        loaded.files[1].open_write = Some(crate::record::OpenWrite {
            change: FileChange::Remove {
                path: second_file(),
                expect: shown("C", 3),
            },
            lines: BTreeSet::new(),
            slot,
        });
        let mut hand = Hand::start(loaded);
        let together =
            |n: &crate::notice::Notice| matches!(n.what, crate::notice::What::GoneTogether { .. });
        let end = |hand: &Hand, work: &Work, seconds: u64| {
            let told = hand.sync.notices();
            assert!(!told.iter().any(together), "{late}, {work:?}: {told:?}");
            match work {
                Work::LookSlot { .. } if seconds < late => None,
                Work::LookSlot { text: true, .. } => {
                    Some(End::SlotText(DiskSeen::Text(in_slot.clone())))
                }
                Work::Job(Job::TakeSlot(_)) => {
                    let given = hand.open[hand.position(TAKE_SLOT)].given.clone();
                    let row = given
                        .and_then(|given| given.slot)
                        .expect("a slot job has its slot");
                    let mut read = slot_was_read(row, &in_slot, hand.sync.format);
                    read.decided = (in_slot.stamp, TextHash::of(&in_slot.text));
                    Some(End::Job(Box::new(JobEnd {
                        after: Some(After {
                            changes: vec![RecordChange::Slot(read)],
                            ..After::default()
                        }),
                        ..JobEnd::default()
                    })))
                }
                Work::LookSlot { .. } => Some(End::LookSlot(SlotSeen::Stamp(in_slot.stamp))),
                Work::Scan { .. } => Some(End::Scan(Ok(Listing {
                    files: Vec::new(),
                    still: true,
                    unreadable: Vec::new(),
                }))),
                Work::Look(_) => Some(sees_page(gone())),
                _ => with_the_second_file(work, false).or_else(|| Some(waits())),
            }
        };
        goes_on(&mut hand, 12, end);
        let told = hand.sync.notices();
        assert!(
            !told.iter().any(together),
            "{late}: {told:?}\n{}",
            hand.table()
        );
        assert!(
            hand.sync.text_of(PROOF, VAULT, "at").is_some(),
            "{late}: no listing proved"
        );
    }
}

// Example, not a PBT: the order of the ends is the whole input. The write of
// `page` took the file of the second page off its path and hangs, and the
// listing finds no file.
#[test]
fn a_late_end_of_a_write_says_whose_file_did_not_go_with_all() {
    let mut loaded = beside_a_slot(Holds::Own);
    loaded.slots.clear();
    let mut hand = Hand::start(loaded);
    hand.event(page_changed(1));
    let there = |_: &Hand, work: &Work, _: u64| match work {
        Work::Job(Job::WriteOut(_)) => None,
        Work::SaveStore(_) => Some(End::SaveStore(Ok(ChangeNo(1)))),
        _ => with_the_second_file(work, true).or_else(|| Some(waits())),
    };
    goes_on(&mut hand, 3, there);
    assert!(!hand.running(WRITE_OUT).hung, "{}", hand.table());
    let empty = |_: &Hand, work: &Work, _: u64| match work {
        Work::Job(Job::WriteOut(_)) => None,
        Work::Scan { .. } => Some(End::Scan(Ok(Listing {
            files: Vec::new(),
            still: true,
            unreadable: Vec::new(),
        }))),
        Work::Look(_) => Some(sees_page(gone())),
        _ => with_the_second_file(work, false).or_else(|| Some(waits())),
    };
    hand.event(Event::FileTouched(second_file()));
    goes_on(&mut hand, 20, empty);
    let named = |hand: &Hand| {
        (hand.sync.notices().iter()).any(|n| {
            matches!(&n.what, crate::notice::What::GoneTogether { files, .. } if files.contains(&second_file()))
        })
    };
    assert!(named(&hand), "{:?}\n{}", hand.sync.notices(), hand.table());
    let before = hand.started(PAGE_LOST);
    let off = shown("C", 3);
    let read = (off.stamp, TextHash::of(&off.text));
    let end = End::Job(Box::new(JobEnd {
        opened_slot: Some(SlotRow {
            holds: Holds::Other(second_page()),
            read: Some(read),
            ..slot_row("s", 5)
        }),
        seen: Some(gone()),
        after: Some(After::default()),
        ..JobEnd::default()
    }));
    hand.end(WRITE_OUT, end);
    assert!(!named(&hand), "{:?}\n{}", hand.sync.notices(), hand.table());
    let looks = |hand: &Hand, work: &Work, _: u64| match work {
        Work::LookSlot { text: true, .. } => Some(End::SlotText(DiskSeen::Text(off.clone()))),
        Work::LookSlot { .. } => Some(End::LookSlot(SlotSeen::Stamp(off.stamp))),
        Work::Job(Job::TakeSlot(_)) => {
            let given = hand.open[hand.position(TAKE_SLOT)].given.clone();
            let row = given.and_then(|given| given.slot);
            let row = SlotRow {
                decided: read,
                ..row.expect("a slot job has its slot")
            };
            Some(End::Job(Box::new(JobEnd {
                after: Some(After {
                    changes: vec![RecordChange::Slot(row)],
                    ..After::default()
                }),
                ..JobEnd::default()
            })))
        }
        _ => empty(hand, work, 0),
    };
    goes_on(&mut hand, 30, looks);
    assert!(
        hand.started(PAGE_LOST) > before,
        "no file comes back\n{}",
        hand.table()
    );
}
