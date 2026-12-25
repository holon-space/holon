//! Each row on the screen has the words of the bus about its block, and a row
//! that is gone leaves nothing behind.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::pin::pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::Context;
use std::task::Wake;

use futures::FutureExt;
use futures::Stream;
use futures_signals::signal::SignalExt;
use holon_conditions::Condition;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionKey;
use holon_conditions::ConditionKind;
use holon_frontend::row_notices::RowNotice;
use holon_frontend::row_notices::RowNotices;
use proptest::prelude::*;

/// All kinds with a place on the row, then one that belongs elsewhere.
const KINDS: usize = 4;
const ON_THE_ROW: usize = 3;

fn reason(kind: usize) -> ConditionKind {
    let others = vec!["block:other".to_string()];
    match kind {
        0 => ConditionKind::RequiredTargetMissing { targets: others },
        1 => ConditionKind::RequiredTargetWithoutState { targets: others },
        2 => ConditionKind::RequirementCircle { members: others },
        3 => ConditionKind::SnapshotSaveFailed("disk full".to_string()),
        _ => unreachable!("{KINDS} kinds"),
    }
}

#[derive(Debug, Clone)]
enum Step {
    Raise {
        block: usize,
        kind: usize,
    },
    Clear {
        block: usize,
        kind: usize,
    },
    /// One more row shows the block.
    Come(usize),
    /// The oldest row of the block goes.
    Go(usize),
    /// The holder reads all that the bus has for it.
    Feed,
}

fn check(steps: &[Step]) {
    let bus = Arc::new(ConditionBus::new());
    let notices = Arc::new(RowNotices::default());
    let mut follow = pin!(Arc::clone(&notices).follow(Arc::clone(&bus)));
    let mut raised: BTreeSet<(usize, usize)> = BTreeSet::new();
    let mut fed = raised.clone();
    let mut rows: HashMap<usize, Vec<Arc<RowNotice>>> = HashMap::new();
    for step in steps.iter().chain([&Step::Feed]) {
        match *step {
            Step::Raise { block, kind } => {
                raised.insert((block, kind));
                bus.emit(Condition {
                    subject: block.to_string(),
                    reason: reason(kind),
                });
            }
            Step::Clear { block, kind } => {
                raised.remove(&(block, kind));
                bus.clear(&ConditionKey {
                    subject: block.to_string(),
                    kind: reason(kind).condition_kind(),
                });
            }
            Step::Come(block) => rows
                .entry(block)
                .or_default()
                .push(notices.listen(&block.to_string())),
            Step::Go(block) => {
                if let Some(shown) = rows.get_mut(&block) {
                    shown.remove(0);
                    if shown.is_empty() {
                        rows.remove(&block);
                    }
                }
            }
            Step::Feed => {
                assert!(follow.as_mut().now_or_never().is_none());
                fed = raised.clone();
            }
        }
        for (block, shown) in &rows {
            let expected: BTreeSet<&str> = (0..ON_THE_ROW)
                .filter(|kind| fed.contains(&(*block, *kind)))
                .map(|kind| reason(kind).profile().label())
                .collect();
            for row in shown {
                let words = row.words.get_cloned();
                assert_eq!(words.lines().count(), expected.len(), "{words:?}");
                assert_eq!(BTreeSet::from_iter(words.lines()), expected, "row {block}");
            }
        }
        assert_eq!(notices.listeners(), rows.len());
    }
}

#[test]
fn each_kind_reaches_a_row_that_was_there_and_one_that_comes_later() {
    for kind in 0..KINDS {
        check(&[
            Step::Come(0),
            Step::Raise { block: 0, kind },
            Step::Raise { block: 1, kind },
            Step::Feed,
            Step::Come(1),
            Step::Clear { block: 0, kind },
            Step::Clear { block: 1, kind },
        ]);
    }
}

#[test]
fn a_burst_of_200_and_its_end() {
    let raise = |block| Step::Raise { block, kind: 0 };
    let clear = |block| Step::Clear { block, kind: 0 };
    let mut steps: Vec<Step> = (0..200).map(Step::Come).collect();
    steps.extend((0..200).map(raise));
    steps.push(Step::Feed);
    steps.extend((0..200).map(clear));
    check(&steps);
}

fn step() -> impl Strategy<Value = Step> {
    let blocks = 0..60_usize;
    prop_oneof![
        40 => (blocks.clone(), 0..KINDS).prop_map(|(block, kind)| Step::Raise { block, kind }),
        25 => (blocks.clone(), 0..KINDS).prop_map(|(block, kind)| Step::Clear { block, kind }),
        15 => blocks.clone().prop_map(Step::Come),
        10 => blocks.prop_map(Step::Go),
        1 => Just(Step::Feed),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn each_row_has_the_words_of_the_bus(steps in prop::collection::vec(step(), 0..600)) {
        check(&steps);
    }
}

/// The last reference to a notice can go on any thread, also while the holder
/// writes to it. Not drawn: only the thread schedule varies.
#[test]
fn rows_that_come_and_go_beside_the_feed_leave_no_listener() {
    let bus = Arc::new(ConditionBus::new());
    let notices = Arc::new(RowNotices::default());
    let mut follow = pin!(Arc::clone(&notices).follow(Arc::clone(&bus)));
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| (0..20_000).for_each(|_| drop(notices.listen("0"))));
        }
        for _ in 0..5_000 {
            bus.emit(Condition {
                subject: "0".to_string(),
                reason: reason(0),
            });
            bus.clear(&ConditionKey {
                subject: "0".to_string(),
                kind: reason(0).condition_kind(),
            });
            assert!(follow.as_mut().now_or_never().is_none());
        }
    });
    assert_eq!(notices.listeners(), 0);
}

/// A row that goes as soon as its words change.
struct GoesOnWake(Mutex<Option<Arc<RowNotice>>>);

impl Wake for GoesOnWake {
    fn wake(self: Arc<Self>) {
        self.0.lock().unwrap().take();
    }
}

/// The holder writes the words and then has the last reference itself. Not
/// drawn: it is one order of events, which the threads above seldom meet. A
/// holder that drops it under its own lock never returns.
#[test]
fn a_row_that_goes_while_the_holder_writes_its_words_leaves_no_listener() {
    let bus = Arc::new(ConditionBus::new());
    let notices = Arc::new(RowNotices::default());
    let mut follow = pin!(Arc::clone(&notices).follow(Arc::clone(&bus)));
    let row = notices.listen("0");
    let mut words = pin!(row.words.signal_cloned().to_stream());
    let goes = Arc::new(GoesOnWake(Mutex::new(Some(row))));
    let waker = Arc::clone(&goes).into();
    let mut cx = Context::from_waker(&waker);
    assert!(words.as_mut().poll_next(&mut cx).is_ready());
    assert!(words.as_mut().poll_next(&mut cx).is_pending());

    bus.emit(Condition {
        subject: "0".to_string(),
        reason: reason(0),
    });
    assert!(follow.as_mut().now_or_never().is_none());
    assert!(goes.0.lock().unwrap().is_none());
    assert_eq!(notices.listeners(), 0);
}
