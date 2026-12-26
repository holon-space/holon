//! What the executor keeps of its history: an occurrence is closed when its
//! settle is terminal and no attempt of it runs or may still answer. A closed
//! minted occurrence is dropped, and its outcome is handed out once by the
//! call that settled it.
//!
//! [`Driver`] checks the kept set, the hand-out and the unchanged behaviour
//! after every call against a model that keeps everything. This test adds the
//! draws that reach each case, the typed answers for old ids, and the bound
//! for a job that fails for a long time.
//!
//! Twins: `HOLON_NET_TWIN=drop-with-open-attempt` closes at the terminal
//! settle although an attempt may still answer; `close-at-resolve` does so
//! only when a person resolves.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use exec_support::AtDue;
use exec_support::Driver;
use exec_support::Spec;
use exec_support::Transition;
use exec_support::answer_call;
use exec_support::answer_spec;
use exec_support::bind;
use exec_support::content;
use exec_support::tally::Tally;
use holon_net::exec::AttemptId;
use holon_net::exec::Body;
use holon_net::exec::CallerId;
use holon_net::exec::Cause;
use holon_net::exec::Class;
use holon_net::exec::Completion;
use holon_net::exec::EffectResult;
use holon_net::exec::ExecError;
use holon_net::exec::FireError;
use holon_net::exec::MAX_ROUNDS;
use holon_net::exec::OccurrenceId;
use holon_net::exec::Output;
use holon_net::exec::Receiver;
use holon_net::exec::Resolution;
use holon_net::exec::Settled;
use holon_net::exec::Trigger;
use holon_net::exec::UndoError;
use holon_net::exec::UnknownOccurrence;
use holon_pattern::Value;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

use crate::exec_support;

const APP: &str = "app";
const ABANDON: u64 = 3;
const JOB_TRIES: u32 = 64;

/// Every input is bound, so a new token is a new input and the failure mark of
/// an old one does not block it.
macro_rules! input {
    ($place:literal) => {
        bind!(|r, s| Some(content(&[("n", r.field($place, s, "n")?)])))
    };
    ($place:literal and $read:literal) => {
        bind!(|r, s| Some(content(&[
            ("n", r.field($place, s, "n")?),
            ("read", r.field($read, s, "n").unwrap_or(Value::Null)),
        ])))
    };
}

/// `Item` feeds the ask `Accept` of [`answer_spec`]. `Take` holds `KIn` open
/// for the two readers; `Push` and the manual `Send` park when abandoned;
/// `Job` retries for a long time; `Loop` fires on every round while `Gate` is
/// on, so no call quiesces.
fn net() -> Spec {
    let abandon = Duration::from_secs(ABANDON);
    let backoff = Duration::from_secs(2);
    let keyed = || Body::Effectful(Receiver::Keyed);
    let unkeyed = || Body::Effectful(Receiver::None);
    INPUTS
        .iter()
        .filter(|p| **p != "Item")
        .fold(answer_spec(), |spec, p| spec.place(p, Class::Process))
        .place("JIn", Class::Process)
        .place("Gate", Class::Process)
        .place("Spin", Class::Process)
        .transition(
            Transition::new("Take", Trigger::Auto, input!("KIn"), keyed())
                .consumes("KIn")
                .retry(backoff, 3)
                .abandon(abandon),
        )
        .transition(
            Transition::new("Push", Trigger::Auto, input!("PIn"), unkeyed())
                .consumes("PIn")
                .abandon(abandon),
        )
        .transition(
            Transition::new("Send", Trigger::Manual, input!("Msg"), unkeyed())
                .consumes("Msg")
                .abandon(abandon),
        )
        .transition(
            Transition::new("Read", Trigger::Auto, input!("RIn" and "KIn"), keyed())
                .consumes("RIn")
                .retry(backoff, 3),
        )
        .transition(
            Transition::new(
                "PureRead",
                Trigger::Auto,
                input!("QIn" and "KIn"),
                Body::pure(|_, _| Ok(vec![])),
            )
            .consumes("QIn"),
        )
        .transition(
            Transition::new("Job", Trigger::Auto, input!("JIn"), keyed())
                .consumes("JIn")
                .retry(Duration::from_secs(1), JOB_TRIES),
        )
        .transition(
            Transition::new(
                "Loop",
                Trigger::Auto,
                bind!(|r, s| (r.field("Gate", s, "on")? == Value::Integer(1)).then(|| content(&[]))),
                Body::pure(|s, input| Ok(vec![Output::new("Spin", s, input.clone())])),
            )
            .reads("Gate"),
        )
}

