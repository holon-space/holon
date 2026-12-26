//! Shared driver of the executor PBTs: it plays the effect runner and the
//! clock, runs every operation on the executor and on the reference model,
//! and fails on the first divergence. It picks the naive twin named by
//! `HOLON_NET_TWIN`.

#![allow(dead_code)]

pub mod model;
pub mod names;

pub mod tally;
pub mod twin_names;
pub mod values;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::fmt::Debug;
use std::time::Duration;

use holon_api::Value;
use holon_net::exec::Accepted;
use holon_net::exec::AskMeta;
use holon_net::exec::AskMetas;
use holon_net::exec::Asks;
use holon_net::exec::AttemptId;
use holon_net::exec::Body;
use holon_net::exec::CallerId;
use holon_net::exec::Capacity;
use holon_net::exec::Class;
use holon_net::exec::Completion;
use holon_net::exec::Condition;
use holon_net::exec::Content;
use holon_net::exec::DeriveError;
use holon_net::exec::EffectRequest;
use holon_net::exec::EffectResult;
use holon_net::exec::ExecError;
use holon_net::exec::Executor;
use holon_net::exec::FireError;
use holon_net::exec::Holder;
use holon_net::exec::LoadError;
use holon_net::exec::NetDef;
use holon_net::exec::OUTCOME_UNKNOWN;
use holon_net::exec::OccurrenceId;
use holon_net::exec::Output;
use holon_net::exec::Payload;
use holon_net::exec::Place;
use holon_net::exec::Quiesced;
use holon_net::exec::Reader;
use holon_net::exec::Receiver;
use holon_net::exec::Resolution;
use holon_net::exec::Retry;
use holon_net::exec::Settled;
use holon_net::exec::Stepped;
use holon_net::exec::Subject;
use holon_net::exec::TransitionDef;
use holon_net::exec::Trigger;
use holon_net::exec::UndoError;
use holon_net::exec::Undone;
use holon_net::exec::UnknownOccurrence;
use holon_net::exec::WhyNot;
use holon_net::exec::ask_places;
use holon_transition_contract::AnswerCall;
use holon_transition_contract::AnswerId;
use holon_transition_contract::AskRow;
use holon_transition_contract::UftError;
use model::Head;
use model::Model;

/// The marking as a guard, a binding or a derived place reads it: the
/// executor's [`Reader`] or the model's.
pub trait Reads {
    fn field(&mut self, place: &str, subject: &str, field: &str) -> Option<Value>;
    fn present(&mut self, place: &str, subject: &str) -> bool;
    /// The cause in the header of a port token.
    fn cause(&mut self, place: &str, subject: &str) -> Option<String>;
    /// The output of a candidate token.
    fn candidate_output(&mut self, place: &str, subject: &str) -> Option<Content>;
    /// `f` on the committed view, as an ask's situation reads it.
    fn committed_view(
        &mut self,
        f: &mut dyn FnMut(&mut dyn Reads) -> Option<Content>,
    ) -> Option<Content>;

    /// A field as a string; `None` when absent or not a string.
    fn text(&mut self, place: &str, subject: &str, field: &str) -> Option<String> {
        match self.field(place, subject, field)? {
            Value::String(s) => Some(s),
            _ => None,
        }
    }
}

impl Reads for Reader<'_> {
    fn field(&mut self, place: &str, subject: &str, field: &str) -> Option<Value> {
        Reader::field(self, place, subject, field)
    }

    fn present(&mut self, place: &str, subject: &str) -> bool {
        Reader::present(self, place, subject)
    }

    fn cause(&mut self, place: &str, subject: &str) -> Option<String> {
        Reader::cause(self, place, subject).map(|c| c.text)
    }

    fn candidate_output(&mut self, place: &str, subject: &str) -> Option<Content> {
        Reader::candidate_output(self, place, subject)
    }

    fn committed_view(
        &mut self,
        f: &mut dyn FnMut(&mut dyn Reads) -> Option<Content>,
    ) -> Option<Content> {
        self.committed(|r| f(r))
    }
}

/// One binding, compiled once against the executor's reader and once against
/// the model's. Build it with [`bind!`].
#[derive(Clone)]
pub struct Bind {
    pub sut: holon_net::exec::Read,
    pub model: model::Read,
}

/// `bind!(|r, s| expr)` or `bind!(path)`: `r` is a `&mut dyn Reads`, `s` a
/// `&Subject`.
macro_rules! bind {
    (|$r:ident, $s:ident| $body:expr) => {
        crate::exec_support::Bind {
            sut: ::std::sync::Arc::new(
                |$r: &mut ::holon_net::exec::Reader<'_>,
                 $s: &::holon_net::exec::Subject|
                 -> Option<::holon_net::exec::Content> {
                    let $r: &mut dyn crate::exec_support::Reads = $r;
                    $body
                },
            ),
            model: |$r: &mut crate::exec_support::model::Reader<'_>,
                    $s: &::holon_net::exec::Subject|
             -> Option<::holon_net::exec::Content> {
                let $r: &mut dyn crate::exec_support::Reads = $r;
                $body
            },
        }
    };
    ($f:path) => {
        bind!(|r, s| $f(r, s))
    };
}
#[allow(unused_imports)]
pub(crate) use bind;

#[derive(Clone)]
pub enum PlaceSpec {
    Stored {
        class: Class,
        candidate: Option<&'static str>,
        capacity: Capacity,
    },
    Derived(Bind),
}

/// A runtime net as the tests write it: it builds the executor's [`NetDef`]
/// and the model reads it directly.
#[derive(Clone, Default)]
pub struct Spec {
    pub places: BTreeMap<&'static str, PlaceSpec>,
    pub transitions: Vec<Transition>,
    /// The ask side table: [`Asks::asks`] reads it.
    pub asks: AskMetas,
}

impl Spec {
    pub fn place(mut self, name: &'static str, class: Class) -> Self {
        self.places.insert(
            name,
            PlaceSpec::Stored {
                class,
                candidate: None,
                capacity: Capacity::Single,
            },
        );
        self
    }

    /// A single-token place whose fact put replaces the held token
    /// (322/E3.b).
    pub fn register(mut self, name: &'static str, class: Class) -> Self {
        self.places.insert(
            name,
            PlaceSpec::Stored {
                class,
                candidate: None,
                capacity: Capacity::Register,
            },
        );
        self
    }

    /// A place whose row holds a FIFO of tokens (REV2-cand.c).
    pub fn fifo(mut self, name: &'static str, class: Class) -> Self {
        self.places.insert(
            name,
            PlaceSpec::Stored {
                class,
                candidate: None,
                capacity: Capacity::Fifo,
            },
        );
        self
    }

