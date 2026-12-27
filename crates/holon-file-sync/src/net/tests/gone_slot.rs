//! The slot of a take-in is gone when the job reads it.

use std::cell::RefCell;

use super::*;

/// The seconds in which the slot was looked at after its job, and those in
/// which a take-in of the page started. The file of the page has a new text,
/// which waits for the slot.
fn after_the_job(slot_gone: bool) -> (Vec<u64>, Vec<u64>, u64) {
    let new = shown("N", 9);
    let news = shown("C", 5);
    let other = slot_row("s2", 0);
    let mut hand = Hand::start(Loaded {
        files: vec![record(&shown("A", 1))],
        slots: vec![slot_row("s1", 0), other.clone()],
        ..Loaded::default()
    });
    let job = Cell::new(None);
    let looks = RefCell::new(Vec::new());
    let take_ins = RefCell::new(Vec::new());
    goes_on(&mut hand, 60, |hand, work, _| {
        let now = hand.clock;
        Some(match work {
            Work::Look(_) => sees_page(sees(Some(&new))),
            Work::Scan { .. } => listing(&[&new]),
            Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(1))),
            Work::SaveRecords(_) => End::SaveRecords(Ok(())),
            // The look at s1 that is due 1 s after its news comes before the
            // job, so the next one is far away.
            Work::LookSlot { slot, .. } if slot.0 == "s2" && now < 5 => return None,
            Work::LookSlot { slot, .. } if slot.0 == "s2" => {
                End::LookSlot(SlotSeen::Stamp(other.decided.0))
            }
            Work::LookSlot { .. } => {
                looks.borrow_mut().extend(job.get().map(|_: u64| now));
                End::LookSlot(if slot_gone && job.get().is_some() {
                    SlotSeen::Empty
                } else {
                    SlotSeen::Stamp(news.stamp)
                })
            }
            Work::Job(Job::TakeSlot(_)) => {
                assert_eq!(
                    job.replace(Some(now)),
                    None,
                    "a second job\n{}",
                    hand.table()
                );
                let mut after = After::default();
                if !slot_gone {
                    after.changes.push(RecordChange::Slot(SlotRow {
                        decided: (news.stamp, TextHash::of(&news.text)),
                        ..slot_row("s1", 0)
                    }));
                }
                End::Job(Box::new(JobEnd {
                    slot_gone,
                    after: Some(after),
                    ..JobEnd::default()
                }))
            }
            Work::Job(Job::TakeIn(_)) => {
                take_ins.borrow_mut().push(now);
                synced(&new)
            }
            Work::Job(_) => waits(),
            _ => return None,
        })
    });
    let job = job.get().expect("the slot had news");
    (looks.take(), take_ins.take(), job)
}

/// Assures that the page does not wait minutes for a slot that is gone. Not
/// drawn: the slot is gone or there.
#[test]
fn a_slot_that_its_take_in_finds_gone_holds_the_page_back_no_longer() {
    let (looks, take_ins, job) = after_the_job(true);
    assert_eq!(looks, [job], "looks, take-ins {take_ins:?}");
    assert!(
        take_ins.first().is_some_and(|at| *at <= job + 2),
        "job {job}, take-ins {take_ins:?}"
    );
    let (looks, take_ins, _) = after_the_job(false);
    assert!(
        looks.is_empty(),
        "the slot is there: {looks:?}, {take_ins:?}"
    );
}
