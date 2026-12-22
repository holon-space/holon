//! Executor conformance: random runs of the executor on work-runtime.yaml,
//! on the fixed nets beside this file and on drawn nets, each call's
//! resulting marking replayed by tla-checker as a step of the spec generated
//! from the same file. One call into the executor is one recorded step; the
//! auto firings inside it are unobserved spec steps.
//!
//! CONFORMANCE_RULE picks the spec's firing rule (executor or L0).

#[allow(dead_code)]
mod drawn_net;
#[path = "../examples/net_to_tla/generate.rs"]
#[allow(dead_code)]
mod generate;

use std::collections::BTreeSet;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use generate::Disc;
use generate::Shape;
use petri_workflow::CallerId;
use petri_workflow::OccurrenceId;
use petri_workflow::exec::Cause;
use petri_workflow::exec::Condition;
use petri_workflow::exec::EffectRequest;
use petri_workflow::exec::EffectResult;
use petri_workflow::exec::ExecError;
use petri_workflow::exec::Executor;
use petri_workflow::exec::FireError;
use petri_workflow::exec::OUTCOME_UNKNOWN;
use petri_workflow::exec::Payload;
use petri_workflow::exec::Record;
use petri_workflow::exec::Resolution;
use petri_workflow::exec::Settled;
use petri_workflow::exec::Subject;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::RngAlgorithm;
use proptest::test_runner::TestRng;
use proptest::test_runner::TestRunner;
use tla_checker::ast::State;

type V = String;
const SUBJECTS: [&str; 3] = ["j1", "j2", "j3"];
const PROBED: [&str; 3] = ["Agent", "Budget", "Card"];
/// The least search depth: a call that fires more steps is searched as deep as
/// it fires, up to `DRAWN_DEPTH_CAP`.
const MAX_STUTTER: usize = 5;

static NEXT_CONTENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A record no earlier put carried, so every put moves its row's version.
fn fresh_content() -> Record<V> {
    let n = NEXT_CONTENT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Record::from([("n".to_owned(), n.to_string())])
}

