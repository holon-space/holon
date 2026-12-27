//! A page as Holon ships it needs no file, whatever happens beside it.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Happens {
    /// The page as Holon ships it is new in the store.
    Ships,
    /// The boot seed writes the page again.
    ShipsAgain,
    /// Another page is new, and its path is not free.
    OtherWaits,
    /// A file that a look saw goes.
    FileGoes,
    /// A file is touched, and the vault is listed.
    Listed,
}

fn orders(left: &[Happens]) -> Vec<Vec<Happens>> {
    if left.is_empty() {
        return vec![Vec::new()];
    }
    let with_first = |first: &Happens| {
        let rest: Vec<_> = left.iter().copied().filter(|h| h != first).collect();
        let mut out = orders(&rest);
        out.iter_mut().for_each(|order| order.insert(0, *first));
        out
    };
    left.iter().flat_map(with_first).collect()
}

fn other() -> PageId {
    PageId::parse("block:other").expect("an id")
}

fn changes(hand: &mut Hand, no: u64, page: PageId) {
    hand.event(Event::StoreChanged {
        doc: StoreDoc::Global,
        no: ChangeNo(no),
        pages: vec![page],
        from_device: false,
    });
}

/// Ends each job that runs; the first writes of the shipped page.
fn end_jobs(hand: &mut Hand, no: u64, other_absent: bool) -> usize {
    let mut writes = 0;
    while let Some(at) = (hand.open.iter()).position(|e| matches!(e.work, Work::Job(_))) {
        let subject = hand.sync.running[&hand.open[at].id].subject.clone();
        let of_page = subject.starts_with("block:");
        let ships = subject == page().as_str();
        writes += usize::from(ships);
        let end = JobEnd {
            page_seen: of_page.then(|| crate::job::PageSeen {
                page: page_id(&subject),
                absent: !ships && other_absent,
                damaged: None,
            }),
            as_shipped: ships,
            seen: Some(DiskSeen::Gone(crate::file_port::GoneProof {
                folder: String::new(),
            })),
            after: Some(After::default()),
            ..JobEnd::default()
        };
        let id = hand.open.remove(at).id;
        hand.event(Event::Ended(id, Ended(End::Job(Box::new(end)))));
    }
    while runs(hand, SAVE_STORE) {
        hand.end(SAVE_STORE, End::SaveStore(Ok(ChangeNo(no))));
    }
    writes
}

fn file_goes(hand: &mut Hand) {
    let file = FileKey::parse("goes.org").expect("a path");
    hand.event(Event::FileTouched(file.clone()));
    while !runs(hand, LOOK) {
        hand.clock += 1;
        assert!(hand.clock < 1_000, "no look\n{}", hand.table());
        hand.event(Event::Due);
    }
    let half = DiskSeen::CutInLetter(shown("half", 5));
    hand.end(LOOK, sees_page(half));
    let seen = hand.sync.text_of(ON_DISK, file.as_str(), "seen");
    assert!(
        seen.is_some_and(|s| s.starts_with("cut:")),
        "{}",
        hand.table()
    );
    hand.event(Event::FileTouched(file));
    disk_for_one_second(hand, false);
}

/// Each order of a start, not drawn ones, with each job ended at once or only
/// after all of it.
#[test]
fn a_shipped_page_owes_no_file_in_any_order_of_a_start() {
    use Happens::*;
    let (mut stands_still, mut tried_again) = (BTreeSet::new(), BTreeSet::new());
    for all in [
        &[Ships, ShipsAgain, Listed][..],
        &[Ships, ShipsAgain, OtherWaits, FileGoes, Listed],
    ] {
        for order in orders(all) {
            for held in [false, true] {
                let case = format!("{order:?}, held {held}");
                let mut hand = Hand::start(Loaded::default());
                let mut no = 0;
                for happens in &order {
                    match happens {
                        Ships | ShipsAgain => {
                            no += 1;
                            changes(&mut hand, no, page());
                        }
                        OtherWaits => {
                            no += 1;
                            changes(&mut hand, no, other());
                        }
                        FileGoes => file_goes(&mut hand),
                        Listed => disk_for_one_second(&mut hand, true),
                    }
                    if !held {
                        end_jobs(&mut hand, no, false);
                    }
                }
                end_jobs(&mut hand, no, false);
                for second in 0..70 {
                    disk_for_one_second(&mut hand, second % 7 == 0);
                    if end_jobs(&mut hand, no, false) > 0 {
                        tried_again.insert(case.clone());
                    }
                }
                if order.contains(&OtherWaits) {
                    assert!(!hand.sync.at_rest(), "{case}: the other page waits");
                    no += 1;
                    changes(&mut hand, no, other());
                    end_jobs(&mut hand, no, true);
                }
                for _ in 0..3 {
                    disk_for_one_second(&mut hand, false);
                    end_jobs(&mut hand, no, true);
                }
                if hand.sync.not_at_rest().is_some() {
                    stands_still.insert(case.clone());
                }
                no += 1;
                changes(&mut hand, no, page());
                assert_eq!(
                    end_jobs(&mut hand, no, true),
                    1,
                    "{case}: a change is looked at"
                );
            }
        }
    }
    assert!(
        stands_still.is_empty() && tried_again.is_empty(),
        "{} cases do not come to rest, first {:?}; {} try again, first {:?}",
        stands_still.len(),
        stands_still.first(),
        tried_again.len(),
        tried_again.first()
    );
}