const INPUTS: [&str; 6] = ["KIn", "PIn", "Msg", "RIn", "QIn", "Item"];
const K: usize = 0;
const P: usize = 1;
const M: usize = 2;
const R: usize = 3;
const Q: usize = 4;
const ITEM: usize = 5;

#[derive(Clone, Copy, Debug)]
enum Res {
    Done,
    Failed { retryable: bool },
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum How {
    Verify,
    Retry,
    Drop,
}

/// An id of the run's history or beside it.
#[derive(Clone, Copy, Debug)]
enum Id {
    History(usize),
    /// A minted number above every number of the run.
    FutureMinted,
    NeverFired,
    NeverWorked,
}

#[derive(Clone, Copy, Debug)]
enum Old {
    Settled(Id),
    /// Fires with the nth caller id of the history.
    Fire(usize),
    Undo(Id),
    /// Completes the nth attempt whose occurrence is closed.
    Complete(usize),
}

/// The indexes wrap; an op whose list is empty does nothing.
#[derive(Clone, Copy, Debug)]
enum Op {
    Write(usize),
    Tick(u64),
    /// Answers the nth attempt in flight.
    Complete(usize, Res),
    /// Answers the nth attempt ever requested, in flight or not.
    Result(usize, Res),
    Resolve(usize, How),
    Send,
    Answer {
        stale: bool,
    },
    Undo(usize),
    /// Fails one job this many times.
    FailJob(u32),
    /// Completes the nth attempt in flight while no call quiesces.
    Spin(usize),
    /// Steps around the executor's `next_due`.
    StepAtDue(AtDue),
    Old(Old),
}

fn op() -> impl Strategy<Value = Op> {
    let res = prop_oneof![
        3 => Just(Res::Done),
        1 => any::<bool>().prop_map(|retryable| Res::Failed { retryable }),
        1 => Just(Res::Unknown),
    ];
    let how = prop::sample::select(vec![How::Verify, How::Retry, How::Drop]);
    let n = || any::<usize>();
    let id = || {
        prop_oneof![
            4 => n().prop_map(Id::History),
            1 => Just(Id::FutureMinted),
            1 => Just(Id::NeverFired),
            1 => Just(Id::NeverWorked),
        ]
    };
    let old = prop_oneof![
        id().prop_map(Old::Settled),
        n().prop_map(Old::Fire),
        id().prop_map(Old::Undo),
        n().prop_map(Old::Complete),
    ];
    prop_oneof![
        80 => (0..INPUTS.len()).prop_map(Op::Write),
        48 => (1..=ABANDON + 1).prop_map(Op::Tick),
        48 => (n(), res.clone()).prop_map(|(n, res)| Op::Complete(n, res)),
        48 => (n(), res).prop_map(|(n, res)| Op::Result(n, res)),
        48 => (n(), how).prop_map(|(n, how)| Op::Resolve(n, how)),
        24 => Just(Op::Send),
        24 => any::<bool>().prop_map(|stale| Op::Answer { stale }),
        12 => n().prop_map(Op::Undo),
        4 => (50..=JOB_TRIES).prop_map(Op::FailJob),
        // Each spin runs MAX_ROUNDS firings three times: drawn rarely.
        2 => n().prop_map(Op::Spin),
        24 => prop_oneof![
            Just(AtDue::Exact),
            Just(AtDue::Before),
            (1u64..3_000_000_000).prop_map(|n| AtDue::After(Duration::from_nanos(n))),
        ]
        .prop_map(Op::StepAtDue),
        64 => old.prop_map(Op::Old),
    ]
}

const LATE_AFTER_SETTLE: &str = "late result after the settle";
const LATE_AFTER_VERIFY: &str = "late result after resolve Verify";
const LATE_AFTER_DROP: &str = "late result after resolve Drop";
const NONE_AFTER_VERIFY: &str = "no result after resolve Verify";
const NONE_AFTER_DROP: &str = "no result after resolve Drop";
const NEVER_ANSWERS: &str = "an abandoned attempt never answers";
const PURE_STALE: &str = "pure stale";
const OVER_CHANGED: &str = "done over changed inputs, minted id";
const HELD: &str = "a held reader";
const ANSWERED: &str = "an answer";
const UNDONE: &str = "an undo";
const CRASHED: &str = "crash and restart with an open attempt";
const FAILED_TRIES: &str = "one job with at least 50 failed tries";
const SETTLED_KEPT: &str = "settled of a kept id";
const SETTLED_DROPPED: &str = "settled of a dropped id";
const SETTLED_NEVER_MINTED: &str = "settled of a number never minted";
const SETTLED_NEVER_FIRED: &str = "settled of a caller id never fired";
const SETTLED_NEVER_WORKED: &str = "settled of a work id never fired";
const FIRE_DUPLICATE: &str = "fire of a caller id again";
const UNDO_KEPT: &str = "undo of a kept minted id";
const UNDO_DROPPED: &str = "undo of a dropped minted id";
const COMPLETE_CLOSED: &str = "complete of a closed occurrence";
const HANDED_AFTER_NO_QUIESCENCE: &str =
    "an outcome settled by a call without quiescence, handed out by the next";
const WAIT_CORRECTED: &str =
    "a wait on a parked take, ended by a call without quiescence, gone after the next";
const OUT_OF_ROUNDS: &str = "a call that ran out of rounds";

const REQUIRED: &[&str] = &[
    LATE_AFTER_SETTLE,
    LATE_AFTER_VERIFY,
    LATE_AFTER_DROP,
    NONE_AFTER_VERIFY,
    NONE_AFTER_DROP,
    NEVER_ANSWERS,
    PURE_STALE,
    OVER_CHANGED,
    HELD,
    ANSWERED,
    UNDONE,
    CRASHED,
    FAILED_TRIES,
    SETTLED_KEPT,
    SETTLED_DROPPED,
    SETTLED_NEVER_MINTED,
    SETTLED_NEVER_FIRED,
    SETTLED_NEVER_WORKED,
    FIRE_DUPLICATE,
    UNDO_KEPT,
    UNDO_DROPPED,
    COMPLETE_CLOSED,
    HANDED_AFTER_NO_QUIESCENCE,
    WAIT_CORRECTED,
    OUT_OF_ROUNDS,
];

/// The situations that every part of [`PART_CASES`] drawn cases reaches.
const IN_EACH_PART: &[&str] = &[CRASHED];

/// The situations that the long run reaches with every seed.
const IN_THE_LONG_RUN: &[&str] = &[
    CRASHED,
    FAILED_TRIES,
    FIRE_DUPLICATE,
    COMPLETE_CLOSED,
    OUT_OF_ROUNDS,
];

fn terminal(s: &Option<Settled>) -> bool {
    matches!(
        s,
        Some(Settled::Done | Settled::OverChangedInputs { .. } | Settled::Failed(_))
    )
}

struct Run<'a> {
    d: Driver,
    tally: &'a Tally,
    /// Makes each write a new content and each caller id a new one.
    fresh: i64,
    /// The occurrences a person settled while an attempt could still answer.
    resolved: BTreeMap<OccurrenceId, How>,
    answers: Vec<OccurrenceId>,
    /// The outcomes the tally has seen.
    seen: BTreeSet<OccurrenceId>,
}

