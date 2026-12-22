//! Increment 4: retry, run and abandon timers on an injected clock, with a
//! count bound per run (ADR 0032 §9 NET-run.a).
//!
//! Twin: `HOLON_NET_TWIN=no-count-bound` retries without the count bound.
//!
//! `StepAtDue` steps around the executor's `next_due` (#1462); [`Driver`]
//! checks it against a copy of the model.

use std::time::Duration;

use exec_support::AtDue;
use exec_support::Driver;
use exec_support::Spec;
use exec_support::Transition;
use exec_support::bind;
use exec_support::content;
use exec_support::tally::Tally;
use exec_support::text;
use holon_net::exec::Body;
use holon_net::exec::Cause;
use holon_net::exec::Class;
use holon_net::exec::EffectResult;
use holon_net::exec::Output;
use holon_net::exec::Payload;
use holon_net::exec::Place;
use holon_net::exec::Receiver;
use holon_net::exec::Subject;
use holon_net::exec::Trigger;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;
use proptest_state_machine::ReferenceStateMachine;
use proptest_state_machine::StateMachineTest;
use proptest_state_machine::prop_state_machine;

use crate::exec_support;

const APP: &str = "app";
const MAX_ATTEMPTS: u32 = 3;
const ABANDON: Duration = Duration::from_secs(3);

/// Turso gets three attempts two seconds apart inside a 20 s run; its failure
/// and timeout ports both feed Loro.
fn net() -> Spec {
    Spec::default()
        .place("Want", Class::Process)
        .place("TursoReady", Class::Process)
        .place("TursoDown", Class::Process)
        .place("LoroReady", Class::Process)
        .transition(
            Transition::new(
                "MakeTursoReady",
                Trigger::Auto,
                bind!(|r, s| {
                    let url = r.text("Want", s, "url")?;
                    Some(content(&[("url", text(&url))]))
                }),
                Body::Effectful(Receiver::Keyed),
            )
            .reads("Want")
            .inhibits("TursoReady")
            .inhibits("TursoDown")
            .inhibits("LoroReady")
            .retry(Duration::from_secs(2), MAX_ATTEMPTS)
            .run_timer(Duration::from_secs(20))
            .abandon(ABANDON)
            .on_failure("TursoDown")
            .on_timeout("TursoDown"),
        )
        .transition(
            Transition::new(
                "MakeLoroReady",
                Trigger::Auto,
                bind!(|_r, _s| Some(content(&[]))),
                Body::pure(|s, _| Ok(vec![Output::new("LoroReady", s, content(&[]))])),
            )
            .consumes("TursoDown"),
        )
}

#[derive(Clone, Debug)]
enum Op {
    Tick(u64),
    Done,
    FailRetryable,
    Unknown,
    /// A new `Want` url: new input during a pending backoff fires at once.
    NewUrl(u8),
    StepAtDue(At),
    /// A new url one abandon timer before the run timer ends, so that both
    /// fall due at once; then the step at the due time.
    AlignWithRunTimer,
    /// `LoroReady` comes while a retry pause waits and inhibits the job, so
    /// the pause ends with nothing to fire; then the step at the due time.
    InhibitInRetryPause,
}

#[derive(Clone, Copy, Debug)]
enum At {
    Due(AtDue),
    /// A new url comes this long after the due time, then the step.
    OtherFirst(Duration),
}

const ABANDON_EARLIEST: &str = "abandon is the earliest timer";
const RUN_EARLIEST: &str = "the run timer is the earliest timer";
const RETRY_EARLIEST: &str = "the retry pause is the earliest timer";
const TWO_AT_ONCE: &str = "two timers due at once";
const RETRY_FIRES_NOTHING: &str = "a retry pause ends and nothing fires";
const NONE_WITH_EFFECT: &str = "no due time while an effect is unanswered";
const OTHER_FIRST: &str = "a call comes after the due time, before the step";

const DUE_DRAWS: &[&str] = &[
    ABANDON_EARLIEST,
    RUN_EARLIEST,
    RETRY_EARLIEST,
    TWO_AT_ONCE,
    RETRY_FIRES_NOTHING,
    NONE_WITH_EFFECT,
    OTHER_FIRST,
];

thread_local! {
    static TALLY: Tally = Tally::default();
}

fn bump(draw: &'static str) {
    TALLY.with(|t| t.bump(draw));
}

