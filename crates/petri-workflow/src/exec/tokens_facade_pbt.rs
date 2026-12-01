//! The `Tokens` facade over the L0 store keeps the marking rules of the
//! executor's own row map: `Reference` below is that map. Every drawn call
//! runs on both; after each one every row, version, writer, subject list,
//! pool count and the call's answer agree.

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
const POOL_SIZE: u32 = 2;
const PLACES: [&str; 5] = [S, R, F, P, O];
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
    ])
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
    Remove {
        place: usize,
        subject: usize,
    },
    Mark {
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
        1 => (place, subject.clone()).prop_map(|(place, subject)| Op::Remove { place, subject }),
        1 => (subject, any::<bool>()).prop_map(|(subject, on)| Op::Mark { subject, on }),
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
        Ok(())
    }

    fn take(&mut self, place: &Place, subject: &Subject, hidden: bool) -> (u64, Token<i32>) {
        let row = self.row(place, subject);
        let version = row.version;
        let token = if hidden {
            row.reserved = true;
            row.tokens.front().cloned()
        } else {
            row.tokens.pop_front()
        }
        .expect("a take of an available row");
        if self.pools.contains_key(place) {
            *self.lent.entry(place.clone()).or_default() += 1;
        }
        (version, token)
    }

    fn unlend(&mut self, place: &Place) {
        if self.pools.contains_key(place) {
            *self.lent.get_mut(place).expect("lent") -= 1;
        }
    }

    fn restore(
        &mut self,
        place: &Place,
        subject: &Subject,
        token: &Token<i32>,
        superseded: bool,
    ) -> bool {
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
    }

    fn commit_consumption(
        &mut self,
        place: &Place,
        subject: &Subject,
        by: &Arc<str>,
    ) -> (u64, u64) {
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
        if row.version != before {
            row.writer = Some(by.clone());
        }
        (before, row.version)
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

/// One open take on both sides: the place, subject, the version it took at
/// and the token each side handed out.
struct Open {
    place: Place,
    subject: Subject,
    taken_at: u64,
    sut: Token<i32>,
    reference: Token<i32>,
}

/// `hidden`: the hidden-reservation twin, which reserves on every take.
fn run(ops: &[Op], hidden: bool) -> Result<(), TestCaseError> {
    let mut sut = Tokens::new(&places());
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
                let (taken_at, sut_token) = sut.take(&p, &s, hidden);
                let (ref_at, ref_token) = reference.take(&p, &s, hidden);
                prop_assert_eq!(taken_at, ref_at, "{} take version", what);
                open.push(Open {
                    place: p,
                    subject: s,
                    taken_at,
                    sut: sut_token,
                    reference: ref_token,
                });
            }
            Op::Restore(_) | Op::Commit(_) if open.is_empty() => continue,
            Op::Restore(k) => {
                let o = open.remove(k % open.len());
                let superseded =
                    !sut.fifo.contains(&o.place) && sut.version(&o.place, &o.subject) != o.taken_at;
                let a = sut.restore(&o.place, &o.subject, &o.sut, superseded);
                let b = reference.restore(&o.place, &o.subject, &o.reference, superseded);
                prop_assert_eq!(a, b, "{} restore answer", what);
            }
            Op::Commit(k) => {
                let o = open.remove(k % open.len());
                let a = sut.commit_consumption(&o.place, &o.subject, &net);
                let b = reference.commit_consumption(&o.place, &o.subject, &net);
                prop_assert_eq!(a, b, "{} versions before and after", what);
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
                let (p, s) = (Place::new(O), Subject::new(SUBJECTS[subject]));
                let running = || {
                    on.then(|| Payload::Running {
                        occurrence: OccurrenceId::caller(&format!("o{i}")),
                    })
                };
                sut.mark_slot(&p, &s, running());
                reference.mark_slot(&p, &s, running());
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
        for subject in SUBJECTS.iter().copied().chain([POOL_SUBJECT]) {
            let at = reference.at(&p, &Subject::new(subject));
            let empty = RefRow::default();
            let row = reference.rows.get(&at).unwrap_or(&empty);
            let shown = |t: &Token<i32>| (if pool { 0 } else { t.id }, t.payload.clone());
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
    prop_assert_eq!(&sut.lent, &reference.lent, "{} lent", what);
    prop_assert_eq!(sut.next_id, reference.next_id, "{} next id", what);
    Ok(())
}

/// One fixed case per cell: Single, Register, Fifo and Pool, each under a
/// take with its restore and commit, a put, and a write of equal content.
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
                take(2),
                Op::Remove {
                    place: 2,
                    subject: 0,
                },
                Op::Commit(0),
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
