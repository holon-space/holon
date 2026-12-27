//! The saved values of deleted lines, from a start to the end of their day.

use holon_api::BlockWriteField;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::block::Block;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

use super::*;
use crate::record::RecordError;
use crate::store_port::LineNow;
use crate::store_port::Place;
use crate::store_port::StoreVersion;
use crate::store_port::StoreView;
use crate::store_port::StoredBlock;

#[derive(Debug, Clone)]
struct Case {
    /// ms from the deletion of each saved line to the start.
    ages: Vec<i64>,
    /// So many saves of the first ends fail.
    failed_saves: usize,
    /// So many lines that the first take-in deletes.
    deleted: usize,
    /// It makes each second saved line again.
    makes: bool,
    /// The save of the first ends lands after the first take-in, which deletes
    /// each second line of them again.
    late_ends: bool,
}

fn case() -> impl Strategy<Value = Case> {
    let age = prop_oneof![
        0..=2 * SLOT_OLD_WALL_MS,
        SLOT_OLD_WALL_MS - 2_000..=SLOT_OLD_WALL_MS + 1
    ];
    (
        prop::collection::vec(age, 0..40),
        0..3usize,
        0..40usize,
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(|(ages, failed_saves, deleted, makes, late_ends)| Case {
            ages,
            failed_saves,
            deleted,
            makes,
            late_ends,
        })
}

fn fixed() -> [Case; 5] {
    let ages = vec![0, SLOT_OLD_WALL_MS - 2_000, SLOT_OLD_WALL_MS + 1];
    let case = |ages: &[i64], failed_saves, deleted, makes, late_ends| Case {
        ages: ages.to_vec(),
        failed_saves,
        deleted,
        makes,
        late_ends,
    };
    [
        case(&ages, 1, 3, true, false),
        case(&ages[..2], 0, 0, false, false),
        case(&[], 0, 2, false, false),
        case(&ages[2..], 0, 0, false, true),
        case(&ages, 1, 3, true, true),
    ]
}

fn row(name: String, at: i64) -> Hidden {
    Hidden {
        moved_off: Vec::new(),
        back: false,
        line: EntityUri::block(&name),
        fields: Vec::new(),
        at: WallTime(at),
    }
}

type Lines = BTreeSet<LineId>;

/// The rows that the save that runs now ends.
fn ends(hand: &Hand) -> Lines {
    let changes = hand.open.iter().flat_map(|e| match &e.work {
        Work::SaveRecords(changes) => changes.as_slice(),
        _ => &[],
    });
    let ended = changes.filter_map(|c| match c {
        RecordChange::EndHidden { line, .. } => Some(line.clone()),
        _ => None,
    });
    ended.collect()
}

/// What the job of this kind that runs now got.
fn given(hand: &Hand, kind: &str) -> Lines {
    let effect = &hand.open[hand.position(kind)];
    let given = effect.given.as_ref().expect("a job has its input");
    given.hidden.keys().cloned().collect()
}

/// The job saves the rows with its mark.
fn tells(effect: &Effect, rows: &[Hidden]) {
    let given = effect.given.as_ref().expect("a job has its input");
    let mut begun = given.begun.lock().expect("no panic");
    begun.hidden.extend(rows.iter().cloned());
}

/// The write after a take-in, which finds the file as it is.
fn write_out(hand: &mut Hand, on_disk: &Shown, kept: &Lines) -> Result<(), TestCaseError> {
    prop_assert_eq!(&given(hand, WRITE_OUT), kept, "a write");
    hand.end(WRITE_OUT, synced(on_disk));
    hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
    Ok(())
}

fn check(case: &Case) -> Result<(), TestCaseError> {
    let (one, two) = (shown("A", 1), shown("B", 2));
    let rows: Vec<Hidden> = (case.ages.iter().enumerate())
        .map(|(n, age)| row(format!("saved-{n}"), -age))
        .collect();
    let mut hand = Hand::start(Loaded {
        hidden: rows.clone(),
        ..Loaded::default()
    });
    let wall = at(hand.clock).wall.0;
    let is_old = |h: &&Hidden| wall - h.at.0 > SLOT_OLD_WALL_MS;
    let line = |h: &Hidden| h.line.clone();
    let old: Lines = rows.iter().filter(is_old).map(line).collect();
    let mut kept: Lines = rows.iter().filter(|h| !is_old(h)).map(line).collect();
    hand.end(SCAN, listing(&[&one]));
    prop_assert_eq!(&ends(&hand), &old);
    if !old.is_empty() {
        for _ in 0..case.failed_saves {
            hand.end(
                SAVE_RECORDS,
                End::SaveRecords(Err(RecordError(Reason("no".into())))),
            );
            hand.clock += 60;
            hand.event(Event::Due);
            prop_assert_eq!(&ends(&hand), &old, "after a failed save");
        }
    }
    let late = case.late_ends && !old.is_empty();
    if late {
        kept.extend(old.iter().cloned());
    } else if !old.is_empty() {
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
    }
    hand.end(LOOK, sees_page(DiskSeen::Text(one.clone())));
    prop_assert_eq!(&given(&hand, TAKE_IN), &kept, "the first take-in");

    let wall = at(hand.clock).wall.0;
    let again = old.iter().filter(|_| late).step_by(2);
    let again: Vec<Hidden> = again
        .map(|line| Hidden {
            moved_off: Vec::new(),
            back: false,
            line: line.clone(),
            fields: Vec::new(),
            at: WallTime(wall),
        })
        .collect();
    let new: Vec<Hidden> = (0..case.deleted)
        .map(|n| row(format!("new-{n}"), wall))
        .chain(again)
        .collect();
    let made: Lines = (kept.difference(&old).step_by(2))
        .filter(|_| case.makes)
        .cloned()
        .collect();
    let End::Job(mut end) = synced(&one) else {
        unreachable!("a job ends as one")
    };
    tells(&hand.open[hand.position(TAKE_IN)], &new);
    let after = end.after.as_mut().expect("it ended well");
    let ended = (rows.iter().filter(|h| made.contains(&h.line))).map(|h| RecordChange::EndHidden {
        line: h.line.clone(),
        at: h.at,
    });
    after.changes.extend(ended);
    hand.end(TAKE_IN, End::Job(end));
    if late {
        prop_assert_eq!(&ends(&hand).intersection(&old).count(), &old.len());
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        kept.retain(|line| !old.contains(line));
    }
    hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
    kept.retain(|line| !made.contains(line));
    kept.extend(new.iter().map(line));
    write_out(&mut hand, &one, &kept)?;
    hand.event(Event::FileTouched(file()));
    hand.end(LOOK, sees_page(DiskSeen::Text(two.clone())));
    prop_assert_eq!(&given(&hand, TAKE_IN), &kept, "the second take-in");
    hand.end(TAKE_IN, synced(&two));
    hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
    write_out(&mut hand, &two, &kept)?;

    hand.clock += u64::try_from(SLOT_OLD_WALL_MS / 1_000 + 1).expect("fits");
    hand.event(Event::Due);
    hand.end(SCAN, listing(&[&two]));
    prop_assert_eq!(&ends(&hand), &kept, "a day later");
    Ok(())
}

#[test]
fn each_job_gets_the_saved_values_of_less_than_a_day_and_the_others_end() {
    for case in fixed() {
        check(&case).unwrap_or_else(|e| panic!("{case:?}: {e}"));
    }
    TestRunner::default()
        .run(&case(), |case| check(&case))
        .unwrap_or_else(|e| panic!("{e}"));
}

/// Each saved line: its age, and if a slot has it as pasted.
fn check_pasted(saved: &[(i64, bool)]) -> Result<(), TestCaseError> {
    let one = shown("A", 1);
    let rows: Vec<Hidden> = (saved.iter().enumerate())
        .map(|(n, (age, _))| row(format!("saved-{n}"), -age))
        .collect();
    let pasted = rows.iter().zip(saved).filter(|(_, (_, pasted))| *pasted);
    let pasted: Lines = pasted.map(|(h, _)| h.line.clone()).collect();
    let mut hand = Hand::start(Loaded {
        files: vec![record(&one)],
        hidden: rows.clone(),
        slots: vec![SlotRow {
            pasted: pasted.clone(),
            ..slot_row("s1", 0)
        }],
        ..Loaded::default()
    });
    let wall = at(hand.clock).wall.0;
    hand.end(SCAN, listing(&[&one]));
    let old = (rows.iter()).filter(|h| wall - h.at.0 > SLOT_OLD_WALL_MS);
    let old: Lines = old.map(|h| h.line.clone()).collect();
    prop_assert_eq!(ends(&hand), &old - &pasted);
    Ok(())
}

#[test]
fn the_values_of_a_line_that_a_slot_has_as_pasted_stay_for_more_than_a_day() {
    let old = SLOT_OLD_WALL_MS + 1;
    let fixed = [(old, true), (old, false), (0, true), (0, false)];
    check_pasted(&fixed).unwrap_or_else(|e| panic!("{fixed:?}: {e}"));
    let saved = prop::collection::vec((0..=2 * SLOT_OLD_WALL_MS, any::<bool>()), 0..20);
    TestRunner::default()
        .run(&saved, |saved| check_pasted(&saved))
        .unwrap_or_else(|e| panic!("{e}"));
}

/// Holon deleted `late` lines of one file. Before the save that says so ends,
/// a take-in of another file deletes each one of `newer` again, with a value
/// or without one.
fn check_late(late: usize, newer: &[(usize, bool)]) -> Result<(), TestCaseError> {
    let other = FileKey::parse("b.org").expect("a path");
    let second = PageId::parse("block:b").expect("an id");
    let of_other = |on_disk: &Shown| FileRecord {
        file: other.clone(),
        page: second.clone(),
        ..record(on_disk)
    };
    let (old, new) = (shown("A", 1), shown("B", 2));
    let first: Vec<Hidden> = (0..late).map(|n| row(format!("l{n}"), 1_000)).collect();
    let value = |has: bool| {
        has.then(|| {
            (
                BlockWriteField::parse("p").expect("a name"),
                Value::Integer(7),
            )
        })
    };
    let again: Vec<Hidden> = (newer.iter())
        .map(|(n, has)| Hidden {
            fields: value(*has).into_iter().collect(),
            ..row(format!("l{n}"), 2_000)
        })
        .collect();
    let mut want: BTreeMap<LineId, Hidden> =
        first.iter().map(|h| (h.line.clone(), h.clone())).collect();
    want.extend(again.iter().map(|h| (h.line.clone(), h.clone())));
    let mut hand = Hand::start(Loaded {
        files: vec![record(&old), of_other(&old)],
        ..Loaded::default()
    });
    let given = std::cell::RefCell::new(Vec::new());
    let (first_ended, other_ended) = (Cell::new(false), Cell::new(false));
    let changed = Cell::new(false);
    let end = |hand: &Hand, work: &Work, _: u64| {
        Some(match work {
            Work::Look(f) => sees_page(sees(Some(match changed.get() || *f == file() {
                true => &new,
                false => &old,
            }))),
            Work::Scan { .. } => End::Scan(Ok(Listing {
                files: [
                    (file(), &new),
                    (other.clone(), if changed.get() { &new } else { &old }),
                ]
                .map(|(file, on_disk)| Listed {
                    file,
                    stamp: on_disk.stamp,
                    kind: ListedKind::Page,
                })
                .to_vec(),
                still: true,
                ..Listing::default()
            })),
            Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(1))),
            Work::SaveRecords(changes) => {
                let is_late = |c: &RecordChange| matches!(c, RecordChange::Hidden(_));
                if changes.iter().any(is_late) && !other_ended.get() {
                    return None;
                }
                End::SaveRecords(Ok(()))
            }
            Work::Job(job) => {
                let effect = hand.open.iter().find(|e| std::ptr::eq(&e.work, work));
                let hidden = &effect?.given.as_ref()?.hidden;
                given.borrow_mut().push((**hidden).clone());
                match job {
                    Job::TakeIn(f) if *f == other => {
                        other_ended.set(true);
                        tells(effect?, &again);
                        saves(&new, of_other(&new))
                    }
                    Job::TakeIn(_) => {
                        let End::Job(mut end) = synced(&new) else {
                            unreachable!("a job ends as one")
                        };
                        if !first_ended.replace(true) {
                            let rows = first.iter().cloned().map(RecordChange::Hidden);
                            end.after
                                .as_mut()
                                .expect("it ended well")
                                .changes
                                .extend(rows);
                        }
                        End::Job(end)
                    }
                    _ => waits(),
                }
            }
            other => panic!("{other:?} has no reason to run"),
        })
    };
    goes_on(&mut hand, 2, end);
    prop_assert!(first_ended.get() && !other_ended.get(), "{}", hand.table());
    changed.set(true);
    hand.event(Event::FileTouched(other.clone()));
    goes_on(&mut hand, 20, end);
    prop_assert!(other_ended.get(), "{}", hand.table());
    hand.event(page_changed(1));
    goes_on(&mut hand, 40, end);
    let given = given.borrow();
    prop_assert_eq!(given.last().expect("a job ran"), &want);
    Ok(())
}

