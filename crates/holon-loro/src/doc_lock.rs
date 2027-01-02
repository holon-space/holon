//! The doc-boundary lock: the mechanism that makes every observer of a
//! `LoroDoc` see only COMMIT-BOUNDARY states.
//!
//! Loro applies each local op under its own acquisition of the internal state
//! lock, so between any two ops of a write batch a concurrent reader, exporter
//! or saver can observe the batch interior (a tree node created but not yet
//! carrying its `stable_id`, text whose marks have been cleared but not yet
//! re-applied). This lock closes that window at the API boundary: writers hold
//! it across the whole closure *through* `commit()`, readers and exporters hold
//! it shared.
//!
//! The lock is keyed by the `Arc<LoroDoc>` identity, not by the `LoroDocument`
//! wrapper — several wrappers over one inner doc
//! (`LoroDocument::from_existing`, `LoroBackend::target_doc`) must share one
//! lock or the seal is decorative.
//!
//! LOCK ORDER: a thread that holds two documents took the main document first
//! and the share second. The end of an owner's share holds both write guards,
//! so a thread with the opposite order and that end would wait for each other.
//! The lock of the main projection's passes comes before both: a pass reads the
//! documents under it, and that end takes it before the two guards.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use anyhow::bail;
use loro::LoroDoc;
use parking_lot::RwLock;

use crate::owner_index::Owners;
use crate::stable_id_index::StableIds;

/// A lock wait longer than this is a bug, not contention: writes are
/// human-scale and short. Report it instead of hanging forever.
const LOCK_WAIT_BUDGET: Duration = Duration::from_secs(30);

/// Identity of the inner doc a lock guards. Stable for the doc's lifetime.
pub(crate) type DocKey = usize;

/// The [`DocKey`] of `doc`: every holder of one document shares one
/// `Arc<LoroDoc>`, so its address names the document.
pub(crate) fn doc_key(doc: &LoroDoc) -> DocKey {
    std::ptr::from_ref(doc) as DocKey
}

/// Runs on the reading thread each time an outermost read guard is released.
#[cfg(any(test, feature = "test-helpers"))]
pub type AfterReadHook = Arc<dyn Fn() + Send + Sync>;

#[cfg(any(test, feature = "test-helpers"))]
type HookSlot = Arc<parking_lot::Mutex<Option<AfterReadHook>>>;

/// A write reached a document whose page moved to another document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "this change was not saved: the page is no longer shared, and this editor still holds the \
     document of the share. Copy the text, then open the page again."
)]
pub struct DocumentClosed;

#[derive(Clone)]
pub(crate) struct DocLock {
    key: DocKey,
    lock: Arc<RwLock<()>>,
    /// Threads parked on [`Self::write`]. It costs one `Arc<AtomicUsize>` per
    /// doc in the registry, and two SeqCst RMWs on the contended path only —
    /// a path that is already about to park for up to [`LOCK_WAIT_BUDGET`].
    /// An uncontended acquire never touches it.
    waiting: Arc<AtomicUsize>,
    /// Set under the write guard and read under it: no write follows it.
    closed: Arc<AtomicBool>,
    #[cfg(any(test, feature = "test-helpers"))]
    after_read: HookSlot,
    #[cfg(any(test, feature = "test-helpers"))]
    before_park: HookSlot,
}

/// The names of the root maps that a doc held once. Loro keeps a root it
/// registered, also when its last key goes, so a name never leaves.
pub(crate) type HeldRoots = Arc<Mutex<HashSet<String>>>;

/// The indexes derived from one doc.
#[derive(Clone, Default)]
pub(crate) struct Indexes {
    pub(crate) stable_ids: StableIds,
    pub(crate) owners: Owners,
    pub(crate) held_roots: HeldRoots,
}

/// What every lock over one doc shares.
struct Entry {
    /// Proves the entry's doc is still alive.
    doc: Weak<LoroDoc>,
    lock: Arc<RwLock<()>>,
    waiting: Arc<AtomicUsize>,
    closed: Arc<AtomicBool>,
    indexes: Indexes,
    #[cfg(any(test, feature = "test-helpers"))]
    after_read: HookSlot,
    #[cfg(any(test, feature = "test-helpers"))]
    before_park: HookSlot,
}