fn step_at_due(d: &mut Driver, at: At) {
    if d.exec().next_due().is_none() && !d.pending.is_empty() {
        bump(NONE_WITH_EFFECT);
    }
    match at {
        At::Due(at) => {
            let requested = d.requests.len();
            let Some(fired) = d.step_at_due(at) else {
                return;
            };
            if let AtDue::Exact = at {
                for (kind, draw) in [
                    ("abandon", ABANDON_EARLIEST),
                    ("run timer", RUN_EARLIEST),
                    ("retry pause", RETRY_EARLIEST),
                ] {
                    if fired.contains(&kind) {
                        bump(draw);
                    }
                }
                if fired.len() >= 2 {
                    bump(TWO_AT_ONCE);
                }
                if fired.contains(&"retry pause") && d.requests.len() == requested {
                    bump(RETRY_FIRES_NOTHING);
                }
            }
        }
        At::OtherFirst(by) => {
            let Some(due) = d.exec().next_due() else {
                return;
            };
            d.now = due + by;
            d.write("Want", APP, content(&[("url", text("libsql://other"))]))
                .expect("the net quiesces");
            d.step().expect("the net quiesces");
            bump(OTHER_FIRST);
        }
    }
}

fn align_with_run_timer(d: &mut Driver) {
    let run_ends = d
        .model()
        .timer_dues()
        .into_iter()
        .find(|(kind, _)| *kind == "run timer");
    let Some((_, end)) = run_ends else { return };
    let Some(at) = end.checked_sub(ABANDON).filter(|at| *at >= d.now) else {
        return;
    };
    d.now = at;
    d.step().expect("the net quiesces");
    new_url(d, "aligned");
    step_at_due(d, At::Due(AtDue::Exact));
}

fn inhibit_in_retry_pause(d: &mut Driver) {
    if d.model().retry_pending().is_empty() {
        return;
    }
    d.write("LoroReady", APP, content(&[]))
        .expect("the net quiesces");
    step_at_due(d, At::Due(AtDue::Exact));
}

fn new_url(d: &mut Driver, url: &str) {
    d.write(
        "Want",
        APP,
        content(&[("url", text(&format!("libsql://{url}")))]),
    )
    .expect("the net quiesces");
}

fn at() -> impl Strategy<Value = At> {
    // Whole seconds, like `Tick`, so that two timers can fall on one time.
    let by = || (1u64..4).prop_map(Duration::from_secs);
    prop_oneof![
        3 => Just(At::Due(AtDue::Exact)),
        2 => Just(At::Due(AtDue::Before)),
        1 => by().prop_map(|by| At::Due(AtDue::After(by))),
        1 => by().prop_map(At::OtherFirst),
    ]
}

struct Ref;

impl ReferenceStateMachine for Ref {
    type State = ();
    type Transition = Op;

    fn init_state() -> BoxedStrategy<()> {
        Just(()).boxed()
    }

    fn transitions(_: &()) -> BoxedStrategy<Op> {
        prop_oneof![
            (1u64..5).prop_map(Op::Tick),
            Just(Op::Done),
            Just(Op::FailRetryable),
            Just(Op::Unknown),
            (0u8..3).prop_map(Op::NewUrl),
            at().prop_map(Op::StepAtDue),
            Just(Op::AlignWithRunTimer),
            Just(Op::InhibitInRetryPause),
        ]
        .boxed()
    }

    fn apply(state: (), _: &Op) {
        state
    }
}

struct Test;

impl StateMachineTest for Test {
    type SystemUnderTest = Driver;
    type Reference = Ref;

    fn init_test(_: &()) -> Driver {
        let mut d = Driver::new(net());
        d.write("Want", APP, content(&[("url", text("libsql://local"))]))
            .expect("the net quiesces");
        d
    }

    fn apply(mut d: Driver, _: &(), op: Op) -> Driver {
        match op {
            Op::StepAtDue(at) => {
                step_at_due(&mut d, at);
                Ok(())
            }
            Op::AlignWithRunTimer => {
                align_with_run_timer(&mut d);
                Ok(())
            }
            Op::InhibitInRetryPause => {
                inhibit_in_retry_pause(&mut d);
                Ok(())
            }
            Op::Tick(secs) => d.tick(secs),
            Op::Done => d.complete_oldest(|req| {
                EffectResult::Done(vec![Output::new("TursoReady", &req.subject, content(&[]))])
            }),
            Op::FailRetryable => {
                d.complete_oldest(|_| EffectResult::Failed(Cause::retryable("connection refused")))
            }
            Op::Unknown => {
                d.complete_oldest(|_| EffectResult::Unknown(Cause::definite("connection reset")))
            }
            Op::NewUrl(n) => d.write(
                "Want",
                APP,
                content(&[("url", text(&format!("libsql://{n}")))]),
            ),
        }
        .expect("the net quiesces");
        d
    }

    fn check_invariants(d: &Driver, _: &()) {
        let tokens = d.exec().tokens();
        assert!(
            tokens.token("TursoReady", APP).is_none() || tokens.token("LoroReady", APP).is_none(),
            "one_backend: both TursoReady and LoroReady hold a token"
        );
    }
}

