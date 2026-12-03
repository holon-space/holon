//! Laws of a net bound to a store, over drawn `NetCase`s. Each takes a store
//! factory so stores of other crates can run them too.

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

use super::ByHeadCase;
use super::Content;
use super::KEYS;
use super::NetCase;
use super::NetSpec;
use super::SETTLE_BOUND;
use super::TestKinds;
use super::content;
use super::nets::FEED;
use super::nets::FEED_KEY;
use super::nets::HELD;
use super::nets::POOL;
use super::nets::POOL_KEY;
use super::nets::POOL_SIZE;
use super::nets::RUNNING;
use super::nets::RestoreNet;
use super::nets::RestoreOp;
use super::nets::WAIT;
use super::nets::WaiterNet;
use super::nets::WaiterOp;
use super::nets::restore_net;
use super::nets::waiter_net;
use crate::Agenda;
use crate::Applied;
use crate::At;
use crate::Bound;
use crate::BuildError;
use crate::Discipline;
use crate::Net;
use crate::Out;
use crate::RowView;
use crate::Store;
use crate::TransitionId;
use crate::Trigger;
use crate::Unsettled;
use crate::WhyNot;

type Row = (u8, u8);
type Places = BTreeMap<u8, Discipline>;

/// A store that logs every `row` and `keys` call.
pub struct Recording<S> {
    pub inner: S,
    pub log: RefCell<Vec<Access>>,
}

#[derive(Clone, Debug)]
pub enum Access {
    Row(u8, u8),
    Keys(u8),
}

impl<S: Store<TestKinds>> Store<TestKinds> for Recording<S> {
    type Stamp = S::Stamp;
    type RowStamp = S::RowStamp;

    fn row(&self, place: &u8, key: &u8) -> RowView<'_, TestKinds> {
        self.log.borrow_mut().push(Access::Row(*place, *key));
        self.inner.row(place, key)
    }
    fn row_stamp(&self, place: &u8, key: &u8) -> S::RowStamp {
        self.inner.row_stamp(place, key)
    }
    fn keys(&self, place: &u8) -> Vec<u8> {
        self.log.borrow_mut().push(Access::Keys(*place));
        self.inner.keys(place)
    }
    fn places(&self) -> Vec<(u8, Discipline)> {
        self.inner.places()
    }
    fn apply(&mut self, firing: Applied<TestKinds>) -> Vec<S::Stamp> {
        self.inner.apply(firing)
    }
    fn agenda(&mut self) -> &mut Agenda<TestKinds> {
        self.inner.agenda()
    }
}

fn contents<S: Store<TestKinds>>(store: &S) -> BTreeMap<Row, Content> {
    let rows = store
        .places()
        .into_iter()
        .flat_map(|(p, _)| (0..KEYS).map(move |k| (p, k)));
    rows.map(|r| (r, content(store, r))).collect()
}

fn marking<S: Store<TestKinds>>(store: &S) -> BTreeMap<Row, (Content, S::RowStamp)> {
    contents(store)
        .into_iter()
        .map(|(r, c)| (r, (c, store.row_stamp(&r.0, &r.1))))
        .collect()
}