    pub fn place_with_candidate(mut self, name: &'static str, candidate: &'static str) -> Self {
        self.places.insert(
            name,
            PlaceSpec::Stored {
                class: Class::Process,
                candidate: Some(candidate),
                capacity: Capacity::Single,
            },
        );
        self
    }

    pub fn derived(mut self, name: &'static str, derive: Bind) -> Self {
        self.places.insert(name, PlaceSpec::Derived(derive));
        self
    }

    pub fn transition(mut self, t: Transition) -> Self {
        self.transitions.push(t);
        self
    }

    pub fn ask(mut self, work: &str, meta: AskMeta) -> Self {
        self.asks.insert(work.to_string(), meta);
        self
    }

    pub fn netdef(&self) -> NetDef {
        let net =
            self.places
                .iter()
                .fold(holon_net::exec::new_net(), |net, (name, def)| match def {
                    PlaceSpec::Stored {
                        class,
                        candidate: None,
                        capacity: Capacity::Single,
                    } => net.place(name, *class),
                    PlaceSpec::Stored {
                        class,
                        candidate: None,
                        capacity: Capacity::Register,
                    } => net.register(name, *class),
                    PlaceSpec::Stored {
                        class,
                        candidate: None,
                        capacity: Capacity::Fifo,
                    } => net.fifo(name, *class),
                    PlaceSpec::Stored {
                        class,
                        candidate: Some(c),
                        ..
                    } => {
                        assert_eq!(*class, Class::Process, "a candidate on a {class:?} place");
                        net.place_with_candidate(name, c)
                    }
                    PlaceSpec::Derived(b) => net.derived(name, b.sut.clone()),
                });
        let net = self
            .asks
            .iter()
            .fold(net, |net, (work, _)| net.ask(work, ask_places(work)));
        self.transitions.iter().fold(net, |net, t| {
            let mut def =
                TransitionDef::new(&t.name, t.trigger, t.bind.sut.clone(), t.body.clone())
                    .priority(t.priority);
            for p in &t.consumes {
                def = def.consumes(p);
            }
            for p in &t.reads {
                def = def.reads(p);
            }
            for p in &t.inhibits {
                def = def.inhibits(p);
            }
            for p in &t.facts {
                def = def.fact(p);
            }
            if let Some(p) = &t.on_failure {
                def = def.on_failure(p);
            }
            if let Some(p) = &t.on_timeout {
                def = def.on_timeout(p);
            }
            if let Some(r) = t.retry {
                def = def.retry(r.backoff, r.max_attempts);
            }
            if let Some(d) = t.run_timer {
                def = def.run_timer(d);
            }
            if let Some(d) = t.abandon {
                def = def.abandon(d);
            }
            net.transition(def)
        })
    }
}

#[derive(Clone)]
pub struct Transition {
    pub name: String,
    pub trigger: Trigger,
    /// Higher fires first among the enabled auto transitions.
    pub priority: i32,
    pub consumes: Vec<String>,
    pub reads: Vec<String>,
    pub inhibits: Vec<String>,
    pub bind: Bind,
    pub body: Body,
    pub facts: Vec<String>,
    pub on_failure: Option<String>,
    pub on_timeout: Option<String>,
    pub retry: Option<Retry>,
    pub run_timer: Option<Duration>,
    pub abandon: Option<Duration>,
}

impl Transition {
    pub fn new(name: &str, trigger: Trigger, bind: Bind, body: Body) -> Self {
        Self {
            name: name.to_string(),
            trigger,
            priority: 0,
            consumes: Vec::new(),
            reads: Vec::new(),
            inhibits: Vec::new(),
            bind,
            body,
            facts: Vec::new(),
            on_failure: None,
            on_timeout: None,
            retry: None,
            run_timer: None,
            abandon: None,
        }
    }

    pub fn priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }

    pub fn consumes(mut self, place: &str) -> Self {
        self.consumes.push(place.to_string());
        self
    }

    pub fn reads(mut self, place: &str) -> Self {
        self.reads.push(place.to_string());
        self
    }

    pub fn inhibits(mut self, place: &str) -> Self {
        self.inhibits.push(place.to_string());
        self
    }

    pub fn fact(mut self, place: &str) -> Self {
        self.facts.push(place.to_string());
        self
    }

    pub fn on_failure(mut self, place: &str) -> Self {
        self.on_failure = Some(place.to_string());
        self
    }

    pub fn on_timeout(mut self, place: &str) -> Self {
        self.on_timeout = Some(place.to_string());
        self
    }

    pub fn retry(mut self, backoff: Duration, max_attempts: u32) -> Self {
        self.retry = Some(Retry {
            backoff,
            max_attempts,
        });
        self
    }

    pub fn run_timer(mut self, after: Duration) -> Self {
        self.run_timer = Some(after);
        self
    }

    pub fn abandon(mut self, after: Duration) -> Self {
        self.abandon = Some(after);
        self
    }
}

/// The twin under test, or `None` for the real executor. `inhibitor-net` is a
/// net variant, not an executor twin.
pub fn twin_name() -> Option<String> {
    std::env::var("HOLON_NET_TWIN").ok()
}

pub fn executor(net: NetDef) -> Checked {
    load(net).expect("the test net loads")
}

/// `net` loaded on the twin under test; `Err` is the load's refusal.
pub fn load(net: NetDef) -> Result<Checked, LoadError> {
    let exec = Executor::new(net)?;
    Ok(Checked::from(match twin_name().as_deref() {
        None | Some("inhibitor-net") => exec,
        Some(name) => with_twin(exec, name),
    }))
}

/// An executor that panics on a break of the Level-dead law or the Crash law
/// after every call, so a PBT shrinks to a minimal net. Reads go through
/// `Deref`; there is no `DerefMut`, so no change skips the checks.
///
/// Crash law: a second executor on the same net drops its caches before
/// every call and between the take and the body of every auto firing, and
/// must answer and look the same. Its bodies run too, so a
/// body with a side effect runs twice per firing.
pub struct Checked {
    exec: Executor,
    crashed: Option<Executor>,
    /// Every terminal outcome the executor handed out.
    handed: BTreeMap<OccurrenceId, Settled>,
}

/// The outcomes one call hands out.
pub type Handed = Vec<(OccurrenceId, Settled)>;

/// A call answer that hands out settled outcomes.
trait HandsOut {
    fn settled(&self) -> &[(OccurrenceId, Settled)];
}

impl<T> HandsOut for Quiesced<T> {
    fn settled(&self) -> &[(OccurrenceId, Settled)] {
        &self.settled
    }
}

impl HandsOut for Stepped {
    fn settled(&self) -> &[(OccurrenceId, Settled)] {
        &self.settled
    }
}

