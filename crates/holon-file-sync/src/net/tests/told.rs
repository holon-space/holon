//! SLOTTOLD1987: a text that stands only in a slot is told, whatever holds its
//! take-in back.

use std::cell::RefCell;

use super::*;
use crate::notice::About;
use crate::record::LostSlot;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Way {
    /// Holon deleted the page, and its open removal waits for a proof that a
    /// cloud placeholder holds back for ever.
    RemovedBesidePlaceholder,
    /// The same with a folder that cannot be listed.
    RemovedBesideClosedFolder,
    /// The text has no page id, and no listing after it comes back.
    LostIdAndListingsHang,
    /// The slot has no row, and the page of a new file is not loaded.
    LostRowBesideWaitingFile,
    /// The slot has no row, its file is newer than its record, and the take-in
    /// of that file does not end.
    LostRowBesideOlderRecord,
    /// The slot has no row, and no listing comes back.
    LostRowAndListingsHang,
    /// Each take-in fails, and that of a newer text does not end. The first
    /// one tells the text before its time, so a newer text can come while that
    /// time is not over.
    TakeInFails,
    /// The same, but a take-in ends without a decision. No failure stands, so
    /// nothing but the text itself keeps the notice.
    TakeInDecidesNothing,
    /// A program saves all the time until the latest take-in, which lasts so
    /// many seconds.
    Taken(u64),
}

/// A text can be told this long after it came: the time of the rule, and the
/// look that finds it.
const TOLD_AFTER: u64 = 11;

fn other() -> FileKey {
    FileKey::parse("b.org").expect("a path")
}

fn slot() -> SlotName {
    SlotName("s1".into())
}

fn loaded(way: Way) -> Loaded {
    use Way::*;
    let own = shown("A", 1);
    let mut loaded = Loaded {
        files: vec![record(&own)],
        slots: vec![slot_row("s1", 0)],
        ..Loaded::default()
    };
    match way {
        RemovedBesidePlaceholder | RemovedBesideClosedFolder => {
            loaded.files[0].open_write = Some(crate::record::OpenWrite {
                change: FileChange::Remove {
                    path: file(),
                    expect: own,
                },
                lines: BTreeSet::new(),
                slot: slot(),
            });
        }
        LostRowBesideWaitingFile | LostRowBesideOlderRecord | LostRowAndListingsHang => {
            loaded.slots.clear();
            loaded.lost_slots = vec![LostSlot {
                name: slot(),
                now: DiskSeen::Text(shown("N", 5)),
            }];
        }
        LostIdAndListingsHang | TakeInFails | TakeInDecidesNothing | Taken(_) => {}
    }
    loaded
}

