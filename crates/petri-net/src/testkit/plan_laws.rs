//! Laws of `Bound::plan`. The oracle models a firing structurally on its own
//! (consume one per arc, produce one per produced place at the firing key,
//! same-key reads and inhibitors as conditions) and never calls the planner's
//! code to derive needs.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;

use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

use super::KEYS;
use super::PlanCase;
use super::TestKinds;
use crate::Applied;
use crate::Discipline;
use crate::Kinds;
use crate::MemStore;
use crate::Net;
use crate::Out;
use crate::Plan;
use crate::PlanResult;
use crate::Store;
use crate::TransitionId;
use crate::Trigger;
use crate::Unfillable;

type Counts<K> = BTreeMap<(<K as Kinds>::Place, <K as Kinds>::Key), usize>;
type Pair<K> = (TransitionId, <K as Kinds>::Key);

/// The witness search fires at most this many steps.
const WITNESS_DEPTH: usize = 4;

fn count<K: Kinds>(m: &Counts<K>, row: &(K::Place, K::Key)) -> usize {
    m.get(row).copied().unwrap_or(0)
}

fn structurally_enabled<K: Kinds>(net: &Net<K>, m: &Counts<K>, (t, k): &Pair<K>) -> bool {
    let tr = net.transition(*t);
    let mut taken: Counts<K> = BTreeMap::new();
    for a in &tr.consumes {
        let row = a.row(k);
        let n = taken.entry(row.clone()).or_insert(0);
        *n += 1;
        if count::<K>(m, &row) < *n {
            return false;
        }
    }
    let reads_marked = tr
        .same_key_reads
        .iter()
        .all(|p| count::<K>(m, &(p.clone(), k.clone())) > 0);
    let inhibits_empty = tr.inhibits.iter().all(|a| count::<K>(m, &a.row(k)) == 0);
    reads_marked && inhibits_empty
}

fn fire<K: Kinds>(net: &Net<K>, m: &mut Counts<K>, (t, k): &Pair<K>) {
    let tr = net.transition(*t);
    for a in &tr.consumes {
        *m.get_mut(&a.row(k)).unwrap() -= 1;
    }
    let places: BTreeSet<&K::Place> = tr.produces.iter().collect();
    for p in places {
        *m.entry((p.clone(), k.clone())).or_insert(0) += 1;
    }
}

fn initial<K: Kinds, S: Store<K>>(store: &S, keys: &[K::Key]) -> Counts<K> {
    let rows = store
        .places()
        .into_iter()
        .flat_map(|(p, _)| keys.iter().map(move |k| (p.clone(), k.clone())));
    rows.map(|r| {
        let n = store.row(&r.0, &r.1).len();
        (r, n)
    })
    .filter(|(_, n)| *n > 0)
    .collect()
}

/// A shortest firing sequence (at most `WITNESS_DEPTH`) after which the goal
/// is structurally enabled.
fn witness<K: Kinds>(
    net: &Net<K>,
    start: Counts<K>,
    goal: &Pair<K>,
    keys: &[K::Key],
) -> Option<Vec<Pair<K>>> {
    let pairs: Vec<Pair<K>> = net
        .transition_ids()
        .flat_map(|t| keys.iter().map(move |k| (t, k.clone())))
        .collect();
    let mut seen = BTreeSet::from([start.clone()]);
    let mut queue = VecDeque::from([(start, vec![])]);
    while let Some((m, seq)) = queue.pop_front() {
        if structurally_enabled(net, &m, goal) {
            return Some(seq);
        }
        if seq.len() == WITNESS_DEPTH {
            continue;
        }
        for pair in pairs.iter().filter(|p| structurally_enabled(net, &m, p)) {
            let mut next = m.clone();
            fire(net, &mut next, pair);
            next.retain(|_, n| *n > 0);
            if seen.insert(next.clone()) {
                let mut seq = seq.clone();
                seq.push(pair.clone());
                queue.push_back((next, seq));
            }
        }
    }
    None
}

