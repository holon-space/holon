//! A reader that falls behind the condition bus ends with the same set as the
//! bus.

use std::collections::BTreeMap;
use std::sync::Arc;

use futures::FutureExt;
use holon_conditions::Condition;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionChange;
use holon_conditions::ConditionKey;
use holon_conditions::ConditionKind;
use holon_conditions::condition_follower::ConditionFollower;
use proptest::prelude::*;

#[derive(Debug, Clone)]
enum Step {
    /// Task `subject` waits for the missing block `target`.
    Raise {
        subject: usize,
        target: usize,
    },
    Clear {
        subject: usize,
    },
    /// The reader takes at most this many changes.
    Read(usize),
}

fn check(steps: &[Step]) {
    let bus = Arc::new(ConditionBus::new());
    let mut follower = ConditionFollower::new(Arc::clone(&bus));
    let mut shown: BTreeMap<String, Condition> = BTreeMap::new();
    for step in steps.iter().chain([&Step::Read(usize::MAX)]) {
        match step {
            Step::Raise { subject, target } => bus.emit(Condition {
                subject: subject.to_string(),
                reason: ConditionKind::RequiredTargetMissing {
                    targets: vec![target.to_string()],
                },
            }),
            Step::Clear { subject } => bus.clear(&ConditionKey {
                subject: subject.to_string(),
                kind: ConditionKind::REQUIRED_TARGET_MISSING,
            }),
            Step::Read(most) => {
                for _ in 0..*most {
                    match follower.next().now_or_never() {
                        Some(ConditionChange::Raised(condition)) => {
                            shown.insert(condition.subject.clone(), condition);
                        }
                        Some(ConditionChange::Cleared(key)) => {
                            let old = shown.remove(&key.subject);
                            assert!(old.is_some(), "cleared {key:?}, which was not shown");
                        }
                        None => break,
                    }
                }
            }
        }
    }
    let mut current = bus.current();
    current.sort_by(|a, b| a.subject.cmp(&b.subject));
    assert_eq!(Vec::from_iter(shown.into_values()), current);
}

#[test]
fn a_burst_of_200_and_its_end() {
    let raise = |subject| Step::Raise { subject, target: 0 };
    let clear = |subject| Step::Clear { subject };
    let mut steps: Vec<Step> = (0..200).map(raise).collect();
    check(&steps);
    steps.push(Step::Read(usize::MAX));
    steps.extend((0..200).map(clear));
    check(&steps);
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        60 => (0..100_usize, 0..2_usize)
            .prop_map(|(subject, target)| Step::Raise { subject, target }),
        40 => (0..100_usize).prop_map(|subject| Step::Clear { subject }),
        1 => (0..200_usize).prop_map(Step::Read),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn the_reader_ends_with_the_set_of_the_bus(
        steps in prop::collection::vec(step(), 0..600),
    ) {
        check(&steps);
    }
}
