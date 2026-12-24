//! The `Tokens` facade over the L0 store keeps the marking rules of the
//! executor's own row map: `Reference` below is that map, with a take's
//! tokens held in a span of `<T>.Running` or `OutcomeUnknown`. Every drawn
//! call runs on both; after each one every row, version, writer, subject
//! list, pool count and the call's answer agree, and a restore that brings a
//! row back to the tokens it held at the take brings back its L0 stamp.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::Arc;

use proptest::prelude::*;

use super::*;

const S: &str = "S";
const R: &str = "R";
const F: &str = "F";
const P: &str = "P";
const O: &str = "T.Running";
const U: &str = OUTCOME_UNKNOWN;
const Q: &str = "T.RetryPending";
const D: &str = "T.UndoPending";
const POOL_SIZE: u32 = 2;
const PLACES: [&str; 8] = [S, R, F, P, O, U, Q, D];
const SUBJECTS: [&str; 2] = ["a", "b"];

fn places() -> BTreeMap<Place, PlaceDef<i32>> {
    let def = |capacity, pool| PlaceDef {
        class: Class::Process,
        kind: PlaceKind::Stored { candidate: None },
        capacity,
        pool,
    };
    BTreeMap::from([
        (Place::new(S), def(Capacity::Single, None)),
        (Place::new(R), def(Capacity::Register, None)),
        (Place::new(F), def(Capacity::Fifo, None)),
        (Place::new(P), def(Capacity::Fifo, Some(POOL_SIZE))),
        (Place::new(O), def(Capacity::Single, None)),
        (Place::new(U), def(Capacity::Single, None)),
        (Place::new(Q), def(Capacity::Single, None)),
        (Place::new(D), def(Capacity::Single, None)),
    ])
}

fn owned() -> BTreeSet<Place> {
    [O, U, Q, D].into_iter().map(Place::new).collect()
}

#[derive(Clone, Debug)]
enum Op {
    Put {
        place: usize,
        subject: usize,
        value: i32,
        by_net: bool,
    },
    Take {
        place: usize,
        subject: usize,
    },
    Restore(usize),
    Commit(usize),
    /// Parks an open take into `OutcomeUnknown`, or takes a parked one back
    /// into `<T>.Running`.
    Park(usize),
    Remove {
        place: usize,
        subject: usize,
    },
    Mark {
        subject: usize,
        on: bool,
    },
    /// An undo starts or stops to wait for a row of `subject`.
    Owe {
        subject: usize,
        on: bool,
    },
}

fn arb_op() -> impl Strategy<Value = Op> {
    let place = 0..4usize;
    let subject = 0..SUBJECTS.len();
    prop_oneof![
        4 => (place.clone(), subject.clone(), 0..3i32, any::<bool>())
            .prop_map(|(place, subject, value, by_net)| Op::Put { place, subject, value, by_net }),
        3 => (place.clone(), subject.clone()).prop_map(|(place, subject)| Op::Take { place, subject }),
        2 => any::<usize>().prop_map(Op::Restore),
        2 => any::<usize>().prop_map(Op::Commit),
        1 => any::<usize>().prop_map(Op::Park),
        1 => (place, subject.clone()).prop_map(|(place, subject)| Op::Remove { place, subject }),
        1 => (subject.clone(), any::<bool>()).prop_map(|(subject, on)| Op::Mark { subject, on }),
        1 => (subject, any::<bool>()).prop_map(|(subject, on)| Op::Owe { subject, on }),
    ]
}

/// The executor's row map the facade replaced: a token queue, a version, a
/// writer and a reservation per (place, subject); a pool is a FIFO row of
/// `size` tokens.
#[derive(Default)]
struct Reference {
    rows: BTreeMap<(Place, Subject), RefRow>,
    next_id: u64,
    fifo: BTreeSet<Place>,
    pools: BTreeMap<Place, u32>,
    lent: BTreeMap<Place, u32>,
}

#[derive(Default)]
struct RefRow {
    version: u64,
    writer: Option<Arc<str>>,
    tokens: VecDeque<Token<i32>>,
    reserved: bool,
}

impl Reference {
    fn new() -> Self {
        let mut r = Reference {
            fifo: BTreeSet::from([Place::new(F), Place::new(P)]),
            pools: BTreeMap::from([(Place::new(P), POOL_SIZE)]),
            ..Reference::default()
        };
        for _ in 0..POOL_SIZE {
            r.put(
                &Place::new(P),
                &Subject::new(POOL_SUBJECT),
                pool_payload(),
                None,
            )
            .expect("an empty pool takes its size");
        }
        r
    }

    fn at(&self, place: &Place, subject: &Subject) -> (Place, Subject) {
        if self.pools.contains_key(place) {
            (place.clone(), Subject::new(POOL_SUBJECT))
        } else {
            (place.clone(), subject.clone())
        }
    }

    fn row(&mut self, place: &Place, subject: &Subject) -> &mut RefRow {
        let at = self.at(place, subject);
        self.rows.entry(at).or_default()
    }

