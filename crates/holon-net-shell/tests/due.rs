//! `Shell::due` against the reference model of the executor tests: a wait
//! ends at the time a stepped copy of the model first changes, at `also`, or
//! at once for a queued effect, whatever call comes while it waits.
//!
//! Every drawn time is a whole millisecond, the grain of tokio's timers.

// `exec_support` names a feature of holon-net.
#![allow(unexpected_cfgs)]

#[path = "../../holon-net/tests/exec_support/mod.rs"]
mod exec_support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use exec_support::Spec;
use exec_support::Transition;
use exec_support::bind;
use exec_support::content;
use exec_support::model::Model;
use exec_support::tally::Tally;
use holon_api::SystemClock;
use holon_api::Value;
use holon_net::exec::Accepted;
use holon_net::exec::Body;
use holon_net::exec::CallerId;
use holon_net::exec::Cause;
use holon_net::exec::Class;
use holon_net::exec::Content;
use holon_net::exec::EffectRequest;
use holon_net::exec::EffectResult;
use holon_net::exec::OccurrenceId;
use holon_net::exec::Output;
use holon_net::exec::Receiver;
use holon_net::exec::Settled;
use holon_net::exec::Stepped;
use holon_net::exec::Trigger;
use holon_net::probe::ProbeOutcome;
use holon_net::probe::Probes;
use holon_net_shell::Shell;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;
use tokio::task::JoinHandle;

const NS: Duration = Duration::from_nanos(1);
const PROBE: &str = "notes";
const SUBJECTS: [&str; 2] = ["a", "b"];

/// `Make` has all three timers. `Announce` runs on its result, so that a
/// completion queues an effect. `Fallback` and `Tidy` settle within the call
/// that enables them.
fn net() -> Spec {
    Spec::default()
        .place("Want", Class::Process)
        .place("Made", Class::Process)
        .place("Down", Class::Process)
        .place("Note", Class::Process)
        .place("Order", Class::Process)
        .transition(
            Transition::new(
                "Make",
                Trigger::Auto,
                bind!(|r, s| Some(content(&[("n", r.field("Want", s, "n")?)]))),
                Body::Effectful(Receiver::Keyed),
            )
            .reads("Want")
            .inhibits("Made")
            .inhibits("Down")
            .retry(Duration::from_secs(2), 3)
            .run_timer(Duration::from_secs(20))
            .abandon(Duration::from_secs(3))
            .fact("Made")
            .on_failure("Down")
            .on_timeout("Down"),
        )
        .transition(
            Transition::new(
                "Announce",
                Trigger::Auto,
                bind!(|_r, _s| Some(content(&[]))),
                Body::Effectful(Receiver::None),
            )
            .consumes("Made"),
        )
        .transition(
            Transition::new(
                "Ship",
                Trigger::Manual,
                bind!(|_r, _s| Some(content(&[]))),
                Body::Effectful(Receiver::None),
            )
            .consumes("Order")
            .abandon(Duration::from_secs(5)),
        )
        .transition(
            Transition::new(
                "Fallback",
                Trigger::Auto,
                bind!(|_r, _s| Some(content(&[]))),
                Body::pure(|_, _| Ok(vec![])),
            )
            .consumes("Down"),
        )
        .transition(
            Transition::new(
                "Tidy",
                Trigger::Auto,
                bind!(|_r, _s| Some(content(&[]))),
                Body::pure(|_, _| Ok(vec![])),
            )
            .consumes("Note"),
        )
}

#[derive(Clone, Copy, Debug)]
enum Also {
    None,
    /// This long before the shell's clock, or at it.
    Passed(Duration),
    Later(Duration),
}

#[derive(Clone, Copy, Debug)]
enum End {
    Done,
    Failed,
    Unknown,
}

#[derive(Clone, Copy, Debug)]
enum Call {
    Want(usize, i64),
    Order(usize),
    ApplyWant(usize, i64),
    ApplyNote(usize, i64),
    /// A run of the probe that writes a note ends.
    SettleProbe(usize, i64),
    Fire(usize),
    /// The result of one of the running effects, counted around.
    Complete(usize, End),
    Step,
    Advance(Duration),
}

#[derive(Clone, Copy, Debug)]
struct Turn {
    /// The `also` of the wait this turn starts, if none waits.
    also: Also,
    /// Drops the wait of the turn before, so that this turn starts one.
    drop_wait: bool,
    call: Call,
}

