use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::fmt;

use crate::Agenda;
use crate::Applied;
use crate::At;
use crate::Discipline;
use crate::Kinds;
use crate::Out;
use crate::RowView;
use crate::Store;

/// A token stamp of the in-memory store: a unique id with no meaningful order,
/// so no layer above can come to rely on one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MemStamp(u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemRowStamp {
    /// The stamps of the row's tokens, head first.
    Tokens(Vec<MemStamp>),
    Count(u32),
}

/// Rows grouped by place, so the keys of one place are found without a scan
/// of every row.
type Rows<K, R> = BTreeMap<<K as Kinds>::Place, BTreeMap<<K as Kinds>::Key, R>>;
type TokenRows<K> = Rows<K, VecDeque<(<K as Kinds>::Token, MemStamp)>>;

/// The marking in memory. Rows that become empty are removed: no tombstones.
pub struct MemStore<K: Kinds> {
    places: BTreeMap<K::Place, Discipline>,
    tokens: TokenRows<K>,
    counts: Rows<K, u32>,
    seed: u64,
    issued: u64,
    agenda: Agenda<K>,
}

impl<K: Kinds> MemStore<K> {
    /// `seed` shuffles the stamp ids; equal seeds give equal stamps.
    pub fn new(places: impl IntoIterator<Item = (K::Place, Discipline)>, seed: u64) -> Self {
        MemStore {
            places: places.into_iter().collect(),
            tokens: BTreeMap::new(),
            counts: BTreeMap::new(),
            seed,
            issued: 0,
            agenda: Agenda::default(),
        }
    }

    fn discipline(&self, place: &K::Place) -> Discipline {
        *self
            .places
            .get(place)
            .unwrap_or_else(|| panic!("place {place:?} is not in this store"))
    }

    fn fresh_stamp(&mut self) -> MemStamp {
        self.issued += 1;
        // An odd multiplier and the splitmix64 finalizer are both bijections,
        // so ids stay unique while their order looks random.
        let mut z = self
            .seed
            .wrapping_add(self.issued.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        MemStamp(z ^ (z >> 31))
    }

    fn put(&mut self, place: K::Place, key: K::Key, entry: (K::Token, MemStamp), at: At) {
        let discipline = self.discipline(&place);
        assert!(
            at == At::Back || discipline == Discipline::Fifo,
            "an index move into the non-Fifo place {place:?}"
        );
        let row = self
            .tokens
            .entry(place)
            .or_default()
            .entry(key)
            .or_default();
        match discipline {
            Discipline::Single => {
                assert!(row.is_empty(), "produce into a full Single row");
                row.push_back(entry);
            }
            Discipline::Register => {
                row.clear();
                row.push_back(entry);
            }
            Discipline::Fifo => match at {
                At::Index(i) => {
                    assert!(i <= row.len(), "an index move past the end of a Fifo row");
                    row.insert(i, entry);
                }
                At::Back => row.push_back(entry),
            },
            Discipline::Counted { .. } => panic!("a token output into a Counted place"),
        }
    }
}

fn row_of<'a, K: Kinds, R>(rows: &'a Rows<K, R>, place: &K::Place, key: &K::Key) -> Option<&'a R> {
    rows.get(place)?.get(key)
}

fn keys_of<K: Kinds, R>(rows: &Rows<K, R>, place: &K::Place) -> Vec<K::Key> {
    rows.get(place)
        .map_or(vec![], |r| r.keys().cloned().collect())
}

impl<K: Kinds> Clone for MemStore<K> {
    fn clone(&self) -> Self {
        MemStore {
            places: self.places.clone(),
            tokens: self.tokens.clone(),
            counts: self.counts.clone(),
            seed: self.seed,
            issued: self.issued,
            agenda: Agenda::default(),
        }
    }
}

impl<K: Kinds> fmt::Debug for MemStore<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemStore")
            .field("tokens", &self.tokens)
            .field("counts", &self.counts)
            .finish_non_exhaustive()
    }
}

impl<K: Kinds> Store<K> for MemStore<K> {
    type Stamp = MemStamp;
    type RowStamp = MemRowStamp;

    fn row(&self, place: &K::Place, key: &K::Key) -> RowView<'_, K> {
        if self.discipline(place).is_counted() {
            RowView::Count(
                row_of::<K, _>(&self.counts, place, key)
                    .copied()
                    .unwrap_or(0),
            )
        } else {
            RowView::Tokens(
                row_of::<K, _>(&self.tokens, place, key)
                    .map_or(vec![], |r| r.iter().map(|(t, _)| t).collect()),
            )
        }
    }

    fn row_stamp(&self, place: &K::Place, key: &K::Key) -> MemRowStamp {
        if self.discipline(place).is_counted() {
            MemRowStamp::Count(
                row_of::<K, _>(&self.counts, place, key)
                    .copied()
                    .unwrap_or(0),
            )
        } else {
            MemRowStamp::Tokens(
                row_of::<K, _>(&self.tokens, place, key)
                    .map_or(vec![], |r| r.iter().map(|(_, s)| *s).collect()),
            )
        }
    }

    fn keys(&self, place: &K::Place) -> Vec<K::Key> {
        if self.discipline(place).is_counted() {
            keys_of::<K, _>(&self.counts, place)
        } else {
            keys_of::<K, _>(&self.tokens, place)
        }
    }

    fn places(&self) -> Vec<(K::Place, Discipline)> {
        self.places.iter().map(|(p, d)| (p.clone(), *d)).collect()
    }

    fn apply(&mut self, firing: Applied<K>) -> Vec<MemStamp> {
        let mut consumed: Vec<Option<(K::Token, MemStamp)>> =
            Vec::with_capacity(firing.consumes.len());
        for (place, key) in firing.consumes {
            self.agenda.touch(&place, &key);
            if self.discipline(&place).is_counted() {
                let rows = self.counts.get_mut(&place);
                let rows = rows.expect("consume from an empty Counted row");
                let n = rows
                    .get_mut(&key)
                    .expect("consume from an empty Counted row");
                *n -= 1;
                if *n == 0 {
                    rows.remove(&key);
                }
                consumed.push(None);
            } else {
                let rows = self.tokens.get_mut(&place);
                let rows = rows.expect("consume from an empty row");
                let row = rows.get_mut(&key).expect("consume from an empty row");
                consumed.push(row.pop_front());
                if row.is_empty() {
                    rows.remove(&key);
                }
            }
        }
        let mut stamps = Vec::new();
        for (place, key, out) in firing.outputs {
            self.agenda.touch(&place, &key);
            match out {
                Out::Unit => {
                    let Discipline::Counted { size } = self.discipline(&place) else {
                        panic!("a unit output into the token place {place:?}");
                    };
                    let n = self
                        .counts
                        .entry(place)
                        .or_default()
                        .entry(key)
                        .or_insert(0);
                    *n += 1;
                    assert!(*n <= size, "a Counted row above its size");
                }
                Out::New(token) => {
                    let stamp = self.fresh_stamp();
                    stamps.push(stamp);
                    self.put(place, key, (token, stamp), At::Back);
                }
                Out::Moved { from, at } => {
                    let entry = consumed[from]
                        .take()
                        .expect("a token moved twice, or a unit moved out of a Counted row");
                    self.put(place, key, entry, at);
                }
            }
        }
        stamps
    }

    fn agenda(&mut self) -> &mut Agenda<K> {
        &mut self.agenda
    }
}