#[derive(Clone, Debug)]
enum Op {
    Write(usize, usize),
    Retract(usize, usize),
    Fire(&'static str, usize),
    Complete(usize, Outcome),
    /// Completes the open request of the transition for the subject.
    Settle(&'static str, usize, Outcome),
    /// Moves the clock on by this many seconds.
    Tick(u64),
    Resolve(usize, Resolve),
}

#[derive(Clone, Copy, Debug)]
enum Outcome {
    Done,
    Failed,
    FailedRetryable,
    Unknown,
}

#[derive(Clone, Copy, Debug)]
enum Resolve {
    Verify,
    Retry,
    Drop,
}

fn op() -> impl Strategy<Value = Op> {
    let subject = 0..SUBJECTS.len();
    prop_oneof![
        4 => (0..PROBED.len(), subject.clone()).prop_map(|(p, s)| Op::Write(p, s)),
        1 => (0..PROBED.len(), subject.clone()).prop_map(|(p, s)| Op::Retract(p, s)),
        4 => (prop_oneof![Just("Continue"), Just("Handoff")], subject).prop_map(|(t, s)| Op::Fire(t, s)),
        4 => (any::<usize>(), prop_oneof![
            Just(Outcome::Done), Just(Outcome::Failed),
            Just(Outcome::FailedRetryable), Just(Outcome::Unknown)
        ]).prop_map(|(i, o)| Op::Complete(i, o)),
        // Just under and past the 1m and 5m backoffs, the 5m and 2h run
        // timers and the 3h abandon timer.
        2 => prop_oneof![
            Just(30), Just(61), Just(301), Just(2 * 3600 + 1), Just(3 * 3600 + 1)
        ].prop_map(Op::Tick),
        1 => (any::<usize>(), prop_oneof![
            Just(Resolve::Verify), Just(Resolve::Retry), Just(Resolve::Drop)
        ]).prop_map(|(i, r)| Op::Resolve(i, r)),
    ]
}

/// A Job beside a waiting token while the agent is away: only the inhibitor
/// arc of StartJob keeps the second run from starting.
fn job_beside_waiting() -> Vec<Op> {
    vec![
        Op::Write(0, 0),
        Op::Write(1, 0),
        Op::Fire("Continue", 0),
        Op::Fire("Continue", 0),
        Op::Retract(0, 0),
        Op::Complete(0, Outcome::Done),
    ]
}

fn run_timer_ends_run() -> Vec<Op> {
    use Op::*;
    use Outcome::*;
    let (h, c) = ("Handoff", "Continue");
    vec![
        Write(1, 2),
        Write(0, 2),
        Write(2, 2),
        Fire(c, 2),
        Complete(0, Done),
        Fire(c, 2),
        Fire(c, 2),
        Tick(10801),
        Fire(h, 2),
        Complete(0, Done),
        Write(1, 2),
        Op::Resolve(0, crate::Resolve::Retry),
        Fire(h, 2),
        Tick(10801),
        Op::Resolve(0, crate::Resolve::Retry),
        Complete(0, FailedRetryable),
    ]
}

/// A newer Stalled token supersedes Handoff's open take: the Stalled reader
/// does not wait on it.
fn reader_beside_a_superseded_take() -> Vec<Op> {
    use Op::*;
    vec![
        Write(0, 0),
        Write(1, 0),
        Write(2, 0),
        Fire("Continue", 0),
        Fire("Handoff", 0),
        Complete(0, Outcome::Failed),
        Fire("Continue", 0),
    ]
}

/// Handoff fails after a newer Stalled token was put and consumed: the
/// failed take drops its superseded token.
fn failed_take_after_a_newer_token() -> Vec<Op> {
    use Op::*;
    vec![
        Write(0, 0),
        Write(1, 0),
        Write(2, 0),
        Fire("Continue", 0),
        Fire("Handoff", 0),
        Complete(0, Outcome::Failed),
        Retract(0, 0),
        Fire("Continue", 0),
        Complete(0, Outcome::Failed),
    ]
}

/// StartJob fails after Continue put a newer Waiting token: a FIFO row is
/// never superseded, so the failed take puts its token back.
fn failed_take_beside_a_newer_fifo_token() -> Vec<Op> {
    use Op::*;
    vec![
        Write(0, 0),
        Fire("Continue", 0),
        Write(1, 0),
        Fire("Continue", 0),
        Complete(0, Outcome::Failed),
    ]
}

/// Three unknown outcomes park Handoff's take; StartJob then fails and puts
/// a newer Stalled token, which supersedes the parked take, so the Stalled
/// reader fires once Continue consumed that token.
fn reader_beside_a_parked_superseded_take() -> Vec<Op> {
    use Op::*;
    vec![
        Write(0, 0),
        Fire("Continue", 0),
        Write(2, 0),
        Fire("Handoff", 0),
        Complete(0, Outcome::Unknown),
        Complete(0, Outcome::Unknown),
        Complete(0, Outcome::Unknown),
        Write(1, 0),
        Complete(0, Outcome::Failed),
        Fire("Continue", 0),
    ]
}

/// The take superseded while parked is retried and parks again on a failure
/// of the unknown attempt, which puts nothing back: it stays superseded, so
/// the Stalled reader fires once Continue consumed the newer token.
fn retried_take_superseded_while_parked() -> Vec<Op> {
    use Op::*;
    vec![
        Write(0, 0),
        Fire("Continue", 0),
        Write(2, 0),
        Fire("Handoff", 0),
        Complete(0, Outcome::Unknown),
        Complete(0, Outcome::Unknown),
        Complete(0, Outcome::Unknown),
        Write(1, 0),
        Complete(0, Outcome::Failed),
        Op::Resolve(0, crate::Resolve::Retry),
        Complete(0, Outcome::Failed),
        Fire("Continue", 0),
    ]
}

/// Every outcome, resolution and manual firing. A definite failure keeps its
/// subject from starting again, so each path has its own subject.
fn every_call_kind() -> Vec<Op> {
    use Op::*;
    use Outcome::*;

    use crate::Resolve::Drop;
    use crate::Resolve::Retry;
    use crate::Resolve::Verify;
    let (c, h) = ("Continue", "Handoff");
    vec![
        Write(0, 0),
        Write(1, 0),
        Fire(c, 0),
        Complete(0, Failed),
        Write(0, 1),
        Write(1, 1),
        Fire(c, 1),
        Complete(0, FailedRetryable),
        Tick(301),
        Complete(0, Unknown),
        Op::Resolve(0, Drop),
        Write(0, 2),
        Write(1, 2),
        Fire(c, 2),
        Complete(0, Unknown),
        Op::Resolve(0, Retry),
        Complete(0, Unknown),
        Op::Resolve(0, Verify),
        Write(2, 2),
        Fire(h, 2),
        Retract(0, 2),
    ]
}

/// A Done after an unknown outcome and a retry resolution, with the read
/// input retracted while the attempt was parked. A random draw found it.
fn retry_after_unknown_with_retracted_read() -> Vec<Op> {
    use Op::*;
    use Outcome::*;
    vec![
        Retract(1, 1),
        Fire("Handoff", 2),
        Complete(9946218086066427176, Done),
        Complete(6572116855233298853, Done),
        Tick(61),
        Complete(13927359022086867830, Unknown),
        Complete(4689941957055054542, Failed),
        Write(1, 2),
        Complete(16765864393532596983, Unknown),
        Complete(7703600184401750589, FailedRetryable),
        Write(1, 1),
        Write(1, 0),
        Complete(15098964154255618506, Done),
        Retract(0, 2),
        Tick(61),
        Write(0, 0),
        Fire("Continue", 0),
        Write(1, 2),
        Complete(1373413196817571848, Unknown),
        Retract(2, 2),
        Write(0, 1),
        Fire("Continue", 1),
        Retract(1, 0),
        Fire("Continue", 1),
        Retract(2, 2),
        Fire("Continue", 1),
        Retract(1, 2),
        Tick(30),
        Fire("Continue", 0),
        Write(2, 1),
        Op::Resolve(5180270145103926870, crate::Resolve::Retry),
        Complete(3596900820527777425, Done),
    ]
}

/// One StartJob attempt parks on an unknown outcome; its read input Budget
/// is written, retracted or left alone while it is parked; then each
/// resolution, then each outcome. After a Drop or a Verify over a moved
/// input the failure mark keeps the subject from starting again, so the
/// outcome finds no attempt to complete and the executor refuses that call.
fn parked_resolution_cases() -> Vec<(String, Vec<Op>)> {
    use Op::*;
    let mut cases = vec![];
    for how in [
        crate::Resolve::Retry,
        crate::Resolve::Verify,
        crate::Resolve::Drop,
    ] {
        for outcome in [Outcome::Done, Outcome::Failed, Outcome::Unknown] {
            for (input, change) in [
                ("written", Some(Write(1, 0))),
                ("retracted", Some(Retract(1, 0))),
                ("untouched", None),
            ] {
                let mut ops = vec![
                    Write(0, 0),
                    Write(1, 0),
                    Fire("Continue", 0),
                    Complete(0, Outcome::Unknown),
                ];
                ops.extend(change);
                ops.push(Op::Resolve(0, how));
                if !matches!(how, crate::Resolve::Retry) {
                    ops.extend([Write(1, 0), Fire("Continue", 0)]);
                }
                ops.push(Complete(0, outcome));
                cases.push((format!("{how:?} then {outcome:?}, input {input}"), ops));
            }
        }
    }
    cases
}

/// The kinds of executor call the fixed cases must replay at least once.
const CALL_KINDS: [&str; 12] = [
    "write",
    "retract",
    "tick",
    "fire Continue",
    "fire Handoff",
    "complete Done",
    "complete Failed",
    "complete FailedRetryable",
    "complete Unknown",
    "resolve Verify",
    "resolve Retry",
    "resolve Drop",
];

fn call_kind(call: &str) -> String {
    let w: Vec<&str> = call.split(' ').collect();
    match w[0] {
        "complete" | "resolve" => format!("{} {}", w[0], w[3]),
        "fire" => format!("fire {}", w[1]),
        other => other.to_owned(),
    }
}

struct Harness {
    exec: Executor<V>,
    shape: Shape,
    /// The places outside calls write and retract, indexed by `Op::Write`.
    written: Vec<String>,
    /// Why the run ended before its last op: the executor's own refusal of
    /// a call, which the spec has no step for.
    ended: Option<String>,
    now: Duration,
    open: Vec<EffectRequest<V>>,
    next_caller: u64,
    /// Verify and Drop calls of a parked attempt while its transition runs.
    resolves_beside: usize,
    /// Retries of a parked attempt that the executor refused while its
    /// transition runs.
    refused_retries: usize,
    /// The transition and held row of each commit of a take that a reader
    /// waits on while another attempt of its transition and subject is
    /// parked or runs.
    front_commits: Vec<(String, String)>,
    /// The occurrences the calls of the current op settled terminally.
    handed: Vec<OccurrenceId>,
}

impl Harness {
    fn new(net: &Path) -> Self {
        Self::with(net, PROBED.iter().map(|p| p.to_string()).collect())
    }

    fn with(net: &Path, written: Vec<String>) -> Self {
        let def = generate::read_net(net).unwrap_or_else(|e| panic!("{}: {e}", net.display()));
        let shape = generate::shape(&def).unwrap_or_else(|e| panic!("{}: {e}", net.display()));
        let exec = Executor::new(def).unwrap_or_else(|e| panic!("{e:?}"));
        Self {
            exec,
            shape,
            written,
            ended: None,
            now: Duration::ZERO,
            open: vec![],
            next_caller: 0,
            resolves_beside: 0,
            refused_retries: 0,
            front_commits: vec![],
            handed: vec![],
        }
    }

    fn note_front_commit(&mut self, take: &OccurrenceId, t: &str, s: &Subject) {
        let parked = self.parked();
        let mut open = parked
            .iter()
            .map(|(o, pt, ps)| (o, pt.as_str(), ps))
            .chain(self.exec.in_flight().map(|(_, pt, ps, o)| (o, pt, ps)));
        if !open.any(|(o, pt, ps)| o != take && pt == t && ps == s) {
            return;
        }
        for (_, edges) in self.exec.held() {
            for (p, _, o) in edges {
                if &o == take {
                    self.front_commits.push((t.to_owned(), p.to_string()));
                }
            }
        }
    }

    fn take_requests(
        &mut self,
        requests: Vec<EffectRequest<V>>,
        settled: Vec<(OccurrenceId, Settled)>,
    ) {
        self.handed.extend(settled.into_iter().map(|(id, _)| id));
        self.open.extend(requests);
        let live: Vec<_> = self.exec.in_flight().map(|(id, ..)| id).collect();
        self.open.retain(|r| live.contains(&r.attempt));
    }

    fn outputs(&self, t: &str, s: &Subject) -> Vec<petri_workflow::exec::Output<V>> {
        let t = self
            .shape
            .transitions
            .iter()
            .find(|d| d.name == t)
            .unwrap_or_else(|| panic!("no transition {t}"));
        t.produces
            .iter()
            .chain(&t.facts)
            .map(|p| petri_workflow::exec::Output::new(p, s, fresh_content()))
            .collect()
    }

    fn parked(&self) -> Vec<(OccurrenceId, String, Subject)> {
        let tokens = self.exec.tokens();
        tokens
            .subjects(OUTCOME_UNKNOWN)
            .into_iter()
            .map(|o| {
                let token = tokens.token(OUTCOME_UNKNOWN, &o).expect("listed");
                let Payload::Parked {
                    transition,
                    subject,
                    ..
                } = &token.payload
                else {
                    panic!("{OUTCOME_UNKNOWN} of {o} holds {:?}", token.payload)
                };
                let occurrence = self
                    .exec
                    .occurrences()
                    .map(|(id, _)| id.clone())
                    .find(|id| id.to_string() == o.to_string())
                    .expect("a parked occurrence is known");
                (occurrence, transition.to_string(), subject.clone())
            })
            .collect()
    }

    fn complete(&mut self, r: EffectRequest<V>, outcome: Outcome) -> Option<String> {
        let result = match outcome {
            Outcome::Done => EffectResult::Done(self.outputs(&r.transition, &r.subject)),
            Outcome::Failed => EffectResult::Failed(Cause::definite("exit 1")),
            Outcome::FailedRetryable => EffectResult::Failed(Cause::retryable("exit 2")),
            Outcome::Unknown => EffectResult::Unknown(Cause::definite("exit 137")),
        };
        if matches!(outcome, Outcome::Done) {
            self.note_front_commit(&r.occurrence, &r.transition, &r.subject);
        }
        let q = self.exec.complete(r.attempt, result, self.now);
        let q = self.quiesced(q, "complete")?;
        self.take_requests(q.requests, q.settled);
        Some(format!(
            "complete {} {} {outcome:?}",
            r.transition, r.subject
        ))
    }

    /// The quiesced result of a call; `None` with the run ended when the
    /// executor finds no quiescence, a refusal the spec has no step for.
    fn quiesced<T>(
        &mut self,
        q: Result<petri_workflow::exec::Quiesced<T, V>, ExecError>,
        call: &str,
    ) -> Option<petri_workflow::exec::Quiesced<T, V>> {
        match q {
            Ok(q) => Some(q),
            Err(ExecError::NoQuiescence(n)) => {
                self.ended = Some(format!("{call}: no quiescence after {n} rounds"));
                None
            }
            Err(e) => panic!("{call}: {e:?}"),
        }
    }

    /// Runs `op`; `Some(name)` when the executor took it, naming the call.
    fn apply(&mut self, op: &Op) -> Option<String> {
        let subject = |i: usize| SUBJECTS[i];
        match *op {
            Op::Write(p, s) => {
                let place = self.written[p].clone();
                let q = self
                    .exec
                    .write(&place, subject(s), fresh_content(), self.now);
                let q = self.quiesced(q, "write")?;
                self.take_requests(q.requests, q.settled);
                Some(format!("write {place} {}", subject(s)))
            }
            Op::Retract(p, s) => {
                let place = self.written[p].clone();
                self.exec.tokens().token(&place, subject(s))?;
                let q = self.exec.retract(&place, subject(s), self.now);
                let q = self.quiesced(q, "retract")?;
                self.take_requests(q.requests, q.settled);
                Some(format!("retract {place} {}", subject(s)))
            }
            Op::Fire(t, s) => {
                self.next_caller += 1;
                let id = CallerId::new(&format!("call-{}", self.next_caller));
                match self.exec.fire(t, subject(s), id, Record::new(), self.now) {
                    Ok(q) => {
                        self.take_requests(q.requests, q.settled);
                        Some(format!("fire {t} {}", subject(s)))
                    }
                    Err(FireError::NotEnabled { .. }) => None,
                    Err(FireError::NoQuiescence(n)) => {
                        self.ended = Some(format!("fire {t}: no quiescence after {n} rounds"));
                        None
                    }
                    Err(e) => panic!("fire {t}: {e:?}"),
                }
            }
            Op::Complete(i, outcome) => {
                if self.open.is_empty() {
                    return None;
                }
                let r = self.open.remove(i % self.open.len());
                self.complete(r, outcome)
            }
            Op::Settle(t, s, outcome) => {
                let i = self
                    .open
                    .iter()
                    .position(|r| &*r.transition == t && r.subject.as_str() == subject(s))?;
                let r = self.open.remove(i);
                self.complete(r, outcome)
            }
            Op::Tick(seconds) => {
                self.now += Duration::from_secs(seconds);
                let requests = match self.exec.step(self.now) {
                    Ok(r) => r,
                    Err(ExecError::NoQuiescence(n)) => {
                        self.ended = Some(format!("tick: no quiescence after {n} rounds"));
                        return None;
                    }
                    Err(e) => panic!("step: {e:?}"),
                };
                self.take_requests(requests.requests, requests.settled);
                Some(format!("tick {seconds}s"))
            }
            Op::Resolve(i, how) => {
                let parked = self.parked();
                if parked.is_empty() {
                    return None;
                }
                let (occurrence, t, s) = parked[i % parked.len()].clone();
                let resolution = match how {
                    Resolve::Verify => Resolution::Verify(self.outputs(&t, &s)),
                    Resolve::Retry => Resolution::Retry,
                    Resolve::Drop => Resolution::Drop,
                };
                if !matches!(how, Resolve::Retry) {
                    self.note_front_commit(&occurrence, &t, &s);
                }
                let running = self
                    .exec
                    .tokens()
                    .token(&format!("{t}.Running"), &s)
                    .is_some();
                let q = match self.exec.resolve(&occurrence, resolution, self.now) {
                    // The spec has no step for a retry beside a running
                    // attempt.
                    Err(ExecError::RetryWhileRunning { .. }) => {
                        self.refused_retries += 1;
                        return None;
                    }
                    q => q,
                };
                self.resolves_beside += usize::from(running);
                let q = self.quiesced(q, "resolve")?;
                self.take_requests(q.requests, q.settled);
                Some(format!("resolve {t} {s} {how:?}"))
            }
        }
    }

    /// The marking as the spec's variables, as a condition on the primed ones.
    /// The spec's moved set and unknown flag have no public reading, and the
    /// attempt count only while an attempt is in flight, so the condition
    /// leaves the rest free.
    fn primed(&self) -> String {
        let tokens = self.exec.tokens();
        let fun = |f: &dyn Fn(&str) -> String| {
            format!(
                "[x \\in Subj |-> CASE {}]",
                SUBJECTS
                    .iter()
                    .map(|s| format!("x = {s} -> {}", f(s)))
                    .collect::<Vec<_>>()
                    .join(" [] ")
            )
        };
        let b = |x: bool| {
            if x {
                "TRUE".to_owned()
            } else {
                "FALSE".to_owned()
            }
        };
        let mut parts = vec![];
        for p in &self.shape.places {
            let v = match p.disc {
                Disc::Bool => fun(&|s| b(tokens.token(&p.name, s).is_some())),
                Disc::Fifo => fun(&|s| tokens.row(&p.name, s).count().to_string()),
                Disc::Pool(_) => tokens.free(&p.name).to_string(),
            };
            parts.push(format!("{}' = {v}", p.name));
        }
        let parked = self.parked();
        let numbers: std::collections::BTreeMap<_, _> = self.exec.attempt_numbers().collect();
        let mut in_flight = std::collections::BTreeMap::new();
        for (id, t, s, _) in self.exec.in_flight() {
            in_flight.insert(
                (t.to_owned(), s.as_str().to_owned()),
                numbers.get(&id).copied().unwrap_or(0),
            );
        }
        // The attempt count of a run is readable only while one of its
        // attempts is in flight: 0 once its run has ended.
        for ((t, s), n) in &in_flight {
            parts.push(format!("{t}_attempts'[{s}] = {n}"));
        }
        for t in self
            .shape
            .transitions
            .iter()
            .filter(|t| t.receiver.is_some())
        {
            let n = &t.name;
            parts.push(format!(
                "{n}_running' = {}",
                fun(&|s| b(tokens.token(&format!("{n}.Running"), s).is_some()))
            ));
            for s in SUBJECTS {
                let count = parked
                    .iter()
                    .filter(|(_, pt, ps)| pt == n && ps.as_str() == s)
                    .count();
                parts.push(format!("Len({n}_parked'[{s}]) = {count}"));
            }
            parts.push(format!(
                "{n}_mark' = {}",
                fun(&|s| b(self.exec.mark(n, s).is_some()))
            ));
            parts.push(format!(
                "{n}_retry' = {}",
                fun(&|s| b(tokens.token(&format!("{n}.RetryPending"), s).is_some()))
            ));
        }
        parts.join(" /\\ ")
    }
}

/// The generated spec, with each executor call granted exactly one outside
/// action, named in `did`, so that a call cannot be explained by another
/// action that leaves the same marking (a write of a row that is present).
/// A timer call may fire any timers.
fn trace_module(net: &str, behaviour: &str) -> String {
    let disjuncts = |def: &str| -> Vec<String> {
        if net.contains(&format!("\n{def} == FALSE\n")) {
            return vec![];
        }
        let start = net
            .find(&format!("{def} == \\E s \\in Subj :\n"))
            .expect(def);
        net[start..]
            .lines()
            .skip(1)
            .take_while(|l| l.starts_with("  \\/ "))
            .map(|l| l.trim_start_matches("  \\/ ").to_owned())
            .collect()
    };
    let mut labelled = vec![];
    for d in disjuncts("ManualNext")
        .into_iter()
        .chain(disjuncts("CallNext"))
    {
        match d.strip_prefix("\\E r \\in {FALSE, TRUE} : ") {
            Some(call) => {
                let name = call.split('(').next().unwrap();
                let t = name.strip_prefix("Failed_").unwrap();
                labelled.push(format!("{name}(s, FALSE) /\\ did' = <<\"{name}\", s>>"));
                labelled.push(format!(
                    "{name}(s, TRUE) /\\ did' = <<\"FailedRetryable_{t}\", s>>"
                ));
            }
            None => {
                let call = d.rsplit(" : ").next().unwrap();
                let name = call.split('(').next().unwrap();
                labelled.push(format!("{d} /\\ did' = <<\"{name}\", s>>"));
            }
        }
    }
    format!(
        r#"---- MODULE {behaviour}Trace ----
EXTENDS {behaviour}
VARIABLES grant, calls, did
TraceInit == Init /\ grant = "none" /\ calls = 0 /\ did = <<>>
Grant(g) == grant # "call" /\ grant' = g /\ calls' = calls + 1 /\ UNCHANGED <<vars, did>>
Labelled == \E s \in Subj :
  \/ {labelled}
TraceNext ==
  \/ AutoNext /\ UNCHANGED <<grant, calls, did>>
  \/ grant = "call" /\ Labelled /\ grant' = "none" /\ UNCHANGED calls
  \/ grant = "tick" /\ TimerNext /\ did' = <<"tick">> /\ UNCHANGED <<grant, calls>>
  \/ Grant("call")
  \/ Grant("tick")
====
"#,
        labelled = if labelled.is_empty() {
            "FALSE".to_owned()
        } else {
            labelled.join("\n  \\/ ")
        }
    )
}

/// The spec action an executor call is: `<<name, subject>>`, or `None` for a
/// tick, which fires any due timers.
fn label(call: &str, shape: &Shape) -> Option<String> {
    let w: Vec<&str> = call.split(' ').collect();
    let name = match w[0] {
        "tick" => return None,
        "write" => format!("Write_{}", w[1]),
        "retract" => format!("Retract_{}", w[1]),
        "fire" => {
            let t = shape
                .transitions
                .iter()
                .find(|t| t.name == w[1])
                .expect(call);
            let kind = if t.receiver.is_some() {
                "Start"
            } else {
                "Fire"
            };
            format!("{kind}_{}", w[1])
        }
        "complete" => match w[3] {
            "Done" => format!("Done_{}", w[1]),
            "Failed" => format!("Failed_{}", w[1]),
            "FailedRetryable" => format!("FailedRetryable_{}", w[1]),
            "Unknown" => format!("Unknown_{}", w[1]),
            other => panic!("outcome {other}"),
        },
        "resolve" => format!("Resolve{}_{}", w[3], w[1]),
        other => panic!("call {other}"),
    };
    Some(format!("<<\"{name}\", {}>>", w[2]))
}

struct Spec {
    net: PathBuf,
    prepared: tla_checker::load::Prepared,
    defs: tla_checker::eval::Definitions,
}

/// The hand-written environment the generated modules extend.
enum Env<'a> {
    /// WorkRuntimeEnv.tla, which the work-runtime nets share.
    WorkRuntime,
    /// The environment of a drawn net, which allows everything.
    Drawn(&'a drawn_net::Net),
}

const WORK_RUNTIME: generate::Names<'static> = generate::Names {
    source: "crates/holon-net/nets/work-runtime.yaml",
    shape: "WorkRuntimeShape",
    env: "WorkRuntimeEnv",
    behaviour: "WorkRuntimeNet",
};

fn rule() -> String {
    let rule = std::env::var("CONFORMANCE_RULE").unwrap_or_else(|_| "executor".to_owned());
    assert!(
        rule == "executor" || rule == "L0",
        "CONFORMANCE_RULE is executor or L0, not {rule}"
    );
    rule
}

/// The work-runtime spec, written to a directory of its own: tests call it
/// in parallel.
fn spec() -> Spec {
    static SPEC_DIR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = SPEC_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    spec_in(
        net_path(),
        &Env::WorkRuntime,
        &format!("conformance-spec-{n}"),
    )
    .unwrap_or_else(|e| panic!("{e}"))
}

/// The scratch space of this test process, under the system temp dir: the gate
/// refuses files that a test leaves under `target/`.
fn scratch_root() -> PathBuf {
    std::env::temp_dir().join(format!("conformance-{}", std::process::id()))
}

/// The spec of `net_file`: its modules from the generator, in the directory
/// `dir` of the test's scratch space. `Err` is the generator's refusal.
fn spec_in(net_file: PathBuf, env: &Env<'_>, dir: &str) -> Result<Spec, generate::GenError> {
    let dir = scratch_root().join(dir);
    std::fs::create_dir_all(&dir).unwrap();
    let def =
        generate::read_net(&net_file).unwrap_or_else(|e| panic!("{}: {e}", net_file.display()));
    let names = match env {
        Env::WorkRuntime => WORK_RUNTIME,
        Env::Drawn(_) => drawn_net::NAMES,
    };
    let modules = generate::generate(&def, &names)?;
    let env_text = match env {
        Env::WorkRuntime => std::fs::read_to_string(
            drawn_net::manifest_dir().join("../../docs/Testing/ModelChecking/WorkRuntimeEnv.tla"),
        )
        .unwrap(),
        // The stubs of TLC's own names serve the SANY clash check only, and
        // tla-checker reads `Any` as a keyword.
        Env::Drawn(net) => drawn_net::env(net)
            .lines()
            .filter(|l| {
                !drawn_net::TLC_NAMES
                    .iter()
                    .any(|n| *l == format!("{n} == TRUE"))
            })
            .map(|l| format!("{l}\n"))
            .collect(),
    };
    for (module, text) in [
        (names.shape, &modules.shape),
        (names.env, &env_text),
        (names.behaviour, &modules.behaviour),
    ] {
        std::fs::write(dir.join(format!("{module}.tla")), text).unwrap();
    }
    let net = &modules.behaviour;
    let trace = dir.join(format!("{}Trace.tla", names.behaviour));
    std::fs::write(&trace, trace_module(net, names.behaviour)).unwrap();
    let shape = generate::shape(&def).expect("the generation above shaped the net");
    let mut constants = format!(
        "CONSTANTS\n  Subj = {{j1, j2, j3}}\n  FiringRule = \"{}\"\n",
        rule()
    );
    if matches!(env, Env::WorkRuntime) {
        constants.push_str("  World = \"full\"\n");
    }
    for p in &shape.places {
        if let Disc::Pool(n) = p.disc {
            constants.push_str(&format!("  Pool_{} = {n}\n", p.name));
        }
    }
    let cfg = dir.join(format!("{}Trace.cfg", names.behaviour));
    std::fs::write(&cfg, format!("{constants}INIT TraceInit\nNEXT TraceNext\n")).unwrap();
    let prepared = tla_checker::load::prepare_from_path(&trace, Some(&cfg), &[])
        .unwrap_or_else(|e| panic!("tla-checker cannot load the generated spec: {e:?}"));
    let defs = tla_checker::scenario::build_definitions(&prepared.spec);
    Ok(Spec {
        net: net_file,
        prepared,
        defs,
    })
}

fn net_path() -> PathBuf {
    drawn_net::manifest_dir().join("../../crates/holon-net/nets/work-runtime.yaml")
}

/// The executor's run of a case: the trace of its calls as spec steps.
struct Run {
    text: String,
    /// Each call taken, with the executor's state after it.
    calls: Vec<(String, String)>,
    /// The most auto firings one call made, plus its own step or, for a tick,
    /// the timers of the attempts open before it: a bound on the unobserved
    /// spec steps the search needs.
    need: usize,
    ended: Option<String>,
    /// The calls after which an attempt runs beside a parked attempt of the
    /// same transition and subject.
    second_starts: usize,
    /// The calls after which an attempt is parked.
    parked: usize,
    resolves_beside: usize,
    refused_retries: usize,
    front_commits: Vec<(String, String)>,
    /// Every (reader, take) pair of a reader that waits on a parked take,
    /// after any call.
    held_on_parked: Vec<(String, String)>,
    /// The transitions of the auto firings of each call.
    auto_fired: Vec<Vec<String>>,
    /// The first call after which an attempt runs for a subject the spec
    /// does not have: that call is no spec step.
    outside: Option<String>,
}

/// Runs `ops` on `h` until the executor ends the run.
fn run(mut h: Harness, ops: &[Op]) -> Run {
    let mut r = Run {
        text: String::new(),
        calls: vec![],
        need: 0,
        ended: None,
        second_starts: 0,
        parked: 0,
        resolves_beside: 0,
        refused_retries: 0,
        front_commits: vec![],
        held_on_parked: vec![],
        auto_fired: vec![],
        outside: None,
    };
    for op in ops {
        let ids_before: Vec<OccurrenceId> =
            h.exec.occurrences().map(|(id, _)| id.clone()).collect();
        let timers: usize = h
            .exec
            .in_flight()
            .map(|(_, t, _, _)| t.to_string())
            .chain(h.parked().into_iter().map(|p| p.1))
            .map(|t| {
                let t = h
                    .shape
                    .transitions
                    .iter()
                    .find(|u| u.name == t)
                    .expect("a net transition");
                usize::from(t.run_timer) + usize::from(t.abandon)
            })
            .sum();
        let call = h.apply(op);
        (r.resolves_beside, r.refused_retries) = (h.resolves_beside, h.refused_retries);
        r.front_commits.clone_from(&h.front_commits);
        if let Some(why) = h.ended.take() {
            r.ended = Some(why);
            break;
        }
        for c in h.exec.conditions() {
            if let Condition::WaitsOnParkedTake { reader, take, .. } = c {
                let pair = (reader.to_string(), take.to_string());
                if !r.held_on_parked.contains(&pair) {
                    r.held_on_parked.push(pair);
                }
            }
        }
        let started: BTreeSet<OccurrenceId> = h
            .exec
            .occurrences()
            .map(|(id, _)| id.clone())
            .chain(std::mem::take(&mut h.handed))
            .filter(|id| !ids_before.contains(id))
            .collect();
        r.auto_fired.push(
            started
                .iter()
                .filter_map(|id| match id {
                    OccurrenceId::Minted { transition, .. } => Some(transition.to_string()),
                    _ => None,
                })
                .collect(),
        );
        let Some(call) = call else { continue };
        let fired = started.len();
        let own = usize::from(call.starts_with("fire "));
        let tick = call.starts_with("tick");
        r.need = r.need.max(fired - own + if tick { timers } else { 1 });
        let parked = h.parked();
        r.parked += usize::from(!parked.is_empty());
        if h.exec
            .in_flight()
            .any(|(_, t, s, _)| parked.iter().any(|(_, pt, ps)| pt == t && ps == s))
        {
            r.second_starts += 1;
        }
        let k = r.calls.len() + 1;
        if let Some((_, t, s, _)) = h
            .exec
            .in_flight()
            .find(|(_, _, s, _)| !SUBJECTS.contains(&s.as_str()))
        {
            r.outside = Some(format!(
                "call {k} ({call}) starts {t} for {s}, which is no subject of the spec"
            ));
            break;
        }
        let ends = match label(&call, &h.shape) {
            Some(did) => format!("grant' = \"none\" /\\ did' = {did}"),
            None => "grant' = \"tick\"".to_owned(),
        };
        r.text.push_str(&format!(
            "step: {ends} /\\ calls' = {k} /\\ {}\n",
            h.primed()
        ));
        r.calls.push((
            call,
            format!(
                "{}\n  executor held readers: {:?}\n  executor conditions: {:?}",
                h.primed(),
                h.exec.held(),
                h.exec.conditions()
            ),
        ));
    }
    r
}

/// The cap on one case's search, CONFORMANCE_TIME_CAP seconds.
fn time_cap() -> Duration {
    Duration::from_secs(std::env::var("CONFORMANCE_TIME_CAP").map_or(300, |v| {
        v.parse()
            .expect("CONFORMANCE_TIME_CAP is a number of seconds")
    }))
}

/// Replays `run` as spec steps, each reached by at most `depth` unobserved
/// steps. `Err` when a call is no spec step, when a call fired more than the
/// search reaches, when the search takes longer than `cap`, or when
/// tla-checker gives no verdict.
fn replay(spec: &Spec, run: &Run, depth: usize, cap: Duration) -> Result<(), String> {
    if run.need > depth {
        return Err(format!(
            "a call fires {} steps, above the search depth {depth}: calls {:?}",
            run.need,
            run.calls.iter().map(|c| &c.0).collect::<Vec<_>>()
        ));
    }
    if let Some(why) = &run.outside {
        return Err(format!("{why}: no spec step"));
    }
    let t0 = std::time::Instant::now();
    let scenario = tla_checker::scenario::parse_scenario(&run.text)
        .map_err(|e| format!("no verdict: tla-checker cannot parse the trace: {e}"))?;
    let no_verdict = |e: tla_checker::eval::EvalError| {
        format!("no verdict: tla-checker cannot evaluate the trace: {e:?}")
    };
    let spec_ = &spec.prepared.spec;
    let mut constants = spec.prepared.domains.clone();
    tla_checker::config::bind_model_value_names(&mut constants, spec_, &spec.defs);
    let vars = &spec_.vars;
    let primed = tla_checker::eval::make_primed_names(vars);
    let next = spec_.next.as_ref().expect("the trace module defines Next");
    let init = spec_.init.as_ref().expect("the trace module defines Init");
    let mut env = constants.clone();
    let calls_at = vars
        .iter()
        .position(|v| &**v == "calls")
        .expect("the trace counts calls");
    let mut states: Vec<State> =
        tla_checker::eval::init_states(init, vars, &constants, &spec.defs).map_err(no_verdict)?;
    for (i, step) in scenario.steps.iter().enumerate() {
        let mut reached: Vec<State> = vec![];
        let mut seen: HashSet<State> = states.iter().cloned().collect();
        let mut frontier = states.clone();
        for d in 0..=depth {
            let mut further = vec![];
            for state in &frontier {
                for t in
                    tla_checker::eval::next_states(next, state, vars, &primed, &mut env, &spec.defs)
                        .map_err(no_verdict)?
                {
                    if matches_step(state, &t, step, &constants, vars, &spec.defs)
                        .map_err(no_verdict)?
                        && !reached.contains(&t.state)
                    {
                        reached.push(t.state.clone());
                    }
                    // A second grant starts the next call, which no path of
                    // this one reaches.
                    let next_call =
                        t.state.values[calls_at] == tla_checker::ast::Value::Int(i as i64 + 2);
                    if d < depth && !next_call && seen.insert(t.state.clone()) {
                        further.push(t.state);
                    }
                }
            }
            if t0.elapsed() > cap {
                return Err(format!(
                    "the search took {:?}, above the time cap {cap:?}: no verdict",
                    t0.elapsed()
                ));
            }
            frontier = further;
        }
        assert!(
            !states.is_empty(),
            "the replay set of call {} is empty without a red",
            i + 1
        );
        if reached.is_empty() {
            let one = &states[0];
            let show = |x: &State| {
                vars.iter()
                    .zip(&x.values)
                    .map(|(v, x)| format!("{v} = {}", tla_checker::checker::format_value(x)))
                    .collect::<Vec<_>>()
                    .join(" /\\ ")
            };
            let successors: Vec<String> =
                tla_checker::eval::next_states(next, one, vars, &primed, &mut env, &spec.defs)
                    .map_err(no_verdict)?
                    .into_iter()
                    .map(|t| t.action.as_deref().unwrap_or("?").to_owned())
                    .collect();
            let calls = &run.calls;
            return Err(format!(
                "call {} ({}) leaves a marking no spec path of at most {depth} steps reaches from any of the {} spec states that match the calls before\n  after: {}\n  calls before: {:?}\n  one of those spec states: {}\n  its successors: {successors:?}\n  executor before the call: {}",
                i + 1,
                calls[i].0,
                states.len(),
                calls[i].1,
                calls[..i].iter().map(|c| &c.0).collect::<Vec<_>>(),
                show(one),
                if i == 0 {
                    "initial".to_owned()
                } else {
                    calls[i - 1].1.clone()
                }
            ));
        }
        states = reached;
    }
    Ok(())
}

/// Whether the spec step from `state` to `t` is the recorded `step`.
fn matches_step(
    state: &State,
    t: &tla_checker::ast::Transition,
    step: &tla_checker::scenario::ScenarioStep,
    constants: &tla_checker::ast::Env,
    vars: &[Arc<str>],
    defs: &tla_checker::eval::Definitions,
) -> Result<bool, tla_checker::eval::EvalError> {
    use tla_checker::scenario::ScenarioStep;
    let condition = match step {
        ScenarioStep::Condition(c) => Some(c),
        ScenarioStep::Action { name, condition } => {
            if t.action.as_deref() != Some(&**name) {
                return Ok(false);
            }
            condition.as_ref()
        }
    };
    let Some(condition) = condition else {
        return Ok(true);
    };
    let mut env = constants.clone();
    for (i, v) in vars.iter().enumerate() {
        env.insert(v.clone(), state.values[i].clone());
        env.insert(
            tla_checker::intern::primed_name(v),
            t.state.values[i].clone(),
        );
    }
    match tla_checker::eval::eval(condition, &mut env, defs)? {
        tla_checker::ast::Value::Bool(b) => Ok(b),
        other => panic!("a trace condition is Boolean, not {other:?}"),
    }
}

/// Runs `ops` on the work-runtime nets and replays every call the executor
/// took as a spec step, each searched as deep as the steps its call fires, at
/// least `MAX_STUTTER` and at most `DRAWN_DEPTH_CAP`; a deeper call is an
/// `Err`.
fn conforms(spec: &Spec, ops: &[Op]) -> Result<Vec<String>, String> {
    let r = run(Harness::new(&spec.net), ops);
    if let Some(why) = &r.ended {
        return Err(format!("the executor ended the run: {why}"));
    }
    replay(
        spec,
        &r,
        r.need.clamp(MAX_STUTTER, DRAWN_DEPTH_CAP),
        time_cap(),
    )?;
    Ok(r.calls.into_iter().map(|c| c.0).collect())
}

fn cases() -> u32 {
    std::env::var("CONFORMANCE_CASES")
        .map_or(64, |v| v.parse().expect("CONFORMANCE_CASES is a number"))
}

/// The seed of the random cases: `CONFORMANCE_SEED`, else a fresh one. The
/// run prints it, so a red draw replays with the same seed.
fn seed() -> u64 {
    std::env::var("CONFORMANCE_SEED").map_or_else(
        |_| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos() as u64
        },
        |v| v.parse().expect("CONFORMANCE_SEED is a number"),
    )
}