/// No two need slots (consume or same-key read) of the net share a place, and
/// every consume is at its own key.
fn contention_free<K: Kinds>(net: &Net<K>) -> bool {
    let mut slots = BTreeSet::new();
    net.transition_ids().all(|t| {
        let tr = net.transition(t);
        let own = tr
            .consumes
            .iter()
            .all(|a| matches!(a.key, crate::KeySel::Own));
        let places = tr.consumes.iter().map(|a| &a.place);
        own && places
            .chain(&tr.same_key_reads)
            .all(|p| slots.insert(p.clone()))
    })
}

fn contains_inhibited<P, Key>(e: &Unfillable<P, Key>) -> bool {
    match e {
        Unfillable::Inhibited { .. } => true,
        Unfillable::AllFailed { failures, .. } => {
            failures.iter().any(|(_, f)| contains_inhibited(f))
        }
        Unfillable::NoProducer { .. } | Unfillable::Cycle { .. } => false,
    }
}

fn need_rows<K: Kinds>(net: &Net<K>, (t, k): &Pair<K>) -> Vec<(K::Place, K::Key)> {
    let tr = net.transition(*t);
    let reads = tr.same_key_reads.iter().map(|p| (p.clone(), k.clone()));
    tr.consumes.iter().map(|a| a.row(k)).chain(reads).collect()
}

fn producers<K: Kinds>(net: &Net<K>, place: &K::Place) -> Vec<TransitionId> {
    let mut ps: Vec<TransitionId> = net
        .transition_ids()
        .filter(|t| net.transition(*t).produces.contains(place))
        .collect();
    ps.sort_by_key(|t| std::cmp::Reverse(net.transition(*t).priority));
    ps
}

/// Each failure says something true about the net: environment places have no
/// producer, cycles link back, every producer of a failed row is listed.
fn check_accurate<K: Kinds>(
    net: &Net<K>,
    e: &Unfillable<K::Place, K::Key>,
) -> Result<(), TestCaseError> {
    match e {
        Unfillable::NoProducer { row, path } => {
            prop_assert!(producers(net, &row.0).is_empty(), "{:?}", e);
            prop_assert_eq!(path.last(), Some(row));
        }
        Unfillable::Cycle { path } => {
            let cycles = path
                .split_last()
                .is_some_and(|(last, earlier)| earlier.contains(last));
            prop_assert!(cycles, "{:?} does not cycle", path);
            for w in path.windows(2) {
                let linked = producers(net, &w[0].0)
                    .into_iter()
                    .any(|p| need_rows(net, &(p, w[0].1.clone())).contains(&w[1]));
                prop_assert!(linked, "no producer of {:?} needs {:?}", w[0], w[1]);
            }
        }
        Unfillable::AllFailed {
            row,
            path,
            failures,
        } => {
            prop_assert_eq!(path.last(), Some(row));
            let listed: Vec<TransitionId> = failures.iter().map(|(t, _)| *t).collect();
            prop_assert_eq!(listed, producers(net, &row.0), "{:?}", e);
            for (_, f) in failures {
                check_accurate(net, f)?;
            }
        }
        Unfillable::Inhibited {
            transition,
            key,
            row,
            ..
        } => {
            let tr = net.transition(*transition);
            prop_assert!(tr.inhibits.iter().any(|a| a.row(key) == *row), "{:?}", e);
        }
    }
    Ok(())
}

fn check_sound<K: Kinds>(
    net: &Net<K>,
    start: &Counts<K>,
    goal: &Pair<K>,
    plan: &Plan<K::Key>,
) -> Result<(), TestCaseError> {
    let mut m = start.clone();
    for step in &plan.steps {
        prop_assert!(
            structurally_enabled(net, &m, step),
            "step {:?} of {:?} not enabled at its turn",
            step,
            plan
        );
        fire(net, &mut m, step);
    }
    prop_assert!(
        structurally_enabled(net, &m, goal),
        "goal {:?} not enabled after {:?}",
        goal,
        plan
    );
    let frontier: Vec<_> = plan
        .steps
        .iter()
        .filter(|(t, _)| net.transition(*t).trigger == Trigger::External)
        .cloned()
        .collect();
    prop_assert_eq!(&plan.frontier, &frontier);
    Ok(())
}

