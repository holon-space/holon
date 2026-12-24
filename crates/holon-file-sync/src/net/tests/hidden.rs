//! The saved values of deleted lines, from a start to the end of their day.

use holon_api::BlockWriteField;
use holon_api::EntityUri;
use holon_api::Value;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

use super::*;
use crate::record::RecordError;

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
    end.hidden = new.clone();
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
                unreadable: Vec::new(),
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
                        let End::Job(end) = saves(&new, of_other(&new)) else {
                            unreachable!("a job ends as one")
                        };
                        End::Job(Box::new(JobEnd {
                            hidden: again.clone(),
                            ..*end
                        }))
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