/// The cap on shrink steps: one step replays a whole case through the spec,
/// which takes minutes on a long failing case.
fn shrink_cap() -> u32 {
    std::env::var("CONFORMANCE_SHRINK")
        .map_or(16, |v| v.parse().expect("CONFORMANCE_SHRINK is a number"))
}

#[test]
fn every_executor_call_is_a_spec_step() {
    let spec = spec();
    // A tick that fires no timer is a call that changes nothing.
    let every_call_taken: Vec<(String, Vec<Op>)> = vec![
        // A rewrite of a present row leaves the marking as it is; the call
        // label keeps it from explaining the unknown outcome.
        (
            "rewrite beside an unknown outcome".to_owned(),
            vec![
                Op::Write(2, 1),
                Op::Write(0, 1),
                Op::Write(0, 0),
                Op::Fire("Handoff", 1),
                Op::Complete(0, Outcome::Unknown),
                Op::Complete(0, Outcome::FailedRetryable),
            ],
        ),
        ("job beside waiting".to_owned(), job_beside_waiting()),
        ("idle tick".to_owned(), vec![Op::Tick(30)]),
        // A run timer ends the run of an attempt still in flight; nothing
        // else in the marking shows it.
        ("run timer ends run".to_owned(), run_timer_ends_run()),
        ("every call kind".to_owned(), every_call_kind()),
        (
            "reader beside a superseded take".to_owned(),
            reader_beside_a_superseded_take(),
        ),
        (
            "failed take after a newer token".to_owned(),
            failed_take_after_a_newer_token(),
        ),
        (
            "failed take beside a newer FIFO token".to_owned(),
            failed_take_beside_a_newer_fifo_token(),
        ),
        (
            "reader beside a parked superseded take".to_owned(),
            reader_beside_a_parked_superseded_take(),
        ),
        (
            "retried take superseded while parked".to_owned(),
            retried_take_superseded_while_parked(),
        ),
        // A write of a row the take does not consume leaves the take
        // unsuperseded: the Stalled reader stays held across a later call.
        (
            "rewrite beside a held reader, take open".to_owned(),
            vec![
                Op::Write(0, 0),
                Op::Write(2, 0),
                Op::Fire("Handoff", 0),
                Op::Write(0, 0),
                Op::Write(2, 0),
            ],
        ),
        // With Agent retracted no Stalled reader refills the row, so only
        // the failed take's restore puts Stalled back.
        (
            "failed take restores its token beside no reader".to_owned(),
            vec![
                Op::Write(0, 0),
                Op::Write(2, 0),
                Op::Fire("Handoff", 0),
                Op::Retract(0, 0),
                Op::Complete(0, Outcome::Failed),
            ],
        ),
        // A rewrite of the read row makes the held Stalled reader stale.
        (
            "rewrite beside a held reader, take done".to_owned(),
            vec![
                Op::Write(0, 0),
                Op::Write(2, 0),
                Op::Fire("Handoff", 0),
                Op::Write(0, 0),
                Op::Complete(0, Outcome::Done),
            ],
        ),
        (
            "rewrite beside a held reader, take failed".to_owned(),
            vec![
                Op::Write(0, 0),
                Op::Write(2, 0),
                Op::Fire("Handoff", 0),
                Op::Write(0, 0),
                Op::Complete(0, Outcome::Failed),
            ],
        ),
    ];
    // Fixed cases in which the executor may refuse some calls, each with the
    // call it must take.
    let mut must_take: Vec<(String, Vec<Op>, String)> = vec![(
        "retry after unknown with retracted read".to_owned(),
        retry_after_unknown_with_retracted_read(),
        "complete StartJob j1 Done".to_owned(),
    )];
    // A drawn case in which one call fires 6 steps, above `MAX_STUTTER`.
    must_take.push((
        "a call that fires more steps than the least search depth".to_owned(),
        vec![
            Op::Write(0, 2),
            Op::Write(0, 1),
            Op::Write(1, 1),
            Op::Write(1, 2),
            Op::Tick(10801),
            Op::Complete(4859041802567534538, Outcome::Unknown),
            Op::Fire("Continue", 2),
            Op::Fire("Continue", 2),
            Op::Fire("Handoff", 0),
            Op::Tick(61),
            Op::Write(0, 0),
            Op::Complete(10943156342412088903, Outcome::Done),
            Op::Complete(17980692096823811562, Outcome::Unknown),
            Op::Complete(11425098549519979198, Outcome::Done),
            Op::Fire("Continue", 1),
            Op::Tick(10801),
            Op::Complete(10479797555672608738, Outcome::Done),
            Op::Fire("Continue", 0),
            Op::Write(0, 0),
            Op::Write(1, 0),
            Op::Complete(4364236938090038135, Outcome::Unknown),
            Op::Complete(3249168494620662826, Outcome::Unknown),
            Op::Tick(301),
            Op::Fire("Continue", 1),
            Op::Resolve(998944058068703489, crate::Resolve::Drop),
            Op::Fire("Handoff", 1),
            Op::Write(0, 1),
            Op::Write(2, 1),
            Op::Write(1, 1),
            Op::Write(0, 1),
        ],
        "tick 10801s".to_owned(),
    ));
    for (name, ops) in parked_resolution_cases() {
        let how = format!(
            "{:?}",
            ops.iter()
                .find_map(|o| match o {
                    Op::Resolve(_, how) => Some(*how),
                    _ => None,
                })
                .unwrap()
        );
        must_take.push((name, ops, format!("resolve StartJob j1 {how}")));
    }
    let mut kinds = std::collections::BTreeMap::<String, usize>::new();
    let mut red = vec![];
    let all = every_call_taken
        .iter()
        .map(|(n, ops)| (n, ops, None))
        .chain(must_take.iter().map(|(n, ops, call)| (n, ops, Some(call))));
    for (name, ops, must) in all {
        let t0 = std::time::Instant::now();
        let calls = match conforms(&spec, ops) {
            Ok(calls) => calls,
            Err(e) => {
                eprintln!("fixed case {name}: RED {ops:?}\n{e}");
                red.push(name.clone());
                continue;
            }
        };
        eprintln!(
            "fixed case {name}: conforms, {} calls, in {:?}",
            calls.len(),
            t0.elapsed()
        );
        match must {
            None => assert_eq!(
                calls.len(),
                ops.len(),
                "the fixed case {name} must reach the executor on every call: {calls:?}"
            ),
            Some(call) => {
                assert!(
                    calls.contains(call),
                    "the fixed case {name} must reach the executor with `{call}`: {calls:?}"
                );
                eprintln!("  last call taken: {}", calls[calls.len() - 1]);
            }
        }
        for c in &calls {
            *kinds.entry(call_kind(c)).or_default() += 1;
        }
    }
    assert!(
        red.is_empty(),
        "fixed cases with a call that is no spec step: {red:?}"
    );
    eprintln!("call kinds replayed by the fixed cases: {kinds:?}");
    for k in CALL_KINDS {
        assert!(
            kinds.contains_key(k),
            "no fixed case replays a {k} call: {kinds:?}"
        );
    }
    let seed = seed();
    eprintln!(
        "random cases: {}, seed {seed}, shrink cap {}",
        cases(),
        shrink_cap()
    );
    let mut bytes = [0u8; 32];
    bytes[..8].copy_from_slice(&seed.to_le_bytes());
    let mut runner = TestRunner::new_with_rng(
        Config {
            cases: cases(),
            failure_persistence: None,
            max_shrink_iters: shrink_cap(),
            ..Config::default()
        },
        TestRng::from_seed(RngAlgorithm::ChaCha, &bytes),
    );
    let total = std::cell::Cell::new(0usize);
    let result = runner.run(&proptest::collection::vec(op(), 1..40), |ops| {
        let t0 = std::time::Instant::now();
        let verdict = conforms(&spec, &ops);
        eprintln!(
            "case of {} ops: {} in {:?}",
            ops.len(),
            verdict.as_ref().map_or_else(
                |e| e.lines().next().unwrap_or("").to_owned(),
                |c| format!("{} calls conform", c.len())
            ),
            t0.elapsed()
        );
        if let Err(e) = &verdict {
            eprintln!("FAILING {ops:?}\n{e}");
        }
        let calls = verdict.map_err(TestCaseError::fail)?;
        total.set(total.get() + calls.len());
        Ok(())
    });
    if let Err(e) = result {
        panic!("seed {seed}: {e}");
    }
    eprintln!(
        "conformance: {} fixed cases, {} random cases (seed {seed}), {} executor calls replayed by the random cases",
        every_call_taken.len() + must_take.len(),
        cases(),
        total.get()
    );
}

/// A definite StartJob failure keeps the subject from starting again: new
/// waiting tokens and a new Budget row do not clear the failure mark, and the
/// spec agrees on every call.
#[test]
fn definite_failure_blocks_the_subject() {
    use Op::*;
    let spec = spec();
    let ops = vec![
        Write(0, 0),
        Write(1, 0),
        Fire("Continue", 0),
        Complete(0, Outcome::Failed),
        Fire("Continue", 0),
        Write(1, 0),
        Fire("Continue", 0),
        Tick(3 * 3600 + 1),
        Fire("Continue", 0),
    ];
    let calls = conforms(&spec, &ops).unwrap_or_else(|e| panic!("{e}"));
    eprintln!("calls replayed: {calls:?}");
    let mut h = Harness::new(&net_path());
    for op in &ops {
        h.apply(op);
    }
    let waiting = h.exec.tokens().row("Waiting", SUBJECTS[0]).count();
    eprintln!(
        "after the failure: {} open effect requests, {waiting} waiting tokens",
        h.open.len()
    );
    assert!(
        h.open.is_empty(),
        "StartJob started again: {:?}",
        h.open.iter().map(|r| &r.transition).collect::<Vec<_>>()
    );
}

/// A newer Stalled token supersedes Handoff's open take of the older one.
#[test]
fn superseded_take_probe() {
    use Op::*;
    let spec = spec();
    let base = vec![
        Write(0, 0),
        Write(1, 0),
        Write(2, 0),
        Fire("Continue", 0),
        Fire("Handoff", 0),
        Complete(0, Outcome::Failed),
    ];
    let mut reader = base.clone();
    reader.push(Fire("Continue", 0));
    let mut restore = base.clone();
    restore.extend([
        Retract(0, 0),
        Fire("Continue", 0),
        Complete(0, Outcome::Failed),
    ]);
    for (name, ops) in [
        ("reader beside a superseded take", reader),
        ("failed take after a newer token", restore),
    ] {
        let mut h = Harness::new(&net_path());
        for op in &ops {
            let call = h.apply(op);
            eprintln!(
                "{name}: {op:?} -> {call:?}; Stalled j1 {}; held {:?}; open {:?}",
                h.exec.tokens().token("Stalled", "j1").is_some(),
                h.exec.held(),
                h.open
                    .iter()
                    .map(|r| r.transition.to_string())
                    .collect::<Vec<_>>()
            );
        }
        match conforms(&spec, &ops) {
            Ok(c) => eprintln!("PROBE {name}: conforms, {} calls", c.len()),
            Err(e) => panic!("PROBE {name}: RED\n{e}"),
        }
    }
}

/// A copy of the net with a pure auto reader of the FIFO row Waiting, enabled
/// once Card is written: StartJob's open take of one Waiting token holds the
/// reader while the row keeps another, also across a later call, and the
/// take's failure releases it. A commit would start the next take before the
/// reader under the L0 rule, which the executor does not.
#[test]
fn fifo_reader_held_during_a_take() {
    use Op::*;
    let net = drawn_net::manifest_dir().join("tests/fifo-reader.yaml");
    let spec = spec_in(
        net.clone(),
        &Env::WorkRuntime,
        "conformance-spec-fifo-reader",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let held = vec![
        Write(0, 0),
        Write(1, 0),
        Fire("Continue", 0),
        Fire("Continue", 0),
        Write(2, 0),
        Write(0, 0),
    ];
    let mut h = Harness::new(&net);
    for op in &held {
        assert!(h.apply(op).is_some(), "the executor refused {op:?}");
        let tokens = h.exec.tokens();
        eprintln!(
            "{op:?}: Waiting {}, Seen {}, held {:?}, open {:?}",
            tokens.row("Waiting", SUBJECTS[0]).count(),
            tokens.token("Seen", SUBJECTS[0]).is_some(),
            h.exec.held(),
            h.open
                .iter()
                .map(|r| r.transition.to_string())
                .collect::<Vec<_>>()
        );
    }
    let tokens = h.exec.tokens();
    assert_eq!(
        tokens.row("Waiting", SUBJECTS[0]).count(),
        1,
        "one Waiting token beside the take"
    );
    assert!(
        tokens.token("Seen", SUBJECTS[0]).is_none(),
        "the open take does not hold the Waiting reader"
    );
    let mut ops = held;
    ops.push(Complete(0, Outcome::Failed));
    h.apply(&ops[ops.len() - 1]).expect("the take fails");
    assert!(
        h.exec.tokens().token("Seen", SUBJECTS[0]).is_some(),
        "the take's end does not release the reader"
    );
    let calls = conforms(&spec, &ops).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        calls.len(),
        ops.len(),
        "every call reaches the executor: {calls:?}"
    );
    eprintln!(
        "fifo reader held during a take: conforms, {} calls",
        calls.len()
    );
}

/// Two subjects share the Cpu pool row; one commits its take, the other fails.
#[test]
fn pool_take_probe() {
    use Op::*;
    let spec = spec();
    let ops = vec![
        Write(0, 0),
        Write(1, 0),
        Write(0, 1),
        Write(1, 1),
        Fire("Continue", 0),
        Fire("Continue", 1),
        Complete(1, Outcome::Done),
        Complete(0, Outcome::Failed),
    ];
    let mut h = Harness::new(&net_path());
    for op in &ops {
        let call = h.apply(op);
        eprintln!(
            "pool: {op:?} -> {call:?}; free Cpu {}; open {:?}",
            h.exec.tokens().free("Cpu"),
            h.open
                .iter()
                .map(|r| format!("{} {}", r.transition, r.subject))
                .collect::<Vec<_>>()
        );
    }
    match conforms(&spec, &ops) {
        Ok(c) => eprintln!("PROBE pool: conforms, {} calls", c.len()),
        Err(e) => panic!("PROBE pool: RED\n{e}"),
    }
}

/// Handoff's own run timer puts its timeout port into Stalled, the row its
/// open take consumed: the newer token supersedes the take, so the Stalled
/// reader Peek does not wait on it once Budget is written.
#[test]
fn reader_beside_a_take_its_own_timeout_port_superseded() {
    use Op::*;
    let net = drawn_net::manifest_dir().join("tests/handoff-timeout.yaml");
    let spec = spec_in(
        net.clone(),
        &Env::WorkRuntime,
        "conformance-spec-handoff-timeout",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let ops = vec![
        Write(0, 0),
        Write(2, 0),
        Fire("Handoff", 0),
        Tick(301),
        Write(1, 0),
    ];
    let mut h = Harness::new(&net);
    for op in &ops {
        assert!(h.apply(op).is_some(), "the executor refused {op:?}");
        let tokens = h.exec.tokens();
        eprintln!(
            "{op:?}: Stalled {}, Seen {}, held {:?}, open {:?}",
            tokens.token("Stalled", SUBJECTS[0]).is_some(),
            tokens.token("Seen", SUBJECTS[0]).is_some(),
            h.exec.held(),
            h.open
                .iter()
                .map(|r| r.transition.to_string())
                .collect::<Vec<_>>()
        );
    }
    let calls = conforms(&spec, &ops).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        calls.len(),
        ops.len(),
        "every call reaches the executor: {calls:?}"
    );
    eprintln!(
        "reader beside a take its own timeout port superseded: conforms, {} calls",
        calls.len()
    );
}

/// Handoff's own run timer puts its timeout port into Card, a row its open
/// attempt read: the attempt is stale, so its Done commits the take and puts
/// no Waiting token.
#[test]
fn done_after_its_own_timeout_port_moved_a_read_row() {
    use Op::*;
    let net = drawn_net::manifest_dir().join("tests/handoff-timeout-read.yaml");
    let spec = spec_in(
        net.clone(),
        &Env::WorkRuntime,
        "conformance-spec-handoff-timeout-read",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let ops = vec![
        Write(0, 0),
        Write(2, 0),
        Fire("Handoff", 0),
        Tick(301),
        Complete(0, Outcome::Done),
    ];
    let mut h = Harness::new(&net);
    for op in &ops {
        assert!(h.apply(op).is_some(), "the executor refused {op:?}");
        let tokens = h.exec.tokens();
        eprintln!(
            "{op:?}: Stalled {}, Card {}, Waiting {}, open {:?}",
            tokens.token("Stalled", SUBJECTS[0]).is_some(),
            tokens.token("Card", SUBJECTS[0]).is_some(),
            tokens.row("Waiting", SUBJECTS[0]).count(),
            h.open
                .iter()
                .map(|r| r.transition.to_string())
                .collect::<Vec<_>>()
        );
    }
    let waiting = h.exec.tokens().row("Waiting", SUBJECTS[0]).count();
    assert_eq!(waiting, 0, "the stale Done puts no Waiting token");
    let calls = conforms(&spec, &ops).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        calls.len(),
        ops.len(),
        "every call reaches the executor: {calls:?}"
    );
    eprintln!(
        "done after its own timeout port moved a read row: conforms, {} calls",
        calls.len()
    );
}