thread_local! {
    static FIFO_MOVES_INTO_NON_EMPTY: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

/// How many predicted moves (index, back) landed in a non-empty Fifo row on
/// this thread since the last call; resets the count.
pub fn take_fifo_moves_into_non_empty() -> (usize, usize) {
    FIFO_MOVES_INTO_NON_EMPTY.with(|c| c.replace((0, 0)))
}

/// The marking a firing must leave, computed on contents alone.
fn predict(
    places: &Places,
    before: BTreeMap<Row, Content>,
    consumes: &[Row],
    outputs: &[(u8, u8, Out<TestKinds>)],
) -> BTreeMap<Row, Content> {
    let mut m = before;
    let mut taken = Vec::new();
    for row in consumes {
        match m.get_mut(row).unwrap() {
            Content::Tokens(v) => taken.push(Some(v.remove(0))),
            Content::Count(n) => {
                *n -= 1;
                taken.push(None);
            }
        }
    }
    for (p, k, out) in outputs {
        let token = match out {
            Out::Unit => {
                let Content::Count(n) = m.get_mut(&(*p, *k)).unwrap() else {
                    unreachable!()
                };
                *n += 1;
                continue;
            }
            Out::New(t) => (*t, At::Back),
            Out::Moved { from, at } => (taken[*from].unwrap(), *at),
        };
        let Content::Tokens(v) = m.get_mut(&(*p, *k)).unwrap() else {
            unreachable!()
        };
        if places[p] == Discipline::Fifo && !v.is_empty() {
            FIFO_MOVES_INTO_NON_EMPTY.with(|c| match token.1 {
                At::Index(_) => c.set((c.get().0 + 1, c.get().1)),
                At::Back => c.set((c.get().0, c.get().1 + 1)),
            });
        }
        if places[p] == Discipline::Register {
            v.clear();
        }
        match token.1 {
            At::Index(i) => v.insert(i, token.0),
            At::Back => v.push(token.0),
        }
    }
    m
}

fn consumes(net: &Net<TestKinds>, t: TransitionId, key: u8) -> Vec<Row> {
    net.transition(t)
        .consumes
        .iter()
        .map(|a| a.row(&key))
        .collect()
}

/// Settles one firing at a time, checking each against `predict`. False when
/// the bound is hit.
fn settle_stepwise<S: Store<TestKinds>>(
    net: &Net<TestKinds>,
    places: &Places,
    bound: &mut Bound<'_, TestKinds, S>,
) -> Result<bool, TestCaseError> {
    for _ in 0..SETTLE_BOUND {
        let Some((t, k)) = bound.next_enabled() else {
            prop_assert_eq!(bound.settle(0).unwrap(), vec![]);
            return Ok(true);
        };
        let fire = bound.enabled(t, &k, None).0.unwrap();
        let expected = predict(
            places,
            contents(bound.store()),
            &consumes(net, t, k),
            &fire.outputs,
        );
        let (Ok(fired) | Err(Unsettled { fired })) = bound.settle(1);
        prop_assert_eq!((fired.len(), fired[0].transition, fired[0].key), (1, t, k));
        prop_assert_eq!(
            contents(bound.store()),
            expected,
            "auto firing {:?} for key {}",
            t,
            k
        );
    }
    Ok(false)
}

/// A firing applies all its outputs (as `predict` says) or, refused, changes
/// nothing.
pub fn check_atomicity<S: Store<TestKinds>>(
    factory: impl Fn(&[(u8, Discipline)]) -> S,
    case: &NetCase,
) -> Result<(), TestCaseError> {
    let net = case.net.build();
    let places: Places = net.places().collect();
    let mut store = factory(&net.places().collect::<Vec<_>>());
    let mut bound = net.bind(&mut store).unwrap();
    let externals = case.net.externals();
    if !settle_stepwise(&net, &places, &mut bound)? {
        return Ok(());
    }
    for &(i, k, b) in &case.calls {
        let t = externals[i % externals.len()];
        let before = marking(bound.store());
        let expected = bound.enabled(t, &k, Some(&b)).0.map(|fire| {
            let before = before.iter().map(|(r, (c, _))| (*r, c.clone())).collect();
            predict(&places, before, &consumes(&net, t, k), &fire.outputs)
        });
        match bound.fire_external(t, k, b) {
            Ok(_) => prop_assert_eq!(Ok(contents(bound.store())), expected),
            Err(why) => {
                prop_assert!(expected.is_err());
                prop_assert_eq!(
                    marking(bound.store()),
                    before,
                    "refused firing ({:?}) changed the store",
                    why
                );
            }
        }
        if !settle_stepwise(&net, &places, &mut bound)? {
            return Ok(());
        }
    }
    Ok(())
}

fn probe<S: Store<TestKinds>>(
    net: &Net<TestKinds>,
    bound: &Bound<'_, TestKinds, Recording<S>>,
    binding: u32,
) -> Result<(), TestCaseError> {
    for t in net.transition_ids() {
        let b = (net.transition(t).trigger == Trigger::External).then_some(binding);
        for k in 0..KEYS {
            bound.store().log.borrow_mut().clear();
            let (eval, fp) = bound.enabled(t, &k, b.as_ref());
            for access in bound.store().log.borrow().iter() {
                match *access {
                    Access::Row(p, k) => prop_assert!(
                        fp.rows.contains_key(&(p, k)) || fp.outputs.contains_key(&(p, k)),
                        "{:?} key {}: row ({}, {}) read but not in the footprint ({:?})",
                        t,
                        k,
                        p,
                        k,
                        eval
                    ),
                    Access::Keys(p) => prop_assert!(
                        fp.scans.contains(&p),
                        "{:?}: scan of {} not in the footprint",
                        t,
                        p
                    ),
                }
            }
            let outputs = match &eval {
                Ok(fire) => fire
                    .outputs
                    .iter()
                    .map(|(p, k, o)| {
                        let index = matches!(
                            o,
                            Out::Moved {
                                at: At::Index(_),
                                ..
                            }
                        );
                        (*p, *k, index)
                    })
                    .collect(),
                Err(WhyNot::OutputFull(p, k)) => vec![(*p, *k, false)],
                Err(WhyNot::IndexPastRow(p, k)) => vec![(*p, *k, true)],
                Err(_) => vec![],
            };
            for (p, k, index) in outputs {
                if index
                    || matches!(
                        net.places().nth(p as usize).unwrap().1,
                        Discipline::Single | Discipline::Counted { .. }
                    )
                {
                    prop_assert!(
                        fp.outputs.contains_key(&(p, k)),
                        "{:?}: output row ({}, {}) can refuse but is not in the footprint",
                        t,
                        p,
                        k
                    );
                }
            }
        }
    }
    Ok(())
}

/// Every row and scan an evaluation touched is in its footprint, refusals
/// included, and so is every output row whose discipline can refuse.
pub fn check_footprint<S: Store<TestKinds>>(
    factory: impl Fn(&[(u8, Discipline)]) -> S,
    case: &NetCase,
) -> Result<(), TestCaseError> {
    let net = case.net.build();
    let mut store = Recording {
        inner: factory(&net.places().collect::<Vec<_>>()),
        log: RefCell::new(vec![]),
    };
    let mut bound = net.bind(&mut store).unwrap();
    let externals = case.net.externals();
    if bound.settle(SETTLE_BOUND).is_err() {
        return Ok(());
    }
    probe(&net, &bound, 0)?;
    for &(i, k, b) in &case.calls {
        let _ = bound.fire_external(externals[i % externals.len()], k, b);
        if bound.settle(SETTLE_BOUND).is_err() {
            return Ok(());
        }
        probe(&net, &bound, b)?;
    }
    Ok(())
}

fn level_dead<S: Store<TestKinds> + Clone>(
    net: &Net<TestKinds>,
    settled: &S,
) -> Result<(), TestCaseError> {
    let mut store = settled.clone();
    let bound = net.bind(&mut store).unwrap();
    for t in net.transition_ids() {
        let tr = net.transition(t);
        if tr.trigger != Trigger::Auto {
            continue;
        }
        let own = tr
            .consumes
            .iter()
            .filter(|a| matches!(a.key, crate::KeySel::Own))
            .map(|a| a.place);
        let keys: BTreeSet<u8> = own
            .chain(tr.same_key_reads.iter().copied())
            .flat_map(|p| settled.keys(&p))
            .collect();
        for k in keys {
            prop_assert!(
                bound.enabled(t, &k, None).0.is_err(),
                "Level-dead: {:?} key {} enabled after settle",
                t,
                k
            );
        }
    }
    Ok(())
}

type Settled<S> = crate::Settled<TestKinds, S>;

/// From the marking `start`, settles on a freshly built net and store copy.
fn settle_from<S: Store<TestKinds> + Clone>(
    spec: &NetSpec,
    start: &S,
    bound: usize,
) -> (Settled<S>, S) {
    let net = spec.build();
    let mut store = start.clone();
    let fired = net.bind(&mut store).unwrap().settle(bound);
    (fired, store)
}

/// The settle laws at one marking; returns the full run and the store after it.
fn settle_laws_at<S: Store<TestKinds> + Clone>(
    spec: &NetSpec,
    start: &S,
) -> Result<(Settled<S>, S), TestCaseError> {
    let (full, end) = settle_from(spec, start, SETTLE_BOUND);
    let (again, end_again) = settle_from(spec, start, SETTLE_BOUND);
    prop_assert_eq!(
        &again,
        &full,
        "determinism: two settles from one marking fired differently"
    );
    prop_assert_eq!(
        marking(&end_again),
        marking(&end),
        "determinism: two settles from one marking left different stores"
    );
    let sequence = match &full {
        Ok(fired) => {
            level_dead(&spec.build(), &end)?;
            fired.clone()
        }
        Err(Unsettled { fired }) => {
            prop_assert_eq!(fired.len(), SETTLE_BOUND);
            fired.clone()
        }
    };
    for n in 0..sequence.len() {
        let (cut, crashed) = settle_from(spec, start, n);
        let Err(Unsettled { fired: prefix }) = cut else {
            return Err(TestCaseError::fail(format!(
                "settle({n}) settled, the full run fired {}",
                sequence.len()
            )));
        };
        prop_assert_eq!(
            &prefix[..],
            &sequence[..n],
            "Unsettled carries a different prefix"
        );
        let (rest, resumed) = settle_from(spec, &crashed, SETTLE_BOUND - n);
        let rest_fired = match &rest {
            Ok(f) | Err(Unsettled { fired: f }) => f,
        };
        let joined: Vec<_> = prefix.iter().chain(rest_fired).cloned().collect();
        prop_assert_eq!(
            &joined,
            &sequence,
            "Crash: a fresh settle after {} firings continued differently",
            n
        );
        prop_assert_eq!(rest.is_ok(), full.is_ok());
        prop_assert_eq!(
            marking(&resumed),
            marking(&end),
            "Crash: a fresh settle after {} firings left a different store",
            n
        );
    }
    Ok((full, end))
}

/// Level-dead after every settle; `Unsettled` carries exactly the applied
/// prefix; Crash: after any prefix, a fresh net settling from the store alone
/// fires the same remaining sequence; determinism: equal runs from equal
/// markings.
pub fn check_settle_laws<S: Store<TestKinds> + Clone>(
    factory: impl Fn(&[(u8, Discipline)]) -> S,
    case: &NetCase,
) -> Result<(), TestCaseError> {
    let net = case.net.build();
    let mut store = factory(&net.places().collect::<Vec<_>>());
    let externals = case.net.externals();
    let mut calls = case.calls.iter();
    loop {
        let (full, end) = settle_laws_at(&case.net, &store)?;
        store = end;
        let (Ok(_), Some(&(i, k, b))) = (full, calls.next()) else {
            return Ok(());
        };
        let mut bound = net.bind(&mut store).unwrap();
        prop_assert_eq!(bound.settle(0).unwrap(), vec![]);
        let _ = bound.fire_external(externals[i % externals.len()], k, b);
    }
}

/// Failed takes put their tokens back in write order, whatever order the
/// takes fail in and whatever was written meanwhile: after every step the
/// feed holds exactly the tokens no take holds or committed, oldest first.
pub fn check_restore_order<S: Store<TestKinds>>(
    factory: impl Fn(&[(u8, Discipline)]) -> S,
    ops: &[RestoreOp],
) -> Result<(), TestCaseError> {
    let RestoreNet {
        net,
        write,
        take,
        fail,
        commit,
    } = restore_net();
    let mut store = factory(&net.places().collect::<Vec<_>>());
    let mut bound = net.bind(&mut store).unwrap();
    bound.settle(0).unwrap();
    let mut written = 0u32;
    let mut open: Vec<u8> = Vec::new();
    let mut committed: BTreeSet<u32> = BTreeSet::new();
    for op in ops {
        match op {
            RestoreOp::Write => {
                written += 1;
                bound.fire_external(write, FEED_KEY, written).unwrap();
            }
            RestoreOp::Take => {
                let Some(key) = (0..KEYS).find(|k| !open.contains(k)) else {
                    continue;
                };
                if bound.store().row(&FEED, &FEED_KEY).is_empty() {
                    continue;
                }
                bound.fire_external(take, key, 0).unwrap();
                open.push(key);
            }
            RestoreOp::Fail(which) | RestoreOp::Commit(which) => {
                if open.is_empty() {
                    continue;
                }
                let key = open.remove(which % open.len());
                if matches!(op, RestoreOp::Commit(_)) {
                    committed.insert(held_token(bound.store(), key));
                    bound.fire_external(commit, key, 0).unwrap();
                } else {
                    bound.fire_external(fail, key, 0).unwrap();
                }
            }
        }
        bound.settle(0).unwrap();
        let held: BTreeSet<u32> = open.iter().map(|k| held_token(bound.store(), *k)).collect();
        let expected: Vec<u32> = (1..=written)
            .filter(|t| !held.contains(t) && !committed.contains(t))
            .collect();
        let Content::Tokens(feed) = content(bound.store(), (FEED, FEED_KEY)) else {
            unreachable!()
        };
        prop_assert_eq!(
            &feed,
            &expected,
            "the feed after {:?}; open takes hold {:?}",
            op,
            held
        );
    }
    Ok(())
}

fn held_token<S: Store<TestKinds>>(store: &S, key: u8) -> u32 {
    match store.row(&RUNNING, &key) {
        RowView::Tokens(t) => *t[0],
        RowView::Count(_) => unreachable!("Running is a token place"),
    }
}

/// A freed pool unit goes to the key that has waited longest, whatever its
/// key: after every step the waiters that took a unit are exactly the oldest
/// arrivals, in arrival order.
pub fn check_waiter_order<S: Store<TestKinds>>(
    factory: impl Fn(&[(u8, Discipline)]) -> S,
    ops: &[WaiterOp],
) -> Result<(), TestCaseError> {
    let WaiterNet {
        net,
        arrive,
        free,
        done,
    } = waiter_net();
    let mut store = factory(&net.places().collect::<Vec<_>>());
    let mut bound = net.bind(&mut store).unwrap();
    bound.settle(0).unwrap();
    let mut arrived = 0u32;
    let mut waiting: Vec<u8> = Vec::new();
    let mut units = 0u32;
    for op in ops {
        match *op {
            WaiterOp::Arrive(key) => {
                let busy = !bound.store().row(&WAIT, &key).is_empty()
                    || !bound.store().row(&HELD, &key).is_empty();
                if busy {
                    continue;
                }
                arrived += 1;
                bound.fire_external(arrive, key, arrived).unwrap();
                waiting.push(key);
            }
            WaiterOp::Free => {
                if bound.store().row(&POOL, &POOL_KEY).len() as u32 == POOL_SIZE {
                    continue;
                }
                bound.fire_external(free, POOL_KEY, 0).unwrap();
                units += 1;
            }
            WaiterOp::Done(key) => {
                if bound.store().row(&HELD, &key).is_empty() {
                    continue;
                }
                bound.fire_external(done, key, 0).unwrap();
            }
        }
        let took: Vec<u8> = bound
            .settle(SETTLE_BOUND)
            .unwrap()
            .iter()
            .map(|f| f.key)
            .collect();
        let n = waiting.len().min(units as usize);
        let expected: Vec<u8> = waiting.drain(..n).collect();
        units -= n as u32;
        prop_assert_eq!(&took, &expected, "takes after {:?}", op);
    }
    Ok(())
}

/// A net builds with `KeyOrder::ByHead(p)` exactly when `p` is an own-key
/// consume of a token place: a counted place has no head to order by.
pub fn check_by_head_refusal(case: &ByHeadCase) -> Result<(), TestCaseError> {
    let t = &case.net.transitions[case.transition];
    let counted = case.net.places[case.place as usize].1.is_counted();
    let own = t
        .consumes
        .iter()
        .any(|&(p, k)| p == case.place && k.is_none());
    match case.net.try_build_with_writers(true) {
        Ok(_) => prop_assert!(own && !counted, "built with ByHead({})", case.place),
        Err(e) => prop_assert_eq!(
            e,
            BuildError::ByHeadNotOwnTokenConsume {
                transition: format!("t{}", case.transition),
                place: case.place,
            }
        ),
    }
    Ok(())
}
