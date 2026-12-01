//! Laws of `Bound::plan`. The oracle replays a plan, and searches for a
//! witness, through the kernel itself (`Bound::fire_external` and
//! `Bound::enabled` on a clone of the store), never through a model of the
//! store. Binds are outside the planner's claim, so the kernel runs a twin of
//! the net: every transition External, with a bind that accepts when its
//! same-key reads are marked and puts one output into each produced place at
//! its own key; places, arcs and disciplines stay the net's.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::Arc;

use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

use super::KEYS;
use super::PlanCase;
use super::TestKinds;
use crate::Applied;
use crate::ArcSpec;
use crate::Discipline;
use crate::Fire;
use crate::KeySel;
use crate::Kinds;
use crate::MemStore;
use crate::Net;
use crate::NetBuilder;
use crate::Out;
use crate::Plan;
use crate::PlanResult;
use crate::Store;
use crate::Transition;
use crate::TransitionId;
use crate::Trigger;
use crate::Unfillable;

type Pair<K> = (TransitionId, <K as Kinds>::Key);

/// The witness search fires at most this many steps.
const WITNESS_DEPTH: usize = 4;

fn arcs<K: Kinds>(arcs: &[ArcSpec<K>]) -> Vec<ArcSpec<K>> {
    arcs.iter()
        .map(|a| ArcSpec {
            place: a.place.clone(),
            key: match &a.key {
                KeySel::Own => KeySel::Own,
                KeySel::Fixed(k) => KeySel::Fixed(k.clone()),
            },
        })
        .collect()
}

fn twin<K: Kinds>(net: &Net<K>) -> Net<K>
where
    K::Place: Send + Sync,
    K::Token: Default,
{
    let mut b = NetBuilder::default();
    for (p, d) in net.places() {
        b.place(p, d);
    }
    for t in net.transition_ids() {
        let tr = net.transition(t);
        let produced: BTreeSet<&K::Place> = tr.produces.iter().collect();
        let outputs: Vec<(K::Place, bool)> = produced
            .into_iter()
            .map(|p| (p.clone(), net.places[p].is_counted()))
            .collect();
        let reads = tr.same_key_reads.clone();
        b.transition(Transition {
            name: tr.name.clone(),
            trigger: Trigger::External,
            priority: tr.priority,
            consumes: arcs(&tr.consumes),
            reads: tr.reads.clone(),
            same_key_reads: tr.same_key_reads.clone(),
            inhibits: arcs(&tr.inhibits),
            produces: tr.produces.clone(),
            key_order: tr.key_order.clone(),
            bind: Arc::new(move |view, key, _| {
                let marked = reads
                    .iter()
                    .all(|p| view.row(p, key).is_some_and(|r| !r.is_empty()));
                let out = |counted| {
                    if counted {
                        Out::Unit
                    } else {
                        Out::New(K::Token::default())
                    }
                };
                marked.then(|| Fire {
                    outputs: outputs
                        .iter()
                        .map(|(p, counted)| (p.clone(), key.clone(), out(*counted)))
                        .collect(),
                })
            }),
        });
    }
    b.build().expect("the twin has the net's places and arcs")
}

fn enabled<K: Kinds, S: Store<K>>(twin: &Net<K>, store: &mut S, (t, k): &Pair<K>) -> bool
where
    K::Binding: Default,
{
    let bound = twin.bind(store).expect("the store matches the net");
    bound.enabled(*t, k, Some(&K::Binding::default())).0.is_ok()
}

fn fire<K: Kinds, S: Store<K>>(twin: &Net<K>, store: &mut S, (t, k): &Pair<K>) -> bool
where
    K::Binding: Default,
{
    let mut bound = twin.bind(store).expect("the store matches the net");
    bound.settle(0).expect("the twin has no auto transition");
    bound
        .fire_external(*t, k.clone(), K::Binding::default())
        .is_ok()
}

/// Token counts of the rows at `keys`: the twin's binds read no token, so
/// they are the whole state the twin fires on.
fn counts<K: Kinds, S: Store<K>>(store: &S, keys: &[K::Key]) -> Vec<usize> {
    store
        .places()
        .into_iter()
        .flat_map(|(p, _)| keys.iter().map(move |k| (p.clone(), k.clone())))
        .map(|(p, k)| store.row(&p, &k).len())
        .collect()
}