    fn put(
        &mut self,
        place: &Place,
        subject: &Subject,
        payload: Payload<i32>,
        by: Writer,
    ) -> Result<(), PoolFull> {
        if let Some(&size) = self.pools.get(place) {
            let held = self.row(place, subject).tokens.len();
            let lent = self.lent.get(place).copied().unwrap_or(0);
            if held + lent as usize >= size as usize {
                return Err(PoolFull);
            }
        }
        let id = self.next_id;
        let fifo = self.fifo.contains(place);
        let row = self.row(place, subject);
        let token = Token {
            id,
            envelope: Envelope::default(),
            payload,
        };
        if fifo {
            row.tokens.push_back(token);
        } else if row
            .tokens
            .front()
            .is_some_and(|t| t.payload == token.payload)
        {
            return Ok(());
        } else {
            row.tokens = VecDeque::from([token]);
        }
        row.version += 1;
        row.writer = by.cloned();
        self.next_id += 1;
        self.supersede(place, subject);
        Ok(())
    }

    /// A content change of a non-FIFO row: every marker that holds a token
    /// from it records that.
    fn supersede(&mut self, place: &Place, subject: &Subject) {
        if self.fifo.contains(place) {
            return;
        }
        let at = self.at(place, subject);
        let pools = self.pools.clone();
        for ((_, k), row) in self.rows.iter_mut() {
            for t in row.tokens.iter_mut() {
                let (of, held) = match &mut t.payload {
                    Payload::Running { held, .. } => (k.clone(), held),
                    Payload::Parked { subject, held, .. } => (subject.clone(), held),
                    _ => continue,
                };
                for e in held.iter_mut() {
                    let of = if pools.contains_key(&e.place) {
                        Subject::new(POOL_SUBJECT)
                    } else {
                        of.clone()
                    };
                    if (e.place.clone(), of) == at {
                        e.superseded = true;
                    }
                }
            }
        }
    }

    fn take(
        &mut self,
        holding: &(Place, Subject),
        occurrence: &OccurrenceId,
        place: &Place,
        subject: &Subject,
        hidden: bool,
        retry: bool,
    ) -> (u64, Token<i32>) {
        if retry {
            self.row(&Place::new(Q), subject).tokens.clear();
        }
        let marker_id = self.next_id;
        self.next_id += 1;
        let row = self.row(place, subject);
        let version = row.version;
        let token = if hidden {
            row.reserved = true;
            row.tokens.front().cloned()
        } else {
            row.tokens.pop_front()
        }
        .expect("a take of an available row");
        // Every pool unit reads as the pool's one unit token, the first id.
        let pool = self.pools.contains_key(place);
        if pool {
            *self.lent.entry(place.clone()).or_default() += 1;
        }
        let marker = Token {
            id: marker_id,
            envelope: Envelope::default(),
            payload: Payload::Running {
                occurrence: occurrence.clone(),
                held: vec![HeldFrom {
                    place: place.clone(),
                    token: if pool { 0 } else { token.id },
                    superseded: false,
                }],
            },
        };
        let span = self.row(&holding.0, &holding.1);
        span.tokens.push_back(marker);
        if !hidden {
            span.tokens.push_back(token.clone());
        }
        (version, token)
    }

    fn fresh(&mut self, payload: Payload<i32>) -> Token<i32> {
        self.next_id += 1;
        Token {
            id: self.next_id - 1,
            envelope: Envelope::default(),
            payload,
        }
    }

    /// The span of `occurrence` in the holding row: its marker and the
    /// tokens behind it up to the next marker.
    fn span(
        &mut self,
        holding: &(Place, Subject),
        occurrence: &OccurrenceId,
    ) -> std::ops::Range<usize> {
        let row = &self.row(&holding.0, &holding.1).tokens;
        let marker =
            |t: &Token<i32>| matches!(t.payload, Payload::Running { .. } | Payload::Parked { .. });
        let start = row
            .iter()
            .position(|t| match &t.payload {
                Payload::Running { occurrence: o, .. } => o == occurrence,
                Payload::Parked { .. } => true,
                _ => false,
            })
            .expect("a span");
        let end = (start + 1..row.len())
            .find(|&i| marker(&row[i]))
            .unwrap_or(row.len());
        start..end
    }

    /// Takes token `id` out of the span; `None` when the take left it in its
    /// row (the hidden twin).
    fn unhold(
        &mut self,
        holding: &(Place, Subject),
        occurrence: &OccurrenceId,
        id: u64,
    ) -> Option<Token<i32>> {
        let span = self.span(holding, occurrence);
        let row = &mut self.row(&holding.0, &holding.1).tokens;
        let i = (span.start + 1..span.end).find(|&i| row[i].id == id)?;
        row.remove(i)
    }

    fn release(&mut self, holding: &(Place, Subject), occurrence: &OccurrenceId) {
        let span = self.span(holding, occurrence);
        assert_eq!(span.len(), 1, "a released span holds no token");
        self.row(&holding.0, &holding.1).tokens.remove(span.start);
    }

    fn rehold(
        &mut self,
        from: &(Place, Subject),
        occurrence: &OccurrenceId,
        to: &(Place, Subject),
        marker: impl FnOnce(Vec<HeldFrom>) -> Payload<i32>,
    ) {
        let span = self.span(from, occurrence);
        let held = match &self.row(&from.0, &from.1).tokens[span.start].payload {
            Payload::Running { held, .. } | Payload::Parked { held, .. } => held.clone(),
            other => panic!("a span starts with {other:?}"),
        };
        let marker = self.fresh(marker(held));
        let row = &mut self.row(&from.0, &from.1).tokens;
        let moved: Vec<Token<i32>> = row.drain(span).skip(1).collect();
        let to = &mut self.row(&to.0, &to.1).tokens;
        to.push_back(marker);
        to.extend(moved);
    }