#[test]
fn a_late_row_without_values_leaves_the_newer_row_of_its_line() {
    for newer in [&[(0, true)][..], &[(0, false)], &[], &[(1, true)]] {
        check_late(1, newer).unwrap_or_else(|e| panic!("{newer:?}: {e}"));
    }
    let newer = prop::collection::btree_map(0..6usize, any::<bool>(), 0..6);
    TestRunner::default()
        .run(&(1..6usize, newer), |(late, newer)| {
            check_late(late, &Vec::from_iter(newer))
        })
        .unwrap_or_else(|e| panic!("{e}"));
}

/// The take-in of a.org saved the row of a line with its mark and never ends.
/// The take-in of b.org ends a row of this line that is so many ms newer, or
/// none.
fn check_told(ended: Option<i64>) {
    let other = FileKey::parse("b.org").expect("a path");
    let texts = [1, 2, 3, 4].map(|n| shown(&format!("T{n}"), n));
    let of_other = |on_disk: &Shown| FileRecord {
        file: other.clone(),
        page: PageId::parse("block:b").expect("an id"),
        ..record(on_disk)
    };
    let mut hand = Hand::start(Loaded {
        files: vec![record(&texts[0]), of_other(&texts[0])],
        ..Loaded::default()
    });
    let told = row("l1".into(), at(1).wall.0);
    let line = told.line.clone();
    let of_line = |now: Option<LineNow>| StoreView {
        pages: Vec::new(),
        lines: now.map(|now| (line.clone(), now)).into_iter().collect(),
        version: StoreVersion(String::new()),
        holds: Vec::new(),
        has_shares: false,
        older_than_known: false,
    };
    let (gone, lives) = (
        of_line(Some(LineNow::Deleted)),
        of_line(Some(LineNow::NotReachable(Box::new(StoredBlock {
            block: Block::new_text(line.clone(), EntityUri::block("c"), "w"),
            place: Place {
                parent: EntityUri::block("c"),
                after: None,
            },
        })))),
    );
    let shows = Cell::new(0);
    let (known, ends) = (
        std::cell::RefCell::new(Vec::new()),
        std::cell::RefCell::new(Vec::new()),
    );
    let end = |hand: &Hand, work: &Work, _: u64| {
        let on_disk = |f: &FileKey| &texts[if *f == other { shows.get() } else { 1 }];
        Some(match work {
            Work::Look(f) => sees_page(sees(Some(on_disk(f)))),
            Work::Scan { .. } => End::Scan(Ok(Listing {
                files: [file(), other.clone()]
                    .map(|file| Listed {
                        stamp: on_disk(&file).stamp,
                        file,
                        kind: ListedKind::Page,
                    })
                    .to_vec(),
                still: true,
                ..Listing::default()
            })),
            Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(1))),
            Work::SaveRecords(changes) => {
                let of_age = changes.iter().filter_map(|c| match c {
                    RecordChange::EndHidden { at, .. } => Some(at.0),
                    _ => None,
                });
                ends.borrow_mut().extend(of_age);
                End::SaveRecords(Ok(()))
            }
            Work::Job(Job::TakeIn(f)) if *f == other => {
                let effect = hand.open.iter().find(|e| std::ptr::eq(&e.work, work));
                let given = effect?.given.as_ref()?;
                let unsure = given.unsure.lock().expect("no panic");
                let of = |view| unsure.hidden(&given.hidden, view).contains_key(&line);
                known.borrow_mut().push([of(&gone), of(&lives)]);
                let now = on_disk(f);
                let mut changes = vec![RecordChange::Record(Arc::new(of_other(now)))];
                let ended = ended.filter(|_| shows.get() == 1);
                changes.extend(ended.map(|newer| RecordChange::EndHidden {
                    line: line.clone(),
                    at: WallTime(told.at.0 + newer),
                }));
                End::Job(Box::new(JobEnd {
                    seen: Some(DiskSeen::Text(now.clone())),
                    after: Some(After {
                        changes,
                        ..After::default()
                    }),
                    ..JobEnd::default()
                }))
            }
            Work::Job(Job::TakeIn(_)) => return None,
            Work::Job(_) => waits(),
            other => panic!("{other:?} has no reason to run"),
        })
    };
    goes_on(&mut hand, 2, end);
    tells(
        &hand.open[hand.position(TAKE_IN)],
        std::slice::from_ref(&told),
    );
    let takes_in = |hand: &mut Hand, seconds: u64| {
        shows.set(shows.get() + 1);
        hand.event(Event::FileTouched(other.clone()));
        goes_on(hand, hand.clock + seconds, end);
    };
    takes_in(&mut hand, 20);
    assert!(hand.running(TAKE_IN).hung, "{}", hand.table());
    let first = std::mem::take(&mut *known.borrow_mut());
    assert_eq!(first, [[true, false]], "{ended:?}");
    takes_in(&mut hand, 5);
    ends.borrow_mut().clear();
    let stays = ended.is_none_or(|newer| newer < 0);
    let second = std::mem::take(&mut *known.borrow_mut());
    assert_eq!(second, [[stays, false]], "{ended:?}");
    hand.clock += u64::try_from(SLOT_OLD_WALL_MS / 1_000 + 1).expect("fits");
    let until = hand.clock + 20;
    goes_on(&mut hand, until, end);
    let of_age = std::mem::take(&mut *ends.borrow_mut());
    assert_eq!(of_age.contains(&told.at.0), stays, "{ended:?}: {of_age:?}");
    takes_in(&mut hand, 5);
    let third = std::mem::take(&mut *known.borrow_mut());
    assert_eq!(third, [[false, false]], "{ended:?}");
}

// Not a PBT: these are all orders of the two rows.
#[test]
fn the_row_of_a_job_that_hangs_is_told_until_it_ends() {
    for ended in [None, Some(-1), Some(0), Some(1)] {
        check_told(ended);
    }
}
