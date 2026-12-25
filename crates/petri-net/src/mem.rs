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

type TokenRow<K> = VecDeque<(<K as Kinds>::Token, MemStamp)>;

/// The rows of one place with its discipline, so a row read is one place
/// lookup.
struct PlaceRows<K: Kinds> {
    discipline: Discipline,
    tokens: BTreeMap<K::Key, TokenRow<K>>,
    counts: BTreeMap<K::Key, u32>,
}

impl<K: Kinds> Clone for PlaceRows<K> {
    fn clone(&self) -> Self {
        PlaceRows {
            discipline: self.discipline,
            tokens: self.tokens.clone(),
            counts: self.counts.clone(),
        }
    }
}

/// The marking in memory. Rows that become empty are removed: no tombstones.
pub struct MemStore<K: Kinds> {
    places: BTreeMap<K::Place, PlaceRows<K>>,
    seed: u64,
    issued: u64,
    agenda: Agenda<K>,
}

impl<K: Kinds> MemStore<K> {
    /// `seed` shuffles the stamp ids; equal seeds give equal stamps.
    pub fn new(places: impl IntoIterator<Item = (K::Place, Discipline)>, seed: u64) -> Self {
        MemStore {
            places: places
                .into_iter()
                .map(|(p, discipline)| {
                    let rows = PlaceRows {
                        discipline,
                        tokens: BTreeMap::new(),
                        counts: BTreeMap::new(),
                    };
                    (p, rows)
                })
                .collect(),
            seed,
            issued: 0,
            agenda: Agenda::default(),
        }
    }

    /// The places that hold a token or a unit, ascending.
    pub fn held_places(&self) -> impl Iterator<Item = &K::Place> {
        let held = |rows: &PlaceRows<K>| !rows.tokens.is_empty() || !rows.counts.is_empty();
        let places = self.places.iter();
        places.filter(move |(_, rows)| held(rows)).map(|(p, _)| p)
    }

    /// The non-empty token rows, ascending by place and key.
    pub fn token_rows(
        &self,
    ) -> impl Iterator<Item = (&K::Place, &K::Key, impl Iterator<Item = &K::Token>)> {
        self.places.iter().flat_map(|(place, rows)| {
            let rows = rows.tokens.iter();
            rows.map(move |(key, row)| (place, key, row.iter().map(|(token, _)| token)))
        })
    }

    fn at(&self, place: &K::Place) -> &PlaceRows<K> {
        self.places
            .get(place)
            .unwrap_or_else(|| panic!("place {place:?} is not in this store"))
    }

    fn at_mut(&mut self, place: &K::Place) -> &mut PlaceRows<K> {
        self.places
            .get_mut(place)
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
        let rows = self.at_mut(&place);
        let discipline = rows.discipline;
        assert!(
            at == At::Back || discipline == Discipline::Fifo,
            "an index move into the non-Fifo place {place:?}"
        );
        let row = rows.tokens.entry(key).or_default();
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

impl<K: Kinds> Clone for MemStore<K> {
    fn clone(&self) -> Self {
        MemStore {
            places: self.places.clone(),
            seed: self.seed,
            issued: self.issued,
            agenda: Agenda::default(),
        }
    }
}

impl<K: Kinds> fmt::Debug for MemStore<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tokens: BTreeMap<_, _> = self
            .places
            .iter()
            .filter(|(_, r)| !r.tokens.is_empty())
            .map(|(p, r)| (p, &r.tokens))
            .collect();
        let counts: BTreeMap<_, _> = self
            .places
            .iter()
            .filter(|(_, r)| !r.counts.is_empty())
            .map(|(p, r)| (p, &r.counts))
            .collect();
        f.debug_struct("MemStore")
            .field("tokens", &tokens)
            .field("counts", &counts)
            .finish_non_exhaustive()
    }
}

impl<K: Kinds> Store<K> for MemStore<K> {
    type Stamp = MemStamp;
    type RowStamp = MemRowStamp;

    fn row(&self, place: &K::Place, key: &K::Key) -> RowView<'_, K> {
        let rows = self.at(place);
        if rows.discipline.is_counted() {
            RowView::Count(rows.counts.get(key).copied().unwrap_or(0))
        } else {
            RowView::Tokens(
                rows.tokens
                    .get(key)
                    .map_or(vec![], |r| r.iter().map(|(t, _)| t).collect()),
            )
        }
    }

    fn row_stamp(&self, place: &K::Place, key: &K::Key) -> MemRowStamp {
        let rows = self.at(place);
        if rows.discipline.is_counted() {
            MemRowStamp::Count(rows.counts.get(key).copied().unwrap_or(0))
        } else {
            MemRowStamp::Tokens(
                rows.tokens
                    .get(key)
                    .map_or(vec![], |r| r.iter().map(|(_, s)| *s).collect()),
            )
        }
    }

    fn keys(&self, place: &K::Place) -> Vec<K::Key> {
        let rows = self.at(place);
        if rows.discipline.is_counted() {
            rows.counts.keys().cloned().collect()
        } else {
            rows.tokens.keys().cloned().collect()
        }
    }

    fn places(&self) -> Vec<(K::Place, Discipline)> {
        self.places
            .iter()
            .map(|(p, r)| (p.clone(), r.discipline))
            .collect()
    }

    fn apply(&mut self, firing: Applied<K>) -> Vec<MemStamp> {
        let mut consumed: Vec<Option<(K::Token, MemStamp)>> =
            Vec::with_capacity(firing.consumes.len());
        for (place, key) in firing.consumes {
            self.agenda.touch(&place, &key);
            let rows = self.at_mut(&place);
            if rows.discipline.is_counted() {
                let rows = &mut rows.counts;
                let n = rows
                    .get_mut(&key)
                    .expect("consume from an empty Counted row");
                *n -= 1;
                if *n == 0 {
                    rows.remove(&key);
                }
                consumed.push(None);
            } else {
                let rows = &mut rows.tokens;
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
                    let rows = self.at_mut(&place);
                    let Discipline::Counted { size } = rows.discipline else {
                        panic!("a unit output into the token place {place:?}");
                    };
                    let n = rows.counts.entry(key).or_insert(0);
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