    fn unlend(&mut self, place: &Place) {
        if self.pools.contains_key(place) {
            *self.lent.get_mut(place).expect("lent") -= 1;
        }
    }

    fn restore(
        &mut self,
        holding: &(Place, Subject),
        occurrence: &OccurrenceId,
        place: &Place,
        subject: &Subject,
        token: &Token<i32>,
        superseded: bool,
    ) -> bool {
        self.unhold(holding, occurrence, token.id);
        self.unlend(place);
        let fifo = self.fifo.contains(place);
        let row = self.row(place, subject);
        row.reserved = false;
        if superseded || row.tokens.iter().any(|t| t.id == token.id) {
            return false;
        }
        if fifo {
            let at = row.tokens.partition_point(|t| t.id < token.id);
            row.tokens.insert(at, token.clone());
        } else {
            row.tokens.push_back(token.clone());
        }
        true
    }

    fn remove(&mut self, place: &Place, subject: &Subject, by: Writer) {
        let row = self.row(place, subject);
        row.tokens.pop_front().expect("a removal of a held row");
        row.version += 1;
        row.writer = by.cloned();
        self.supersede(place, subject);
    }

    fn commit_consumption(
        &mut self,
        holding: &(Place, Subject),
        occurrence: &OccurrenceId,
        place: &Place,
        subject: &Subject,
        token: u64,
        by: &Arc<str>,
    ) -> (u64, u64) {
        self.unhold(holding, occurrence, token);
        self.unlend(place);
        let fifo = self.fifo.contains(place);
        let row = self.row(place, subject);
        let before = row.version;
        if row.reserved {
            row.reserved = false;
            row.tokens.pop_front();
            row.version += 1;
        } else if fifo || row.tokens.is_empty() {
            row.version += 1;
        }
        let after = row.version;
        if after != before {
            row.writer = Some(by.clone());
            self.supersede(place, subject);
        }
        (before, after)
    }

    fn mark_slot(&mut self, place: &Place, subject: &Subject, payload: Option<Payload<i32>>) {
        let id = self.next_id;
        self.next_id += 1;
        self.row(place, subject).tokens = payload
            .map(|payload| Token {
                id,
                envelope: Envelope::default(),
                payload,
            })
            .into_iter()
            .collect();
    }
}

fn pool_payload() -> Payload<i32> {
    Payload::Record(Record::new())
}

fn payload(place: &str, value: i32) -> Payload<i32> {
    if place == P {
        pool_payload()
    } else {
        Payload::Record(Record::from([("v".to_string(), value)]))
    }
}

/// One open take on both sides: the place, subject, the version it took at,
/// the token each side handed out, the row holding it, and the origin row's
/// token ids and L0 stamp just before the take.
struct Open {
    place: Place,
    subject: Subject,
    taken_at: u64,
    sut: Token<i32>,
    reference: Token<i32>,
    occurrence: OccurrenceId,
    holding: (Place, Subject),
    before: (Vec<u64>, MemRowStamp),
}

/// The supersession the marker of `o`'s span records for its token.
fn recorded_superseded(sut: &Tokens<i32>, o: &Open) -> bool {
    let marker = sut
        .row(&o.holding.0, &o.holding.1)
        .find(|t| match &t.payload {
            Payload::Running { occurrence, .. } | Payload::Parked { occurrence, .. } => {
                *occurrence == o.occurrence
            }
            _ => false,
        })
        .expect("an open take has a marker");
    let (Payload::Running { held, .. } | Payload::Parked { held, .. }) = &marker.payload else {
        unreachable!()
    };
    held.iter()
        .find(|e| e.place == o.place)
        .expect("the marker names the taken place")
        .superseded
}

fn ids(sut: &Tokens<i32>, p: &Place, s: &Subject) -> Vec<u64> {
    sut.row(p, s).map(|t| t.id).collect()
}

fn running(s: &Subject) -> (Place, Subject) {
    (Place::new(O), s.clone())
}

/// Moves an open take's span between `<T>.Running` and `OutcomeUnknown` on
/// both sides.
fn toggle_park(sut: &mut Tokens<i32>, reference: &mut Reference, o: &mut Open) {
    let (to, park) = if o.holding.0.as_str() == O {
        let to = (Place::new(U), Subject::new(&o.occurrence.to_string()));
        (to, true)
    } else {
        (running(&o.subject), false)
    };
    let (occurrence, subject) = (o.occurrence.clone(), o.subject.clone());
    let marker = |held| {
        if park {
            Payload::Parked {
                transition: Arc::from("T"),
                occurrence: occurrence.clone(),
                subject: subject.clone(),
                cause: Cause::definite("unknown"),
                held,
            }
        } else {
            Payload::Running {
                occurrence: occurrence.clone(),
                held,
            }
        }
    };
    sut.rehold(&o.holding, &o.occurrence, &to, marker);
    reference.rehold(&o.holding, &o.occurrence, &to, marker);
    o.holding = to;
}