#[test]
fn second_attempt_beside_parked_superseded_work_runtime() {
    use Op::*;
    use Outcome::*;
    let ops = vec![
        Write(0, 0),
        Fire("Continue", 0),
        Write(2, 0),
        Fire("Handoff", 0),
        Complete(0, Unknown),
        Complete(0, Unknown),
        Complete(0, Unknown),
        Write(1, 0),
        Complete(0, Failed),
        Fire("Handoff", 0),
        Complete(0, Done),
    ];
    let spec = spec();
    let mut h = Harness::new(&spec.net);
    for op in &ops {
        let took = h.apply(op);
        let tokens = h.exec.tokens();
        eprintln!(
            "wr: {op:?} -> {took:?}: Stalled {}, Waiting {}, held {:?}, open {:?}, parked {:?}",
            tokens.token("Stalled", SUBJECTS[0]).is_some(),
            tokens.row("Waiting", SUBJECTS[0]).count(),
            h.exec.held(),
            h.open
                .iter()
                .map(|r| r.transition.to_string())
                .collect::<Vec<_>>(),
            h.parked().iter().map(|p| p.1.clone()).collect::<Vec<_>>()
        );
    }
    match conforms(&spec, &ops) {
        Ok(calls) => eprintln!("PROBE wr-second-attempt: green, {} calls", calls.len()),
        Err(e) => panic!("PROBE wr-second-attempt: RED\n{e}"),
    }
}

/// The user resolves the parked attempt of Handoff while its second attempt
/// runs: Verify and Drop are spec steps, a Retry is refused by both; then
/// the running attempt ends either way.
#[test]
fn resolve_beside_a_running_attempt() {
    use Op::*;
    use Outcome::*;
    let start = vec![
        Write(0, 0),
        Fire("Continue", 0),
        Write(2, 0),
        Fire("Handoff", 0),
        Complete(0, Unknown),
        Complete(0, Unknown),
        Complete(0, Unknown),
        Write(1, 0),
        Complete(0, Failed),
        Fire("Handoff", 0),
    ];
    let spec = spec();
    let mut h = Harness::new(&spec.net);
    for op in &start {
        h.apply(op);
    }
    assert!(
        h.exec
            .tokens()
            .token("Handoff.Running", SUBJECTS[0])
            .is_some()
            && !h.parked().is_empty(),
        "no running Handoff beside a parked one"
    );
    let mut red = vec![];
    for how in [
        crate::Resolve::Verify,
        crate::Resolve::Drop,
        crate::Resolve::Retry,
    ] {
        for end in [Done, Failed] {
            let ops = [start.clone(), vec![Op::Resolve(0, how), Complete(0, end)]].concat();
            match conforms(&spec, &ops) {
                Ok(calls) => {
                    let resolved = calls.iter().any(|c| c.starts_with("resolve Handoff"));
                    assert_eq!(
                        resolved,
                        !matches!(how, crate::Resolve::Retry),
                        "{how:?}, {end:?}: resolve taken {resolved}: {calls:?}"
                    );
                }
                Err(e) => red.push(format!("{how:?} then {end:?}: {e}")),
            }
        }
    }
    assert!(
        red.is_empty(),
        "resolve beside a running attempt:\n{}",
        red.join("\n")
    );
}

/// A stale Done keeps or lifts the failure mark by the content of the two
/// reads, which the spec does not hold: it must allow the executor's lift
/// after a Verify beside the running attempt, and its keep after a write of
/// the read row following the fire and after a newer mark of a later attempt.
#[test]
fn done_lifts_the_mark_by_read_key() {
    use Op::*;
    use Outcome::*;
    use drawn_net::Cap;
    use drawn_net::Recv;
    use drawn_net::T;
    use drawn_net::t;
    let net = drawn_net::Net {
        places: vec![
            ("P0".to_owned(), Cap::Register),
            ("P1".to_owned(), Cap::Single),
        ],
        transitions: vec![T {
            auto: false,
            priority: 2,
            consumes: vec![],
            reads: vec![0],
            produces: vec![0],
            facts: vec![0],
            on_failure: Some(1),
            on_timeout: Some(0),
            effect: Some(("e0".to_owned(), Recv::StateProbe)),
            ..t("T0")
        }],
        probes: vec![0, 0, 1, 0, 1, 1],
    };
    let park = || {
        vec![
            Write(0, 0),
            Fire("T0", 0),
            Settle("T0", 0, Unknown),
            Settle("T0", 0, Unknown),
        ]
    };
    let cases = [
        (
            "Verify beside the running attempt",
            [
                park(),
                vec![Write(0, 0), Fire("T0", 0), Settle("T0", 0, Failed)],
                park(),
                vec![
                    Write(0, 0),
                    Fire("T0", 0),
                    Resolve(0, crate::Resolve::Verify),
                    Settle("T0", 0, Done),
                ],
            ]
            .concat(),
        ),
        (
            "a write after the fire",
            [
                park(),
                vec![
                    Write(0, 0),
                    Fire("T0", 0),
                    Settle("T0", 0, Failed),
                    Write(0, 0),
                    Fire("T0", 0),
                    Write(0, 0),
                    Settle("T0", 0, Done),
                ],
            ]
            .concat(),
        ),
        (
            "a newer mark after the parked attempt's fire",
            [
                park(),
                vec![Fire("T0", 0), Settle("T0", 0, Failed)],
                park(),
                vec![Resolve(0, crate::Resolve::Verify)],
            ]
            .concat(),
        ),
    ];
    let mut red = vec![];
    for (case, ops) in cases {
        match drawn_case(&net, &ops) {
            Ok(Drawn::Conforms { calls, .. }) => {
                assert_eq!(calls, ops.len(), "{case}: an op did not reach the executor")
            }
            other => red.push(format!("{case}: {other:?}")),
        }
    }
    assert!(red.is_empty(), "Done and the mark:\n{}", red.join("\n"));
}

/// A Verify of the parked attempt whose puts move no row of the running
/// attempt leaves the running attempt's moved rows: its Done after a write
/// of its read row is stale, and the executor keeps the mark.
#[test]
fn verify_beside_a_running_attempt_keeps_its_moved_rows() {
    use Op::*;
    use Outcome::*;
    use drawn_net::Cap;
    use drawn_net::Recv;
    use drawn_net::T;
    use drawn_net::t;
    let net = drawn_net::Net {
        places: vec![
            ("P0".to_owned(), Cap::Register),
            ("P1".to_owned(), Cap::Single),
        ],
        transitions: vec![T {
            auto: false,
            priority: 2,
            consumes: vec![],
            reads: vec![0],
            on_failure: Some(1),
            effect: Some(("e0".to_owned(), Recv::StateProbe)),
            ..t("T0")
        }],
        probes: vec![0, 0, 1, 0, 1, 1],
    };
    let ops = vec![
        Write(0, 0),
        Fire("T0", 0),
        Settle("T0", 0, Unknown),
        Settle("T0", 0, Unknown),
        Write(0, 0),
        Fire("T0", 0),
        Write(0, 0),
        Resolve(0, crate::Resolve::Verify),
        Settle("T0", 0, Done),
    ];
    match drawn_case(&net, &ops) {
        Ok(Drawn::Conforms { calls, .. }) => {
            assert_eq!(calls, ops.len(), "an op did not reach the executor")
        }
        other => panic!("Verify beside a running attempt: {other:?}"),
    }
}

/// A manual reader of P0 beside an effectful take of P0 is refused by name;
/// the same net without the take conforms.
#[test]
fn manual_reader_held_by_a_take_is_refused() {
    use Op::*;
    use drawn_net::Cap;
    use drawn_net::Recv;
    use drawn_net::T;
    use drawn_net::t;
    use drawn_net::two_places;
    let reader = T {
        auto: false,
        consumes: vec![],
        inhibits: vec![0],
        produces: vec![1],
        ..t("T0")
    };
    let take = T {
        effect: Some(("e0".to_owned(), Recv::None)),
        ..t("T1")
    };
    let ops = vec![Fire("T0", 0), Write(0, 0), Fire("T0", 0)];
    let held = two_places(Cap::Register, vec![reader.clone(), take]);
    match drawn_case(&held, &ops) {
        Ok(Drawn::HeldManual(e)) => {
            assert!(
                e.contains("a manual reader held by a take is not modelled"),
                "{e}"
            )
        }
        other => panic!("not refused as a held manual reader: {other:?}"),
    }
    let free = two_places(Cap::Register, vec![reader]);
    match drawn_case(&free, &ops) {
        Ok(Drawn::Conforms { calls, .. }) => assert!(calls > 0, "no call reached the executor"),
        other => panic!("the net without the take does not conform: {other:?}"),
    }
}

/// A pure auto reader that consumes P1 and inhibits P0, which an effectful
/// take of P0 holds, is refused by name; without the inhibitor arc it conforms.
#[test]
fn consuming_reader_held_by_a_take_is_refused() {
    use Op::*;
    use drawn_net::Cap;
    use drawn_net::Recv;
    use drawn_net::T;
    use drawn_net::t;
    use drawn_net::two_places;
    let take = T {
        effect: Some(("e0".to_owned(), Recv::None)),
        produces: vec![0],
        ..t("T0")
    };
    let reader = T {
        consumes: vec![1],
        inhibits: vec![0],
        produces: vec![0],
        ..t("T1")
    };
    let ops = vec![
        Write(1, 0),
        Write(1, 0),
        Complete(0, Outcome::Done),
        Write(1, 0),
    ];
    let held = two_places(Cap::Register, vec![take.clone(), reader.clone()]);
    match drawn_case(&held, &ops) {
        Ok(Drawn::HeldConsumer(e)) => {
            assert!(
                e.contains("a held reader that consumes is not modelled"),
                "{e}"
            )
        }
        other => panic!("not refused as a held consuming reader: {other:?}"),
    }
    let free = two_places(
        Cap::Register,
        vec![
            take,
            T {
                inhibits: vec![],
                ..reader
            },
        ],
    );
    match drawn_case(&free, &ops) {
        Ok(Drawn::Conforms { calls, .. }) => assert!(calls > 0, "no call reached the executor"),
        other => panic!("the net without the inhibitor does not conform: {other:?}"),
    }
}

/// A transition that reads FIFO P0 and produces into it conforms when each
/// firing consumes; without the consume arc its own firing leaves it enabled,
/// and the generator refuses it by that name.
#[test]
fn read_of_a_place_it_produces_into_is_refused_only_when_it_refires() {
    use Op::*;
    use drawn_net::Cap;
    use drawn_net::T;
    use drawn_net::t;
    use drawn_net::two_places;
    let reader = T {
        consumes: vec![1],
        reads: vec![0],
        produces: vec![0],
        ..t("T0")
    };
    let ops = vec![Write(0, 0), Write(1, 0), Write(1, 0)];
    let probed = |transitions| drawn_net::Net {
        probes: vec![0],
        ..two_places(Cap::Fifo, transitions)
    };
    match drawn_case(&probed(vec![reader.clone()]), &ops) {
        Ok(Drawn::Conforms { calls, .. }) => assert!(calls > 0, "no call reached the executor"),
        other => panic!("the consuming self-reader does not conform: {other:?}"),
    }
    let looped = probed(vec![T {
        consumes: vec![],
        ..reader
    }]);
    match drawn_case(&looped, &ops) {
        Ok(Drawn::Refires(e)) => assert!(
            e.contains("a transition that its own firing leaves enabled is not modelled"),
            "{e}"
        ),
        other => panic!("not refused as a transition its own firing leaves enabled: {other:?}"),
    }
}

/// A stale attempt puts or withholds each fact by the role its row has for
/// the transition: only a read row compares and sets; a consumed, an
/// inhibit-only and an unread row get the fact; an output that its
/// transition both produces and puts as a fact counts as a fact. A fact into a
/// read pool is refused by name; without the read it conforms.
#[test]
fn stale_attempt_puts_a_fact_by_the_role_of_its_row() {
    use Op::*;
    use drawn_net::Cap;
    use drawn_net::Recv;
    use drawn_net::T;
    use drawn_net::t;
    let effect = T {
        consumes: vec![1],
        reads: vec![2],
        effect: Some(("e0".to_owned(), Recv::None)),
        ..t("T0")
    };
    let places = |p0: Cap| {
        vec![
            ("P0".to_owned(), p0),
            ("P1".to_owned(), Cap::Single),
            ("P2".to_owned(), Cap::Register),
            ("P3".to_owned(), Cap::Single),
        ]
    };
    // Every non-pool place is written, so a write's index is its place's.
    let net = |p0: Cap, t: T| drawn_net::Net {
        places: places(p0),
        transitions: vec![t],
        probes: vec![0, 1, 2, 3],
    };
    // A pool is not written: a take of T1 moves its row, and the writes
    // index P1, P2 and P3.
    let pool = drawn_net::Net {
        places: places(Cap::Pool(2)),
        transitions: vec![
            T {
                reads: vec![0, 2],
                facts: vec![0],
                ..effect.clone()
            },
            T {
                consumes: vec![0, 3],
                ..t("T1")
            },
        ],
        probes: vec![1, 2, 3],
    };
    let pool_ops = vec![
        Write(1, 0),
        Write(0, 0),
        Write(1, 0),
        Write(2, 0),
        Complete(0, Outcome::Done),
    ];
    match drawn_case(&pool, &pool_ops) {
        Ok(Drawn::FactIntoReadPool(e)) => assert!(
            e.contains("a fact into a pool its transition reads is not modelled"),
            "{e}"
        ),
        other => panic!("not refused as a fact into a read pool: {other:?}"),
    }
    let stale_by_p2 = vec![
        Write(2, 0),
        Write(1, 0),
        Write(2, 0),
        Complete(0, Outcome::Done),
    ];
    let stale_by_p0 = vec![
        Write(2, 0),
        Write(1, 0),
        Write(0, 0),
        Complete(0, Outcome::Done),
    ];
    let roles = [
        (
            "read",
            net(
                Cap::Register,
                T {
                    reads: vec![0, 2],
                    facts: vec![0],
                    ..effect.clone()
                },
            ),
            vec![
                Write(0, 0),
                Write(2, 0),
                Write(1, 0),
                Write(0, 0),
                Complete(0, Outcome::Done),
            ],
        ),
        (
            "inhibit-only",
            net(
                Cap::Fifo,
                T {
                    inhibits: vec![0],
                    facts: vec![0],
                    ..effect.clone()
                },
            ),
            stale_by_p0.clone(),
        ),
        (
            "unread pool",
            drawn_net::Net {
                transitions: vec![
                    T {
                        facts: vec![0],
                        ..effect.clone()
                    },
                    pool.transitions[1].clone(),
                ],
                ..pool.clone()
            },
            pool_ops.clone(),
        ),
        (
            "consumed",
            net(
                Cap::Fifo,
                T {
                    consumes: vec![0, 1],
                    facts: vec![0],
                    ..effect.clone()
                },
            ),
            [vec![Write(0, 0)], stale_by_p2.clone()].concat(),
        ),
        (
            "unread",
            net(
                Cap::Fifo,
                T {
                    facts: vec![0],
                    ..effect.clone()
                },
            ),
            stale_by_p2.clone(),
        ),
        (
            "unread, produced too",
            net(
                Cap::Fifo,
                T {
                    produces: vec![0],
                    facts: vec![0],
                    ..effect.clone()
                },
            ),
            stale_by_p2,
        ),
        (
            "read, produced too",
            net(
                Cap::Fifo,
                T {
                    reads: vec![0, 2],
                    produces: vec![0],
                    facts: vec![0],
                    ..effect.clone()
                },
            ),
            vec![
                Write(0, 0),
                Write(2, 0),
                Write(1, 0),
                Write(0, 0),
                Complete(0, Outcome::Done),
            ],
        ),
    ];
    for (role, net, ops) in roles {
        match drawn_case(&net, &ops) {
            Ok(Drawn::Conforms { calls, .. }) => {
                assert_eq!(
                    calls,
                    ops.len(),
                    "{role}: a call did not reach the executor"
                )
            }
            other => panic!("{role}: the stale fact does not conform: {other:?}"),
        }
    }
}

/// A pure auto reader of P0 that produces into P1 stays enabled after it
/// fires and is refused by name; with an inhibitor on P1 it conforms.
#[test]
fn transition_its_own_firing_leaves_enabled_is_refused() {
    use Op::*;
    use drawn_net::Cap;
    use drawn_net::T;
    use drawn_net::t;
    use drawn_net::two_places;
    let reader = T {
        consumes: vec![],
        reads: vec![0],
        produces: vec![1],
        ..t("T0")
    };
    let ops = vec![Write(0, 0), Write(0, 1)];
    match drawn_case(&two_places(Cap::Register, vec![reader.clone()]), &ops) {
        Ok(Drawn::Refires(e)) => assert!(
            e.contains("a transition that its own firing leaves enabled is not modelled"),
            "{e}"
        ),
        other => panic!("not refused as a transition its own firing leaves enabled: {other:?}"),
    }
    let free = two_places(
        Cap::Register,
        vec![T {
            inhibits: vec![1],
            ..reader
        }],
    );
    match drawn_case(&free, &ops) {
        Ok(Drawn::Conforms { calls, .. }) => assert!(calls > 0, "no call reached the executor"),
        other => panic!("the net with the inhibitor does not conform: {other:?}"),
    }
}

/// A state-probe take with an abandon timer is refused by name; without the
/// abandon timer it conforms.
#[test]
fn retry_or_probe_after_an_abandon_is_refused() {
    use Op::*;
    use drawn_net::Cap;
    use drawn_net::Recv;
    use drawn_net::T;
    use drawn_net::Timers;
    use drawn_net::t;
    use drawn_net::two_places;
    let take = T {
        produces: vec![1],
        effect: Some(("e0".to_owned(), Recv::StateProbe)),
        timers: Timers {
            abandon: Some(1),
            ..Timers::default()
        },
        ..t("T0")
    };
    let ops = vec![Write(0, 0), Tick(61), Complete(0, Outcome::Failed)];
    match drawn_case(&two_places(Cap::Register, vec![take.clone()]), &ops) {
        Ok(Drawn::ContinuedAfterAbandon(e)) => assert!(
            e.contains("a retry or probe after an abandoned attempt is not modelled"),
            "{e}"
        ),
        other => panic!("not refused as a retry or probe after an abandon: {other:?}"),
    }
    let free = two_places(
        Cap::Register,
        vec![T {
            timers: Timers::default(),
            ..take
        }],
    );
    match drawn_case(&free, &ops) {
        Ok(Drawn::Conforms { calls, .. }) => assert!(calls > 0, "no call reached the executor"),
        other => panic!("the net without the abandon timer does not conform: {other:?}"),
    }
}

/// Two auto takes of P0, the lower priority declared first: under L0 the
/// case is refused by name, under the executor rule it conforms; declared in
/// priority order it conforms under both.
#[test]
fn declared_out_of_priority_order_is_refused_under_l0() {
    use Op::*;
    use drawn_net::Cap;
    use drawn_net::T;
    use drawn_net::t;
    use drawn_net::two_places;
    let low = T {
        produces: vec![1],
        ..t("T0")
    };
    let high = T {
        priority: 1,
        ..t("T1")
    };
    let ops = vec![Write(0, 0), Write(0, 1)];
    let out_of_order = two_places(Cap::Register, vec![low.clone(), high.clone()]);
    match (rule().as_str(), drawn_case(&out_of_order, &ops)) {
        ("L0", Ok(Drawn::L0OutOfOrder(e))) => {
            assert!(e.contains("is declared before the higher-priority"), "{e}")
        }
        ("executor", Ok(Drawn::Conforms { calls, .. })) => {
            assert!(calls > 0, "no call reached the executor")
        }
        (rule, other) => panic!("rule {rule}: {other:?}"),
    }
    let ordered = two_places(
        Cap::Register,
        vec![
            T {
                name: "T0".to_owned(),
                ..high
            },
            T {
                name: "T1".to_owned(),
                ..low
            },
        ],
    );
    match drawn_case(&ordered, &ops) {
        Ok(Drawn::Conforms { calls, .. }) => assert!(calls > 0, "no call reached the executor"),
        other => panic!("the net in priority order does not conform: {other:?}"),
    }
}