impl From<Executor> for Checked {
    /// `exec` is on its initial marking: the crashed twin starts there.
    fn from(exec: Executor) -> Self {
        let mut crashed = exec.fresh();
        crashed.crash_after_each_take();
        assert_same("load", &observable(&exec), &observable(&crashed));
        Self {
            exec,
            crashed: Some(crashed),
            handed: BTreeMap::new(),
        }
    }
}

/// What bodies logged during one [`Checked`] call: the live executor's
/// entries, then the same entries again from the crashed one.
pub fn live_half<T: Clone + Debug + PartialEq>(log: &[T]) -> Vec<T> {
    let (live, crashed) = log.split_at(log.len() / 2);
    assert_eq!(live, crashed, "the crashed executor's bodies ran otherwise");
    live.to_vec()
}

impl std::ops::Deref for Checked {
    type Target = Executor;

    fn deref(&self) -> &Executor {
        &self.exec
    }
}

/// What a caller sees of an executor besides call answers.
fn observable(e: &Executor) -> impl Debug + PartialEq + '_ {
    (
        e.tokens(),
        e.marks().collect::<Vec<_>>(),
        e.occurrences().collect::<Vec<_>>(),
        e.in_flight().collect::<Vec<_>>(),
        e.retrying().collect::<Vec<_>>(),
        e.conditions(),
        e.held(),
    )
}

/// The lines of a pretty debug text, a one-line field in parens (a place or
/// subject key) joined onto its opening line.
fn lines(text: &str) -> Vec<String> {
    let ls: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < ls.len() {
        if ls[i].ends_with('(') && ls.get(i + 2).is_some_and(|l| l.trim().starts_with(')')) {
            let field = ls[i + 1].trim().trim_end_matches(',');
            out.push(format!("{}{field}{}", ls[i], ls[i + 2].trim()));
            i += 3;
        } else {
            out.push(ls[i].to_string());
            i += 1;
        }
    }
    out
}

/// Panics with the first line where the pretty debug texts differ and the
/// enclosing lines that name where it sits.
fn assert_same<T: Debug + PartialEq>(op: &str, live: &T, crashed: &T) {
    if live == crashed {
        return;
    }
    let (a, b) = (
        lines(&format!("{live:#?}")),
        lines(&format!("{crashed:#?}")),
    );
    let i = (0..a.len().max(b.len()))
        .find(|&i| a.get(i) != b.get(i))
        .expect("unequal values print unequal");
    let indent = |l: &str| l.len() - l.trim_start().len();
    let mut path = Vec::new();
    let mut depth = a.get(i).or(b.get(i)).map_or(0, |l| indent(l));
    for l in a[..i.min(a.len())].iter().map(String::as_str).rev() {
        if indent(l) < depth {
            depth = indent(l);
            path.push(l.trim());
        }
    }
    path.reverse();
    panic!(
        "crash law broken after {op}: at {}\n  live:    {:?}\n  crashed: {:?}",
        if path.is_empty() {
            "the top".to_string()
        } else {
            path.join(" > ")
        },
        a.get(i),
        b.get(i),
    );
}

impl Checked {
    /// Panics with the first auto pair still enabled at quiescence.
    pub fn assert_level_dead(&self, op: &str) {
        if let Some(v) = self.exec.level_violations().first() {
            panic!("level-dead law broken after {op}: {v}");
        }
    }

    /// The outcome of `occurrence`: the kept one, or the one handed out if
    /// the executor no longer keeps it.
    pub fn outcome(&self, occurrence: &OccurrenceId) -> Result<Option<Settled>, UnknownOccurrence> {
        match self.exec.settled(occurrence) {
            Err(UnknownOccurrence::Dropped(id)) => match self.handed.get(&id) {
                Some(settled) => Ok(Some(settled.clone())),
                None => Err(UnknownOccurrence::Dropped(id)),
            },
            kept => kept,
        }
    }

    /// The outcome of every occurrence of the run, kept or handed out.
    pub fn outcomes(&self) -> BTreeMap<OccurrenceId, Option<Settled>> {
        let handed = self
            .handed
            .iter()
            .map(|(o, s)| (o.clone(), Some(s.clone())));
        let kept = self
            .exec
            .occurrences()
            .map(|(o, s)| (o.clone(), s.cloned()));
        handed.chain(kept).collect()
    }

    /// The executor with no check, for a test that counts the bind calls of
    /// one operation: the checks run every bind again. Its changes reach
    /// only this executor, so the crash check ends here, and what it hands
    /// out is not recorded.
    pub fn unchecked(&mut self) -> &mut Executor {
        self.crashed = None;
        &mut self.exec
    }

    fn run<T: Debug + PartialEq + HandsOut, E: Debug + PartialEq>(
        &mut self,
        op: &str,
        call: impl Fn(&mut Executor) -> Result<T, E>,
    ) -> Result<T, E> {
        let r = call(&mut self.exec);
        if let Some(crashed) = &mut self.crashed {
            crashed.crash();
            let c = call(crashed);
            assert_same(op, &r, &c);
            assert_same(op, &observable(&self.exec), &observable(crashed));
        }
        if let Ok(answer) = &r {
            self.assert_level_dead(op);
            for (id, settled) in answer.settled() {
                let before = self.handed.insert(id.clone(), settled.clone());
                assert_eq!(before, None, "{id} is handed out a second time by {op}");
            }
        }
        r
    }

    pub fn write(
        &mut self,
        place: &str,
        subject: &str,
        content: Content,
        now: Duration,
    ) -> Result<Quiesced<()>, ExecError> {
        self.run(&format!("write {place}/{subject} at {now:?}"), |e| {
            e.write(place, subject, content.clone(), now)
        })
    }

    pub fn retract(
        &mut self,
        place: &str,
        subject: &str,
        now: Duration,
    ) -> Result<Quiesced<()>, ExecError> {
        self.run(&format!("retract {place}/{subject} at {now:?}"), |e| {
            e.retract(place, subject, now)
        })
    }

    pub fn step(&mut self, now: Duration) -> Result<Stepped, ExecError> {
        self.run(&format!("step at {now:?}"), |e| e.step(now))
    }

    pub fn fire(
        &mut self,
        transition: &str,
        subject: &str,
        occurrence: CallerId,
        value: Content,
        now: Duration,
    ) -> Result<Quiesced<Accepted>, FireError> {
        let op = format!("fire {transition}/{subject} as {occurrence} at {now:?}");
        self.run(&op, |e| {
            e.fire(transition, subject, occurrence.clone(), value.clone(), now)
        })
    }

    pub fn complete(
        &mut self,
        attempt: AttemptId,
        result: EffectResult,
        now: Duration,
    ) -> Result<Quiesced<Completion>, ExecError> {
        let op = format!("complete {attempt:?} with {result:?} at {now:?}");
        self.run(&op, |e| e.complete(attempt, result.clone(), now))
    }