/// `hidden`: the hidden-reservation twin, which reserves on every take.
/// A kernel of one take of `place` by `T`, fired by the L0 atomic fire as
/// the executor fires its takes; with `retry` it consumes the pending retry.
fn take_kernel(
    sut: &Tokens<i32>,
    place: &Place,
    hidden: bool,
    retry: bool,
) -> petri_net::Net<TokenKinds<i32>> {
    let mut b = petri_net::NetBuilder::default();
    for (p, d) in sut.store.places() {
        b.place(p, d);
    }
    b.transition(
        TakeSpec {
            name: Arc::from("T"),
            trigger: petri_net::Trigger::Auto,
            priority: 0,
            consumes: vec![place.clone()],
            units: sut.units(),
            hidden,
            retry,
            stored: sut.places.clone(),
            same_key_reads: vec![place.clone()],
            gate: Arc::new(|_, _| true),
        }
        .transition(),
    );
    b.build().expect("a one-take kernel builds")
}

fn run(ops: &[Op], hidden: bool) -> Result<(), TestCaseError> {
    let mut sut = Tokens::new(&places(), &owned());
    let mut reference = Reference::new();
    let mut open: Vec<Open> = Vec::new();
    let net: Arc<str> = Arc::from("T");
    agree(&sut, &reference, "init")?;
    for (i, op) in ops.iter().enumerate() {
        let what = format!("op {i} {op:?}");
        match *op {
            Op::Put {
                place,
                subject,
                value,
                by_net,
            } => {
                let (p, s) = (Place::new(PLACES[place]), Subject::new(SUBJECTS[subject]));
                let by = by_net.then_some(&net);
                let a = sut.put_with(&p, &s, payload(&p, value), by).is_ok();
                let b = reference.put(&p, &s, payload(&p, value), by).is_ok();
                prop_assert_eq!(a, b, "{} put answer", what);
            }
            Op::Take { place, subject } => {
                let (p, s) = (Place::new(PLACES[place]), Subject::new(SUBJECTS[subject]));
                if !sut.available(&p, &s) {
                    continue;
                }
                let occurrence = OccurrenceId::caller(&format!("o{i}"));
                let holding = running(&s);
                let before = (ids(&sut, &p, &s), sut.row_stamp(&p, &s));
                let taken_at = sut.version(&p, &s);
                let retry = sut.holds(Q, &s);
                let kernel = take_kernel(&sut, &p, hidden, retry);
                let sut_token = sut
                    .start(
                        &kernel,
                        TransitionId(0),
                        &s,
                        &occurrence,
                        std::slice::from_ref(&p),
                        hidden,
                    )
                    .pop()
                    .expect("one input");
                let (ref_at, ref_token) =
                    reference.take(&holding, &occurrence, &p, &s, hidden, retry);
                prop_assert_eq!(taken_at, ref_at, "{} take version", what);
                open.push(Open {
                    place: p,
                    subject: s,
                    taken_at,
                    sut: sut_token,
                    reference: ref_token,
                    occurrence,
                    holding,
                    before,
                });
            }
            Op::Restore(_) | Op::Commit(_) | Op::Park(_) if open.is_empty() => continue,
            Op::Park(k) => {
                let n = open.len();
                toggle_park(&mut sut, &mut reference, &mut open[k % n]);
            }
            Op::Restore(k) => {
                let mut o = open.remove(k % open.len());
                if o.holding.0.as_str() != O {
                    toggle_park(&mut sut, &mut reference, &mut o);
                }
                let superseded =
                    !sut.fifo.contains(&o.place) && sut.version(&o.place, &o.subject) != o.taken_at;
                prop_assert_eq!(
                    recorded_superseded(&sut, &o),
                    superseded,
                    "{} the marker records a content change of the row since the take",
                    what
                );
                let a = sut.restore(
                    &o.holding,
                    &o.occurrence,
                    &o.place,
                    &o.subject,
                    &o.sut,
                    superseded,
                );
                let b = reference.restore(
                    &o.holding,
                    &o.occurrence,
                    &o.place,
                    &o.subject,
                    &o.reference,
                    superseded,
                );
                prop_assert_eq!(a, b, "{} restore answer", what);
                sut.release(&o.holding, &o.occurrence);
                reference.release(&o.holding, &o.occurrence);
                if a && !hidden
                    && o.place.as_str() != P
                    && ids(&sut, &o.place, &o.subject) == o.before.0
                {
                    prop_assert_eq!(
                        sut.row_stamp(&o.place, &o.subject),
                        o.before.1,
                        "{} a restore back to the row at the take keeps its stamp",
                        what
                    );
                }
            }
            Op::Commit(k) => {
                let mut o = open.remove(k % open.len());
                if o.holding.0.as_str() != O {
                    toggle_park(&mut sut, &mut reference, &mut o);
                }
                let a = sut.commit_consumption(
                    &o.holding,
                    &o.occurrence,
                    &o.place,
                    &o.subject,
                    o.sut.id,
                    &net,
                );
                let b = reference.commit_consumption(
                    &o.holding,
                    &o.occurrence,
                    &o.place,
                    &o.subject,
                    o.reference.id,
                    &net,
                );
                prop_assert_eq!(a, b, "{} versions before and after", what);
                sut.release(&o.holding, &o.occurrence);
                reference.release(&o.holding, &o.occurrence);
            }
            Op::Remove { place, subject } => {
                let (p, s) = (Place::new(PLACES[place]), Subject::new(SUBJECTS[subject]));
                if place == 3 || sut.token(&p, &s).is_none() {
                    continue;
                }
                sut.remove(&p, &s, None);
                reference.remove(&p, &s, None);
            }
            Op::Mark { subject, on } => {
                let (p, s) = (Place::new(Q), Subject::new(SUBJECTS[subject]));
                let pending = || {
                    on.then_some(Payload::RetryPending {
                        due: Duration::from_secs(i as u64),
                    })
                };
                sut.mark_slot(&p, &s, pending());
                reference.mark_slot(&p, &s, pending());
            }
            Op::Owe { subject, on } => {
                let (p, answer) = (Place::new(D), Subject::new(&format!("answer {subject}")));
                let owed = || {
                    on.then(|| Payload::UndoPending {
                        answer: Arc::from(answer.as_str()),
                        held: vec![(
                            Place::new(S),
                            Subject::new(SUBJECTS[subject]),
                            Holder::Running(net.clone()),
                        )],
                    })
                };
                sut.mark_slot(&p, &answer, owed());
                reference.mark_slot(&p, &answer, owed());
            }
        }
        agree(&sut, &reference, &what)?;
    }
    Ok(())
}