/// An auto reader of FIFO P0 waits on a parked take of the effectful auto T
/// declared before it: under L0 the case is refused by name, under the
/// executor rule it conforms; with the reader declared first it conforms
/// under both.
#[test]
fn reader_held_on_an_earlier_auto_take_is_refused_under_l0() {
    use Op::*;
    use Outcome::*;
    use drawn_net::Cap;
    use drawn_net::Recv;
    use drawn_net::T;
    use drawn_net::t;
    let take = T {
        effect: Some(("e0".to_owned(), Recv::StateProbe)),
        ..t("T0")
    };
    let reader = T {
        consumes: vec![],
        reads: vec![0],
        inhibits: vec![1],
        produces: vec![1],
        ..t("T1")
    };
    let net = |transitions| drawn_net::Net {
        places: vec![
            ("P0".to_owned(), Cap::Fifo),
            ("P1".to_owned(), Cap::Register),
        ],
        transitions,
        probes: vec![],
    };
    let ops = |taker: &'static str| {
        let mut ops = vec![Write(0, 0)];
        ops.extend(std::iter::repeat_n(Settle(taker, 0, Unknown), 4));
        ops.extend([Write(0, 0), Resolve(0, crate::Resolve::Verify)]);
        ops
    };
    match (
        rule().as_str(),
        drawn_case(&net(vec![take.clone(), reader.clone()]), &ops("T0")),
    ) {
        ("L0", Ok(Drawn::L0HeldOnEarlier(e))) => {
            assert!(e.contains("T1 waits on a parked take of T0"), "{e}")
        }
        ("executor", Ok(Drawn::Conforms { calls, .. })) => {
            assert!(calls > 0, "no call reached the executor")
        }
        (rule, other) => panic!("rule {rule}: {other:?}"),
    }
    let reader_first = net(vec![
        T {
            name: "T0".to_owned(),
            ..reader
        },
        T {
            name: "T1".to_owned(),
            ..take
        },
    ]);
    match drawn_case(&reader_first, &ops("T1")) {
        Ok(Drawn::Conforms { calls, .. }) => assert!(calls > 0, "no call reached the executor"),
        other => panic!("the net with the reader declared first does not conform: {other:?}"),
    }
}

/// Pure auto T0 consumes P0 and puts into single P1; effectful auto T1
/// consumes P1 and puts into P0. T1's Done puts P0 while P1 holds a newer
/// token, so one scan decides T0 and T1: under L0 the case is refused by
/// name, under the executor rule it conforms; with T1 declared first it
/// conforms under both.
#[test]
fn pure_put_after_a_later_take_in_one_scan_is_refused_under_l0() {
    use Op::*;
    use Outcome::*;
    use drawn_net::Cap;
    use drawn_net::Recv;
    use drawn_net::T;
    use drawn_net::t;
    let pure = T {
        produces: vec![1],
        ..t("T0")
    };
    let take = T {
        consumes: vec![1],
        produces: vec![0],
        effect: Some(("e1".to_owned(), Recv::StateProbe)),
        ..t("T1")
    };
    let net = |transitions| drawn_net::Net {
        places: vec![
            ("P0".to_owned(), Cap::Register),
            ("P1".to_owned(), Cap::Single),
        ],
        transitions,
        probes: vec![],
    };
    let ops = |taker: &'static str| vec![Write(1, 0), Write(1, 0), Settle(taker, 0, Done)];
    match (
        rule().as_str(),
        drawn_case(&net(vec![pure.clone(), take.clone()]), &ops("T1")),
    ) {
        ("L0", Ok(Drawn::L0BatchedScan(e))) => {
            assert!(e.contains("T0 and T1 fire in one call"), "{e}")
        }
        ("executor", Ok(Drawn::Conforms { calls, .. })) => {
            assert!(calls > 0, "no call reached the executor")
        }
        (rule, other) => panic!("rule {rule}: {other:?}"),
    }
    let take_first = net(vec![
        T {
            name: "T0".to_owned(),
            ..take
        },
        T {
            name: "T1".to_owned(),
            ..pure
        },
    ]);
    match drawn_case(&take_first, &ops("T0")) {
        Ok(Drawn::Conforms { calls, .. }) => assert!(calls > 0, "no call reached the executor"),
        other => panic!("the net with the take declared first does not conform: {other:?}"),
    }
}

/// A keyed take that reads Single P0 and puts its failure port into P0 is
/// refused by name; with its port into P1 it conforms.
#[test]
fn port_into_a_place_its_transition_reads_is_refused() {
    use Op::*;
    use drawn_net::Cap;
    use drawn_net::Recv;
    use drawn_net::T;
    use drawn_net::Timers;
    use drawn_net::t;
    use drawn_net::two_places;
    let take = T {
        auto: false,
        consumes: vec![],
        reads: vec![0],
        produces: vec![1],
        on_failure: Some(0),
        effect: Some(("e0".to_owned(), Recv::Keyed)),
        timers: Timers {
            retry: Some(1),
            ..Timers::default()
        },
        ..t("T0")
    };
    let ops = vec![
        Write(0, 0),
        Fire("T0", 0),
        Complete(0, Outcome::Unknown),
        Fire("T0", 0),
        Complete(0, Outcome::FailedRetryable),
    ];
    match drawn_case(&two_places(Cap::Single, vec![take.clone()]), &ops) {
        Ok(Drawn::PortIntoRead(e)) => assert!(
            e.contains("a failure port into a place its transition reads is not modelled"),
            "{e}"
        ),
        other => panic!("not refused as a port into a read place: {other:?}"),
    }
    let free = two_places(
        Cap::Single,
        vec![T {
            on_failure: Some(1),
            ..take
        }],
    );
    match drawn_case(&free, &ops) {
        Ok(Drawn::Conforms { calls, .. }) => assert!(calls > 0, "no call reached the executor"),
        other => panic!("the net with its port into P1 does not conform: {other:?}"),
    }
}

/// The names the drawn-net generator gives its transitions.
const DRAWN_TRANSITIONS: [&str; 11] = [
    "T0", "T1", "T2", "T3", "T4", "T5", "T6", "T7", "T8", "T9", "T10",
];
/// Just under and past the drawn 1m backoff and the 1m, 2m and 3m timers.
const DRAWN_TICKS: [u64; 4] = [30, 61, 121, 181];
/// The deepest search a drawn case may need: a call that fires more steps
/// ends the case outside the search bound.
const DRAWN_DEPTH_CAP: usize = 8;

/// The places of a drawn net that its environment writes and retracts: probed
/// and input places outside pools.
fn drawn_written(net: &drawn_net::Net) -> Vec<String> {
    let mut written = std::collections::BTreeSet::new();
    for i in net.probes.iter().chain(
        net.transitions
            .iter()
            .flat_map(|t| t.consumes.iter().chain(&t.reads).chain(&t.inhibits)),
    ) {
        let (name, cap) = &net.places[*i];
        if !matches!(cap, drawn_net::Cap::Pool(_)) {
            written.insert(name.clone());
        }
    }
    written.into_iter().collect()
}

/// The ops of a run on `net`: every call kind the net has, a park
/// (`Startable::park`) of each effectful transition, and a park of one
/// effectful transition while another one runs. A net with such a start
/// opens every run with a park, so each of its cases draws a second start.
fn drawn_ops(net: &drawn_net::Net) -> BoxedStrategy<Vec<Op>> {
    let written = drawn_written(net);
    let subject = 0..SUBJECTS.len();
    let named = |i: usize| {
        DRAWN_TRANSITIONS
            .get(i)
            .filter(|n| **n == net.transitions[i].name)
    };
    let mut single: Vec<(u32, BoxedStrategy<Op>)> = vec![
        (
            4,
            (any::<usize>(), outcome())
                .prop_map(|(i, o)| Op::Complete(i, o))
                .boxed(),
        ),
        (
            2,
            proptest::sample::select(&DRAWN_TICKS[..])
                .prop_map(Op::Tick)
                .boxed(),
        ),
        (
            1,
            (any::<usize>(), resolution())
                .prop_map(|(i, r)| Op::Resolve(i, r))
                .boxed(),
        ),
    ];
    if !written.is_empty() {
        let places = 0..written.len();
        single.push((
            4,
            (places.clone(), subject.clone())
                .prop_map(|(p, s)| Op::Write(p, s))
                .boxed(),
        ));
        single.push((
            1,
            (places, subject.clone())
                .prop_map(|(p, s)| Op::Retract(p, s))
                .boxed(),
        ));
    }
    let manual: Vec<&'static str> = (0..net.transitions.len())
        .filter(|i| !net.transitions[*i].auto)
        .filter_map(named)
        .copied()
        .collect();
    if !manual.is_empty() {
        single.push((
            4,
            (proptest::sample::select(manual), subject.clone())
                .prop_map(|(t, s)| Op::Fire(t, s))
                .boxed(),
        ));
    }
    let mut chunks: Vec<(u32, BoxedStrategy<Vec<Op>>)> = vec![(
        12,
        proptest::strategy::Union::new_weighted(single)
            .prop_map(|o| vec![o])
            .boxed(),
    )];
    let rearm: Vec<usize> = net
        .transitions
        .iter()
        .filter(|t| t.auto)
        .flat_map(|t| t.produces.iter().filter(|q| t.inhibits.contains(q)))
        .filter_map(|q| written.iter().position(|w| *w == net.places[*q].0))
        .collect();
    let startable: Vec<Startable> = net
        .transitions
        .iter()
        .enumerate()
        .filter(|(_, t)| t.effect.is_some())
        .filter_map(|(i, t)| {
            let inputs: Vec<usize> = t
                .consumes
                .iter()
                .chain(&t.reads)
                .filter_map(|p| written.iter().position(|w| *w == net.places[*p].0))
                .collect();
            let name = *named(i)?;
            (!t.auto || !inputs.is_empty()).then_some(Startable {
                name,
                auto: t.auto,
                inputs,
            })
        })
        .collect();
    let parks: Vec<BoxedStrategy<Vec<Op>>> = startable
        .iter()
        .map(|t| {
            let (t, rearm) = (t.clone(), rearm.clone());
            (subject.clone(), park_draw())
                .prop_map(move |(s, d)| t.park(s, &d, &rearm))
                .boxed()
        })
        .collect();
    let beside: Vec<BoxedStrategy<Vec<Op>>> = startable
        .iter()
        .flat_map(|u| startable.iter().map(move |t| (u, t)))
        .filter(|(u, t)| u.name != t.name)
        .map(|(u, t)| {
            let (u, t, rearm) = (u.clone(), t.clone(), rearm.clone());
            (
                subject.clone(),
                park_draw(),
                proptest::option::of(outcome()),
            )
                .prop_map(move |(s, d, end)| {
                    let mut ops = u.start(s);
                    ops.extend(t.park(s, &d, &rearm));
                    ops.extend(end.map(|o| Op::Settle(u.name, s, o)));
                    ops
                })
                .boxed()
        })
        .collect();
    if !beside.is_empty() {
        chunks.push((3, proptest::strategy::Union::new(beside).boxed()));
    }
    chunks.extend(parks.iter().map(|p| (3, p.clone())));
    let rest = proptest::collection::vec(
        proptest::strategy::Union::new_weighted(chunks),
        if parks.is_empty() { 1..16 } else { 0..16 },
    );
    if parks.is_empty() {
        return rest.prop_map(|chunks| chunks.concat()).boxed();
    }
    (proptest::strategy::Union::new(parks), rest)
        .prop_map(|(park, chunks)| [park, chunks.concat()].concat())
        .boxed()
}

/// An effectful transition that a run can start: its written inputs, and a
/// manual firing unless it is auto.
#[derive(Clone)]
struct Startable {
    name: &'static str,
    auto: bool,
    inputs: Vec<usize>,
}

/// The parts of one park that are drawn or left out.
#[derive(Clone, Debug)]
struct ParkDraw {
    /// Rewrites the inputs after each start, while that attempt runs.
    rewrite: bool,
    retract_running: bool,
    retract_parked: bool,
    end: u8,
    end_outcome: Outcome,
    resolve: Option<(usize, Resolve)>,
    after: Option<Outcome>,
}

fn park_draw() -> impl Strategy<Value = ParkDraw> {
    (
        (any::<bool>(), any::<bool>(), any::<bool>()),
        (0..4u8, outcome()),
        proptest::option::of((0..2usize, resolution())),
        proptest::option::of(outcome()),
    )
        .prop_map(
            |((rewrite, retract_running, retract_parked), (end, end_outcome), resolve, after)| {
                ParkDraw {
                    rewrite,
                    retract_running,
                    retract_parked,
                    end,
                    end_outcome,
                    resolve,
                    after,
                }
            },
        )
}

impl Startable {
    fn start(&self, s: usize) -> Vec<Op> {
        let mut ops: Vec<Op> = self.inputs.iter().map(|p| Op::Write(*p, s)).collect();
        if !self.auto {
            ops.push(Op::Fire(self.name, s));
        }
        ops
    }

    /// A start, unknown outcomes until the attempt parks, a second start
    /// beside it, an end of the second attempt, a resolution of a parked
    /// attempt and a settle of the resolved one. `rearm` are the rows that
    /// re-arm a reader inhibiting its own output, retracted while the first
    /// attempt runs or is parked.
    fn park(&self, s: usize, d: &ParkDraw, rearm: &[usize]) -> Vec<Op> {
        let settle = |o| Op::Settle(self.name, s, o);
        let started = || {
            let mut ops = self.start(s);
            if d.rewrite {
                ops.extend(self.inputs.iter().map(|p| Op::Write(*p, s)));
            }
            ops
        };
        let retract = || rearm.iter().map(|q| Op::Retract(*q, s));
        let mut ops = started();
        if d.retract_running {
            ops.extend(retract());
        }
        ops.extend(vec![settle(Outcome::Unknown); 4]);
        if d.retract_parked {
            ops.extend(retract());
        }
        ops.extend(started());
        ops.extend(match d.end {
            0 => vec![],
            1 => vec![settle(d.end_outcome)],
            2 => vec![settle(Outcome::Unknown); 4],
            // Past every drawn run timer while the second attempt runs.
            _ => vec![Op::Tick(181), settle(Outcome::Done)],
        });
        ops.extend(d.resolve.map(|(i, how)| Op::Resolve(i, how)));
        ops.extend(d.after.map(settle));
        ops
    }
}

fn outcome() -> impl Strategy<Value = Outcome> {
    prop_oneof![
        Just(Outcome::Done),
        Just(Outcome::Failed),
        Just(Outcome::FailedRetryable),
        Just(Outcome::Unknown)
    ]
}

fn resolution() -> impl Strategy<Value = Resolve> {
    prop_oneof![
        Just(Resolve::Verify),
        Just(Resolve::Retry),
        Just(Resolve::Drop)
    ]
}

/// What became of one drawn case.
#[derive(Debug)]
enum Drawn {
    /// Every call the executor took is a spec step.
    Conforms {
        calls: usize,
        second_starts: usize,
        parked: usize,
        resolves_beside: usize,
        refused_retries: usize,
    },
    /// The generator refuses the net with its named error.
    Refused(String),
    /// The generator refuses a manual reader held by a take, which the spec
    /// does not model.
    HeldManual(String),
    /// The generator refuses a held reader that consumes: the executor
    /// consumes and holds it, the spec blocks it.
    HeldConsumer(String),
    /// The generator refuses a pure auto transition its own firing leaves
    /// enabled: the executor fires it once per read token, the spec at every
    /// step.
    Refires(String),
    /// The generator refuses a retry or probe beside an abandon timer: the
    /// executor parks on a failure after an abandon, the spec fails.
    ContinuedAfterAbandon(String),
    /// The generator refuses a failure port into a place its transition reads.
    PortIntoRead(String),
    /// The generator refuses a fact into a pool its effect reads: the
    /// executor compares the pool row's version, the spec does not.
    FactIntoReadPool(String),
    /// The generator refuses an auto transition whose consume and read arcs
    /// are all on pools, which the executor refuses to load as well.
    PoolOnlyAuto(String),
    /// A call fired more steps than the search reaches.
    Beyond(usize),
    /// The executor refuses to load the net the generator accepted.
    Unloaded(String),
    /// A transition of the net puts a fact the executor asserts against.
    BlindFact(String),
    /// A transition of the net takes and puts the same pool.
    PoolRoundTrip(String),
    /// Under L0, an auto transition is declared before a higher-priority one.
    L0OutOfOrder(String),
    /// Under L0, an auto reader waited on a parked take of an auto transition
    /// earlier in L0 order (`l0_held_on_earlier`).
    L0HeldOnEarlier(String),
    /// Under L0, an earlier pure auto pair and a later pair that takes its
    /// output fired in one call (`l0_batched_scan`).
    L0BatchedScan(String),
    /// A front commit releases a FIFO hold beside a newer open attempt
    /// (`drawn_net::front_commit_releases_fifo_hold`).
    FifoHoldReleased(String),
}

static DRAWN_CASE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A fact into a single-token row that is no compare-and-set against a row
/// its transition read and left: the executor asserts that such a put never
/// meets a held token (`refuse_blind_overwrite`), where the spec overwrites it.
fn blind_fact(net: &drawn_net::Net) -> Option<String> {
    net.transitions.iter().find_map(|t| {
        t.facts
            .iter()
            .find(|f| {
                matches!(net.places[**f].1, drawn_net::Cap::Single)
                    && !(t.reads.contains(f) && !t.produces.contains(f))
            })
            .map(|f| {
                format!(
                    "{} puts a blind fact into single-token {}",
                    t.name, net.places[*f].0
                )
            })
    })
}

/// A transition that takes a pool token and puts one into the same pool: the
/// executor still counts the taken token as lent at the put and refuses it
/// (`PoolFull`), where the spec frees the token first.
fn pool_round_trip(net: &drawn_net::Net) -> Option<String> {
    net.transitions.iter().find_map(|t| {
        t.consumes
            .iter()
            .filter(|c| matches!(net.places[**c].1, drawn_net::Cap::Pool(_)))
            .find(|c| {
                t.produces
                    .iter()
                    .chain(&t.facts)
                    .chain(&t.on_failure)
                    .chain(&t.on_timeout)
                    .any(|p| p == *c)
            })
            .map(|c| format!("{} takes and puts pool {}", t.name, net.places[*c].0))
    })
}

/// Under the L0 rule, an auto transition declared before a higher-priority
/// one: the executor decides in declaration order, L0 in priority order.
fn l0_out_of_order(net: &drawn_net::Net) -> Option<String> {
    if rule() != "L0" {
        return None;
    }
    let auto: Vec<&drawn_net::T> = net.transitions.iter().filter(|t| t.auto).collect();
    auto.iter()
        .enumerate()
        .flat_map(|(i, t)| auto[i + 1..].iter().map(move |u| (t, u)))
        .find(|(t, u)| t.priority < u.priority)
        .map(|(t, u)| {
            format!(
                "{} is declared before the higher-priority {}",
                t.name, u.name
            )
        })
}

/// Under the L0 rule, an auto reader that waits on a parked take of an auto
/// transition earlier in L0 order: the executor decides the reader while the
/// take is parked and records it at the release, where the spec decides it,
/// after the earlier transition. The spec models no decided reader whose
/// record is held.
fn l0_held_on_earlier(net: &drawn_net::Net, held: &[(String, String)]) -> Option<String> {
    if rule() != "L0" {
        return None;
    }
    let order = |name: &str| l0_order(net, name);
    held.iter()
        .find(|(reader, take)| {
            let ((reader, r), (take, t)) = (order(reader), order(take));
            reader.auto && take.auto && t > r
        })
        .map(|(reader, take)| {
            format!("{reader} waits on a parked take of {take}, which is earlier in L0 order")
        })
}

/// A transition's trigger and its key in L0 order (greater is earlier), the
/// order of generate.rs `Shape::earlier`.
fn l0_order<'a>(
    net: &'a drawn_net::Net,
    name: &str,
) -> (&'a drawn_net::T, (i64, std::cmp::Reverse<usize>)) {
    let i = net
        .transitions
        .iter()
        .position(|t| t.name == name)
        .unwrap_or_else(|| panic!("no transition {name}"));
    let t = &net.transitions[i];
    (t, (i64::from(t.priority), std::cmp::Reverse(i)))
}