const WRITE: &str = "write while due waits";
const APPLY: &str = "apply while due waits";
const FIRE: &str = "fire while due waits";
const COMPLETE: &str = "complete while due waits";
const STEP: &str = "step while due waits";
const WRITE_QUEUES: &str = "write queues an effect while due waits";
const APPLY_QUEUES: &str = "apply queues an effect while due waits";
const FIRE_QUEUES: &str = "fire queues an effect while due waits";
const COMPLETE_QUEUES: &str = "complete queues an effect while due waits";
const EARLIER_DUE: &str = "a call makes an earlier time due while due waits";
const LATER_DUE: &str = "a call takes the due time away while due waits";
const NET_ENDS: &str = "the due time of the net ends the wait";
const ALSO_ENDS: &str = "an earlier also ends the wait";
const ALSO_LATER: &str = "the net is due before also";
const ALSO_PASSED: &str = "due is called with a passed also";
const DUE_PASSED: &str = "due is called after the due time of the net";
const ALREADY_QUEUED: &str = "due is called with an effect queued";
const DROPPED: &str = "a wait is dropped and due is called again";
const APPLY_SETTLES: &str = "a firing settles in apply";
const PROBE_SETTLES: &str = "a firing settles in the settle of a probe";

const DRAWS: &[&str] = &[
    WRITE,
    APPLY,
    FIRE,
    COMPLETE,
    STEP,
    WRITE_QUEUES,
    APPLY_QUEUES,
    FIRE_QUEUES,
    COMPLETE_QUEUES,
    EARLIER_DUE,
    LATER_DUE,
    NET_ENDS,
    ALSO_ENDS,
    ALSO_LATER,
    ALSO_PASSED,
    DUE_PASSED,
    ALREADY_QUEUED,
    DROPPED,
    APPLY_SETTLES,
    PROBE_SETTLES,
];

/// The firings the shell traced as settled.
#[derive(Clone, Default)]
struct Traced(Arc<Mutex<Vec<String>>>);

#[derive(Default)]
struct Fields(BTreeMap<&'static str, String>);

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name(), format!("{value:?}"));
    }
}

impl tracing::Subscriber for Traced {
    fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
        meta.is_event() && meta.target() == "holon_net_shell"
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        unreachable!("no span is enabled")
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let settled = format!("{} {}", fields.0["occurrence"], fields.0["settled"]);
        self.0.lock().unwrap().push(settled);
    }
}

struct Rig<'t> {
    tally: &'t Tally,
    traced: Traced,
    shell: Shell,
    model: Model,
    /// The effects the model asked for since the last step.
    queued: Vec<EffectRequest>,
    /// The effects a step handed out that have no result yet.
    running: Vec<EffectRequest>,
    probes: Arc<Mutex<Probes>>,
    now: Duration,
    also: Option<Duration>,
    /// The time at which the wait ended.
    wait: Option<JoinHandle<Duration>>,
    fires: usize,
}

impl<'t> Rig<'t> {
    async fn new(tally: &'t Tally, traced: Traced) -> Self {
        let spec = net();
        let spec_of_probe = serde_json::from_value(serde_json::json!({
            "command": {"argv": ["true"], "working_dir": "/", "env_allow": [], "timeout": "1s"},
            "interval": "1s",
            "facts_into": "Note",
            "subject_field": "id",
        }))
        .expect("the probe parses");
        let probes = Probes::new(
            &[(PROBE.to_string(), spec_of_probe)].into_iter().collect(),
            Duration::ZERO,
        );
        let mut rig = Self {
            tally,
            traced,
            shell: Shell::with_clock(spec.netdef(), Arc::new(SystemClock)).expect("the net loads"),
            model: Model::new(spec),
            queued: Vec::new(),
            running: Vec::new(),
            probes: Arc::new(Mutex::new(probes)),
            now: Duration::ZERO,
            also: None,
            wait: None,
            fires: 0,
        };
        rig.step().await;
        rig
    }