fn agree(sut: &Tokens<i32>, reference: &Reference, what: &str) -> Result<(), TestCaseError> {
    for place in PLACES {
        let p = Place::new(place);
        let pool = place == P;
        let listed: Vec<Subject> = reference
            .rows
            .iter()
            .filter(|((rp, _), row)| *rp == p && !row.tokens.is_empty())
            .map(|((_, s), _)| s.clone())
            .collect();
        prop_assert_eq!(
            sut.subjects(place),
            listed,
            "{} subjects of {}",
            what,
            place
        );
        let parked: Vec<String> = reference
            .rows
            .keys()
            .filter(|(rp, _)| *rp == p)
            .map(|(_, s)| s.to_string())
            .collect();
        for subject in SUBJECTS
            .iter()
            .copied()
            .chain([POOL_SUBJECT])
            .chain(parked.iter().map(String::as_str))
        {
            let at = reference.at(&p, &Subject::new(subject));
            let empty = RefRow::default();
            let row = reference.rows.get(&at).unwrap_or(&empty);
            let unit = |t: &Token<i32>| pool || t.payload == pool_payload();
            let shown = |t: &Token<i32>| (if unit(t) { 0 } else { t.id }, t.payload.clone());
            prop_assert_eq!(
                sut.row(place, subject).map(shown).collect::<Vec<_>>(),
                row.tokens.iter().map(shown).collect::<Vec<_>>(),
                "{} row {} of {}",
                what,
                place,
                subject
            );
            prop_assert_eq!(
                sut.version(place, subject),
                row.version,
                "{} version {} of {}",
                what,
                place,
                subject
            );
            prop_assert_eq!(
                sut.writer(place, subject),
                row.writer.clone(),
                "{} writer {} of {}",
                what,
                place,
                subject
            );
            prop_assert_eq!(
                sut.available(&p, &Subject::new(subject)),
                !row.tokens.is_empty() && !row.reserved,
                "{} available {} of {}",
                what,
                place,
                subject
            );
        }
    }
    prop_assert_eq!(
        sut.free(P),
        reference
            .rows
            .get(&reference.at(&Place::new(P), &Subject::new(POOL_SUBJECT)))
            .map_or(0, |r| r.tokens.len()),
        "{} free",
        what
    );
    let held = reference.rows.iter().filter(|(_, r)| !r.tokens.is_empty());
    let held: BTreeSet<&Place> = held.map(|((p, _), _)| p).collect();
    prop_assert_eq!(
        sut.store.held_places().collect::<Vec<_>>(),
        held.into_iter().collect::<Vec<_>>(),
        "{} places that hold a token",
        what
    );
    prop_assert_eq!(&sut.lent, &reference.lent, "{} lent", what);
    prop_assert_eq!(sut.next_id, reference.next_id, "{} next id", what);
    Ok(())
}

/// One fixed case per cell: Single, Register, Fifo and Pool, each under a
/// take with its restore and commit, parked or not, a put, and a write of
/// equal content.
fn cells() -> Vec<Vec<Op>> {
    let put = |place, value| Op::Put {
        place,
        subject: 0,
        value,
        by_net: false,
    };
    let take = |place| Op::Take { place, subject: 0 };
    (0..4)
        .flat_map(|place| {
            [
                vec![put(place, 1), take(place), Op::Restore(0)],
                vec![put(place, 1), take(place), Op::Commit(0)],
                vec![put(place, 1), put(place, 2)],
                vec![put(place, 1), put(place, 1)],
                vec![put(place, 1), take(place), put(place, 2), Op::Restore(0)],
                vec![put(place, 1), take(place), Op::Park(0), Op::Restore(0)],
                vec![put(place, 1), take(place), Op::Park(0), Op::Commit(0)],
            ]
        })
        .chain([
            vec![
                put(2, 1),
                put(2, 2),
                take(2),
                take(2),
                Op::Restore(1),
                Op::Restore(0),
            ],
            vec![
                put(2, 1),
                put(2, 2),
                take(2),
                take(2),
                Op::Park(0),
                Op::Commit(1),
                Op::Restore(0),
            ],
            vec![
                put(2, 1),
                take(2),
                Op::Remove {
                    place: 2,
                    subject: 0,
                },
                Op::Commit(0),
            ],
            // Two parked markers; the write supersedes one of them.
            vec![
                put(0, 1),
                Op::Put {
                    place: 0,
                    subject: 1,
                    value: 1,
                    by_net: false,
                },
                take(0),
                Op::Take {
                    place: 0,
                    subject: 1,
                },
                Op::Park(0),
                Op::Park(1),
                put(0, 2),
                Op::Restore(1),
                Op::Restore(0),
            ],
            // A row emptied and filled again, and an undo of the other subject.
            vec![
                Op::Owe {
                    subject: 1,
                    on: true,
                },
                put(0, 1),
                Op::Remove {
                    place: 0,
                    subject: 0,
                },
                put(0, 1),
                Op::Owe {
                    subject: 1,
                    on: false,
                },
            ],
        ])
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn the_facade_keeps_the_row_rules_under_drawn_calls(
        ops in prop::collection::vec(arb_op(), 0..40),
        hidden in prop::bool::weighted(0.1),
    ) {
        for fixed in cells() {
            run(&fixed, false)?;
            run(&fixed, true)?;
        }
        run(&ops, hidden)?;
    }
}

