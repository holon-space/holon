//! What the net keeps when nothing waits and nothing runs.

use proptest::prelude::*;
use proptest::test_runner::TestRunner;

use super::*;

/// The page changed in Holon, or its file outside.
#[derive(Clone, Copy, Debug)]
enum Edit {
    Page,
    File,
}

/// Ends each call well, until none runs.
fn rests(hand: &mut Hand, on_disk: &Shown, store: u64) {
    for _ in 0..50 {
        let Some(effect) = hand.open.first() else {
            return;
        };
        let end = match &effect.work {
            Work::Scan { .. } => listing(&[on_disk]),
            Work::Look(_) => sees_page(DiskSeen::Text(on_disk.clone())),
            Work::Job(Job::TakeIn(_) | Job::WriteOut(_)) => synced(on_disk),
            Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(store))),
            Work::SaveRecords(_) => End::SaveRecords(Ok(())),
            other => panic!("not for one page: {other:?}"),
        };
        let id = hand.open.remove(0).id;
        hand.event(Event::Ended(id, Ended(end)));
    }
    panic!("the net does not come to rest\n{}", hand.table());
}

/// Assures that the memory of a program that runs for days does not grow with
/// the edits: no settled call stays in the executor.
#[test]
fn the_number_of_edits_changes_no_number_of_entries_at_rest() {
    let check = |edits: &[Edit]| {
        let mut on_disk = shown("A", 1);
        let mut hand = Hand::start(Loaded {
            files: vec![record(&on_disk)],
            ..Loaded::default()
        });
        rests(&mut hand, &on_disk, 0);
        let entries = |hand: &Hand| hand.sync.exec.occurrences().count();
        let before = entries(&hand);
        for (no, edit) in (1..).zip(edits) {
            let jobs = |hand: &Hand| hand.started(TAKE_IN) + hand.started(WRITE_OUT);
            let started = jobs(&hand);
            on_disk = shown(&format!("text {no}"), no + 1);
            hand.event(match edit {
                Edit::Page => page_changed(no),
                Edit::File => Event::FileTouched(file()),
            });
            rests(&mut hand, &on_disk, no);
            assert!(jobs(&hand) > started, "{edit:?} {no} starts no job");
        }
        assert_eq!(entries(&hand), before, "after {} edits", edits.len());
    };
    for number in [200, 2_000] {
        check(&[Edit::Page, Edit::File].repeat(number / 2));
    }
    let edit = prop_oneof![Just(Edit::Page), Just(Edit::File)];
    TestRunner::default()
        .run(&prop::collection::vec(edit, 0..60), |edits| {
            check(&edits);
            Ok(())
        })
        .unwrap();
}
