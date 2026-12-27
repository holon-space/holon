//! A text that was read and refused, and whose file goes.

use super::*;
use crate::record::Cause;

/// Ends each call at the time of now, and [`TAKE_IN`] with `job`. The number of
/// take-ins that started since `before`.
fn starts_at_once(hand: &mut Hand, before: usize, job: &dyn Fn(Option<Shown>) -> End) -> usize {
    for _ in 0..30 {
        let Some(effect) = hand.open.first() else {
            break;
        };
        let call = hand.sync.running[&effect.id].transition.to_string();
        let read = effect
            .given
            .as_ref()
            .and_then(|given| given.read_before.clone());
        let end = match call.as_str() {
            TAKE_IN => job(read),
            LOOK => sees_page(gone()),
            SCAN | PROVE_SCAN => listing(&[]),
            SAVE_STORE => End::SaveStore(Ok(ChangeNo(1))),
            SAVE_RECORDS => End::SaveRecords(Ok(())),
            _ => waits(),
        };
        hand.end(&call, end);
    }
    hand.started(TAKE_IN) - before
}

fn gone() -> DiskSeen {
    DiskSeen::Gone(crate::file_port::GoneProof { folder: "".into() })
}

fn waits() -> End {
    End::Job(Box::new(JobEnd {
        path: Some(file()),
        seen: Some(gone()),
        after: Some(After::default()),
        ..JobEnd::default()
    }))
}

/// Assures that the refused text of a file that went goes to one job, which can
/// keep its words, and that no job starts again without a pause: also when the
/// job cannot decide, as beside a store that nobody can read.
// All cases, not drawn ones: the cause and the end of the job are the whole
// input.
#[test]
fn a_refused_text_whose_file_went_starts_at_most_two_take_ins() {
    let read = shown("B", 2);
    let no_page = Cause::NoPage(Reason("no".into()));
    for cause in [Cause::CutInLetter, no_page, Cause::Emptied] {
        for fails in [false, true] {
            let case = format!("{cause:?}, fails {fails}");
            let there = match cause {
                Cause::CutInLetter => DiskSeen::CutInLetter(read.clone()),
                _ => DiskSeen::Text(read.clone()),
            };
            let mut hand = Hand::start(Loaded {
                files: vec![record(&shown("A", 1))],
                ..Loaded::default()
            });
            hand.end(LOOK, sees_page(there.clone()));
            hand.end(SCAN, listing(&[&read]));
            let refused = FileRecord {
                refusal: Some(crate::record::Refusal {
                    cause: cause.clone(),
                    saw: Some(TextHash::of("B")),
                    names: Default::default(),
                    page: None,
                }),
                ..record(&shown("A", 1))
            };
            let end = JobEnd {
                path: Some(file()),
                seen: Some(there),
                after: Some(After {
                    changes: vec![RecordChange::Record(Arc::new(refused))],
                    ..After::default()
                }),
                ..JobEnd::default()
            };
            hand.end(TAKE_IN, End::Job(Box::new(end)));
            saves_end(&mut hand);
            hand.event(Event::FileTouched(file()));
            hand.end(LOOK, sees_page(gone()));
            let copies = std::cell::Cell::new(0);
            // The look can start the first of them.
            let running = (hand.open.iter())
                .filter(|e| &*hand.sync.running[&e.id].transition == TAKE_IN)
                .count();
            let before = hand.started(TAKE_IN) - running;
            let starts = starts_at_once(&mut hand, before, &|given| match given {
                Some(_) if fails => End::Job(Box::new(JobEnd {
                    path: Some(file()),
                    seen: Some(gone()),
                    failed: Some(Reason("nobody can read the store".into())),
                    ..JobEnd::default()
                })),
                Some(text) => {
                    copies.set(copies.get() + 1);
                    keeps_copy(&text)
                }
                None => waits(),
            });
            assert!(
                (1..=2).contains(&starts),
                "{case}: {starts}\n{}",
                hand.table()
            );
            assert_eq!(
                copies.get(),
                usize::from(!fails),
                "{case}\n{}",
                hand.table()
            );
        }
    }
}