    pub fn resolve(
        &mut self,
        occurrence: &OccurrenceId,
        resolution: Resolution,
        now: Duration,
    ) -> Result<Quiesced<()>, ExecError> {
        self.run(&format!("resolve {occurrence} at {now:?}"), |e| {
            e.resolve(occurrence, resolution.clone(), now)
        })
    }

    pub fn answer(
        &mut self,
        call: AnswerCall,
        now: Duration,
    ) -> Result<Quiesced<AnswerId>, UftError> {
        self.run(&format!("answer {call:?} at {now:?}"), |e| {
            e.answer(call.clone(), now)
        })
    }

    pub fn undo(
        &mut self,
        answer: &OccurrenceId,
        now: Duration,
    ) -> Result<Quiesced<Undone>, UndoError> {
        self.run(&format!("undo {answer} at {now:?}"), |e| {
            e.undo(answer, now)
        })
    }
}

#[cfg(feature = "naive-twins")]
fn with_twin(exec: Executor, name: &str) -> Executor {
    let twin = twin_names::executor_twin(name)
        .unwrap_or_else(|| panic!("HOLON_NET_TWIN={name} names no twin"));
    exec.with_twin(twin)
}

#[cfg(not(feature = "naive-twins"))]
fn with_twin(_: Executor, name: &str) -> Executor {
    panic!("HOLON_NET_TWIN={name} needs --features naive-twins")
}

/// Where [`Driver::step_at_due`] steps, relative to `next_due`.
#[derive(Clone, Copy, Debug)]
pub enum AtDue {
    Exact,
    /// One nanosecond before; with no due time, an hour later.
    Before,
    After(Duration),
}

const NO_DUE_HORIZON: Duration = Duration::from_secs(3600);

/// Runs every operation on the executor and on the reference model, and
/// compares their answers and their full observable state after each one.
pub struct Driver {
    exec: Checked,
    model: Model,
    spec: Spec,
    /// False for [`Driver::unchecked`]: no comparison with the model.
    compare: bool,
    pub now: Duration,
    /// Effect requests returned and not yet completed, oldest first.
    pub pending: VecDeque<EffectRequest>,
    /// Every effect request ever returned.
    pub requests: Vec<EffectRequest>,
    /// The last call that ran rounds ran out of them.
    ran_out: bool,
}

/// The call answer without its handed-out outcomes, and those outcomes.
fn split_settled<T, E>(r: Result<Quiesced<T>, E>) -> (Result<Quiesced<T>, E>, Handed) {
    match r {
        Ok(mut q) => {
            let settled = std::mem::take(&mut q.settled);
            (Ok(q), settled)
        }
        Err(e) => (Err(e), Vec::new()),
    }
}

fn split_stepped(r: Result<Stepped, ExecError>) -> (Result<Vec<EffectRequest>, ExecError>, Handed) {
    match r {
        Ok(s) => (Ok(s.requests), s.settled),
        Err(e) => (Err(e), Vec::new()),
    }
}

fn diverge<T: Debug>(op: &str, what: &str, sut: T, model: T) -> ! {
    panic!("model divergence after {op}: {what}\n  SUT:   {sut:?}\n  model: {model:?}")
}

fn agree<T: Debug + PartialEq>(op: &str, what: &str, sut: T, model: T) -> T {
    if sut != model {
        diverge(op, what, sut, model);
    }
    sut
}

impl Driver {
    pub fn new(spec: Spec) -> Self {
        Self::build(spec, true)
    }

    /// A driver that compares nothing with the model, for a test whose own
    /// check must be the one that fails.
    pub fn unchecked(spec: Spec) -> Self {
        Self::build(spec, false)
    }

    fn build(spec: Spec, compare: bool) -> Self {
        let mut d = Self {
            exec: executor(spec.netdef()),
            model: Model::new(spec.clone()),
            spec,
            compare,
            now: Duration::ZERO,
            pending: VecDeque::new(),
            requests: Vec::new(),
            ran_out: false,
        };
        d.step().expect("the initial marking quiesces");
        d
    }

    /// The executor, read-only: every change goes through the driver.
    pub fn exec(&self) -> &Checked {
        &self.exec
    }

    /// The reference model: it keeps the full history.
    pub fn model(&self) -> &Model {
        &self.model
    }

    pub fn asks(&self) -> Result<Vec<AskRow>, DeriveError> {
        self.exec.asks(&self.spec.asks)
    }

    /// Compares the answers of one external call, then queues the effect
    /// requests it returned.
    fn quiesced<T: Debug + PartialEq, E: Debug + PartialEq>(
        &mut self,
        op: &str,
        sut: Result<Quiesced<T>, E>,
        model: Result<Quiesced<T>, E>,
    ) -> Result<T, E> {
        let (sut, sut_settled) = split_settled(sut);
        let (model, model_settled) = split_settled(model);
        self.note_rounds(&sut);
        self.hand_out(op, sut_settled, model_settled);
        let r = if self.compare {
            self.properties(op);
            let r = agree(op, "answer", sut, model);
            self.check(op);
            r
        } else {
            sut
        };
        r.map(|q| {
            self.requests.extend(q.requests.iter().cloned());
            self.pending.extend(q.requests);
            q.value
        })
    }

    /// A refused call runs no round, so it leaves the answer as it is.
    fn note_rounds<T, E: Debug>(&mut self, answer: &Result<T, E>) {
        match answer {
            Ok(_) => self.ran_out = false,
            Err(e) if format!("{e:?}").starts_with("NoQuiescence") => {
                self.ran_out = true;
                assert_eq!(
                    self.exec.next_due(),
                    Some(self.now),
                    "next_due after a call that ran out of rounds"
                );
            }
            Err(_) => {}
        }
    }

    /// The two sides hand out the same outcomes in one call, in any order.
    fn hand_out(&self, op: &str, sut: Handed, model: Handed) {
        if self.compare {
            let sorted = |mut v: Handed| {
                v.sort_by(|a, b| a.0.cmp(&b.0));
                v
            };
            agree(
                op,
                "settled outcomes handed out",
                sorted(sut),
                sorted(model),
            );
        }
    }

    /// An outside commit.
    pub fn write(&mut self, place: &str, subject: &str, content: Content) -> Result<(), ExecError> {
        let op = format!("write {place}/{subject} {content:?}");
        let sut = self.exec.write(place, subject, content.clone(), self.now);
        let model = self.model.write(place, subject, content, self.now);
        self.quiesced(&op, sut, model)
    }

