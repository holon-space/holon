//! The reference marking model of ADR 0032 §9: the executor's observable
//! behaviour as a plain state machine over the marking.
//!
//! It is occurrence-centric. An occurrence holds what its firing took and
//! read; its attempts hold what the runner answered; `<T>.Running` and
//! `OutcomeUnknown` are derived from them, never stored. A failure mark is
//! keyed by the read trace content itself, not by a hash of it. Data-class
//! places are the same in-memory slots as process places: whole-content
//! replace, no claims (#168).

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use holon_api::Value;
use holon_net::exec::Accepted;
use holon_net::exec::AttemptId;
use holon_net::exec::Body;
use holon_net::exec::Capacity;
use holon_net::exec::Cause;
use holon_net::exec::Class;
use holon_net::exec::Completion;
use holon_net::exec::Condition;
use holon_net::exec::Content;
use holon_net::exec::EffectRequest;
use holon_net::exec::EffectResult;
use holon_net::exec::ExecError;
use holon_net::exec::FireError;
use holon_net::exec::HASH_FIELD;
use holon_net::exec::Holder;
use holon_net::exec::MAX_ROUNDS;
use holon_net::exec::OccurrenceId;
use holon_net::exec::Output;
use holon_net::exec::Place;
use holon_net::exec::Quiesced;
use holon_net::exec::Receiver;
use holon_net::exec::Resolution;
use holon_net::exec::Reversal;
use holon_net::exec::ReversalOutcome;
use holon_net::exec::Route;
use holon_net::exec::Routed;
use holon_net::exec::Settled;
use holon_net::exec::Stepped;
use holon_net::exec::Subject;
use holon_net::exec::Trigger;
use holon_net::exec::UndoError;
use holon_net::exec::Undone;
use holon_net::exec::WhyNot;
use holon_net::exec::answer_transition;
use holon_net::exec::answered_place;
use holon_net::exec::asks_place;
use holon_net::exec::expired_place;
use holon_net::exec::hash_from_text;
use holon_net::exec::hash_text;
use holon_net::exec::work_occurrence;
use holon_net::uft::answer::REASON_FIELD;
use holon_net::uft::answer::SEEN_FIELD;
use holon_net::uft::answer::expire_reason_text;
use holon_transition_contract::ANSWER_ID_KEY;
use holon_transition_contract::ANSWER_INPUT_KEY;
use holon_transition_contract::AnswerCall;
use holon_transition_contract::AnswerId;
use holon_transition_contract::AnswerSettlement;
use holon_transition_contract::AskRow;
use holon_transition_contract::ExpireReason;
use holon_transition_contract::SubjectName;
use holon_transition_contract::TransitionName;
use holon_transition_contract::UftError;

use super::PlaceSpec;
use super::Reads;
use super::Spec;
use super::Transition;

pub type Read = fn(&mut Reader<'_>, &Subject) -> Option<Content>;

/// (place or transition, subject).
type Key = (String, String);

/// What a commit did to one row: its content before and its version after.
type Delta = (Option<Content>, u64);

fn key(a: &str, s: &str) -> Key {
    (a.to_string(), s.to_string())
}

/// A token's header as the differential check compares it: a port token's
/// cause.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Head {
    pub cause: Option<String>,
    /// The executor made it from a stale effect's output (NET-cand.a).
    pub candidate: bool,
}

/// A stored token; `id` grows with write order, as the executor's token id.
#[derive(Clone)]
struct Tok {
    id: u64,
    head: Head,
    content: Content,
}

#[derive(Clone, Default)]
struct Slot {
    version: u64,
    /// Oldest first; a [`Capacity::Single`] place holds at most one.
    content: VecDeque<Tok>,
    /// The transition whose commit set the current version, `None` for a
    /// write from outside the net (D191-rewritten.a).
    writer: Option<Arc<str>>,
}

#[derive(Clone, Debug)]
struct Row {
    version: u64,
    present: bool,
    fields: BTreeMap<String, Option<Value>>,
    cause: Option<Option<String>>,
    candidate: Option<Option<Content>>,
    /// Read only through the committed view: it waits on no take.
    committed: bool,
}

#[derive(Clone, Debug, Default)]
struct Trace {
    rows: BTreeMap<Key, Row>,
}

/// What a read trace saw, without its versions: the key of a failure mark.
type Seen = BTreeMap<
    Key,
    (
        bool,
        BTreeMap<String, Option<Value>>,
        Option<Option<String>>,
        Option<Option<Content>>,
    ),
>;

impl Trace {
    fn seen(&self) -> Seen {
        self.rows
            .iter()
            .map(|(k, r)| {
                let read = (
                    r.present,
                    r.fields.clone(),
                    r.cause.clone(),
                    r.candidate.clone(),
                );
                (k.clone(), read)
            })
            .collect()
    }

    fn as_value(&self) -> Value {
        Value::Array(
            self.rows
                .iter()
                .map(|((p, s), r)| {
                    Value::Object(HashMap::from([
                        ("place".to_string(), Value::String(p.clone())),
                        ("subject".to_string(), Value::String(s.clone())),
                        ("version".to_string(), Value::Integer(r.version as i64)),
                        ("fields".to_string(), fields_value(&r.fields)),
                    ]))
                })
                .collect(),
        )
    }
}

fn fields_value(fields: &BTreeMap<String, Option<Value>>) -> Value {
    Value::Object(
        fields
            .iter()
            .map(|(k, v)| (k.clone(), v.clone().unwrap_or(Value::Null)))
            .collect(),
    )
}

/// What the runner answered one attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    Running,
    /// Abandoned, or a late `Unknown`: a result may still come.
    Open,
    Unknown,
    Done,
    Failed,
}

#[derive(Clone)]
struct Occ {
    transition: String,
    subject: String,
    taken: Vec<(String, Tok)>,
    /// The version of each consumed row at the take.
    taken_at: BTreeMap<String, u64>,
    trace: Trace,
    input: Content,
    settled: Option<Settled>,
    /// The cause it parked in `OutcomeUnknown` with.
    parked: Option<String>,
    attempts: BTreeMap<AttemptId, Answer>,
    /// The open takes that held a token of a row it read, at its bind: the
    /// row and the taking occurrence (one token per place and occurrence).
    waits_on: BTreeSet<(Key, OccurrenceId)>,
    /// The read rows that a failed take put such a token back into.
    stale_rows: BTreeSet<Key>,
    /// The outputs of a reader whose commit waits on an open take.
    held: Option<Vec<Output>>,
    /// The rows it read that changed while it was held, each with the token
    /// that was written or put back.
    changed: BTreeMap<Key, u64>,
}

/// An attempt in flight.
#[derive(Clone)]
struct Live {
    occ: OccurrenceId,
    started: Duration,
    probe: bool,
}

/// A run spans Open → Settled; it outlives its attempts.
#[derive(Clone)]
struct Run {
    started: Duration,
    attempts: u32,
    retry_due: Option<Duration>,
}

#[derive(Clone)]
pub struct Model {
    spec: Spec,
    slots: BTreeMap<Key, Slot>,
    occs: BTreeMap<OccurrenceId, Occ>,
    in_flight: BTreeMap<AttemptId, Live>,
    runs: BTreeMap<Key, Run>,
    marks: BTreeMap<Key, (Seen, Cause)>,
    requests: Vec<EffectRequest>,
    now: Duration,
    next_attempt: u64,
    next_minted: u64,
    next_token: u64,
    /// Answer id → (work, subject).
    answers: BTreeMap<String, (String, String)>,
    undone: BTreeSet<String>,
    conditions: Vec<Condition>,
    /// The commits that P1 (soundness) refutes: what the firing read differs
    /// from the committed front at its commit.
    dirty: Vec<String>,
    /// Per work occurrence, what its commit did to each row it changed.
    deltas: BTreeMap<OccurrenceId, BTreeMap<Key, Delta>>,
    /// `<T>.UndoPending`: per (work, answer), the rows the undo of that
    /// answer still owes because a later firing held them (#191).
    pending_undos: BTreeMap<Key, Vec<(String, String, Arc<str>)>>,
    /// The terminal outcomes settled since the last call returned.
    handed: Vec<(OccurrenceId, Settled)>,
}

pub struct Reader<'a> {
    model: &'a Model,
    trace: &'a mut Trace,
    committed: bool,
}

impl Reader<'_> {
    fn content(&self, place: &str, subject: &str) -> Option<&Content> {
        if self.committed {
            self.model.committed_front(place, subject)
        } else {
            self.model.content(place, subject)
        }
    }

    fn row(&mut self, place: &str, subject: &str) -> &mut Row {
        let present = self.content(place, subject).is_some();
        self.model
            .row_as(self.trace, place, subject, present, self.committed)
    }
}