    /// Calls the shell from another task than the one that waits.
    async fn call<T: Send + 'static>(&self, f: impl FnOnce(Shell) -> T + Send + 'static) -> T {
        let shell = self.shell.clone();
        tokio::spawn(async move { f(shell) })
            .await
            .expect("the call does not panic")
    }

    /// Takes over what a call of the model gave, and compares its settled
    /// firings with the shell's trace. Returns how many there were.
    fn took(&mut self, op: &str, model: Stepped) -> usize {
        self.queued.extend(model.requests);
        let mut settled: Vec<_> = model
            .settled
            .iter()
            .filter(|(id, _)| matches!(id, OccurrenceId::Minted { .. }))
            .map(|(id, settled): &(OccurrenceId, Settled)| format!("{id} {settled:?}"))
            .collect();
        let mut traced = std::mem::take(&mut *self.traced.0.lock().unwrap());
        settled.sort();
        traced.sort();
        assert_eq!(
            traced, settled,
            "{op}: the shell traces every settled firing"
        );
        settled.len()
    }

    /// The first time from now on at which a step changes the model.
    fn net_due(&self) -> Option<Duration> {
        let before = self.model.snapshot();
        let changes = |at: Duration| {
            let mut copy = self.model.clone();
            let stepped = copy.step(at).expect("the model quiesces");
            !stepped.requests.is_empty() || !stepped.settled.is_empty() || copy.snapshot() != before
        };
        let mut times: Vec<_> = self
            .model
            .timer_dues()
            .into_iter()
            .map(|(_, at)| at.max(self.now))
            .collect();
        times.sort();
        let due = times.into_iter().find(|at| changes(*at))?;
        assert!(
            due == self.now || !changes(due - NS),
            "the model changes before {due:?}"
        );
        Some(due)
    }

    fn ends_at(&self) -> Option<Duration> {
        self.net_due().into_iter().chain(self.also).min()
    }

    async fn check(&mut self, op: &str) {
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            self.shell.now(),
            self.now,
            "{op}: only the test moves the clock"
        );
        let ends_at = self.ends_at();
        if let Some(wait) = self.wait.take_if(|w| w.is_finished()) {
            let ended = wait.await.expect("due does not panic");
            self.assert_end(op, "the waiting due", true, ends_at);
            assert_eq!(ended, self.now, "{op}: the wait ends at its time");
        } else if self.wait.is_some() {
            self.assert_end(op, "the waiting due", false, ends_at);
        }
        let ended = tokio::select! {
            biased;
            () = self.shell.due(self.also) => true,
            () = std::future::ready(()) => false,
        };
        self.assert_end(op, "a new due", ended, ends_at);
    }

    fn assert_end(&self, op: &str, which: &str, ended: bool, ends_at: Option<Duration>) {
        let at = self.now;
        if !self.queued.is_empty() {
            assert!(
                ended,
                "{op}: {which} completes at once for a queued effect, at {at:?}"
            );
        } else if ends_at.is_some_and(|end| end <= at) {
            assert!(
                ended,
                "{op}: {which} completes at min(due, also) {ends_at:?}, at {at:?}"
            );
        } else {
            assert!(
                !ended,
                "{op}: {which} never completes before min(due, also) {ends_at:?}, at {at:?}"
            );
        }
    }

    async fn start_wait(&mut self, also: Also) {
        self.also = match also {
            Also::None => None,
            Also::Passed(by) => Some(self.now.saturating_sub(by)),
            Also::Later(by) => Some(self.now + by),
        };
        if !self.queued.is_empty() {
            self.tally.bump(ALREADY_QUEUED);
        } else if self.also.is_some_and(|also| also <= self.now) {
            self.tally.bump(ALSO_PASSED);
        } else if self.net_due().is_some_and(|due| due <= self.now) {
            self.tally.bump(DUE_PASSED);
        }
        let (shell, also) = (self.shell.clone(), self.also);
        self.wait = Some(tokio::spawn(async move {
            shell.due(also).await;
            shell.now()
        }));
        self.check("the start of the wait").await;
    }

    async fn move_to(&mut self, at: Duration) {
        tokio::time::advance(at - self.now).await;
        self.now = at;
    }

    async fn advance(&mut self, by: Duration) {
        let target = self.now + by;
        while self.wait.is_some()
            && let Some(end) = self.ends_at().filter(|end| *end <= target)
        {
            match (self.net_due(), self.also) {
                (Some(due), Some(also)) if also < due => self.tally.bump(ALSO_ENDS),
                (None, Some(_)) => self.tally.bump(ALSO_ENDS),
                (Some(_), Some(_)) => {
                    self.tally.bump(ALSO_LATER);
                    self.tally.bump(NET_ENDS);
                }
                _ => self.tally.bump(NET_ENDS),
            }
            self.move_to(end - NS).await;
            self.check("1 ns before the end").await;
            self.move_to(end).await;
            self.check("the end of the wait").await;
        }
        self.move_to(target).await;
        self.check("advance").await;
    }

    async fn step(&mut self) {
        let sut = self
            .call(|shell| shell.step())
            .await
            .expect("the net quiesces");
        let model = self.model.step(self.now).expect("the model quiesces");
        self.took("step", model);
        let requests = std::mem::take(&mut self.queued);
        assert_eq!(sut, requests, "step hands out the queued effects");
        self.running.extend(requests);
    }

    async fn write(&mut self, place: &'static str, subject: &'static str, value: Content) {
        let model = self
            .model
            .write(place, subject, value.clone(), self.now)
            .expect("the model quiesces");
        self.call(move |shell| shell.write(place, subject, value))
            .await;
        self.took("write", model.into());
    }

    async fn apply_write(
        &mut self,
        place: &'static str,
        subject: &'static str,
        value: Content,
    ) -> usize {
        let model = self
            .model
            .write(place, subject, value.clone(), self.now)
            .expect("the model quiesces");
        self.call(move |shell| {
            shell.apply(|exec, now| exec.write(place, subject, value, now).map(Stepped::from))
        })
        .await
        .expect("the net quiesces");
        self.took("apply", model.into())
    }

    async fn settle_probe(&mut self, subject: &'static str, n: i64) -> usize {
        let model = self
            .model
            .write("Note", subject, number(n), self.now)
            .expect("the model quiesces");
        let probes = Arc::clone(&self.probes);
        self.call(move |shell| {
            shell.apply(|exec, now| {
                let mut probes = probes.lock().unwrap();
                probes.due(Duration::MAX);
                let line = serde_json::json!({"id": subject, "n": n}).to_string();
                probes.settle(exec, PROBE, ProbeOutcome::Output(line), now)
            })
        })
        .await
        .expect("the net quiesces");
        self.took("the settle of a probe", model.into())
    }

    async fn fire(&mut self, subject: &'static str) {
        self.fires += 1;
        let id = CallerId::new(&format!("op-{}", self.fires));
        let model = self.model.fire(
            "Ship",
            subject,
            OccurrenceId::from(id.clone()),
            Content::new(),
            self.now,
        );
        let sut = self
            .call(move |shell| shell.fire("Ship", subject, id))
            .await;
        let model: Result<Accepted, _> = model.map(|q| {
            let value = q.value.clone();
            self.took("fire", q.into());
            value
        });
        assert_eq!(sut, model, "the answer of fire");
    }

    async fn complete(&mut self, which: usize, end: End) {
        if self.running.is_empty() {
            return;
        }
        let request = self.running.remove(which % self.running.len());
        let result = match end {
            End::Failed => EffectResult::Failed(Cause::retryable("refused")),
            End::Unknown => EffectResult::Unknown(Cause::definite("reset")),
            End::Done if &*request.transition == "Make" => {
                EffectResult::Done(vec![Output::new("Made", &request.subject, content(&[]))])
            }
            End::Done => EffectResult::Done(vec![]),
        };
        let model = self
            .model
            .complete(request.attempt, result.clone(), self.now);
        let sut = self
            .call(move |shell| shell.complete(&request, result))
            .await;
        let model = model.map(|q| {
            self.took("complete", q.into());
        });
        assert_eq!(sut, model, "the answer of complete");
    }

    async fn turn(&mut self, turn: Turn) {
        if let Some(wait) = self.wait.take_if(|_| turn.drop_wait) {
            wait.abort();
            self.tally.bump(DROPPED);
        }
        if self.wait.is_none() {
            self.start_wait(turn.also).await;
        }
        let waits = self.wait.is_some();
        let due = self.net_due();
        let (kind, queues) = match turn.call {
            Call::Want(s, n) => {
                self.write("Want", SUBJECTS[s], number(n)).await;
                (WRITE, Some(WRITE_QUEUES))
            }
            Call::Order(s) => {
                self.write("Order", SUBJECTS[s], content(&[])).await;
                (WRITE, Some(WRITE_QUEUES))
            }
            Call::ApplyWant(s, n) => {
                self.apply_write("Want", SUBJECTS[s], number(n)).await;
                (APPLY, Some(APPLY_QUEUES))
            }
            Call::ApplyNote(s, n) => {
                if self.apply_write("Note", SUBJECTS[s], number(n)).await > 0 {
                    self.tally.bump(APPLY_SETTLES);
                }
                (APPLY, Some(APPLY_QUEUES))
            }
            Call::SettleProbe(s, n) => {
                if self.settle_probe(SUBJECTS[s], n).await > 0 {
                    self.tally.bump(PROBE_SETTLES);
                }
                (APPLY, Some(APPLY_QUEUES))
            }
            Call::Fire(s) => {
                self.fire(SUBJECTS[s]).await;
                (FIRE, Some(FIRE_QUEUES))
            }
            Call::Complete(which, end) => {
                if self.running.is_empty() {
                    return;
                }
                self.complete(which, end).await;
                (COMPLETE, Some(COMPLETE_QUEUES))
            }
            Call::Step => {
                self.step().await;
                (STEP, None)
            }
            Call::Advance(by) => return self.advance(by).await,
        };
        if waits {
            self.tally.bump(kind);
            if let Some(draw) = queues.filter(|_| !self.queued.is_empty()) {
                self.tally.bump(draw);
            } else {
                match (due, self.net_due()) {
                    (Some(old), Some(new)) if new < old => self.tally.bump(EARLIER_DUE),
                    (None, Some(_)) => self.tally.bump(EARLIER_DUE),
                    (Some(old), Some(new)) if new > old => self.tally.bump(LATER_DUE),
                    (Some(_), None) => self.tally.bump(LATER_DUE),
                    _ => {}
                }
            }
        }
        self.check(&format!("{:?}", turn.call)).await;
    }
}

