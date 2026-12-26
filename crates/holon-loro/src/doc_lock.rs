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

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::panic::resume_unwind;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use anyhow::bail;
use loro::LoroDoc;
use parking_lot::RwLock;
use tokio::sync::watch;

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

#[derive(Clone)]
pub(crate) struct DocLock {
    key: DocKey,
    lock: Arc<RwLock<()>>,
    /// Threads parked on [`Self::write`]. It costs one `Arc<AtomicUsize>` per
    /// doc in the registry, and two SeqCst RMWs on the contended path only —
    /// a path that is already about to park for up to [`LOCK_WAIT_BUDGET`].
    /// An uncontended acquire never touches it.
    waiting: Arc<AtomicUsize>,
    broken: Arc<watch::Sender<bool>>,
    #[cfg(any(test, feature = "test-helpers"))]
    after_read: HookSlot,
}

/// What every lock over one doc shares.
struct Entry {
    /// Proves the entry's doc is still alive.
    doc: Weak<LoroDoc>,
    lock: Arc<RwLock<()>>,
    waiting: Arc<AtomicUsize>,
    /// True once a panic left a lock inside the doc poisoned.
    broken: Arc<watch::Sender<bool>>,
    stable_ids: StableIds,
    #[cfg(any(test, feature = "test-helpers"))]
    after_read: HookSlot,
}

fn registry() -> std::sync::MutexGuard<'static, HashMap<DocKey, Entry>> {
    static REGISTRY: OnceLock<Mutex<HashMap<DocKey, Entry>>> = OnceLock::new();
    REGISTRY
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .expect("doc-lock registry poisoned")
}

/// The stable-id index of `doc`, or `None` when no lock was made for it yet.
/// Keyed like [`mutate_guarded`], so a `WriteTxn` reaches its doc's index.
pub(crate) fn stable_ids_of(doc: &LoroDoc) -> Option<StableIds> {
    registry()
        .get(&doc_key(doc))
        .filter(|entry| entry.doc.strong_count() > 0)
        .map(|entry| entry.stable_ids.clone())
}

/// Drops `doc`'s entry, and with it the doc's stable-id index. For the last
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
        let entry = map.entry(key).or_insert_with(|| Entry {
            doc: Arc::downgrade(doc),
            lock: Arc::new(RwLock::new(())),
            waiting: Arc::new(AtomicUsize::new(0)),
            broken: Arc::new(watch::Sender::new(false)),
            stable_ids: StableIds::default(),
            #[cfg(any(test, feature = "test-helpers"))]
            after_read: HookSlot::default(),
        });
        Self {
            key,
            lock: entry.lock.clone(),
            waiting: entry.waiting.clone(),
            broken: entry.broken.clone(),
            #[cfg(any(test, feature = "test-helpers"))]
            after_read: entry.after_read.clone(),
        }
    }

    /// Install (or clear, with `None`) the hook every lock over this doc runs
    /// after an outermost read guard is released.
    #[cfg(any(test, feature = "test-helpers"))]
    pub(crate) fn set_after_read_hook(&self, hook: Option<AfterReadHook>) {
        *self.after_read.lock() = hook;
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
        self.run(doc_id, f)
    }

    /// Run `f` inside the outermost guard. The guard is still held when a
    /// panic marks the doc as broken, so a thread parked on it sees the mark.
    fn run<R>(&self, doc_id: &str, f: impl FnOnce() -> Result<R>) -> Result<R> {
        if self.is_broken() {
            bail!("doc '{doc_id}' broke in this session and takes no access; restart Holon");
        }
        catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|panic| {
            self.mark_if_broken(doc_id);
            resume_unwind(panic)
        })
    }

    /// Loro panics at each access once a panic poisoned its transaction lock;
    /// a closure that panicked outside Loro leaves the doc usable.
    fn mark_if_broken(&self, doc_id: &str) {
        let doc = registry()
            .get(&self.key)
            .and_then(|entry| entry.doc.upgrade())
            .expect("the caller of a guarded access holds the doc");
        if catch_unwind(AssertUnwindSafe(|| doc.get_pending_txn_len())).is_err() {
            // Freeing the doc commits it, which would panic again.
            std::mem::forget(doc);
            tracing::error!("doc '{doc_id}' broke in a panic; it takes no access until a restart");
            self.broken.send_replace(true);
        }
    }

    /// Whether a panic broke the doc for good. A refusal that can end, such as
    /// a lock timeout, does not count.
    pub(crate) fn is_broken(&self) -> bool {
        *self.broken.borrow()
    }

    /// Returns once a panic broke the doc.
    pub(crate) async fn until_broken(&self) {
        self.broken
            .subscribe()
            .wait_for(|broken| *broken)
            .await
            .expect("`self` holds the sender");
    }

    /// Run `f` with shared access to the doc. Passes through when this thread
    /// already holds the write lock, and takes a recursive read otherwise, so
    /// helper functions may read from inside either kind of guard.
    pub(crate) fn read<R>(&self, doc_id: &str, f: impl FnOnce() -> Result<R>) -> Result<R> {
        let h = held(self.key);
        if h.writes > 0 || h.reads > 0 {
            return f();
        }
        let result = {
            let Some(_guard) = self.lock.try_read_recursive_for(LOCK_WAIT_BUDGET) else {
                bail!(
                    "doc '{doc_id}': timed out after {LOCK_WAIT_BUDGET:?} waiting for the doc \
                     read lock. A writer is holding it — a long write batch, or a doc-lock \
                     callback that re-enters the doc."
                );
            };
            enter(self.key, false);
            let _depth = DepthGuard {
                key: self.key,
                write: false,
            };
            self.run(doc_id, f)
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

    /// Not a PBT: one forced order. The registry is held here, so the panicked
    /// thread stops on its way to the mark, and the doc's lock must not be free
    /// while it stands there.
    #[test]
    fn a_panic_inside_an_import_marks_the_doc_before_its_lock_is_free() {
        let peer = LoroDoc::new();
        peer.get_text("t").insert(0, "x").unwrap();
        let update = peer.export(loro::ExportMode::all_updates()).unwrap();
        let d = doc();
        let lock = DocLock::for_doc(&d);
        let (reached, panics) = std::sync::mpsc::channel();
        let _subscription = d.subscribe_root(Arc::new(move |_| {
            reached.send(()).unwrap();
            panic!("forced: inside the import");
        }));
        let free_without_mark = std::thread::scope(|s| {
            let marking = registry();
            let import = s.spawn(|| {
                lock.write("t", || {
                    d.import(&update)?;
                    Ok(())
                })
            });
            let import_panics = panics.recv_timeout(Duration::from_secs(10));
            let free = lock
                .lock
                .try_write_for(Duration::from_millis(250))
                .is_some();
            drop(marking);
            import_panics.expect("the import reaches the subscriber");
            assert!(import.join().is_err(), "the panic reaches the caller");
            free
        });
        assert!(!free_without_mark, "a waiting thread finds no mark");
        futures::executor::block_on(lock.until_broken());
        let other = DocLock::for_doc(&d);
        assert!(other.is_broken());
        for access in [other.read("t", || Ok(())), other.write("t", || Ok(()))] {
            let refusal = access.expect_err("a broken doc takes no access");
            assert!(refusal.to_string().contains("restart Holon"), "{refusal}");
        }
    }
}