/// Under the L0 rule, one call fires an earlier pure auto pair and a later
/// auto pair that takes a place the pure body puts into: the executor's scan
/// takes the later pair's inputs before the pure body's record lands, where
/// the spec fires the pure transition whole.
fn l0_batched_scan(net: &drawn_net::Net, auto_fired: &[Vec<String>]) -> Option<String> {
    if rule() != "L0" {
        return None;
    }
    let hits: Vec<String> = auto_fired
        .iter()
        .filter_map(|names| batched_in_call(net, names))
        .collect();
    L0_BATCH_CALLS.with(|c| {
        let (checked, refused) = c.get();
        c.set((checked + auto_fired.len(), refused + hits.len()));
    });
    hits.into_iter().next()
}

thread_local! {
    /// The calls `l0_batched_scan` checked on this test thread, and of them
    /// the calls in its class: the refusal is per call, not per scan.
    static L0_BATCH_CALLS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

fn batched_in_call(net: &drawn_net::Net, names: &[String]) -> Option<String> {
    names.iter().find_map(|early| {
        names.iter().find_map(|late| {
            let ((e, ek), (l, lk)) = (l0_order(net, early), l0_order(net, late));
            let fed = e
                .produces
                .iter()
                .chain(&e.facts)
                .find(|p| l.consumes.contains(p))?;
            (e.auto && e.effect.is_none() && l.auto && ek > lk).then(|| {
                format!(
                    "{early} and {late} fire in one call; {early} is pure, earlier in L0 order and puts into {}, which {late} takes",
                    net.places[*fed].0
                )
            })
        })
    })
}

/// Generates the modules of `net`, runs `ops` on the executor and replays
/// every call it took as a spec step of those modules.
fn drawn_case(net: &drawn_net::Net, ops: &[Op]) -> Result<Drawn, String> {
    let dir = format!(
        "drawn-{}-{}",
        std::process::id(),
        DRAWN_CASE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let path = scratch_root().join(&dir);
    std::fs::create_dir_all(&path).unwrap();
    let file = path.join("drawn.yaml");
    std::fs::write(&file, net.yaml()).unwrap();
    let spec = match spec_in(file.clone(), &Env::Drawn(net), &dir) {
        Ok(spec) => spec,
        Err(e @ generate::GenError::HeldManual { .. }) => {
            std::fs::remove_dir_all(&path).unwrap();
            return Ok(Drawn::HeldManual(e.to_string()));
        }
        Err(e @ generate::GenError::HeldConsumer { .. }) => {
            std::fs::remove_dir_all(&path).unwrap();
            return Ok(Drawn::HeldConsumer(e.to_string()));
        }
        Err(e @ generate::GenError::Refires(_)) => {
            std::fs::remove_dir_all(&path).unwrap();
            return Ok(Drawn::Refires(e.to_string()));
        }
        Err(e @ generate::GenError::ContinuedAfterAbandon(_)) => {
            std::fs::remove_dir_all(&path).unwrap();
            return Ok(Drawn::ContinuedAfterAbandon(e.to_string()));
        }
        Err(e @ generate::GenError::PortIntoRead { .. }) => {
            std::fs::remove_dir_all(&path).unwrap();
            return Ok(Drawn::PortIntoRead(e.to_string()));
        }
        Err(e @ generate::GenError::FactIntoReadPool { .. }) => {
            std::fs::remove_dir_all(&path).unwrap();
            return Ok(Drawn::FactIntoReadPool(e.to_string()));
        }
        Err(e @ generate::GenError::PoolOnlyAuto(_)) => {
            std::fs::remove_dir_all(&path).unwrap();
            return Ok(Drawn::PoolOnlyAuto(e.to_string()));
        }
        Err(e) => {
            std::fs::remove_dir_all(&path).unwrap();
            return Ok(Drawn::Refused(e.to_string()));
        }
    };
    if let Some(e) = blind_fact(net) {
        std::fs::remove_dir_all(&path).unwrap();
        return Ok(Drawn::BlindFact(e));
    }
    if let Some(e) = pool_round_trip(net) {
        std::fs::remove_dir_all(&path).unwrap();
        return Ok(Drawn::PoolRoundTrip(e));
    }
    if let Some(e) = l0_out_of_order(net) {
        std::fs::remove_dir_all(&path).unwrap();
        return Ok(Drawn::L0OutOfOrder(e));
    }
    let def = generate::read_net(&file).expect("the generator read the net");
    if let Err(e) = Executor::new(def) {
        std::fs::remove_dir_all(&path).unwrap();
        return Ok(Drawn::Unloaded(format!("{e:?}")));
    }
    let r = run(Harness::with(&file, drawn_written(net)), ops);
    if r.need > DRAWN_DEPTH_CAP {
        std::fs::remove_dir_all(&path).unwrap();
        return Ok(Drawn::Beyond(r.need));
    }
    if let Some(e) = l0_held_on_earlier(net, &r.held_on_parked) {
        std::fs::remove_dir_all(&path).unwrap();
        return Ok(Drawn::L0HeldOnEarlier(e));
    }
    if let Some(e) = l0_batched_scan(net, &r.auto_fired) {
        std::fs::remove_dir_all(&path).unwrap();
        return Ok(Drawn::L0BatchedScan(e));
    }
    if let Some((t, p)) = r
        .front_commits
        .iter()
        .find(|(t, p)| drawn_net::front_commit_releases_fifo_hold(net, t, p))
    {
        std::fs::remove_dir_all(&path).unwrap();
        return Ok(Drawn::FifoHoldReleased(format!(
            "a commit of the front attempt of {t} releases its hold on FIFO {p}"
        )));
    }
    let verdict = replay(&spec, &r, r.need.max(MAX_STUTTER), time_cap());
    std::fs::remove_dir_all(&path).unwrap();
    verdict.map_err(|e| format!("{e}\n  ended: {:?}\n  drawn net:\n{}", r.ended, net.yaml()))?;
    Ok(Drawn::Conforms {
        calls: r.calls.len(),
        second_starts: r.second_starts,
        parked: r.parked,
        resolves_beside: r.resolves_beside,
        refused_retries: r.refused_retries,
    })
}

/// Drawn cases the random draw found, kept as explicit state: each runs
/// through the drawn PBT's properties before the random cases.
fn drawn_examples() -> Vec<(drawn_net::Net, bool, Vec<Op>)> {
    use Op::*;
    use Outcome::*;
    use drawn_net::Cap;
    use drawn_net::Recv;
    use drawn_net::T;
    use drawn_net::t;
    vec![
        // An append into the FIFO row a running attempt read, by the Verify
        // of a parked attempt beside it, leaves the running Done fresh.
        (
            drawn_net::Net {
                places: vec![("P0".to_owned(), Cap::Fifo)],
                transitions: vec![T {
                    auto: false,
                    consumes: vec![],
                    reads: vec![0],
                    produces: vec![0],
                    facts: vec![0],
                    on_timeout: Some(0),
                    effect: Some(("e0".to_owned(), Recv::StateProbe)),
                    ..t("T0")
                }],
                probes: vec![0; 5],
            },
            false,
            vec![
                Write(0, 0),
                Fire("T0", 0),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Write(0, 0),
                Fire("T0", 0),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Resolve(0, crate::Resolve::Retry),
                Settle("T0", 0, FailedRetryable),
                Complete(12274847151712960458, Done),
                Retract(0, 2),
                Fire("T0", 0),
                Tick(61),
                Write(0, 2),
                Write(0, 2),
                Fire("T0", 2),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Write(0, 2),
                Fire("T0", 2),
                Settle("T0", 2, Done),
                Resolve(0, crate::Resolve::Verify),
                Complete(10843210921240328954, FailedRetryable),
                Write(0, 2),
                Fire("T0", 2),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Write(0, 2),
                Fire("T0", 2),
                Resolve(1, crate::Resolve::Verify),
                Settle("T0", 2, Done),
                Write(0, 1),
                Write(0, 0),
                Tick(61),
                Write(0, 2),
                Fire("T0", 2),
                Write(0, 2),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Write(0, 2),
                Fire("T0", 2),
                Write(0, 2),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, FailedRetryable),
                Write(0, 2),
                Fire("T0", 0),
                Complete(7078172164761281215, Done),
            ],
        ),
        // A stale Done into a FIFO row its transition reads, produces and facts
        // into puts one token: the first put moves the read row, so the second
        // output is withheld.
        (
            drawn_net::Net {
                places: vec![
                    ("P0".to_owned(), Cap::Register),
                    ("P1".to_owned(), Cap::Pool(2)),
                    ("P2".to_owned(), Cap::Single),
                    ("P3".to_owned(), Cap::Register),
                    ("P4".to_owned(), Cap::Single),
                    ("P5".to_owned(), Cap::Single),
                    ("P6".to_owned(), Cap::Register),
                    ("P7".to_owned(), Cap::Register),
                    ("P8".to_owned(), Cap::Register),
                    ("P9".to_owned(), Cap::Register),
                    ("P10".to_owned(), Cap::Register),
                    ("P11".to_owned(), Cap::Fifo),
                ],
                transitions: vec![T {
                    name: "T0".to_owned(),
                    auto: false,
                    priority: -1,
                    consumes: vec![1, 4, 7],
                    reads: vec![11],
                    inhibits: vec![3, 10],
                    produces: vec![5, 7, 11],
                    facts: vec![0, 3, 6, 7, 9, 10, 11],
                    on_failure: None,
                    on_timeout: Some(10),
                    effect: Some(("e0".to_owned(), Recv::None)),
                    timers: drawn_net::Timers {
                        run: Some(3),
                        abandon: None,
                        retry: None,
                    },
                }],
                probes: vec![1, 6, 2],
            },
            false,
            vec![
                Write(4, 0),
                Write(6, 0),
                Write(1, 0),
                Fire("T0", 0),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Write(4, 0),
                Write(6, 0),
                Write(1, 0),
                Fire("T0", 0),
                Tick(181),
                Settle("T0", 0, Done),
                Resolve(0, crate::Resolve::Retry),
                Write(4, 1),
                Write(6, 1),
                Write(1, 1),
                Fire("T0", 1),
                Write(4, 1),
                Write(6, 1),
                Write(1, 1),
                Settle("T0", 1, Unknown),
                Settle("T0", 1, Unknown),
                Settle("T0", 1, Unknown),
                Settle("T0", 1, Unknown),
                Write(4, 1),
                Write(6, 1),
                Write(1, 1),
                Fire("T0", 1),
                Write(4, 1),
                Write(6, 1),
                Write(1, 1),
                Settle("T0", 1, Failed),
                Resolve(1, crate::Resolve::Retry),
                Complete(6854638072904529480, Done),
                Fire("T0", 0),
                Fire("T0", 1),
            ],
        ),
        // A fresh Done puts one token per output: two into a place in both
        // produces and facts.
        (
            drawn_net::Net {
                places: vec![("P0".to_owned(), Cap::Fifo)],
                transitions: vec![T {
                    auto: false,
                    consumes: vec![],
                    reads: vec![0],
                    produces: vec![0],
                    facts: vec![0],
                    on_timeout: Some(0),
                    effect: Some(("e0".to_owned(), Recv::StateProbe)),
                    ..t("T0")
                }],
                probes: vec![0; 5],
            },
            false,
            vec![Write(0, 0), Fire("T0", 0), Settle("T0", 0, Done)],
        ),
        // A stale Done withholds both outputs into the read row that moved.
        (
            drawn_net::Net {
                places: vec![("P0".to_owned(), Cap::Fifo)],
                transitions: vec![T {
                    auto: false,
                    consumes: vec![],
                    reads: vec![0],
                    produces: vec![0],
                    facts: vec![0],
                    on_timeout: Some(0),
                    effect: Some(("e0".to_owned(), Recv::StateProbe)),
                    ..t("T0")
                }],
                probes: vec![0; 5],
            },
            false,
            vec![
                Write(0, 0),
                Fire("T0", 0),
                Write(0, 0),
                Settle("T0", 0, Done),
            ],
        ),
        // A stale Done puts both outputs into a place in both lists that its
        // transition does not read.
        (
            drawn_net::Net {
                places: vec![("P0".to_owned(), Cap::Fifo), ("P1".to_owned(), Cap::Fifo)],
                transitions: vec![T {
                    auto: false,
                    consumes: vec![],
                    reads: vec![1],
                    produces: vec![0],
                    facts: vec![0],
                    on_timeout: Some(0),
                    effect: Some(("e0".to_owned(), Recv::StateProbe)),
                    ..t("T0")
                }],
                probes: vec![0; 5],
            },
            false,
            vec![
                Write(1, 0),
                Fire("T0", 0),
                Write(1, 0),
                Settle("T0", 0, Done),
            ],
        ),
        // A pure auto reader inhibited by a Bool row stays blocked while a
        // later take of that row runs, even when no attempt of the earlier
        // taker is parked.
        (
            drawn_net::Net {
                places: vec![
                    ("P0".to_owned(), Cap::Register),
                    ("P1".to_owned(), Cap::Fifo),
                    ("P2".to_owned(), Cap::Single),
                ],
                transitions: vec![
                    T {
                        name: "T0".to_owned(),
                        auto: false,
                        priority: 0,
                        consumes: vec![0, 1],
                        reads: vec![2],
                        inhibits: vec![],
                        produces: vec![],
                        facts: vec![0, 1],
                        on_failure: Some(1),
                        on_timeout: None,
                        effect: Some(("e0".to_owned(), Recv::Keyed)),
                        timers: drawn_net::Timers {
                            run: Some(2),
                            abandon: None,
                            retry: Some(3),
                        },
                    },
                    T {
                        name: "T1".to_owned(),
                        auto: false,
                        priority: 1,
                        consumes: vec![0],
                        reads: vec![],
                        inhibits: vec![],
                        produces: vec![],
                        facts: vec![0, 1],
                        on_failure: None,
                        on_timeout: None,
                        effect: Some(("e1".to_owned(), Recv::StateProbe)),
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: None,
                            retry: None,
                        },
                    },
                    T {
                        name: "T2".to_owned(),
                        auto: true,
                        priority: 0,
                        consumes: vec![],
                        reads: vec![2],
                        inhibits: vec![0, 1],
                        produces: vec![1],
                        facts: vec![],
                        on_failure: None,
                        on_timeout: None,
                        effect: None,
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: None,
                            retry: None,
                        },
                    },
                ],
                probes: vec![0],
            },
            false,
            vec![
                Write(0, 0),
                Write(1, 0),
                Write(2, 0),
                Fire("T0", 0),
                Write(0, 0),
                Fire("T1", 0),
                Write(0, 0),
            ],
        ),
        // An auto reader held on a parked take of an auto transition earlier
        // in L0 order: refused by name under L0, conforms under the executor
        // rule.
        (
            drawn_net::Net {
                places: vec![
                    ("P0".to_owned(), Cap::Fifo),
                    ("P1".to_owned(), Cap::Register),
                ],
                transitions: vec![
                    T {
                        name: "T0".to_owned(),
                        auto: true,
                        priority: 0,
                        consumes: vec![0],
                        reads: vec![],
                        inhibits: vec![],
                        produces: vec![],
                        facts: vec![],
                        on_failure: None,
                        on_timeout: None,
                        effect: Some(("e0".to_owned(), Recv::StateProbe)),
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: None,
                            retry: None,
                        },
                    },
                    T {
                        name: "T1".to_owned(),
                        auto: true,
                        priority: 0,
                        consumes: vec![],
                        reads: vec![0],
                        inhibits: vec![1],
                        produces: vec![1],
                        facts: vec![],
                        on_failure: None,
                        on_timeout: None,
                        effect: None,
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: None,
                            retry: None,
                        },
                    },
                ],
                probes: vec![],
            },
            true,
            vec![
                Write(0, 0),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Write(0, 0),
                Resolve(0, crate::Resolve::Verify),
            ],
        ),
        // An earlier pure auto firing and a later auto take of its output in
        // one call: refused by name under L0, conforms under the executor rule.
        (
            drawn_net::Net {
                places: vec![
                    ("P0".to_owned(), Cap::Register),
                    ("P1".to_owned(), Cap::Single),
                ],
                transitions: vec![
                    T {
                        name: "T0".to_owned(),
                        auto: true,
                        priority: 2,
                        consumes: vec![0],
                        reads: vec![],
                        inhibits: vec![],
                        produces: vec![1],
                        facts: vec![],
                        on_failure: Some(1),
                        on_timeout: Some(1),
                        effect: None,
                        timers: drawn_net::Timers {
                            run: Some(3),
                            abandon: Some(3),
                            retry: Some(2),
                        },
                    },
                    T {
                        name: "T1".to_owned(),
                        auto: true,
                        priority: 2,
                        consumes: vec![1],
                        reads: vec![],
                        inhibits: vec![],
                        produces: vec![0],
                        facts: vec![],
                        on_failure: None,
                        on_timeout: None,
                        effect: Some(("e1".to_owned(), Recv::Keyed)),
                        timers: drawn_net::Timers {
                            run: Some(1),
                            abandon: None,
                            retry: Some(2),
                        },
                    },
                    T {
                        name: "T2".to_owned(),
                        auto: false,
                        priority: -1,
                        consumes: vec![],
                        reads: vec![0],
                        inhibits: vec![],
                        produces: vec![1],
                        facts: vec![0],
                        on_failure: None,
                        on_timeout: Some(1),
                        effect: Some(("e2".to_owned(), Recv::Keyed)),
                        timers: drawn_net::Timers {
                            run: Some(1),
                            abandon: None,
                            retry: Some(2),
                        },
                    },
                ],
                probes: vec![0],
            },
            false,
            vec![
                Write(1, 0),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Write(1, 0),
                Write(0, 0),
                Write(0, 2),
                Fire("T2", 2),
                Write(1, 2),
                Write(1, 2),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Write(1, 2),
                Write(1, 2),
                Tick(181),
                Settle("T1", 2, Done),
                Resolve(1, crate::Resolve::Verify),
                Settle("T2", 2, Failed),
                Write(1, 0),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Write(1, 0),
                Tick(181),
                Settle("T1", 0, Done),
                Resolve(0, crate::Resolve::Verify),
                Write(0, 2),
                Fire("T2", 2),
                Write(1, 2),
                Write(1, 2),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Write(1, 2),
                Write(1, 2),
                Tick(181),
                Settle("T1", 2, Done),
                Settle("T1", 2, Unknown),
                Complete(7163353910093834639, Done),
            ],
        ),
        // A consuming transition stays disabled while a place it inhibits
        // holds a token, here one its own earlier firing produced.
        (
            drawn_net::Net {
                places: vec![
                    ("P0".to_owned(), Cap::Register),
                    ("P1".to_owned(), Cap::Register),
                    ("P2".to_owned(), Cap::Fifo),
                    ("P3".to_owned(), Cap::Fifo),
                    ("P4".to_owned(), Cap::Fifo),
                    ("P5".to_owned(), Cap::Register),
                    ("P6".to_owned(), Cap::Fifo),
                    ("P7".to_owned(), Cap::Single),
                    ("P8".to_owned(), Cap::Single),
                    ("P9".to_owned(), Cap::Fifo),
                    ("P10".to_owned(), Cap::Pool(3)),
                ],
                transitions: vec![T {
                    priority: -1,
                    consumes: vec![2, 3, 9],
                    reads: vec![0, 8],
                    inhibits: vec![1, 4, 6, 10],
                    produces: vec![0, 2, 4, 5, 8],
                    facts: vec![0, 2, 4, 6],
                    on_timeout: Some(5),
                    effect: Some(("e0".to_owned(), Recv::Keyed)),
                    timers: drawn_net::Timers {
                        run: Some(1),
                        abandon: None,
                        retry: Some(3),
                    },
                    ..t("T0")
                }],
                probes: vec![4, 2, 7, 10, 2, 1, 6],
            },
            false,
            vec![
                Write(2, 0),
                Write(3, 0),
                Write(8, 0),
                Write(0, 0),
                Write(7, 0),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Write(2, 0),
                Write(3, 0),
                Write(8, 0),
                Write(0, 0),
                Write(7, 0),
                Retract(8, 0),
                Complete(5332724598653932332, FailedRetryable),
                Resolve(2314203945088835686, crate::Resolve::Drop),
                Complete(16482148236776976682, Failed),
            ],
        ),
        // Of two auto transitions consuming the same token, the one with the
        // higher priority takes it.
        (
            drawn_net::Net {
                places: vec![("P0".to_owned(), Cap::Fifo), ("P1".to_owned(), Cap::Fifo)],
                transitions: vec![
                    T {
                        priority: -1,
                        inhibits: vec![1],
                        produces: vec![1],
                        facts: vec![0, 1],
                        effect: Some(("e0".to_owned(), Recv::None)),
                        timers: drawn_net::Timers {
                            run: Some(3),
                            abandon: None,
                            retry: None,
                        },
                        ..t("T0")
                    },
                    T {
                        priority: 2,
                        produces: vec![1],
                        on_failure: Some(1),
                        on_timeout: Some(0),
                        timers: drawn_net::Timers {
                            run: Some(3),
                            abandon: None,
                            retry: None,
                        },
                        ..t("T1")
                    },
                ],
                probes: vec![0],
            },
            false,
            vec![
                Write(0, 0),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Write(0, 0),
            ],
        ),
        // A reader held on a FIFO row stays held while a taker of that row runs
        // or has a parked attempt.
        (
            drawn_net::Net {
                places: vec![
                    ("P0".to_owned(), Cap::Fifo),
                    ("P1".to_owned(), Cap::Register),
                ],
                transitions: vec![
                    T {
                        name: "T0".to_owned(),
                        auto: true,
                        priority: -1,
                        consumes: vec![0],
                        reads: vec![],
                        inhibits: vec![],
                        produces: vec![0],
                        facts: vec![0, 1],
                        on_failure: None,
                        on_timeout: Some(1),
                        effect: Some(("e0".to_owned(), Recv::None)),
                        timers: drawn_net::Timers {
                            run: Some(2),
                            abandon: Some(2),
                            retry: Some(1),
                        },
                    },
                    T {
                        name: "T1".to_owned(),
                        auto: true,
                        priority: 0,
                        consumes: vec![],
                        reads: vec![0],
                        inhibits: vec![1],
                        produces: vec![1],
                        facts: vec![],
                        on_failure: None,
                        on_timeout: None,
                        effect: None,
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: None,
                            retry: None,
                        },
                    },
                ],
                probes: vec![1, 1, 0, 1, 0, 1, 1],
            },
            false,
            vec![
                Write(0, 0),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Write(0, 0),
                Write(0, 1),
                Settle("T0", 1, Unknown),
                Settle("T0", 1, Unknown),
                Settle("T0", 1, Unknown),
                Settle("T0", 1, Unknown),
                Write(0, 1),
                Complete(9850943622745560828, FailedRetryable),
            ],
        ),
        // A stale attempt puts its fact into a row it only inhibits, even when
        // that row moved.
        (
            drawn_net::Net {
                places: vec![("P0".to_owned(), Cap::Fifo)],
                transitions: vec![T {
                    name: "T0".to_owned(),
                    auto: false,
                    priority: 1,
                    consumes: vec![],
                    reads: vec![],
                    inhibits: vec![0],
                    produces: vec![0],
                    facts: vec![0],
                    on_failure: Some(0),
                    on_timeout: Some(0),
                    effect: Some(("e0".to_owned(), Recv::None)),
                    timers: drawn_net::Timers {
                        run: Some(2),
                        abandon: None,
                        retry: Some(3),
                    },
                }],
                probes: vec![0, 0],
            },
            false,
            vec![
                Fire("T0", 0),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Fire("T0", 0),
                Write(0, 0),
                Complete(254661728498220182, Done),
                Write(0, 2),
            ],
        ),
        // The generator refuses a retry or probe after an abandon.
        (
            drawn_net::Net {
                places: vec![
                    ("P0".to_owned(), Cap::Single),
                    ("P1".to_owned(), Cap::Register),
                    ("P2".to_owned(), Cap::Single),
                    ("P3".to_owned(), Cap::Fifo),
                    ("P4".to_owned(), Cap::Fifo),
                    ("P5".to_owned(), Cap::Single),
                    ("P6".to_owned(), Cap::Fifo),
                    ("P7".to_owned(), Cap::Fifo),
                ],
                transitions: vec![T {
                    name: "T0".to_owned(),
                    auto: false,
                    priority: -1,
                    consumes: vec![6],
                    reads: vec![0, 2, 4, 5],
                    inhibits: vec![1],
                    produces: vec![0, 1, 3, 4, 6],
                    facts: vec![1, 3, 4, 6, 7],
                    on_failure: None,
                    on_timeout: None,
                    effect: Some(("e0".to_owned(), Recv::StateProbe)),
                    timers: drawn_net::Timers {
                        run: None,
                        abandon: Some(3),
                        retry: None,
                    },
                }],
                probes: vec![7, 0, 2],
            },
            false,
            vec![
                Write(5, 0),
                Write(0, 0),
                Write(2, 0),
                Write(3, 0),
                Write(4, 0),
                Fire("T0", 0),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Write(5, 0),
                Write(0, 0),
                Write(2, 0),
                Write(3, 0),
                Write(4, 0),
                Fire("T0", 0),
                Write(0, 1),
                Tick(181),
                Complete(4983795073583172239, FailedRetryable),
                Retract(6, 2),
                Write(0, 0),
                Write(4, 2),
            ],
        ),
        // The generator refuses an effectful reader of a row another transition
        // takes: the executor does not hold it.
        (
            drawn_net::Net {
                places: vec![("P0".to_owned(), Cap::Fifo)],
                transitions: vec![
                    T {
                        name: "T0".to_owned(),
                        auto: false,
                        priority: 0,
                        consumes: vec![0],
                        reads: vec![],
                        inhibits: vec![],
                        produces: vec![0],
                        facts: vec![0],
                        on_failure: Some(0),
                        on_timeout: None,
                        effect: None,
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: Some(2),
                            retry: Some(2),
                        },
                    },
                    T {
                        name: "T1".to_owned(),
                        auto: true,
                        priority: 2,
                        consumes: vec![0],
                        reads: vec![],
                        inhibits: vec![],
                        produces: vec![],
                        facts: vec![0],
                        on_failure: None,
                        on_timeout: Some(0),
                        effect: Some(("e1".to_owned(), Recv::StateProbe)),
                        timers: drawn_net::Timers {
                            run: Some(2),
                            abandon: None,
                            retry: Some(2),
                        },
                    },
                    T {
                        name: "T2".to_owned(),
                        auto: true,
                        priority: 0,
                        consumes: vec![],
                        reads: vec![0],
                        inhibits: vec![],
                        produces: vec![],
                        facts: vec![],
                        on_failure: None,
                        on_timeout: None,
                        effect: Some(("e2".to_owned(), Recv::Keyed)),
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: None,
                            retry: Some(2),
                        },
                    },
                    T {
                        name: "T3".to_owned(),
                        auto: true,
                        priority: 2,
                        consumes: vec![0],
                        reads: vec![],
                        inhibits: vec![],
                        produces: vec![],
                        facts: vec![],
                        on_failure: None,
                        on_timeout: None,
                        effect: None,
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: None,
                            retry: None,
                        },
                    },
                ],
                probes: vec![0, 0, 0, 0, 0],
            },
            false,
            vec![
                Write(0, 0),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Write(0, 0),
                Write(0, 2),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Write(0, 2),
                Settle("T1", 2, Done),
                Tick(181),
                Write(0, 0),
                Write(0, 0),
                Settle("T2", 0, Unknown),
                Settle("T2", 0, Unknown),
                Settle("T2", 0, Unknown),
                Settle("T2", 0, Unknown),
                Write(0, 0),
                Write(0, 0),
                Settle("T2", 0, Done),
                Write(0, 2),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Write(0, 2),
                Settle("T1", 2, Failed),
                Write(0, 1),
                Settle("T2", 1, Unknown),
                Settle("T2", 1, Unknown),
                Settle("T2", 1, Unknown),
                Settle("T2", 1, Unknown),
                Write(0, 1),
                Settle("T2", 1, Unknown),
                Settle("T2", 1, Unknown),
                Settle("T2", 1, Unknown),
                Settle("T2", 1, Unknown),
                Write(0, 1),
                Settle("T1", 1, Unknown),
                Settle("T1", 1, Unknown),
                Settle("T1", 1, Unknown),
                Settle("T1", 1, Unknown),
                Write(0, 1),
                Settle("T1", 1, Unknown),
                Settle("T1", 1, Unknown),
                Settle("T1", 1, Unknown),
                Settle("T1", 1, Unknown),
                Settle("T1", 1, Failed),
                Retract(0, 1),
                Write(0, 0),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Write(0, 0),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Resolve(1, crate::Resolve::Drop),
                Settle("T1", 0, Done),
                Fire("T0", 2),
                Write(0, 2),
                Write(0, 2),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Write(0, 2),
                Write(0, 2),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Resolve(1, crate::Resolve::Drop),
            ],
        ),
        // The generator refuses a manual reader held on a take.
        (
            drawn_net::Net {
                places: vec![("P0".to_owned(), Cap::Fifo)],
                transitions: vec![
                    T {
                        name: "T0".to_owned(),
                        auto: false,
                        priority: -1,
                        consumes: vec![0],
                        reads: vec![],
                        inhibits: vec![],
                        produces: vec![],
                        facts: vec![],
                        on_failure: Some(0),
                        on_timeout: None,
                        effect: Some(("e0".to_owned(), Recv::None)),
                        timers: drawn_net::Timers {
                            run: Some(3),
                            abandon: Some(2),
                            retry: None,
                        },
                    },
                    T {
                        name: "T1".to_owned(),
                        auto: true,
                        priority: -1,
                        consumes: vec![0],
                        reads: vec![],
                        inhibits: vec![],
                        produces: vec![0],
                        facts: vec![0],
                        on_failure: None,
                        on_timeout: None,
                        effect: Some(("e1".to_owned(), Recv::StateProbe)),
                        timers: drawn_net::Timers {
                            run: Some(3),
                            abandon: None,
                            retry: Some(1),
                        },
                    },
                    T {
                        name: "T2".to_owned(),
                        auto: false,
                        priority: -1,
                        consumes: vec![],
                        reads: vec![],
                        inhibits: vec![0],
                        produces: vec![],
                        facts: vec![0],
                        on_failure: Some(0),
                        on_timeout: Some(0),
                        effect: None,
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: None,
                            retry: None,
                        },
                    },
                    T {
                        name: "T3".to_owned(),
                        auto: false,
                        priority: -1,
                        consumes: vec![],
                        reads: vec![],
                        inhibits: vec![0],
                        produces: vec![],
                        facts: vec![0],
                        on_failure: None,
                        on_timeout: Some(0),
                        effect: None,
                        timers: drawn_net::Timers {
                            run: Some(2),
                            abandon: None,
                            retry: Some(2),
                        },
                    },
                    T {
                        name: "T4".to_owned(),
                        auto: false,
                        priority: 2,
                        consumes: vec![0],
                        reads: vec![],
                        inhibits: vec![],
                        produces: vec![0],
                        facts: vec![0],
                        on_failure: Some(0),
                        on_timeout: Some(0),
                        effect: None,
                        timers: drawn_net::Timers {
                            run: Some(1),
                            abandon: None,
                            retry: None,
                        },
                    },
                ],
                probes: vec![0, 0, 0, 0, 0],
            },
            false,
            vec![
                Write(0, 1),
                Fire("T0", 1),
                Settle("T0", 1, Unknown),
                Settle("T0", 1, Unknown),
                Settle("T0", 1, Unknown),
                Settle("T0", 1, Unknown),
                Write(0, 1),
                Fire("T0", 1),
                Write(0, 0),
                Fire("T0", 0),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Write(0, 0),
                Fire("T0", 0),
                Resolve(0, crate::Resolve::Verify),
                Write(0, 2),
                Fire("T0", 2),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Write(0, 2),
                Fire("T0", 2),
                Resolve(0, crate::Resolve::Drop),
                Write(0, 2),
                Fire("T0", 2),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Write(0, 2),
                Fire("T0", 2),
                Resolve(0, crate::Resolve::Verify),
                Fire("T2", 0),
            ],
        ),
        // A parked attempt keeps the moved and superseded rows of its own
        // transition.
        (
            drawn_net::Net {
                places: vec![
                    ("P0".to_owned(), Cap::Single),
                    ("P1".to_owned(), Cap::Register),
                    ("P2".to_owned(), Cap::Single),
                ],
                transitions: vec![
                    T {
                        name: "T0".to_owned(),
                        auto: false,
                        priority: 2,
                        consumes: vec![0],
                        reads: vec![2],
                        inhibits: vec![1],
                        produces: vec![],
                        facts: vec![],
                        on_failure: Some(1),
                        on_timeout: Some(2),
                        effect: Some(("e0".to_owned(), Recv::None)),
                        timers: drawn_net::Timers {
                            run: Some(3),
                            abandon: Some(1),
                            retry: None,
                        },
                    },
                    T {
                        name: "T1".to_owned(),
                        auto: false,
                        priority: 2,
                        consumes: vec![],
                        reads: vec![],
                        inhibits: vec![2],
                        produces: vec![0],
                        facts: vec![],
                        on_failure: Some(2),
                        on_timeout: None,
                        effect: Some(("e1".to_owned(), Recv::None)),
                        timers: drawn_net::Timers {
                            run: Some(1),
                            abandon: Some(2),
                            retry: None,
                        },
                    },
                ],
                probes: vec![1, 0, 0, 1],
            },
            false,
            vec![
                Fire("T1", 2),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Fire("T1", 2),
                Complete(4959127148129245984, Failed),
                Write(2, 1),
                Write(0, 0),
                Write(2, 0),
                Fire("T0", 0),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Write(0, 0),
                Write(2, 0),
                Fire("T0", 0),
                Write(0, 1),
                Write(2, 1),
                Fire("T0", 1),
                Settle("T0", 1, Unknown),
                Settle("T0", 1, Unknown),
                Settle("T0", 1, Unknown),
                Settle("T0", 1, Unknown),
                Write(0, 1),
                Write(2, 1),
                Fire("T0", 1),
                Resolve(0, crate::Resolve::Verify),
                Complete(10266182387134379284, Failed),
                Fire("T1", 0),
                Write(0, 2),
                Write(2, 2),
                Fire("T0", 2),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Write(0, 2),
                Write(2, 2),
                Fire("T0", 2),
            ],
        ),
        // A transition stays disabled while a row it reads is empty.
        (
            drawn_net::Net {
                places: vec![
                    ("P0".to_owned(), Cap::Fifo),
                    ("P1".to_owned(), Cap::Register),
                    ("P2".to_owned(), Cap::Fifo),
                ],
                transitions: vec![
                    T {
                        name: "T0".to_owned(),
                        auto: false,
                        priority: 2,
                        consumes: vec![],
                        reads: vec![0],
                        inhibits: vec![1],
                        produces: vec![0, 2],
                        facts: vec![2],
                        on_failure: None,
                        on_timeout: Some(0),
                        effect: Some(("e0".to_owned(), Recv::None)),
                        timers: drawn_net::Timers {
                            run: Some(3),
                            abandon: Some(2),
                            retry: Some(1),
                        },
                    },
                    T {
                        name: "T1".to_owned(),
                        auto: true,
                        priority: 0,
                        consumes: vec![],
                        reads: vec![0, 2],
                        inhibits: vec![],
                        produces: vec![],
                        facts: vec![0],
                        on_failure: Some(1),
                        on_timeout: Some(2),
                        effect: Some(("e1".to_owned(), Recv::None)),
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: Some(3),
                            retry: None,
                        },
                    },
                    T {
                        name: "T2".to_owned(),
                        auto: false,
                        priority: 2,
                        consumes: vec![0, 1, 2],
                        reads: vec![],
                        inhibits: vec![],
                        produces: vec![1, 2],
                        facts: vec![1, 2],
                        on_failure: Some(0),
                        on_timeout: None,
                        effect: None,
                        timers: drawn_net::Timers {
                            run: Some(3),
                            abandon: Some(2),
                            retry: Some(1),
                        },
                    },
                    T {
                        name: "T3".to_owned(),
                        auto: true,
                        priority: 1,
                        consumes: vec![0],
                        reads: vec![],
                        inhibits: vec![1, 2],
                        produces: vec![2],
                        facts: vec![0],
                        on_failure: Some(1),
                        on_timeout: None,
                        effect: None,
                        timers: drawn_net::Timers {
                            run: Some(1),
                            abandon: None,
                            retry: None,
                        },
                    },
                ],
                probes: vec![0, 1, 1, 2],
            },
            false,
            vec![
                Write(0, 0),
                Fire("T0", 0),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Write(0, 0),
                Fire("T0", 0),
                Write(0, 0),
                Write(2, 0),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Write(0, 0),
                Write(2, 0),
                Complete(15158263809811971409, Unknown),
                Tick(61),
                Complete(15296474212168907130, FailedRetryable),
                Complete(3224663106264834259, FailedRetryable),
            ],
        ),
        // A reader held on a row stays held while a parked attempt that did not
        // supersede that row remains.
        (
            drawn_net::Net {
                places: vec![
                    ("P0".to_owned(), Cap::Single),
                    ("P1".to_owned(), Cap::Fifo),
                    ("P2".to_owned(), Cap::Single),
                ],
                transitions: vec![
                    T {
                        name: "T0".to_owned(),
                        auto: true,
                        priority: 0,
                        consumes: vec![0],
                        reads: vec![2],
                        inhibits: vec![],
                        produces: vec![],
                        facts: vec![],
                        on_failure: None,
                        on_timeout: None,
                        effect: Some(("e0".to_owned(), Recv::None)),
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: None,
                            retry: None,
                        },
                    },
                    T {
                        name: "T1".to_owned(),
                        auto: true,
                        priority: 0,
                        consumes: vec![],
                        reads: vec![2],
                        inhibits: vec![0, 1],
                        produces: vec![1],
                        facts: vec![],
                        on_failure: None,
                        on_timeout: None,
                        effect: None,
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: None,
                            retry: None,
                        },
                    },
                ],
                probes: vec![],
            },
            true,
            vec![
                Write(0, 0),
                Write(2, 0),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Write(0, 0),
                Write(2, 0),
                Complete(2616961001221084478, Unknown),
                Write(0, 2),
                Write(2, 2),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Retract(1, 2),
                Write(0, 2),
                Write(2, 2),
                Settle("T0", 2, Unknown),
                Resolve(16425121244839775690, crate::Resolve::Retry),
                Complete(3915736860908856901, Done),
                Tick(121),
                Write(0, 0),
                Resolve(1576581835996674359, crate::Resolve::Retry),
                Complete(181154468748953971, Done),
                Complete(15138803793350513203, Unknown),
                Complete(8907266751061447886, Unknown),
                Complete(17997062455400068654, Done),
                Tick(61),
            ],
        ),
        // A running attempt stops holding a reader once the row it took is
        // superseded.
        (
            drawn_net::Net {
                places: vec![("P0".to_owned(), Cap::Single), ("P1".to_owned(), Cap::Fifo)],
                transitions: vec![
                    T {
                        name: "T0".to_owned(),
                        auto: false,
                        priority: 0,
                        consumes: vec![0],
                        reads: vec![],
                        inhibits: vec![],
                        produces: vec![],
                        facts: vec![],
                        on_failure: None,
                        on_timeout: None,
                        effect: Some(("e0".to_owned(), Recv::Keyed)),
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: None,
                            retry: Some(2),
                        },
                    },
                    T {
                        name: "T1".to_owned(),
                        auto: true,
                        priority: 0,
                        consumes: vec![],
                        reads: vec![0],
                        inhibits: vec![1],
                        produces: vec![1],
                        facts: vec![],
                        on_failure: None,
                        on_timeout: None,
                        effect: None,
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: None,
                            retry: None,
                        },
                    },
                ],
                probes: vec![],
            },
            true,
            vec![
                Write(0, 0),
                Fire("T0", 0),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Write(0, 0),
                Fire("T0", 0),
                Write(0, 0),
                Fire("T0", 0),
                Retract(1, 0),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Write(0, 0),
                Fire("T0", 0),
                Resolve(1, crate::Resolve::Retry),
                Settle("T0", 0, Unknown),
            ],
        ),
        // A pure reader held on a take is modelled, not refused.
        (
            drawn_net::Net {
                places: vec![
                    ("P0".to_owned(), Cap::Fifo),
                    ("P1".to_owned(), Cap::Single),
                    ("P2".to_owned(), Cap::Single),
                ],
                transitions: vec![
                    T {
                        name: "T0".to_owned(),
                        auto: false,
                        priority: 0,
                        consumes: vec![0],
                        reads: vec![2],
                        inhibits: vec![],
                        produces: vec![],
                        facts: vec![],
                        on_failure: None,
                        on_timeout: None,
                        effect: Some(("e0".to_owned(), Recv::StateProbe)),
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: None,
                            retry: None,
                        },
                    },
                    T {
                        name: "T1".to_owned(),
                        auto: true,
                        priority: 0,
                        consumes: vec![],
                        reads: vec![2],
                        inhibits: vec![0, 1],
                        produces: vec![1],
                        facts: vec![],
                        on_failure: None,
                        on_timeout: None,
                        effect: None,
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: None,
                            retry: None,
                        },
                    },
                ],
                probes: vec![],
            },
            true,
            vec![
                Write(0, 0),
                Write(2, 0),
                Fire("T0", 0),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Write(0, 0),
                Write(2, 0),
                Fire("T0", 0),
                Complete(8088268338747649372, FailedRetryable),
                Fire("T0", 1),
                Complete(5163014124077052314, Done),
                Complete(1911512404437192475, Failed),
                Write(2, 2),
                Complete(265456190355995448, Failed),
                Write(0, 1),
                Write(2, 1),
                Fire("T0", 1),
                Settle("T0", 1, Unknown),
                Settle("T0", 1, Unknown),
                Settle("T0", 1, Unknown),
                Settle("T0", 1, Unknown),
                Retract(1, 1),
                Write(0, 1),
                Write(2, 1),
                Fire("T0", 1),
                Settle("T0", 1, Unknown),
                Settle("T0", 1, Unknown),
                Settle("T0", 1, Unknown),
                Settle("T0", 1, Unknown),
                Resolve(1, crate::Resolve::Drop),
                Settle("T0", 1, Done),
                Resolve(15498334067318295372, crate::Resolve::Verify),
            ],
        ),
        // A Retry of a parked attempt restores that attempt's superseded rows.
        (
            drawn_net::Net {
                places: vec![
                    ("P0".to_owned(), Cap::Single),
                    ("P1".to_owned(), Cap::Single),
                ],
                transitions: vec![
                    T {
                        name: "T0".to_owned(),
                        auto: true,
                        priority: 0,
                        consumes: vec![0],
                        reads: vec![],
                        inhibits: vec![],
                        produces: vec![],
                        facts: vec![],
                        on_failure: None,
                        on_timeout: None,
                        effect: Some(("e0".to_owned(), Recv::None)),
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: None,
                            retry: None,
                        },
                    },
                    T {
                        name: "T1".to_owned(),
                        auto: true,
                        priority: 0,
                        consumes: vec![],
                        reads: vec![0],
                        inhibits: vec![1],
                        produces: vec![1],
                        facts: vec![],
                        on_failure: None,
                        on_timeout: None,
                        effect: None,
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: None,
                            retry: None,
                        },
                    },
                ],
                probes: vec![],
            },
            true,
            vec![
                Write(0, 0),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Write(0, 0),
                Resolve(0, crate::Resolve::Verify),
                Settle("T0", 0, Done),
                Tick(121),
                Complete(7686446161108370419, Unknown),
                Tick(181),
                Complete(13423634107379263602, Done),
                Write(0, 1),
                Retract(1, 1),
                Settle("T0", 1, Unknown),
                Settle("T0", 1, Unknown),
                Settle("T0", 1, Unknown),
                Settle("T0", 1, Unknown),
                Write(0, 1),
                Settle("T0", 1, Failed),
                Resolve(0, crate::Resolve::Retry),
                Settle("T0", 1, Done),
                Write(0, 1),
                Write(0, 2),
                Write(0, 2),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Write(0, 2),
                Write(0, 2),
                Tick(181),
                Settle("T0", 2, Done),
                Settle("T0", 2, Failed),
                Tick(181),
                Write(0, 2),
                Write(0, 2),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Retract(1, 2),
                Write(0, 2),
                Write(0, 2),
                Tick(181),
                Settle("T0", 2, Done),
                Resolve(0, crate::Resolve::Retry),
                Retract(1, 2),
                Complete(15188559592442944130, Failed),
                Write(0, 2),
                Write(0, 0),
                Write(0, 0),
                Retract(1, 0),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Write(0, 0),
                Write(0, 0),
                Tick(181),
                Settle("T0", 0, Done),
                Settle("T0", 0, FailedRetryable),
            ],
        ),
        // A resolution unparks the attempt it names, not the first parked one.
        (
            drawn_net::Net {
                places: vec![
                    ("P0".to_owned(), Cap::Register),
                    ("P1".to_owned(), Cap::Single),
                    ("P2".to_owned(), Cap::Single),
                ],
                transitions: vec![
                    T {
                        name: "T0".to_owned(),
                        auto: false,
                        priority: 0,
                        consumes: vec![0],
                        reads: vec![2],
                        inhibits: vec![],
                        produces: vec![],
                        facts: vec![],
                        on_failure: None,
                        on_timeout: None,
                        effect: Some(("e0".to_owned(), Recv::None)),
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: None,
                            retry: None,
                        },
                    },
                    T {
                        name: "T1".to_owned(),
                        auto: true,
                        priority: 0,
                        consumes: vec![],
                        reads: vec![2],
                        inhibits: vec![0, 1],
                        produces: vec![1],
                        facts: vec![],
                        on_failure: None,
                        on_timeout: None,
                        effect: None,
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: None,
                            retry: None,
                        },
                    },
                ],
                probes: vec![],
            },
            true,
            vec![
                Write(0, 0),
                Write(2, 0),
                Fire("T0", 0),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Write(0, 0),
                Write(2, 0),
                Fire("T0", 0),
                Settle("T0", 0, Unknown),
                Resolve(1, crate::Resolve::Drop),
                Complete(14933482162531382442, FailedRetryable),
                Write(1, 2),
                Write(0, 2),
                Write(2, 2),
                Fire("T0", 2),
                Write(0, 2),
                Write(2, 2),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Retract(1, 2),
                Write(0, 2),
                Write(2, 2),
                Fire("T0", 2),
                Write(0, 2),
                Write(2, 2),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Settle("T0", 2, Unknown),
                Resolve(0, crate::Resolve::Verify),
                Tick(121),
                Complete(12505360039557619075, Failed),
                Fire("T0", 0),
                Write(1, 2),
            ],
        ),
        // The port put of a run timeout moves the rows of its own transition
        // too.
        (
            drawn_net::Net {
                places: vec![("P0".to_owned(), Cap::Fifo)],
                transitions: vec![
                    T {
                        name: "T0".to_owned(),
                        auto: false,
                        priority: 1,
                        consumes: vec![0],
                        reads: vec![],
                        inhibits: vec![],
                        produces: vec![0],
                        facts: vec![],
                        on_failure: None,
                        on_timeout: None,
                        effect: None,
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: Some(3),
                            retry: Some(1),
                        },
                    },
                    T {
                        name: "T1".to_owned(),
                        auto: false,
                        priority: 0,
                        consumes: vec![],
                        reads: vec![0],
                        inhibits: vec![],
                        produces: vec![],
                        facts: vec![],
                        on_failure: None,
                        on_timeout: Some(0),
                        effect: Some(("e1".to_owned(), Recv::None)),
                        timers: drawn_net::Timers {
                            run: Some(1),
                            abandon: None,
                            retry: Some(3),
                        },
                    },
                ],
                probes: vec![0, 0, 0, 0],
            },
            false,
            vec![
                Write(0, 0),
                Fire("T1", 0),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Write(0, 0),
                Fire("T1", 0),
                Tick(181),
                Settle("T1", 0, Done),
                Resolve(0, crate::Resolve::Drop),
                Fire("T1", 1),
                Retract(0, 2),
                Write(0, 2),
                Fire("T1", 2),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Write(0, 2),
                Fire("T1", 2),
                Tick(181),
            ],
        ),
        // A pool is no superseding row: a put into it leaves a running attempt
        // fresh.
        (
            drawn_net::Net {
                places: vec![
                    ("P0".to_owned(), Cap::Register),
                    ("P1".to_owned(), Cap::Pool(1)),
                    ("P2".to_owned(), Cap::Single),
                ],
                transitions: vec![
                    T {
                        name: "T0".to_owned(),
                        auto: true,
                        priority: 0,
                        consumes: vec![1],
                        reads: vec![0],
                        inhibits: vec![],
                        produces: vec![],
                        facts: vec![],
                        on_failure: None,
                        on_timeout: None,
                        effect: Some(("e0".to_owned(), Recv::StateProbe)),
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: None,
                            retry: None,
                        },
                    },
                    T {
                        name: "T1".to_owned(),
                        auto: true,
                        priority: 0,
                        consumes: vec![],
                        reads: vec![2],
                        inhibits: vec![],
                        produces: vec![],
                        facts: vec![1],
                        on_failure: None,
                        on_timeout: None,
                        effect: Some(("e1".to_owned(), Recv::None)),
                        timers: drawn_net::Timers {
                            run: None,
                            abandon: None,
                            retry: None,
                        },
                    },
                ],
                probes: vec![],
            },
            true,
            vec![
                Write(0, 0),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Write(0, 0),
                Tick(30),
                Tick(181),
                Retract(0, 1),
                Write(1, 0),
                Write(0, 0),
                Write(1, 0),
                Write(1, 0),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Write(1, 0),
                Write(1, 0),
                Settle("T0", 0, FailedRetryable),
                Resolve(13196662747135289448, crate::Resolve::Verify),
                Write(0, 0),
                Write(1, 0),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Settle("T1", 0, Unknown),
                Write(1, 0),
                Tick(181),
                Settle("T1", 0, Done),
                Settle("T1", 0, Unknown),
                Resolve(8551708940466590833, crate::Resolve::Verify),
                Complete(14840823942314942325, Failed),
                Write(0, 2),
                Write(1, 2),
                Write(1, 2),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Write(1, 2),
                Write(1, 2),
                Resolve(0, crate::Resolve::Verify),
                Settle("T1", 2, Done),
                Write(0, 2),
                Write(1, 2),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Settle("T1", 2, Unknown),
                Write(1, 2),
                Settle("T1", 2, Done),
                Resolve(0, crate::Resolve::Retry),
                Complete(2967779365581346543, FailedRetryable),
            ],
        ),
        // A pure auto reader of a FIFO row stays held while the taker of that
        // row runs, and while its attempt is parked after an Unknown outcome.
        (
            drawn_net::Net {
                places: vec![
                    ("P0".to_owned(), Cap::Fifo),
                    ("P1".to_owned(), Cap::Register),
                ],
                transitions: vec![
                    T {
                        effect: Some(("e0".to_owned(), Recv::StateProbe)),
                        ..t("T0")
                    },
                    T {
                        consumes: vec![],
                        reads: vec![0],
                        inhibits: vec![1],
                        produces: vec![1],
                        ..t("T1")
                    },
                ],
                probes: vec![],
            },
            true,
            vec![
                Write(0, 0),
                Write(0, 0),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Settle("T0", 0, Unknown),
                Write(0, 0),
                Write(0, 0),
            ],
        ),
        // An auto transition whose only input is a pool has no subject.
        (
            drawn_net::Net {
                places: vec![
                    ("P0".to_owned(), Cap::Pool(1)),
                    ("P1".to_owned(), Cap::Single),
                ],
                transitions: vec![T {
                    inhibits: vec![1],
                    produces: vec![1],
                    ..t("T0")
                }],
                probes: vec![],
            },
            false,
            vec![],
        ),
        // A manual transition whose only input is a pool fires for the subject
        // its caller names, once per unit.
        (
            drawn_net::Net {
                places: vec![
                    ("P0".to_owned(), Cap::Pool(2)),
                    ("P1".to_owned(), Cap::Single),
                ],
                transitions: vec![T {
                    auto: false,
                    produces: vec![1],
                    ..t("T0")
                }],
                probes: vec![],
            },
            true,
            vec![Fire("T0", 0), Fire("T0", 1), Fire("T0", 2)],
        ),
    ]
}