impl<'a> Run<'a> {
    fn new(tally: &'a Tally) -> Self {
        Self {
            d: Driver::new(net()),
            tally,
            fresh: 0,
            resolved: BTreeMap::new(),
            answers: Vec::new(),
            seen: BTreeSet::new(),
        }
    }

    fn fresh(&mut self) -> i64 {
        self.fresh += 1;
        self.fresh
    }

    fn write(&mut self, place: &str) {
        let n = self.fresh();
        self.d
            .write(place, APP, content(&[("n", Value::Integer(n))]))
            .expect("the net quiesces");
    }

    /// The model's history by the retention rule: id → still kept.
    fn history(&self) -> BTreeMap<OccurrenceId, bool> {
        let model = self.d.model();
        let kept: BTreeSet<_> = model
            .kept_occurrences()
            .into_iter()
            .map(|(o, _)| o)
            .collect();
        model
            .occurrences()
            .into_iter()
            .map(|(o, _)| (o.clone(), kept.contains(&o)))
            .collect()
    }

    fn id(&self, id: Id) -> Option<OccurrenceId> {
        let history = self.history();
        match id {
            Id::History(_) if history.is_empty() => None,
            Id::History(n) => history.keys().nth(n % history.len()).cloned(),
            Id::FutureMinted => Some(OccurrenceId::Minted {
                transition: Arc::from("Push"),
                n: 1 + history.keys().filter_map(minted_number).max().unwrap_or(0),
            }),
            Id::NeverFired => Some(OccurrenceId::caller("never-fired")),
            Id::NeverWorked => Some(OccurrenceId::Work {
                transition: Arc::from("Accept"),
                answer: Arc::from("never-fired"),
            }),
        }
    }

