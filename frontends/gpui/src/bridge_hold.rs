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

static ANSWER_HOLD: Mutex<Option<Gate>> = Mutex::new(None);

/// Shut until [`AnswerHold::open`] or drop: no editor takes the answer about
/// the task words of its page.
#[must_use = "dropping the hold opens it"]
pub struct AnswerHold {
    gate: Gate,
}

/// Hold the answers of all editors, also of those that open later.
pub fn hold_vocabulary_answers() -> AnswerHold {
    let gate = Gate {
        opened: Mutable::new(false),
        engaged: Arc::default(),
    };
    let previous = ANSWER_HOLD.lock().unwrap().replace(gate.clone());
    assert!(previous.is_none(), "the answers already have a hold");
    AnswerHold { gate }
}

impl AnswerHold {
    /// Whether an answer waits on the hold.
    pub fn engaged(&self) -> bool {
        self.gate.engaged.load(Ordering::SeqCst)
    }

    pub fn open(self) {}
}

impl Drop for AnswerHold {
    fn drop(&mut self) {
        ANSWER_HOLD.lock().unwrap().take();
        self.gate.opened.set(true);
    }
}

/// Waits while the answers have a shut hold.
pub(crate) async fn wait_while_answers_held() {
    let gate = ANSWER_HOLD.lock().unwrap().clone();
    if let Some(gate) = gate {
        gate.engaged.store(true, Ordering::SeqCst);
        gate.opened.signal().wait_for(true).await;
    }
}

/// Waits while a row that `diff` writes has a shut hold.
pub(crate) async fn wait_while_diff_held(diff: &VecDiff<Arc<ReactiveViewModel>>) {
    for row in &diff_rows(diff) {
        wait_while_held(row).await;
    }
}

fn diff_rows(diff: &VecDiff<Arc<ReactiveViewModel>>) -> Vec<EntityUri> {
    match diff {
        VecDiff::UpdateAt { value, .. }
        | VecDiff::InsertAt { value, .. }
        | VecDiff::Push { value } => value.row_id().into_iter().collect(),
        VecDiff::Replace { values } => values.iter().filter_map(|v| v.row_id()).collect(),
        _ => Vec::new(),
    }
}

pub(crate) type AfterBatch = Box<dyn FnOnce(&mut crate::views::ReactiveShell) + Send>;

#[derive(Clone)]
struct ListGate {
    opened: Mutable<bool>,
    engaged: Arc<AtomicBool>,
    after: Arc<Mutex<Option<AfterBatch>>>,
    lists: Arc<Mutex<Vec<u64>>>,
}

impl ListGate {
    fn new(lists: Vec<u64>) -> Self {
        Self {
            opened: Mutable::new(false),
            engaged: Arc::default(),
            after: Arc::default(),
            lists: Arc::new(Mutex::new(lists)),
        }
    }
}

static LIST_HOLDS: LazyLock<Mutex<HashMap<u64, ListGate>>> = LazyLock::new(Default::default);
/// The rows that a row-keyed list hold waits for, and its gate.
type RowListHold = (Vec<EntityUri>, ListGate);

static ROW_LIST_HOLDS: LazyLock<Mutex<Vec<RowListHold>>> = LazyLock::new(Default::default);
static LIST_DRAWINGS: LazyLock<Mutex<HashMap<u64, usize>>> = LazyLock::new(Default::default);
static LIST_BATCHES: LazyLock<Mutex<HashMap<u64, usize>>> = LazyLock::new(Default::default);

/// Shut on one whole list until [`ListHold::open`] or drop: the list's changes
/// collect, and on opening all of them are applied in one window update.
#[must_use = "dropping the hold opens it"]
pub struct ListHold {
    gate: ListGate,
}

/// Hold the list of the `ReactiveView` with this `stable_cache_key`.
pub fn hold_list(list: u64) -> ListHold {
    let gate = ListGate::new(vec![list]);
    let previous = LIST_HOLDS.lock().unwrap().insert(list, gate.clone());
    assert!(previous.is_none(), "list {list} already has a hold");
    LIST_BATCHES.lock().unwrap().remove(&list);
    ListHold { gate }
}

/// Hold every list whose change carries one of `rows`, for lists that do not
/// exist yet, so their keys are unknown.
pub fn hold_list_with_rows(rows: Vec<EntityUri>) -> ListHold {
    let gate = ListGate::new(Vec::new());
    ROW_LIST_HOLDS.lock().unwrap().push((rows, gate.clone()));
    ListHold { gate }
}