/// `again`: the second at which the window saves one more time into the slot.
fn goes(way: Way, again: Option<u64>) {
    use Way::*;
    let own = shown("A", 1);
    let removed = matches!(way, RemovedBesidePlaceholder | RemovedBesideClosedFolder);
    let has_row = !matches!(
        way,
        LostRowBesideWaitingFile | LostRowBesideOlderRecord | LostRowAndListingsHang
    );
    let in_file = match way {
        LostRowBesideOlderRecord => shown("C", 3),
        _ => own.clone(),
    };
    let mut hand = Hand::start(loaded(way));
    let lost_id = Cell::new(false);
    let text_at = |second: u64| match way {
        Taken(_) => shown("N", 5 + second.min(4)),
        _ if again.is_some_and(|again| second >= again) => shown("M", 9),
        _ => shown("N", 5),
    };
    let newer_seen = Cell::new(false);
    let slot_jobs = RefCell::new(0);
    let end = |hand: &Hand, work: &Work, runs: u64| {
        let text = text_at(hand.clock);
        Some(match work {
            Work::Look(at) if *at == file() && removed => sees_page(sees(None)),
            Work::Look(at) if *at == file() => sees_page(DiskSeen::Text(in_file.clone())),
            Work::Look(_) => End::Look {
                disk: DiskSeen::Text(shown("C", 3)),
                names: Some(Names::Page(Some(PageId::parse("block:b").expect("an id")))),
            },
            Work::Scan { .. } if way == LostRowAndListingsHang || lost_id.get() => return None,
            Work::Scan { .. } => {
                let at = |file, stamp, kind| Listed { file, stamp, kind };
                let mut files = Vec::new();
                if !removed {
                    files.push(at(file(), in_file.stamp, ListedKind::Page));
                }
                match way {
                    RemovedBesidePlaceholder => {
                        files.push(at(other(), shown("C", 3).stamp, ListedKind::Placeholder));
                    }
                    LostRowBesideWaitingFile => {
                        files.push(at(other(), shown("C", 3).stamp, ListedKind::Page));
                    }
                    _ => {}
                }
                let closed = (way == RemovedBesideClosedFolder).then(|| UnreadableFolder {
                    folder: "closed".into(),
                    reason: Reason("no right".into()),
                });
                End::Scan(Ok(Listing {
                    files,
                    still: true,
                    unreadable: Vec::from_iter(closed),
                    ..Listing::default()
                }))
            }
            Work::LookSlot { .. } => {
                newer_seen.set(again.is_some_and(|again| hand.clock >= again));
                End::LookSlot(SlotSeen::Stamp(text.stamp))
            }
            Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(1))),
            Work::SaveRecords(_) => End::SaveRecords(Ok(())),
            Work::Job(Job::TakeSlot(_)) => {
                if matches!(way, Taken(lasts) if runs < lasts) {
                    return None;
                }
                if matches!(way, TakeInFails | TakeInDecidesNothing) && newer_seen.get() {
                    return None;
                }
                *slot_jobs.borrow_mut() += 1;
                if way == TakeInFails {
                    return Some(End::Job(Box::new(JobEnd {
                        failed: Some(Reason("no".into())),
                        ..JobEnd::default()
                    })));
                }
                if way == TakeInDecidesNothing {
                    return Some(End::Job(Box::new(JobEnd {
                        after: Some(After::default()),
                        ..JobEnd::default()
                    })));
                }
                let given = hand.open[hand.position(TAKE_SLOT)].given.clone();
                let row = given.and_then(|given| given.slot.clone());
                let row = row.expect("a slot job has its slot");
                let this = (text.stamp, TextHash::of(&text.text));
                let mut end = JobEnd::default();
                let mut after = After::default();
                if way == LostIdAndListingsHang {
                    lost_id.set(true);
                    end.slot_lost_id = Some(this);
                } else {
                    let taken = SlotRow {
                        decided: this,
                        ..row
                    };
                    after.changes.push(RecordChange::Slot(taken));
                }
                end.after = Some(after);
                End::Job(Box::new(end))
            }
            Work::Job(Job::TakeIn(_)) if way == LostRowBesideOlderRecord => return None,
            Work::Job(Job::TakeIn(_)) => End::Job(Box::new(JobEnd {
                seen: Some(DiskSeen::Text(shown("C", 3))),
                after: Some(After::default()),
                ..JobEnd::default()
            })),
            Work::Job(_) => waits(),
            other => panic!("{way:?}: {other:?} has no reason to run"),
        })
    };
    let case = format!("{way:?}, again {again:?}");
    let mut told_before = false;
    // The core looks at the slot late when it did not change for long.
    for second in 2..150 {
        goes_on(&mut hand, second, end);
        let what = What::TextWaitsInSlot(slot());
        let notices = hand.sync.notices();
        let told: Vec<_> = notices.iter().filter(|n| n.what == what).collect();
        let at = format!("{case}, second {second}: {notices:?}");
        if matches!(way, Taken(_)) {
            assert!(told.is_empty(), "needless, {at}\n{}", hand.table());
            continue;
        }
        // A guard that lets the text go ends the wait.
        let not_stored = matches!(
            way,
            LostIdAndListingsHang | TakeInFails | TakeInDecidesNothing
        );
        if *slot_jobs.borrow() > 0 && !not_stored {
            assert!(removed, "{at}");
            assert!(told.is_empty(), "stored, {at}\n{}", hand.table());
            continue;
        }
        if second > TOLD_AFTER || told_before {
            assert_eq!(told.len(), 1, "{at}\n{}", hand.table());
            let about = match has_row {
                true => About::Page(page()),
                false => About::Vault,
            };
            assert_eq!(told[0].about, about, "{at}");
        }
        told_before |= !told.is_empty();
    }
    if matches!(way, Taken(_)) {
        assert!(*slot_jobs.borrow() > 0, "{case}\n{}", hand.table());
    }
}

/// Assures that no cause keeps the notice back, that a newer text in the slot
/// does not take it away, and that a text that is stored in its ordinary time
/// never has one. All ways, not drawn ones: they are a closed list.
#[test]
fn a_text_that_stands_only_in_a_slot_is_told() {
    use Way::*;
    for way in [
        RemovedBesidePlaceholder,
        RemovedBesideClosedFolder,
        LostIdAndListingsHang,
        LostRowBesideWaitingFile,
        LostRowBesideOlderRecord,
        LostRowAndListingsHang,
        TakeInFails,
        TakeInDecidesNothing,
    ] {
        for again in [None, Some(4), Some(8), Some(14), Some(60)] {
            goes(way, again);
        }
    }
    for lasts in [0, 4, 9] {
        goes(Taken(lasts), None);
    }
}

/// NEWFILEATREMOVEDPATH1987, both inputs: the removal of the file is open. A
/// text at the path is a new page only when the path was free before it came.
/// One that was there all the time only lost its id, so it keeps its page.
#[test]
fn a_text_without_an_id_beside_a_removal_is_a_new_page_only_after_a_free_path() {
    for free in [false, true] {
        let mut hand = Hand::start(loaded(Way::RemovedBesidePlaceholder));
        if free {
            hand.sync.came_after_it.insert(file(), 0);
        }
        let given = hand.sync.given(Some(&file()), None);
        assert_eq!(given.gone_together.is_some(), free, "free {free}");
    }
}
