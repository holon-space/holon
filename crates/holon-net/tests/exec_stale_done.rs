//! A stale Done lifts the failure mark exactly when the mark was set on
//! another read content than the attempt's; a Done over unchanged inputs
//! always lifts it (ADR 0032 §9 NET-mark.a). The model of exec_support
//! compares the marks after every call.

use exec_support::Driver;
use exec_support::Spec;
use exec_support::Transition;
use exec_support::bind;
use exec_support::content;
use holon_api::Value;
use holon_net::exec::Body;
use holon_net::exec::Cause;
use holon_net::exec::Class;
use holon_net::exec::EffectResult;
use holon_net::exec::FireError;
use holon_net::exec::OccurrenceId;
use holon_net::exec::Receiver;
use holon_net::exec::Resolution;
use holon_net::exec::Settled;
use holon_net::exec::Trigger;
use proptest::prelude::*;

use crate::exec_support;

const S: &str = "s";

/// `Apply` is manual and reads `Doc.v`, so its mark key is the value of `v`.
fn net() -> Spec {
    Spec::default().place("Doc", Class::Process).transition(
        Transition::new(
            "Apply",
            Trigger::Manual,
            bind!(|r, s| Some(content(&[("v", r.field("Doc", s.as_str(), "v")?)]))),
            Body::Effectful(Receiver::None),
        )
        .reads("Doc"),
    )
}

#[derive(Clone, Copy, Debug)]
enum Outcome {
    Done,
    Failed,
    Unknown,
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Write(i64),
    Fire,
    /// The runner answers the oldest (false) or newest (true) pending attempt.
    Answer(bool, Outcome),
    /// The user verifies the oldest parked occurrence.
    Verify,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        (0..2i64).prop_map(Op::Write),
        Just(Op::Fire),
        (
            any::<bool>(),
            prop::sample::select(vec![Outcome::Done, Outcome::Failed, Outcome::Unknown])
        )
            .prop_map(|(newest, o)| Op::Answer(newest, o)),
        Just(Op::Verify),
    ]
}

struct Run {
    d: Driver,
    fires: usize,
}

impl Run {
    fn new() -> Self {
        Self {
            d: Driver::new(net()),
            fires: 0,
        }
    }

    fn apply(&mut self, op: Op) {
        match op {
            Op::Write(v) => self
                .d
                .write("Doc", S, content(&[("v", Value::Integer(v))]))
                .unwrap_or_else(|e| panic!("write: {e}")),
            Op::Fire => {
                self.fires += 1;
                match self.d.fire(
                    "Apply",
                    S,
                    OccurrenceId::caller(&format!("f{}", self.fires)),
                ) {
                    Ok(_) | Err(FireError::NotEnabled { .. }) => {}
                    Err(e) => panic!("fire: {e}"),
                }
            }
            Op::Answer(newest, outcome) => {
                let req = if newest {
                    self.d.pending.pop_back()
                } else {
                    self.d.pending.pop_front()
                };
                let Some(req) = req else { return };
                let result = match outcome {
                    Outcome::Done => EffectResult::Done(vec![]),
                    Outcome::Failed => EffectResult::Failed(Cause::definite("exit 1")),
                    Outcome::Unknown => EffectResult::Unknown(Cause::definite("killed")),
                };
                self.d
                    .complete(req.attempt, result)
                    .unwrap_or_else(|e| panic!("complete: {e}"));
            }
            Op::Verify => {
                let parked = self
                    .d
                    .requests
                    .iter()
                    .map(|r| r.occurrence.clone())
                    .find(|o| {
                        matches!(
                            self.d.exec().settled(o),
                            Ok(Some(Settled::OutcomeUnknown(_)))
                        )
                    });
                if let Some(occ) = parked {
                    self.d
                        .resolve(&occ, Resolution::Verify(vec![]))
                        .unwrap_or_else(|e| panic!("verify {occ}: {e}"));
                }
            }
        }
    }

    fn marked(&self) -> bool {
        self.d.exec().mark("Apply", S).is_some()
    }
}

use Op::*;
use Outcome::*;

/// Fixed cases, run before the random ones, with the mark each must leave.
/// Each parks a first attempt (a mark on its read), then a second attempt
/// whose read row moves before its Done.
fn fixed() -> Vec<(&'static str, Vec<Op>, bool)> {
    vec![
        (
            "stale Done over another read content than the mark's lifts it",
            vec![
                Write(0),
                Fire,
                Answer(false, Unknown),
                Write(1),
                Fire,
                Write(0),
                Answer(true, Done),
            ],
            false,
        ),
        (
            "stale Done over the mark's read content keeps it",
            vec![
                Write(0),
                Fire,
                Answer(false, Unknown),
                Write(0),
                Fire,
                Write(1),
                Answer(true, Done),
            ],
            true,
        ),
        (
            "stale Verify of a parked attempt under a newer mark of other content lifts it",
            vec![
                Write(0),
                Fire,
                Answer(false, Unknown),
                Write(1),
                Fire,
                Answer(true, Unknown),
                Verify,
            ],
            false,
        ),
    ]
}

#[test]
fn a_stale_done_lifts_the_mark_by_read_content() {
    for (name, ops, marked) in fixed() {
        let mut r = Run::new();
        for op in &ops {
            r.apply(*op);
        }
        assert_eq!(
            r.marked(),
            marked,
            "fixed case {name}: the mark after {ops:?}"
        );
    }
}

proptest! {
    #[test]
    fn every_call_keeps_the_marks_of_the_model(ops in prop::collection::vec(op(), 1..30)) {
        let mut r = Run::new();
        for op in ops {
            r.apply(op);
        }
    }
}