    fn complete(&mut self, attempt: AttemptId, res: Res) {
        let req = self
            .d
            .requests
            .iter()
            .find(|r| r.attempt == attempt)
            .expect("the attempt was requested")
            .clone();
        // A parked `Job` would share its run with the next one, and `FailJob`
        // counts the tries of one run.
        let res = match res {
            Res::Unknown if &*req.transition == "Job" => Res::Failed { retryable: true },
            res => res,
        };
        let result = match res {
            Res::Done if &*req.transition == "Accept" => {
                EffectResult::Done(vec![Output::new("Out", &req.subject, req.input.clone())])
            }
            Res::Done => EffectResult::Done(vec![]),
            Res::Failed { retryable: true } => EffectResult::Failed(Cause::retryable("down")),
            Res::Failed { retryable: false } => EffectResult::Failed(Cause::definite("rejected")),
            Res::Unknown => EffectResult::Unknown(Cause::definite("reset")),
        };
        let settled_before = self
            .d
            .exec()
            .outcome(&req.occurrence)
            .is_ok_and(|s| terminal(&s));
        match self.d.complete(attempt, result) {
            Ok(Completion::DroppedLate) if settled_before => {
                self.tally.bump(match self.resolved.get(&req.occurrence) {
                    Some(How::Verify) => LATE_AFTER_VERIFY,
                    Some(How::Drop) => LATE_AFTER_DROP,
                    _ => LATE_AFTER_SETTLE,
                });
            }
            Ok(_) | Err(ExecError::UnknownAttempt(_)) => {}
            Err(e) => panic!("complete: {e}"),
        }
    }

    fn resolve(&mut self, n: usize, how: How) {
        let parked: Vec<_> = self
            .d
            .exec()
            .occurrences()
            .filter(|(_, s)| matches!(s, Some(Settled::OutcomeUnknown(_))))
            .map(|(o, _)| o.clone())
            .collect();
        if parked.is_empty() {
            return;
        }
        let occurrence = &parked[n % parked.len()];
        let resolution = match how {
            How::Verify => Resolution::Verify(vec![]),
            How::Retry => Resolution::Retry,
            How::Drop => Resolution::Drop,
        };
        match self.d.resolve(occurrence, resolution) {
            Ok(()) if how != How::Retry => {
                self.resolved.insert(occurrence.clone(), how);
            }
            Ok(()) | Err(ExecError::RetryWhileRunning { .. }) => {}
            Err(e) => panic!("resolve of {occurrence}: {e}"),
        }
    }

    /// The tries of one job, one after another, while nothing else changes:
    /// the executor is no larger after 50 tries than after 2.
    fn fail_job(&mut self, tries: u32) {
        let job = |d: &Driver| {
            d.exec()
                .in_flight()
                .find(|(_, t, ..)| *t == "Job")
                .map(|(a, ..)| a)
        };
        // Every timer of the other transitions ends, and so does an older job.
        for _ in 0..5 {
            self.d.tick(ABANDON + 1).expect("the net quiesces");
        }
        if let Some(attempt) = job(&self.d) {
            self.complete(attempt, Res::Done);
        }
        self.write("JIn");
        let mut after_two = None;
        for i in 1..=tries {
            let attempt = job(&self.d).unwrap_or_else(|| panic!("try {i} of the job runs"));
            self.complete(attempt, Res::Failed { retryable: true });
            self.d.tick(1).expect("the net quiesces");
            match i {
                2 => after_two = Some(self.d.exec().sizes()),
                50 => {
                    assert_eq!(
                        Some(self.d.exec().sizes()),
                        after_two,
                        "a collection of the executor grows with the tries of a job"
                    );
                    self.tally.bump(FAILED_TRIES);
                }
                _ => {}
            }
        }
    }

    fn gate(&mut self, on: bool) -> Result<(), ExecError> {
        let on = Value::Integer(i64::from(on));
        self.d.write("Gate", APP, content(&[("on", on)]))
    }