/// No draw: the loop is over every capacity that is no FIFO.
#[test]
fn a_pool_that_is_no_fifo_does_not_load() {
    for capacity in [Capacity::Single, Capacity::Register] {
        let mut places = places();
        let pool = places.get_mut(P).expect("the pool");
        pool.capacity = capacity;
        let loaded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Tokens::new(&places, &owned())
        }));
        let refusal = loaded.expect_err("a pool that is no FIFO loaded");
        let text = refusal.downcast_ref::<String>().expect("a text");
        assert!(text.contains("is no FIFO"), "{capacity:?}: {text}");
    }
}

thread_local! {
    static ROWS_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Every row a decision, a take or a commit reads through the facade counts,
/// an empty one too.
pub(super) fn count_row_read() {
    ROWS_READ.set(ROWS_READ.get() + 1);
}

const HOST: Host<i32> = Host {
    encode: |v| v.to_le_bytes().to_vec(),
    text: |s| s.len() as i32,
    as_text: |_| None,
    fact: |_, _| Err("this net has no probe".to_string()),
    answer: AnswerCodec {
        keys: AnswerKeys {
            id: "id",
            input: "input",
        },
        parse: |_| Err("this net has no ask"),
        check_expired: |_| Err("this net has no ask"),
        expired_cause: || unreachable!("this net has no ask"),
    },
};

/// What each transition looks at beside its input. `Kept` is empty for the
/// subject of the step.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Start {
    /// Nothing.
    Plain,
    /// The committed state of its input, in its guard.
    Committed,
    /// A token in `Kept`, by a read arc, so it never starts.
    Blocked,
}

/// How an idle transition looks at `In0`, the place of the step. Its guard
/// says no, and it is asked before `T0`.
#[derive(Clone, Copy, Debug)]
enum Watcher {
    Reads,
    Consumes,
}

fn input(transition: usize) -> String {
    format!("In{transition}")
}

/// `transitions` effects, each on its own input place, declared from the last
/// name to the first, so net order is not name order. Before them stand the
/// `watchers`.
fn effects(transitions: usize, start: Start, watchers: &[Watcher]) -> Executor<i32> {
    let mut net = NetDef::new(HOST)
        .place("Kept", Class::Process)
        .place("Out", Class::Process);
    for (i, watcher) in watchers.iter().enumerate() {
        let t = TransitionDef::new(
            &format!("W{i}"),
            Trigger::Auto,
            Arc::new(|r: &mut Reader<'_, i32>, s: &Subject| {
                r.present(&input(0), s.as_str());
                None
            }),
            Body::Effectful(Receiver::None),
        )
        .fact("Out")
        .priority(1);
        net = net.transition(match watcher {
            Watcher::Reads => t.reads(&input(0)),
            Watcher::Consumes => t.consumes(&input(0)),
        });
    }
    for i in (0..transitions).rev() {
        let place = input(i);
        let t = TransitionDef::new(
            &format!("T{i}"),
            Trigger::Auto,
            Arc::new({
                let place = place.clone();
                move |r: &mut Reader<'_, i32>, s: &Subject| {
                    let present = if start == Start::Committed {
                        r.committed(|r| r.present(&place, s.as_str()))
                    } else {
                        r.present(&place, s.as_str())
                    };
                    present.then(Record::new)
                }
            }),
            Body::Effectful(Receiver::None),
        )
        .consumes(&place)
        .fact("Out");
        let t = match start {
            Start::Blocked => t.reads("Kept"),
            Start::Plain | Start::Committed => t,
        };
        net = net.place(&place, Class::Process).transition(t);
    }
    Executor::new(net).expect("the net loads")
}

fn write(exec: &mut Executor<i32>, place: &str, subject: &str, value: i32) -> Vec<AttemptId> {
    let content = Record::from([("v".to_string(), value)]);
    let done = exec.write(place, subject, content, Duration::ZERO);
    let requests = done.expect("a write of a declared place").requests;
    requests.into_iter().map(|r| r.attempt).collect()
}

/// What another subject has beside a step: a token that waits, a running take
/// of `T0`, or a parked one.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Other {
    Waits,
    Runs,
    Parked,
}