/// The row hold that `first` meets, now also bound to `list`.
fn claim_row_list_hold(list: u64, first: &VecDiff<Arc<ReactiveViewModel>>) -> Option<ListGate> {
    let rows = diff_rows(first);
    let gate = ROW_LIST_HOLDS
        .lock()
        .unwrap()
        .iter()
        .find(|(held, _)| held.iter().any(|r| rows.contains(r)))
        .map(|(_, gate)| gate.clone())?;
    gate.lists.lock().unwrap().push(list);
    let previous = LIST_HOLDS.lock().unwrap().insert(list, gate.clone());
    assert!(previous.is_none(), "list {list} already has a hold");
    LIST_BATCHES.lock().unwrap().remove(&list);
    Some(gate)
}

impl ListHold {
    /// The keys of the held lists; empty while a row hold met no change yet.
    pub fn lists(&self) -> Vec<u64> {
        self.gate.lists.lock().unwrap().clone()
    }

    /// Whether a change of the list waits on the hold.
    pub fn engaged(&self) -> bool {
        self.gate.engaged.load(Ordering::SeqCst)
    }

    /// Runs `f` on the list's shell in the update that applies the batch,
    /// after its last change and before any drawing.
    pub fn then_in_same_update(
        &self,
        f: impl FnOnce(&mut crate::views::ReactiveShell) + Send + 'static,
    ) {
        *self.gate.after.lock().unwrap() = Some(Box::new(f));
    }

    /// Runs `f` on the list's shell after the drawing that shows the batch,
    /// before the next drawing.
    pub fn then_after_its_drawing(
        &self,
        f: impl FnOnce(&mut crate::views::ReactiveShell) + Send + 'static,
    ) {
        let [list] = self.lists()[..] else {
            panic!("the hold is bound to one list, not {:?}", self.lists());
        };
        AFTER_CHANGE_DRAWING
            .lock()
            .unwrap()
            .insert(list, Box::new(f));
    }

    pub fn open(self) {}
}

static AFTER_CHANGE_DRAWING: LazyLock<Mutex<HashMap<u64, AfterBatch>>> =
    LazyLock::new(Default::default);

pub(crate) fn take_after_change_drawing(list: u64) -> Option<AfterBatch> {
    AFTER_CHANGE_DRAWING.lock().unwrap().remove(&list)
}

impl Drop for ListHold {
    fn drop(&mut self) {
        ROW_LIST_HOLDS
            .lock()
            .unwrap()
            .retain(|(_, gate)| !Arc::ptr_eq(&gate.engaged, &self.gate.engaged));
        let mut holds = LIST_HOLDS.lock().unwrap();
        for list in self.lists() {
            holds.remove(&list);
        }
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
    LIST_DRAWINGS
        .lock()
        .unwrap()
        .get(&list)
        .copied()
        .unwrap_or(0)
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
    let Some(gate) = gate.or_else(|| claim_row_list_hold(list, &first)) else {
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
    let after = gate.after.lock().unwrap().take();
    (
        diffs,
        Some(HeldBatch {
            list,
            first_drawing: None,
            after,
        }),
    )
}

/// A batch let through by a list hold; it records the drawings between its
/// first and its last change.
pub(crate) struct HeldBatch {
    list: u64,
    first_drawing: Option<usize>,
    after: Option<AfterBatch>,
}

impl HeldBatch {
    pub(crate) fn before_change(&mut self) {
        self.first_drawing.get_or_insert(list_drawings(self.list));
    }

    pub(crate) fn after_last_change(self, shell: &mut crate::views::ReactiveShell) {
        let first = self
            .first_drawing
            .expect("a held batch holds at least one change");
        LIST_BATCHES
            .lock()
            .unwrap()
            .insert(self.list, list_drawings(self.list) - first);
        if let Some(after) = self.after {
            after(shell);
        }
    }
}

static LINE_COMPARISONS: LazyLock<Mutex<HashMap<u64, usize>>> = LazyLock::new(Default::default);

pub(crate) fn note_line_comparisons(list: u64, comparisons: usize) {
    *LINE_COMPARISONS.lock().unwrap().entry(list).or_default() += comparisons;
}

/// Line keys the list's shell compared since the list was first drawn.
pub fn line_comparisons(list: u64) -> usize {
    LINE_COMPARISONS
        .lock()
        .unwrap()
        .get(&list)
        .copied()
        .unwrap_or(0)
}