    /// Fires the timers due at `now`, then quiesces.
    pub fn step(&mut self) -> Result<(), ExecError> {
        let op = format!("step at {:?}", self.now);
        let (sut, sut_settled) = split_stepped(self.exec.step(self.now));
        let (model, model_settled) = split_stepped(self.model.step(self.now));
        self.note_rounds(&sut);
        self.hand_out(&op, sut_settled, model_settled);
        let new = if self.compare {
            self.properties(&op);
            let new = agree(&op, "effect requests", sut, model);
            self.check(&op);
            new
        } else {
            sut
        };
        let new = new?;
        if let Some(due) = self.exec.next_due() {
            assert!(
                due > self.now,
                "next_due {due:?} after {op} is not later than the step: a driver loops"
            );
        }
        self.requests.extend(new.iter().cloned());
        self.pending.extend(new);
        Ok(())
    }

    /// Steps at a time drawn around `next_due`, and checks it with a
    /// copy of the model stepped at the same time: before `next_due` nothing
    /// changes, at it something does. Returns the kinds of the model's timers
    /// due at the time stepped; `None` when the draw has no time to step at.
    pub fn step_at_due(&mut self, at: AtDue) -> Option<Vec<&'static str>> {
        let due = self.exec.next_due();
        let t = match (at, due) {
            (AtDue::Exact, Some(d)) => d,
            (AtDue::Before, Some(d)) => d - Duration::from_nanos(1),
            (AtDue::Before, None) => self.now + NO_DUE_HORIZON,
            (AtDue::After(by), Some(d)) => d + by,
            (AtDue::Exact | AtDue::After(_), None) => return None,
        };
        let fired = self
            .model
            .timer_dues()
            .into_iter()
            .filter(|(_, d)| *d <= t)
            .map(|(kind, _)| kind)
            .collect();
        let mut copy = self.model.clone();
        let stepped = copy.step(t).expect("the model quiesces");
        let changed = !stepped.requests.is_empty()
            || !stepped.settled.is_empty()
            || copy.snapshot() != self.model.snapshot();
        match at {
            AtDue::Before => assert!(
                !changed,
                "nothing before next_due: the model changes at {t:?}, next_due {due:?}"
            ),
            AtDue::Exact => assert!(changed, "the step at next_due {t:?} changes nothing"),
            AtDue::After(_) => {}
        }
        let before = (format!("{:?}", observable(&self.exec)), self.requests.len());
        self.now = t;
        self.step().expect("the net quiesces");
        if let AtDue::Before = at {
            assert_eq!(
                (format!("{:?}", observable(&self.exec)), self.requests.len()),
                before,
                "nothing before next_due: the executor changes at {t:?}, next_due {due:?}"
            );
        }
        Some(fired)
    }

    pub fn tick(&mut self, secs: u64) -> Result<(), ExecError> {
        self.now += Duration::from_secs(secs);
        self.step()
    }

    pub fn fire(
        &mut self,
        transition: &str,
        subject: &str,
        occurrence: CallerId,
    ) -> Result<Accepted, FireError> {
        let op = format!("fire {transition}/{subject} as {occurrence}");
        let sut = self.exec.fire(
            transition,
            subject,
            occurrence.clone(),
            Content::new(),
            self.now,
        );
        let model = self.model.fire(
            transition,
            subject,
            OccurrenceId::from(occurrence),
            Content::new(),
            self.now,
        );
        self.quiesced(&op, sut, model)
    }

    pub fn answer(&mut self, call: AnswerCall) -> Result<AnswerId, UftError> {
        let op = format!("answer {call:?}");
        let sut = self.exec.answer(call.clone(), self.now);
        let model = self.model.answer(call, self.now);
        self.quiesced(&op, sut, model)
    }

    pub fn undo(&mut self, occurrence: &OccurrenceId) -> Result<Undone, UndoError> {
        let op = format!("undo {occurrence}");
        let sut = self.exec.undo(occurrence, self.now);
        let model = self.model.undo(occurrence, self.now);
        self.quiesced(&op, sut, model)
    }

    pub fn complete(
        &mut self,
        attempt: AttemptId,
        result: EffectResult,
    ) -> Result<Completion, ExecError> {
        let op = format!("complete {attempt:?} with {result:?}");
        let sut = self.exec.complete(attempt, result.clone(), self.now);
        let model = self.model.complete(attempt, result, self.now);
        self.quiesced(&op, sut, model)
    }

    pub fn resolve(
        &mut self,
        occurrence: &OccurrenceId,
        resolution: Resolution,
    ) -> Result<(), ExecError> {
        let (op, copy) = match &resolution {
            Resolution::Verify(o) => ("Verify", Resolution::Verify(o.clone())),
            Resolution::Retry => ("Retry", Resolution::Retry),
            Resolution::Drop => ("Drop", Resolution::Drop),
        };
        let op = format!("resolve {occurrence} by {op}");
        let sut = self.exec.resolve(occurrence, resolution, self.now);
        let model = self.model.resolve(occurrence, copy, self.now);
        self.quiesced(&op, sut, model)
    }

    /// Completes the oldest pending effect with `result(request)`; no-op
    /// when none is pending.
    pub fn complete_oldest(
        &mut self,
        result: impl FnOnce(&EffectRequest) -> EffectResult,
    ) -> Result<(), ExecError> {
        let Some(req) = self.pending.pop_front() else {
            return Ok(());
        };
        let r = result(&req);
        self.complete(req.attempt, r).map(|_| ())
    }

    pub fn requests_of(&self, transition: &str) -> impl Iterator<Item = &EffectRequest> {
        self.requests
            .iter()
            .filter(move |r| &*r.transition == transition)
    }

    /// Compares the full observable state: every stored place with its
    /// versions, the Running and OutcomeUnknown places, the marks, the
    /// occurrences with their outcomes and disclosed conditions, the attempts
    /// in flight, and why each transition is not enabled for each subject.
    /// The answer properties, with their own messages: they run before the
    /// generic comparison, so a twin fails here and not as a divergence.
    fn properties(&self, op: &str) {
        for (_, _, _, occ) in self.exec.in_flight() {
            if let OccurrenceId::Work { answer, .. } = occ {
                assert!(
                    !self.model.undone().contains(answer.as_ref()),
                    "work fired again after undo: {occ} after {op}"
                );
            }
        }
        let subjects: BTreeSet<String> = self.model.slot_keys().map(|(_, s)| s).collect();
        for work in self.model.asks().keys() {
            for s in &subjects {
                let sut = self
                    .exec
                    .why_not(work, s)
                    .expect("the net holds the transition");
                let model = self.model.why_not(work, s);
                assert!(
                    !matches!(sut, Some(WhyNot::FailedOnThisInput(_)))
                        || matches!(model, Some(WhyNot::FailedOnThisInput(_))),
                    "re-answer blocked by the old mark: '{work}' for {s} after {op}: {sut:?}, model {model:?}"
                );
            }
        }
        for id in self.model.answer_ids() {
            let occ = OccurrenceId::caller(&id);
            let sut = self.exec.settled(&occ);
            let model = self.model.settled(&occ);
            assert!(
                sut != Ok(Some(Settled::Done)) || model == Ok(Some(Settled::Done)),
                "settled Done before the work ran: answer {id} after {op}: model {model:?}"
            );
        }
        assert_eq!(
            self.exec.conditions(),
            self.model.conditions(),
            "disclosed conditions after {op}"
        );
        assert!(
            self.model.dirty_commits().is_empty(),
            "P1 soundness after {op}: a commit on a view that differs from the committed front: {:?}",
            self.model.dirty_commits()
        );
        // The executor derives these conditions when a call quiesces.
        if !self.ran_out
            && let Some(fault) = self.wait_condition_faults().first()
        {
            panic!("P4 wait condition after {op}: {fault}");
        }
        for (occ, edges) in self.exec.held() {
            assert_eq!(
                self.model.stale(&occ),
                None,
                "stale after hold, after {op}: the held reader {occ} read a row a write moved"
            );
            assert_eq!(
                self.exec.settled(&occ),
                Ok(None),
                "P3 commit wait after {op}: the held reader {occ} is settled"
            );
            for (place, subject, take) in edges {
                assert!(
                    self.model.open_take(&take),
                    "P3 commit wait after {op}: {occ} waits on {place} of {subject} for {take}, \
                     which is not open"
                );
            }
        }
    }

    /// Each disclosed wait on a parked take that is no such wait now.
    pub fn wait_condition_faults(&self) -> Vec<String> {
        let mut faults = Vec::new();
        for c in self.exec.conditions() {
            let Condition::WaitsOnParkedTake {
                reader_occurrence,
                take_occurrence,
                ..
            } = c
            else {
                continue;
            };
            if !matches!(
                self.exec.settled(take_occurrence),
                Ok(Some(Settled::OutcomeUnknown(_)))
            ) {
                faults.push(format!("{c}, but the take is not parked"));
            }
            if !matches!(
                self.exec.settled(reader_occurrence),
                Ok(None | Some(Settled::OutcomeUnknown(_))) | Err(UnknownOccurrence::Never(_))
            ) {
                faults.push(format!("{c}, but the reader's wait ended"));
            }
        }
        faults
    }

    fn check(&self, op: &str) {
        self.properties(op);
        let tokens = self.exec.tokens();
        let stored: Vec<&str> = self
            .spec
            .places
            .iter()
            .filter(|(_, d)| matches!(d, PlaceSpec::Stored { .. }))
            .map(|(p, _)| *p)
            .collect();
        let mut keys: BTreeSet<(String, String)> = self.model.slot_keys().collect();
        for p in &stored {
            keys.extend(
                tokens
                    .subjects(p)
                    .into_iter()
                    .map(|s| (p.to_string(), s.to_string())),
            );
        }
        for (p, s) in &keys {
            let row = tokens
                .row(p, s)
                .map(|t| {
                    let head = Head {
                        cause: match &t.payload {
                            Payload::Failure { cause } => Some(cause.text.clone()),
                            _ => None,
                        },
                        candidate: matches!(t.payload, Payload::Candidate(_)),
                    };
                    (head, as_content(&t.payload))
                })
                .collect::<Vec<_>>();
            let sut = (tokens.version(p, s), row);
            agree(
                op,
                &format!("{p} of {s} (version, tokens oldest first)"),
                sut,
                self.model.slot(p, s),
            );
        }

        let model_running = self.model.running();
        let mut sut_running = BTreeMap::new();
        for t in &self.spec.transitions {
            let place = Place::running(&t.name);
            for s in tokens.subjects(&place) {
                let occ = match &tokens.token(&place, &s).expect("listed").payload {
                    Payload::Running { occurrence, .. } => occurrence.to_string(),
                    other => panic!("{place} of {s} holds {other:?}"),
                };
                sut_running.insert((t.name.clone(), s.to_string()), occ);
            }
        }
        agree(
            op,
            "Running places (transition, subject)",
            sut_running.keys().collect::<Vec<_>>(),
            model_running.keys().collect::<Vec<_>>(),
        );
        for (key, occ) in &sut_running {
            if !model_running[key].contains(occ) {
                diverge(
                    op,
                    &format!("the occurrence in {}.Running of {}", key.0, key.1),
                    occ.clone(),
                    format!("one of {:?}", model_running[key]),
                );
            }
        }

        let mut sut_retry = BTreeMap::new();
        for t in &self.spec.transitions {
            let place = Place::retry_pending(&t.name);
            for s in tokens.subjects(&place) {
                let due = match &tokens.token(&place, &s).expect("listed").payload {
                    Payload::RetryPending { due } => *due,
                    other => panic!("{place} of {s} holds {other:?}"),
                };
                sut_retry.insert((t.name.clone(), s.to_string()), due);
            }
        }
        agree(
            op,
            "RetryPending places (transition, subject) → due",
            sut_retry,
            self.model.retry_pending(),
        );

        let mut sut_pending = BTreeMap::new();
        for t in &self.spec.transitions {
            let place = Place::undo_pending(&t.name);
            for s in tokens.subjects(&place) {
                let Payload::UndoPending { held, .. } =
                    &tokens.token(&place, &s).expect("listed").payload
                else {
                    panic!("{place} of {s} holds no UndoPending token");
                };
                let held: BTreeSet<String> = held
                    .iter()
                    .map(|(p, subject, holder)| {
                        let holder = match holder {
                            Holder::Running(t) => t.to_string(),
                            Holder::OutcomeUnknown(o) => o.to_string(),
                        };
                        format!("{p}/{subject} held by {holder}")
                    })
                    .collect();
                sut_pending.insert((t.name.clone(), s.to_string()), held);
            }
        }
        agree(
            op,
            "UndoPending places (work, answer) → the rows the undo owes",
            sut_pending,
            self.model.undo_pending(),
        );

        let model_unknown = self.model.unknown_places();
        let mut sut_unknown_places = BTreeMap::new();
        for t in &self.spec.transitions {
            let place = Place::outcome_unknown(&t.name);
            for s in tokens.subjects(&place) {
                let occ = match &tokens.token(&place, &s).expect("listed").payload {
                    Payload::OutcomeUnknown { occurrence } => occurrence.to_string(),
                    other => panic!("{place} of {s} holds {other:?}"),
                };
                sut_unknown_places.insert((t.name.clone(), s.to_string()), occ);
            }
        }
        agree(
            op,
            "OutcomeUnknown places (transition, subject)",
            sut_unknown_places.keys().collect::<Vec<_>>(),
            model_unknown.keys().collect::<Vec<_>>(),
        );
        for (key, occ) in &sut_unknown_places {
            if !model_unknown[key].contains(occ) {
                diverge(
                    op,
                    &format!("the occurrence in {}.OutcomeUnknown of {}", key.0, key.1),
                    occ.clone(),
                    format!("one of {:?}", model_unknown[key]),
                );
            }
        }

        let sut_unknown: BTreeMap<String, (String, String, String)> = tokens
            .subjects(OUTCOME_UNKNOWN)
            .into_iter()
            .map(|s| {
                let parked = match &tokens.token(OUTCOME_UNKNOWN, &s).expect("listed").payload {
                    Payload::Parked {
                        transition,
                        subject,
                        cause,
                        ..
                    } => (
                        transition.to_string(),
                        subject.to_string(),
                        cause.text.clone(),
                    ),
                    other => panic!("{OUTCOME_UNKNOWN} of {s} holds {other:?}"),
                };
                (s.to_string(), parked)
            })
            .collect();
        agree(op, "OutcomeUnknown", sut_unknown, self.model.unknown());

        let sut_marks: BTreeMap<_, _> = self
            .exec
            .marks()
            .map(|(t, s, m)| ((t.to_string(), s.to_string()), m.cause.clone()))
            .collect();
        agree(op, "failure marks", sut_marks, self.model.marks());

        let sut_occs: Vec<_> = self
            .exec
            .occurrences()
            .map(|(o, s)| (o.clone(), s.cloned()))
            .collect();
        agree(
            op,
            "kept occurrences (closed minted ones dropped)",
            sut_occs,
            self.model.kept_occurrences(),
        );
        agree(
            op,
            "occurrences with kept attempts",
            self.exec.open_attempts().cloned().collect::<Vec<_>>(),
            self.model.kept_attempts(),
        );
        agree(op, "held readers", self.exec.held(), self.model.held());

        let sut_flight: Vec<_> = self
            .exec
            .in_flight()
            .map(|(a, t, s, o)| (a, t.to_string(), s.to_string(), o.clone()))
            .collect();
        agree(op, "attempts in flight", sut_flight, self.model.in_flight());

        for id in self.model.answer_ids() {
            let occ = OccurrenceId::caller(&id);
            agree(
                op,
                &format!("settled({occ})"),
                self.exec.settled(&occ),
                self.model.settled(&occ),
            )
            .expect("the answer occurrence is known");
            let answer = AnswerId(id.clone());
            agree(
                op,
                &format!("answer_settlement({id})"),
                self.exec.answer_settlement(&answer),
                self.model.answer_settlement(&answer),
            )
            .expect("the answer is known");
        }
        agree(
            op,
            "asks",
            self.exec.asks(&self.spec.asks).expect("the asks derive"),
            self.model.ask_rows(),
        );
        for (p, d) in &self.spec.places {
            if let PlaceSpec::Derived(_) = d {
                agree(
                    op,
                    &format!("derive_all({p})"),
                    self.exec.derive_all(p).expect("a derived place"),
                    self.model.derive_all(p),
                );
            }
        }

        let subjects: BTreeSet<&str> = keys.iter().map(|(_, s)| s.as_str()).collect();
        for t in &self.spec.transitions {
            for s in &subjects {
                agree(
                    op,
                    &format!("why '{}' is not enabled for {s}", t.name),
                    self.exec
                        .why_not(&t.name, s)
                        .expect("the net holds the transition"),
                    self.model.why_not(&t.name, s),
                );
            }
        }
    }
}