fn registry() -> std::sync::MutexGuard<'static, HashMap<DocKey, Entry>> {
    static REGISTRY: OnceLock<Mutex<HashMap<DocKey, Entry>>> = OnceLock::new();
    REGISTRY
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .expect("doc-lock registry poisoned")
}

/// The indexes of `doc`, or `None` when no lock was made for it yet. Keyed like
/// [`mutate_guarded`], so a `WriteTxn` reaches its doc's indexes.
///
/// The caller holds the document lock: a commit reaches an index only at the
/// end of the write that made it, so another reader can miss it.
pub(crate) fn indexes_of(doc: &LoroDoc) -> Option<Indexes> {
    let key = doc_key(doc);
    let indexes = registry()
        .get(&key)
        .filter(|entry| entry.doc.strong_count() > 0)
        .map(|entry| entry.indexes.clone())?;
    debug_assert!(
        held(key).reads + held(key).writes > 0,
        "an index of a document is asked without the lock of the document"
    );
    Some(indexes)
}

/// Drops `doc`'s entry, and with it the doc's indexes. For the last
/// holder of `doc`, which is about to free it.
pub(crate) fn forget(doc: &Arc<LoroDoc>) {
    let entry = registry().remove(&doc_key(doc));
    drop(entry);
}

impl DocLock {
    /// The lock for `doc`, creating it on first sight. Any two `LoroDocument`s
    /// wrapping the same `Arc<LoroDoc>` receive the same lock.
    pub(crate) fn for_doc(doc: &Arc<LoroDoc>) -> Self {
        let key = doc_key(doc);
        let mut map = registry();
        // A doc whose last holder was a raw `Arc` leaves its entry; a live
        // `Arc` pins its address, so a dead entry never holds a lock still in
        // use.
        map.retain(|_, entry| entry.doc.strong_count() > 0);
        #[cfg(test)]
        if !map.contains_key(&key) {
            // The address of a freed document can come again.
            let mut nested = NESTED.lock().unwrap();
            nested.retain(|(outer, inner)| ![*outer, *inner].contains(&key));
        }
        let entry = map.entry(key).or_insert_with(|| Entry {
            doc: Arc::downgrade(doc),
            lock: Arc::new(RwLock::new(())),
            waiting: Arc::new(AtomicUsize::new(0)),
            closed: Arc::new(AtomicBool::new(false)),
            indexes: Indexes::default(),
            #[cfg(any(test, feature = "test-helpers"))]
            after_read: HookSlot::default(),
            #[cfg(any(test, feature = "test-helpers"))]
            before_park: HookSlot::default(),
        });
        Self {
            key,
            lock: entry.lock.clone(),
            waiting: entry.waiting.clone(),
            closed: entry.closed.clone(),
            #[cfg(any(test, feature = "test-helpers"))]
            after_read: entry.after_read.clone(),
            #[cfg(any(test, feature = "test-helpers"))]
            before_park: entry.before_park.clone(),
        }
    }

    /// Install (or clear, with `None`) the hook every lock over this doc runs
    /// after an outermost read guard is released.
    #[cfg(any(test, feature = "test-helpers"))]
    pub(crate) fn set_after_read_hook(&self, hook: Option<AfterReadHook>) {
        *self.after_read.lock() = hook;
    }

    /// Install (or clear) the hook a thread runs when another one holds this
    /// doc and it is about to wait, to read or to write.
    #[cfg(any(test, feature = "test-helpers"))]
    pub(crate) fn set_before_park_hook(&self, hook: Option<AfterReadHook>) {
        *self.before_park.lock() = hook;
    }

