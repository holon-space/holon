//! Actor-owned lifetime for `watch_view_*` materialized views.
//!
//! A matview is only useful while something consumes its CDC stream, but its
//! DBSP circuit is walked on every commit whether or not anyone listens. So a
//! watch view is held open by *leases*. A view without a lease and without a
//! pin is idle: it stays for a page that opens again, until more than
//! [`KEPT_IDLE_VIEWS`] are idle.
//!
//! Every field here is owned by the single-threaded database actor and mutated
//! only between command executions. "Count a lease" and "drop the view" are
//! therefore separate, uninterruptible steps on one queue — no lock, and no
//! window in which a view is both leased and being dropped.

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use holon_core::storage::Result;
use holon_core::storage::StorageError;
use tokio::sync::oneshot;

/// The idle views that stay in the file.
pub(crate) const KEPT_IDLE_VIEWS: usize = 20;

/// Proof that its holder keeps one materialized view alive.
///
/// `generation` pins the grant to the view it was issued for: a release that
/// comes after that view was dropped is discarded instead of decrementing a
/// view that was made again under the same name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseGrant {
    pub lease_id: u64,
    pub generation: u64,
}

/// Lease counters the actor republishes after every mutation, so a `DbHandle`
/// reads them without an actor round trip.
#[derive(Debug, Default)]
pub struct MatviewStats {
    leased_views: AtomicU64,
    active_leases: AtomicU64,
    pinned: AtomicU64,
    /// Releases that found the actor's queue full. The actor gives them back
    /// before the next command it takes, so a release never waits and never
    /// needs a runtime.
    overflowed_releases: std::sync::Mutex<Vec<(String, LeaseGrant)>>,
    /// Every view dropped out from under its users, each with every view that
    /// depends on it, in drop order. Append-only: a reader remembers how far it
    /// has read — see `MatviewManager`'s cache of known views.
    drop_log: std::sync::Mutex<Vec<String>>,
}

/// Sample of [`MatviewStats`]. The actor stores the three fields one after the
/// other, inside the command that changed them and before its answer. So a
/// sample taken after an answer shows that command, and one taken while the
/// actor works can mix two states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatviewStatsSnapshot {
    /// Views in use: in creation, leased or pinned.
    pub leased_views: u64,
    /// Sum of the live lease counts over all owned views.
    pub active_leases: u64,
    /// Owned views held open by a pin.
    pub pinned: u64,
}

impl MatviewStats {
    /// Record views about to be dropped. Called by the actor, BEFORE the drop,
    /// from every path that removes a view it did not just create, with the
    /// transitive closure of the views that depend on them.
    pub(crate) fn note_dropped(&self, names: impl IntoIterator<Item = String>) {
        self.drop_log.lock().expect("drop-log mutex").extend(names);
    }

    /// Length of the drop log: a position to read it from later.
    pub(crate) fn drop_log_len(&self) -> usize {
        self.drop_log.lock().expect("drop-log mutex").len()
    }

    /// The views dropped after position `from`, and the log's length now.
    pub(crate) fn drops_since(&self, from: usize) -> (Vec<String>, usize) {
        let log = self.drop_log.lock().expect("drop-log mutex");
        (log[from..].to_vec(), log.len())
    }

    pub(crate) fn overflow_release(&self, view_name: String, grant: LeaseGrant) {
        self.overflowed_releases
            .lock()
            .expect("overflowed-releases mutex")
            .push((view_name, grant));
    }

    pub(crate) fn take_overflowed_releases(&self) -> Vec<(String, LeaseGrant)> {
        std::mem::take(
            &mut *self
                .overflowed_releases
                .lock()
                .expect("overflowed-releases mutex"),
        )
    }

    pub fn snapshot(&self) -> MatviewStatsSnapshot {
        MatviewStatsSnapshot {
            leased_views: self.leased_views.load(Ordering::Relaxed),
            active_leases: self.active_leases.load(Ordering::Relaxed),
            pinned: self.pinned.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn publish(&self, views: &HashMap<String, ViewState>) {
        let mut leased_views = 0u64;
        let mut active_leases = 0u64;
        let mut pinned = 0u64;
        for state in views.values() {
            if let ViewState::Live {
                leases,
                pinned: is_pinned,
                ..
            } = state
            {
                if *leases == 0 && !*is_pinned {
                    continue;
                }
                active_leases += u64::from(*leases);
                if *is_pinned {
                    pinned += 1;
                }
            }
            leased_views += 1;
        }
        self.leased_views.store(leased_views, Ordering::Relaxed);
        self.active_leases.store(active_leases, Ordering::Relaxed);
        self.pinned.store(pinned, Ordering::Relaxed);
    }
}

/// A caller parked on a view whose `CREATE` has not completed yet.
pub(crate) enum ViewWaiter {
    Lease(oneshot::Sender<Result<LeaseGrant>>),
    Pin(oneshot::Sender<Result<()>>),
}

impl ViewWaiter {
    /// Answer this waiter with a failure. The receiver may already be gone
    /// (caller timed out or was cancelled); that is not itself an error.
    pub(crate) fn fail(self, message: String) {
        match self {
            Self::Lease(tx) => {
                let _ = tx.send(Err(StorageError::DatabaseError(message)));
            }
            Self::Pin(tx) => {
                let _ = tx.send(Err(StorageError::DatabaseError(message)));
            }
        }
    }
}

pub(crate) enum ViewState {
    /// The `CREATE MATERIALIZED VIEW` is in flight — possibly parked on the
    /// deferred-DDL queue waiting for a base table. Every waiter is answered
    /// when it completes.
    Creating { waiters: Vec<ViewWaiter> },
    /// The view exists. Without a lease and without a pin it is idle.
    Live {
        leases: u32,
        pinned: bool,
        /// The generation of each grant on this view.
        generation: u64,
    },
}
