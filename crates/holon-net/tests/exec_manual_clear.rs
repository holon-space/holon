//! A manual firing on a subject clears that subject's failure marks, so a
//! definite failure stops the subject only until a person acts (ADR 0032 §9
//! NET-mark.a). The mark of a parked attempt stays: its effect may have
//! happened.
//!
//! The net is the shape of `nets/work-runtime.yaml` without the pool: every
//! waiting token has the same content, so a new one has the failed run's
//! mark key.

use std::collections::BTreeMap;
use std::time::Duration;

use exec_support::Driver;
use exec_support::Spec;
use exec_support::Transition;
use exec_support::bind;
use exec_support::content;
use holon_net::exec::Body;
use holon_net::exec::Cause;
use holon_net::exec::Class;
use holon_net::exec::Content;
use holon_net::exec::EffectResult;
use holon_net::exec::FireError;
use holon_net::exec::OccurrenceId;
use holon_net::exec::Output;
use holon_net::exec::Place;
use holon_net::exec::Receiver;
use holon_net::exec::Subject;
use holon_net::exec::Trigger;
use holon_net::exec::WhyNot;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

use crate::exec_support;

const SUBJECTS: [&str; 2] = ["a", "b"];
const MANUAL: [&str; 2] = ["Continue", "Handoff"];

fn empty(_: &mut dyn exec_support::Reads, _: &Subject) -> Option<Content> {
    Some(Content::new())
}

