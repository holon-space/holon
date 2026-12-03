//! Laws of the order `settle` fires in: a full scan of every auto pair is the
//! oracle of the pair L0 names, and a write costs binds of the keys it
//! touched only.

use std::collections::BTreeSet;

use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

use super::NetCase;
use super::SETTLE_BOUND;
use super::TestKinds;
use super::nets::WriteCostCase;
use super::nets::log_binds;
use super::nets::take_bind_log;
use crate::Applied;
use crate::Bound;
use crate::Discipline;
use crate::KeyOrder;
use crate::KeySel;
use crate::Kinds;
use crate::Out;
use crate::RowView;
use crate::Store;
use crate::TransitionId;
use crate::Unsettled;

/// The first enabled auto pair by trying every auto transition, in priority
/// then declaration order, with every candidate key in its key order.
fn full_scan<S: Store<TestKinds>>(bound: &Bound<'_, TestKinds, S>) -> Option<(TransitionId, u8)> {
    let net = bound.net();
    let store = bound.store();
    for &t in &net.auto_order {
        let tr = net.transition(t);
        let own = tr
            .consumes
            .iter()
            .filter(|a| matches!(a.key, KeySel::Own))
            .map(|a| a.place);
        let keys: BTreeSet<u8> = own
            .chain(tr.same_key_reads.iter().copied())
            .flat_map(|p| store.keys(&p))
            .collect();
        let mut keys: Vec<u8> = keys.into_iter().collect();
        if let KeyOrder::ByHead(place) = tr.key_order {
            keys.sort_by_cached_key(|k| match store.row(&place, k) {
                RowView::Tokens(t) => t.first().map(|t| TestKinds::arrival(t)),
                RowView::Count(_) => unreachable!("ByHead names a token place"),
            });
        }
        if let Some(key) = keys
            .into_iter()
            .find(|k| bound.enabled(t, k, None).0.is_ok())
        {
            return Some((t, key));
        }
    }
    None
}

/// A write straight into the store, as a layer above L0 makes one: it fills
/// an empty row, creates a key, or empties a row (a consume of the head).
fn raw_write((p, d): (u8, Discipline), key: u8, len: usize, b: u32) -> Applied<TestKinds> {
    let full = match d {
        Discipline::Single => len >= 1,
        Discipline::Counted { size } => len >= size as usize,
        Discipline::Register | Discipline::Fifo => false,
    };
    if len > 0 && (full || b % 2 == 1) {
        return Applied {
            consumes: vec![(p, key)],
            outputs: vec![],
        };
    }
    let out = if d.is_counted() {
        Out::Unit
    } else {
        Out::New(1000 + b)
    };
    Applied {
        consumes: vec![],
        outputs: vec![(p, key, out)],
    }
}

/// The pair `next_enabled` names is the pair a full scan names, before every
/// firing of every settle, after external firings and after raw store writes
/// (odd call indices), with one store kept across all of them. A `None` from
/// both is Level-dead.
pub fn check_agenda_matches_full_scan<S: Store<TestKinds>>(
    factory: impl Fn(&[(u8, Discipline)]) -> S,
    case: &NetCase,
) -> Result<(), TestCaseError> {
    let net = case.net.build();
    let mut store = factory(&net.places().collect::<Vec<_>>());
    let externals = case.net.externals();
    let mut calls = case.calls.iter();
    loop {
        let mut bound = net.bind(&mut store).unwrap();
        let mut settled = false;
        for _ in 0..SETTLE_BOUND {
            let full = full_scan(&bound);
            let next = bound.next_enabled();
            prop_assert_eq!(next, full, "the agenda names another pair than a full scan");
            if next.is_none() {
                settled = true;
                break;
            }
            let (Ok(fired) | Err(Unsettled { fired })) = bound.settle(1);
            prop_assert_eq!(fired.len(), 1);
        }
        let (true, Some(&(i, k, b))) = (settled, calls.next()) else {
            return Ok(());
        };
        if i % 2 == 0 {
            prop_assert_eq!(bound.settle(0).unwrap(), vec![]);
            let _ = bound.fire_external(externals[(i / 2) % externals.len()], k, b);
        } else {
            let place = case.net.places[(i / 2) % case.net.places.len()];
            let len = store.row(&place.0, &k).len();
            store.apply(raw_write(place, k, len, b));
        }
    }
}

/// A write costs only the keys it touched: on a net whose arcs stay at their
/// own key, a write and the settle after it call the binds of the written key
/// only, at most once per auto transition and settle round, whatever the
/// number of keys the marking holds.
pub fn check_write_cost<S: Store<TestKinds>>(
    factory: impl Fn(&[(u8, Discipline)]) -> S,
    case: &WriteCostCase,
) -> Result<(), TestCaseError> {
    let net = case.net.build();
    let mut store = factory(&net.places().collect::<Vec<_>>());
    let mut bound = net.bind(&mut store).unwrap();
    if bound.settle(SETTLE_BOUND).is_err() {
        return Ok(());
    }
    let mut token = 0;
    for key in 0..case.keys {
        for &(p, _) in &case.net.places {
            token += 1;
            let _ = bound.fire_external(TransitionId(p as usize), key, token);
            if bound.settle(SETTLE_BOUND).is_err() {
                return Ok(());
            }
        }
    }
    let (p, k) = case.write;
    log_binds();
    let _ = bound.fire_external(TransitionId(p as usize), k, token + 1);
    // The executor binds its store again before every settle.
    let mut bound = net.bind(&mut store).unwrap();
    let (Ok(fired) | Err(Unsettled { fired })) = bound.settle(SETTLE_BOUND);
    let log = take_bind_log();
    prop_assert!(
        log.iter().all(|&key| key == k),
        "a write on key {} of {} called binds of the keys {:?}",
        k,
        case.keys,
        log
    );
    let autos = net.auto_order.len();
    prop_assert!(
        log.len() <= autos * (fired.len() + 1),
        "{} bind calls for {} firings of {} auto transitions",
        log.len(),
        fired.len(),
        autos
    );
    Ok(())
}
