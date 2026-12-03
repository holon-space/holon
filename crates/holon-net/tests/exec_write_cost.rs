//! A write costs the executor the bindings of the subject it wrote: the L0
//! agenda keeps across the bind of every quiesce round, and the disclosure
//! decides only the pairs L0 evaluated again.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use holon_net::exec::Body;
use holon_net::exec::Class;
use holon_net::exec::Content;
use holon_net::exec::Executor;
use holon_net::exec::Output;
use holon_net::exec::TransitionDef;
use holon_net::exec::Trigger;
use proptest::prelude::*;

const NOW: Duration = Duration::ZERO;

/// Per auto transition, the subjects (by index) its binding accepts; every
/// transition consumes `In`. Subjects `0..n` are written first, then `n`.
#[derive(Clone, Debug)]
struct Case {
    accepts: Vec<Vec<bool>>,
}

fn arb_case() -> impl Strategy<Value = Case> {
    (2usize..=10).prop_flat_map(|n| {
        prop::collection::vec(prop::collection::vec(any::<bool>(), n + 1), 1..=3)
            .prop_map(|accepts| Case { accepts })
    })
}

fn subject(i: usize) -> String {
    format!("s{i}")
}

fn check(case: &Case) -> Result<(), TestCaseError> {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut net = holon_net::exec::new_net()
        .place("In", Class::Process)
        .place("Out", Class::Process);
    for (i, accepts) in case.accepts.iter().enumerate() {
        let (log, accepts) = (log.clone(), accepts.clone());
        net = net.transition(
            TransitionDef::new(
                &format!("T{i}"),
                Trigger::Auto,
                Arc::new(move |_, s| {
                    log.lock().unwrap().push(s.to_string());
                    let i: usize = s.to_string()[1..].parse().unwrap();
                    accepts[i].then(Content::new)
                }),
                Body::pure(|s, _| Ok(vec![Output::new("Out", s, Content::new())])),
            )
            .consumes("In"),
        );
    }
    let mut exec = Executor::new(net).unwrap();
    let n = case.accepts[0].len() - 1;
    for i in 0..n {
        drop(exec.write("In", &subject(i), Content::new(), NOW).unwrap());
    }
    log.lock().unwrap().clear();
    drop(exec.write("In", &subject(n), Content::new(), NOW).unwrap());
    let called = log.lock().unwrap().clone();
    prop_assert!(
        called.iter().all(|s| *s == subject(n)),
        "a write on {} called the bindings of {:?}",
        subject(n),
        called
    );
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn a_write_calls_the_bindings_of_its_subject_only(case in arb_case()) {
        check(&case)?;
    }
}