prop_state_machine! {
    #[test]
    fn retries_stay_within_the_count_bound(sequential 1..40 => Test);
}

/// The ops of the state machine with a tally of the due-time draws.
#[test]
fn steps_at_the_next_due_time() {
    let run = |ops: Vec<Op>| {
        let mut d = Test::init_test(&());
        for op in ops {
            d = Test::apply(d, &(), op);
            Test::check_invariants(&d, &());
        }
    };
    run(vec![Op::FailRetryable, Op::InhibitInRetryPause]);
    TestRunner::new(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(
        &prop::collection::vec(Ref::transitions(&()), 1..40),
        |ops| {
            run(ops);
            Ok(())
        },
    )
    .unwrap_or_else(|e| panic!("{e}"));
    TALLY.with(|t| t.assert_drawn(DUE_DRAWS));
}

/// A run spans Open → Settled (NET-run.a): a firing while the run is
/// unsettled is an attempt of the same run, under the same run timer.
#[test]
fn a_firing_in_an_unsettled_run_shares_its_timer() {
    let net = Spec::default()
        .place("Doc", Class::Process)
        .place("TimedOut", Class::Process)
        .transition(
            Transition::new(
                "Publish",
                Trigger::Auto,
                bind!(|r, s| {
                    let title = r.text("Doc", s, "title")?;
                    Some(content(&[("title", text(&title))]))
                }),
                Body::Effectful(Receiver::None),
            )
            .reads("Doc")
            .run_timer(Duration::from_secs(20))
            .on_timeout("TimedOut"),
        );
    let mut d = Driver::new(net);
    d.write("Doc", APP, content(&[("title", text("v1"))]))
        .expect("the net quiesces");
    d.complete_oldest(|_| EffectResult::Unknown(Cause::definite("connection reset")))
        .expect("the net quiesces");
    d.tick(10).expect("the net quiesces");
    d.write("Doc", APP, content(&[("title", text("v2"))]))
        .expect("the net quiesces");
    assert_eq!(
        d.requests_of("Publish").count(),
        2,
        "v2 fires a second attempt"
    );

    d.tick(11).expect("the net quiesces");
    assert!(
        d.exec().tokens().token("TimedOut", APP).is_some(),
        "run_spans_its_attempts: the run timer of the first firing did not fire at 21 s"
    );
}

/// An external call quiesces only its own consequences: a due timer waits
/// for `step` (#192).
#[test]
fn an_external_call_never_fires_a_due_timer() {
    let net = Spec::default()
        .place("Doc", Class::Process)
        .place("Other", Class::Process)
        .place("TimedOut", Class::Process)
        .transition(
            Transition::new(
                "Publish",
                Trigger::Auto,
                bind!(|r, s| {
                    let title = r.text("Doc", s, "title")?;
                    Some(content(&[("title", text(&title))]))
                }),
                Body::Effectful(Receiver::None),
            )
            .reads("Doc")
            .run_timer(Duration::from_secs(20))
            .on_timeout("TimedOut"),
        );
    let mut d = Driver::new(net);
    d.write("Doc", APP, content(&[("title", text("v1"))]))
        .expect("the net quiesces");
    d.now += Duration::from_secs(21);
    d.write("Other", APP, content(&[]))
        .expect("the net quiesces");
    assert!(
        d.exec().tokens().token("TimedOut", APP).is_none(),
        "the write fired the due run timer"
    );
    d.step().expect("the net quiesces");
    assert!(
        d.exec().tokens().token("TimedOut", APP).is_some(),
        "step fires the due run timer"
    );
}

/// A pending retry backoff is the one token of `<T>.RetryPending`, due at the
/// retry; the place empties when the retry fires (#192).
#[test]
fn a_backoff_holds_one_retry_pending_token() {
    let mut d = Driver::new(net());
    d.write("Want", APP, content(&[("url", text("libsql://local"))]))
        .expect("the net quiesces");
    d.complete_oldest(|_| EffectResult::Failed(Cause::retryable("connection refused")))
        .expect("the net quiesces");
    let place = Place::retry_pending("MakeTursoReady");
    let tokens = d.exec().tokens();
    assert_eq!(
        tokens.subjects(&place),
        [Subject::new(APP)],
        "one RetryPending token during the backoff"
    );
    assert_eq!(
        tokens.token(&place, APP).expect("listed").payload,
        Payload::RetryPending {
            due: Duration::from_secs(2)
        },
        "due when the backoff ends"
    );
    d.tick(2).expect("the net quiesces");
    assert_eq!(
        d.exec().tokens().subjects(&place),
        Vec::<Subject>::new(),
        "RetryPending empties when the retry fires"
    );
    assert_eq!(
        d.requests_of("MakeTursoReady").count(),
        2,
        "the retry fired"
    );
}
