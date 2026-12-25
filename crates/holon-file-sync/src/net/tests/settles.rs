//! A write whose read-back does not count: a program can still write into the
//! page.

use super::*;

/// All cases, not drawn ones: if an event of the file brings an early look, and
/// if the page changes in Holon meanwhile.
#[test]
fn the_last_look_comes_one_second_after_a_write_beside_a_program_that_writes() {
    let (old, half) = (shown("A", 1), shown("half", 3));
    for touched in [false, true] {
        for edited in [false, true] {
            let case = format!("touched {touched}, edited {edited}");
            let opened = FileRecord {
                open_write: Some(crate::record::OpenWrite {
                    change: FileChange::Exchange {
                        path: file(),
                        expect: old.clone(),
                        text: "C".into(),
                    },
                    lines: BTreeSet::new(),
                    slot: SlotName("s1".into()),
                }),
                ..record(&old)
            };
            let mut hand = Hand::start(Loaded {
                files: vec![record(&old)],
                ..Loaded::default()
            });
            hand.end(LOOK, sees_page(DiskSeen::Text(old.clone())));
            hand.end(SCAN, listing(&[&old]));
            hand.event(page_changed(1));
            hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(1))));
            hand.end(
                WRITE_OUT,
                End::Job(Box::new(JobEnd {
                    opened_slot: row_of_open_write(&opened, at(1), &Words),
                    opened: Some(opened.clone()),
                    seen: None,
                    after: Some(After {
                        changes: vec![RecordChange::Record(Arc::new(opened))],
                        ..After::default()
                    }),
                    ..JobEnd::default()
                })),
            );
            hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
            let looks = hand.started(LOOK);
            if touched {
                hand.event(Event::FileTouched(file()));
                hand.end(LOOK, sees_page(DiskSeen::Text(half.clone())));
            }
            if edited {
                hand.event(page_changed(2));
                hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(2))));
            }
            let started = |hand: &Hand| {
                let jobs = (hand.started(TAKE_IN), hand.started(WRITE_OUT));
                (hand.started(LOOK), jobs)
            };
            let early = looks + usize::from(touched);
            assert_eq!(started(&hand), (early, (0, 1)), "{case}\n{}", hand.table());
            hand.clock += 1;
            hand.event(Event::Due);
            assert_eq!(hand.started(LOOK), early + 1, "{case}\n{}", hand.table());
        }
    }
}