impl Reads for Reader<'_> {
    fn field(&mut self, place: &str, subject: &str, field: &str) -> Option<Value> {
        let model = self.model;
        match model.place(place) {
            PlaceSpec::Derived(_) => model.derived(self, place, subject)?.remove(field),
            PlaceSpec::Stored { .. } if field == ANSWER_INPUT_KEY && model.is_answered(place) => {
                None
            }
            PlaceSpec::Stored { .. } => {
                let value = self
                    .content(place, subject)
                    .and_then(|c| c.get(field).cloned());
                self.row(place, subject)
                    .fields
                    .insert(field.to_string(), value.clone());
                value
            }
        }
    }

    fn cause(&mut self, place: &str, subject: &str) -> Option<String> {
        let model = self.model;
        let cause = model
            .slots
            .get(&key(place, subject))
            .and_then(|s| s.content.front())
            .and_then(|t| t.head.cause.clone());
        model.row(self.trace, place, subject).cause = Some(cause.clone());
        cause
    }

    fn candidate_output(&mut self, place: &str, subject: &str) -> Option<Content> {
        let model = self.model;
        let output = model
            .slots
            .get(&key(place, subject))
            .and_then(|s| s.content.front())
            .filter(|t| t.head.candidate)
            .map(|t| match &t.content["output"] {
                Value::Object(o) => o.clone().into_iter().collect(),
                other => panic!("a candidate's output is {other:?}"),
            });
        model.row(self.trace, place, subject).candidate = Some(output.clone());
        output
    }

    fn present(&mut self, place: &str, subject: &str) -> bool {
        let model = self.model;
        if let Some(held) = model.executor_place_held(place, subject) {
            // The executor traces a run-state read like any row: its presence
            // is part of the failure mark's key.
            model.row(self.trace, place, subject).present = held;
            return held;
        }
        match model.place(place) {
            PlaceSpec::Derived(_) => model.derived(self, place, subject).is_some(),
            PlaceSpec::Stored { .. } => self.row(place, subject).present,
        }
    }

    fn committed_view(
        &mut self,
        f: &mut dyn FnMut(&mut dyn Reads) -> Option<Content>,
    ) -> Option<Content> {
        let was = std::mem::replace(&mut self.committed, true);
        let r = f(self);
        self.committed = was;
        r
    }
}

enum ExecutorPlace {
    Running,
    RetryPending,
    OutcomeUnknown,
}

fn executor_place<'p>(spec: &Spec, place: &'p str) -> Option<(&'p str, ExecutorPlace)> {
    let (t, kind) = if let Some(t) = place.strip_suffix(".Running") {
        (t, ExecutorPlace::Running)
    } else if let Some(t) = place.strip_suffix(".RetryPending") {
        (t, ExecutorPlace::RetryPending)
    } else {
        (
            place.strip_suffix(".OutcomeUnknown")?,
            ExecutorPlace::OutcomeUnknown,
        )
    };
    spec.transitions
        .iter()
        .any(|d| d.name == t)
        .then_some((t, kind))
}

impl Model {
    pub fn new(spec: Spec) -> Self {
        for t in &spec.transitions {
            for p in t.consumes.iter().chain(&t.reads) {
                assert!(
                    spec.places.contains_key(p.as_str()),
                    "the model reads no executor place: '{}' has an arc on '{p}'",
                    t.name
                );
            }
            for p in &t.inhibits {
                assert!(
                    spec.places.contains_key(p.as_str()) || executor_place(&spec, p).is_some(),
                    "'{}' inhibits '{p}', which the net does not declare",
                    t.name
                );
            }
        }
        Self {
            spec,
            slots: BTreeMap::new(),
            occs: BTreeMap::new(),
            in_flight: BTreeMap::new(),
            runs: BTreeMap::new(),
            marks: BTreeMap::new(),
            requests: Vec::new(),
            now: Duration::ZERO,
            next_attempt: 0,
            next_minted: 0,
            next_token: 0,
            answers: BTreeMap::new(),
            undone: BTreeSet::new(),
            conditions: Vec::new(),
            dirty: Vec::new(),
            deltas: BTreeMap::new(),
            pending_undos: BTreeMap::new(),
            handed: Vec::new(),
        }
    }

    fn is_answered(&self, place: &str) -> bool {
        self.spec.asks.keys().any(|w| answered_place(w) == place)
    }

    fn answered_of(&self, transition: &str) -> Option<String> {
        self.spec
            .asks
            .contains_key(transition)
            .then(|| answered_place(transition))
    }

    fn answered_field(&self, place: &str, subject: &str, field: &str) -> Value {
        self.content(place, subject)
            .expect("decide checked every consumed token")[field]
            .clone()
    }

    /// Whether an executor place (`<T>.Running`, `<T>.OutcomeUnknown`) holds
    /// for the subject, derived from the occurrences; `None` for a net place.
    fn executor_place_held(&self, place: &str, subject: &str) -> Option<bool> {
        let held = match executor_place(&self.spec, place)? {
            (t, ExecutorPlace::Running) => self.running().contains_key(&key(t, subject)),
            (t, ExecutorPlace::RetryPending) => self.retry_pending().contains_key(&key(t, subject)),
            (t, ExecutorPlace::OutcomeUnknown) => {
                self.unknown_places().contains_key(&key(t, subject))
            }
        };
        Some(held)
    }

    fn place(&self, name: &str) -> &PlaceSpec {
        self.spec
            .places
            .get(name)
            .unwrap_or_else(|| panic!("the net reads place '{name}', which it does not declare"))
    }