    /// A call settles a minted occurrence and does not quiesce: the outcome
    /// waits, and the next call, which must quiesce, hands it out. That call
    /// also corrects the conditions; [`Driver`] checks them after it.
    fn spin(&mut self, n: usize) {
        let running: Vec<_> = self
            .d
            .exec()
            .in_flight()
            .filter(|(.., o)| matches!(o, OccurrenceId::Minted { .. }))
            .map(|(a, .., o)| (a, o.clone()))
            .collect();
        if running.is_empty() {
            return;
        }
        let (attempt, occurrence) = running[n % running.len()].clone();
        let spins = Err(ExecError::NoQuiescence(MAX_ROUNDS));
        assert_eq!(self.gate(true), spins, "Loop spins");
        assert_eq!(
            self.d
                .complete(attempt, EffectResult::Done(vec![]))
                .map(|_| ()),
            spins,
            "Loop spins"
        );
        self.tally.bump(OUT_OF_ROUNDS);
        let waiting = self.d.exec().outcome(&occurrence).is_err();
        let wait_ended = !self.d.wait_condition_faults().is_empty();
        self.gate(false).expect("the net quiesces");
        if wait_ended {
            self.tally.bump(WAIT_CORRECTED);
        }
        if waiting {
            assert!(
                self.d
                    .exec()
                    .outcome(&occurrence)
                    .is_ok_and(|s| terminal(&s)),
                "the call after the spin hands out the outcome of {occurrence}"
            );
            self.tally.bump(HANDED_AFTER_NO_QUIESCENCE);
        }
    }

    fn old(&mut self, old: Old) {
        let history = self.history();
        match old {
            Old::Settled(id) => {
                let Some(id) = self.id(id) else { return };
                let (expected, draw) = match (history.get(&id), &id) {
                    (Some(true), _) => (self.d.model().settled(&id), SETTLED_KEPT),
                    (Some(false), _) => {
                        (Err(UnknownOccurrence::Dropped(id.clone())), SETTLED_DROPPED)
                    }
                    (None, _) => (
                        Err(UnknownOccurrence::Never(id.clone())),
                        match id {
                            OccurrenceId::Minted { .. } => SETTLED_NEVER_MINTED,
                            OccurrenceId::Caller(_) => SETTLED_NEVER_FIRED,
                            OccurrenceId::Work { .. } => SETTLED_NEVER_WORKED,
                        },
                    ),
                };
                assert_eq!(self.d.exec().settled(&id), expected, "settled({id})");
                self.tally.bump(draw);
            }
            Old::Fire(n) => {
                let fired: Vec<_> = history
                    .keys()
                    .filter_map(|o| match o {
                        OccurrenceId::Caller(id) => Some(CallerId::new(id)),
                        _ => None,
                    })
                    .collect();
                if fired.is_empty() {
                    return;
                }
                let id = fired[n % fired.len()].clone();
                assert_eq!(
                    self.d.fire("Send", APP, id.clone()),
                    Err(FireError::DuplicateOccurrence(id.into())),
                    "a caller id fires once"
                );
                self.tally.bump(FIRE_DUPLICATE);
            }
            Old::Undo(id) => {
                let Some(id) = self.id(id) else { return };
                let undone = self.d.undo(&id);
                if let OccurrenceId::Minted { .. } = id {
                    assert_eq!(
                        undone,
                        Err(UndoError::NotAnAnswer(id.clone())),
                        "undo({id})"
                    );
                    match history.get(&id) {
                        Some(true) => self.tally.bump(UNDO_KEPT),
                        Some(false) => self.tally.bump(UNDO_DROPPED),
                        None => {}
                    }
                }
            }
            Old::Complete(n) => {
                let open: BTreeSet<_> = self.d.model().kept_attempts().into_iter().collect();
                let closed: Vec<_> = self
                    .d
                    .requests
                    .iter()
                    .filter(|r| !open.contains(&r.occurrence))
                    .map(|r| r.attempt)
                    .collect();
                if closed.is_empty() {
                    return;
                }
                let attempt = closed[n % closed.len()];
                assert_eq!(
                    self.d.complete(attempt, EffectResult::Done(vec![])),
                    Err(ExecError::UnknownAttempt(attempt)),
                    "a closed occurrence takes no result"
                );
                self.tally.bump(COMPLETE_CLOSED);
            }
        }
    }