/// The rows read by a take of `T0`, a write that supersedes it and its
/// result, all for one subject, beside `others`.
fn rows_read_for_one_subject(others: &[Other], transitions: usize, watchers: &[Watcher]) -> usize {
    let mut exec = effects(transitions, Start::Plain, watchers);
    for (i, other) in others.iter().enumerate() {
        let place = if *other == Other::Waits {
            "Kept"
        } else {
            "In0"
        };
        let attempts = write(&mut exec, place, &format!("other{i}"), 0);
        if *other == Other::Parked {
            let unknown = EffectResult::Unknown(Cause::definite("unknown"));
            let parked = exec.complete(attempts[0], unknown, Duration::ZERO);
            let requests = parked.expect("an open attempt parks").requests;
            assert!(requests.is_empty(), "a park starts no take");
        }
    }
    ROWS_READ.set(0);
    let attempts = write(&mut exec, "In0", "s", 1);
    assert_eq!(attempts.len(), 1, "one take");
    write(&mut exec, "In0", "s", 2);
    let out = Output::new("Out", &Subject::new("s"), Record::new());
    let landed = exec.complete(attempts[0], EffectResult::Done(vec![out]), Duration::ZERO);
    assert_eq!(landed.expect("a result").value, Completion::Recorded);
    ROWS_READ.get()
}

/// The rows the two writes read for each [`Watcher`]: the first takes the
/// token, the second finds the take of `T0` open. The first also names the
/// holder of the token, which reads every parked take.
const WATCHER_ROWS: usize = 11 + 12;

#[test]
fn a_plain_take_reads_no_row_of_a_transition_that_waits_elsewhere_and_three_of_each_parked_take() {
    let check = |others: &[Other], transitions: usize, watchers: &[Watcher]| {
        // `T0` runs for another subject in both, or in none.
        let runs = others.contains(&Other::Runs);
        let least: &[Other] = if runs { &[Other::Runs] } else { &[] };
        let parked = others.iter().filter(|o| **o == Other::Parked).count();
        prop_assert_eq!(
            rows_read_for_one_subject(others, transitions, watchers),
            rows_read_for_one_subject(least, 1, &[])
                + 3 * parked
                + (WATCHER_ROWS + parked) * watchers.len(),
            "{} other subjects, {} of them parked, {} transitions, watchers {:?}",
            others.len(),
            parked,
            transitions,
            watchers
        );
        Ok(())
    };
    let fixed = [1, 100, 10_000].map(|subjects| (vec![Other::Waits; subjects], 1, vec![]));
    let fixed = fixed.into_iter().chain([
        (vec![Other::Runs; 100], 1, vec![]),
        (vec![Other::Parked; 100], 1, vec![]),
        (vec![], 50, vec![]),
        (vec![], 1, vec![Watcher::Reads; 50]),
        (vec![], 1, vec![Watcher::Consumes; 50]),
        (vec![Other::Parked; 10], 1, vec![Watcher::Reads; 10]),
    ]);
    for (others, transitions, watchers) in fixed {
        check(&others, transitions, &watchers).unwrap();
    }
    let other = prop::sample::select(vec![Other::Waits, Other::Runs, Other::Parked]);
    let watcher = prop::sample::select(vec![Watcher::Reads, Watcher::Consumes]);
    let drawn = (
        prop::collection::vec(other, 0..20),
        1..12usize,
        prop::collection::vec(watcher, 0..5),
    );
    proptest::test_runner::TestRunner::default()
        .run(&drawn, |(others, transitions, watchers)| {
            check(&others, transitions, &watchers)
        })
        .unwrap();
}

/// The rows read by one write into the input of `T0`, and by the result of
/// its take where it starts.
fn rows_read_by_one_write(start: Start, transitions: usize) -> usize {
    let mut exec = effects(transitions, start, &[]);
    ROWS_READ.set(0);
    let attempts = write(&mut exec, "In0", "s", 1);
    assert_eq!(attempts.is_empty(), start == Start::Blocked, "{start:?}");
    for attempt in attempts {
        let done = exec.complete(attempt, EffectResult::Done(vec![]), Duration::ZERO);
        assert_eq!(done.expect("a result").value, Completion::Recorded);
    }
    ROWS_READ.get()
}

/// A known limit, not a goal: a bind cannot tell which places hold a token,
/// so a look for open takes there reads the running row of every transition.
#[test]
fn a_look_for_open_takes_in_a_bind_reads_a_row_of_each_idle_transition() {
    // The step makes this look twice for a committed guard, once for a blocked
    // start.
    let looks = [(Start::Committed, 2), (Start::Blocked, 1)];
    let check = |(start, times): (Start, usize), transitions: usize| {
        let measured = rows_read_by_one_write(start, transitions);
        let limit = rows_read_by_one_write(start, 1) + times * (transitions - 1);
        prop_assert_eq!(
            measured,
            limit,
            "{:?}, {} transitions: measured {} rows, the known limit is {}. Fewer rows are \
             better: then lower the number in this test. More rows are a fault of the engine.",
            start,
            transitions,
            measured,
            limit
        );
        Ok(())
    };
    for look in looks {
        check(look, 50).unwrap();
    }
    let drawn = (prop::sample::select(looks.to_vec()), 1..12usize);
    proptest::test_runner::TestRunner::default()
        .run(&drawn, |(look, transitions)| check(look, transitions))
        .unwrap();
}