/// A token as the model holds it: a candidate as its base, output and read
/// trace in fields.
fn as_content(payload: &Payload) -> Content {
    let fields = |f: &BTreeMap<String, Option<Value>>| {
        Value::Object(
            f.iter()
                .map(|(k, v)| (k.clone(), v.clone().unwrap_or(Value::Null)))
                .collect(),
        )
    };
    match payload {
        Payload::Record(r) => r.clone(),
        Payload::Answered(a) => holon_net::uft::answer::answered_content(a),
        Payload::Failure { cause } => Content::from([(
            holon_net::exec::FAILURE_CAUSE_FIELD.to_string(),
            Value::String(cause.text.clone()),
        )]),
        Payload::Candidate(c) => {
            let trace = c
                .trace
                .rows()
                .map(|(p, s, version, f)| {
                    Value::Object(HashMap::from([
                        ("place".to_string(), Value::String(p.to_string())),
                        ("subject".to_string(), Value::String(s.to_string())),
                        ("version".to_string(), Value::Integer(version as i64)),
                        ("fields".to_string(), fields(f)),
                    ]))
                })
                .collect();
            Content::from([
                (
                    "base".to_string(),
                    c.base.as_ref().map_or(Value::Null, fields),
                ),
                (
                    "output".to_string(),
                    Value::Object(c.output.clone().into_iter().collect()),
                ),
                ("trace".to_string(), Value::Array(trace)),
            ])
        }
        other => panic!("a net place holds {other:?}"),
    }
}