/// A shortest firing sequence (at most `WITNESS_DEPTH`) after which the goal
/// is enabled in the twin.
fn witness<K: Kinds, S: Store<K> + Clone>(
    twin: &Net<K>,
    start: &S,
    goal: &Pair<K>,
    keys: &[K::Key],
) -> Option<Vec<Pair<K>>>
where
    K::Binding: Default,
{
    let pairs: Vec<Pair<K>> = twin
        .transition_ids()
        .flat_map(|t| keys.iter().map(move |k| (t, k.clone())))
        .collect();
    let mut seen = BTreeSet::from([counts(start, keys)]);
    let mut queue = VecDeque::from([(start.clone(), vec![])]);
    while let Some((mut m, seq)) = queue.pop_front() {
        if enabled(twin, &mut m, goal) {
            return Some(seq);
        }
        if seq.len() == WITNESS_DEPTH {
            continue;
        }
        for pair in &pairs {
            let mut next = m.clone();
            if fire(twin, &mut next, pair) && seen.insert(counts(&next, keys)) {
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

/// The failure would need a row emptied first: a marked inhibitor, or a full
/// output row.
fn needs_emptying<P, Key>(e: &Unfillable<P, Key>) -> bool {
    match e {
        Unfillable::Inhibited { .. } | Unfillable::RowFull { .. } => true,
        Unfillable::AllFailed { failures, .. } => failures.iter().any(|(_, f)| needs_emptying(f)),
        Unfillable::NoProducer { .. }
        | Unfillable::Cycle { .. }
        | Unfillable::OverCapacity { .. } => false,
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
        Unfillable::OverCapacity {
            transition,
            key,
            row,
            needed,
            capacity,
            ..
        } => {
            let tr = net.transition(*transition);
            let consumed = tr.consumes.iter().filter(|a| a.row(key) == *row).count();
            let read = tr.same_key_reads.contains(&row.0) && row.1 == *key;
            let slots = if consumed == 0 && read { 1 } else { consumed };
            let held = match net.places[&row.0] {
                Discipline::Single | Discipline::Register => Some(1),
                Discipline::Counted { size } => Some(size as usize),
                Discipline::Fifo => None,
            };
            prop_assert_eq!((slots, held), (*needed, Some(*capacity)), "{:?}", e);
            prop_assert!(needed > capacity, "{:?}", e);
        }
        Unfillable::RowFull {
            transition,
            key,
            row,
            ..
        } => {
            let tr = net.transition(*transition);
            prop_assert!(tr.produces.contains(&row.0) && row.1 == *key, "{:?}", e);
            prop_assert_ne!(net.places[&row.0], Discipline::Fifo, "{:?}", e);
        }
    }
    Ok(())
}

fn check_sound<K: Kinds, S: Store<K> + Clone>(
    net: &Net<K>,
    twin: &Net<K>,
    start: &S,
    goal: &Pair<K>,
    plan: &Plan<K::Key>,
) -> Result<(), TestCaseError>
where
    K::Binding: Default,
{
    let mut m = start.clone();
    for step in &plan.steps {
        prop_assert!(
            fire(twin, &mut m, step),
            "step {:?} of {:?} refused at its turn",
            step,
            plan
        );
    }
    prop_assert!(
        enabled(twin, &mut m, goal),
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
/// planning to empty a row (a marked inhibitor, a full output row), and needs
/// that share a row (the first producer and the first supply win, no search
/// across siblings).
pub fn check_plan_laws<K: Kinds, S: Store<K> + Clone>(
    net: &Net<K>,
    store: &mut S,
    goal: Pair<K>,
    keys: &[K::Key],
) -> Result<PlanResult<K>, TestCaseError>
where
    K::Place: Send + Sync,
    K::Token: Default,
    K::Binding: Default,
{
    let rows: Vec<_> = store
        .places()
        .into_iter()
        .flat_map(|(p, _)| keys.iter().map(move |k| (p.clone(), k.clone())))
        .collect();
    let stamps =
        |s: &S| -> Vec<S::RowStamp> { rows.iter().map(|(p, k)| s.row_stamp(p, k)).collect() };
    let before = stamps(store);
    let start = store.clone();
    let twin = twin(net);
    let bound = net.bind(store).expect("the store matches the net");
    let result = bound.plan(goal.0, &goal.1);
    prop_assert_eq!(&bound.plan(goal.0, &goal.1), &result, "not deterministic");
    prop_assert_eq!(stamps(bound.store()), before, "plan changed the store");
    if enabled(&twin, &mut start.clone(), &goal) {
        let solved = Plan {
            steps: vec![],
            frontier: vec![],
        };
        prop_assert_eq!(&result, &Ok(solved), "marked = solved");
    }
    match &result {
        Ok(plan) => check_sound(net, &twin, &start, &goal, plan)?,
        Err(e) => check_accurate(net, e)?,
    }
    if let Some(w) = witness(&twin, &start, &goal, keys) {
        let free = contention_free(net);
        match &result {
            Ok(plan) if free && !plan.steps.is_empty() => {
                COMPLETENESS_HITS.with(|c| c.set(c.get() + 1));
            }
            Ok(_) => {}
            Err(e) => prop_assert!(needs_emptying(e) || !free, "witness {:?} but {:?}", w, e),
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