#[derive(Clone, Copy, Debug)]
enum Effect {
    Write { transition: usize, subject: usize },
    Done(usize),
    Unknown(usize),
}

const EFFECTS: usize = 4;

fn arb_effect() -> impl Strategy<Value = Effect> {
    prop_oneof![
        3 => (0..EFFECTS, 0..SUBJECTS.len())
            .prop_map(|(transition, subject)| Effect::Write { transition, subject }),
        1 => any::<usize>().prop_map(Effect::Done),
        1 => any::<usize>().prop_map(Effect::Unknown),
    ]
}

/// The takes `spans` finds are those of a look at every transition.
fn check_spans(calls: &[Effect]) -> Result<(), TestCaseError> {
    let mut exec = effects(EFFECTS, Start::Plain, &[]);
    let mut open = Vec::new();
    for (i, call) in calls.iter().enumerate() {
        let (k, result) = match *call {
            Effect::Write {
                transition,
                subject,
            } => {
                let place = input(transition);
                open.extend(write(&mut exec, &place, SUBJECTS[subject], i as i32));
                (None, None)
            }
            Effect::Done(k) => (Some(k), Some(EffectResult::Done(vec![]))),
            Effect::Unknown(k) => (
                Some(k),
                Some(EffectResult::Unknown(Cause::definite("unknown"))),
            ),
        };
        if let (Some(k), Some(result)) = (k, result)
            && !open.is_empty()
        {
            let attempt = open.swap_remove(k % open.len());
            let done = exec.complete(attempt, result, Duration::ZERO);
            let requests = done.expect("an open attempt completes").requests;
            open.extend(requests.into_iter().map(|r| r.attempt));
        }
        for subject in SUBJECTS.map(Subject::new) {
            let mut expected = Vec::new();
            for t in &exec.net.transitions {
                for token in exec.tokens.row(&Place::running(&t.name), &subject) {
                    if let Payload::Running { occurrence, .. } = &token.payload {
                        expected.push((t.name.clone(), occurrence, false));
                    }
                }
            }
            let mut parked = Vec::new();
            for key in exec.tokens.subjects(U) {
                if let Payload::Parked {
                    transition,
                    occurrence,
                    subject: of,
                    ..
                } = &exec.tokens.token(U, &key).expect("a listed row").payload
                    && *of == subject
                {
                    parked.push((transition.clone(), occurrence, true));
                }
            }
            parked.sort_by_key(|(_, occurrence, _)| (*occurrence).clone());
            expected.extend(parked);
            let spans = exec.marking().spans(&subject).into_iter();
            prop_assert_eq!(
                spans
                    .map(|sp| (sp.transition, sp.occurrence, sp.parked))
                    .collect::<Vec<_>>(),
                expected,
                "open takes of {} after call {} {:?}",
                subject,
                i,
                call
            );
        }
    }
    Ok(())
}

proptest! {
    #[test]
    fn the_open_takes_of_a_subject_are_those_of_every_transition_in_net_order(
        calls in prop::collection::vec(arb_effect(), 0..30),
    ) {
        let every = (0..EFFECTS).flat_map(|transition| {
            (0..SUBJECTS.len()).map(move |subject| Effect::Write { transition, subject })
        });
        let fixed: Vec<Effect> = every
            .chain([Effect::Unknown(0), Effect::Done(1), Effect::Unknown(2)])
            .collect();
        check_spans(&fixed)?;
        check_spans(&calls)?;
    }
}

fn arb_places_named_like_a_running_row() -> impl Strategy<Value = usize> {
    1..12usize
}

/// The rows read by a take of `T0` and its result, beside `named` places
/// `<X>.Running` of the net that have no transition `X` and hold a token of
/// another subject.
fn rows_read_beside_named_places(named: usize) -> usize {
    let place = input(0);
    let read = place.clone();
    let mut net = NetDef::new(HOST)
        .place("Out", Class::Process)
        .place(&place, Class::Process)
        .transition(
            TransitionDef::new(
                "T0",
                Trigger::Auto,
                Arc::new(move |r: &mut Reader<'_, i32>, s: &Subject| {
                    r.present(&read, s.as_str()).then(Record::new)
                }),
                Body::Effectful(Receiver::None),
            )
            .consumes(&place)
            .fact("Out"),
        );
    for i in 0..named {
        net = net.place(&format!("Job{i}.Running"), Class::Process);
    }
    let mut exec = Executor::new(net).expect("the net loads");
    for i in 0..named {
        write(
            &mut exec,
            &format!("Job{i}.Running"),
            &format!("other{i}"),
            0,
        );
    }
    ROWS_READ.set(0);
    let attempts = write(&mut exec, "In0", "s", 1);
    let done = exec.complete(attempts[0], EffectResult::Done(vec![]), Duration::ZERO);
    assert_eq!(done.expect("a result").value, Completion::Recorded);
    ROWS_READ.get()
}

#[test]
fn a_plain_take_reads_no_row_of_a_place_only_named_like_a_running_row() {
    let none = rows_read_beside_named_places(0);
    let check = |named: usize| {
        let read = rows_read_beside_named_places(named);
        prop_assert_eq!(read, none, "{} such places", named);
        Ok(())
    };
    check(50).unwrap();
    proptest::test_runner::TestRunner::default()
        .run(&arb_places_named_like_a_running_row(), check)
        .unwrap();
}
