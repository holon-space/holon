use std::collections::BTreeMap;
use std::collections::BTreeSet;

use crate::Kinds;
use crate::TransitionId;

type Row<K> = (<K as Kinds>::Place, <K as Kinds>::Key);
/// An auto transition by its rank in the net's firing order, and a key.
type Pair<K> = (usize, <K as Kinds>::Key);

/// Which auto pairs can be enabled. A pair is pending until an evaluation
/// finds it not enabled; then it is dead until a row that evaluation read
/// (present or absent) or a place it scanned changes. A bind is a pure
/// function of its view, so a dead pair stays not enabled until then.
///
/// Each death has its own stamp; an index entry wakes its pair only while
/// the pair is dead with that stamp, so a wake leaves the entries of its
/// other reads in place and a touch drops them.
///
/// It lives with the marking, so it sees every `Store::apply`. It holds no
/// marking: an agenda of another net, or a fresh one, means every pair is
/// pending.
pub struct Agenda<K: Kinds> {
    net: Option<u64>,
    touched: Vec<Row<K>>,
    pending: BTreeMap<usize, BTreeSet<K::Key>>,
    dead: BTreeMap<Pair<K>, u64>,
    deaths: u64,
    readers: BTreeMap<Row<K>, BTreeMap<Pair<K>, u64>>,
    scanners: BTreeMap<K::Place, BTreeMap<Pair<K>, u64>>,
    decided: BTreeSet<(TransitionId, K::Key)>,
}

impl<K: Kinds> Default for Agenda<K> {
    fn default() -> Self {
        Agenda {
            net: None,
            touched: Vec::new(),
            pending: BTreeMap::new(),
            dead: BTreeMap::new(),
            deaths: 0,
            readers: BTreeMap::new(),
            scanners: BTreeMap::new(),
            decided: BTreeSet::new(),
        }
    }
}

impl<K: Kinds> Agenda<K> {
    /// Notes a row a store write changed.
    pub fn touch(&mut self, place: &K::Place, key: &K::Key) {
        if self.net.is_some() {
            self.touched.push((place.clone(), key.clone()));
        }
    }

    /// The pairs evaluated since the last call.
    pub fn take_decided(&mut self) -> BTreeSet<(TransitionId, K::Key)> {
        std::mem::take(&mut self.decided)
    }

    #[cfg(feature = "testkit")]
    pub(crate) fn take_touched(&mut self) -> Vec<Row<K>> {
        std::mem::take(&mut self.touched)
    }

    pub(crate) fn is_for(&self, net: u64) -> bool {
        self.net == Some(net)
    }

    pub(crate) fn reset(&mut self, net: u64, pending: BTreeMap<usize, BTreeSet<K::Key>>) {
        *self = Agenda {
            net: Some(net),
            pending,
            ..Agenda::default()
        };
    }

    /// Wakes the pairs the rows touched since the last sync can change:
    /// readers of a touched row, scanners of its place, and the pairs whose
    /// key the row can make a candidate of.
    pub(crate) fn sync(&mut self, keyed_by: &BTreeMap<K::Place, Vec<usize>>) {
        for (place, key) in std::mem::take(&mut self.touched) {
            for &rank in keyed_by.get(&place).into_iter().flatten() {
                self.wake((rank, key.clone()));
            }
            let scanners = self.scanners.remove(&place).unwrap_or_default();
            let readers = self.readers.remove(&(place, key)).unwrap_or_default();
            for (pair, death) in readers.into_iter().chain(scanners) {
                if self.dead.get(&pair) == Some(&death) {
                    self.wake(pair);
                }
            }
        }
    }

    fn wake(&mut self, pair: Pair<K>) {
        self.dead.remove(&pair);
        self.pending.entry(pair.0).or_default().insert(pair.1);
    }

    pub(crate) fn ranks(&self) -> Vec<usize> {
        self.pending.keys().copied().collect()
    }

    pub(crate) fn keys(&self, rank: usize) -> Vec<K::Key> {
        self.pending[&rank].iter().cloned().collect()
    }

    /// Takes a pair off the agenda without a decision: its key has no row a
    /// candidate key needs, so only a touch of such a row brings it back.
    pub(crate) fn forget(&mut self, rank: usize, key: &K::Key) {
        let keys = self.pending.get_mut(&rank).expect("a pending rank");
        assert!(keys.remove(key), "{key:?} is not pending at rank {rank}");
        if keys.is_empty() {
            self.pending.remove(&rank);
        }
    }

    pub(crate) fn evaluated(&mut self, t: TransitionId, key: &K::Key) {
        self.decided.insert((t, key.clone()));
    }

    /// Records a pair found not enabled, with what its evaluation read.
    pub(crate) fn die(
        &mut self,
        rank: usize,
        key: K::Key,
        rows: impl IntoIterator<Item = Row<K>>,
        scans: impl IntoIterator<Item = K::Place>,
    ) {
        self.forget(rank, &key);
        let pair = (rank, key);
        let death = self.deaths;
        self.deaths += 1;
        for row in rows {
            self.readers
                .entry(row)
                .or_default()
                .insert(pair.clone(), death);
        }
        for place in scans {
            self.scanners
                .entry(place)
                .or_default()
                .insert(pair.clone(), death);
        }
        let old = self.dead.insert(pair, death);
        assert!(old.is_none(), "a pending pair was also dead");
    }
}
