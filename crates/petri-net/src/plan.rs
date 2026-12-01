use std::collections::BTreeMap;
use std::collections::BTreeSet;

use crate::Bound;
use crate::Kinds;
use crate::Net;
use crate::Store;
use crate::TransitionId;
use crate::Trigger;

/// A row: (place, key).
pub type Row<P, Key> = (P, Key);

/// Steps that, fired in order, make the goal pair structurally enabled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan<Key> {
    /// Inputs before their consumers; the goal is not a step.
    pub steps: Vec<(TransitionId, Key)>,
    /// The external steps, in step order: a user or an agent must fire them.
    pub frontier: Vec<(TransitionId, Key)>,
}

/// Why a pair cannot be planned. `path` lists the needed rows from the goal
/// down to the row that failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unfillable<P, Key> {
    /// No transition produces the row's place: an environment place.
    NoProducer {
        row: Row<P, Key>,
        path: Vec<Row<P, Key>>,
    },
    /// The last row of `path` appears earlier in it.
    Cycle { path: Vec<Row<P, Key>> },
    /// Every producer of the row failed, in L0 order.
    AllFailed {
        row: Row<P, Key>,
        path: Vec<Row<P, Key>>,
        failures: Vec<(TransitionId, Unfillable<P, Key>)>,
    },
    /// An inhibitor row of the pair is marked at its turn; the planner does
    /// not plan to empty rows.
    Inhibited {
        transition: TransitionId,
        key: Key,
        row: Row<P, Key>,
        path: Vec<Row<P, Key>>,
    },
}

pub type PlanResult<K> =
    Result<Plan<<K as Kinds>::Key>, Unfillable<<K as Kinds>::Place, <K as Kinds>::Key>>;

/// The plan so far: its steps, and the marking they leave counted
/// structurally, for the rows the planner touched.
#[derive(Clone)]
struct Draft<P, Key> {
    steps: Vec<(TransitionId, Key)>,
    tokens: BTreeMap<Row<P, Key>, usize>,
    /// Tokens promised to needs of pairs that have not fired yet.
    reserved: BTreeMap<Row<P, Key>, usize>,
}

type DraftOf<K> = Draft<<K as Kinds>::Place, <K as Kinds>::Key>;
type RowOf<K> = Row<<K as Kinds>::Place, <K as Kinds>::Key>;
type Failure<K> = Unfillable<<K as Kinds>::Place, <K as Kinds>::Key>;

struct Planner<'a, K: Kinds, S> {
    net: &'a Net<K>,
    store: &'a S,
    /// Priority descending, then declaration order.
    order: Vec<TransitionId>,
}

impl<K: Kinds, S: Store<K>> Planner<'_, K, S> {
    fn tokens<'d>(&self, d: &'d mut DraftOf<K>, row: &RowOf<K>) -> &'d mut usize {
        d.tokens
            .entry(row.clone())
            .or_insert_with(|| self.store.row(&row.0, &row.1).len())
    }

    fn available(&self, d: &mut DraftOf<K>, row: &RowOf<K>) -> usize {
        let reserved = d.reserved.get(row).copied().unwrap_or(0);
        *self.tokens(d, row) - reserved
    }

    /// Reserves one token of `row`, planning a producer first when none is
    /// free.
    fn solve(
        &self,
        d: &mut DraftOf<K>,
        row: RowOf<K>,
        path: &[RowOf<K>],
    ) -> Result<(), Failure<K>> {
        if self.available(d, &row) > 0 {
            *d.reserved.entry(row).or_insert(0) += 1;
            return Ok(());
        }
        let path = [path, std::slice::from_ref(&row)].concat();
        if path[..path.len() - 1].contains(&row) {
            return Err(Unfillable::Cycle { path });
        }
        let producers = self
            .order
            .iter()
            .filter(|t| self.net.transition(**t).produces.contains(&row.0));
        let mut failures = vec![];
        for &p in producers {
            let mut trial = d.clone();
            match self.pair(&mut trial, p, &row.1, &path, Some(&row)) {
                Ok(()) => {
                    *d = trial;
                    return Ok(());
                }
                Err(e) => failures.push((p, e)),
            }
        }
        if failures.is_empty() {
            return Err(Unfillable::NoProducer { row, path });
        }
        Err(Unfillable::AllFailed {
            row,
            path,
            failures,
        })
    }

    /// Solves the needs of (t, k). With `output_for`, t then fires as a step
    /// and its new token for that row is reserved for the need that asked.
    fn pair(
        &self,
        d: &mut DraftOf<K>,
        t: TransitionId,
        k: &K::Key,
        path: &[RowOf<K>],
        output_for: Option<&RowOf<K>>,
    ) -> Result<(), Failure<K>> {
        let tr = self.net.transition(t);
        let consumes: Vec<RowOf<K>> = tr.consumes.iter().map(|a| a.row(k)).collect();
        // A bind reads before the consumes apply, so a row it also consumes
        // needs no second token.
        let reads: Vec<RowOf<K>> = tr
            .same_key_reads
            .iter()
            .map(|p| (p.clone(), k.clone()))
            .filter(|r| !consumes.contains(r))
            .collect();
        for row in consumes.iter().chain(&reads) {
            self.solve(d, row.clone(), path)?;
        }
        for row in tr.inhibits.iter().map(|a| a.row(k)) {
            if *self.tokens(d, &row) > 0 {
                return Err(Unfillable::Inhibited {
                    transition: t,
                    key: k.clone(),
                    row,
                    path: path.to_vec(),
                });
            }
        }
        let Some(target) = output_for else {
            return Ok(());
        };
        for row in consumes.iter().chain(&reads) {
            *d.reserved.get_mut(row).expect("solve reserved every need") -= 1;
        }
        for row in &consumes {
            *self.tokens(d, row) -= 1;
        }
        let produced: BTreeSet<&K::Place> = tr.produces.iter().collect();
        for p in produced {
            *self.tokens(d, &(p.clone(), k.clone())) += 1;
        }
        *d.reserved.entry(target.clone()).or_insert(0) += 1;
        d.steps.push((t, k.clone()));
        Ok(())
    }
}

impl<K: Kinds, S: Store<K>> Bound<'_, K, S> {
    /// Backward chaining from the goal pair over the net and the marking; the
    /// store is only read. A need is one token of a consume row, or a marked
    /// same-key-read row; `reads` of any key are left to the bind. A need takes
    /// a free token first, else the first producer in L0 order whose needs
    /// solve, fired at the needed row's key. There is no search across sibling
    /// needs, and the planner does not plan to empty an inhibitor row.
    ///
    /// The plan is structural: binds are not evaluated, so a step can still be
    /// refused when fired (a guard, or a bind that puts its output at another
    /// key); the caller re-plans.
    pub fn plan(&self, goal: TransitionId, key: &K::Key) -> PlanResult<K> {
        let net = self.net();
        let mut order: Vec<TransitionId> = net.transition_ids().collect();
        order.sort_by_key(|t| std::cmp::Reverse(net.transition(*t).priority));
        let planner = Planner {
            net,
            store: self.store(),
            order,
        };
        let mut d = Draft {
            steps: vec![],
            tokens: BTreeMap::new(),
            reserved: BTreeMap::new(),
        };
        planner.pair(&mut d, goal, key, &[], None)?;
        let frontier = d
            .steps
            .iter()
            .filter(|(t, _)| net.transition(*t).trigger == Trigger::External)
            .cloned()
            .collect();
        Ok(Plan {
            steps: d.steps,
            frontier,
        })
    }
}
