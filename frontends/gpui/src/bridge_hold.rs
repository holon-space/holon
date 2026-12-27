//! Test seam: hold one row's bridges between "the engine changed the row" and
//! "the window's list took the change", until the test opens the hold.
//!
//! While a hold is shut on an inserted row the engine has the row but the
//! window's list does not, so a settle that returns in that state returns on a
//! stale frame. A content write is no such case: a row's text reads the shared
//! row cell at paint, so any repaint shows it.
//!
//! The hold sits between a bridge taking a change and applying it, where the
//! epoch relay learns of it only through the bridge's hand-off.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use futures_signals::signal::Mutable;
use futures_signals::signal::SignalExt;
use futures_signals::signal_vec::VecDiff;
use holon_api::EntityUri;
use holon_frontend::ReactiveViewModel;

#[derive(Clone)]
struct Gate {
    opened: Mutable<bool>,
    engaged: Arc<AtomicBool>,
}

static HOLDS: LazyLock<Mutex<HashMap<EntityUri, Gate>>> = LazyLock::new(Default::default);

/// Shut until [`BridgeHold::open`] or drop.
#[must_use = "dropping the hold opens it"]
pub struct BridgeHold {
    row: EntityUri,
    gate: Gate,
}

/// Hold `row`'s data bridge from its next data change on.
pub fn hold_row_bridge(row: EntityUri) -> BridgeHold {
    let gate = Gate {
        opened: Mutable::new(false),
        engaged: Arc::default(),
    };
    let previous = HOLDS.lock().unwrap().insert(row.clone(), gate.clone());
    assert!(previous.is_none(), "{row} already has a bridge hold");
    BridgeHold { row, gate }
}

impl BridgeHold {
    /// Whether the row's bridge reached the hold, i.e. a data change of the
    /// row is waiting on it.
    pub fn engaged(&self) -> bool {
        self.gate.engaged.load(Ordering::SeqCst)
    }

    pub fn open(self) {}
}

impl Drop for BridgeHold {
    fn drop(&mut self) {
        HOLDS.lock().unwrap().remove(&self.row);
        self.gate.opened.set(true);
    }
}

/// The rows whose bridge waits on a shut hold.
pub fn held_rows() -> Vec<EntityUri> {
    HOLDS
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, gate)| gate.engaged.load(Ordering::SeqCst))
        .map(|(row, _)| row.clone())
        .collect()
}

/// Waits while `row` has a shut hold.
pub(crate) async fn wait_while_held(row: &EntityUri) {
    let gate = HOLDS.lock().unwrap().get(row).cloned();
    if let Some(gate) = gate {
        gate.engaged.store(true, Ordering::SeqCst);
        gate.opened.signal().wait_for(true).await;
    }
}

/// Waits while a row that `diff` writes has a shut hold.
pub(crate) async fn wait_while_diff_held(diff: &VecDiff<Arc<ReactiveViewModel>>) {
    let rows: Vec<EntityUri> = match diff {
        VecDiff::UpdateAt { value, .. }
        | VecDiff::InsertAt { value, .. }
        | VecDiff::Push { value } => value.row_id().into_iter().collect(),
        VecDiff::Replace { values } => values.iter().filter_map(|v| v.row_id()).collect(),
        _ => Vec::new(),
    };
    for row in &rows {
        wait_while_held(row).await;
    }
}

#[derive(Clone)]
struct ListGate {
    opened: Mutable<bool>,
    engaged: Arc<AtomicBool>,
}

static LIST_HOLDS: LazyLock<Mutex<HashMap<u64, ListGate>>> = LazyLock::new(Default::default);
static LIST_DRAWINGS: LazyLock<Mutex<HashMap<u64, usize>>> = LazyLock::new(Default::default);
static LIST_BATCHES: LazyLock<Mutex<HashMap<u64, usize>>> = LazyLock::new(Default::default);

/// Shut on one whole list until [`ListHold::open`] or drop: the list's changes
/// collect, and on opening all of them are applied in one window update.
#[must_use = "dropping the hold opens it"]
pub struct ListHold {
    list: u64,
    gate: ListGate,
}

/// Hold the list of the `ReactiveView` with this `stable_cache_key`.
pub fn hold_list(list: u64) -> ListHold {
    let gate = ListGate {
        opened: Mutable::new(false),
        engaged: Arc::default(),
    };
    let previous = LIST_HOLDS.lock().unwrap().insert(list, gate.clone());
    assert!(previous.is_none(), "list {list} already has a hold");
    LIST_BATCHES.lock().unwrap().remove(&list);
    ListHold { list, gate }
}

impl ListHold {
    /// Whether a change of the list waits on the hold.
    pub fn engaged(&self) -> bool {
        self.gate.engaged.load(Ordering::SeqCst)
    }

    pub fn open(self) {}
}

impl Drop for ListHold {
    fn drop(&mut self) {
        LIST_HOLDS.lock().unwrap().remove(&self.list);
        self.gate.opened.set(true);
    }
}

/// Drawings of the list between the first and the last change of the batch
/// that the last hold on it let through; `None` before that batch is applied.
pub fn drawings_in_held_batch(list: u64) -> Option<usize> {
    LIST_BATCHES.lock().unwrap().get(&list).copied()
}

pub(crate) fn note_list_drawing(list: u64) {
    *LIST_DRAWINGS.lock().unwrap().entry(list).or_default() += 1;
}

fn list_drawings(list: u64) -> usize {
    LIST_DRAWINGS.lock().unwrap().get(&list).copied().unwrap_or(0)
}

/// `first` and every later change of `list` while it has a shut hold, with
/// the hook that a batch calls around applying them.
pub(crate) async fn gather_while_list_held<S>(
    list: u64,
    first: VecDiff<Arc<ReactiveViewModel>>,
    stream: &mut S,
) -> (Vec<VecDiff<Arc<ReactiveViewModel>>>, Option<HeldBatch>)
where
    S: futures::Stream<Item = VecDiff<Arc<ReactiveViewModel>>> + Unpin,
{
    use futures::StreamExt;
    use futures::future::Either;
    let gate = LIST_HOLDS.lock().unwrap().get(&list).cloned();
    let Some(gate) = gate else {
        return (vec![first], None);
    };
    gate.engaged.store(true, Ordering::SeqCst);
    let mut diffs = vec![first];
    let mut opened = Box::pin(gate.opened.signal().wait_for(true));
    loop {
        match futures::future::select(opened, stream.next()).await {
            Either::Left(_) => break,
            Either::Right((Some(diff), still_shut)) => {
                diffs.push(diff);
                opened = still_shut;
            }
            Either::Right((None, _)) => break,
        }
    }
    (diffs, Some(HeldBatch { list, first_drawing: None }))
}

/// A batch let through by a list hold; it records the drawings between its
/// first and its last change.
pub(crate) struct HeldBatch {
    list: u64,
    first_drawing: Option<usize>,
}

impl HeldBatch {
    pub(crate) fn before_change(&mut self) {
        self.first_drawing.get_or_insert(list_drawings(self.list));
    }

    pub(crate) fn after_last_change(self) {
        let first = self.first_drawing.expect("a held batch holds at least one change");
        LIST_BATCHES
            .lock()
            .unwrap()
            .insert(self.list, list_drawings(self.list) - first);
    }
}