fn number(n: i64) -> Content {
    content(&[("n", Value::Integer(n))])
}

fn run(tally: &Tally, turns: Vec<Turn>) {
    let traced = Traced::default();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("the runtime starts");
    tracing::subscriber::with_default(traced.clone(), || {
        runtime.block_on(async {
            let mut rig = Rig::new(tally, traced).await;
            for turn in turns {
                rig.turn(turn).await;
            }
        })
    });
}

fn turns() -> impl Strategy<Value = Turn> {
    let quarters = |from: u64, to: u64| (from..to).prop_map(|n| Duration::from_millis(250 * n));
    let subject = || 0..SUBJECTS.len();
    let also = prop_oneof![
        4 => Just(Also::None),
        1 => quarters(0, 8).prop_map(Also::Passed),
        3 => quarters(1, 40).prop_map(Also::Later),
    ];
    let end = prop_oneof![
        3 => Just(End::Done),
        2 => Just(End::Failed),
        1 => Just(End::Unknown),
    ];
    let call = prop_oneof![
        2 => (subject(), 0i64..4).prop_map(|(s, n)| Call::Want(s, n)),
        1 => subject().prop_map(Call::Order),
        1 => (subject(), 0i64..4).prop_map(|(s, n)| Call::ApplyWant(s, n)),
        1 => (subject(), 0i64..4).prop_map(|(s, n)| Call::ApplyNote(s, n)),
        1 => (subject(), 0i64..4).prop_map(|(s, n)| Call::SettleProbe(s, n)),
        2 => subject().prop_map(Call::Fire),
        4 => (0usize..8, end).prop_map(|(which, end)| Call::Complete(which, end)),
        6 => Just(Call::Step),
        4 => quarters(1, 24).prop_map(Call::Advance),
    ];
    (also, prop::bool::weighted(0.2), call).prop_map(|(also, drop_wait, call)| Turn {
        also,
        drop_wait,
        call,
    })
}