#[test]
fn every_executor_call_on_a_drawn_net_is_a_spec_step() {
    let seed = seed();
    let cases = cases();
    eprintln!(
        "drawn nets: {cases} random cases, seed {seed}, shrink cap {}",
        shrink_cap()
    );
    let mut bytes = [0u8; 32];
    bytes[..8].copy_from_slice(&seed.to_le_bytes());
    let mut runner = TestRunner::new_with_rng(
        Config {
            cases,
            failure_persistence: None,
            max_shrink_iters: shrink_cap(),
            ..Config::default()
        },
        TestRng::from_seed(RngAlgorithm::ChaCha, &bytes),
    );
    L0_BATCH_CALLS.with(|c| c.set((0, 0)));
    let tally = std::cell::RefCell::new(std::collections::BTreeMap::<&str, usize>::new());
    let count = |k: &'static str, n: usize| *tally.borrow_mut().entry(k).or_default() += n;
    let reasons = std::cell::RefCell::new(std::collections::BTreeMap::<&str, String>::new());
    let refuse = |k: &'static str, why: String| {
        count(k, 1);
        reasons.borrow_mut().entry(k).or_insert(why);
    };
    // A modelled net must reach the replay: a refusal of one is a failure,
    // a filtered front commit (`FifoHoldReleased`) and an L0 reader held on
    // an earlier take (`L0HeldOnEarlier`) and an L0 batched scan
    // (`L0BatchedScan`) are not: they depend on the calls.
    let strategy = prop_oneof![
        3 => drawn_net::with_held_reader().prop_map(|net| (net, false)),
        1 => drawn_net::held_reader_class().prop_map(|net| (net, true)),
        1 => drawn_net::pool_put_class().prop_map(|net| (net, true)),
    ]
    .prop_flat_map(|(net, modelled)| {
        let ops = drawn_ops(&net);
        (Just(net), Just(modelled), ops)
    });
    let check = |(net, modelled, ops): (drawn_net::Net, bool, Vec<Op>)| {
        let t0 = std::time::Instant::now();
        let verdict = drawn_case(&net, &ops).and_then(|d| match d {
            Drawn::Conforms { .. }
            | Drawn::FifoHoldReleased(_)
            | Drawn::L0HeldOnEarlier(_)
            | Drawn::L0BatchedScan(_) => Ok(d),
            d if modelled => Err(format!(
                "a modelled net was not replayed: {d:?}\n  drawn net:\n{}",
                net.yaml()
            )),
            d => Ok(d),
        });
        eprintln!(
            "drawn case of {} transitions, {} ops: {} in {:?}",
            net.transitions.len(),
            ops.len(),
            verdict.as_ref().map_or_else(
                |e| e.lines().next().unwrap_or("").to_owned(),
                |d| format!("{d:?}")
            ),
            t0.elapsed()
        );
        if let Err(e) = &verdict {
            eprintln!("FAILING {ops:?}\n{e}");
        }
        match verdict.map_err(TestCaseError::fail)? {
            Drawn::Conforms {
                calls,
                second_starts,
                parked,
                resolves_beside,
                refused_retries,
            } => {
                count("resolves beside a running attempt", resolves_beside);
                count("retries refused beside a running attempt", refused_retries);
                count("conforming cases", 1);
                count("calls replayed", calls);
                count("second starts beside a parked attempt", second_starts);
                count("cases with a second start", usize::from(second_starts > 0));
                count("calls with a parked attempt", parked);
                let manual_on_pools_only = net.transitions.iter().any(|t| {
                    let mut inputs = t.consumes.iter().chain(&t.reads).peekable();
                    !t.auto
                        && inputs.peek().is_some()
                        && inputs.all(|p| matches!(net.places[*p].1, drawn_net::Cap::Pool(_)))
                        && ops
                            .iter()
                            .any(|op| matches!(op, Op::Fire(f, _) if *f == t.name))
                });
                count(
                    "replayed: a fired manual transition on pools only, 2+ calls",
                    usize::from(manual_on_pools_only && calls >= 2),
                );
            }
            Drawn::Refused(e) => refuse("refused by the generator", e),
            Drawn::HeldManual(e) => refuse("refused: a manual reader held by a take", e),
            Drawn::HeldConsumer(e) => refuse("refused: a held reader that consumes", e),
            Drawn::Refires(e) => refuse("refused: a transition its own firing leaves enabled", e),
            Drawn::ContinuedAfterAbandon(e) => {
                refuse("refused: a retry or probe after an abandon", e)
            }
            Drawn::PortIntoRead(e) => refuse(
                "refused: a failure port into a place its transition reads",
                e,
            ),
            Drawn::FactIntoReadPool(e) => {
                refuse("refused: a fact into a pool its transition reads", e)
            }
            Drawn::PoolOnlyAuto(e) => refuse("refused: an auto transition on pools only", e),
            Drawn::Beyond(need) => refuse("beyond the search depth", format!("{need} steps")),
            Drawn::Unloaded(e) => refuse("refused by the executor", e),
            Drawn::BlindFact(e) => refuse("blind fact into a single-token row", e),
            Drawn::PoolRoundTrip(e) => refuse("pool taken and put by one transition", e),
            Drawn::L0OutOfOrder(e) => refuse("under L0, declared out of priority order", e),
            Drawn::L0HeldOnEarlier(e) => refuse(
                "under L0, a reader held on a parked take earlier in L0 order",
                e,
            ),
            Drawn::L0BatchedScan(e) => refuse("under L0, a pure put lands after a later take", e),
            Drawn::FifoHoldReleased(e) => {
                refuse("filtered: a front commit releases a FIFO hold", e)
            }
        }
        Ok(())
    };
    for (i, example) in drawn_examples().into_iter().enumerate() {
        if let Err(e) = check(example) {
            panic!("static drawn example {i}: {e}");
        }
    }
    if let Err(e) = runner.run(&strategy, check) {
        panic!("seed {seed}: {e}");
    }
    let tally = tally.into_inner();
    eprintln!("drawn nets: {cases} cases (seed {seed}): {tally:?}");
    let (checked, refused) = L0_BATCH_CALLS.with(std::cell::Cell::get);
    eprintln!(
        "L0 batched scan: {refused} of {checked} checked L0 calls in the refused class ({} cases refused)",
        tally
            .get("under L0, a pure put lands after a later take")
            .unwrap_or(&0)
    );
    for (k, why) in reasons.into_inner() {
        eprintln!("  first {k}: {why}");
    }
    for k in [
        "conforming cases",
        "refused: an auto transition on pools only",
        "replayed: a fired manual transition on pools only, 2+ calls",
    ] {
        assert!(
            tally.get(k).copied().unwrap_or(0) > 0,
            "no drawn case of the run reaches `{k}`: {tally:?}"
        );
    }
}

/// A case whose call fires more steps than the search depth is an `Err`
/// that names the depth, never a pass.
#[test]
fn a_call_beyond_the_search_depth_fails_loudly() {
    let spec = spec();
    let r = run(Harness::new(&spec.net), &every_call_kind());
    assert!(r.need > 0, "the case fires steps");
    let e = replay(&spec, &r, r.need - 1, time_cap()).expect_err("a search below the need");
    assert!(e.contains("above the search depth"), "{e}");
}

/// A search that takes longer than the time cap is an `Err`, never a pass.
#[test]
fn a_search_above_the_time_cap_fails_loudly() {
    let spec = spec();
    let r = run(Harness::new(&spec.net), &every_call_kind());
    let e = replay(&spec, &r, MAX_STUTTER, Duration::ZERO).expect_err("a zero cap");
    assert!(e.contains("above the time cap"), "{e}");
}