    #[cfg(any(test, feature = "test-helpers"))]
    fn run_before_park_hook(&self) {
        let hook = self.before_park.lock().clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// How many threads are parked waiting to write this doc.
    ///
    /// A test that must know a writer is BLOCKED — not merely running — reads
    /// this; nothing in production does.
    #[cfg(test)]
    pub(crate) fn writers_waiting(&self) -> usize {
        self.waiting.load(Ordering::SeqCst)
    }

    /// Whether THIS thread currently holds this doc's write guard.
    pub(crate) fn this_thread_holds_write(&self) -> bool {
        held(self.key).writes > 0
    }
}

/// Perform a loro mutation, refusing unless this thread holds the write guard
/// of the document the mutation lands in.
///
/// Every writer that mutates loro state through a retained container handle
/// goes through here — the editor's text cell and the block backend alike.
/// The check sits AT the mutation and not at the enclosing scope on purpose:
/// an op applied outside the guard stays pending in the document's shared
/// transaction, so the next writer's commit carries it under THAT writer's
/// origin, and a check at the scope entry stays green while the mutation moves
/// out from under it.
///
/// `doc` identifies the document the same way [`DocLock`] keys on it, so
/// either the `Arc<LoroDoc>` a writer holds or the `WriteTxn` a `with_write`
/// closure receives can be passed directly.
pub(crate) fn mutate_guarded<R>(
    doc: &LoroDoc,
    what: &str,
    f: impl FnOnce() -> Result<R>,
) -> Result<R> {
    if held(doc_key(doc)).writes == 0 {
        bail!(
            "{what} ran without the document write guard. Its ops stay pending in the \
             document's shared transaction until some other writer commits them under \
             that writer's origin."
        );
    }
    f()
}

/// What this thread already holds for a given doc. Read/write nesting through
/// helper functions is legitimate — the outer holder already has the access the
/// inner call is asking for — but an outer READ that tries to become a WRITE is
/// an unsatisfiable upgrade and must be reported, not deadlocked on.
#[derive(Default, Clone, Copy)]
struct Held {
    reads: u32,
    writes: u32,
}

thread_local! {
    static HELD: std::cell::RefCell<HashMap<DocKey, Held>> =
        std::cell::RefCell::new(HashMap::new());
}

fn held(key: DocKey) -> Held {
    HELD.with(|h| h.borrow().get(&key).copied().unwrap_or_default())
}

/// Which document was locked while which other one was held, by any thread of
/// this process.
#[cfg(test)]
static NESTED: Mutex<std::collections::BTreeSet<(DocKey, DocKey)>> =
    Mutex::new(std::collections::BTreeSet::new());

/// Panics when any thread ever took these two documents the other way round.
/// It needs no unlucky timing: both orders of one pair are enough.
#[cfg(test)]
fn check_order(doc_id: &str, key: DocKey) {
    let outer: Vec<DocKey> = HELD.with(|h| h.borrow().keys().copied().collect());
    if outer.is_empty() {
        return;
    }
    let reversed = {
        let mut nested = NESTED.lock().unwrap();
        nested.extend(outer.iter().map(|outer| (*outer, key)));
        outer.iter().any(|outer| nested.contains(&(key, *outer)))
    };
    assert!(
        !reversed,
        "lock order: doc '{doc_id}' is locked inside a document that is also locked inside it"
    );
}

/// Panics when this thread holds a document. For `lock`, which comes first.
#[cfg(test)]
pub(crate) fn check_no_document_is_held(lock: &str) {
    let held = HELD.with(|h| h.borrow().len());
    assert!(
        held == 0,
        "lock order: {lock} is taken inside {held} document(s)"
    );
}

fn enter(key: DocKey, write: bool) {
    HELD.with(|h| {
        let mut m = h.borrow_mut();
        let e = m.entry(key).or_default();
        if write { e.writes += 1 } else { e.reads += 1 }
    });
}

fn leave(key: DocKey, write: bool) {
    HELD.with(|h| {
        let mut m = h.borrow_mut();
        let e = m.get_mut(&key).expect("doc-lock depth underflow");
        if write {
            e.writes -= 1
        } else {
            e.reads -= 1
        }
        if e.reads == 0 && e.writes == 0 {
            m.remove(&key);
        }
    });
}

/// Restores this thread's nesting depth even if the guarded closure panics.
struct DepthGuard {
    key: DocKey,
    write: bool,
}

impl Drop for DepthGuard {
    fn drop(&mut self) {
        leave(self.key, self.write);
    }
}

impl DocLock {
    /// Run `f` with exclusive access to the doc.
    ///
    /// Reentrant writes pass through: the caller already holds exclusive
    /// access, and re-acquiring a non-reentrant lock would deadlock.
    pub(crate) fn write<R>(&self, doc_id: &str, f: impl FnOnce() -> Result<R>) -> Result<R> {
        let h = held(self.key);
        if h.writes > 0 {
            return f();
        }
        if h.reads > 0 {
            bail!(
                "doc '{doc_id}': a write was requested while this thread holds the doc read lock. \
                 A read guard cannot be upgraded; hoist the write out of the enclosing read."
            );
        }
        #[cfg(test)]
        check_order(doc_id, self.key);
        // Uncontended acquires skip the counter and the timeout machinery
        // entirely; only a thread that is about to park announces itself.
        //
        // This fast path lets an arriving writer barge past writers already
        // parked, which is deliberate: the barging writer is usually the
        // keystroke path, whose hold is ~0.03 ms, and typing must not queue
        // behind a snapshot save. A writer that keeps losing is still bounded
        // by LOCK_WAIT_BUDGET, after which it fails loud instead of hanging.
        let guard = match self.lock.try_write() {
            Some(guard) => guard,
            None => {
                self.waiting.fetch_add(1, Ordering::SeqCst);
                #[cfg(any(test, feature = "test-helpers"))]
                self.run_before_park_hook();
                let parked = self.lock.try_write_for(LOCK_WAIT_BUDGET);
                self.waiting.fetch_sub(1, Ordering::SeqCst);
                let Some(guard) = parked else {
                    bail!(
                        "doc '{doc_id}': timed out after {LOCK_WAIT_BUDGET:?} waiting for the doc \
                         write lock. Another thread is holding it — a doc-lock callback that \
                         re-enters the doc, or a writer blocked on I/O."
                    );
                };
                guard
            }
        };
        let _guard = guard;
        enter(self.key, true);
        let _depth = DepthGuard {
            key: self.key,
            write: true,
        };
        if self.closed.load(Ordering::SeqCst) {
            return Err(DocumentClosed.into());
        }
        f()
    }