/// The turns of one wait without `also` across `calls`.
fn waiting(calls: &[Call]) -> Vec<Turn> {
    calls
        .iter()
        .map(|call| Turn {
            also: Also::None,
            drop_wait: false,
            call: *call,
        })
        .collect()
}

#[test]
fn due_completes_when_the_owner_has_work() {
    let tally = Tally::default();
    // A completion queues the next effect while the owner waits.
    run(
        &tally,
        waiting(&[Call::Want(0, 1), Call::Step, Call::Complete(0, End::Done)]),
    );
    // The retry pause ends before the abandon timer that the owner waits for.
    run(
        &tally,
        waiting(&[
            Call::Want(0, 1),
            Call::Step,
            Call::Advance(Duration::from_millis(250)),
            Call::Complete(0, End::Failed),
            Call::Advance(Duration::from_secs(3)),
        ]),
    );
    // The result takes away the only timer that the owner waits for.
    run(
        &tally,
        waiting(&[
            Call::Order(0),
            Call::Fire(0),
            Call::Step,
            Call::Complete(0, End::Done),
            Call::Advance(Duration::from_secs(6)),
        ]),
    );
    TestRunner::new(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&prop::collection::vec(turns(), 1..40), |turns| {
        run(&tally, turns);
        Ok(())
    })
    .unwrap_or_else(|e| panic!("{e}"));
    tally.assert_drawn(DRAWS);
}