thread_local! {
    static COMPLETENESS_HITS: Cell<usize> = const { Cell::new(0) };
}

/// How many contention-free cases with a witness got a non-empty plan on this
/// thread since the last call; resets the count.
pub fn take_completeness_hits() -> usize {
    COMPLETENESS_HITS.with(|c| c.replace(0))
}

/// Pure, deterministic, sound, accurate, and complete up to the named gaps:
/// planning to empty an inhibitor row, and needs that share a row (the first
/// producer and the first supply win, no search across siblings).
pub fn check_plan_laws<K: Kinds, S: Store<K>>(
    net: &Net<K>,
    store: &mut S,
    goal: Pair<K>,
    keys: &[K::Key],
) -> Result<PlanResult<K>, TestCaseError> {
    let rows: Vec<_> = store
        .places()
        .into_iter()
        .flat_map(|(p, _)| keys.iter().map(move |k| (p.clone(), k.clone())))
        .collect();
    let stamps =
        |s: &S| -> Vec<S::RowStamp> { rows.iter().map(|(p, k)| s.row_stamp(p, k)).collect() };
    let before = stamps(store);
    let start = initial(store, keys);
    let bound = net.bind(store).expect("the store matches the net");
    let result = bound.plan(goal.0, &goal.1);
    prop_assert_eq!(&bound.plan(goal.0, &goal.1), &result, "not deterministic");
    prop_assert_eq!(stamps(bound.store()), before, "plan changed the store");
    if structurally_enabled(net, &start, &goal) {
        let solved = Plan {
            steps: vec![],
            frontier: vec![],
        };
        prop_assert_eq!(&result, &Ok(solved), "marked = solved");
    }
    match &result {
        Ok(plan) => check_sound(net, &start, &goal, plan)?,
        Err(e) => check_accurate(net, e)?,
    }
    if let Some(w) = witness(net, start, &goal, keys) {
        let free = contention_free(net);
        match &result {
            Ok(plan) if free && !plan.steps.is_empty() => {
                COMPLETENESS_HITS.with(|c| c.set(c.get() + 1));
            }
            Ok(_) => {}
            Err(e) => prop_assert!(
                contains_inhibited(e) || !free,
                "witness {:?} but {:?}",
                w,
                e
            ),
        }
    }
    Ok(result)
}

fn seed(store: &mut MemStore<TestKinds>, d: Discipline, (p, k): (u8, u8), n: u32) {
    let (n, out) = match d {
        Discipline::Counted { size } => (n.min(size), Out::Unit),
        Discipline::Single | Discipline::Register => (1, Out::New(0)),
        Discipline::Fifo => (n, Out::New(0)),
    };
    let outputs = (0..n).map(|_| (p, k, out.clone())).collect();
    store.apply(Applied {
        consumes: vec![],
        outputs,
    });
}

pub fn check_plan_case(case: &PlanCase) -> Result<(), TestCaseError> {
    let net = case.net.build_with_writers(case.writers);
    let places: BTreeMap<u8, Discipline> = net.places().collect();
    let mut store = MemStore::new(net.places(), 7);
    let marking: BTreeMap<(u8, u8), u32> = case.marking.iter().copied().collect();
    for (row, n) in marking {
        seed(&mut store, places[&row.0], row, n);
    }
    let goal = TransitionId(case.goal % net.transition_ids().count());
    let keys: Vec<u8> = (0..KEYS).collect();
    check_plan_laws(&net, &mut store, (goal, case.key), &keys).map(drop)
}