    fn transition(&self, name: &str) -> Transition {
        self.spec
            .transitions
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("no transition '{name}' in the net"))
            .clone()
    }

    /// The oldest token: what a firing binds (REV2-cand.c).
    fn content(&self, place: &str, subject: &str) -> Option<&Content> {
        self.slots
            .get(&key(place, subject))
            .and_then(|s| s.content.front())
            .map(|t| &t.content)
    }

    fn is_fifo(&self, place: &str) -> bool {
        matches!(
            self.place(place),
            PlaceSpec::Stored {
                capacity: Capacity::Fifo,
                ..
            }
        )
    }

    fn version(&self, place: &str, subject: &str) -> u64 {
        self.slots
            .get(&key(place, subject))
            .map_or(0, |s| s.version)
    }

    fn row<'t>(&self, trace: &'t mut Trace, place: &str, subject: &str) -> &'t mut Row {
        let present = self.content(place, subject).is_some();
        let row = self.row_as(trace, place, subject, present, false);
        row.committed = false;
        row
    }

    fn row_as<'t>(
        &self,
        trace: &'t mut Trace,
        place: &str,
        subject: &str,
        present: bool,
        committed: bool,
    ) -> &'t mut Row {
        trace
            .rows
            .entry(key(place, subject))
            .or_insert_with(|| Row {
                version: self.version(place, subject),
                present,
                fields: BTreeMap::new(),
                cause: None,
                candidate: None,
                committed,
            })
    }

    fn slot_mut(&mut self, place: &str, subject: &str) -> &mut Slot {
        self.slots.entry(key(place, subject)).or_default()
    }

    /// A commit: a new version exactly when the content changes. A FIFO place
    /// appends, so a put never drops a waiting token (REV2-cand.c).
    fn put(&mut self, place: &str, subject: &str, content: Content, by: Option<&str>) {
        self.put_with(place, subject, Head::default(), content, by);
    }

    /// Equal content leaves the held entry, its header and the version as
    /// they are: the stamp covers the content only.
    fn put_with(
        &mut self,
        place: &str,
        subject: &str,
        head: Head,
        content: Content,
        by: Option<&str>,
    ) {
        assert!(
            matches!(self.place(place), PlaceSpec::Stored { .. }),
            "a commit to the derived place '{place}'"
        );
        let fifo = self.is_fifo(place);
        let id = self.next_token;
        let slot = self.slot_mut(place, subject);
        let tok = Tok { id, head, content };
        if fifo {
            slot.content.push_back(tok);
        } else if slot
            .content
            .front()
            .is_some_and(|t| t.content == tok.content)
        {
            return;
        } else {
            slot.content = VecDeque::from([tok]);
        }
        slot.version += 1;
        slot.writer = by.map(Arc::from);
        self.next_token += 1;
        self.note_change(place, subject, id);
    }

    /// Tells every held reader of the row which token changed it.
    fn note_change(&mut self, place: &str, subject: &str, token: u64) {
        let row = key(place, subject);
        for o in self.occs.values_mut() {
            if o.held.is_some() && o.trace.rows.contains_key(&row) {
                o.changed.insert(row.clone(), token);
            }
        }
    }

    /// Who committed the current version: see [`Slot::writer`].
    fn writer(&self, place: &str, subject: &str) -> Option<Arc<str>> {
        self.slots
            .get(&key(place, subject))
            .and_then(|s| s.writer.clone())
    }

    pub fn write(
        &mut self,
        place: &str,
        subject: &str,
        content: Content,
        now: Duration,
    ) -> Result<Quiesced<()>, ExecError> {
        self.advance(now);
        self.put(place, subject, content, None);
        self.quiesced((), now)
    }

    // --- observable state ---

    pub fn slot_keys(&self) -> impl Iterator<Item = Key> + '_ {
        self.slots.keys().cloned()
    }

    /// The row as the differential check compares it: its version and every
    /// token it holds, oldest first.
    pub fn slot(&self, place: &str, subject: &str) -> (u64, Vec<(Head, Content)>) {
        let tokens = self
            .slots
            .get(&key(place, subject))
            .map_or_else(Vec::new, |s| {
                s.content
                    .iter()
                    .map(|t| (t.head.clone(), t.content.clone()))
                    .collect()
            });
        (self.version(place, subject), tokens)
    }

    /// `<T>.Running` of a subject holds while an attempt of `T` for it is in
    /// flight; any of those occurrences may be the one it names.
    pub fn running(&self) -> BTreeMap<Key, BTreeSet<String>> {
        let mut running: BTreeMap<Key, BTreeSet<String>> = BTreeMap::new();
        for (id, o) in self.running_occs() {
            running
                .entry(key(&o.transition, &o.subject))
                .or_default()
                .insert(id.to_string());
        }
        running
    }

    /// The occurrences that keep `<T>.Running`: an attempt in flight, or a
    /// reader whose commit waits.
    fn running_occs(&self) -> impl Iterator<Item = (&OccurrenceId, &Occ)> {
        self.in_flight
            .values()
            .map(|l| (&l.occ, &self.occs[&l.occ]))
            .chain(self.occs.iter().filter(|(_, o)| o.held.is_some()))
    }

    /// Everything a step can change, for a comparison with a copy.
    pub fn snapshot(&self) -> String {
        let slots: Vec<_> = self
            .slot_keys()
            .map(|(p, s)| {
                let slot = self.slot(&p, &s);
                ((p, s), slot)
            })
            .collect();
        format!(
            "{:?}",
            (
                slots,
                self.running(),
                self.retry_pending(),
                self.unknown_places(),
                self.unknown(),
                self.marks(),
                self.occurrences(),
                self.in_flight(),
                &self.conditions,
                self.held(),
            )
        )
    }

    /// The model's own timers: the kind and due time of each.
    pub fn timer_dues(&self) -> Vec<(&'static str, Duration)> {
        let abandon = self.in_flight.values().filter_map(|l| {
            let d = self.transition(&self.occs[&l.occ].transition).abandon?;
            Some(("abandon", l.started + d))
        });
        let runs = self.runs.iter().flat_map(|(k, run)| {
            let run_timer = self
                .transition(&k.0)
                .run_timer
                .map(|d| ("run timer", run.started + d));
            let retry = run.retry_due.map(|due| ("retry pause", due));
            run_timer.into_iter().chain(retry)
        });
        abandon.chain(runs).collect()
    }

    /// `<T>.RetryPending`: the due time of each pending retry backoff.
    pub fn retry_pending(&self) -> BTreeMap<Key, Duration> {
        self.runs
            .iter()
            .filter_map(|(k, r)| Some((k.clone(), r.retry_due?)))
            .collect()
    }

    /// `<T>.OutcomeUnknown` of a subject holds while an occurrence of `T` for
    /// it is parked; any of those occurrences may be the one it names.
    pub fn unknown_places(&self) -> BTreeMap<Key, BTreeSet<String>> {
        let mut unknown: BTreeMap<Key, BTreeSet<String>> = BTreeMap::new();
        for (id, o) in self.occs.iter().filter(|(_, o)| o.parked.is_some()) {
            unknown
                .entry(key(&o.transition, &o.subject))
                .or_default()
                .insert(id.to_string());
        }
        unknown
    }

    /// `OutcomeUnknown` per parked occurrence: (transition, subject, cause).
    pub fn unknown(&self) -> BTreeMap<String, (String, String, String)> {
        self.occs
            .iter()
            .filter_map(|(id, o)| {
                let cause = o.parked.as_ref()?;
                Some((
                    id.to_string(),
                    (o.transition.clone(), o.subject.clone(), cause.clone()),
                ))
            })
            .collect()
    }

    pub fn marks(&self) -> BTreeMap<Key, Cause> {
        self.marks
            .iter()
            .map(|(k, (_, c))| (k.clone(), c.clone()))
            .collect()
    }

    pub fn occurrences(&self) -> Vec<(OccurrenceId, Option<Settled>)> {
        self.occs
            .iter()
            .map(|(id, o)| (id.clone(), o.settled.clone()))
            .collect()
    }

    /// The retention rule over the full history: an occurrence is closed when
    /// its settle is terminal and no attempt of it is running or open.
    fn closed(o: &Occ) -> bool {
        matches!(
            o.settled,
            Some(Settled::Done | Settled::OverChangedInputs { .. } | Settled::Failed(_))
        ) && o
            .attempts
            .values()
            .all(|a| !matches!(a, Answer::Running | Answer::Open))
    }

    /// The occurrences an executor keeps: all but the closed minted ones.
    pub fn kept_occurrences(&self) -> Vec<(OccurrenceId, Option<Settled>)> {
        self.occs
            .iter()
            .filter(|(id, o)| !(matches!(id, OccurrenceId::Minted { .. }) && Self::closed(o)))
            .map(|(id, o)| (id.clone(), o.settled.clone()))
            .collect()
    }

    /// The occurrences whose attempts an executor keeps: those with an
    /// effect attempt that are not closed.
    pub fn kept_attempts(&self) -> Vec<OccurrenceId> {
        self.occs
            .iter()
            .filter(|(_, o)| !o.attempts.is_empty() && !Self::closed(o))
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub fn in_flight(&self) -> Vec<(AttemptId, String, String, OccurrenceId)> {
        self.in_flight
            .iter()
            .map(|(a, l)| {
                let o = &self.occs[&l.occ];
                (*a, o.transition.clone(), o.subject.clone(), l.occ.clone())
            })
            .collect()
    }

    pub fn why_not(&self, transition: &str, subject: &str) -> Option<WhyNot> {
        self.decide(&self.transition(transition), subject).err()
    }

    // --- answers ---

    pub fn answer_ids(&self) -> Vec<String> {
        self.answers.keys().cloned().collect()
    }

    pub fn undone(&self) -> &BTreeSet<String> {
        &self.undone
    }

    pub fn asks(&self) -> &BTreeMap<String, holon_net::exec::AskMeta> {
        &self.spec.asks
    }

    pub fn settled(
        &self,
        occurrence: &OccurrenceId,
    ) -> Result<Option<Settled>, holon_net::exec::UnknownOccurrence> {
        let own = self
            .occs
            .get(occurrence)
            .map(|o| o.settled.clone())
            .ok_or_else(|| holon_net::exec::UnknownOccurrence::Never(occurrence.clone()))?;
        let OccurrenceId::Caller(id) = occurrence else {
            return Ok(own);
        };
        let Some((work, _)) = self.answers.get(id.as_ref()) else {
            return Ok(own);
        };
        let answer = &self.occs[occurrence];
        let changed = &answer.changed;
        if own != Some(Settled::Done) {
            let waits = own.is_none() && answer.held.is_some() && changed.is_empty();
            let stale = matches!(&own, Some(Settled::Failed(c)) if changed.keys().any(|(p, s)| {
                c.text == format!("stale inputs: {p} of {s} changed since '{}' read it", answer.transition)
            }));
            assert!(
                waits || stale,
                "an Answer firing is pure: it settles Done, waits on an open take, or fails for a \
                 row that changed while it waited; changed rows and tokens {changed:?}, got {own:?}"
            );
            return Ok(own);
        }
        assert!(
            changed.is_empty(),
            "{occurrence} settled Done over changed rows and tokens {changed:?}"
        );
        if let Some(o) = self.occs.get(&work_occurrence(work, id)) {
            return Ok(o.settled.clone());
        }
        if self.content(&expired_place(work), id).is_some() {
            return Ok(Some(Settled::Failed(Cause::definite(
                UftError::NoLongerApplies.to_string(),
            ))));
        }
        if self.undone.contains(id.as_ref()) {
            return Ok(Some(Settled::Failed(Cause::definite(
                "undone before the work ran",
            ))));
        }
        Ok(None)
    }

    pub fn answer(
        &mut self,
        call: AnswerCall,
        now: Duration,
    ) -> Result<Quiesced<AnswerId>, UftError> {
        let work = call.transition.0.clone();
        if !self.spec.asks.contains_key(&work) {
            return Err(UftError::UnknownTransition(call.transition));
        }
        let id = call.answer.0.clone();
        let value = Content::from([
            (ANSWER_ID_KEY.to_string(), Value::String(id.clone())),
            (SEEN_FIELD.to_string(), Value::String(hash_text(&call.seen))),
            (
                ANSWER_INPUT_KEY.to_string(),
                call.value.unwrap_or(Value::Null),
            ),
        ]);
        match self.fire(
            &answer_transition(&work),
            &call.subject.0,
            OccurrenceId::caller(&id),
            value,
            now,
        ) {
            Ok(fired) => Ok(Quiesced {
                value: call.answer,
                requests: fired.requests,
                settled: fired.settled,
            }),
            Err(
                FireError::DuplicateOccurrence(_)
                | FireError::NotEnabled {
                    why: WhyNot::Inhibited(_),
                    ..
                },
            ) => Err(UftError::AlreadyAnswered),
            Err(FireError::NotEnabled {
                why: WhyNot::Guard | WhyNot::Needs { .. },
                ..
            }) => Err(UftError::NoLongerApplies),
            Err(FireError::NoQuiescence(steps)) => {
                self.conditions.push(Condition::NoQuiescence {
                    work: Arc::from(work.as_str()),
                    subject: Subject::new(&call.subject.0),
                    steps,
                });
                Err(UftError::NoQuiescence {
                    transition: call.transition,
                    subject: call.subject,
                    steps,
                })
            }
            Err(FireError::ValueCollides { field, .. }) => Err(UftError::AnswerBindCollides {
                transition: call.transition,
                subject: call.subject,
                field,
            }),
            Err(FireError::NotEnabled {
                why: WhyNot::InFlight,
                ..
            }) => Err(UftError::AnswerInFlight {
                transition: call.transition,
                subject: call.subject,
            }),
            Err(e) => unreachable!("'{work}' has a manual pure Answer without retry: {e}"),
        }
    }

    pub fn conditions(&self) -> &[Condition] {
        &self.conditions
    }

    pub fn answer_settlement(&self, answer: &AnswerId) -> Result<AnswerSettlement, UftError> {
        let id = answer.0.as_str();
        let Some((work, _)) = self.answers.get(id) else {
            return Err(UftError::UnknownAnswer(answer.clone()));
        };
        if self.undone.contains(id) {
            return Ok(AnswerSettlement::Undone);
        }
        let occurrence = work_occurrence(work, id);
        Ok(match self.occs.get(&occurrence).map(|o| &o.settled) {
            Some(None | Some(Settled::OutcomeUnknown(_))) => {
                AnswerSettlement::Working { work: occurrence }
            }
            Some(Some(Settled::Done)) => AnswerSettlement::Done { work: occurrence },
            Some(Some(Settled::Failed(cause) | Settled::OverChangedInputs { cause, .. })) => {
                AnswerSettlement::Failed {
                    cause: cause.text.clone(),
                    work: occurrence,
                }
            }
            None => match self.content(&expired_place(work), id) {
                Some(c) => {
                    let Some(Value::String(reason)) = c.get(REASON_FIELD) else {
                        panic!("the expired token of '{id}' has no reason");
                    };
                    AnswerSettlement::Expired {
                        reason: [ExpireReason::AskGone, ExpireReason::SituationChanged]
                            .into_iter()
                            .find(|r| expire_reason_text(*r) == reason)
                            .unwrap_or_else(|| panic!("'{reason}' is no expire reason")),
                    }
                }
                None => AnswerSettlement::Waiting,
            },
        })
    }

    /// The `Asks.T` rows, in work and subject order.
    pub fn ask_rows(&self) -> Vec<AskRow> {
        let mut rows = Vec::new();
        for (work, meta) in &self.spec.asks {
            for (subject, row) in self.derive_all(&asks_place(work)) {
                let Some(Value::String(hash)) = row.get(HASH_FIELD) else {
                    panic!("the Asks row of {subject} has no hash");
                };
                rows.push(AskRow {
                    transition: TransitionName(work.clone()),
                    subject: SubjectName(subject.to_string()),
                    hash: hash_from_text(hash).expect("the Asks row has a hash text"),
                    input: meta.input.clone(),
                    irreversible: meta.irreversible,
                    has_preview: meta.has_preview,
                });
            }
        }
        rows
    }

    pub fn derive(&self, place: &str, subject: &str) -> Option<Content> {
        let mut trace = Trace::default();
        let mut reader = Reader {
            model: self,
            trace: &mut trace,
            committed: false,
        };
        self.derived(&mut reader, place, subject)
    }

    fn derived(&self, reader: &mut Reader<'_>, place: &str, s: &str) -> Option<Content> {
        let PlaceSpec::Derived(b) = self.place(place) else {
            panic!("'{place}' is no derived place");
        };
        (b.model)(reader, &Subject::new(s))
    }

    /// Every subject a stored place holds or an open take names.
    pub fn derive_all(&self, place: &str) -> Vec<(Subject, Content)> {
        let subjects: BTreeSet<String> = self
            .slots
            .iter()
            .filter(|(_, slot)| !slot.content.is_empty())
            .map(|((_, s), _)| s.clone())
            .chain(
                self.occs
                    .iter()
                    .filter(|(id, _)| self.open_take(id))
                    .map(|(_, o)| o.subject.clone()),
            )
            .collect();
        subjects
            .into_iter()
            .filter_map(|s| self.derive(place, &s).map(|c| (Subject::new(&s), c)))
            .collect()
    }

    pub fn undo(
        &mut self,
        answer: &OccurrenceId,
        now: Duration,
    ) -> Result<Quiesced<Undone>, UndoError> {
        self.advance(now);
        let OccurrenceId::Caller(id) = answer else {
            return Err(UndoError::NotAnAnswer(answer.clone()));
        };
        if !self.occs.contains_key(answer) {
            return Err(UndoError::UnknownOccurrence(answer.clone()));
        }
        let Some((work, subject)) = self.answers.get(id.as_ref()).cloned() else {
            return Err(UndoError::NotAnAnswer(answer.clone()));
        };
        if self.undone.contains(id.as_ref()) {
            return Err(UndoError::AlreadyUndone(answer.clone()));
        }
        let occurrence = work_occurrence(&work, id);
        if let Some(None | Some(Settled::OutcomeUnknown(_))) =
            self.occs.get(&occurrence).map(|o| &o.settled)
        {
            return Err(UndoError::WorkUnsettled(occurrence));
        }
        let answered = answered_place(&work);
        let withdrawn = self
            .content(&answered, &subject)
            .is_some_and(|c| c.get(ANSWER_ID_KEY) == Some(&Value::String(id.to_string())));
        if withdrawn {
            self.remove(&answered, &subject, None);
        }
        let mut reversed = Vec::new();
        for ((place, s), (before, version)) in
            self.deltas.get(&occurrence).cloned().unwrap_or_default()
        {
            let process = matches!(
                self.place(&place),
                PlaceSpec::Stored {
                    class: Class::Process,
                    ..
                }
            );
            let outcome = if !process {
                ReversalOutcome::NotProcessClass
            } else if self.version(&place, &s) != version {
                ReversalOutcome::Changed
            } else if let Some(holder) = self.holder(&place, &s) {
                ReversalOutcome::Held(holder)
            } else if let Some(content) = before {
                self.put(&place, &s, content, None);
                ReversalOutcome::Restored
            } else {
                self.remove(&place, &s, None);
                ReversalOutcome::Removed
            };
            reversed.push(Reversal {
                place: Place::new(&place),
                subject: Subject::new(&s),
                outcome,
            });
        }
        let held: Vec<_> = reversed
            .iter()
            .filter_map(|r| match &r.outcome {
                ReversalOutcome::Held(Holder::Running(t)) => {
                    Some((r.place.to_string(), r.subject.to_string(), Arc::clone(t)))
                }
                ReversalOutcome::Held(Holder::OutcomeUnknown(o)) => Some((
                    r.place.to_string(),
                    r.subject.to_string(),
                    Arc::from(o.to_string()),
                )),
                _ => None,
            })
            .collect();
        if !held.is_empty() {
            self.pending_undos.insert(key(&work, id), held);
        }
        self.undone.insert(id.to_string());
        let requests = self.quiesce(now).map_err(UndoError::NoQuiescence)?;
        Ok(Quiesced {
            settled: std::mem::take(&mut self.handed),
            value: Undone {
                withdrawn,
                reversed,
            },
            requests,
        })
    }

    fn remove(&mut self, place: &str, subject: &str, by: Option<&str>) {
        let slot = self.slot_mut(place, subject);
        let removed = slot
            .content
            .pop_front()
            .unwrap_or_else(|| panic!("a removal of the empty {place} of {subject}"));
        slot.version += 1;
        slot.writer = by.map(Arc::from);
        self.note_change(place, subject, removed.id);
    }

    // --- enabledness ---

    fn holder(&self, place: &str, subject: &str) -> Option<Holder> {
        let holds = |o: &Occ| o.subject == subject && o.taken.iter().any(|(p, _)| p == place);
        if let Some((_, o)) = self.running_occs().find(|(_, o)| holds(o)) {
            return Some(Holder::Running(Arc::from(o.transition.as_str())));
        }
        self.occs
            .iter()
            .find(|(_, o)| o.parked.is_some() && holds(o))
            .map(|(id, _)| Holder::OutcomeUnknown(id.clone()))
    }

    fn decide(&self, t: &Transition, s: &str) -> Result<(Trace, Content), WhyNot> {
        let in_flight = self
            .running_occs()
            .any(|(_, o)| o.transition == t.name && o.subject == s);
        if in_flight {
            return Err(WhyNot::InFlight);
        }
        let answered = self.answered_of(&t.name);
        let bound = (|| {
            let present = |p: &String| self.content(p, s).is_some();
            let front_held = |p: &String| answered.is_some() && self.front_taker(p, s).is_some();
            if let Some(p) = t
                .consumes
                .iter()
                .find(|p| !present(p) || front_held(p))
                .or_else(|| t.reads.iter().find(|p| !present(p)))
            {
                return Err(WhyNot::Needs {
                    place: Place::new(p),
                    held_by: self.holder(p, s),
                });
            }
            if let Some(p) = t
                .inhibits
                .iter()
                .find(|p| self.executor_place_held(p, s).unwrap_or_else(|| present(p)))
            {
                return Err(WhyNot::Inhibited(Place::new(p)));
            }
            let mut trace = Trace::default();
            for p in t.consumes.iter().chain(&t.reads).chain(&t.inhibits) {
                self.row(&mut trace, p, s);
            }
            if let Some(p) = &answered {
                let answer = self.answered_field(p, s, ANSWER_ID_KEY);
                self.row(&mut trace, p, s)
                    .fields
                    .insert(ANSWER_ID_KEY.to_string(), Some(answer));
            }
            let mut reader = Reader {
                model: self,
                trace: &mut trace,
                committed: false,
            };
            let input = (t.bind.model)(&mut reader, &Subject::new(s)).ok_or(WhyNot::Guard)?;
            Ok((trace, input))
        })();
        let mark = self.marks.get(&key(&t.name, s));
        let same_input =
            matches!((&bound, mark), (Ok((trace, _)), Some((seen, _))) if *seen == trace.seen());
        if let Some(due) = self.runs.get(&key(&t.name, s)).and_then(|r| r.retry_due)
            && (bound.is_err() || same_input || mark.is_none())
        {
            return Err(WhyNot::RetryPending { due });
        }
        let (trace, mut input) = bound?;
        if t.trigger == Trigger::Auto
            && same_input
            && let Some((_, cause)) = mark
        {
            return Err(WhyNot::FailedOnThisInput(cause.clone()));
        }
        if let Some(p) = &answered {
            let value = self.answered_field(p, s, ANSWER_INPUT_KEY);
            assert!(input.insert(ANSWER_INPUT_KEY.to_string(), value).is_none());
        }
        Ok((trace, input))
    }

    // --- operations ---

    fn advance(&mut self, now: Duration) {
        assert!(now >= self.now, "the clock went back");
        self.now = now;
    }

    pub fn step(&mut self, now: Duration) -> Result<Stepped, ExecError> {
        self.advance(now);
        self.timers(now);
        let q = self.quiesced((), now)?;
        Ok(Stepped {
            requests: q.requests,
            settled: q.settled,
        })
    }

    fn quiesced<T>(&mut self, value: T, now: Duration) -> Result<Quiesced<T>, ExecError> {
        let requests = self.quiesce(now).map_err(ExecError::NoQuiescence)?;
        let settled = std::mem::take(&mut self.handed);
        Ok(Quiesced {
            value,
            requests,
            settled,
        })
    }

    /// Settles what an undo could not reverse while a later firing held the
    /// row (#191). A released row is reversed only while nothing has
    /// committed to it since the work's commit; a commit by its holder is
    /// disclosed as [`Condition::UndoHeld`], a commit by anyone else as
    /// [`Condition::UndoRewritten`], and the row stays as that writer left
    /// it (D191-rewritten.a). Content identity cannot decide this: a later
    /// write that restores the content is still a later write.
    fn apply_pending_undos(&mut self) {
        for (pending, rows) in std::mem::take(&mut self.pending_undos) {
            let (work, answer) = pending.clone();
            let occurrence = work_occurrence(&work, &answer);
            let mut keep = Vec::new();
            for (place, subject, holder) in rows {
                if self.holder(&place, &subject).is_some() {
                    keep.push((place, subject, holder));
                    continue;
                }
                let (before, version) = self.deltas[&occurrence][&key(&place, &subject)].clone();
                if self.version(&place, &subject) != version {
                    let writer = self.writer(&place, &subject);
                    let answer = AnswerId(answer.clone());
                    let (place, subject) = (Place::new(&place), Subject::new(&subject));
                    self.conditions
                        .push(if writer.as_deref() == Some(&*holder) {
                            Condition::UndoHeld {
                                answer,
                                place,
                                subject,
                                holder,
                            }
                        } else {
                            Condition::UndoRewritten {
                                answer,
                                place,
                                subject,
                                writer,
                            }
                        });
                    continue;
                }
                match before {
                    Some(content) => self.put(&place, &subject, content, None),
                    None => self.remove(&place, &subject, None),
                }
            }
            if !keep.is_empty() {
                self.pending_undos.insert(pending, keep);
            }
        }
    }

    /// `<T>.UndoPending`: per (work, answer), the rows its undo still owes.
    pub fn undo_pending(&self) -> BTreeMap<Key, BTreeSet<String>> {
        self.pending_undos
            .iter()
            .map(|(k, rows)| {
                (
                    k.clone(),
                    rows.iter()
                        .map(|(p, s, h)| format!("{p}/{s} held by {h}"))
                        .collect(),
                )
            })
            .collect()
    }

    /// The auto transitions to quiescence, no timer: one firing at a time,
    /// then evaluate again. The pair: highest priority, then declaration
    /// order, then subject order. `MAX_ROUNDS` bounds the firings.
    fn quiesce(&mut self, now: Duration) -> Result<Vec<EffectRequest>, usize> {
        let mut autos: Vec<Transition> = self
            .spec
            .transitions
            .iter()
            .filter(|t| t.trigger == Trigger::Auto)
            .cloned()
            .collect();
        autos.sort_by_key(|t| std::cmp::Reverse(t.priority));
        for _ in 0..MAX_ROUNDS {
            self.apply_pending_undos();
            self.release_held();
            let next = autos.iter().find_map(|t| {
                let subjects: BTreeSet<String> = self
                    .slots
                    .iter()
                    .filter(|((p, _), slot)| {
                        !slot.content.is_empty()
                            && t.consumes.iter().chain(&t.reads).any(|a| a == p)
                    })
                    .map(|((_, s), _)| s.clone())
                    .collect();
                subjects.into_iter().find_map(|s| {
                    let (trace, input) = self.decide(t, &s).ok()?;
                    Some((t, s, trace, input))
                })
            });
            let Some((t, s, trace, input)) = next else {
                self.derive_parked_waits();
                return Ok(std::mem::take(&mut self.requests));
            };
            let t = t.clone();
            let occ = match self.answered_of(&t.name) {
                Some(p) => match self.answered_field(&p, &s, ANSWER_ID_KEY) {
                    Value::String(answer) => work_occurrence(&t.name, &answer),
                    other => panic!("the answer id is {other:?}"),
                },
                None => {
                    self.next_minted += 1;
                    OccurrenceId::Minted {
                        transition: Arc::from(t.name.as_str()),
                        n: self.next_minted,
                    }
                }
            };
            let id = self.start(&t, &s, occ, trace, input, now);
            self.run_body(id, now);
        }
        Err(MAX_ROUNDS)
    }

    pub fn fire(
        &mut self,
        transition: &str,
        subject: &str,
        occurrence: OccurrenceId,
        value: Content,
        now: Duration,
    ) -> Result<Quiesced<Accepted>, FireError> {
        self.advance(now);
        let t = self.transition(transition);
        if t.trigger != Trigger::Manual {
            return Err(FireError::NotManual(transition.to_string()));
        }
        if self.occs.contains_key(&occurrence) {
            return Err(FireError::DuplicateOccurrence(occurrence));
        }
        let (trace, mut input) = self
            .decide(&t, subject)
            .map_err(|why| FireError::NotEnabled {
                transition: transition.to_string(),
                subject: Subject::new(subject),
                why,
            })?;
        if let Some(field) = value.keys().find(|k| input.contains_key(*k)) {
            return Err(FireError::ValueCollides {
                transition: transition.to_string(),
                field: field.clone(),
            });
        }
        match self
            .spec
            .asks
            .keys()
            .find(|w| answer_transition(w) == transition)
        {
            Some(work) => {
                let OccurrenceId::Caller(id) = &occurrence else {
                    panic!("an answer with the occurrence {occurrence}");
                };
                self.answers
                    .insert(id.to_string(), (work.clone(), subject.to_string()));
            }
            None => {
                let occs = &self.occs;
                self.marks.retain(|(t, s), _| {
                    s.as_str() != subject
                        || occs
                            .values()
                            .any(|o| &o.transition == t && &o.subject == s && o.parked.is_some())
                });
            }
        }
        input.extend(value);
        let id = self.start(&t, subject, occurrence.clone(), trace, input, now);
        self.run_body(id, now);
        let requests = self.quiesce(now).map_err(FireError::NoQuiescence)?;
        Ok(Quiesced {
            value: Accepted(occurrence),
            requests,
            settled: std::mem::take(&mut self.handed),
        })
    }

    pub fn complete(
        &mut self,
        attempt: AttemptId,
        result: EffectResult,
        now: Duration,
    ) -> Result<Quiesced<Completion>, ExecError> {
        self.advance(now);
        let live = self.in_flight.remove(&attempt);
        let occ = match &live {
            Some(l) => l.occ.clone(),
            None => self
                .occs
                .iter()
                .find(|(_, o)| o.attempts.get(&attempt) == Some(&Answer::Open))
                .map(|(id, _)| id.clone())
                .ok_or(ExecError::UnknownAttempt(attempt))?,
        };
        let answer = match (&result, &live) {
            (EffectResult::Done(_), _) => Answer::Done,
            (EffectResult::Failed(_), _) => Answer::Failed,
            (EffectResult::Unknown(_), Some(_)) => Answer::Unknown,
            (EffectResult::Unknown(_), None) => Answer::Open,
        };
        let completion = self.observe(&occ, attempt, answer, live, result, now);
        self.quiesced(completion, now)
    }

    pub fn resolve(
        &mut self,
        occurrence: &OccurrenceId,
        resolution: Resolution,
        now: Duration,
    ) -> Result<Quiesced<()>, ExecError> {
        self.advance(now);
        if self.occs.get(occurrence).is_none_or(|o| o.parked.is_none()) {
            return Err(ExecError::NotParked(occurrence.clone()));
        }
        let o = &self.occs[occurrence];
        if matches!(resolution, Resolution::Retry)
            && self.running().contains_key(&key(&o.transition, &o.subject))
        {
            return Err(ExecError::RetryWhileRunning {
                transition: o.transition.clone(),
                subject: Subject::new(&o.subject),
            });
        }
        self.unpark(occurrence);
        match resolution {
            Resolution::Verify(outputs) => self.record(occurrence, outputs),
            Resolution::Retry => {
                self.occ_mut(occurrence).settled = None;
                self.issue(occurrence, false, now);
            }
            Resolution::Drop => {
                self.commit_consumption(occurrence);
                let cause = Cause::definite("dropped by the user");
                self.settle(occurrence, Settled::Failed(cause.clone()));
                self.run_failed(occurrence, &cause, now);
            }
        }
        self.quiesced((), now)
    }

    // --- firing ---

    fn occ_mut(&mut self, id: &OccurrenceId) -> &mut Occ {
        self.occs.get_mut(id).expect("a known occurrence")
    }

    fn run_key(&self, id: &OccurrenceId) -> Key {
        let o = &self.occs[id];
        key(&o.transition, &o.subject)
    }

    /// The take: the consumed tokens leave their places with no new version.
    fn start(
        &mut self,
        t: &Transition,
        s: &str,
        occ: OccurrenceId,
        trace: Trace,
        input: Content,
        now: Duration,
    ) -> AttemptId {
        if self
            .runs
            .get(&key(&t.name, s))
            .is_some_and(|r| r.retry_due.is_some())
        {
            self.end_run(&key(&t.name, s));
        }
        let mut taken_at = BTreeMap::new();
        let taken = t
            .consumes
            .iter()
            .map(|p| {
                let slot = self.slot_mut(p, s);
                taken_at.insert(p.clone(), slot.version);
                let c = slot
                    .content
                    .pop_front()
                    .expect("decide checked every consumed token");
                (p.clone(), c)
            })
            .collect();
        self.runs
            .entry(key(&t.name, s))
            .or_insert(Run {
                started: now,
                attempts: 0,
                retry_due: None,
            })
            .attempts += 1;
        let attempts = self
            .occs
            .get(&occ)
            .map_or_else(BTreeMap::new, |o| o.attempts.clone());
        let waits_on = trace
            .rows
            .iter()
            .filter(|(_, r)| !r.committed)
            .map(|(k, _)| k)
            .filter(|(p, rs)| rs != s || !t.consumes.contains(p))
            .flat_map(|row| {
                self.occs
                    .iter()
                    .filter(|(_, o)| o.settled.is_none() || o.parked.is_some())
                    .filter(|(_, o)| {
                        o.subject == row.1 && o.taken.iter().any(|(tp, _)| *tp == row.0)
                    })
                    .filter(|(id, _)| !self.superseded(&row.0, &row.1, id))
                    .map(|(id, _)| (row.clone(), id.clone()))
            })
            .collect();
        self.occs.insert(
            occ.clone(),
            Occ {
                transition: t.name.clone(),
                subject: s.to_string(),
                taken,
                taken_at,
                trace,
                input,
                settled: None,
                parked: None,
                attempts,
                waits_on,
                stale_rows: BTreeSet::new(),
                changed: BTreeMap::new(),
                held: None,
            },
        );
        self.launch(occ, now, false)
    }

    fn launch(&mut self, occ: OccurrenceId, now: Duration, probe: bool) -> AttemptId {
        let id = AttemptId(self.next_attempt);
        self.next_attempt += 1;
        self.in_flight.insert(
            id,
            Live {
                occ,
                started: now,
                probe,
            },
        );
        id
    }

    fn run_body(&mut self, id: AttemptId, now: Duration) {
        let occ = self.in_flight[&id].occ.clone();
        let t = self.transition(&self.occs[&occ].transition);
        match &t.body {
            Body::Pure(body) => {
                self.in_flight.remove(&id);
                let o = &self.occs[&occ];
                match body(&Subject::new(&o.subject), &o.input) {
                    Ok(outputs) => self.record(&occ, outputs),
                    Err(cause) => self.fail(&occ, cause, now),
                }
            }
            Body::Effectful(_) => self.request(id),
        }
    }

    fn request(&mut self, id: AttemptId) {
        let live = &self.in_flight[&id];
        let (occ, probe) = (live.occ.clone(), live.probe);
        let o = self.occ_mut(&occ);
        o.attempts.insert(id, Answer::Running);
        let req = EffectRequest {
            attempt: id,
            occurrence: occ.clone(),
            transition: Arc::from(o.transition.as_str()),
            subject: Subject::new(&o.subject),
            input: o.input.clone(),
            probe,
        };
        self.requests.push(req);
    }

    fn end_run(&mut self, run_key: &Key) {
        self.runs.remove(run_key);
    }

    fn issue(&mut self, occ: &OccurrenceId, probe: bool, now: Duration) {
        let id = self.launch(occ.clone(), now, probe);
        self.request(id);
    }

    /// Every attempt counts: Done when any is Done, Failed only when every
    /// one is Failed (EX-attempts.a).
    fn outcome(&self, occ: &OccurrenceId) -> Answer {
        let answers: Vec<Answer> = self.occs[occ].attempts.values().copied().collect();
        if answers.contains(&Answer::Done) {
            Answer::Done
        } else if answers.contains(&Answer::Running) {
            Answer::Running
        } else if answers.iter().all(|a| *a == Answer::Failed) {
            Answer::Failed
        } else {
            Answer::Unknown
        }
    }

    fn observe(
        &mut self,
        occ: &OccurrenceId,
        id: AttemptId,
        answer: Answer,
        live: Option<Live>,
        result: EffectResult,
        now: Duration,
    ) -> Completion {
        let probe = live.as_ref().is_some_and(|l| l.probe);
        let o = self.occ_mut(occ);
        o.attempts.insert(id, answer);
        if answer == Answer::Failed && probe {
            for a in o.attempts.values_mut() {
                if *a == Answer::Unknown {
                    *a = Answer::Failed;
                }
            }
        }
        if matches!(
            o.settled,
            Some(Settled::Done | Settled::OverChangedInputs { .. } | Settled::Failed(_))
        ) {
            return Completion::DroppedLate;
        }
        if o.held.is_some() {
            return Completion::DroppedLate;
        }
        if let (Some(l), EffectResult::Unknown(_)) = (&live, &result)
            && let Some(probe) = self.continuation(occ, l)
        {
            self.issue(occ, probe, now);
            return Completion::Recorded;
        }
        match self.outcome(occ) {
            Answer::Running => Completion::StillUnknown,
            Answer::Done => {
                let EffectResult::Done(outputs) = result else {
                    panic!("{occ} is Done by an earlier attempt but did not settle");
                };
                self.unpark(occ);
                self.record(occ, outputs);
                Completion::Recorded
            }
            Answer::Failed => {
                let EffectResult::Failed(cause) = result else {
                    panic!("{occ} is Failed by earlier attempts but did not settle");
                };
                let cause = if probe {
                    Cause::definite(format!("the goal does not hold: {}", cause.text))
                } else {
                    cause
                };
                self.unpark(occ);
                self.fail(occ, cause, now);
                Completion::Recorded
            }
            Answer::Unknown | Answer::Open => {
                if live.is_none() {
                    return Completion::StillUnknown;
                }
                let cause = match result {
                    EffectResult::Unknown(cause) => cause,
                    EffectResult::Failed(cause) => Cause::definite(format!(
                        "{}; an earlier attempt may have taken effect",
                        cause.text
                    )),
                    EffectResult::Done(_) => unreachable!("a Done settles Done"),
                };
                self.park(occ, cause);
                Completion::Recorded
            }
        }
    }

    /// The attempt a receiver runs after an unknown outcome: `Some(probe)`,
    /// or `None` when the outcome parks.
    fn continuation(&mut self, occ: &OccurrenceId, live: &Live) -> Option<bool> {
        let t = self.transition(&self.occs[occ].transition);
        let Body::Effectful(receiver) = &t.body else {
            panic!("a pure firing of '{}' has an unknown outcome", t.name);
        };
        match *receiver {
            Receiver::Keyed if !live.probe => {
                let run_key = self.run_key(occ);
                let run = self.runs.get_mut(&run_key)?;
                let retry = t.retry.expect("a Keyed receiver has a count bound");
                if run.attempts >= retry.max_attempts {
                    return None;
                }
                run.attempts += 1;
                Some(false)
            }
            Receiver::StateProbe if !live.probe => Some(true),
            _ => None,
        }
    }

    /// The first READ row whose version moved: a consumed row is held by the
    /// firing (REV11-running.a) and cannot be stale.
    pub fn stale(&self, occ: &OccurrenceId) -> Option<Key> {
        let o = &self.occs[occ];
        if let Some(row) = o.stale_rows.first() {
            return Some(row.clone());
        }
        o.trace
            .rows
            .iter()
            .filter(|((p, s), _)| *s != o.subject || o.taken.iter().all(|(held, _)| held != p))
            .find(|((p, s), r)| self.version(p, s) != r.version)
            .map(|(k, _)| k.clone())
    }

    /// The first row `occ` read whose view differs from the committed front
    /// of that row: its tokens plus the tokens open takes hold from it. Rows
    /// it consumed, executor places and derived places are no committed
    /// state.
    fn committed_view_stale(&self, occ: &OccurrenceId) -> Option<String> {
        let o = &self.occs[occ];
        o.trace
            .rows
            .iter()
            .filter(|((p, s), _)| *s != o.subject || o.taken.iter().all(|(held, _)| held != p))
            .filter(|((p, _), _)| {
                executor_place(&self.spec, p).is_none()
                    && matches!(self.place(p), PlaceSpec::Stored { .. })
            })
            .find_map(|((p, s), r)| {
                let front = self.committed_front(p, s);
                let same = r.present == front.is_some()
                    && r.fields
                        .iter()
                        .all(|(f, v)| front.and_then(|c| c.get(f)) == v.as_ref());
                (!same).then(|| {
                    format!("{occ} committed on {p} of {s}: read {r:?}, committed front {front:?}")
                })
            })
    }

    /// The open take that holds the committed front ahead of the row's own
    /// head: an asked work waits for it.
    fn front_taker(&self, place: &str, subject: &str) -> Option<&OccurrenceId> {
        let front = self.committed_token(place, subject)?.id;
        if self
            .own_front(place, subject)
            .is_some_and(|t| t.id == front)
        {
            return None;
        }
        self.held_tokens(place, subject)
            .find(|(_, t)| t.id == front)
            .map(|(id, _)| id)
    }

    fn committed_front(&self, place: &str, subject: &str) -> Option<&Content> {
        self.committed_token(place, subject).map(|t| &t.content)
    }

    /// The token a row shows in the committed state: in a FIFO the oldest of
    /// its own and the held ones; a single-token row's own token is newer
    /// than a held one.
    fn committed_token(&self, place: &str, subject: &str) -> Option<&Tok> {
        let own = self.own_front(place, subject);
        let held = self.held_tokens(place, subject).map(|(_, t)| t);
        if self.is_fifo(place) {
            held.chain(own).min_by_key(|t| t.id)
        } else {
            own.or_else(|| held.max_by_key(|t| t.id))
        }
    }

    fn own_front(&self, place: &str, subject: &str) -> Option<&Tok> {
        self.slots
            .get(&key(place, subject))
            .and_then(|s| s.content.front())
    }

    /// The tokens of a row that open takes hold and would put back on
    /// failure: a superseded one never comes back.
    fn held_tokens<'m>(
        &'m self,
        place: &str,
        subject: &str,
    ) -> impl Iterator<Item = (&'m OccurrenceId, &'m Tok)> {
        self.occs
            .iter()
            .filter(move |(id, o)| o.subject == subject && self.open_take(id))
            .filter_map(move |(id, o)| {
                o.taken
                    .iter()
                    .find(|(tp, _)| tp == place)
                    .filter(|_| !self.superseded(place, subject, id))
                    .map(|(_, t)| (id, t))
            })
    }

    /// Whether `occ` holds its taken tokens uncommitted: running, parked or
    /// a held reader.
    pub fn open_take(&self, occ: &OccurrenceId) -> bool {
        self.occs
            .get(occ)
            .is_some_and(|o| o.settled.is_none() || o.parked.is_some())
    }

    pub fn dirty_commits(&self) -> &[String] {
        &self.dirty
    }

    pub fn held(&self) -> Vec<(OccurrenceId, Vec<holon_net::exec::WaitEdge>)> {
        self.occs
            .iter()
            .filter(|(_, o)| o.held.is_some())
            .map(|(id, o)| {
                let edges = o
                    .waits_on
                    .iter()
                    .map(|((p, s), take)| (Place::new(p), Subject::new(s), take.clone()))
                    .collect();
                (id.clone(), edges)
            })
            .collect()
    }

    /// Whether the compare-and-set of a fact into a read row fails: that row
    /// moved since the firing read it, or a failed take put back a token the
    /// firing missed there (322/E3.c). Another input having changed
    /// does not withhold the fact.
    fn moved_read_row(&self, occ: &OccurrenceId, out: &Output) -> bool {
        let row = key(&out.place, &out.subject);
        let o = &self.occs[occ];
        self.read_row(occ, out)
            && (o.stale_rows.contains(&row)
                || self.version(&out.place, &out.subject) != o.trace.rows[&row].version)
    }

    /// Whether the firing read the row this output writes, so a put compares
    /// against the version in its trace. A consumed row is held, not read.
    fn read_row(&self, occ: &OccurrenceId, out: &Output) -> bool {
        let o = &self.occs[occ];
        let t = self.transition(&o.transition);
        let inhibit_only = t.inhibits.iter().any(|p| p == out.place.as_str())
            && !t.reads.iter().any(|p| p == out.place.as_str())
            && !t.consumes.iter().any(|p| p == out.place.as_str());
        o.trace.rows.contains_key(&key(&out.place, &out.subject))
            && !inhibit_only
            && (out.subject.as_str() != o.subject
                || o.taken.iter().all(|(held, _)| held != out.place.as_str()))
    }

    /// Every output compares and sets against the read trace, a fact into a
    /// row the firing read included (322/E3.c), so the staleness decides
    /// before any put. A stale pure firing rolls back. A stale effect
    /// happened, so its consumption commits and each output goes to the
    /// place's candidate, or applies on a data-class place, or is withheld;
    /// the settle discloses it.
    fn record(&mut self, occ: &OccurrenceId, outputs: Vec<Output>) {
        if !self.occs[occ].waits_on.is_empty() && self.stale(occ).is_none() {
            let o = self.occ_mut(occ);
            o.settled = None;
            o.held = Some(outputs);
            return;
        }
        let o = &self.occs[occ];
        let t = self.transition(&o.transition);
        let (facts, rows): (Vec<_>, Vec<_>) = outputs
            .into_iter()
            .partition(|out| t.facts.iter().any(|f| f == out.place.as_str()));
        let by = o.transition.clone();
        let Some((place, subject)) = self.stale(occ) else {
            if let Some(dirty) = self.committed_view_stale(occ) {
                self.dirty.push(dirty);
            }
            for f in facts {
                self.put(&f.place, &f.subject, f.content, Some(&by));
            }
            let run_key = self.run_key(occ);
            self.marks.remove(&run_key);
            let rows = rows.into_iter().map(|r| (Head::default(), r)).collect();
            self.commit(occ, rows);
            return self.settle(occ, Settled::Done);
        };
        let cause = Cause::definite(format!(
            "stale inputs: {place} of {subject} changed since '{}' read it",
            t.name
        ));
        if matches!(t.body, Body::Pure(_)) {
            // A pure firing that never committed is no try.
            self.rollback(occ);
            let run_key = self.run_key(occ);
            if let Some(run) = self.runs.get_mut(&run_key) {
                run.attempts -= 1;
            }
            self.settle(occ, Settled::Failed(cause));
            return;
        }
        let mut routes = Vec::new();
        for f in facts {
            if self.moved_read_row(occ, &f) {
                routes.push(Routed {
                    place: f.place.clone(),
                    subject: f.subject.clone(),
                    route: Route::Withheld,
                });
            } else {
                self.put(&f.place, &f.subject, f.content, Some(&by));
            }
        }
        let trace = &self.occs[occ].trace;
        let mut kept = Vec::new();
        for out in &rows {
            let route = match self.place(&out.place) {
                PlaceSpec::Stored {
                    candidate: Some(c), ..
                } => {
                    let base = trace
                        .rows
                        .get(&key(&out.place, &out.subject))
                        .map_or(Value::Null, |r| fields_value(&r.fields));
                    let head = Head {
                        candidate: true,
                        ..Head::default()
                    };
                    kept.push((
                        head,
                        Output::new(
                            c,
                            &out.subject,
                            Content::from([
                                ("base".to_string(), base),
                                (
                                    "output".to_string(),
                                    Value::Object(out.content.clone().into_iter().collect()),
                                ),
                                ("trace".to_string(), trace.as_value()),
                            ]),
                        ),
                    ));
                    Route::Candidate(Place::new(c))
                }
                PlaceSpec::Stored {
                    class: Class::Data, ..
                } => {
                    kept.push((Head::default(), out.clone()));
                    Route::Applied
                }
                _ => Route::Withheld,
            };
            routes.push(Routed {
                place: out.place.clone(),
                subject: out.subject.clone(),
                route,
            });
        }
        let (run_key, seen) = (self.run_key(occ), self.occs[occ].trace.seen());
        if self.marks.get(&run_key).is_some_and(|(s, _)| *s != seen) {
            self.marks.remove(&run_key);
        }
        self.commit(occ, kept);
        self.settle(occ, Settled::OverChangedInputs { cause, routes });
    }

    fn commit(&mut self, occ: &OccurrenceId, rows: Vec<(Head, Output)>) {
        let mut before: BTreeMap<Key, Option<Content>> = BTreeMap::new();
        if let OccurrenceId::Work { .. } = occ {
            let o = &self.occs[occ];
            let answered = self.answered_of(&o.transition);
            for (p, c) in &o.taken {
                if self.content(p, &o.subject).is_none() && Some(p) != answered.as_ref() {
                    before.insert(key(p, &o.subject), Some(c.content.clone()));
                }
            }
            for (_, out) in &rows {
                before
                    .entry(key(&out.place, &out.subject))
                    .or_insert_with(|| self.content(&out.place, &out.subject).cloned());
            }
        }
        let by = self.occs[occ].transition.clone();
        self.commit_consumption(occ);
        for (head, out) in rows {
            self.put_with(&out.place, &out.subject, head, out.content, Some(&by));
        }
        if !before.is_empty() {
            let delta = before
                .into_iter()
                .map(|(k, c)| {
                    let version = self.version(&k.0, &k.1);
                    (k, (c, version))
                })
                .collect();
            self.deltas.insert(occ.clone(), delta);
        }
        let run_key = self.run_key(occ);
        self.end_run(&run_key);
    }

    fn settle(&mut self, occ: &OccurrenceId, settled: Settled) {
        self.occ_mut(occ).settled = Some(settled.clone());
        self.handed.push((occ.clone(), settled));
    }

    /// The taken tokens leave the net: their places get a new version, unless
    /// a newer token was written meanwhile.
    fn commit_consumption(&mut self, occ: &OccurrenceId) {
        let o = &self.occs[occ];
        let (places, s): (Vec<String>, String) = (
            o.taken.iter().map(|(p, _)| p.clone()).collect(),
            o.subject.clone(),
        );
        let by: Arc<str> = Arc::from(o.transition.as_str());
        for p in places {
            let fifo = self.is_fifo(&p);
            let slot = self.slot_mut(&p, &s);
            let before = slot.version;
            if fifo || slot.content.is_empty() {
                slot.version += 1;
                slot.writer = Some(Arc::clone(&by));
            }
            let after = slot.version;
            let edge = (key(&p, &s), occ.clone());
            for r in self.occs.values_mut() {
                if r.waits_on.remove(&edge)
                    && let Some(read) = r.trace.rows.get_mut(&edge.0)
                    && read.version == before
                {
                    read.version = after;
                }
            }
        }
    }

    /// The taken tokens go back with no new version, unless a newer token was
    /// written meanwhile.
    fn rollback(&mut self, occ: &OccurrenceId) {
        let o = &self.occs[occ];
        let (taken, s) = (o.taken.clone(), o.subject.clone());
        for (p, c) in taken {
            let fifo = self.is_fifo(&p);
            let back = !self.superseded(&p, &s, occ);
            let token = c.id;
            let slot = self.slot_mut(&p, &s);
            if fifo {
                let at = slot.content.partition_point(|t| t.id < c.id);
                slot.content.insert(at, c);
            } else if back {
                slot.content.push_back(c);
            }
            let edge = (key(&p, &s), occ.clone());
            for o in self.occs.values_mut() {
                if o.waits_on.remove(&edge) && back {
                    o.stale_rows.insert(edge.0.clone());
                    if o.held.is_some() {
                        o.changed.insert(edge.0.clone(), token);
                    }
                }
            }
        }
    }

    /// Whether a failed `take` drops its token of `place`: a single-token
    /// row moved since the take, which only a newer token can do.
    fn superseded(&self, place: &str, subject: &str, take: &OccurrenceId) -> bool {
        !self.is_fifo(place) && self.version(place, subject) != self.occs[take].taken_at[place]
    }

    /// A failure or timeout port token: its cause is its data, so a new
    /// cause is a new version.
    fn put_port(&mut self, port: &str, subject: &str, cause: &Cause, by: &str) {
        let head = Head {
            cause: Some(cause.text.clone()),
            ..Head::default()
        };
        let data = Content::from([("cause".to_string(), Value::String(cause.text.clone()))]);
        self.put_with(port, subject, head, data, Some(by));
    }

    fn set_mark(&mut self, occ: &OccurrenceId, cause: &Cause) {
        let seen = self.occs[occ].trace.seen();
        self.marks.insert(self.run_key(occ), (seen, cause.clone()));
    }

    fn fail(&mut self, occ: &OccurrenceId, cause: Cause, now: Duration) {
        self.rollback(occ);
        self.set_mark(occ, &cause);
        self.settle(occ, Settled::Failed(cause.clone()));
        self.run_failed(occ, &cause, now);
    }

    /// A retry while the count bound allows, else the run settles failed and
    /// the failure port gets a token.
    fn run_failed(&mut self, occ: &OccurrenceId, cause: &Cause, now: Duration) {
        let run_key = self.run_key(occ);
        let t = self.transition(&run_key.0);
        let Some(run) = self.runs.get_mut(&run_key) else {
            return;
        };
        if cause.retryable
            && let Some(retry) = t.retry
            && run.attempts < retry.max_attempts
        {
            run.retry_due = Some(now + retry.backoff);
            return;
        }
        self.end_run(&run_key);
        if let Some(port) = &t.on_failure {
            self.put_port(port, &run_key.1, cause, &run_key.0);
        }
    }

    /// An unknown outcome is no failure: the run stays open, the input stays
    /// taken, the occurrence is disclosed in `OutcomeUnknown`.
    fn park(&mut self, occ: &OccurrenceId, cause: Cause) {
        self.set_mark(occ, &cause);
        let o = self.occ_mut(occ);
        o.parked = Some(cause.text.clone());
        o.settled = Some(Settled::OutcomeUnknown(cause));
    }

    fn unpark(&mut self, occ: &OccurrenceId) {
        self.occ_mut(occ).parked = None;
    }

    /// Every wait on a parked take, derived again from both sources: an
    /// open reader with an edge to it, and an asked work whose committed
    /// front it holds. One condition per (take, reader), in that order.
    fn derive_parked_waits(&mut self) {
        let mut waits = BTreeMap::new();
        for (rid, r) in self.occs.iter().filter(|(id, _)| self.open_take(id)) {
            for (_, take) in &r.waits_on {
                let t = &self.occs[take];
                if t.parked.is_some() {
                    waits.insert(
                        (take.clone(), rid.clone()),
                        Condition::WaitsOnParkedTake {
                            reader: Arc::from(r.transition.as_str()),
                            subject: Subject::new(&r.subject),
                            reader_occurrence: rid.clone(),
                            take: Arc::from(t.transition.as_str()),
                            take_occurrence: take.clone(),
                        },
                    );
                }
            }
        }
        for t in &self.spec.transitions {
            let Some(answered) = self.answered_of(&t.name) else {
                continue;
            };
            let subjects: BTreeSet<String> = self
                .slots
                .iter()
                .filter(|((p, _), slot)| *p == answered && !slot.content.is_empty())
                .map(|((_, s), _)| s.clone())
                .collect();
            for s in subjects {
                for p in &t.consumes {
                    let Some(take) = self.front_taker(p, &s) else {
                        continue;
                    };
                    let taker = &self.occs[take];
                    if taker.parked.is_none() {
                        continue;
                    }
                    let Value::String(answer) = self.answered_field(&answered, &s, ANSWER_ID_KEY)
                    else {
                        panic!("an Answered token without a text answer id");
                    };
                    let reader_occurrence = work_occurrence(&t.name, &answer);
                    waits.insert(
                        (take.clone(), reader_occurrence.clone()),
                        Condition::WaitsOnParkedTake {
                            reader: Arc::from(t.name.as_str()),
                            subject: Subject::new(&s),
                            reader_occurrence,
                            take: Arc::from(taker.transition.as_str()),
                            take_occurrence: take.clone(),
                        },
                    );
                }
            }
        }
        self.conditions
            .retain(|c| !matches!(c, Condition::WaitsOnParkedTake { .. }));
        self.conditions.extend(waits.into_values());
    }

    /// Records every held reader whose takes all committed or failed, or that
    /// a write made stale, until none is left.
    fn release_held(&mut self) {
        while let Some(occ) = self
            .occs
            .iter()
            .find(|(id, o)| o.held.is_some() && (o.waits_on.is_empty() || self.stale(id).is_some()))
            .map(|(id, _)| id.clone())
        {
            let outputs = self.occ_mut(&occ).held.take().expect("found above");
            self.record(&occ, outputs);
        }
    }

    fn timers(&mut self, now: Duration) {
        let hung: Vec<AttemptId> = self
            .in_flight
            .iter()
            .filter(|(_, l)| {
                let t = self.transition(&self.occs[&l.occ].transition);
                t.abandon.is_some_and(|d| l.started + d <= now)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in hung {
            let live = self.in_flight.remove(&id).expect("listed above");
            let cause = Cause::definite(format!("abandoned: no result since {:?}", live.started));
            let occ = live.occ.clone();
            self.observe(
                &occ,
                id,
                Answer::Open,
                Some(live),
                EffectResult::Unknown(cause),
                now,
            );
        }
        let keys: Vec<Key> = self.runs.keys().cloned().collect();
        for k in keys {
            let t = self.transition(&k.0);
            let run = &self.runs[&k];
            if t.run_timer.is_some_and(|d| run.started + d <= now) {
                self.end_run(&k);
                if let Some(port) = &t.on_timeout {
                    let cause = Cause::definite(format!("run timer of '{}' expired", k.0));
                    self.put_port(port, &k.1, &cause, &k.0);
                }
            } else if run.retry_due.is_some_and(|due| due <= now) {
                self.runs.get_mut(&k).expect("listed above").retry_due = None;
                self.marks.remove(&k);
            }
        }
    }
}