fn net() -> Spec {
    Spec::default()
        .fifo("Waiting", Class::Process)
        .place("Job", Class::Process)
        .place("Stalled", Class::Process)
        .register("Agent", Class::Process)
        .transition(
            Transition::new(
                "StartJob",
                Trigger::Auto,
                bind!(empty),
                Body::Effectful(Receiver::None),
            )
            .consumes("Waiting")
            .inhibits("Job")
            .on_failure("Stalled"),
        )
        .transition(
            Transition::new(
                "JobEnded",
                Trigger::Auto,
                bind!(empty),
                Body::pure(|_, _| Ok(vec![])),
            )
            .consumes("Job"),
        )
        .transition(
            Transition::new(
                "Stalled",
                Trigger::Auto,
                bind!(empty),
                Body::pure(|s, _| Ok(vec![Output::new("Stalled", s, Content::new())])),
            )
            .reads("Agent")
            .inhibits("Stalled")
            .inhibits("Job"),
        )
        .transition(
            Transition::new(
                "Continue",
                Trigger::Manual,
                bind!(empty),
                Body::pure(|s, _| Ok(vec![Output::new("Waiting", s, Content::new())])),
            )
            .consumes("Stalled"),
        )
        .transition(
            Transition::new(
                "Handoff",
                Trigger::Manual,
                bind!(empty),
                Body::Effectful(Receiver::Keyed),
            )
            .consumes("Stalled")
            .retry(Duration::from_secs(60), 3),
        )
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Outcome {
    Done,
    Failed,
    Unknown,
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Enqueue(usize),
    Agent(usize),
    /// The runner answers the pending StartJob of the subject.
    Job(usize, Outcome),
    /// The runner answers the pending Handoff of the subject.
    HandoffResult(usize, bool),
    Manual(usize, usize),
    Tick,
}

fn op() -> impl Strategy<Value = Op> {
    let s = 0..SUBJECTS.len();
    prop_oneof![
        s.clone().prop_map(Op::Enqueue),
        s.clone().prop_map(Op::Agent),
        (
            s.clone(),
            prop::sample::select(vec![Outcome::Done, Outcome::Failed, Outcome::Unknown])
        )
            .prop_map(|(s, o)| Op::Job(s, o)),
        (s.clone(), any::<bool>()).prop_map(|(s, ok)| Op::HandoffResult(s, ok)),
        (s, 0..MANUAL.len()).prop_map(|(s, m)| Op::Manual(s, m)),
        Just(Op::Tick),
    ]
}

struct Run {
    d: Driver,
    occurrences: usize,
}

impl Run {
    fn marks(&self) -> BTreeMap<(String, String), String> {
        self.d
            .exec()
            .marks()
            .map(|(t, s, m)| {
                (
                    (t.to_string(), s.as_str().to_string()),
                    m.cause.text.clone(),
                )
            })
            .collect()
    }

    fn parked(&self, transition: &str, s: &str) -> bool {
        self.d
            .exec()
            .tokens()
            .token(Place::outcome_unknown(transition).as_str(), s)
            .is_some()
    }

    fn starts_in_flight(&self, s: &str) -> usize {
        self.d
            .exec()
            .in_flight()
            .filter(|(_, t, subject, _)| *t == "StartJob" && subject.as_str() == s)
            .count()
    }

    fn answer(&mut self, transition: &str, s: &str, result: EffectResult) {
        let Some(i) = self
            .d
            .pending
            .iter()
            .position(|r| &*r.transition == transition && r.subject.as_str() == s)
        else {
            return;
        };
        let req = self.d.pending.remove(i).expect("found above");
        self.d
            .complete(req.attempt, result)
            .unwrap_or_else(|e| panic!("complete {transition}/{s}: {e}"));
    }

    fn apply(&mut self, op: Op) -> Result<(), TestCaseError> {
        let before = self.marks();
        let mut fired_on = None;
        match op {
            Op::Enqueue(i) => self
                .d
                .write("Waiting", SUBJECTS[i], Content::new())
                .unwrap_or_else(|e| panic!("enqueue: {e}")),
            Op::Agent(i) => self
                .d
                .write("Agent", SUBJECTS[i], content(&[]))
                .unwrap_or_else(|e| panic!("agent: {e}")),
            Op::Job(i, outcome) => {
                let s = SUBJECTS[i];
                let result = match outcome {
                    Outcome::Done => EffectResult::Done(vec![Output::new(
                        "Job",
                        &Subject::new(s),
                        Content::new(),
                    )]),
                    Outcome::Failed => EffectResult::Failed(Cause::definite("gate exit 1")),
                    Outcome::Unknown => EffectResult::Unknown(Cause::definite("gate killed")),
                };
                let pending = self.starts_in_flight(s) > 0;
                self.answer("StartJob", s, result);
                if pending && outcome == Outcome::Failed {
                    prop_assert!(
                        self.d.exec().mark("StartJob", s).is_some(),
                        "second_failure_marks_again: a definite failure of {s} after a clear left no mark"
                    );
                }
            }
            Op::HandoffResult(i, ok) => {
                let s = SUBJECTS[i];
                let result = if ok {
                    EffectResult::Done(vec![Output::new(
                        "Waiting",
                        &Subject::new(s),
                        Content::new(),
                    )])
                } else {
                    EffectResult::Failed(Cause::definite("handoff exit 1"))
                };
                self.answer("Handoff", s, result);
            }
            Op::Manual(i, m) => {
                let s = SUBJECTS[i];
                self.occurrences += 1;
                let occ = OccurrenceId::caller(&format!("op-{}", self.occurrences));
                match self.d.fire(MANUAL[m], s, occ) {
                    Ok(_) => fired_on = Some(s),
                    Err(FireError::NotEnabled { .. }) => {}
                    Err(e) => panic!("fire {}/{s}: {e}", MANUAL[m]),
                }
            }
            Op::Tick => self.d.tick(1).unwrap_or_else(|e| panic!("tick: {e}")),
        }
        self.check(op, &before, fired_on)
    }

    fn check(
        &self,
        op: Op,
        before: &BTreeMap<(String, String), String>,
        fired_on: Option<&str>,
    ) -> Result<(), TestCaseError> {
        let after = self.marks();
        for s in SUBJECTS {
            prop_assert!(
                !(self.parked("StartJob", s) && self.starts_in_flight(s) > 0),
                "parked_mark_holds: {op:?} started StartJob/{s} while an attempt of it is parked"
            );
        }
        let Some(fired) = fired_on else {
            if let Op::Enqueue(_) | Op::Agent(_) | Op::Tick = op {
                for (key, cause) in before {
                    prop_assert!(
                        after.get(key) == Some(cause),
                        "only_manual_clears: {op:?} lifted the mark of {key:?}"
                    );
                }
            }
            return Ok(());
        };
        for ((t, s), cause) in before {
            if s != fired {
                prop_assert!(
                    after.get(&(t.clone(), s.clone())) == Some(cause),
                    "other_subject_keeps_marks: a manual firing on {fired} lifted the mark of {t}/{s}"
                );
            }
        }
        for (t, s) in after.keys() {
            prop_assert!(
                s != fired || self.parked(t, s),
                "manual_clears_marks: {op:?} left the mark of {t}/{s}"
            );
        }
        let why = self
            .d
            .exec()
            .why_not("StartJob", fired)
            .expect("StartJob is declared");
        prop_assert!(
            !matches!(why, Some(WhyNot::FailedOnThisInput(_))) || self.parked("StartJob", fired),
            "head_runs_after_manual: after {op:?} StartJob/{fired} is refused by its failure mark"
        );
        Ok(())
    }
}

fn run(ops: &[Op]) -> Result<(), TestCaseError> {
    let mut r = Run {
        d: Driver::new(net()),
        occurrences: 0,
    };
    for op in ops {
        r.apply(*op)?;
    }
    Ok(())
}

use Op::*;
use Outcome::*;

/// Fixed cases, run before the random ones: each names the case it covers.
fn fixed() -> Vec<(&'static str, Vec<Op>)> {
    vec![
        (
            "failure then Continue starts a run",
            vec![Enqueue(0), Job(0, Failed), Manual(0, 0)],
        ),
        (
            "failure then Handoff starts a run",
            vec![
                Enqueue(0),
                Job(0, Failed),
                Manual(0, 1),
                HandoffResult(0, true),
            ],
        ),
        (
            "two subjects: a manual firing on one keeps the other's mark",
            vec![
                Enqueue(0),
                Enqueue(1),
                Job(0, Failed),
                Job(1, Failed),
                Manual(0, 0),
            ],
        ),
        (
            "a manual firing with no mark changes nothing",
            vec![
                Agent(0),
                Manual(0, 0),
                Manual(0, 1),
                HandoffResult(0, false),
            ],
        ),
        (
            "a second failure after the clear marks again",
            vec![
                Enqueue(0),
                Job(0, Failed),
                Manual(0, 0),
                Job(0, Failed),
                Manual(0, 1),
            ],
        ),
        (
            "manual firing before the ready check",
            vec![Enqueue(0), Job(0, Failed), Manual(0, 0), Tick],
        ),
        (
            "manual firing after the ready check",
            vec![Enqueue(0), Job(0, Failed), Tick, Manual(0, 0)],
        ),
        (
            "a parked attempt keeps its mark across a manual firing",
            vec![
                Agent(0),
                Enqueue(0),
                Enqueue(0),
                Job(0, Unknown),
                Manual(0, 0),
            ],
        ),
        (
            "writes and ticks keep a mark",
            vec![Enqueue(0), Job(0, Failed), Enqueue(0), Agent(0), Tick],
        ),
    ]
}

/// The cases the ruled rule speaks of: each must reach a run start after the
/// manual firing.
fn assert_runs_after(name: &str, ops: &[Op]) {
    let mut r = Run {
        d: Driver::new(net()),
        occurrences: 0,
    };
    for op in ops {
        r.apply(*op)
            .unwrap_or_else(|e| panic!("fixed case {name}: {e}"));
    }
    let manual_at = ops
        .iter()
        .rposition(|op| matches!(op, Manual(..)))
        .expect("the case fires a manual transition");
    let Manual(i, _) = ops[manual_at] else {
        unreachable!()
    };
    let s = SUBJECTS[i];
    assert!(
        r.d.requests_of("StartJob")
            .filter(|q| q.subject.as_str() == s)
            .count()
            > ops[..manual_at]
                .iter()
                .filter(|op| matches!(op, Job(j, _) if *j == i))
                .count(),
        "fixed case {name}: no StartJob/{s} started after the manual firing"
    );
}

#[test]
fn a_manual_firing_clears_the_subjects_failure_marks() {
    let failed: Vec<String> = fixed()
        .into_iter()
        .filter_map(|(name, ops)| run(&ops).err().map(|e| format!("fixed case {name}: {e}")))
        .collect();
    assert!(failed.is_empty(), "{}", failed.join("\n"));
    for name in [
        "failure then Continue starts a run",
        "failure then Handoff starts a run",
        "a second failure after the clear marks again",
        "manual firing before the ready check",
        "manual firing after the ready check",
    ] {
        let (_, ops) = fixed()
            .into_iter()
            .find(|(n, _)| *n == name)
            .expect("listed");
        assert_runs_after(name, &ops);
    }
    let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig {
        cases: ProptestConfig::default().cases.max(256),
        source_file: Some(file!()),
        ..ProptestConfig::default()
    });
    runner
        .run(&prop::collection::vec(op(), 1..40), |ops| run(&ops))
        .unwrap_or_else(|e| panic!("{e}"));
}