pub fn content(fields: &[(&str, Value)]) -> Content {
    fields
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

pub fn text(v: &str) -> Value {
    Value::String(v.to_string())
}

pub fn int(content: &Content, field: &str) -> i64 {
    match content.get(field) {
        Some(Value::Integer(i)) => *i,
        other => panic!("field '{field}' is {other:?}, not an integer"),
    }
}

pub fn string(content: &Content, field: &str) -> String {
    match content.get(field) {
        Some(Value::String(s)) => s.clone(),
        other => panic!("field '{field}' is {other:?}, not a string"),
    }
}

pub fn subject(s: &str) -> Subject {
    Subject::new(s)
}

/// An ask net for the work `Accept` on `Item.n`. `Situation.Accept` holds
/// while `n >= 0`; its hash covers the subject and `n`. `Asks.Accept` is the
/// same row, offered only while `Accept` is idle for the subject, so the work
/// and the expiry read the situation. The work writes the
/// process place `Accepted` and the data place `Out` from its effect.
/// `ExpireAnswer.Accept` expires an answer whose ask is gone or changed;
/// `ReleaseFailed.Accept` clears a failed answer, so the user can answer
/// again.
/// The lowered busy set of an asked transition (`uft::lower`): its ask is
/// offered, and `Answer` enabled, only while none of these holds a token.
const ACCEPT_BUSY: [&str; 5] = [
    "Answered.Accept",
    "Accept.Running",
    "Accept.RetryPending",
    "Accept.OutcomeUnknown",
    "WorkFailed.Accept",
];

pub fn answer_spec() -> Spec {
    Spec::default()
        .place("Item", Class::Process)
        .place("Accepted", Class::Process)
        .place("Out", Class::Data)
        .place("Answered.Accept", Class::Process)
        .place("WorkFailed.Accept", Class::Process)
        .place("Expired.Accept", Class::Process)
        .derived("Situation.Accept", bind!(ask_row))
        .derived(
            "Asks.Accept",
            bind!(|r, s| {
                if ACCEPT_BUSY.iter().any(|p| r.present(p, s)) {
                    return None;
                }
                ask_row(r, s)
            }),
        )
        .ask(
            "Accept",
            AskMeta {
                input: None,
                irreversible: false,
                has_preview: false,
            },
        )
        .transition(ACCEPT_BUSY.iter().fold(
            Transition::new(
                "Answer.Accept",
                Trigger::Manual,
                bind!(|r, s| r.present("Asks.Accept", s).then(Content::new)),
                Body::pure(|s, input| Ok(vec![Output::new("Answered.Accept", s, input.clone())])),
            ),
            |t, p| t.inhibits(p),
        ))
        .transition(
            Transition::new(
                "Accept",
                Trigger::Auto,
                bind!(|r, s| {
                    assert!(
                        r.field(
                            "Answered.Accept",
                            s,
                            holon_transition_contract::ANSWER_INPUT_KEY
                        )
                        .is_none(),
                        "guard read the value"
                    );
                    let n = item_n(r, s)?;
                    let seen = r.text("Answered.Accept", s, "seen")?;
                    let hash = r.text("Situation.Accept", s, "hash")?;
                    (n >= 0 && seen == hash).then(|| content(&[("n", Value::Integer(n))]))
                }),
                Body::Effectful(Receiver::None),
            )
            .consumes("Answered.Accept")
            .consumes("Item")
            .on_failure("WorkFailed.Accept"),
        )
        .transition(
            Transition::new(
                "ExpireAnswer.Accept",
                Trigger::Auto,
                bind!(|r, s| {
                    let answer = r.text(
                        "Answered.Accept",
                        s,
                        holon_transition_contract::ANSWER_ID_KEY,
                    )?;
                    let reason = match r.text("Situation.Accept", s, "hash") {
                        None => "ask_gone",
                        Some(hash) if r.text("Answered.Accept", s, "seen")? != hash => {
                            "situation_changed"
                        }
                        Some(_) => return None,
                    };
                    Some(content(&[
                        ("answer", text(&answer)),
                        ("reason", text(reason)),
                    ]))
                }),
                Body::pure(|_, input| {
                    Ok(vec![Output::new(
                        "Expired.Accept",
                        &Subject::new(&string(input, "answer")),
                        content(&[("reason", input["reason"].clone())]),
                    )])
                }),
            )
            .consumes("Answered.Accept")
            .inhibits("WorkFailed.Accept"),
        )
        .transition(
            Transition::new(
                "ReleaseFailed.Accept",
                Trigger::Auto,
                bind!(|_r, _s| Some(Content::new())),
                Body::pure(|_, _| Ok(Vec::new())),
            )
            .consumes("Answered.Accept")
            .consumes("WorkFailed.Accept"),
        )
}

fn item_n(r: &mut dyn Reads, s: &Subject) -> Option<i64> {
    match r.field("Item", s, "n")? {
        Value::Integer(n) => Some(n),
        other => panic!("Item.n of {s} is {other:?}"),
    }
}

/// The lowered situation reads the committed view.
fn ask_row(r: &mut dyn Reads, s: &Subject) -> Option<Content> {
    r.committed_view(&mut |r| {
        let n = item_n(r, s)?;
        let hash = blake3::hash(format!("Accept\0{s}\0{n}").as_bytes()).to_hex();
        (n >= 0).then(|| content(&[("hash", text(&hash))]))
    })
}

/// An answer of `Accept` for `s`; `stale` or a missing ask gives a seen
/// hash that matches no ask.
pub fn answer_call(d: &Driver, s: &str, id: &str, stale: bool, value: Option<&str>) -> AnswerCall {
    let hash = match d
        .exec()
        .derive("Asks.Accept", &Subject::new(s))
        .expect("a derived place")
    {
        Some(row) if !stale => string(&row, "hash"),
        _ => blake3::hash(b"a stale ask").to_hex().to_string(),
    };
    AnswerCall {
        transition: holon_transition_contract::TransitionName("Accept".to_string()),
        subject: holon_transition_contract::SubjectName(s.to_string()),
        seen: holon_net::exec::hash_from_text(&hash).expect("a hash text"),
        answer: AnswerId(id.to_string()),
        value: value.map(text),
    }
}

/// One auto transition `T<i>` of a firing-order net: it consumes `In<i>`,
/// reads `Go`, may be inhibited by a place, and puts a token into `out`.
pub struct OrderT {
    pub priority: i32,
    pub inhibits: Option<String>,
    pub out: String,
    /// `In<i>` is written before `Go`.
    pub enabled: bool,
}

/// The order in which the reference model alone fires an [`OrderT`] net:
/// first every enabled `In<i>` is written (nothing may fire), then `Go`.
pub fn model_fire_order(ts: &[OrderT]) -> Vec<String> {
    let name = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
    let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let mut spec = Spec::default().place("Go", Class::Process);
    let outs = ts.iter().flat_map(|t| t.inhibits.iter().chain([&t.out]));
    for p in outs.cloned().collect::<BTreeSet<_>>() {
        spec = spec.place(name(p), Class::Process);
    }
    for (i, t) in ts.iter().enumerate() {
        spec = spec.place(name(format!("In{i}")), Class::Process);
        let (log, t_name, out) = (order.clone(), format!("T{i}"), t.out.clone());
        let body = Body::pure(move |s: &Subject, _: &Content| {
            log.lock().unwrap().push(t_name.clone());
            let by = Content::from([("by".to_string(), Value::String(t_name.clone()))]);
            Ok(vec![Output::new(&out, s, by)])
        });
        let mut tr = Transition::new(
            &format!("T{i}"),
            Trigger::Auto,
            bind!(|_r, _s| Some(Content::new())),
            body,
        )
        .priority(t.priority)
        .consumes(&format!("In{i}"))
        .reads("Go");
        if let Some(p) = &t.inhibits {
            tr = tr.inhibits(p);
        }
        spec = spec.transition(tr);
    }
    let mut model = model::Model::new(spec);
    for (i, t) in ts.iter().enumerate() {
        if t.enabled {
            let _q = model
                .write(&format!("In{i}"), "s", Content::new(), Duration::ZERO)
                .expect("the model accepts an input write");
        }
    }
    assert!(order.lock().unwrap().is_empty(), "nothing fires before Go");
    let _q = model
        .write("Go", "s", Content::new(), Duration::ZERO)
        .expect("the model accepts the Go write");
    order.lock().unwrap().clone()
}