    /// Run `f` with exclusive access and, when it succeeds, refuse every later
    /// write with [`DocumentClosed`]. Reads stay possible.
    pub(crate) fn close_after<R>(&self, doc_id: &str, f: impl FnOnce() -> Result<R>) -> Result<R> {
        self.write(doc_id, || {
            let result = f()?;
            self.closed.store(true, Ordering::SeqCst);
            Ok(result)
        })
    }

    /// Run `f` with shared access to the doc. Passes through when this thread
    /// already holds the write lock, and takes a recursive read otherwise, so
    /// helper functions may read from inside either kind of guard.
    pub(crate) fn read<R>(&self, doc_id: &str, f: impl FnOnce() -> Result<R>) -> Result<R> {
        let h = held(self.key);
        if h.writes > 0 || h.reads > 0 {
            return f();
        }
        #[cfg(test)]
        check_order(doc_id, self.key);
        let result = {
            let _guard = match self.lock.try_read_recursive() {
                Some(guard) => guard,
                None => {
                    #[cfg(any(test, feature = "test-helpers"))]
                    self.run_before_park_hook();
                    let Some(guard) = self.lock.try_read_recursive_for(LOCK_WAIT_BUDGET) else {
                        bail!(
                            "doc '{doc_id}': timed out after {LOCK_WAIT_BUDGET:?} waiting for the \
                             doc read lock. A writer is holding it — a long write batch, or a \
                             doc-lock callback that re-enters the doc."
                        );
                    };
                    guard
                }
            };
            enter(self.key, false);
            let _depth = DepthGuard {
                key: self.key,
                write: false,
            };
            f()
        };
        #[cfg(any(test, feature = "test-helpers"))]
        {
            let hook = self.after_read.lock().clone();
            if let Some(hook) = hook {
                hook();
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc() -> Arc<LoroDoc> {
        Arc::new(LoroDoc::new())
    }

    fn dead_entries() -> usize {
        registry()
            .values()
            .filter(|entry| entry.doc.strong_count() == 0)
            .count()
    }

    #[test]
    fn a_doc_its_last_wrapper_drops_leaves_no_entry() {
        let wrapper = crate::loro_document::LoroDocument::new("t".into()).unwrap();
        wrapper.find_by_stable_id("x").unwrap();
        drop(wrapper);
        assert_eq!(
            dead_entries(),
            0,
            "the dropped doc's index stays in the registry"
        );
    }

    /// One case for each arm of the assertion; there is nothing to draw.
    #[test]
    fn an_index_is_handed_out_only_under_the_lock_of_its_doc() {
        let d = doc();
        assert!(indexes_of(&d).is_none(), "a doc without a lock");
        let lock = DocLock::for_doc(&d);
        let asks = || Ok(indexes_of(&d).is_some());
        assert!(lock.read("t", asks).unwrap());
        assert!(lock.write("t", asks).unwrap());
        let other = doc();
        let beside = DocLock::for_doc(&other).read("other", || {
            Ok(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                || indexes_of(&d).is_some(),
            )))
        });
        assert!(
            beside.unwrap().is_err(),
            "the lock of another doc is no lock of this one"
        );
    }

    #[test]
    fn a_doc_dropped_raw_leaves_no_entry_past_the_next_registration() {
        let d = doc();
        DocLock::for_doc(&d);
        drop(d);
        let live = doc();
        DocLock::for_doc(&live);
        assert_eq!(
            dead_entries(),
            0,
            "the dropped doc's index stays in the registry"
        );
    }

    #[test]
    fn two_wrappers_over_one_inner_doc_share_one_lock() {
        let d = doc();
        let a = DocLock::for_doc(&d);
        let b = DocLock::for_doc(&d);
        assert!(Arc::ptr_eq(&a.lock, &b.lock));
        assert!(!Arc::ptr_eq(&a.lock, &DocLock::for_doc(&doc()).lock));
    }

    #[test]
    fn a_write_blocks_a_reader_on_another_thread() {
        let d = doc();
        let lock = DocLock::for_doc(&d);
        let (tx, rx) = std::sync::mpsc::channel();
        let inner = DocLock::for_doc(&d);
        std::thread::scope(|s| {
            lock.write("t", || {
                let h = s.spawn(move || {
                    inner.read("t", || {
                        tx.send(()).unwrap();
                        Ok(())
                    })
                });
                assert!(
                    rx.recv_timeout(Duration::from_millis(250)).is_err(),
                    "the reader observed the doc while the write lock was held"
                );
                Ok(h)
            })
            .unwrap()
            .join()
            .unwrap()
            .unwrap();
        });
    }

    #[test]
    fn nesting_passes_through_instead_of_deadlocking() {
        let d = doc();
        let lock = DocLock::for_doc(&d);
        lock.write("t", || lock.write("t", || lock.read("t", || Ok(()))))
            .unwrap();
        lock.read("t", || lock.read("t", || Ok(()))).unwrap();
    }

    #[test]
    fn a_write_inside_a_read_is_reported_not_deadlocked() {
        let d = doc();
        let lock = DocLock::for_doc(&d);
        let err = lock
            .read("t", || lock.write("t", || Ok(())))
            .expect_err("upgrading a read guard must fail loud");
        assert!(err.to_string().contains("cannot be upgraded"), "{err}");
    }

    #[test]
    fn two_docs_locked_in_both_orders_are_reported_without_a_deadlock() {
        let (a, b) = (doc(), doc());
        let (outer, inner) = (DocLock::for_doc(&a), DocLock::for_doc(&b));
        for _ in 0..2 {
            outer.read("a", || inner.write("b", || Ok(()))).unwrap();
        }
        let swapped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            inner.read("b", || outer.read("a", || Ok(())))
        }));
        assert!(swapped.is_err());
    }

    /// One fixed case: the check has no input but "a document is held".
    #[test]
    fn the_lock_of_the_passes_is_refused_inside_a_document() {
        check_no_document_is_held("the passes");
        let lock = DocLock::for_doc(&doc());
        let inside = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            lock.read("t", || {
                check_no_document_is_held("the passes");
                Ok(())
            })
        }));
        assert!(inside.is_err());
    }

    #[test]
    fn a_panicking_closure_does_not_leak_thread_depth() {
        let d = doc();
        let lock = DocLock::for_doc(&d);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            lock.write::<()>("t", || panic!("boom"))
        }));
        assert!(r.is_err());
        assert_eq!(held(lock.key).writes, 0);
        lock.write("t", || Ok(())).unwrap();
    }
}