    fn apply(&mut self, op: Op) {
        if self.d.exec().open_attempts().next().is_some() {
            // Every call runs on a second executor that restarts before it.
            self.tally.bump(CRASHED);
        }
        match op {
            Op::Write(p) => self.write(INPUTS[p]),
            Op::Tick(secs) => self.d.tick(secs).expect("the net quiesces"),
            Op::Complete(n, res) => {
                let running: Vec<_> = self.d.exec().in_flight().map(|(a, ..)| a).collect();
                if !running.is_empty() {
                    self.complete(running[n % running.len()], res);
                }
            }
            Op::Result(n, res) => {
                if !self.d.requests.is_empty() {
                    let attempt = self.d.requests[n % self.d.requests.len()].attempt;
                    self.complete(attempt, res);
                }
            }
            Op::Resolve(n, how) => self.resolve(n, how),
            Op::Send => {
                let id = CallerId::new(&format!("send#{}", self.fresh()));
                match self.d.fire("Send", APP, id) {
                    Ok(_) | Err(FireError::NotEnabled { .. }) => {}
                    Err(e) => panic!("fire: {e}"),
                }
            }
            Op::Answer { stale } => {
                let id = format!("a{}", self.fresh());
                let call = answer_call(&self.d, APP, &id, stale, None);
                if self.d.answer(call).is_ok() {
                    self.answers.push(OccurrenceId::caller(&id));
                    self.tally.bump(ANSWERED);
                }
            }
            Op::Undo(n) => {
                if !self.answers.is_empty() {
                    let id = self.answers[n % self.answers.len()].clone();
                    if self.d.undo(&id).is_ok() {
                        self.tally.bump(UNDONE);
                    }
                }
            }
            Op::FailJob(tries) => self.fail_job(tries),
            Op::Spin(n) => self.spin(n),
            Op::StepAtDue(at) => {
                let _ = self.d.step_at_due(at);
            }
            Op::Old(old) => self.old(old),
        }
        self.count_state();
    }

    fn count_state(&mut self) {
        if !self.d.exec().held().is_empty() {
            self.tally.bump(HELD);
        }
        for (id, settled) in self.d.exec().outcomes() {
            if !terminal(&settled) || !self.seen.insert(id.clone()) {
                continue;
            }
            match (&id, settled) {
                (OccurrenceId::Minted { .. }, Some(Settled::OverChangedInputs { .. })) => {
                    self.tally.bump(OVER_CHANGED);
                }
                (OccurrenceId::Minted { transition, .. }, Some(Settled::Failed(_)))
                    if &**transition == "PureRead" =>
                {
                    self.tally.bump(PURE_STALE);
                }
                _ => {}
            }
        }
    }

    /// The run ends with these attempts unanswered; [`Driver`] has checked
    /// that their occurrences are still kept.
    fn finish(self) {
        let running: BTreeSet<_> = self.d.exec().in_flight().map(|(.., o)| o.clone()).collect();
        for id in self.d.exec().open_attempts() {
            if self.d.exec().settled(id).is_ok_and(|s| terminal(&s)) && !running.contains(id) {
                self.tally.bump(NEVER_ANSWERS);
                match self.resolved.get(id) {
                    Some(How::Verify) => self.tally.bump(NONE_AFTER_VERIFY),
                    Some(How::Drop) => self.tally.bump(NONE_AFTER_DROP),
                    _ => {}
                }
            }
        }
    }
}

fn minted_number(o: &OccurrenceId) -> Option<u64> {
    match o {
        OccurrenceId::Minted { n, .. } => Some(*n),
        _ => None,
    }
}

fn run(ops: &[Op], tally: &Tally) {
    let mut run = Run::new(tally);
    for op in ops {
        run.apply(*op);
    }
    run.finish();
}

/// `Push` is abandoned and parked; its attempt is request 0.
const PARKED_PUSH: [Op; 2] = [Op::Write(P), Op::Tick(ABANDON + 1)];

/// Cases that run before the drawn ones.
fn examples() -> Vec<Vec<Op>> {
    let parked = |rest: &[Op]| [&PARKED_PUSH[..], rest].concat();
    let done = |n| Op::Result(n, Res::Done);
    vec![
        // The retry is done, then the abandoned attempt answers.
        parked(&[Op::Resolve(0, How::Retry), done(1), done(0)]),
        // The abandoned attempt is done while the retry still runs.
        parked(&[Op::Resolve(0, How::Retry), done(0), done(1)]),
        // `Read` runs over a `KIn` that a write then moves.
        vec![Op::Write(K), Op::Write(R), done(1), Op::Write(K)],
        // `PureRead` waits on the open take when the write moves `KIn`.
        vec![Op::Write(K), Op::Write(Q), Op::Write(K)],
        parked(&[Op::Resolve(0, How::Verify), done(0)]),
        parked(&[Op::Resolve(0, How::Drop), done(0)]),
        parked(&[Op::Resolve(0, How::Verify)]),
        parked(&[Op::Resolve(0, How::Drop)]),
        // `Take` settles while `Loop` spins.
        vec![Op::Write(K), Op::Spin(0)],
        // `Read` waits on the parked `Take`, a write moves its `KIn`, and it
        // settles while `Loop` spins.
        vec![
            Op::Write(K),
            Op::Complete(0, Res::Unknown),
            Op::Complete(0, Res::Unknown),
            Op::Complete(0, Res::Unknown),
            Op::Write(R),
            Op::Write(K),
            Op::Spin(0),
        ],
        // The same with a caller id: the entry stays, its attempts go.
        vec![
            Op::Write(M),
            Op::Send,
            Op::Tick(ABANDON + 1),
            Op::Resolve(0, How::Verify),
            done(0),
        ],
        // History 0 is a dropped take, 1 a kept one.
        vec![
            Op::Write(K),
            done(0),
            Op::Write(K),
            Op::Old(Old::Settled(Id::History(0))),
            Op::Old(Old::Settled(Id::History(1))),
            Op::Old(Old::Settled(Id::FutureMinted)),
            Op::Old(Old::Settled(Id::NeverFired)),
            Op::Old(Old::Settled(Id::NeverWorked)),
            Op::Old(Old::Undo(Id::History(0))),
            Op::Old(Old::Undo(Id::History(1))),
            Op::Old(Old::Complete(0)),
        ],
        vec![Op::Write(M), Op::Send, Op::Old(Old::Fire(0))],
        vec![
            Op::Write(ITEM),
            Op::Answer { stale: false },
            done(0),
            Op::Undo(0),
        ],
        vec![Op::FailJob(JOB_TRIES)],
    ]
}

#[test]
fn retention_fixed() {
    let tally = Tally::default();
    for ops in examples() {
        println!("example {ops:?}");
        run(&ops, &tally);
    }
    tally.assert_drawn(REQUIRED);
}

/// Runs `cases` drawn cases. Each `part` draws its own, also under a fixed
/// `PROPTEST_RNG_SEED`.
fn drawn(part: usize, cases: u32, ops: impl Strategy<Value = Vec<Op>>, always: &[&'static str]) {
    let tally = Tally::default();
    let mut runner = TestRunner::new(ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    for _ in 0..part {
        runner.new_rng();
    }
    runner
        .run(&ops, |ops| {
            run(&ops, &tally);
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
    tally.assert_drawn_of(always, REQUIRED);
}

const PART_CASES: u32 = 16;

macro_rules! parts {
    ($($test:ident => $part:literal,)*) => {
        $(
            #[test]
            fn $test() {
                drawn($part, PART_CASES, prop::collection::vec(op(), 1..60), IN_EACH_PART);
            }
        )*
    };
}

parts! {
    retention_drawn_01 => 1,
    retention_drawn_02 => 2,
    retention_drawn_03 => 3,
    retention_drawn_04 => 4,
    retention_drawn_05 => 5,
    retention_drawn_06 => 6,
    retention_drawn_07 => 7,
    retention_drawn_08 => 8,
    retention_drawn_09 => 9,
    retention_drawn_10 => 10,
    retention_drawn_11 => 11,
    retention_drawn_12 => 12,
    retention_drawn_13 => 13,
    retention_drawn_14 => 14,
    retention_drawn_15 => 15,
    retention_drawn_16 => 16,
}

/// Growth that is too slow for a short case: each case closes more than 200
/// firings of jobs after a drawn history of hundreds of ops. A drawn job or
/// spin on top would make the run several times as long.
#[test]
fn retention_long() {
    let ops = prop::collection::vec(op(), 200..300).prop_map(|mut ops| {
        ops.retain(|op| !matches!(op, Op::FailJob(_) | Op::Spin(_)));
        ops.extend([Op::FailJob(JOB_TRIES); 3]);
        // The last job stays open for the spin.
        ops.extend([Op::FailJob(50), Op::Spin(0)]);
        ops
    });
    drawn(0, 2, ops, IN_THE_LONG_RUN);
}
