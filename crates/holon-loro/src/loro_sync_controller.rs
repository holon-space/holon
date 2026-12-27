//! Outbound projection from Loro to the SQL sink (Loro → projection).
//!
//! Loro is the single authority. It is seeded from the bundled Org assets via
//! intents (`BlockOrdering::create_in_tree`) and mutated by every writer
//! Loro-first (org reconciler, chord ops). This controller projects Loro → SQL
//! ONLY; there is no SQL→Loro direction — no Turso-seed, no streaming mirror,
//! no inbound EventBus consumer. SQL (`block_raw`) is a pure projection.
//!
//! ## One loop, one direction
//!
//! Any change to the Loro doc — a local edit, a peer `doc.import(&delta)`, or a
//! background `.loro` file load — fires `doc.subscribe_root`, which (on the
//! committing thread) extracts the commit's dirty facts
//! (`extract_pending_changes` — a pure function of the event, no `doc` access,
//! no checkout) into a shared queue and wakes the controller. Each wake drives
//! one outbound reconcile via [`LoroProjection`].
//!
//! ## Diff strategy — event-driven, `O(changed)`
//!
//! Steady state is the ONLY steady-state path: drain the pending-facts queue
//! and read just the changed nodes from the CURRENT tree
//! (`incremental_block_changes`), diffing against the in-memory `live` snapshot
//! (the last-emitted state). Cost is proportional to what changed, not the tree
//! size, and nothing checks the shared live doc out — eliminating the torn-walk
//! race behind the flaky `SplitBlock … Block not found`.
//!
//! The full-document walk survives ONLY to (re)seed `live`, in three
//! checkout-free roles: cold-boot seeding (diffing against the SQL sink via
//! [`SinkReader`]), reseed-on-unsettled (a touched node was transiently
//! meta-incomplete), and the unarmed/oversized-batch bootstrap. There is no env
//! switch and no separate persisted base store. The `live` snapshot and the
//! `Frontiers` watermark advance only AFTER the sink write succeeds, so a
//! failed (rolled-back) batch never advances the base ahead of the sink — the
//! next pass reseeds and retries rather than silently dropping the change.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use holon_api::EdgeField;
use holon_api::Value;
use holon_api::block::Block;
use holon_api::commit_clock::CommitClock;
use holon_api::commit_clock::CommitSource;
use holon_api::lifecycle::SessionShutdown;
use holon_api::types::ContentType;
use holon_core::OriginTaggedWrites;
use holon_views::engine::ViewEngine;
use loro::Frontiers;
use tokio::sync::Notify;
use tokio::sync::RwLock;
use tracing::Instrument;
use tracing::error;
use tracing::info;
use tracing::warn;

use crate::LoroDocument;
use crate::LoroDocumentStore;
use crate::loro_backend::SnapshotBlock;
use crate::loro_document_store::DocScope;
use crate::loro_entity_operations::Filled;
use crate::loro_entity_operations::TypedReimport;

/// Filename of the sidecar file that persists the sync watermark next to the
/// `.loro` snapshot. One file per `LoroDocumentStore`.
pub const SIDECAR_FILENAME: &str = "holon_tree.loro.sync";

/// A file of the store folder: the types whose table still has the definition
/// from before a join.
pub const TYPED_ROWS_OWED: &str = "join-typed-rows-owed";

/// How a pass over typed rows reads the tables.
#[derive(Debug, Clone, Copy)]
enum Read<'a> {
    /// The named rows, one by one.
    Rows,
    /// Each table once, and those of the given types even without a named row.
    /// The pass names every row that the document has.
    Tables(&'a [holon_api::EntityName]),
}

/// What [`LoroProjection::rebuild_typed_rows`] found in the document.
#[derive(Debug, Default)]
pub struct RebuiltRows {
    /// The ids that the document knows, deleted ones too.
    pub held: std::collections::BTreeSet<String>,
    /// Why each row that the table does not show is left out.
    pub left_out: Vec<String>,
}

/// Process-global tally of `LoroProjection::project` passes that actually
/// emitted ops. The per-pass `holon_latency` events are opt-in
/// (`HOLON_LATENCY_SLO=1`), so an ordinary boot log carries none of them — boot
/// cadence (how many projection passes a cold scan costs, and how many ops each
/// carries) must stay measurable without re-running under the opt-in.
/// Three relaxed atomics per pass; read via [`projection_stats::snapshot`].
pub mod projection_stats {
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    static PASSES: AtomicU64 = AtomicU64::new(0);
    static OPS: AtomicU64 = AtomicU64::new(0);
    static SNAPSHOT_MS: AtomicU64 = AtomicU64::new(0);
    static APPLY_MS: AtomicU64 = AtomicU64::new(0);
    static SINGLE_OP_PASSES: AtomicU64 = AtomicU64::new(0);
    static FULL_PASSES: AtomicU64 = AtomicU64::new(0);

    /// One projection pass that emitted `ops` op(s) — including a pass that
    /// emitted none, which still walked. `full` distinguishes the
    /// full-document reseed walk from the O(changed) incremental fast path —
    /// the ratio, not the wall time, is what says whether a boot is paying its
    /// quadratic. Counted here so a test can read it without a log parse.
    pub fn record(ops: usize, snapshot_ms: u128, apply_ms: u64, full: bool) {
        if full {
            FULL_PASSES.fetch_add(1, Ordering::Relaxed);
        }
        PASSES.fetch_add(1, Ordering::Relaxed);
        OPS.fetch_add(ops as u64, Ordering::Relaxed);
        SNAPSHOT_MS.fetch_add(snapshot_ms as u64, Ordering::Relaxed);
        APPLY_MS.fetch_add(apply_ms, Ordering::Relaxed);
        if ops == 1 {
            SINGLE_OP_PASSES.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Cumulative counters: passes, ops, single-op passes, snapshot ms, apply
    /// ms.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Stats {
        pub passes: u64,
        pub ops: u64,
        pub single_op_passes: u64,
        /// Passes that took the full-document reseed walk. A cold boot needs
        /// ONE; one per ingested file is the quadratic.
        pub full_passes: u64,
        pub snapshot_ms: u64,
        pub apply_ms: u64,
    }

    pub fn snapshot() -> Stats {
        Stats {
            passes: PASSES.load(Ordering::Relaxed),
            ops: OPS.load(Ordering::Relaxed),
            single_op_passes: SINGLE_OP_PASSES.load(Ordering::Relaxed),
            full_passes: FULL_PASSES.load(Ordering::Relaxed),
            snapshot_ms: SNAPSHOT_MS.load(Ordering::Relaxed),
            apply_ms: APPLY_MS.load(Ordering::Relaxed),
        }
    }
}

/// Why [`wait_for_boot_gate`] stopped waiting. Every variant proceeds to run
/// the loop — a projector that never starts strands every Loro change short of
/// the SQL sink, which is strictly worse than reconciling during a scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootGateOutcome {
    /// The org initial scan finished and opened the gate.
    Opened,
    /// Every gate holder was dropped before it opened (teardown).
    Closed,
    /// The gate never opened within [`BOOT_GATE_WATCHDOG`].
    WatchdogExpired,
}

/// Park until the org initial scan releases the write path, keeping a stuck
/// deferral VISIBLE (periodic `warn!`) and bounded (watchdog), never silent.
pub async fn wait_for_boot_gate(
    mut watcher: holon_core::SyncGateWatcher,
    warn_every: Duration,
    watchdog: Duration,
) -> BootGateOutcome {
    if watcher.state() == holon_core::SyncGateState::Open {
        return BootGateOutcome::Opened;
    }
    info!("[LoroSyncController] reconcile loop deferred until org initial scan completes");
    let started = tokio::time::Instant::now();
    let mut warn_tick = tokio::time::interval_at(started + warn_every, warn_every);
    let watchdog = tokio::time::sleep(watchdog);
    tokio::pin!(watchdog);
    loop {
        tokio::select! {
            r = watcher.wait_open() => {
                return match r {
                    Ok(()) => BootGateOutcome::Opened,
                    Err(e) => {
                        error!(
                            error = %e,
                            "[LoroSyncController] boot gate dropped before opening — \
                             starting the reconcile loop in DISCLOSED degraded mode"
                        );
                        BootGateOutcome::Closed
                    }
                };
            }
            _ = &mut watchdog => {
                error!(
                    waited_s = started.elapsed().as_secs(),
                    "[LoroSyncController] boot gate never opened — org initial scan may be \
                     wedged; starting the reconcile loop in DISCLOSED degraded mode (it will \
                     contend with the scan)"
                );
                return BootGateOutcome::WatchdogExpired;
            }
            _ = warn_tick.tick() => {
                warn!(
                    waited_s = started.elapsed().as_secs(),
                    "[LoroSyncController] reconcile loop still deferred — org initial scan \
                     in progress"
                );
            }
        }
    }
}

/// Above this many pending facts in one drain, the incremental fast path defers
/// to a full reseed: one bulk `snapshot_blocks_from_doc_settled` is cheaper
/// than draining thousands of facts and re-reading each node (cold org-scan /
/// bulk import), and it bounds the accumulator. Floored against `live.len()` so
/// small vaults still take the fast path for modest batches. Heuristic — tune
/// with the `crdt_incr_bench` at scale.
const INCREMENTAL_BATCH_MAX: usize = 512;

/// Why a `project()` pass took the full-reseed walk instead of the O(changed)
/// incremental fast path. Threaded from each trigger site to `emit_ops` so the
/// `holon_latency` projection event can attribute every `mode=full` emission to
/// a specific cause — the per-reason telemetry the reseed-latency workstream
/// (BugFunnel row 71) needs to tell legitimate seeds (`coldboot`) apart from
/// the four reseed *leaks* (`empty_pending_moved_frontier`, `unsettled`,
/// `orphan`, `oversized`) and the recovery path (`sink_fail`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FullReason {
    /// Not seeded at entry: the cold-boot seed walk.
    ColdBoot,
    /// Seeded but not yet armed, and the batch carried a DELETE. The unarmed
    /// delete gate lives on the full walk, so the batch is routed there rather
    /// than have the fast path grow a second copy of it.
    UnarmedDelete,
    /// Seeded+armed, but the drained queue was empty while the oplog frontier
    /// moved (pre-subscription boot window, filtered Checkout, or reseed race).
    EmptyPendingMovedFrontier,
    /// Seeded+armed, incremental batch read an unsettled (meta-incomplete)
    /// tree.
    Unsettled,
    /// Seeded+armed, incremental batch contained an orphan create (a changed
    /// node's parent absent from the O(changed) batch) → reseed from sink
    /// truth.
    Orphan,
    /// Seeded+armed, but the drained batch exceeded the incremental cap
    /// (`INCREMENTAL_BATCH_MAX.max(live_len)`) — cold org-scan / bulk import.
    Oversized,
    /// A prior pass's sink or sidecar write failed; this pass rebuilds the
    /// base from sink truth and retries.
    SinkFail,
    /// A caller asked for it: rows of another writer belong to this projection
    /// now.
    RowsTakenOver,
}

impl FullReason {
    fn as_str(self) -> &'static str {
        match self {
            FullReason::ColdBoot => "coldboot",
            FullReason::UnarmedDelete => "unarmed_delete",
            FullReason::EmptyPendingMovedFrontier => "empty_pending_moved_frontier",
            FullReason::Unsettled => "unsettled",
            FullReason::Orphan => "orphan",
            FullReason::Oversized => "oversized",
            FullReason::SinkFail => "sink_fail",
            FullReason::RowsTakenOver => "rows_taken_over",
        }
    }
}

/// What one [`LoroProjection::project`] pass achieved. Defined beside the
/// `DownstreamProjection` trait so the org path's synchronous `flush` caller
/// sees the same outcome the run loop does.
pub use holon_core::ProjectionPass;

/// The outcome a pass that withheld `ungrounded` op(s) over a snapshot that
/// was `settled` or not must report. Only a converged pass stops the run loop.
fn pass_outcome(ungrounded: usize, settled: bool) -> ProjectionPass {
    if ungrounded > 0 {
        ProjectionPass::Incomplete {
            withheld: ungrounded,
        }
    } else if !settled {
        ProjectionPass::Unsettled
    } else {
        ProjectionPass::Converged
    }
}

/// Whether deletes this pass withheld are OWED to the sink — i.e. whether the
/// pass must report [`ProjectionPass::Incomplete`] because of them.
///
/// The delete gate fires for two unrelated reasons and they must not be
/// conflated. An UNARMED projection withholds the deletes of rows Loro never
/// held by design: Loro is still being seeded, the sink legitimately holds
/// raw-inserted seed-layout rows Loro does not have yet, and the all-clear is
/// `arm()`, not another pass. Calling
/// that incomplete would make every cold boot exhaust its retry budget and
/// raise a banner — and, since the org path now fails on a still-incomplete
/// flush, would fail the boot scan outright.
///
/// Once ARMED the gate can only have fired on an unsettled snapshot, and then a
/// withheld delete is owed to the sink exactly like a withheld create. The
/// share backend's flush barrier reads only this count, so an owed delete of
/// its pass over the prune must show in it.
fn withheld_deletes_are_owed(armed: bool) -> bool {
    armed
}

/// Whether a pass may seed the in-memory `live` base from its own snapshot.
///
/// Seeding after a withhold records the withheld change as ALREADY PROJECTED:
/// the next incremental pass diffs against a base that claims the op landed,
/// finds no difference, and the sink keeps the stale row forever. So a pass
/// that withheld anything must leave `live`/`seeded` alone and stay on the full
/// walk against sink truth, which is where the owed op gets re-emitted. This is
/// a one-line rule with a silent, unbounded failure mode, so it is a named
/// function used by the call site rather than an inline conjunction.
fn may_seed_live(after_settled: bool, ungrounded: usize) -> bool {
    after_settled && ungrounded == 0
}

/// Subject of the global Loro→SQL projection's degraded condition. Not a
/// shared tree — the `subject` field on [`Condition`] is the bus's
/// subject slot, and this projection's subject is the global doc.
pub const GLOBAL_PROJECTION_SUBJECT: &str = "loro-sql-projection";

/// How many passes one wake spends trying to converge, and the first retry
/// delay (doubled per attempt).
///
/// A failed batch rolls back whole and schedules a reseed from sink truth, and
/// a withheld op needs a base that grounds it; both are things the NEXT pass
/// can fix, so a handful of attempts is the right budget. Unbounded retry would
/// spin on a doc that genuinely cannot project, which is a banner, not a CPU
/// burn.
const RECONCILE_MAX_ATTEMPTS: usize = 4;
const RECONCILE_RETRY_BACKOFF: Duration = Duration::from_millis(50);

/// A delivery outside the doc's write guard can be minted after a drain read
/// the high water and before its facts are queued, so a feed would cover a
/// commit the read model has not seen.
fn unguarded_delivery(source: CommitSource, event: &loro::event::DiffEvent<'_>) {
    let message = format!(
        "{source:?} delivered a commit outside its write guard (triggered by {:?}, origin {:?})",
        event.triggered_by, event.origin
    );
    #[cfg(any(test, feature = "test-helpers"))]
    panic!("{message}");
    #[cfg(not(any(test, feature = "test-helpers")))]
    error!("{message}");
}

/// Raise a `BlockFieldUnreadable` condition for each of `unreadable`, and
/// clear each one in `raised` whose block this read covered (`read`) and found
/// readable or gone. `raised` is the set the caller holds raised.
pub(crate) fn disclose_unreadable_fields(
    bus: &holon_conditions::condition_bus::ConditionBus,
    raised: &mut HashSet<(String, &'static str)>,
    read: impl Fn(&str) -> bool,
    unreadable: Vec<crate::loro_backend::UnreadableField>,
) {
    let found: HashSet<(String, &'static str)> = unreadable
        .iter()
        .map(|u| (u.block_id.clone(), u.field))
        .collect();
    raised.retain(|(block_id, field)| {
        let fixed = read(block_id) && !found.contains(&(block_id.clone(), *field));
        if fixed {
            bus.clear(
                &holon_conditions::condition_bus::ConditionKey::block_field_unreadable(
                    block_id, field,
                ),
            );
        }
        !fixed
    });
    for u in unreadable {
        if !raised.contains(&(u.block_id.clone(), u.field)) {
            tracing::warn!(
                block_id = %u.block_id,
                field = u.field,
                stored = %u.stored,
                reason = %u.reason,
                "loro projection: typed block field unreadable; it reads as its default"
            );
        }
        bus.emit(
            holon_conditions::condition_bus::Condition::block_field_unreadable(
                &u.block_id,
                u.field,
                u.stored,
                u.reason,
            ),
        );
        raised.insert((u.block_id, u.field));
    }
}

/// The sticky condition key the projection raises and clears.
pub fn projection_degraded_key() -> holon_conditions::condition_bus::ConditionKey {
    holon_conditions::condition_bus::ConditionKey {
        subject: GLOBAL_PROJECTION_SUBJECT.to_string(),
        kind: holon_conditions::condition_bus::ConditionKind::SQL_PROJECTION_FAILED,
    }
}

/// Whether the SQL sink writes nothing for a content-only update to
/// `new_content` of a block of kind `kind` whose previous content was
/// `old_content`: the sink stores both in the form of that kind.
pub fn content_update_unwritten(old_content: &str, kind: ContentType, new_content: &str) -> bool {
    use holon_api::content_canonical::canonicalize_stored_content;
    let is_source = kind == ContentType::Source;
    canonicalize_stored_content(new_content, is_source)
        == canonicalize_stored_content(old_content, is_source)
}

/// The blocks `ops` name.
fn op_ids(ops: &[(String, holon_api::StorageEntity)]) -> HashSet<String> {
    ops.iter()
        .filter_map(|(_, params)| params.get("id").and_then(|v| v.as_string()))
        .map(str::to_string)
        .collect()
}

/// The blocks whose update changes only `content` and leaves their row in
/// `base`, the rows `ops` were diffed against, as it is, per
/// [`content_update_unwritten`].
fn unchanged_rows(
    ops: &[(String, holon_api::StorageEntity)],
    base: &HashMap<String, SnapshotBlock>,
) -> HashSet<String> {
    ops.iter()
        .filter(|(name, params)| {
            name == "update"
                && params
                    .keys()
                    .all(|k| matches!(&**k, "id" | "content" | "updated_at"))
        })
        .filter_map(|(_, params)| {
            let id = params.get("id")?.as_string()?;
            let content = params.get("content")?.as_string()?;
            let old = &base.get(id)?.block;
            content_update_unwritten(&old.content, old.content_type, content)
                .then(|| id.to_string())
        })
        .collect()
}

/// The rows a pass's ops were diffed against.
enum PassBase<'a> {
    /// Sink truth. `live` may lag it: a full pass that does not seed `live`
    /// (`may_seed_live`) leaves it behind that pass's writes.
    Full {
        before: &'a HashMap<String, SnapshotBlock>,
    },
    /// `live` itself.
    Incremental,
}

/// What a pass made visible, per block, for retiring the clocks it claimed.
struct PassRetire {
    diffed: HashSet<String>,
    unchanged: HashSet<String>,
}

impl PassRetire {
    fn reason(&self, id: &str) -> Option<holon_api::latency_e2e::Retire> {
        if !self.diffed.contains(id) {
            Some(holon_api::latency_e2e::Retire::Unwritten)
        } else if self.unchanged.contains(id) {
            Some(holon_api::latency_e2e::Retire::NoVisibleChange)
        } else {
            None
        }
    }
}

/// `ops` is the diff BEFORE the withhold gates: a withheld op is owed to a
/// later pass, so its block is not unwritten. The gates only drop ops and
/// never a content-only update, so `unchanged` is the same either side.
fn pass_retire(
    base: PassBase<'_>,
    live: &HashMap<String, SnapshotBlock>,
    ops: &[(String, holon_api::StorageEntity)],
) -> PassRetire {
    let base = match base {
        PassBase::Full { before } => before,
        PassBase::Incremental => live,
    };
    PassRetire {
        diffed: op_ids(ops),
        unchanged: unchanged_rows(ops, base),
    }
}

/// Bidirectional sync between Loro and the abstract command/event bus.
pub struct LoroSyncController {
    /// The downstream Loro→SQL projection (consolidator → sink convergent
    /// feed). The controller drives it from its run loop on every Loro
    /// change; org's initial scan drives the same instance synchronously via
    /// [`DownstreamProjection::flush`]. Shared so both callers serialize on
    /// the projection's internal lock and advance one `last_synced` watermark.
    projection: Arc<LoroProjection>,
    wake: Arc<Notify>,
    /// The boot gate's warn period and watchdog.
    timings: Arc<holon_api::Timings>,
    error_count: Arc<AtomicUsize>,
    /// Where a projection that will not converge becomes a banner. Required,
    /// not optional: a stalled projection means SQL — everything the UI reads —
    /// is behind Loro, and the only alternative to disclosing it is showing
    /// stale rows as if they were current.
    degraded: Arc<holon_conditions::condition_bus::ConditionBus>,
    /// See [`LoroSyncControllerHandle::hold_outbound`].
    #[cfg(feature = "test-helpers")]
    outbound_hold: Arc<tokio::sync::Mutex<()>>,
}

/// Lifetime handle returned by `start()`. It owns no lifetime of its own: the
/// doc subscriptions belong to the projection, and the reconcile loop to the
/// session's `SessionShutdown`. Tests inspect the controller state through the
/// accessors on the handle.
pub struct LoroSyncControllerHandle {
    projection: Arc<LoroProjection>,
    /// The shared `block` matview feed (`LiveData`). Held only to keep its CDC
    /// subscribe actor alive for other consumers (the reactive cache) — the
    /// runtime SQL→Loro mirror that used to consume it is retired (Loro is the
    /// authority; see the module doc).
    _block_live: Arc<holon_api::live_data::LiveData<Block>>,
    error_count: Arc<AtomicUsize>,
    /// Allows tests to trigger a reconciliation cycle without mutating Loro.
    wake: Arc<Notify>,
    /// Flipped by the spawned task once it is past the boot gate and about to
    /// enter `run_loop`. Observable because "is the projector reconciling yet?"
    /// is a boot-ordering fact with no other witness.
    run_loop_started: Arc<AtomicBool>,
    #[cfg(feature = "test-helpers")]
    outbound_hold: Arc<tokio::sync::Mutex<()>>,
}

impl LoroSyncControllerHandle {
    /// Waits for the pass in flight, then keeps the reconcile loop from
    /// projecting until the guard is dropped. A flush of the projection by
    /// another caller still runs.
    #[cfg(feature = "test-helpers")]
    pub async fn hold_outbound(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.outbound_hold.clone().lock_owned().await
    }

    /// Current watermark. May lag `oplog_frontiers()` briefly during
    /// reconciliation; tests should call `wait_for_quiescence` before
    /// asserting on downstream state.
    pub fn last_synced_frontiers(&self) -> Frontiers {
        self.projection.last_synced_value()
    }

    /// See [`LoroProjection::pending_is_empty`].
    pub fn pending_is_empty(&self) -> bool {
        self.projection.pending_is_empty()
    }

    /// See [`LoroProjection::is_settled`].
    pub async fn is_settled(&self) -> Result<bool> {
        self.projection.is_settled().await
    }

    /// See [`LoroProjection::wait_settled`].
    pub async fn wait_settled(&self) -> Result<()> {
        self.projection.wait_settled().await
    }

    /// Number of errors the controller has logged since startup. Used by the
    /// bridge invariant `I3 — no silent drops`.
    pub fn error_count(&self) -> usize {
        self.error_count.load(Ordering::SeqCst)
    }

    /// Fire a synthetic wake. Used by tests that want to force a reconcile
    /// pass without touching the doc.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Whether the outbound reconcile loop is past its boot gate and running.
    /// `false` while the org initial scan still owns the write path.
    pub fn run_loop_started(&self) -> bool {
        self.run_loop_started.load(Ordering::SeqCst)
    }
}

impl LoroSyncController {
    pub fn new(
        projection: Arc<LoroProjection>,
        degraded: Arc<holon_conditions::condition_bus::ConditionBus>,
        timings: Arc<holon_api::Timings>,
    ) -> Self {
        let wake = projection.wake_handle();
        Self {
            projection,
            wake,
            timings,
            error_count: Arc::new(AtomicUsize::new(0)),
            degraded,
            #[cfg(feature = "test-helpers")]
            outbound_hold: Arc::default(),
        }
    }

    /// Start the controller.
    ///
    /// 1. Subscribe to EventBus synchronously (mirrors
    ///    `LoroReverseSyncAdapter::start`).
    /// 2. Register `doc.subscribe_root` synchronously so subsequent imports
    ///    queue `wake` notifications.
    /// 3. Fire one synthetic wake so the first loop iteration reconciles any
    ///    offline drift between the persisted watermark and the currently
    ///    loaded Loro state.
    /// 4. Spawn the `tokio::select!` loop on `self`.
    pub async fn start(
        self,
        block_live: Arc<holon_api::live_data::LiveData<Block>>,
        shutdown: Arc<SessionShutdown>,
    ) -> Result<LoroSyncControllerHandle> {
        self.start_gated(block_live, &holon_core::SyncGate::opened(), shutdown)
            .await
    }

    /// [`start`](Self::start), with the run loop held behind `gate`.
    ///
    /// The org initial scan already batches its own sink writes (one
    /// `DownstreamProjection` flush per file). A run loop reconciling
    /// concurrently with the scan undoes that: it wakes once per Loro commit,
    /// so the vault projects one block at a time, each pass paying a full
    /// sibling-scope snapshot and its own SQL transaction.
    ///
    /// The gate lives here rather than at the call sites because *resolving*
    /// the handle is what starts the loop, and any frontend that wants the
    /// handle early (the GPUI MCP debug-handles cell) would otherwise start it.
    /// Only the loop waits — the handle itself is returned immediately, so a
    /// caller blocking on the resolve cannot deadlock. The subscription is
    /// still registered up front, so the scan's flushes drain real pending
    /// facts instead of falling back to full reseeds. The wait is bounded and
    /// noisy (see [`wait_for_boot_gate`]): a wedged scan degrades loudly, it
    /// never parks the projector forever.
    pub async fn start_gated(
        self,
        block_live: Arc<holon_api::live_data::LiveData<Block>>,
        gate: &holon_core::SyncGate,
        shutdown: Arc<SessionShutdown>,
    ) -> Result<LoroSyncControllerHandle> {
        // (1) Loro subscriptions — installed on the PROJECTION, which the org
        // initial scan already drives before this controller is resolved. This
        // call is the no-op case for every production boot; it stays so a test
        // that starts a controller over a bare projection still gets its input
        // leg.
        self.projection.install_doc_subscriptions().await?;

        // (3) Synthetic initial wake so the loop picks up startup drift.
        self.wake.notify_one();

        // Capture handles for the returned LoroSyncControllerHandle.
        let projection = self.projection.clone();
        let error_count = self.error_count.clone();
        let wake = self.wake.clone();
        #[cfg(feature = "test-helpers")]
        let outbound_hold = self.outbound_hold.clone();

        // (3) There is NO SQL→Loro mirror. Loro is the authority, seeded from
        // the bundled Org assets via intents (`BlockOrdering::create_in_tree`);
        // SQL (`block_raw`) is a pure projection written by this controller's
        // outbound `on_loro_changed`. A streaming SQL→Loro reflector was a
        // feedback loop that fought Loro authority (transient SQL retractions
        // deleted Loro-held nodes; stale feed inserts re-created deleted ones)
        // and was load-bearing for ordering in non-obvious ways — removed.

        // (4) Spawn the main loop.
        let run_loop_started = Arc::new(AtomicBool::new(false));
        let started_for_task = run_loop_started.clone();
        // Receive-only: the task must NOT hold a gate sender, or
        // all-holders-dropped becomes unobservable and the degraded path dead.
        let watcher = gate.watcher();
        let shutdown_for_task = shutdown.clone();
        let cancelled_at_gate = shutdown.cancelled();
        let degraded_on_panic = self.degraded.clone();
        shutdown.spawn_disclosing_panic(
            "loro-outbound-reconcile",
            async move {
                // The boot gate can outlive the session (a scan that never
                // completes), so cancellation has to reach the task here too.
                tokio::select! {
                    biased;
                    () = cancelled_at_gate => return,
                    _outcome = wait_for_boot_gate(watcher, self.timings.boot_gate_warn_every, self.timings.boot_gate_watchdog) => {}
                }
                started_for_task.store(true, Ordering::SeqCst);
                self.run_loop(shutdown_for_task).await;
            },
            move |message| {
                degraded_on_panic.emit(holon_conditions::condition_bus::Condition {
                    subject: GLOBAL_PROJECTION_SUBJECT.to_string(),
                    reason: holon_conditions::condition_bus::ConditionKind::SqlProjectionFailed(format!(
                        "the Loro→SQL reconcile loop panicked, so SQL (what the UI reads) and the \
                         org files no longer follow Loro: {message}"
                    )),
                })
            },
        );

        Ok(LoroSyncControllerHandle {
            projection,
            _block_live: block_live,
            error_count,
            wake,
            run_loop_started,
            #[cfg(feature = "test-helpers")]
            outbound_hold,
        })
    }

    async fn run_loop(self, shutdown: Arc<SessionShutdown>) {
        info!("[LoroSyncController] Started outbound Loro→SQL reconcile loop");
        // The only input is `wake` — fired by the Loro `subscribe_root`
        // callback on every doc change (local writes, peer imports). Each wake
        // drives one outbound reconcile. There is no SQL→Loro mirror and no
        // inbound EventBus consumer; Loro is the authority and this loop is its
        // sole projector.
        //
        // A wake is the ONLY input, so a pass that fails or comes back
        // incomplete gets no second chance on its own: without the bounded
        // re-drive below, one rolled-back batch strands SQL behind Loro until
        // the user happens to edit again, and the UI shows stale rows with no
        // sign anything is wrong.
        loop {
            // `biased`: a shutdown must win over a pending wake. A reconcile
            // started here projects into SQL, so it must not begin against a
            // store that is closing.
            tokio::select! {
                biased;
                () = shutdown.cancelled() => {
                    info!("[LoroSyncController] outbound reconcile loop exiting (session shutdown)");
                    return;
                }
                () = self.wake.notified() => {}
            }
            drive_with_redrive(|| self.on_loro_changed(), &self.degraded, &self.error_count).await;
        }
    }

    // -- Outbound (Loro → CommandBus) --------------------------------------

    /// Drive the downstream Loro→SQL projection. Delegates to the shared
    /// [`LoroProjection`] (the same instance org's initial scan flushes), which
    /// serializes concurrent callers and owns the `last_synced` watermark.
    async fn on_loro_changed(&self) -> Result<ProjectionPass> {
        // Test-only seam: hold the Loro→SQL projection back by
        // `HOLON_TEST_PROJECTOR_LAG_MS` so a reader that sees only SQL can be
        // caught observing a block this projection has not landed yet. Behind
        // `test-helpers`, so it cannot reach a production build.
        #[cfg(feature = "test-helpers")]
        if let Ok(ms) = std::env::var("HOLON_TEST_PROJECTOR_LAG_MS")
            && let Ok(ms) = ms.parse::<u64>()
        {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
        }
        #[cfg(feature = "test-helpers")]
        let _held = self.outbound_hold.lock().await;
        self.projection.project().await
    }
}

/// Re-drive `pass` until it converges, up to [`RECONCILE_MAX_ATTEMPTS`] times
/// with doubling backoff. When the budget runs out the projection stays
/// degraded and LOUD — a sticky banner on the degraded bus, not a log line
/// nothing reads. A converged pass clears the banner.
///
/// Split from the run loop so the retry policy is testable without a live doc.
async fn drive_with_redrive<F, Fut>(
    mut pass: F,
    degraded: &holon_conditions::condition_bus::ConditionBus,
    error_count: &AtomicUsize,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<ProjectionPass>>,
{
    let mut backoff = RECONCILE_RETRY_BACKOFF;
    let mut why = String::new();
    let mut unsettled = false;
    for attempt in 1..=RECONCILE_MAX_ATTEMPTS {
        let outcome = pass().await;
        unsettled = matches!(outcome, Ok(ProjectionPass::Unsettled));
        match outcome {
            Ok(ProjectionPass::Converged) => {
                degraded.clear(&projection_degraded_key());
                return;
            }
            Ok(ProjectionPass::Incomplete { withheld }) => {
                why = format!(
                    "{withheld} op(s) withheld because their parent row would not exist at COMMIT"
                );
                warn!(
                    attempt,
                    "[LoroSyncController] Outbound reconcile incomplete: {why}"
                );
            }
            Ok(ProjectionPass::Unsettled) => {
                why = ProjectionPass::UNSETTLED_REASON.to_string();
                warn!(
                    attempt,
                    "[LoroSyncController] Outbound reconcile unsettled: {why}"
                );
            }
            Err(e) => {
                error_count.fetch_add(1, Ordering::SeqCst);
                why = format!("{e:#}");
                error!(
                    attempt,
                    "[LoroSyncController] Outbound reconcile failed: {why}"
                );
            }
        }
        if attempt < RECONCILE_MAX_ATTEMPTS {
            tokio::time::sleep(backoff).await;
            backoff *= 2;
        }
    }
    let summary = if unsettled {
        format!(
            "the Loro→SQL projection did not settle in {RECONCILE_MAX_ATTEMPTS} attempts, so the \
             read model (what the UI reads) is stale: {why}"
        )
    } else {
        format!(
            "the Loro→SQL projection did not converge in {RECONCILE_MAX_ATTEMPTS} attempts, so \
             SQL (what the UI reads) is behind Loro: {why}"
        )
    };
    error!("[LoroSyncController] {summary}");
    raise_projection_degraded(degraded, summary);
}

/// The banner a converged pass of [`drive_with_redrive`] clears.
fn raise_projection_degraded(
    degraded: &holon_conditions::condition_bus::ConditionBus,
    why: String,
) {
    degraded.emit(holon_conditions::condition_bus::Condition {
        subject: GLOBAL_PROJECTION_SUBJECT.to_string(),
        reason: holon_conditions::condition_bus::ConditionKind::SqlProjectionFailed(why),
    });
}

pub use holon_core::SinkReader;

/// The downstream Loro→SQL projection (consolidator → SQL sink convergent
/// feed). Holds exactly what the projection needs — independent of the
/// controller's run-loop task — so it can be constructed and driven without
/// starting the controller. Both the controller run loop and the org initial
/// scan share one instance (via `Arc`) so they advance a single `last_synced`
/// watermark and serialize on `project_lock`.
pub struct LoroProjection {
    doc_store: Arc<RwLock<LoroDocumentStore>>,
    /// The global doc's heads the sink and the read model reflect. A write
    /// can turn [`Self::is_settled`] true, so each writer wakes `passed`.
    last_synced: StdMutex<Frontiers>,
    /// The pinned block consolidator — the single owner of the block
    /// sink-write. The projection hands it the Loro-vs-base diff as a typed
    /// intent `ChangeSet`; it records the intent (op-multiset agreement)
    /// and writes the SQL sink. (Phase 5: replaces the projection's direct
    /// `execute_batch_with_origin` block call.)
    consolidator: Arc<crate::consolidator::BlockConsolidator>,
    /// Read side of the sink — reads the *current* persisted block state as the
    /// diff "before". The projection compares Loro (authority) against this and
    /// emits only genuinely-changed rows (compare-and-skip), so re-projecting
    /// an unchanged snapshot is a no-op regardless of any watermark
    /// position. This is what makes the sink a convergent feed. A trait so
    /// the production Turso sink and the in-memory test stub share one
    /// projection.
    sink_reader: Arc<dyn SinkReader>,
    sidecar_path: PathBuf,
    /// No sidecar existed when this projection was built, so nothing records
    /// which Loro changes the sink already reflects.
    sidecar_absent_at_boot: bool,
    /// Serializes concurrent `project()` calls (controller run loop vs org
    /// flush) so two callers can't both fork at the same watermark and emit
    /// overlapping diffs. Its place among the locks: LOCK ORDER of `doc_lock`.
    project_lock: tokio::sync::Mutex<()>,
    /// Delete-pass gate. `false` until the Loro authority is fully seeded (from
    /// the bundled Org assets via `create_in_tree` intents) → [`Self::arm`].
    /// The Loro→SQL projection's DELETE pass deletes sink rows
    /// absent from Loro — which is only correct once Loro is the *complete*
    /// authority. During bootstrap the org initial scan flushes the projection
    /// (via `FileSyncController::on_file_changed`) before the seed has mirrored
    /// raw-inserted layout blocks (`seed_default_layout`'s journals /
    /// root-layout / sidebar) into Loro; an unarmed projection emits creates +
    /// updates and deletes only the rows of blocks Loro tombstoned, so those
    /// SQL-only seed rows survive until the seed reconciles them into Loro.
    /// Creates/updates are never gated.
    armed: Arc<AtomicBool>,
    /// The last-projected block snapshot, kept live in memory and mutated
    /// **in place** by the incremental fast path (O(changed) per commit). It is
    /// the diff "before" — the sole in-memory projection base. Seeded by a full
    /// reseed on cold boot (and any unsettled/unarmed reseed pass);
    /// steady-state edits mutate only the changed keys. Persistence is not
    /// needed: on restart the snapshot is rebuilt from the loaded `.loro`
    /// (the authority) and reconciled once against the SQL sink.
    live: StdMutex<HashMap<String, SnapshotBlock>>,
    /// `true` once `live` has been seeded by at least one full reseed. Until
    /// then every pass takes the full path (cold-boot reconcile against SQL).
    seeded: AtomicBool,
    /// `TreeID -> stable id` for every live node at the last read of the global
    /// and of the layout doc, so a deleted node — whose Loro meta may already
    /// be gone — can still be mapped to the sink row to delete. One per doc:
    /// with one peer id in both docs, a `TreeID` names a node in each.
    tid_index: [StdMutex<HashMap<loro::TreeID, String>>; 2],
    /// Event-driven incremental input: the `subscribe_root` callback extracts
    /// the dirty facts of each commit (`extract_pending_changes`) and
    /// appends them here on the committing thread. `project()` drains the
    /// whole queue and reads the CURRENT tree for the named nodes —
    /// replacing `doc.diff(last, current)`, which checked the shared live
    /// doc out and raced concurrent readers. Shared
    /// `Arc` so `LoroSyncController::start` can hand the same queue to the
    /// callback. Only the incremental fast path consumes it.
    pending: Arc<StdMutex<Vec<crate::loro_backend::PendingChange>>>,
    /// The same queue for the DEVICE-LOCAL layout doc, fed by its own
    /// `subscribe_root` callback. Separate because `incremental_block_changes`
    /// reads the named nodes out of ONE doc — a fact and the doc it came from
    /// have to travel together.
    layout_pending: Arc<StdMutex<Vec<crate::loro_backend::PendingChange>>>,
    /// The layout doc's counterpart to `last_synced`. In memory only: it gates
    /// the idle short-circuit within a session, and a cold boot takes the full
    /// walk regardless (`seeded` is false), which reads both docs.
    layout_last_synced: StdMutex<Frontiers>,
    /// Set when a pass clears `seeded` and RETURNS (a failed sink or sidecar
    /// write) so the *next* pass's full walk — which sees
    /// only `seeded == false` at entry, indistinguishable from cold boot — can
    /// attribute its `mode=full` event to `sink_fail` rather than `coldboot`.
    /// Taken (cleared) by that next full walk. The orphan reseed falls through
    /// in the SAME pass and sets its reason locally, so it does not use this.
    pending_reseed_reason: StdMutex<Option<FullReason>>,
    /// Fired by the doc subscriptions on every commit; the controller's run
    /// loop waits on it. Lives here because the subscriptions are installed
    /// with the projection, before the controller exists.
    wake: Arc<Notify>,
    /// Bumped after every pass: passes drain the pending queues and advance
    /// the watermarks.
    passed: tokio::sync::watch::Sender<u64>,
    /// Keeps the `subscribe_root` registrations alive. Dropping a
    /// `loro::Subscription` unsubscribes, so these are held for the
    /// projection's lifetime.
    subscriptions: StdMutex<Vec<loro::Subscription>>,
    /// The UI read model, published at the Loro commit BEFORE the sink write.
    /// A second consumer of the same diff, never a second source of truth:
    /// `live` above stays the private diff base and still advances only after
    /// the sink write commits, so the two can be compared at quiescence.
    read_model: Arc<holon_api::block_read_model::BlockReadModel>,
    /// Where a read-model-ahead-of-index divergence is disclosed. The run
    /// loop's own `SqlProjectionFailed` banner only fires after
    /// `RECONCILE_MAX_ATTEMPTS`, which says nothing about the window in which
    /// the UI has already shown a change SQL rejected.
    degraded: Arc<holon_conditions::condition_bus::ConditionBus>,
    /// The shares loaded on this device. Their rows are written by each
    /// share's own projection, so the full walk leaves exactly those rows
    /// alone. `None`: no share machinery, so every row is this walk's.
    shared_trees: Option<Arc<dyn crate::shared_tree::SharedTreeStore>>,
    /// Minted by the doc subscriptions under the doc's write guard; fed only by
    /// `views_engine`.
    commit_clock: Arc<CommitClock>,
    /// Gets each doc's rows read under the same guard as their cover.
    views_engine: Arc<ViewEngine>,
    /// The `(block id, field)` pairs this projection holds a
    /// `BlockFieldUnreadable` condition raised for.
    unreadable_raised: StdMutex<HashSet<(String, &'static str)>>,
    /// The typed entities the Global doc's commits changed and the sink has not
    /// received yet, as `(type root, store key)`.
    entity_pending: Arc<StdMutex<std::collections::BTreeSet<(String, String)>>>,
    /// The spans each Global / Layout doc commit ran under, queued with its
    /// facts and taken by the read that covers it.
    commit_spans: [Arc<StdMutex<Vec<tracing::Span>>>; 2],
    /// The commit spans this pass's reads took: the pass runs under them.
    pass_spans: StdMutex<Vec<tracing::Span>>,
    entity_sink: Option<Arc<dyn crate::loro_entity_operations::TypedEntitySink>>,
    /// The typed rows that the start found in the database, and that the Global
    /// doc has not had since.
    only_in_database: StdMutex<std::collections::BTreeSet<String>>,
    #[cfg(any(test, feature = "test-helpers"))]
    read_seam: StdMutex<Option<ReadSeam>>,
}

/// A test seam run on every incremental read, before it takes the queue.
#[cfg(any(test, feature = "test-helpers"))]
type ReadSeam = Arc<dyn Fn(CommitSource) + Send + Sync>;

/// One incremental read: how many facts it drained, the blocks it changed,
/// whether the doc settled, the frontier it read up to, and what it covers.
type IncrementalRead = (
    usize,
    HashMap<String, Option<SnapshotBlock>>,
    bool,
    Frontiers,
    ReadCover,
);

/// The ops one read of one document saw: its doc key and version vector,
/// read under the same guard as the read's data.
type ReadCover = (u64, loro::VersionVector);

fn read_cover(doc: &loro::LoroDoc) -> ReadCover {
    (crate::doc_lock::doc_key(doc) as u64, doc.oplog_vv())
}

impl LoroProjection {
    #[allow(clippy::too_many_arguments)] // DI wiring; each arg is a distinct subsystem
    pub fn new(
        doc_store: Arc<RwLock<LoroDocumentStore>>,
        last_synced: Frontiers,
        command_bus: Arc<dyn OriginTaggedWrites>,
        sink_reader: Arc<dyn SinkReader>,
        sidecar_path: PathBuf,
        read_model: Arc<holon_api::block_read_model::BlockReadModel>,
        degraded: Arc<holon_conditions::condition_bus::ConditionBus>,
        commit_clock: Arc<CommitClock>,
        views_engine: Arc<ViewEngine>,
    ) -> Self {
        // A `LoroProjection` exists only in the Loro-present config (it IS the
        // Loro→SQL projection), so the consolidator is pinned to Loro.
        let caps = crate::capability::SessionCapabilities::detect_and_pin(true);
        let consolidator = Arc::new(crate::consolidator::BlockConsolidator::new(
            command_bus,
            caps,
        ));
        Self {
            doc_store,
            last_synced: StdMutex::new(last_synced),
            consolidator,
            sink_reader,
            sidecar_path,
            sidecar_absent_at_boot: false,
            project_lock: tokio::sync::Mutex::new(()),
            armed: Arc::new(AtomicBool::new(false)),
            live: StdMutex::new(HashMap::new()),
            seeded: AtomicBool::new(false),
            tid_index: Default::default(),
            layout_pending: Arc::new(StdMutex::new(Vec::new())),
            layout_last_synced: StdMutex::new(Frontiers::default()),
            pending: Arc::new(StdMutex::new(Vec::new())),
            pending_reseed_reason: StdMutex::new(None),
            wake: Arc::new(Notify::new()),
            passed: tokio::sync::watch::Sender::new(0),
            subscriptions: StdMutex::new(Vec::new()),
            read_model,
            degraded,
            shared_trees: None,
            commit_clock,
            views_engine,
            unreadable_raised: StdMutex::new(HashSet::new()),
            entity_pending: Arc::new(StdMutex::new(Default::default())),
            commit_spans: Default::default(),
            pass_spans: StdMutex::new(Vec::new()),
            entity_sink: None,
            only_in_database: Default::default(),
            #[cfg(any(test, feature = "test-helpers"))]
            read_seam: StdMutex::new(None),
        }
    }

    /// Project the typed entities of the Global doc into `sink`.
    pub fn with_entity_sink(
        mut self,
        sink: Arc<dyn crate::loro_entity_operations::TypedEntitySink>,
    ) -> Self {
        self.entity_sink = Some(sink);
        self
    }

    /// Leave the rows of every share loaded in `store` to that share's own
    /// projection.
    pub fn with_shared_trees(
        mut self,
        store: Arc<dyn crate::shared_tree::SharedTreeStore>,
    ) -> Self {
        self.shared_trees = Some(store);
        self
    }

    /// The UI read model this projection publishes into. Handed to consumers
    /// as a [`holon_api::block_read_model::BlockDeltaSource`].
    pub fn read_model(&self) -> Arc<holon_api::block_read_model::BlockReadModel> {
        self.read_model.clone()
    }

    pub fn commit_clock(&self) -> Arc<CommitClock> {
        self.commit_clock.clone()
    }

    /// The wake signal the doc subscriptions fire and the controller's run loop
    /// waits on. Owned here rather than by the controller because the
    /// subscriptions are installed with the projection, which outlives and
    /// precedes it.
    pub fn wake_handle(&self) -> Arc<Notify> {
        self.wake.clone()
    }

    /// Register the `subscribe_root` callbacks that feed the incremental fast
    /// path, on both projected docs. Idempotent.
    ///
    /// This MUST happen before the org initial scan: the scan drives the
    /// projection directly through `DownstreamProjection::flush`, once per
    /// file, and a flush that finds no pending facts cannot take the O(changed)
    /// path and walks the whole accumulated tree instead. Registering it with
    /// the controller (which is gated until the scan finishes) left every one
    /// of the scan's flushes on the full walk — quadratic in vault size, and
    /// the reason `boot_ingest_total` reached 110 s on a 120-file vault.
    ///
    /// The callbacks run on the committing thread while it holds the doc write
    /// guard, so each is a pure function of its event: it extracts facts from
    /// the event's own diff and queues them. Touching the doc from one would
    /// re-enter the guard.
    pub async fn install_doc_subscriptions(&self) -> Result<()> {
        // Resolved BEFORE the lock: holding a `std` guard across an await makes
        // the enclosing future `!Send`, and the DI provider that calls this is
        // spawned.
        let (collab, layout) = self.docs().await?;
        let mut installed = self.subscriptions.lock().unwrap();
        if !installed.is_empty() {
            return Ok(());
        }
        // ALLOW(loro_doc_escape): subscription registration only; the handles
        // never read doc state.
        let (collab_doc, layout_doc) = (collab.doc(), layout.doc());

        for (doc, queue, entity_queue, source, spans) in [
            (
                &collab_doc,
                self.pending.clone(),
                Some(self.entity_pending.clone()),
                CommitSource::LoroGlobal,
                self.commit_spans[0].clone(),
            ),
            (
                &layout_doc,
                self.layout_pending.clone(),
                None,
                CommitSource::LoroLayout,
                self.commit_spans[1].clone(),
            ),
        ] {
            let wake = self.wake.clone();
            let clock = self.commit_clock.clone();
            let lock = crate::doc_lock::DocLock::for_doc(doc);
            installed.push(doc.subscribe_root(Arc::new(move |event| {
                if !lock.this_thread_holds_write() {
                    unguarded_delivery(source, &event);
                }
                clock.mint(source);
                let committing = tracing::Span::current();
                if !committing.is_disabled() {
                    spans.lock().unwrap().push(committing);
                }
                let mut facts = crate::loro_backend::extract_pending_changes(&event);
                if !facts.is_empty() {
                    queue.lock().unwrap().append(&mut facts);
                }
                if let Some(entity_queue) = &entity_queue {
                    let mut changed = crate::loro_entity_operations::changed_entities(&event);
                    if !changed.is_empty() {
                        entity_queue.lock().unwrap().append(&mut changed);
                    }
                }
                wake.notify_one();
            })));
            // Stamps the rows the doc held before this subscription, such as a
            // doc loaded from disk: the engine releases a feed only at a stamp.
            self.commit_clock.mint(source);
        }
        Ok(())
    }

    /// Queue a global-doc fact for the next pass, as the doc's
    /// `subscribe_root` callback does. A push only unsettles, so it needs no
    /// wake; only a pass drains the queue.
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn push_pending(&self, change: crate::loro_backend::PendingChange) {
        self.pending.lock().unwrap().push(change);
    }

    /// Whether both pending-facts queues are empty. A commit that lands while
    /// a pass is in flight leaves its facts here after that pass has already
    /// advanced `last_synced` to the commit's frontiers, so a settle detector
    /// must require this as well as `last_synced == oplog_frontiers`.
    pub fn pending_is_empty(&self) -> bool {
        self.pending.lock().unwrap().is_empty()
            && self.layout_pending.lock().unwrap().is_empty()
            && self.entity_pending.lock().unwrap().is_empty()
    }

    /// Whether every change up to `global` and `layout` (the two projected
    /// documents' `oplog_frontiers`) has reached the sink and the read model.
    /// The watermarks advance only after a pass wrote its rows AND owes
    /// nothing, so an in-flight or owed change always reads as unsettled.
    pub fn is_settled_at(&self, global: &Frontiers, layout: &Frontiers) -> bool {
        &*self.last_synced.lock().unwrap() == global
            && &*self.layout_last_synced.lock().unwrap() == layout
            && self.pending_is_empty()
            && self
                .commit_clock
                .outstanding(CommitSource::LoroGlobal)
                .is_empty()
            && self
                .commit_clock
                .outstanding(CommitSource::LoroLayout)
                .is_empty()
    }

    /// [`Self::is_settled_at`] the documents' current heads. The one settle
    /// predicate for every quiescence detector.
    pub async fn is_settled(&self) -> Result<bool> {
        let (collab, layout) = self.docs().await?;
        let global = collab.with_read(|doc| Ok(doc.oplog_frontiers()))?;
        let layout = layout.with_read(|doc| Ok(doc.oplog_frontiers()))?;
        Ok(self.is_settled_at(&global, &layout))
    }

    /// Returns once [`Self::is_settled`] holds. Wakes on every change that can
    /// turn it true: the end of a pass, and a feed of the commit clock, which
    /// the views engine does on its own thread after the pass.
    pub async fn wait_settled(&self) -> Result<()> {
        let mut passed = self.passed.subscribe();
        let mut fed = self.commit_clock.fed();
        loop {
            passed.borrow_and_update();
            fed.borrow_and_update();
            if self.is_settled().await? {
                return Ok(());
            }
            tokio::select! {
                changed = passed.changed() => changed
                    .map_err(|_| anyhow::anyhow!("the Loro projection ended unsettled"))?,
                changed = fed.changed() => changed
                    .map_err(|_| anyhow::anyhow!("the commit clock ended"))?,
            }
        }
    }

    /// Phase 2 shadow counters `(agreements, divergences)`: how many projection
    /// batches' emitted ops decoded to a `ChangeSet` that agreed with /
    /// diverged from the source op multiset. The gate requires `divergences
    /// == 0`.
    pub fn shadow_changeset_counters(&self) -> (usize, usize) {
        self.consolidator.shadow_counters()
    }

    /// Arm the projection's DELETE pass. Called once, after the seed (bundled
    /// Org assets via `create_in_tree` intents, incl. the raw-inserted seed
    /// layout) has populated Loro, so that Loro is now the complete authority
    /// and deletes of sink-only rows are legitimate. Idempotent.
    /// Whether the DELETE pass is armed. An unarmed projection withholds the
    /// deletes of rows Loro never held, so SQL can legitimately hold rows Loro
    /// does not — a diagnostic a differential oracle needs in order to say WHY
    /// the two disagree instead of only that they do.
    pub fn is_armed(&self) -> bool {
        self.armed.load(Ordering::SeqCst)
    }

    pub fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    /// Test-only view of the incremental diff base (`live`), the atomic
    /// base-advance contract's guarded state.
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn live_snapshot(&self) -> std::collections::HashMap<String, SnapshotBlock> {
        self.live.lock().unwrap().clone()
    }

    /// Runs `seam` in every incremental read, after the cover is taken and
    /// before the rows are read, so a test can commit at that point.
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn set_read_seam(&self, seam: Arc<dyn Fn(CommitSource) + Send + Sync>) {
        *self.read_seam.lock().unwrap() = Some(seam);
    }

    /// The global doc's synced watermark.
    pub fn last_synced_value(&self) -> Frontiers {
        self.last_synced.lock().unwrap().clone()
    }

    /// Test-only view of the seeded flag — flipped to `false` by the atomic
    /// base-advance contract when a sink write fails, forcing a full reseed.
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn is_seeded(&self) -> bool {
        self.seeded.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Build a projection from a storage directory, loading the `last_synced`
    /// watermark from the sidecar (last session's synced frontier). Loro's own
    /// persisted snapshot is the startup source of truth, so this watermark
    /// correctly bounds the first `project()` diff to changes made since the
    /// last session (e.g. org-scan `create_in_tree` blocks).
    #[allow(clippy::too_many_arguments)] // DI wiring; each arg is a distinct subsystem
    pub fn from_storage(
        doc_store: Arc<RwLock<LoroDocumentStore>>,
        command_bus: Arc<dyn OriginTaggedWrites>,
        sink_reader: Arc<dyn SinkReader>,
        storage_dir: &std::path::Path,
        read_model: Arc<holon_api::block_read_model::BlockReadModel>,
        degraded: Arc<holon_conditions::condition_bus::ConditionBus>,
        commit_clock: Arc<CommitClock>,
        views_engine: Arc<ViewEngine>,
    ) -> Result<Self> {
        let sidecar_path = storage_dir.join(SIDECAR_FILENAME);
        let loaded = load_sidecar_blocking(&sidecar_path)?;
        let sidecar_absent_at_boot = loaded.is_none();
        let last_synced = loaded.unwrap_or_default();
        Ok(Self {
            sidecar_absent_at_boot,
            ..Self::new(
                doc_store,
                last_synced,
                command_bus,
                sink_reader,
                sidecar_path,
                read_model,
                degraded,
                commit_clock,
                views_engine,
            )
        })
    }

    /// Set the global watermark to `global` before the first pass, so that
    /// pass diffs from the loaded doc. Wakes [`Self::wait_settled`], because
    /// the write can settle the projection.
    pub fn set_boot_watermark(&self, global: Frontiers) {
        *self.last_synced.lock().unwrap() = global;
        self.passed.send_modify(|n| *n += 1);
    }

    /// Project the Loro doc (the authority) onto the SQL sink, writing only
    /// genuinely-changed rows. The ONLY writer of the `block_raw` rows in Loro
    /// mode. Steady state drains the event-driven pending-facts queue and reads
    /// only the changed nodes (`O(changed)`); the diff "before" is the
    /// in-memory `live` snapshot. The full walk runs only to (re)seed
    /// `live` — cold boot (diffing against the SQL sink),
    /// reseed-on-unsettled, and the unarmed/oversized-batch bootstrap.
    /// Diffing against a stable base means re-projecting an unchanged
    /// snapshot emits zero ops regardless of any frontier position.
    pub async fn project(&self) -> Result<ProjectionPass> {
        let pass = self.project_pass().await;
        self.passed.send_modify(|n| *n += 1);
        pass
    }

    async fn lock_passes(&self) -> tokio::sync::MutexGuard<'_, ()> {
        #[cfg(test)]
        crate::doc_lock::check_no_document_is_held("the lock of the passes");
        self.project_lock.lock().await
    }

    async fn project_pass(&self) -> Result<ProjectionPass> {
        let _guard = self.lock_passes().await;
        let t0 = std::time::Instant::now();

        let (collab, layout) = self.docs().await?;
        self.project_entities(&collab).await?;
        let last = self.last_synced.lock().unwrap().clone();
        let layout_last = self.layout_last_synced.lock().unwrap().clone();
        let seeded = self.seeded.load(Ordering::SeqCst);
        let armed = self.armed.load(Ordering::SeqCst);

        // Reason threaded to `emit_ops` if this pass reaches the full walk.
        // seeded+armed at entry → set at the specific fall-through site below.
        // Not seeded/armed → cold boot, unless a prior pass recorded
        // `sink_fail` when its incremental write failed and returned (taken
        // here). `None` reaching the full walk is a logic error (fails loud via
        // `.expect`).
        let mut full_reason: Option<FullReason> = if seeded {
            None
        } else {
            Some(
                self.pending_reseed_reason
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap_or(FullReason::ColdBoot),
            )
        };

        // ── Incremental fast path — O(changed), event-driven, no checkout
        // ───── The SOLE steady-state projector. Once seeded, drain the
        // pending-facts queue (populated by the `subscribe_root` callback via
        // `extract_pending_changes`) and read only the named nodes from the
        // CURRENT tree. This replaces `doc.diff(last, current)`, which checked
        // the shared live doc out (to `last`, then `current`, then restored)
        // and raced concurrent readers — the root cause of the flaky
        // `SplitBlock … Block not found`. The full walk below survives ONLY for
        // cold-boot seeding, reseed-on-unsettled, and the
        // unarmed/oversized-batch bootstrap. `armed` is deliberately NOT part
        // of this gate. It gates DELETES (see the field's docs:
        // "Creates/updates are never gated"), and the org initial scan runs
        // entirely unarmed — `arm()` is called only after it finishes (crates/
        // holon-orgmode/src/di.rs). Gating the fast path on it too made every
        // one of the scan's per-file commits walk the whole accumulated tree,
        // which is quadratic in vault size: measured 121 full `coldboot` walks
        // for a 120-file boot, 110 s of `boot_ingest_total`. An unarmed batch
        // that carries a delete still routes to the full walk below, so the
        // delete gate itself is untouched.
        if seeded {
            // Drain the WHOLE queue first — never early-return while facts are
            // pending (that would silently drop a committed change).
            let (global_facts, mut changed, mut settled, current, cover) = self.read_incremental(
                &collab,
                &self.pending,
                &self.commit_spans[0],
                &self.tid_index[0],
                CommitSource::LoroGlobal,
            )?;
            let (layout_facts, layout_changed, layout_settled, layout_current, layout_cover) = self
                .read_incremental(
                    &layout,
                    &self.layout_pending,
                    &self.commit_spans[1],
                    &self.tid_index[1],
                    CommitSource::LoroLayout,
                )?;

            // Idle wake: no facts and NEITHER oplog has moved — nothing to do.
            if global_facts == 0
                && layout_facts == 0
                && last == current
                && layout_last == layout_current
            {
                return Ok(ProjectionPass::Converged);
            }

            // Take the O(changed) path only for a bounded, event-supplied
            // batch. An empty queue with a moved frontier (pre-subscription
            // boot window, a filtered Checkout event, or a reseed-race) or an
            // oversized batch (cold org-scan / bulk import — one snapshot beats
            // diffing thousands of rows against `live`) routes to the full
            // reseed below. Both routes are checkout-free, so neither can
            // reintroduce the race.
            let live_len = self.live.lock().unwrap().len();
            let facts = global_facts + layout_facts;
            let take_incremental = facts > 0 && facts <= INCREMENTAL_BATCH_MAX.max(live_len);
            if take_incremental {
                changed.extend(layout_changed);
                settled &= layout_settled;
                if settled {
                    // Build ops + a STAGING plan WITHOUT mutating `live`.
                    // `live` (the diff base) and `last_synced` advance only
                    // AFTER the sink write succeeds — a failed apply (e.g. an
                    // FK reject that rolls the whole batch back) must not
                    // advance the base, which would silently drop the change;
                    // instead we reseed and retry. A node that left the global
                    // tree into a loaded share is moved, not deleted: its row
                    // belongs to the share's projection, as on the full walk.
                    let share_rows = if changed.iter().any(|(_, new)| new.is_none()) {
                        collab.with_read(|doc| {
                            registered_share_rows(doc, self.shared_trees.as_deref())
                        })?
                    } else {
                        std::collections::HashSet::new()
                    };
                    let (ops, staging, before_len, after_len, has_orphan, has_unarmed_delete) = {
                        let live = self.live.lock().unwrap();
                        let before_len = live.len();
                        let mut ops: Vec<(String, holon_api::StorageEntity)> = Vec::new();
                        // (id, Some(block)) = insert/update into `live`; (id,
                        // None) = remove from `live`. Applied only on emit_ops
                        // success.
                        let mut staging: Vec<(String, Option<SnapshotBlock>)> = Vec::new();
                        let mut creates = 0usize;
                        let mut deletes = 0usize;
                        for (id, new) in changed {
                            match new {
                                Some(nb) => match live.get(&id) {
                                    None => {
                                        ops.push(("create".to_string(), block_to_params(&nb)));
                                        staging.push((id, Some(nb)));
                                        creates += 1;
                                    }
                                    Some(old) if blocks_differ(old, &nb) => {
                                        ops.push((
                                            "update".to_string(),
                                            block_diff_params(old, &nb),
                                        ));
                                        staging.push((id, Some(nb)));
                                    }
                                    Some(_) => { /* identical — no-op (compare-and-skip) */ }
                                },
                                None if share_rows.contains(&id) => {
                                    if live.contains_key(&id) {
                                        staging.push((id, None));
                                    }
                                }
                                None => {
                                    if live.contains_key(&id) {
                                        let mut params = holon_api::StorageEntity::new();
                                        params.insert("id".into(), Value::String(id.clone()));
                                        ops.push(("delete".to_string(), params));
                                        staging.push((id, None));
                                        deletes += 1;
                                    }
                                }
                            }
                        }
                        let after_len = before_len + creates - deletes;
                        // Ungrounded-parent guard. Any op that names a
                        // `block_raw.parent_id` whose row will not exist at
                        // COMMIT trips the deferred self-FK and rolls the WHOLE
                        // batch back, silently dropping every co-batched row.
                        // Two ways an O(changed) batch produces one:
                        //   * a CREATE whose ancestor changed in an earlier,
                        //     already- drained interval, so it is missing from
                        //     this batch; or
                        //   * an UPDATE that re-parents a block onto a parent
                        //     this batch (or an earlier one) DELETED — the
                        //     cross-peer indent+join shape, where the join
                        //     deletes the block a concurrently-indented node
                        //     was re-parented under.
                        // Neither may be emitted; fall through to the full
                        // reseed below, which reads the WHOLE current tree
                        // against sink truth. (Seed layout / `sentinel`
                        // non-`block:` parents are always satisfiable.)
                        let has_orphan = {
                            let batch_created: std::collections::HashSet<&str> = ops
                                .iter()
                                .filter(|(name, _)| name == "create")
                                .filter_map(|(_, e)| e.get("id").and_then(|v| v.as_string()))
                                .collect();
                            let batch_deleted: std::collections::HashSet<&str> = ops
                                .iter()
                                .filter(|(name, _)| name == "delete")
                                .filter_map(|(_, e)| e.get("id").and_then(|v| v.as_string()))
                                .collect();
                            ops.iter().any(|(name, e)| {
                                if name != "create" && name != "update" {
                                    return false;
                                }
                                match e.get("parent_id").and_then(|v| v.as_string()) {
                                    Some(pid) if pid.starts_with("block:") => {
                                        !batch_created.contains(pid)
                                            && (!live.contains_key(pid)
                                                || batch_deleted.contains(pid))
                                    }
                                    _ => false,
                                }
                            })
                        };
                        (
                            ops,
                            staging,
                            before_len,
                            after_len,
                            has_orphan,
                            !armed && deletes > 0,
                        )
                    };
                    // EMIT-AT-COMMIT. The `live` guard has dropped, so nothing
                    // is held across the publish. `staging` (not `changed`) is
                    // what goes out: the scoped block above already dropped
                    // every no-op through `blocks_differ`, and republishing
                    // those is the churn this model exists to remove.
                    //
                    // Published unconditionally, ahead of all three branches
                    // below — including the two that route to the full reseed
                    // instead of writing the sink. In CRDT mode Loro is the
                    // authority, so `staging` is already true; the reseed that
                    // follows re-publishes an atomic snapshot over it.
                    self.read_model.publish_delta(&staging);
                    if has_unarmed_delete {
                        // The unarmed delete gate lives on the full walk, which
                        // withholds the deletes of rows Loro never held and
                        // reports the pass complete anyway
                        // (`withheld_deletes_are_owed`). Routing here
                        // keeps ONE implementation of that rule instead of a
                        // second copy in the fast path.
                        full_reason = Some(FullReason::UnarmedDelete);
                    } else if has_orphan {
                        // Do not commit an FK-doomed partial batch. Force the
                        // base to be rebuilt from SINK TRUTH
                        // (`read_sql_snapshot`), not the in-memory `live` diff
                        // base: `live` may itself have drifted to hold the
                        // missing parent while `block_raw` does not, in which
                        // case a reseed diffed against `live` would re-omit the
                        // parent and FK-fail again. Clearing `seeded` makes the
                        // reseed below diff the full tree against the
                        // actual sink, so the parent's create is (re)emitted
                        // with its subtree. (The reseed reads sink truth
                        // unconditionally now, but clearing the flag keeps
                        // `seeded` honest — the in-memory `live` base is not
                        // trustworthy until the reseed re-establishes it.)
                        self.seeded.store(false, Ordering::SeqCst);
                        full_reason = Some(FullReason::Orphan);
                        tracing::warn!(
                            "[LoroProjection] incremental batch names a parent that will not \
                             exist at COMMIT (absent from this O(changed) batch, or deleted by \
                             it); reseeding from sink truth"
                        );
                    } else {
                        let snapshot_ms = t0.elapsed().as_millis();
                        let retire =
                            pass_retire(PassBase::Incremental, &self.live.lock().unwrap(), &ops);
                        let written = match self
                            .emit_ops(
                                ops,
                                retire,
                                &t0,
                                snapshot_ms,
                                after_len,
                                before_len,
                                "incremental",
                                "incremental",
                                [cover, layout_cover],
                            )
                            .await
                        {
                            Ok(()) => self.advance_watermarks(current, layout_current).await,
                            Err(e) => Err(e),
                        };
                        match written {
                            Ok(()) => {
                                let mut live = self.live.lock().unwrap();
                                for (id, v) in staging {
                                    match v {
                                        Some(nb) => {
                                            live.insert(id, nb);
                                        }
                                        None => {
                                            live.remove(&id);
                                        }
                                    }
                                }
                                return Ok(ProjectionPass::Converged);
                            }
                            Err(e) => {
                                // The sink or sidecar write failed. Leave
                                // `live`/`last_synced` untouched and force a
                                // full reseed next pass so the base is rebuilt
                                // from truth and the change retried — never
                                // silently dropped (Q9: reseed, not requeue).
                                // Record the cause so the next pass's full walk
                                // labels itself `sink_fail`, not `coldboot`.
                                self.seeded.store(false, Ordering::SeqCst);
                                *self.pending_reseed_reason.lock().unwrap() =
                                    Some(FullReason::SinkFail);
                                self.disclose_read_model_ahead_of_index(&e);
                                return Err(e);
                            }
                        }
                    }
                } else {
                    full_reason = Some(FullReason::Unsettled);
                    tracing::warn!(
                        "[LoroProjection] incremental pass unsettled; reseeding from full snapshot"
                    );
                }
            } else {
                // Not a bounded incremental batch: empty queue with a moved
                // frontier, or an oversized batch (cold org-scan / bulk
                // import).
                full_reason = Some(if facts == 0 {
                    FullReason::EmptyPendingMovedFrontier
                } else {
                    FullReason::Oversized
                });
            }
            // Not a bounded incremental batch (or unsettled) → drop through to
            // the full reseed path below, which reads current state (no
            // checkout).
        }

        // ── Full walk — cold-boot seed / reseed-on-unsettled / bootstrap ONLY
        // ── "after" = the full Loro authority snapshot. "before" = the ACTUAL
        // SQL sink state (read fresh), NOT the in-memory `live` base. This path
        // is the recovery/reseed path; it must reconcile the sink against Loro
        // from GROUND TRUTH. Diffing against `live` here was a latent
        // silent-drift trap: a reseed emits `diff(before, after)` but then sets
        // `live = after`, so if `live` ever diverged from `block_raw` (e.g.
        // `live` holding a parent whose sink row is absent), a `live`-based
        // reseed would re-emit the delta relative to the drifted base — never
        // re-creating the missing parent — while its descendants' creates
        // FK-reject at COMMIT, wedging the projector in a permanent
        // error/reseed storm (keystone forward-edge/BulkExternalAdd deferred-FK
        // RED). Reading the sink makes every reseed converge `block_raw` → Loro
        // and re-establishes `live == block_raw` on success. This path is not
        // steady-state (cold boot / unsettled / orphan / oversized bootstrap),
        // so the extra sink read is not on the hot path.
        let (mut share_rows, (mut after, mut after_settled, current, cover)) =
            collab.with_read(|doc| {
                Ok((
                    registered_share_rows(doc, self.shared_trees.as_deref())?,
                    self.read_full(
                        &collab,
                        &self.pending,
                        &self.commit_spans[0],
                        &self.tid_index[0],
                        CommitSource::LoroGlobal,
                    )?,
                ))
            })?;
        let (layout_after, layout_settled, layout_current, layout_cover) = self.read_full(
            &layout,
            &self.layout_pending,
            &self.commit_spans[1],
            &self.tid_index[1],
            CommitSource::LoroLayout,
        )?;
        after_settled &= layout_settled;
        for (id, snap) in layout_after {
            // The two docs partition the block set. An id in both is an
            // ambiguity no projection rule can resolve — it would make the SQL
            // row's content depend on map iteration order.
            if let Some(existing) = after.insert(id.clone(), snap) {
                return Err(anyhow::anyhow!(
                    "block {id} is live in BOTH the global and the layout Loro doc (global parent \
                     {}); the two documents must partition the block set — refusing to project an \
                     ambiguous row",
                    existing.block.parent_id
                ));
            }
        }
        let after = after;
        // A share's rows are written by that share's projection from its own
        // doc, which this walk never reads; diffing them here would delete
        // them. Which rows those are comes from the shares loaded right now,
        // never from a row's `shared-tree-id` property, which any file can
        // carry. Read with the walk, because a share that ends after it leaves
        // its lines to the next pass, and again AFTER the SQL snapshot: a share
        // is registered and its doc written before its projection writes a row.
        let sql_rows = self.read_sql_snapshot().await?;
        #[cfg(test)]
        crate::iroh_advertiser::holds::at_share_lookup(&collab);
        share_rows.extend(
            collab.with_read(|doc| registered_share_rows(doc, self.shared_trees.as_deref()))?,
        );
        let before: Arc<HashMap<String, SnapshotBlock>> = Arc::new(
            sql_rows
                .into_iter()
                .filter(|(id, _)| !share_rows.contains(id))
                .collect(),
        );
        let snapshot_ms = t0.elapsed().as_millis();

        let mut ops = diff_snapshots_to_ops(&before, &after);
        let retire = pass_retire(
            PassBase::Full { before: &before },
            &self.live.lock().unwrap(),
            &ops,
        );

        // Delete-pass gate. An unsettled snapshot withholds every delete: a
        // live node was transiently meta-incomplete, so a still-live block
        // looks deleted. An unarmed projection deletes only the rows of blocks
        // Loro tombstoned; the sink's other rows are seed-layout rows Loro
        // never held. Creates / updates always flow.
        let mut ungrounded = 0usize;
        if (!armed || !after_settled) && ops.iter().any(|(name, _)| name == "delete") {
            let deletable = if after_settled {
                let mut ids = collab.with_read(tombstoned_block_ids)?;
                ids.extend(layout.with_read(tombstoned_block_ids)?);
                ids
            } else {
                std::collections::HashSet::new()
            };
            let n = ops.len();
            ops.retain(|(name, params)| {
                name != "delete" || deletable.contains(delete_target(params))
            });
            let withheld = n - ops.len();
            if withheld > 0 {
                if withheld_deletes_are_owed(armed) {
                    ungrounded += withheld;
                }
                tracing::warn!(
                    "[LoroProjection] withholding {} delete(s) (armed={}, snapshot_settled={})",
                    withheld,
                    armed,
                    after_settled,
                );
            }
        }
        // Orphan-create gate (UNCONDITIONAL, TRANSITIVE). A create whose parent
        // `block_raw` row will not exist at COMMIT trips the deferred
        // `parent_id` self-FK and rolls the whole batch back — losing every
        // co-batched row. The parent is missing at COMMIT when it is neither in
        // the sink base (`before`) nor emitted by this batch. Two ways this
        // arises:
        //   * a torn (unsettled) walk withheld the parent from `after`; or
        //   * a settled walk legitimately projects a child whose parent was
        //     dropped from the sink base earlier and is not in this snapshot
        //     (the incremental fast path funnels such a case here on purpose).
        // Crucially the check is TRANSITIVE: withholding an orphan parent must
        // also withhold its descendants, or a grandchild whose parent is
        // present in `after` (but itself withheld) FK-fails.
        // `retain_grounded_creates` grounds each create in the sink + the
        // closure of grounded creates.
        {
            let withheld = retain_grounded_creates(&mut ops, &before);
            if withheld > 0 {
                ungrounded += withheld;
                tracing::warn!(
                    "[LoroProjection] withholding {} ungrounded orphan create(s) whose parent_id \
                     chain does not reach the sink base (snapshot_settled={})",
                    withheld,
                    after_settled,
                );
            }
        }
        // The same gate for UPDATEs. An update that re-parents a block onto a
        // row that will not exist at COMMIT trips the identical deferred FK —
        // and a torn merge produces exactly that: the cross-peer indent+join
        // shape re-parents onto the block the join deleted. Grounding creates
        // alone left this half open, so one such update rolled the whole batch
        // back.
        {
            let withheld = retain_grounded_parent_updates(&mut ops, &before);
            if withheld > 0 {
                ungrounded += withheld;
                tracing::warn!(
                    "[LoroProjection] withholding {} update(s) re-parenting onto a block absent \
                     from the sink base and from this batch (snapshot_settled={})",
                    withheld,
                    after_settled,
                );
            }
        }

        let before_len = before.len();
        let after_len = after.len();

        // Every path that reaches here set `full_reason`; `None` = logic error.
        let full_reason = full_reason
            .expect("full reseed walk reached without a reason set")
            .as_str();

        // Apply to the sink FIRST; commit the new base state only AFTER the
        // write succeeds, so a failed apply (batch rollback) never advances
        // `live` / `last_synced` ahead of the sink (silent drift). On failure
        // the pass returns `Err` with the base untouched and retries next wake.
        let written = match self
            .emit_ops(
                ops,
                retire,
                &t0,
                snapshot_ms,
                after_len,
                before_len,
                "full",
                full_reason,
                [cover, layout_cover],
            )
            .await
        {
            Ok(()) if ungrounded == 0 => self.advance_watermarks(current, layout_current).await,
            other => other,
        };
        if let Err(e) = written {
            // Symmetric with the incremental path's Err arm: record `sink_fail`
            // so a retry pass (which sees only `seeded == false`) is labeled by
            // its true cause — a failed sink or sidecar write — not `coldboot`.
            self.seeded.store(false, Ordering::SeqCst);
            *self.pending_reseed_reason.lock().unwrap() = Some(FullReason::SinkFail);
            self.disclose_read_model_ahead_of_index(&e);
            return Err(e);
        }

        // Seed / refresh the incremental state — only on a settled snapshot
        // that reached the sink WHOLE — so the next pass can take the fast path
        // (and so a later reseed diffs against `live`). Seeding `live = after`
        // after withholding ops would record the withheld change as already
        // projected: the next incremental pass would see no difference and the
        // sink would keep the stale parent forever. Leaving `live` alone keeps
        // the next pass on the full walk against sink truth, which is where the
        // withheld op gets re-emitted.
        // Unseeded, the next pass cannot take the idle return, which would
        // feed this walk's commits without their rows in the read model.
        if ungrounded > 0 {
            self.seeded.store(false, Ordering::SeqCst);
            *self.pending_reseed_reason.lock().unwrap() = Some(FullReason::Orphan);
        } else if !after_settled {
            self.seeded.store(false, Ordering::SeqCst);
            *self.pending_reseed_reason.lock().unwrap() = Some(FullReason::Unsettled);
        }
        if may_seed_live(after_settled, ungrounded) {
            // ATOMIC RE-SNAPSHOT. A reseed replaces the whole set, so the read
            // model gets it in ONE generation. Delivered as retractions
            // followed by assertions it would take every downstream group
            // through empty, blanking the surface mid-reseed (Reactivity.md
            // corollary 3).
            self.read_model.publish_snapshot(&after);
            *self.live.lock().unwrap() = after;
            self.seeded.store(true, Ordering::SeqCst);
        }

        // A pass that withheld FK-ungrounded ops did NOT converge the sink: the
        // dropped change is still owed to SQL and only another pass — against a
        // base that grounds it — can pay it. Saying so lets the run loop
        // re-drive instead of treating a partial projection as finished.
        Ok(pass_outcome(ungrounded, after_settled))
    }

    /// Takes `doc`'s queued facts, its frontier, the clock's high water and
    /// the rows the facts name, all under ONE read guard of the doc: no
    /// commit of the doc runs meanwhile, so the rows are exactly the doc after
    /// its commits stamped up to that high water. A settled read is fed to the
    /// engine at that cover; an unsettled one leaves its stamps to the full
    /// walk. Returns the number of facts taken, the changed rows, whether the
    /// read is settled, and the frontier the rows are at.
    /// The entity leg: lands every pending typed entity's current row in the
    /// sink. A failed pass keeps the entities pending for the next one. A type
    /// that another device declared has no table until the next start, which
    /// then writes its rows. A row that cannot be read or that the database
    /// refuses is left out, too: it must not stop the pass.
    async fn project_entities(&self, collab: &LoroDocument) -> Result<()> {
        let changed = std::mem::take(&mut *self.entity_pending.lock().unwrap());
        if changed.is_empty() {
            return Ok(());
        }
        let projected = match self.project_entity_rows(collab, &changed, Read::Rows).await {
            Ok(left_out) if left_out.is_empty() => Ok(()),
            Ok(left_out) => {
                tracing::warn!(
                    "[LoroProjection] rows of another device are stored and not shown, and the \
                     next start tries again: {left_out:?}"
                );
                Ok(())
            }
            Err(e) => Err(e),
        };
        if projected.is_err() {
            self.entity_pending.lock().unwrap().extend(changed);
        }
        projected
    }

    /// Writes every row of `entity` that the Global doc holds into its table,
    /// which is new.
    pub async fn rebuild_typed_rows(&self, entity: &holon_api::EntityName) -> Result<RebuiltRows> {
        let _guard = self.lock_passes().await;
        let (collab, _) = self.docs().await?;
        let root = crate::loro_entity_operations::entity_root_name(entity);
        let mut of_the_type =
            collab.with_read(|doc| Ok(crate::loro_entity_operations::held_entities(doc)))?;
        of_the_type.retain(|(of, _)| *of == root);
        let left_out = if of_the_type.is_empty() {
            Vec::new()
        } else {
            self.project_entity_rows(&collab, &of_the_type, Read::Tables(&[]))
                .await?
        };
        let held = (of_the_type.into_iter())
            .map(|(_, key)| format!("{}:{key}", entity.as_str()))
            .collect();
        Ok(RebuiltRows { held, left_out })
    }

    fn typed_rows_owed_path(&self) -> PathBuf {
        self.sidecar_path.with_file_name(TYPED_ROWS_OWED)
    }

    /// What the join did, when the database owes the typed rows of the Global
    /// doc. The tables of its `replaced_types` have this device's older
    /// definition until [`Self::replaced_tables_are_gone`].
    pub fn typed_rows_owed(&self) -> Result<Option<TypedReimport>> {
        let path = self.typed_rows_owed_path();
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        serde_json::from_slice(&bytes)
            .map(Some)
            .with_context(|| format!("{} does not say what a join did", path.display()))
    }

    /// The rows stay owed. A start that dies from here on finds the new tables
    /// at the next one, which must not take them for the old ones.
    pub fn replaced_tables_are_gone(&self) -> Result<()> {
        write_sidecar(
            &self.typed_rows_owed_path(),
            &serde_json::to_vec(&TypedReimport::default())?,
        )
    }

    /// Writes every typed row of the Global doc into the database, which can be
    /// new, or older than the document. A document that is loaded raises no
    /// event, so no pass names its rows. The document holds the rows of
    /// `types`, so a row that only a table of these has is in the notice.
    pub async fn fill_typed_rows(&self, types: &[holon_api::EntityName]) -> Result<()> {
        let _guard = self.lock_passes().await;
        let (collab, _) = self.docs().await?;
        let held = collab.with_read(|doc| Ok(crate::loro_entity_operations::held_entities(doc)))?;
        let left_out = self
            .project_entity_rows(&collab, &held, Read::Tables(types))
            .await?;
        anyhow::ensure!(
            left_out.is_empty(),
            "stored rows that the database does not show: {}",
            left_out.join("; ")
        );
        let path = self.typed_rows_owed_path();
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("removing {}", path.display()))
            }
            _ => Ok(()),
        }
    }

    /// Keeps the notice about the rows that only the database has: `known` are
    /// ids of the Global doc, `unnamed` are ids that a table has beside them.
    fn notice_only_in_database(&self, known: &HashSet<String>, unnamed: Vec<String>) {
        let mut only = self.only_in_database.lock().unwrap();
        let before = only.clone();
        only.extend(unnamed);
        only.retain(|id| !known.contains(id));
        if *only == before {
            return;
        }
        let notice = holon_conditions::condition_bus::Condition {
            subject: holon_conditions::condition_bus::TYPED_ENTRIES_SUBJECT.to_string(),
            reason: holon_conditions::condition_bus::ConditionKind::EntriesOnlyInDatabase {
                ids: only.iter().cloned().collect(),
            },
        };
        if only.is_empty() {
            self.degraded.clear(&notice.condition_key());
        } else {
            self.degraded.emit(notice);
        }
    }

    /// Lands the rows of `changed`; returns why the others are left out.
    async fn project_entity_rows(
        &self,
        collab: &LoroDocument,
        changed: &std::collections::BTreeSet<(String, String)>,
        read: Read<'_>,
    ) -> Result<Vec<String>> {
        let sink = self.entity_sink.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "[LoroProjection] the Global doc holds typed entities {changed:?}, but this \
                 projection has no typed-entity sink"
            )
        })?;
        let (mut rows, mut left_out) = collab.with_read(|doc| {
            Ok(crate::loro_entity_operations::read_changed_rows(
                doc, changed,
            ))
        })?;
        // The rows are read, so the save holds them: the database never shows a
        // change that a killed process has not left on disk.
        self.doc_store
            .read()
            .await
            .save_all()
            .await
            .context("save the Loro document before the database shows its typed rows")?;
        #[cfg(feature = "crash-injection")]
        if holon_filesystem::crash_injection::fires("typed_rows_saved") {
            std::process::abort();
        }
        if let Read::Tables(types) = read {
            for entity in types {
                rows.entry(entity.clone()).or_default();
            }
        }
        let (mut failed, mut only_in_database) = (Vec::new(), Vec::new());
        for (entity, rows) in rows {
            #[cfg(feature = "crash-injection")]
            let writes = !rows.is_empty();
            if !sink.has_table(&entity).await? {
                left_out.push(format!("the type '{entity}' has no table in this session"));
                continue;
            }
            let filled = match read {
                Read::Rows => (sink.project(&entity, rows).await).map(|refused| Filled {
                    refused,
                    unnamed: Vec::new(),
                }),
                Read::Tables(_) => sink.fill(&entity, rows).await,
            };
            match filled {
                Ok(Filled { refused, unnamed }) => {
                    left_out.extend(
                        (refused.iter()).map(|id| format!("the database refuses the row '{id}'")),
                    );
                    // A peer can store an entry of a type that an integration
                    // writes; the other rows of that table are no loss.
                    if let Read::Tables(types) = read
                        && types.contains(&entity)
                    {
                        only_in_database.extend(unnamed);
                    }
                }
                Err(e) => failed.push(format!("typed entity '{entity}': {e:#}")),
            }
            #[cfg(feature = "crash-injection")]
            if writes {
                if holon_filesystem::crash_injection::fires("typed_rows_written") {
                    std::process::abort();
                }
                holon_filesystem::crash_injection::place();
            }
        }
        let known = (changed.iter())
            .map(|(root, key)| {
                let entity = root.strip_prefix(crate::loro_entity_operations::ENTITY_ROOT_PREFIX);
                format!("{}:{key}", entity.expect("a type root"))
            })
            .collect();
        self.notice_only_in_database(&known, only_in_database);
        anyhow::ensure!(
            failed.is_empty(),
            "[LoroProjection] projecting {}",
            failed.join("; ")
        );
        Ok(left_out)
    }

    fn read_incremental(
        &self,
        doc: &LoroDocument,
        queue: &StdMutex<Vec<crate::loro_backend::PendingChange>>,
        spans: &StdMutex<Vec<tracing::Span>>,
        tid_index: &StdMutex<HashMap<loro::TreeID, String>>,
        source: CommitSource,
    ) -> Result<IncrementalRead> {
        let mut unreadable = Vec::new();
        let (facts, frontier, read_cover, cover, (changed, settled)) = doc.with_read(|doc| {
            let facts = std::mem::take(&mut *queue.lock().unwrap());
            self.pass_spans
                .lock()
                .unwrap()
                .append(&mut spans.lock().unwrap());
            let frontier = doc.oplog_frontiers();
            let read_cover = read_cover(doc);
            let cover = self.commit_clock.high_water();
            #[cfg(any(test, feature = "test-helpers"))]
            if let Some(seam) = self.read_seam.lock().unwrap().clone() {
                seam(source);
            }
            let mut tid_index = tid_index.lock().unwrap();
            let read = crate::loro_backend::incremental_block_changes_noting(
                doc,
                &facts,
                &mut tid_index,
                &mut unreadable,
            )?;
            Ok((facts.len(), frontier, read_cover, cover, read))
        })?;
        self.disclose_unreadable(changed.keys(), unreadable);
        if settled {
            let delta = changed
                .iter()
                .map(|(id, row)| {
                    let id = holon_api::EntityUri::parse(id)
                        .with_context(|| format!("{source:?} block id {id:?} is not a URI"))?;
                    Ok((id, row.clone()))
                })
                .collect::<Result<Vec<_>>>()?;
            self.views_engine.feed(source, cover, delta);
        }
        Ok((facts, changed, settled, frontier, read_cover))
    }

    /// The full-walk counterpart of [`Self::read_incremental`]: the doc's
    /// whole block set, under the same guard as its node index, its frontier
    /// and its cover. The taken facts are covered by the snapshot.
    fn read_full(
        &self,
        doc: &LoroDocument,
        queue: &StdMutex<Vec<crate::loro_backend::PendingChange>>,
        spans: &StdMutex<Vec<tracing::Span>>,
        tid_index: &StdMutex<HashMap<loro::TreeID, String>>,
        source: CommitSource,
    ) -> Result<(HashMap<String, SnapshotBlock>, bool, Frontiers, ReadCover)> {
        let mut unreadable = Vec::new();
        let (frontier, read_cover, cover, (blocks, settled)) = doc.with_read(|doc| {
            queue.lock().unwrap().clear();
            self.pass_spans
                .lock()
                .unwrap()
                .append(&mut spans.lock().unwrap());
            *tid_index.lock().unwrap() = crate::loro_backend::build_tid_index(doc);
            Ok((
                doc.oplog_frontiers(),
                read_cover(doc),
                self.commit_clock.high_water(),
                crate::loro_backend::snapshot_blocks_from_doc_noting(doc, &mut unreadable),
            ))
        })?;
        self.disclose_unreadable(blocks.keys(), unreadable);
        if settled {
            self.views_engine
                .replace(source, cover, blocks.values().cloned().collect());
        }
        Ok((blocks, settled, frontier, read_cover))
    }

    fn disclose_unreadable<'a>(
        &self,
        read: impl Iterator<Item = &'a String>,
        unreadable: Vec<crate::loro_backend::UnreadableField>,
    ) {
        let read: HashSet<&String> = read.collect();
        disclose_unreadable_fields(
            &self.degraded,
            &mut self.unreadable_raised.lock().unwrap(),
            |block_id| read.contains(&block_id.to_string()),
            unreadable,
        );
    }

    /// A failed sink write leaves the SQL index behind the Loro authority.
    /// Loro is the authority, so the correction is to disclose and repair,
    /// never to roll the UI back to a stale index.
    ///
    /// One definition, called from both legs that can fail — and the sentence
    /// says only what is true of both. On the incremental leg the delta is
    /// already published, so the outline is ahead; on a cold-boot full walk
    /// `publish_snapshot` runs only after a successful write (`:1358`), so
    /// nothing was published and the outline may be empty. "The UI has
    /// already shown it" was false in the second case, and so was "the
    /// outline already reflects it".
    fn disclose_read_model_ahead_of_index(&self, e: &anyhow::Error) {
        self.degraded.emit(holon_conditions::condition_bus::Condition {
            subject: GLOBAL_PROJECTION_SUBJECT.to_string(),
            reason: holon_conditions::condition_bus::ConditionKind::SqlProjectionFailed(format!(
                "the search index rejected a batch, so index-backed views (search, queries) \
                 may lag the outline until the next reseed repairs them: {e}"
            )),
        });
    }

    /// Apply the diff ops through the consolidator. Shared by the incremental
    /// fast path and the full reseed path.
    // This is an internal batch-emission helper called from exactly two
    // orchestration sites in this file with the diagnostic fields
    // (t0/snapshot_ms/after_len/before_len/mode/reason) already at hand
    // there; a params struct would just move the same positional list one
    // level out without reducing call-site complexity.
    #[allow(clippy::too_many_arguments)]
    async fn emit_ops(
        &self,
        ops: Vec<(String, holon_api::StorageEntity)>,
        retire: PassRetire,
        t0: &std::time::Instant,
        snapshot_ms: u128,
        after_len: usize,
        before_len: usize,
        mode: &str,
        reason: &str,
        covers: [ReadCover; 2],
    ) -> Result<()> {
        let mut claim = holon_api::latency_e2e::projection_covers(|op| {
            covers.iter().any(|(doc, vv)| {
                *doc == op.doc && vv.includes_id(loro::ID::new(op.peer, op.counter))
            })
        });
        // A commit read by an earlier pass that failed is billed to this one,
        // which projects it again.
        let committed = std::mem::take(&mut *self.pass_spans.lock().unwrap());
        let parents: Vec<&tracing::Span> =
            claim.spans().iter().chain(committed.iter().rev()).collect();
        let pass = match parents.split_first() {
            Some((newest, older)) => {
                let pass = tracing::info_span!(parent: *newest, "loro.projection_pass", mode);
                for span in older {
                    pass.follows_from(*span);
                }
                pass
            }
            None => tracing::info_span!("loro.projection_pass", mode),
        };
        claim.link(&pass, &committed);
        // The pass span holds its parent; the commit spans must not hold
        // their roots past the pass.
        drop(committed);
        self.apply_ops(ops, t0, snapshot_ms, after_len, before_len, mode, reason)
            .instrument(pass)
            .await?;
        claim.wrote(|id| retire.reason(id));
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_ops(
        &self,
        ops: Vec<(String, holon_api::StorageEntity)>,
        t0: &std::time::Instant,
        snapshot_ms: u128,
        after_len: usize,
        before_len: usize,
        mode: &str,
        reason: &str,
    ) -> Result<()> {
        // Every pass read the tree before this point, so the saved state
        // holds at least what the sink and the sidecar are about to reflect.
        self.doc_store
            .read()
            .await
            .save_all()
            .await
            .context("save the Loro document before the SQL sink reflects it")?;

        // FK-safe create ordering — the single write chokepoint's guarantee.
        // The `block_raw.parent_id` self-FK is DEFERRABLE INITIALLY DEFERRED,
        // but the Turso fork only *decrements* the deferred-FK counter on a
        // parent-key UPDATE probe, never on a plain parent-row INSERT (see the
        // fork's translate/fkeys.rs — both `emit_parent_key_change_probes`
        // callers are UPDATE-path). So inserting a child row before its
        // parent's INSERT increments the counter with no matching decrement,
        // and the batch's COMMIT trips `deferred foreign key constraint failed
        // on commit` even though the final row set is FK-consistent. The full
        // reseed path already topo-sorts its creates (`diff_snapshots_to_ops`);
        // the incremental fast path emitted `changed` in arbitrary HashMap
        // order — the residual keystone deferred-FK RED. Ordering every batch
        // parent-before-child here makes both paths safe regardless of how the
        // op vec was built.
        let ops = fk_order_creates_parent_first(ops);
        if ops.is_empty() {
            // A pass that emits nothing still WALKED — a full walk read both
            // documents and the sink before finding no difference (or after
            // withholding every op it found). `full_passes` counts walks, not
            // ops, so skipping the record here would hide the exact regime the
            // cold-boot walk budget exists to catch: the unarmed-delete route
            // and a settled reseed both land on zero ops routinely.
            projection_stats::record(
                0,
                snapshot_ms,
                t0.elapsed().as_millis() as u64,
                mode == "full",
            );
        } else {
            let op_summary: Vec<String> = ops
                .iter()
                .map(|(op_name, params)| {
                    let id = params
                        .get("id")
                        .and_then(|v| v.as_string())
                        .unwrap_or("<no-id>");
                    format!("{}:{}", op_name, id)
                })
                .collect();
            tracing::trace!(
                "[LoroSyncController OUTBOUND] mode={} after={} before={} ops={} \
                 aggregate_ids={:?}",
                mode,
                after_len,
                before_len,
                ops.len(),
                op_summary,
            );
            let op_count = op_summary.len();

            let base_ref = {
                let bytes = self.last_synced.lock().unwrap().encode();
                Some(
                    bytes
                        .iter()
                        .map(|b| format!("{:02x}", b))
                        .collect::<String>(),
                )
            };
            let provenance = holon_api::Provenance {
                command_id: None,
                base_ref,
            };
            // Recorded before the `?`: a pass that FAILED its sink write still
            // walked the doc and still cost the boot its snapshot time, and a
            // cadence measurement that silently omits failing passes would
            // understate exactly the boots that are going wrong.
            let applied = self.consolidator.apply(ops, provenance).await;
            projection_stats::record(
                op_count,
                snapshot_ms,
                t0.elapsed().as_millis() as u64,
                mode == "full",
            );
            applied?;
            tracing::debug!(
                "[LoroProjection] applied {} op(s) in {}ms (snapshot {}ms, after={} before={}) \
                 [{}]",
                op_count,
                t0.elapsed().as_millis(),
                snapshot_ms,
                after_len,
                before_len,
                mode,
            );
            tracing::info!(
                target: "holon_latency",
                stage = "projection",
                ops = op_count,
                blocks = after_len,
                snapshot_ms = snapshot_ms as u64,
                ms = t0.elapsed().as_millis() as u64,
                mode = mode,
                reason = reason,
                "holon_latency",
            );
        }

        Ok(())
    }

    /// Record that the sink reflects both documents up to these heads. Only a
    /// pass that wrote its rows and owes nothing may call this: the watermarks
    /// are what [`Self::is_settled_at`] reads. A failed sidecar write leaves
    /// both watermarks where they were.
    async fn advance_watermarks(&self, global: Frontiers, layout: Frontiers) -> Result<()> {
        self.persist_sidecar(&global).await?;
        *self.last_synced.lock().unwrap() = global;
        *self.layout_last_synced.lock().unwrap() = layout;
        Ok(())
    }

    /// Both projected documents: the replicated global tree and the
    /// device-local layout tree. Their union is what SQL mirrors.
    async fn docs(&self) -> Result<(Arc<LoroDocument>, Arc<LoroDocument>)> {
        let store = self.doc_store.read().await;
        let global = store
            .get_doc(DocScope::Global)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to get global doc: {}", e))?;
        let layout = store
            .get_doc(DocScope::Layout)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to get layout doc: {}", e))?;
        Ok((global, layout))
    }

    /// Read the sink's current block state (the diff "before") via the injected
    /// [`SinkReader`].
    async fn read_sql_snapshot(&self) -> Result<HashMap<String, SnapshotBlock>> {
        self.sink_reader.read_blocks().await
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    async fn persist_sidecar(&self, global: &Frontiers) -> Result<()> {
        write_sidecar(&self.sidecar_path, &global.encode())
    }

    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    async fn persist_sidecar(&self, _: &Frontiers) -> Result<()> {
        // wasm32 demo is in-memory; no sidecar persistence.
        Ok(())
    }
}

#[async_trait::async_trait]
impl holon_core::DownstreamProjection for LoroProjection {
    async fn flush(&self) -> holon_core::traits::Result<ProjectionPass> {
        self.project()
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { format!("{e:#}").into() })
    }

    async fn hold_passes(&self) -> holon_core::PassHold<'_> {
        // Cleared under the lock: a running pass sets it again at its end.
        let passes = self.lock_passes().await;
        self.seeded.store(false, Ordering::SeqCst);
        *self.pending_reseed_reason.lock().unwrap() = Some(FullReason::RowsTakenOver);
        Box::new(passes)
    }

    fn disclose_degraded(&self, why: String) {
        raise_projection_degraded(&self.degraded, why);
    }

    /// The synced watermark is advanced only after the snapshot is saved, so a
    /// loaded global doc missing any of its ids was reloaded from a snapshot
    /// that lost writes SQL already holds. Without a watermark, any sink row
    /// may be such a write.
    async fn consolidator_behind_sink(&self) -> holon_core::traits::Result<bool> {
        if self.sidecar_absent_at_boot {
            let sink = self.read_sql_snapshot().await.map_err(
                |e| -> Box<dyn std::error::Error + Send + Sync> { format!("{e:#}").into() },
            )?;
            return Ok(!sink.is_empty());
        }
        let (collab, _) = self
            .docs()
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { format!("{e:#}").into() })?;
        let loaded = collab
            .with_read(|doc| Ok(doc.oplog_vv()))
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { format!("{e:#}").into() })?;
        let synced = self.last_synced.lock().unwrap().clone();
        Ok(synced.iter().any(|id| !loaded.includes_id(id)))
    }
}

// -- Sidecar helpers -------------------------------------------------------

/// Replaces the sidecar atomically: an undecodable sidecar fails the boot, so a
/// crash mid-write must leave the previous one in place.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) fn write_sidecar(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;

    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("sidecar path {} has no parent", path.display()))?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("create sidecar parent dir {}", parent.display()))?;
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let tmp = path.with_extension(format!(
        "sync.{}-{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = std::fs::File::create(&tmp)
        .with_context(|| format!("create temp sidecar {}", tmp.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("write temp sidecar {}", tmp.display()))?;
    file.sync_all()
        .with_context(|| format!("fsync temp sidecar {}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .with_context(|| format!("rename {} onto {}", tmp.display(), path.display()))?;
    std::fs::File::open(parent)
        .and_then(|dir| dir.sync_all())
        .with_context(|| format!("fsync sidecar dir {}", parent.display()))?;
    Ok(())
}

/// `None` when no sidecar exists.
pub(crate) fn load_sidecar_blocking(path: &std::path::Path) -> Result<Option<Frontiers>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            info!(
                "[LoroSyncController] No sidecar at {} — starting with empty watermark",
                path.display()
            );
            return Ok(None);
        }
        Err(e) => {
            return Err(anyhow::anyhow!(
                "reading the sync watermark sidecar {}: {e}",
                path.display()
            ));
        }
    };
    let frontiers = Frontiers::decode(&bytes).map_err(|e| {
        anyhow::anyhow!(
            "the sync watermark sidecar {} ({} bytes) does not decode: {e}",
            path.display(),
            bytes.len()
        )
    })?;
    info!(
        "[LoroSyncController] Loaded sidecar from {} ({} bytes)",
        path.display(),
        bytes.len()
    );
    Ok(Some(frontiers))
}

pub(crate) fn is_empty_frontiers(f: &Frontiers) -> bool {
    f == &Frontiers::default()
}

// -- Block snapshot diff → command-bus ops ---------------------------------

pub(crate) fn diff_snapshots_to_ops(
    before: &HashMap<String, SnapshotBlock>,
    after: &HashMap<String, SnapshotBlock>,
) -> Vec<(String, holon_api::StorageEntity)> {
    let mut ops: Vec<(String, holon_api::StorageEntity)> = Vec::new();

    // Creates (in "after" but not in "before").
    // Emit in an order where parents come before children: walk "after" in
    // topological order by following parent_id chains. Blocks whose parent
    // is not in "after" go first (they're the roots).
    let creates: Vec<&SnapshotBlock> = after
        .values()
        .filter(|s| !before.contains_key(s.block.id.as_str()))
        .collect();
    let ordered_creates = topological_sort_creates(creates, after);
    for snap in ordered_creates {
        tracing::trace!(
            "[LORO_DIFF_TRACE] CREATE id={} content={:?}",
            snap.block.id,
            snap.block.content
        );
        ops.push(("create".to_string(), block_to_params(snap)));
    }

    // Updates (in both, but differ).
    //
    // Build a delta params map containing only fields that actually changed
    // between old and new. This prevents the outbound from overwriting SQL
    // fields that didn't change in Loro — if content didn't change, it
    // simply won't be in the SET clause.
    //
    // Phase 2 authority flip: ALL `_expected_*` watermark gating is gone.
    // `SqlBlockOperations::set_field` routes block field writes through
    // `BlockCellRegistry::write_field` (Loro), and the outbound projector
    // is the only path that writes block columns to SQL. With one writer
    // per field there's no concurrent direct SQL dispatch to regress
    // against, so the compare-and-set guards are dead weight. The diff
    // guard at the end of `prepare_update` (`AND (col1 IS NOT val1 OR
    // …)`) still keeps no-op UPDATEs from firing spurious CDC.
    for (id, new_block) in after {
        if let Some(old_block) = before.get(id)
            && blocks_differ(old_block, new_block)
        {
            let params = block_diff_params(old_block, new_block);
            tracing::trace!(
                "[LORO_DIFF_TRACE] UPDATE id={} content_before={:?} content_after={:?}",
                id,
                old_block.block.content,
                new_block.block.content
            );
            ops.push(("update".to_string(), params));
        }
    }

    // Deletes (in "before" but not in "after"). Delete leaves first so
    // parent pointers stay consistent during the batch.
    let deletes: Vec<&SnapshotBlock> = before
        .values()
        .filter(|s| !after.contains_key(s.block.id.as_str()))
        .collect();
    let ordered_deletes = topological_sort_deletes(deletes, before);
    for snap in ordered_deletes {
        let mut params = HashMap::new();
        params.insert("id".into(), Value::String(snap.block.id.to_string()));
        ops.push(("delete".to_string(), params));
    }

    ops
}

/// Topologically sort creates so parents precede children.
fn topological_sort_creates<'a>(
    creates: Vec<&'a SnapshotBlock>,
    all: &'a HashMap<String, SnapshotBlock>,
) -> Vec<&'a SnapshotBlock> {
    let create_ids: std::collections::HashSet<String> =
        creates.iter().map(|s| s.block.id.to_string()).collect();
    let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut result: Vec<&SnapshotBlock> = Vec::new();

    fn visit<'a>(
        snap: &'a SnapshotBlock,
        all: &'a HashMap<String, SnapshotBlock>,
        create_ids: &std::collections::HashSet<String>,
        visited: &mut std::collections::HashSet<String>,
        result: &mut Vec<&'a SnapshotBlock>,
    ) {
        let id = snap.block.id.to_string();
        if visited.contains(&id) {
            return;
        }
        visited.insert(id);
        // FK dependencies that must exist as `block_raw` rows before this
        // block's create (row + junction writes) lands in the same batch:
        // the parent (`block_raw.parent_id`) AND every block-referencing edge
        // target (`block_requires.required_id`, `advice_suppressed.lesson_id`).
        // Ordering by parent alone loses BOTH blocks of a requires pair when
        // HashMap iteration puts the dependent first: the junction insert
        // FK-rejects and the whole batch transaction rolls back.
        let deps = std::iter::once(snap.block.parent_id.as_str())
            .chain(snap.block.requires.iter().map(|r| r.as_str()))
            .chain(snap.block.advice_suppressed.iter().map(|a| a.as_str()));
        for dep in deps {
            if create_ids.contains(dep)
                && let Some(dep_snap) = all.get(dep)
            {
                visit(dep_snap, all, create_ids, visited, result);
            }
        }
        result.push(snap);
    }

    for snap in &creates {
        visit(snap, all, &create_ids, &mut visited, &mut result);
    }
    result
}

/// Reorder a batch so every `create` precedes any co-batched `create` of one of
/// its `block_raw.parent_id` ancestors (parent-before-child), keeping all
/// non-create ops in their original relative order after the creates.
///
/// Why this is load-bearing: the `parent_id` self-FK is DEFERRABLE INITIALLY
/// DEFERRED, so a child inserted before its parent is legal *by SQL semantics*
/// — the check defers to COMMIT. But the Turso fork only decrements the
/// deferred-FK violation counter on a parent-key UPDATE probe, never on a plain
/// parent-row INSERT, so a child-before-parent INSERT increments the counter
/// with no matching decrement and the COMMIT fails even though the final rows
/// are consistent. The full reseed path sidesteps this by topo-sorting its
/// creates (`topological_sort_creates`); the incremental fast path built ops in
/// `HashMap` order. Applying this at the `emit_ops` chokepoint makes EVERY
/// batch FK-safe, independent of the builder.
///
/// Only intra-batch parent edges are ordered — a parent already committed in
/// the sink is a valid FK target at any position. A malformed create (no `id`)
/// keeps its arrival position and is left for the sink to reject loudly.
fn fk_order_creates_parent_first(
    ops: Vec<(String, holon_api::StorageEntity)>,
) -> Vec<(String, holon_api::StorageEntity)> {
    let mut creates: Vec<(String, holon_api::StorageEntity)> = Vec::new();
    let mut tail: Vec<(String, holon_api::StorageEntity)> = Vec::new();
    for op in ops {
        if op.0 == "create" {
            creates.push(op);
        } else {
            tail.push(op);
        }
    }

    let mut idx_of: HashMap<String, usize> = HashMap::new();
    for (i, (_, e)) in creates.iter().enumerate() {
        if let Some(id) = e.get("id").and_then(|v| v.as_string()) {
            idx_of.insert(id.to_string(), i);
        }
    }

    fn visit(
        i: usize,
        creates: &[(String, holon_api::StorageEntity)],
        idx_of: &HashMap<String, usize>,
        visited: &mut [bool],
        order: &mut Vec<usize>,
    ) {
        if visited[i] {
            return;
        }
        visited[i] = true;
        if let Some(pid) = creates[i].1.get("parent_id").and_then(|v| v.as_string())
            && let Some(&pi) = idx_of.get(pid)
            && pi != i
        {
            visit(pi, creates, idx_of, visited, order);
        }
        order.push(i);
    }

    let n = creates.len();
    let mut visited = vec![false; n];
    let mut order: Vec<usize> = Vec::with_capacity(n);
    for i in 0..n {
        visit(i, &creates, &idx_of, &mut visited, &mut order);
    }

    let mut slots: Vec<Option<(String, holon_api::StorageEntity)>> =
        creates.into_iter().map(Some).collect();
    let mut result: Vec<(String, holon_api::StorageEntity)> = Vec::with_capacity(n + tail.len());
    for i in order {
        result.push(slots[i].take().expect("each create visited exactly once"));
    }
    result.extend(tail);
    result
}

/// Topologically sort deletes so children precede parents (leaves first).
fn topological_sort_deletes<'a>(
    deletes: Vec<&'a SnapshotBlock>,
    all: &'a HashMap<String, SnapshotBlock>,
) -> Vec<&'a SnapshotBlock> {
    let mut creates_order = topological_sort_creates(deletes.clone(), all);
    creates_order.reverse();
    creates_order
}

/// A wake is the projector's only input, so a pass that fails or comes back
/// incomplete must be re-driven here or not at all — and when the budget runs
/// out the stall has to become a banner, because a projection that stops is a
/// UI showing stale rows with no other symptom.
#[cfg(test)]
mod redrive_tests {
    use std::sync::atomic::AtomicUsize;

    use holon_conditions::condition_bus::ConditionBus;
    use holon_conditions::condition_bus::ConditionKind;

    use super::*;

    /// Runs `outcomes` in order, one per attempt; panics if driven past the end
    /// (which would mean the budget is unbounded).
    fn scripted(outcomes: Vec<Result<ProjectionPass>>) -> impl FnMut() -> ScriptedPass {
        let mut it = outcomes.into_iter();
        move || {
            ScriptedPass(Some(
                it.next().expect("re-drive exceeded its attempt budget"),
            ))
        }
    }

    struct ScriptedPass(Option<Result<ProjectionPass>>);

    impl std::future::Future for ScriptedPass {
        type Output = Result<ProjectionPass>;
        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Self::Output> {
            std::task::Poll::Ready(self.0.take().expect("polled after completion"))
        }
    }

    fn fail() -> Result<ProjectionPass> {
        Err(anyhow::anyhow!(
            "deferred foreign key constraint failed on commit"
        ))
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_failed_reconcile_is_re_driven_and_a_later_success_leaves_no_banner() {
        let bus = ConditionBus::new();
        let errors = AtomicUsize::new(0);
        drive_with_redrive(
            scripted(vec![fail(), fail(), Ok(ProjectionPass::Converged)]),
            &bus,
            &errors,
        )
        .await;
        assert_eq!(errors.load(Ordering::SeqCst), 2);
        assert!(
            bus.subscribe().current.is_empty(),
            "a reconcile that eventually converged must not leave a degraded banner"
        );
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_reconcile_that_never_converges_is_bounded_and_disclosed() {
        let bus = ConditionBus::new();
        let errors = AtomicUsize::new(0);
        drive_with_redrive(
            scripted((0..RECONCILE_MAX_ATTEMPTS).map(|_| fail()).collect()),
            &bus,
            &errors,
        )
        .await;
        assert_eq!(
            errors.load(Ordering::SeqCst),
            RECONCILE_MAX_ATTEMPTS,
            "the retry budget must be exactly {RECONCILE_MAX_ATTEMPTS} attempts"
        );
        let current = bus.subscribe().current;
        assert_eq!(current.len(), 1, "the stall must reach the degraded bus");
        assert_eq!(current[0].subject, GLOBAL_PROJECTION_SUBJECT);
        assert!(matches!(
            current[0].reason,
            ConditionKind::SqlProjectionFailed(ref why)
                if why.contains("deferred foreign key")
        ));
    }

    /// A pass that WITHHELD FK-ungrounded ops left the sink behind Loro. It
    /// returned `Ok`, so only the `Incomplete` outcome can distinguish it from
    /// a converged pass — if it did not, the projection would stall
    /// silently without a single error ever being raised.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn an_incomplete_pass_is_re_driven_and_disclosed_if_it_never_completes() {
        let bus = ConditionBus::new();
        let errors = AtomicUsize::new(0);
        drive_with_redrive(
            scripted(
                (0..RECONCILE_MAX_ATTEMPTS)
                    .map(|_| Ok(ProjectionPass::Incomplete { withheld: 3 }))
                    .collect(),
            ),
            &bus,
            &errors,
        )
        .await;
        assert_eq!(
            errors.load(Ordering::SeqCst),
            0,
            "a withheld op is not a sink error"
        );
        let current = bus.subscribe().current;
        assert_eq!(current.len(), 1);
        assert!(matches!(
            current[0].reason,
            ConditionKind::SqlProjectionFailed(ref why) if why.contains("3 op(s) withheld")
        ));
    }

    /// An unsettled pass wrote its rows but left the read model stale, and
    /// only a later pass over a settled snapshot refreshes it.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn an_unsettled_pass_is_re_driven_and_disclosed_if_it_never_settles() {
        let bus = ConditionBus::new();
        let errors = AtomicUsize::new(0);
        let mut passes = 0;
        let mut pass = scripted(
            (0..RECONCILE_MAX_ATTEMPTS)
                .map(|_| Ok(ProjectionPass::Unsettled))
                .collect(),
        );
        drive_with_redrive(
            || {
                passes += 1;
                pass()
            },
            &bus,
            &errors,
        )
        .await;
        assert_eq!(
            passes, RECONCILE_MAX_ATTEMPTS,
            "an unsettled pass is re-driven"
        );
        let current = bus.subscribe().current;
        assert_eq!(
            current.len(),
            1,
            "a projection that never settles is disclosed"
        );
        assert!(
            matches!(
                current[0].reason,
                ConditionKind::SqlProjectionFailed(ref why)
                    if why.contains("read model (what the UI reads) is stale")
                        && why.contains(ProjectionPass::UNSETTLED_REASON)
                        && !why.contains("behind Loro")
            ),
            "{:?}",
            current[0].reason
        );
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_converged_pass_clears_a_standing_banner() {
        let bus = ConditionBus::new();
        let errors = AtomicUsize::new(0);
        drive_with_redrive(
            scripted((0..RECONCILE_MAX_ATTEMPTS).map(|_| fail()).collect()),
            &bus,
            &errors,
        )
        .await;
        assert_eq!(bus.subscribe().current.len(), 1);

        drive_with_redrive(scripted(vec![Ok(ProjectionPass::Converged)]), &bus, &errors).await;
        assert!(
            bus.subscribe().current.is_empty(),
            "the next successful projection is this condition's all-clear"
        );
    }
}

/// The boot gate must never be able to park the projector forever: a wedged
/// org scan (gate never opened) and a torn-down session (every gate holder
/// dropped) both have to resolve into a DISCLOSED degraded start, because a
/// projector that never runs strands every Loro change short of the SQL sink.
#[cfg(test)]
mod sidecar_tests {
    use super::*;

    /// A reader racing the writer sees either the old sidecar or the new one,
    /// never a truncated or partial file.
    #[test]
    fn a_reader_never_observes_a_partial_sidecar() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(SIDECAR_FILENAME);
        let a = vec![0xAA_u8; 256 * 1024];
        let b = vec![0xBB_u8; 256 * 1024];
        write_sidecar(&path, &a).expect("initial sidecar");

        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = {
            let (path, done) = (path.clone(), done.clone());
            let (a, b) = (a.clone(), b.clone());
            std::thread::spawn(move || {
                let mut torn = Vec::new();
                let mut reads = 0_usize;
                while !done.load(Ordering::SeqCst) {
                    let seen = std::fs::read(&path).expect("the sidecar is always present");
                    reads += 1;
                    if seen != a && seen != b {
                        torn.push(seen.len());
                    }
                }
                (reads, torn)
            })
        };
        for i in 0..400 {
            write_sidecar(&path, if i % 2 == 0 { &b } else { &a }).expect("rewrite sidecar");
        }
        done.store(true, Ordering::SeqCst);
        let (reads, torn) = reader.join().expect("reader thread");
        assert!(reads > 0, "the reader never ran, so this proves nothing");
        assert!(
            torn.is_empty(),
            "{} of {reads} reads saw a partial sidecar (byte lengths {:?}, expected {})",
            torn.len(),
            &torn[..torn.len().min(10)],
            a.len()
        );
    }
}

#[cfg(test)]
mod boot_gate_tests {
    use super::*;

    /// Short stand-ins for the `Timings` boot-gate durations.
    const WARN: Duration = Duration::from_millis(20);
    const WATCHDOG: Duration = Duration::from_millis(200);
    /// A watchdog only a hang reaches, so a busy host cannot pick the outcome.
    const LIVENESS_WATCHDOG: Duration = Duration::from_secs(30);

    #[tokio::test]
    async fn opens_immediately_when_the_scan_is_already_done() {
        let gate = holon_core::SyncGate::opened();
        let out = wait_for_boot_gate(gate.watcher(), WARN, WATCHDOG).await;
        assert_eq!(out, BootGateOutcome::Opened);
    }

    #[tokio::test]
    async fn releases_when_the_scan_completes() {
        let gate = holon_core::SyncGate::new();
        let g = gate.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            g.open();
        });
        let out = wait_for_boot_gate(gate.watcher(), WARN, LIVENESS_WATCHDOG).await;
        assert_eq!(out, BootGateOutcome::Opened);
    }

    /// A scan that never signals: the loop must still be released, loudly.
    #[tokio::test]
    async fn watchdog_releases_a_gate_that_never_opens() {
        let gate = holon_core::SyncGate::new();
        let started = std::time::Instant::now();
        let out = wait_for_boot_gate(gate.watcher(), WARN, WATCHDOG).await;
        assert_eq!(out, BootGateOutcome::WatchdogExpired);
        assert!(
            started.elapsed() >= WATCHDOG,
            "watchdog fired early: {:?}",
            started.elapsed()
        );
    }

    /// Session teardown: every gate holder is dropped. Reachable only because
    /// the waiter holds a receive-only `SyncGateWatcher` — with an owned
    /// `SyncGate` it would keep its own sender alive and park until the
    /// watchdog instead.
    #[tokio::test]
    async fn dropped_gate_is_observed_before_the_watchdog() {
        let gate = holon_core::SyncGate::new();
        let watcher = gate.watcher();
        let started = std::time::Instant::now();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            drop(gate);
        });
        let out = wait_for_boot_gate(watcher, WARN, LIVENESS_WATCHDOG).await;
        assert_eq!(out, BootGateOutcome::Closed);
        holon_api::duration_budget::DurationBudget::small(
            "boot gate close after its drop",
            WATCHDOG,
        )
        .check(started.elapsed())
        .expect("fell through to the watchdog instead of observing the drop");
    }
}

#[cfg(test)]
mod fk_order_tests {
    use super::*;

    fn create(id: &str, parent: &str) -> (String, holon_api::StorageEntity) {
        let mut e = holon_api::StorageEntity::new();
        e.insert("id".into(), Value::String(id.into()));
        e.insert("parent_id".into(), Value::String(parent.into()));
        ("create".to_string(), e)
    }
    fn other(kind: &str, id: &str) -> (String, holon_api::StorageEntity) {
        let mut e = holon_api::StorageEntity::new();
        e.insert("id".into(), Value::String(id.into()));
        (kind.to_string(), e)
    }
    fn ids(ops: &[(String, holon_api::StorageEntity)]) -> Vec<String> {
        ops.iter()
            .map(|(n, e)| format!("{n}:{}", e.get("id").unwrap().as_string().unwrap()))
            .collect()
    }
    fn pos(ordered: &[(String, holon_api::StorageEntity)], id: &str) -> usize {
        ordered
            .iter()
            .position(|(_, e)| e.get("id").unwrap().as_string() == Some(id))
            .unwrap()
    }

    /// A child emitted before its intra-batch parent (the exact keystone
    /// deferred-FK shape: `create c<-p` at index 0, `create p<-sink` at index
    /// 1) must be reordered parent-before-child.
    #[test]
    fn child_before_parent_is_reordered() {
        let ops = vec![
            create("block:c", "block:p"),
            create("block:p", "block:sink-root"),
        ];
        let out = fk_order_creates_parent_first(ops);
        assert!(
            pos(&out, "block:p") < pos(&out, "block:c"),
            "{:?}",
            ids(&out)
        );
    }

    /// Transitive chain a<-b<-c fed in reverse still lands root-first.
    #[test]
    fn transitive_chain_ordered_root_first() {
        let ops = vec![
            create("block:c", "block:b"),
            create("block:b", "block:a"),
            create("block:a", "block:sink"),
        ];
        let out = fk_order_creates_parent_first(ops);
        assert!(pos(&out, "block:a") < pos(&out, "block:b"));
        assert!(pos(&out, "block:b") < pos(&out, "block:c"));
    }

    /// Non-create ops keep their relative order and follow all creates.
    #[test]
    fn non_creates_kept_after_creates_in_order() {
        let ops = vec![
            other("update", "block:u1"),
            create("block:c", "block:p"),
            create("block:p", "block:sink"),
            other("delete", "block:d1"),
            other("update", "block:u2"),
        ];
        let out = fk_order_creates_parent_first(ops);
        let labels = ids(&out);
        // creates first (both), then the tail in original order.
        assert_eq!(
            &labels[2..],
            &["update:block:u1", "delete:block:d1", "update:block:u2"]
        );
        assert!(pos(&out, "block:p") < pos(&out, "block:c"));
    }

    /// A parent already in the sink (not co-batched) imposes no ordering; the
    /// batch is returned effectively as-is (creates stable).
    #[test]
    fn sink_parent_needs_no_reorder() {
        let ops = vec![
            create("block:a", "block:sink"),
            create("block:b", "block:sink"),
        ];
        let out = fk_order_creates_parent_first(ops);
        assert_eq!(ids(&out), vec!["create:block:a", "create:block:b"]);
    }

    /// A self-parent cycle must not infinite-loop.
    #[test]
    fn self_parent_terminates() {
        let ops = vec![create("block:x", "block:x")];
        let out = fk_order_creates_parent_first(ops);
        assert_eq!(ids(&out), vec!["create:block:x"]);
    }
}

/// Withhold "orphan" creates whose `parent_id` chain does not bottom out in the
/// sink base (`before`) or a non-`block:` sentinel, returning the count
/// removed.
///
/// A create's `block_raw.parent_id` self-FK is DEFERRABLE INITIALLY DEFERRED,
/// so it is checked at COMMIT. Emitting a create whose parent row is neither
/// pre-existing in the sink nor inserted by this same batch trips that FK and
/// rolls back the WHOLE batch — losing every co-batched row (the
/// forward-edge/BulkExternalAdd deferred-FK RED).
///
/// The check MUST be a fixpoint over the surviving-create set, not a
/// single-level "is the parent somewhere in the projected snapshot" lookup. A
/// parent's mere presence in the Loro snapshot (`after`) does NOT mean a row
/// will be inserted for it: a torn/unsettled walk may have withheld the parent,
/// or the parent may itself be a transitively-orphaned create that this gate
/// withholds. In both cases the parent is in `after` yet never lands in
/// `block_raw`, so a child admitted merely because `after.contains(parent)`
/// FK-fails at COMMIT. Ground each create in the SINK plus the transitive
/// closure of grounded creates instead: `before` rows and non-`block:`
/// sentinels are the axioms; a create is grounded once its parent is grounded;
/// anything left ungrounded is withheld (re-emitted on a later pass once its
/// parent actually reaches the sink).
fn retain_grounded_creates(
    ops: &mut Vec<(String, holon_api::StorageEntity)>,
    before: &HashMap<String, SnapshotBlock>,
) -> usize {
    // id -> parent_id for every create in the batch. A create with no `id`
    // param is malformed; it is left in `ops` (grounded-by-default below) so
    // the sink fails loudly on it rather than this gate hiding it.
    let create_parents: Vec<(String, String)> = ops
        .iter()
        .filter(|(name, _)| name == "create")
        .filter_map(|(_, e)| {
            let id = e.get("id").and_then(|v| v.as_string())?;
            let pid = e.get("parent_id").and_then(|v| v.as_string()).unwrap_or("");
            Some((id.to_string(), pid.to_string()))
        })
        .collect();

    // A non-`block:` parent (seed layout / `sentinel` root) is always
    // satisfiable; a parent already in the sink base is always a valid FK
    // target.
    let parent_satisfiable = |grounded: &std::collections::HashSet<String>, pid: &str| {
        !pid.starts_with("block:") || before.contains_key(pid) || grounded.contains(pid)
    };

    // Fixpoint: admit any create whose parent is grounded, until none remain.
    let mut grounded: std::collections::HashSet<String> = std::collections::HashSet::new();
    loop {
        let mut added = false;
        for (id, pid) in &create_parents {
            if !grounded.contains(id) && parent_satisfiable(&grounded, pid) {
                grounded.insert(id.clone());
                added = true;
            }
        }
        if !added {
            break;
        }
    }

    let n = ops.len();
    ops.retain(|(name, e)| {
        if name != "create" {
            return true;
        }
        match e.get("id").and_then(|v| v.as_string()) {
            Some(id) => grounded.contains(id),
            None => true,
        }
    });
    n - ops.len()
}

/// Withhold every `update` whose new `parent_id` names a `block:` row that will
/// not exist at COMMIT — neither in the sink base nor created by this batch.
///
/// The create-side twin is [`retain_grounded_creates`]; run this AFTER it, so a
/// create that was itself withheld cannot ground an update. Deletes in the same
/// batch are irrelevant here: `diff_snapshots_to_ops` only deletes a row that
/// is absent from `after`, and an update re-parenting onto it would then have
/// to name a block the authority no longer holds.
///
/// Returns how many ops were withheld.
fn retain_grounded_parent_updates(
    ops: &mut Vec<(String, holon_api::StorageEntity)>,
    before: &HashMap<String, SnapshotBlock>,
) -> usize {
    let batch_created: std::collections::HashSet<String> = ops
        .iter()
        .filter(|(name, _)| name == "create")
        .filter_map(|(_, e)| e.get("id").and_then(|v| v.as_string()).map(str::to_string))
        .collect();
    let n = ops.len();
    ops.retain(|(name, e)| {
        if name != "update" {
            return true;
        }
        match e.get("parent_id").and_then(|v| v.as_string()) {
            Some(pid) if pid.starts_with("block:") => {
                before.contains_key(pid) || batch_created.contains(pid)
            }
            _ => true,
        }
    });
    n - ops.len()
}

/// The create params for one block. `Block` is destructured without `..`, so
/// a new field fails to compile until it is projected here; the declared
/// columns it must cover are locked by
/// `block_to_params_covers_every_declared_column`.
pub fn block_to_params(snap: &SnapshotBlock) -> holon_api::StorageEntity {
    let block = &snap.block;
    let Block {
        id,
        parent_id,
        // Edge fields are emitted through `EdgeField::ALL` below.
        tags: _,
        requires: _,
        advice_suppressed: _,
        contributes_to: _,
        content,
        content_type,
        source_language,
        source_name,
        properties,
        marks,
        collapsed,
        widget_only,
        block_type,
        created_at,
        updated_at,
    } = block;
    let mut params = holon_api::StorageEntity::new();
    params.insert("id".into(), Value::String(id.to_string()));
    params.insert("parent_id".into(), Value::String(parent_id.to_string()));
    params.insert("content".into(), Value::String(content.clone()));
    params.insert(
        "content_type".into(),
        Value::String(content_type.to_string()),
    );

    let now = holon_api::clock::now_millis();
    let created = if *created_at > 0 { *created_at } else { now };
    params.insert("created_at".into(), Value::Integer(created));
    params.insert("updated_at".into(), Value::Integer(*updated_at));
    // Projection-totality guard (R-1): every owned Loro block MUST have a
    // non-empty fractional_index. An empty sort_key means the projection
    // failed to carry the Loro authority's order — the "sort_key stays A0"
    // bug class. This debug_assert fires on the bug; the PBT invariant
    // `SELECT count(*) FROM block_raw WHERE sort_key IS NULL` fires in CI.
    debug_assert!(
        !snap.sort_key.is_empty(),
        "projection-totality violation: block {} has empty sort_key",
        id
    );
    params.insert("sort_key".into(), Value::String(snap.sort_key.clone()));

    // The SQL provider's edge partition routes each typed Array to its
    // junction table.
    for field in EdgeField::ALL {
        if !field.is_empty(block) {
            params.insert(field.column().into(), field.param_value(block));
        }
    }

    if *content_type == ContentType::Source {
        if let Some(lang) = source_language {
            params.insert("source_language".into(), Value::String(lang.to_string()));
        }
        if let Some(name) = source_name {
            params.insert("source_name".into(), Value::String(name.clone()));
        }
    }

    // Always emitted, so unfolding a block clears the column rather than
    // leaving the last `true` pinned.
    params.insert("collapsed".into(), Value::Boolean(*collapsed));
    params.insert("widget_only".into(), Value::Boolean(*widget_only));
    // Omitted when `None`, so the column takes its default.
    if let Some(block_type) = block_type {
        params.insert("block_type".into(), block_type.clone().into());
    }

    // Each property becomes its own param; the downstream `OperationProvider`
    // packs every non-column key into the `properties` JSON column.
    for (k, v) in properties {
        // Edge-typed keys in `properties` are data pollution: the SQL
        // provider's edge partition would panic on a non-Array. Operation-
        // control keys (`_order_rekeys`, …) are writer instructions, and this
        // projection also runs over docs received from remote peers, so they
        // are stripped at this boundary.
        if EdgeField::is_edge_column(k) || holon_api::entity::is_operation_control_param(k) {
            continue;
        }
        params.entry(k.as_str().into()).or_insert_with(|| v.clone());
    }

    // `None` → omitted (NULL); the SQL discriminator is `marks IS NOT NULL`.
    if let Some(marks) = marks {
        params.insert(
            "marks".into(),
            Value::String(holon_api::marks_to_json(marks)),
        );
    }

    params
}

/// Build a params map containing only fields that differ between `old` and
/// `new`, plus the `id` (always needed for the WHERE clause) and the block's
/// own `updated_at`.
/// This prevents Loro outbound reconcile from overwriting SQL fields that a
/// concurrent direct write has already advanced.
fn block_diff_params(old: &SnapshotBlock, new: &SnapshotBlock) -> holon_api::StorageEntity {
    let (old_sort_key, new_sort_key) = (&old.sort_key, &new.sort_key);
    let old = &old.block;
    let new = &new.block;
    let mut params = HashMap::new();
    params.insert("id".into(), Value::String(new.id.to_string()));

    params.insert("updated_at".into(), Value::Integer(new.updated_at));

    if old.parent_id != new.parent_id {
        params.insert("parent_id".into(), Value::String(new.parent_id.to_string()));
    }
    // The sink's stored form of the text depends on the kind, so a new kind
    // carries the text with it.
    if old.content != new.content || old.content_type != new.content_type {
        params.insert("content".into(), Value::String(new.content.clone()));
    }
    if old.content_type != new.content_type {
        params.insert(
            "content_type".into(),
            Value::String(new.content_type.to_string()),
        );
    }
    // Edge fields: emit each that changed. Iterating `EdgeField::ALL` keeps
    // this diff in lockstep with `blocks_differ` — omitting a field here (the
    // H12 bug: `requires` compared in one but not the other) is
    // unrepresentable.
    for field in EdgeField::ALL {
        if field.differs(old, new) {
            params.insert(field.column().into(), field.param_value(new));
        }
    }
    // Emit on ANY change, INCLUDING a clear (`Some → None`) — mirror `marks`
    // below (`None → Value::Null`). The former `&& let Some(new) = …` guard
    // could not represent clearing the field, so a Loro clear (e.g. a source
    // block re-typed to text) neither propagated to SQL (the column stayed
    // stale) NOR round-tripped through the intent vocabulary — `blocks_differ`
    // saw the change but the update decoded to zero typed ops, tripping the
    // `agrees_with_ops` divergence counter. Keeps this diff in lockstep with
    // `blocks_differ`, which compares these fields with plain `!=`.
    if old.source_language != new.source_language {
        params.insert(
            "source_language".into(),
            match &new.source_language {
                Some(lang) => Value::String(lang.to_string()),
                None => Value::Null,
            },
        );
    }
    if old.source_name != new.source_name {
        params.insert(
            "source_name".into(),
            match &new.source_name {
                Some(name) => Value::String(name.clone()),
                None => Value::Null,
            },
        );
    }
    // `collapsed` is a typed Block field: `read_block_from_tree` lifts it out
    // of the Loro properties map, so the properties diff below can never see
    // it — compare it explicitly here (in lockstep with `blocks_differ`'s
    // plain `!=` over the whole Block).
    if old.collapsed != new.collapsed {
        params.insert("collapsed".into(), Value::Boolean(new.collapsed));
    }
    if old.widget_only != new.widget_only {
        params.insert("widget_only".into(), Value::Boolean(new.widget_only));
    }
    if old.block_type != new.block_type {
        params.insert("block_type".into(), new.block_type.clone().into());
    }
    if old_sort_key != new_sort_key {
        params.insert("sort_key".into(), Value::String(new_sort_key.clone()));
    }
    if old.properties_map() != new.properties_map() {
        for (k, v) in &new.properties {
            // Edge-typed fields live in junction tables and are emitted via
            // their dedicated Array params above — never as a flattened
            // property. A stray edge key in `properties` (legacy data
            // pollution) would otherwise reach SqlOperationProvider's edge
            // partition as a non-Array and panic. Operation-control keys are
            // peer-untrusted writer instructions, stripped for the same reason
            // as in `block_to_params`. Mirrors the guard there.
            if EdgeField::is_edge_column(k) || holon_api::entity::is_operation_control_param(k) {
                continue;
            }
            params.entry(k.as_str().into()).or_insert_with(|| v.clone());
        }
        // Emit the `Value::REMOVED` sentinel for every key present in `old` but
        // absent from `new`. Distinct from the `marks` / `source_language`
        // clears above: those are real COLUMNS taking a real SQL NULL, this is
        // a property that must stop existing, `priority` included. Iterating
        // only `new.properties` could not represent a deletion, so a property
        // removed in Loro left the stale value in SQL's `properties` JSON
        // forever (the base advances to `after`, so it is never re-diffed —
        // one-shot silent data loss). `prepare_update` removes the key on this
        // sentinel; without it the merge only ever inserts.
        for k in old.properties.keys() {
            if EdgeField::is_edge_column(k) || holon_api::entity::is_operation_control_param(k) {
                continue;
            }
            if !new.properties.contains_key(k) {
                params.entry(k.as_str().into()).or_insert(Value::REMOVED);
            }
        }
    }
    if old.marks != new.marks {
        // `None` → emit Value::Null so prepare_update writes `marks = NULL`.
        // `Some` → emit JSON-encoded marks.
        let val = match &new.marks {
            Some(marks) => Value::String(holon_api::marks_to_json(marks)),
            None => Value::Null,
        };
        params.insert("marks".into(), val);
    }

    // DIAGNOSTIC (intent-divergence hunt): a params map carrying ONLY the
    // bookkeeping keys means `blocks_differ` said the pair differs but no
    // representable field was emitted — the update decodes to zero typed ops
    // and trips the consolidator's `agrees_with_ops` divergence. Dump the two
    // blocks field-by-field so the asymmetric field is unambiguous.
    // `id` + `updated_at` are always inserted; len == 2 ⟺ no representable
    // field.
    if params.len() == 2 {
        tracing::error!(
            "[block_diff_params] BOOKKEEPING-ONLY update for {} — blocks_differ true but no field \
             emitted. sort_key: {:?} vs {:?} | content: {:?} vs {:?} | parent: {:?} vs {:?} | \
             content_type: {:?} vs {:?} | source_language: {:?} vs {:?} | source_name: {:?} vs \
             {:?} | tags: {:?} vs {:?} | requires: {:?} vs {:?} | advice_suppressed: {:?} vs {:?} \
             | collapsed: {} vs {} | properties: {:?} vs {:?} | marks: {:?} vs {:?}",
            new.id,
            old_sort_key,
            new_sort_key,
            old.content,
            new.content,
            old.parent_id,
            new.parent_id,
            old.content_type,
            new.content_type,
            old.source_language,
            new.source_language,
            old.source_name,
            new.source_name,
            old.tags,
            new.tags,
            old.requires,
            new.requires,
            old.advice_suppressed,
            new.advice_suppressed,
            old.collapsed,
            new.collapsed,
            old.properties,
            new.properties,
            old.marks,
            new.marks,
        );
    }

    params
}

/// The block ids `doc` held and deleted: its tombstoned tree nodes that carry a
/// `STABLE_ID`. A subtree a live mount places is not deleted: sharing it
/// tombstoned it here, and the share holds it on.
fn tombstoned_block_ids(doc: &loro::LoroDoc) -> Result<std::collections::HashSet<String>> {
    let tree = doc.get_tree(crate::loro_backend::TREE_NAME);
    let nodes = tree.get_nodes(true);
    let mut tombstoned = Vec::new();
    let mut live = Vec::new();
    for node in &nodes {
        if !tree.is_node_deleted(&node.id)? {
            live.push(node.id);
            continue;
        }
        if let Some(sid) = crate::settled_read::read_stable_id(&tree.get_meta(node.id)?) {
            tombstoned.push((node.id, holon_api::EntityUri::block(&sid).to_string()));
        }
    }
    if tombstoned.is_empty() {
        return Ok(std::collections::HashSet::new());
    }
    let mounted: std::collections::HashSet<loro::TreeID> = live
        .into_iter()
        .filter_map(|node| crate::shared_tree::scan_mount_info(&tree, node))
        .map(|info| info.shared_root)
        .collect();
    if mounted.is_empty() {
        return Ok(tombstoned.into_iter().map(|(_, id)| id).collect());
    }
    let parents: HashMap<loro::TreeID, loro::TreeParentId> =
        nodes.iter().map(|node| (node.id, node.parent)).collect();
    let placed_by_mount = |node: loro::TreeID| -> Result<bool> {
        let mut id = node;
        loop {
            if mounted.contains(&id) {
                return Ok(true);
            }
            match parents.get(&id) {
                Some(loro::TreeParentId::Node(parent)) => id = *parent,
                Some(_) => return Ok(false),
                None => anyhow::bail!(
                    "tombstoned node {node:?} has the ancestor {id:?}, which is not a node of \
                     the tree"
                ),
            }
        }
    };
    let mut ids = std::collections::HashSet::new();
    for (node, id) in tombstoned {
        if !placed_by_mount(node)? {
            ids.insert(id);
        }
    }
    Ok(ids)
}

/// The row a `delete` op built by [`diff_snapshots_to_ops`] removes.
fn delete_target(params: &holon_api::StorageEntity) -> &str {
    params
        .get("id")
        .and_then(|v| v.as_string())
        .unwrap_or_else(|| panic!("a delete op carries its row id as a string: {params:?}"))
}

/// The rows the share projections own right now: every live node of every
/// loaded shared doc, and the container row of each loaded block share.
fn registered_share_rows(
    global: &loro::LoroDoc,
    store: Option<&dyn crate::shared_tree::SharedTreeStore>,
) -> Result<std::collections::HashSet<String>> {
    use crate::shared_tree::KindRecord;
    use crate::shared_tree::ShareKind;
    let Some(store) = store else {
        return Ok(std::collections::HashSet::new());
    };
    let loaded: std::collections::HashSet<String> = store.shared_tree_ids().into_iter().collect();
    let mut rows: std::collections::HashSet<String> = loaded
        .iter()
        .filter_map(|stid| store.get_shared_doc(stid))
        .flat_map(|doc| crate::loro_backend::snapshot_blocks_from_doc(&doc).into_keys())
        .collect();
    let tree = global.get_tree(crate::loro_backend::TREE_NAME);
    for node in tree.get_nodes(false) {
        let Some(info) = crate::shared_tree::scan_mount_info(&tree, node.id) else {
            continue;
        };
        if loaded.contains(info.shared_tree_id.as_str())
            && info.kind == KindRecord::Recorded(ShareKind::Block)
        {
            let meta = tree.get_meta(node.id)?;
            let sid = crate::settled_read::read_stable_id(&meta).ok_or_else(|| {
                anyhow::anyhow!(
                    "the mount of block share {} has no stable id, so its container row cannot \
                     be named",
                    info.shared_tree_id
                )
            })?;
            rows.insert(holon_api::EntityUri::block(&sid).to_string());
        }
    }
    Ok(rows)
}

/// Whether projecting `b` over `a` writes anything. Destructured without `..`
/// so a new `Block` field fails to compile until it is compared here.
fn blocks_differ(a: &SnapshotBlock, b: &SnapshotBlock) -> bool {
    let Block {
        id: _,
        parent_id,
        tags: _,
        requires: _,
        advice_suppressed: _,
        contributes_to: _,
        content,
        content_type,
        source_language,
        source_name,
        properties: _,
        marks,
        collapsed,
        widget_only,
        block_type,
        // The projection stamps its own timestamps, so they never differ in
        // a way worth a write.
        created_at: _,
        updated_at: _,
    } = &a.block;
    a.sort_key != b.sort_key
        || *content != b.block.content
        || *parent_id != b.block.parent_id
        || *content_type != b.block.content_type
        || *source_language != b.block.source_language
        || *source_name != b.block.source_name
        || EdgeField::ALL.iter().any(|f| f.differs(&a.block, &b.block))
        || a.block.properties_map() != b.block.properties_map()
        || *marks != b.block.marks
        || *collapsed != b.block.collapsed
        || *widget_only != b.block.widget_only
        || *block_type != b.block.block_type
}

#[cfg(test)]
mod projection_totality_tests {
    use holon_api::EntityName;
    use holon_api::EntityUri;
    use holon_api::schema::BLOCK;
    use holon_api::schema::ColumnSource;
    use holon_api::schema::FieldIntent;

    use super::*;

    const PROPERTY: &str = "projected-property";

    /// `populated(1)` sets every optional field; `populated(2)` differs from
    /// it in every field.
    fn populated(n: i64) -> SnapshotBlock {
        let id = EntityUri::block(&format!("b{n}"));
        let parent = EntityUri::block(&format!("parent{n}"));
        let content = format!("print({n})");
        let mut block = if n == 1 {
            Block::new_source(id, parent, "python", &content)
        } else {
            Block::new_text(id, parent, &content)
        };
        block.source_name = Some(format!("name{n}"));
        block.tags = vec![format!("tag{n}")].into();
        block.requires = vec![EntityUri::block(&format!("req{n}"))];
        block.advice_suppressed = vec![EntityUri::block(&format!("lesson{n}"))];
        block.contributes_to = vec![EntityUri::block(&format!("goal{n}"))];
        block
            .properties
            .insert(PROPERTY.to_string(), Value::Integer(n));
        block.marks = (n == 1).then_some(Vec::new());
        block.collapsed = n == 1;
        block.widget_only = n == 1;
        block.block_type = Some(EntityName::new(format!("kind{n}")));
        block.created_at = n;
        SnapshotBlock {
            block,
            sort_key: format!("a{n}"),
        }
    }

    /// Every declared column the projection owns that `params` misses. The
    /// bag column counts as covered when its property arrives as a param.
    fn uncovered(params: &holon_api::StorageEntity, skip: &[&str]) -> Vec<&'static str> {
        BLOCK
            .columns_with_source()
            .into_iter()
            .filter(|(_, source)| *source != ColumnSource::Sink)
            .map(|(name, _)| name)
            .filter(|name| !skip.contains(name))
            .filter(|name| {
                let key = match BLOCK.field(name).expect("declared").intent {
                    FieldIntent::EngineOwnedBag => PROPERTY,
                    _ => name,
                };
                !params.contains_key(key)
            })
            .collect()
    }

    #[test]
    fn block_to_params_covers_every_declared_column() {
        let params = block_to_params(&populated(1));
        assert_eq!(
            uncovered(&params, &[]),
            Vec::<&str>::new(),
            "declared block columns the Loro->SQL create never writes: {params:?}"
        );
    }

    #[test]
    fn block_diff_params_covers_every_declared_column_that_changed() {
        let params = block_diff_params(&populated(1), &populated(2));
        // `id` names the row and `created_at` never changes after a create.
        assert_eq!(
            uncovered(&params, &["created_at"]),
            Vec::<&str>::new(),
            "declared block columns the Loro->SQL update never writes: {params:?}"
        );
    }
}

#[cfg(test)]
mod marks_outbound_tests {
    //! Phase 1.3 follow-up: cover the Loro→SQL outbound projection of marks.
    //!
    //! These are pure-function tests over `block_to_params` /
    //! `block_diff_params` / `blocks_differ` — no Loro/SQL runtime needed.
    //! End-to-end Loro→SQL behavior is already covered in
    //! `loro_backend::tests::marks_round_trip_through_loro` (read path).

    use holon_api::EntityUri;
    use holon_api::InlineMark;
    use holon_api::MarkSpan;

    use super::*;

    fn block_with_marks(content: &str, marks: Option<Vec<MarkSpan>>) -> SnapshotBlock {
        let mut b = Block::new_text(
            EntityUri::block("b1"),
            EntityUri::no_parent(),
            content.to_string(),
        );
        b.marks = marks;
        SnapshotBlock {
            block: b,
            sort_key: "A0".to_string(),
        }
    }

    #[test]
    fn block_to_params_emits_marks_when_present() {
        let block = block_with_marks(
            "hello world",
            Some(vec![MarkSpan::new(0, 5, InlineMark::Bold)]),
        );
        let params = block_to_params(&block);
        let marks_val = params.get("marks").expect("marks param present");
        let s = marks_val.as_string().expect("marks is a String");
        // Canonical JSON is the wire format; not validating exact bytes here,
        // just that it parses back to the same Vec.
        let parsed: Vec<MarkSpan> = holon_api::marks_from_json(s).expect("parse");
        assert_eq!(parsed, vec![MarkSpan::new(0, 5, InlineMark::Bold)]);
    }

    #[test]
    fn block_to_params_omits_marks_when_none() {
        let block = block_with_marks("plain text", None);
        let params = block_to_params(&block);
        assert!(
            !params.contains_key("marks"),
            "marks key should be absent when Block.marks=None"
        );
    }

    /// The CREATE half of the fold-state projection, pinned independently of
    /// org ingest.
    ///
    /// `collapsed` and `widget_only` are typed `Block` fields that the Loro
    /// authority stores in the node's property map, and `read_block_from_tree`
    /// LIFTS them out of `properties` into the typed slots before this function
    /// ever sees the block. So the generic `block.properties` flatten below
    /// cannot carry them and they must be emitted explicitly — a block born
    /// folded reached `block_raw` with `collapsed = 0` when they were not.
    ///
    /// The asymmetry that hid this: `block_diff_params` (the UPDATE path) DID
    /// emit the pair, so toggling a fold in the UI persisted correctly and only
    /// a block CREATED already-folded lost it.
    #[test]
    fn block_to_params_emits_the_typed_fold_fields_on_create() {
        let mut folded = block_with_marks("folded parent", None);
        folded.block.collapsed = true;
        folded.block.widget_only = true;
        let params = block_to_params(&folded);
        assert_eq!(
            params.get("collapsed"),
            Some(&Value::Boolean(true)),
            "a block born folded must project its fold state to the typed column: {params:?}"
        );
        assert_eq!(
            params.get("widget_only"),
            Some(&Value::Boolean(true)),
            "widget_only mirrors collapsed: {params:?}"
        );

        // Always emitted, not only when set — otherwise an unfold would leave
        // the last `true` pinned in the column instead of clearing it.
        let open = block_with_marks("open parent", None);
        let params = block_to_params(&open);
        assert_eq!(
            params.get("collapsed"),
            Some(&Value::Boolean(false)),
            "an unfolded block must emit `false`, not omit the key: {params:?}"
        );
        assert_eq!(
            params.get("widget_only"),
            Some(&Value::Boolean(false)),
            "same for widget_only: {params:?}"
        );
    }

    #[test]
    fn block_diff_params_emits_marks_when_changed() {
        let old = block_with_marks("hi", None);
        let new = block_with_marks("hi", Some(vec![MarkSpan::new(0, 2, InlineMark::Italic)]));
        let params = block_diff_params(&old, &new);
        let marks_val = params.get("marks").expect("marks change emitted");
        let s = marks_val.as_string().expect("marks is a String");
        let parsed: Vec<MarkSpan> = holon_api::marks_from_json(s).expect("parse");
        assert_eq!(parsed, vec![MarkSpan::new(0, 2, InlineMark::Italic)]);
    }

    #[test]
    fn block_diff_params_emits_null_when_marks_cleared() {
        let old = block_with_marks("hi", Some(vec![MarkSpan::new(0, 2, InlineMark::Bold)]));
        let new = block_with_marks("hi", None);
        let params = block_diff_params(&old, &new);
        let marks_val = params.get("marks").expect("marks change emitted");
        assert_eq!(
            *marks_val,
            Value::Null,
            "expected Null sentinel for cleared marks"
        );
    }

    fn block_with_priority(rank: Option<i64>) -> SnapshotBlock {
        let mut b = Block::new_text(EntityUri::block("b1"), EntityUri::no_parent(), "t");
        if let Some(r) = rank {
            b.set_property("priority", Value::Integer(r));
        }
        SnapshotBlock {
            block: b,
            sort_key: "a0".to_string(),
        }
    }

    /// `priority` lives in the `properties` bag, like any property.
    #[test]
    fn block_to_params_carries_no_priority_for_a_block_without_one() {
        let params = block_to_params(&block_with_priority(None));
        assert_eq!(params.get("priority"), None);
        let params = block_to_params(&block_with_priority(Some(2)));
        assert_eq!(params.get("priority"), Some(&Value::Integer(2)));
    }

    #[test]
    fn block_diff_params_removes_a_cleared_priority() {
        let params = block_diff_params(&block_with_priority(Some(1)), &block_with_priority(None));
        assert_eq!(
            params.get("priority"),
            Some(&Value::REMOVED),
            "clearing the priority must remove it from the properties bag"
        );
    }

    /// PROBE-C: a peer-supplied `_order_rekeys` property must NOT survive the
    /// Loro→SQL projection. `project_descendants_to_sql` runs `block_to_params`
    /// over a shared doc received from a remote peer; without the strip, the
    /// control key flattens onto the params the guarded writer then interprets
    /// — a re-key primitive fed by untrusted data.
    #[test]
    fn block_to_params_strips_a_peer_supplied_order_rekeys_property() {
        let mut b = Block::new_text(
            EntityUri::block("b1"),
            EntityUri::no_parent(),
            "hi".to_string(),
        );
        b.properties.insert(
            holon_api::entity::ORDER_REKEYS_PARAM.to_string(),
            Value::Object(std::collections::HashMap::from([(
                "block:victim".to_string(),
                Value::String("ZZZZ".to_string()),
            )])),
        );
        let params = block_to_params(&SnapshotBlock {
            block: b,
            sort_key: "A0".to_string(),
        });
        assert!(
            !params.contains_key(holon_api::entity::ORDER_REKEYS_PARAM),
            "a peer-supplied control key must not reach the writer as a live params key; got \
             {params:?}"
        );
    }

    /// The diff path is the other projection door — a property that APPEARS
    /// between snapshots (peer edit) must not carry the control key through
    /// either.
    #[test]
    fn block_diff_params_strips_a_peer_supplied_order_rekeys_property() {
        let old = block_with_marks("hi", None);
        let mut new_block = Block::new_text(
            EntityUri::block("b1"),
            EntityUri::no_parent(),
            "hi".to_string(),
        );
        new_block.properties.insert(
            holon_api::entity::ORDER_REKEYS_PARAM.to_string(),
            Value::Object(std::collections::HashMap::from([(
                "block:victim".to_string(),
                Value::String("ZZZZ".to_string()),
            )])),
        );
        let new = SnapshotBlock {
            block: new_block,
            sort_key: "A0".to_string(),
        };
        let params = block_diff_params(&old, &new);
        assert!(
            !params.contains_key(holon_api::entity::ORDER_REKEYS_PARAM),
            "the diff projection must strip a peer-supplied control key too; got {params:?}"
        );
    }

    #[test]
    fn block_diff_params_omits_marks_when_unchanged() {
        let m = vec![MarkSpan::new(0, 2, InlineMark::Bold)];
        let old = block_with_marks("hi", Some(m.clone()));
        let new = block_with_marks("hi", Some(m));
        let params = block_diff_params(&old, &new);
        assert!(
            !params.contains_key("marks"),
            "no marks key when marks identical; got {params:?}"
        );
    }

    fn block_with_source_lang(lang: Option<holon_api::SourceLanguage>) -> SnapshotBlock {
        let mut b = Block::new_text(
            EntityUri::block("b1"),
            EntityUri::no_parent(),
            "q".to_string(),
        );
        b.source_language = lang;
        SnapshotBlock {
            block: b,
            sort_key: "A0".to_string(),
        }
    }

    /// Regression for the `agrees_with_ops` divergence a parallel keystone soak
    /// found ({create:8, update:2} → reencoded {create:8, update:1}): clearing
    /// `source_language` (`Some → None`) was detected by `blocks_differ` but
    /// the old `let Some(new) = …` guard emitted NO param, so the clear
    /// never reached SQL and the update decoded to zero typed ops. Must now
    /// emit `Null` (mirror `marks`), keeping the diff in lockstep with
    /// `blocks_differ`.
    #[test]
    fn block_diff_params_emits_null_when_source_language_cleared() {
        let old = block_with_source_lang(Some(holon_api::SourceLanguage::Render));
        let new = block_with_source_lang(None);
        assert!(
            blocks_differ(&old, &new),
            "blocks_differ must see the clear"
        );
        let params = block_diff_params(&old, &new);
        assert_eq!(
            params.get("source_language"),
            Some(&Value::Null),
            "cleared source_language must emit a Null sentinel (else the clear is dropped from \
             SQL and the update decodes to zero typed ops): {params:?}"
        );
    }

    fn block_with_props(props: &[(&str, &str)]) -> SnapshotBlock {
        let mut b = Block::new_text(
            EntityUri::block("b1"),
            EntityUri::no_parent(),
            "q".to_string(),
        );
        for (k, v) in props {
            b.set_property(*k, Value::String((*v).to_string()));
        }
        SnapshotBlock {
            block: b,
            sort_key: "A0".to_string(),
        }
    }

    /// Regression for the P0 silent data-loss bug: a property present in `old`
    /// but absent from `new` (deleted in Loro) must emit the `Value::REMOVED`
    /// sentinel so `prepare_update` clears the key from SQL's
    /// `properties` JSON. Iterating only `new.properties` dropped deletions —
    /// the stale value lived in SQL forever (mirror of the source_language
    /// fix).
    #[test]
    fn block_diff_params_emits_removed_when_property_removed() {
        let old = block_with_props(&[("foo", "bar"), ("keep", "me")]);
        let new = block_with_props(&[("keep", "me")]);
        assert!(
            blocks_differ(&old, &new),
            "blocks_differ must see the property removal"
        );
        let params = block_diff_params(&old, &new);
        assert_eq!(
            params.get("foo"),
            Some(&Value::REMOVED),
            "removed property must emit the REMOVED sentinel (else SQL keeps the stale value \
             forever): {params:?}"
        );
    }

    /// The removal update must also round-trip through the typed intent
    /// vocabulary (no `agrees_with_ops` divergence): the Removed decodes to a
    /// SetField, so source `update:1` re-encodes to `update:1`.
    #[test]
    fn property_removal_update_agrees_with_ops() {
        use holon_api::ChangeSet;
        use holon_api::Provenance;
        use holon_api::agrees_with_ops;
        let old = block_with_props(&[("foo", "bar")]);
        let new = block_with_props(&[]);
        let ops = vec![("update".to_string(), block_diff_params(&old, &new))];
        let cs = ChangeSet::from_ops(&ops, Provenance::default());
        assert!(
            agrees_with_ops(&cs, &ops).is_ok(),
            "property removal must round-trip: {:?}",
            agrees_with_ops(&cs, &ops)
        );
    }

    /// The end-to-end guard: a source_language-clear update must round-trip
    /// through the typed intent vocabulary (no `agrees_with_ops` divergence).
    #[test]
    fn source_language_clear_update_agrees_with_ops() {
        use holon_api::ChangeSet;
        use holon_api::Provenance;
        use holon_api::agrees_with_ops;
        let old = block_with_source_lang(Some(holon_api::SourceLanguage::Render));
        let new = block_with_source_lang(None);
        let ops = vec![("update".to_string(), block_diff_params(&old, &new))];
        let cs = ChangeSet::from_ops(&ops, Provenance::default());
        assert!(
            agrees_with_ops(&cs, &ops).is_ok(),
            "source_language clear must round-trip: {:?}",
            agrees_with_ops(&cs, &ops)
        );
    }

    #[test]
    fn blocks_differ_detects_marks_change() {
        let none_block = block_with_marks("hi", None);
        let some_block = block_with_marks("hi", Some(vec![MarkSpan::new(0, 2, InlineMark::Bold)]));
        assert!(blocks_differ(&none_block, &some_block));
        assert!(blocks_differ(&some_block, &none_block));
    }

    #[test]
    fn blocks_differ_ignores_identical_marks() {
        let m = vec![MarkSpan::new(0, 2, InlineMark::Bold)];
        let a = block_with_marks("hi", Some(m.clone()));
        let b = block_with_marks("hi", Some(m));
        assert!(!blocks_differ(&a, &b));
    }

    // Phase 2 authority flip: `_expected_marks` watermark gating dropped
    // alongside `_expected_parent_id` and `_expected_content`. The diff
    // snapshot still emits new marks values when they change (asserted in
    // `block_diff_params_emits_marks_when_changed` above); it just no
    // longer adds compare-and-set guards because there's a single SQL
    // writer (`on_loro_changed`) per field.
    #[test]
    fn diff_snapshots_no_longer_emits_expected_marks_guard() {
        let mut before = HashMap::new();
        let mut after = HashMap::new();

        let id = "block:b1".to_string();
        let old_marks = vec![MarkSpan::new(0, 5, InlineMark::Bold)];
        let new_marks = vec![MarkSpan::new(0, 5, InlineMark::Italic)];
        before.insert(
            id.clone(),
            block_with_marks("hello", Some(old_marks.clone())),
        );
        after.insert(
            id.clone(),
            block_with_marks("hello", Some(new_marks.clone())),
        );

        let ops = diff_snapshots_to_ops(&before, &after);
        let (_, params) = ops
            .iter()
            .find(|(op, _)| op == "update")
            .expect("update op");

        assert!(
            !params.contains_key("_expected_marks"), /* ALLOW(deleted_cell_symbol): test asserts
                                                      * the watermark name is ABSENT
                                                      * post-authority-flip */
            "watermark dropped post-authority-flip; got params: {params:?}"
        );
        let new_val = params.get("marks").expect("new marks present");
        let s = new_val.as_string().expect("marks is String");
        let parsed: Vec<MarkSpan> = holon_api::marks_from_json(s).expect("parse new");
        assert_eq!(parsed, new_marks);
    }
}

#[cfg(test)]
mod orphan_gate_tests {
    //! Transitive orphan-create gate (`retain_grounded_creates`).
    //!
    //! Regression for the forward-edge / BulkExternalAdd deferred-FK RED: a
    //! projection batch that emits a child create while WITHHOLDING its parent
    //! create trips the deferred `block_raw.parent_id` self-FK at COMMIT and
    //! rolls the whole batch back. The old single-level gate (parent present in
    //! `after` OR `before`) admitted such descendants because the withheld
    //! parent was still present in the projected snapshot. Grounding must be
    //! transitive: a create survives only if its parent chain reaches the sink.

    use holon_api::EntityUri;

    use super::*;

    fn create_op(id: &str, parent: &str) -> (String, holon_api::StorageEntity) {
        let mut e = holon_api::StorageEntity::new();
        e.insert("id".into(), Value::String(id.to_string()));
        e.insert("parent_id".into(), Value::String(parent.to_string()));
        ("create".to_string(), e)
    }

    fn sink(ids: &[&str]) -> HashMap<String, SnapshotBlock> {
        ids.iter()
            .map(|id| {
                let block = Block::new_text(
                    EntityUri::block(id.trim_start_matches("block:")),
                    EntityUri::no_parent(),
                    String::new(),
                );
                (
                    id.to_string(),
                    SnapshotBlock {
                        block,
                        sort_key: "A0".to_string(),
                    },
                )
            })
            .collect()
    }

    fn kept_ids(ops: &[(String, holon_api::StorageEntity)]) -> Vec<String> {
        ops.iter()
            .filter(|(n, _)| n == "create")
            .map(|(_, e)| e.get("id").and_then(|v| v.as_string()).unwrap().to_string())
            .collect()
    }

    /// The shrunk keystone topology. `forward-edge-page` and `block:bulk-6-3`
    /// are the two roots; when they are ABSENT from the sink base (torn
    /// walk withheld them / not yet projected), their whole subtrees must
    /// be withheld — not just the roots. The old gate kept `bulk-6-1`
    /// (parent `forward-edge-page` ∈ `after`) and `bulk-6-4`/`bulk-6-8`
    /// (parent `bulk-6-3` ∈ `after`), FK-failing.
    #[test]
    fn shrunk_topology_withholds_whole_subtree_when_roots_absent() {
        let mut ops = vec![
            create_op("block:bulk-6-1", "block:forward-edge-page"),
            create_op("block:bulk-6-6", "block:forward-edge-page"),
            create_op("block:bulk-6-7", "block:bulk-6-1"),
            create_op("block:bulk-6-5", "block:bulk-6-4"),
            create_op("block:bulk-6-4", "block:bulk-6-3"),
            create_op("block:bulk-6-8", "block:bulk-6-3"),
        ];
        // Neither root is in the sink and neither is a create in this batch.
        let before = sink(&[]);
        let withheld = retain_grounded_creates(&mut ops, &before);
        assert_eq!(
            withheld,
            6,
            "every create is ungrounded; kept: {:?}",
            kept_ids(&ops)
        );
        assert!(kept_ids(&ops).is_empty());
    }

    /// Same topology, but both roots ARE in the sink base: every create is
    /// grounded (parent chain reaches `before`) and nothing is withheld.
    #[test]
    fn shrunk_topology_admits_all_when_roots_in_sink() {
        let mut ops = vec![
            create_op("block:bulk-6-1", "block:forward-edge-page"),
            create_op("block:bulk-6-6", "block:forward-edge-page"),
            create_op("block:bulk-6-7", "block:bulk-6-1"),
            create_op("block:bulk-6-5", "block:bulk-6-4"),
            create_op("block:bulk-6-4", "block:bulk-6-3"),
            create_op("block:bulk-6-8", "block:bulk-6-3"),
        ];
        let before = sink(&["block:forward-edge-page", "block:bulk-6-3"]);
        let withheld = retain_grounded_creates(&mut ops, &before);
        assert_eq!(withheld, 0, "all grounded; withheld {withheld}");
        assert_eq!(kept_ids(&ops).len(), 6);
    }

    /// Chain of 3 (grandparent → parent → child) with the grandparent WITHHELD:
    /// a single-level gate keeps `parent` (its parent `gp` ∈ `after`) and
    /// `child` (its parent `parent` ∈ `after`), both FK-doomed. Transitive
    /// grounding withholds the entire chain when `gp` is absent.
    #[test]
    fn chain_of_three_absent_grandparent_withholds_all() {
        let mut ops = vec![
            create_op("block:child", "block:parent"),
            create_op("block:parent", "block:gp"),
            // gp is NOT a create here and NOT in the sink → ungrounded root.
        ];
        let before = sink(&[]);
        let withheld = retain_grounded_creates(&mut ops, &before);
        assert_eq!(withheld, 2, "kept: {:?}", kept_ids(&ops));
        assert!(kept_ids(&ops).is_empty());
    }

    /// Chain of 3 fully in-batch with the grandparent GROUNDED in the sink: the
    /// batch order is deliberately child-first, proving grounding is
    /// order-free.
    #[test]
    fn chain_of_three_grounded_grandparent_admits_all_regardless_of_order() {
        let mut ops = vec![
            create_op("block:child", "block:parent"),
            create_op("block:parent", "block:gp"),
        ];
        let before = sink(&["block:gp"]);
        let withheld = retain_grounded_creates(&mut ops, &before);
        assert_eq!(withheld, 0);
        assert_eq!(kept_ids(&ops).len(), 2);
    }

    /// A non-`block:` sentinel parent (seed layout root) is always satisfiable.
    #[test]
    fn sentinel_parent_is_always_grounded() {
        let mut ops = vec![
            create_op("block:root", "layout:main"),
            create_op("block:leaf", "block:root"),
        ];
        let before = sink(&[]);
        let withheld = retain_grounded_creates(&mut ops, &before);
        assert_eq!(withheld, 0, "sentinel-rooted subtree must survive");
        assert_eq!(kept_ids(&ops).len(), 2);
    }

    /// Updates and deletes flow untouched; only ungrounded creates are
    /// withheld.
    #[test]
    fn non_creates_pass_through() {
        let mut update = holon_api::StorageEntity::new();
        update.insert("id".into(), Value::String("block:u".into()));
        let mut delete = holon_api::StorageEntity::new();
        delete.insert("id".into(), Value::String("block:d".into()));
        let mut ops = vec![
            ("update".to_string(), update),
            ("delete".to_string(), delete),
            create_op("block:orphan", "block:missing"),
        ];
        let before = sink(&[]);
        let withheld = retain_grounded_creates(&mut ops, &before);
        assert_eq!(withheld, 1);
        assert_eq!(ops.len(), 2);
        assert!(ops.iter().any(|(n, _)| n == "update"));
        assert!(ops.iter().any(|(n, _)| n == "delete"));
    }

    fn reparent_op(id: &str, parent: &str) -> (String, holon_api::StorageEntity) {
        let mut e = holon_api::StorageEntity::new();
        e.insert("id".into(), Value::String(id.to_string()));
        e.insert("parent_id".into(), Value::String(parent.to_string()));
        ("update".to_string(), e)
    }

    /// The cross-peer indent+join shape: an `indent` re-parents `fe-target`
    /// under `fe-blocked` while a concurrent `join_block` deletes `fe-blocked`.
    /// The merged tree still names the deleted block as the parent, so the
    /// update's FK target does not exist at COMMIT and the WHOLE batch rolls
    /// back — taking every co-batched row with it.
    #[test]
    fn an_update_reparenting_onto_a_block_absent_from_the_sink_is_withheld() {
        let mut ops = vec![
            create_op("block:receiver-root", "sentinel:no_parent"),
            reparent_op("block:fe-target", "block:fe-blocked"),
        ];
        let before = sink(&["block:journals"]);
        let withheld = retain_grounded_parent_updates(&mut ops, &before);
        assert_eq!(withheld, 1);
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].0, "create");
    }

    #[test]
    fn an_update_reparenting_onto_a_sink_block_is_kept() {
        let mut ops = vec![reparent_op("block:fe-target", "block:fe-parent")];
        let before = sink(&["block:fe-parent"]);
        assert_eq!(retain_grounded_parent_updates(&mut ops, &before), 0);
        assert_eq!(ops.len(), 1);
    }

    /// Creates precede every update in the emitted batch, so a parent this
    /// batch creates is a valid FK target for an update that follows it.
    #[test]
    fn an_update_reparenting_onto_a_block_this_batch_creates_is_kept() {
        let mut ops = vec![
            create_op("block:new-parent", "sentinel:no_parent"),
            reparent_op("block:fe-target", "block:new-parent"),
        ];
        let before = sink(&[]);
        assert_eq!(retain_grounded_parent_updates(&mut ops, &before), 0);
        assert_eq!(ops.len(), 2);
    }

    /// An update that changes content but not the parent carries no
    /// `parent_id`, and a non-`block:` parent (seed layout / sentinel) is
    /// always a valid target.
    /// The owed op is not lost by the withhold: once the parent it needs is in
    /// the sink, the SAME op survives the gate. That is what the next pass's
    /// full walk against sink truth re-emits — the withhold defers, it does not
    /// drop.
    #[test]
    fn a_withheld_update_survives_the_gate_once_its_parent_reaches_the_sink() {
        let op = reparent_op("block:fe-target", "block:fe-blocked");

        let mut before_parent_lands = vec![op.clone()];
        assert_eq!(
            retain_grounded_parent_updates(&mut before_parent_lands, &sink(&[])),
            1
        );
        assert!(before_parent_lands.is_empty());

        let mut after_parent_lands = vec![op];
        assert_eq!(
            retain_grounded_parent_updates(&mut after_parent_lands, &sink(&["block:fe-blocked"])),
            0,
            "the op the earlier pass withheld must be emittable once its parent row exists"
        );
        assert_eq!(after_parent_lands.len(), 1);
    }

    /// Both halves of the withhold contract, pinned as one rule each.
    ///
    /// Safety here rests on a single flag: a pass that withheld ops must NOT
    /// seed `live` from its own snapshot, because seeding records the withheld
    /// change as already projected and the next incremental pass then sees no
    /// difference — the sink keeps the stale row with no error anywhere. A
    /// future edit that "simplifies" the condition back to `after_settled`
    /// alone would strand ops silently, so the rule is a named function with
    /// its own test rather than an inline conjunction.
    #[test]
    fn a_pass_that_withheld_ops_reports_incomplete_and_may_not_seed_live() {
        assert_eq!(pass_outcome(0, true), ProjectionPass::Converged);
        assert_eq!(
            pass_outcome(3, true),
            ProjectionPass::Incomplete { withheld: 3 },
            "a withheld op is owed to the sink, so the pass did not converge"
        );
        assert_eq!(
            pass_outcome(0, false),
            ProjectionPass::Unsettled,
            "an unsettled walk feeds nothing, so the run loop must drive another pass"
        );

        assert!(
            may_seed_live(true, 0),
            "a settled pass that withheld nothing is exactly what seeds the base"
        );
        assert!(
            !may_seed_live(true, 1),
            "seeding after a withhold records the withheld op as projected — the next incremental \
             pass would then find no difference and the sink would keep the stale row forever"
        );
        assert!(
            !may_seed_live(false, 0),
            "an unsettled snapshot must not become the diff base"
        );
    }

    /// A withheld DELETE is owed to the sink too — once the projection is
    /// ARMED. It used to be counted only into a local variable that was logged
    /// and dropped, so `ProjectionPass` could never report it: the share
    /// backend's guard, whose whole subject is a prune-DELETE landing before
    /// shared descendants re-project, could not detect its own case.
    ///
    /// The unarmed half must stay OUT. An unarmed projection withholds deletes
    /// by design (the sink holds raw-inserted seed rows Loro has not mirrored
    /// yet) and its all-clear is `arm()`, not another pass — counting it would
    /// make every cold boot exhaust the retry budget, and the org path, which
    /// now fails on a still-incomplete flush, would fail the boot scan.
    #[test]
    fn a_withheld_delete_is_owed_once_armed_but_never_during_the_unarmed_boot_window() {
        assert!(
            withheld_deletes_are_owed(true),
            "an armed pass withholds deletes only on an unsettled snapshot, and that delete is \
             still owed to the sink"
        );
        assert!(
            !withheld_deletes_are_owed(false),
            "the unarmed boot window withholds deletes by design; its all-clear is arm(), so \
             counting it would fail every cold boot scan"
        );

        assert_eq!(
            pass_outcome(withheld_deletes_are_owed(true) as usize, true),
            ProjectionPass::Incomplete { withheld: 1 },
            "an armed pass that withheld a delete must not read as converged"
        );
        assert_eq!(
            pass_outcome(withheld_deletes_are_owed(false) as usize, true),
            ProjectionPass::Converged
        );
    }

    #[test]
    fn updates_without_a_block_parent_pass_through() {
        let mut content_only = holon_api::StorageEntity::new();
        content_only.insert("id".into(), Value::String("block:x".into()));
        content_only.insert("content".into(), Value::String("hi".into()));
        let mut ops = vec![
            ("update".to_string(), content_only),
            reparent_op("block:root", "sentinel:no_parent"),
        ];
        let before = sink(&[]);
        assert_eq!(retain_grounded_parent_updates(&mut ops, &before), 0);
        assert_eq!(ops.len(), 2);
    }
}

#[cfg(test)]
mod pass_retire_tests {
    //! `pass_retire` against a model: a block absent from the diff is
    //! unwritten; a content-only update equal to the pass's diff base up to
    //! edge whitespace changes nothing visible; anything else made a change
    //! or is owed to a later pass.

    use holon_api::EntityUri;
    use holon_api::latency_e2e::Retire;
    use proptest::prelude::*;

    use super::*;

    #[derive(Clone, Debug)]
    enum Op {
        Absent,
        /// Diffed, then withheld by a gate (unsettled delete, ungrounded
        /// create).
        Withheld,
        Update(&'static str),
        UpdateWithParent(&'static str),
        Create,
    }

    #[derive(Clone, Debug)]
    struct Row {
        before: &'static str,
        live: &'static str,
        op: Op,
    }

    fn id(i: usize) -> String {
        format!("block:b{i}")
    }

    fn rows(rows: &[Row], pick: fn(&Row) -> &'static str) -> HashMap<String, SnapshotBlock> {
        rows.iter()
            .enumerate()
            .map(|(i, r)| {
                let block = Block::new_text(
                    EntityUri::block(&format!("b{i}")),
                    EntityUri::no_parent(),
                    pick(r).to_string(),
                );
                (
                    id(i),
                    SnapshotBlock {
                        block,
                        sort_key: "A0".to_string(),
                    },
                )
            })
            .collect()
    }

    fn op(name: &str, i: usize, fields: &[(&str, &str)]) -> (String, holon_api::StorageEntity) {
        let mut e = holon_api::StorageEntity::new();
        e.insert("id".into(), Value::String(id(i)));
        for (k, v) in fields {
            e.insert((*k).into(), Value::String(v.to_string()));
        }
        (name.to_string(), e)
    }

    fn check(full: bool, case: &[Row]) {
        let before = rows(case, |r| r.before);
        let live = rows(case, |r| r.live);
        let mut ops = Vec::new();
        for (i, r) in case.iter().enumerate() {
            match r.op {
                Op::Absent => {}
                Op::Withheld => ops.push(op("create", i, &[("parent_id", "block:absent")])),
                Op::Update(c) => ops.push(op("update", i, &[("content", c)])),
                Op::UpdateWithParent(c) => {
                    ops.push(op("update", i, &[("content", c), ("parent_id", "block:p")]))
                }
                Op::Create => ops.push(op("create", i, &[("content", "x")])),
            }
        }
        let base = if full {
            PassBase::Full { before: &before }
        } else {
            PassBase::Incremental
        };
        let retire = pass_retire(base, &live, &ops);
        for (i, r) in case.iter().enumerate() {
            let base_content = if full { r.before } else { r.live };
            let expected = match r.op {
                Op::Absent => Some(Retire::Unwritten),
                Op::Update(c) if c.trim() == base_content.trim() => Some(Retire::NoVisibleChange),
                Op::Withheld | Op::Update(_) | Op::UpdateWithParent(_) | Op::Create => None,
            };
            assert_eq!(
                retire.reason(&id(i)),
                expected,
                "full={full} block {i}: {r:?}"
            );
        }
        assert_eq!(retire.reason("block:never-diffed"), Some(Retire::Unwritten));
    }

    fn content() -> impl Strategy<Value = &'static str> {
        prop::sample::select(vec!["C0", " C0", "C0 ", "C1", " C1"])
    }

    fn row() -> impl Strategy<Value = Row> {
        let op = prop_oneof![
            Just(Op::Absent),
            Just(Op::Withheld),
            content().prop_map(Op::Update),
            content().prop_map(Op::UpdateWithParent),
            Just(Op::Create),
        ];
        (content(), content(), op).prop_map(|(before, live, op)| Row { before, live, op })
    }

    #[test]
    fn a_pass_retires_a_block_only_when_its_diff_base_shows_no_change() {
        let examples = [
            // A full pass after a non-seeding one: `live` still holds the old
            // content the update returns to, the sink does not.
            (
                true,
                vec![Row {
                    before: "C1",
                    live: " C0",
                    op: Op::Update("C0"),
                }],
            ),
            // A withheld orphan create is owed to a later pass.
            (
                true,
                vec![Row {
                    before: "C0",
                    live: "C0",
                    op: Op::Withheld,
                }],
            ),
        ];
        for (full, case) in &examples {
            check(*full, case);
        }
        proptest::test_runner::TestRunner::default()
            .run(
                &(any::<bool>(), prop::collection::vec(row(), 0..6)),
                |(full, case)| {
                    check(full, &case);
                    Ok(())
                },
            )
            .unwrap();
    }
}
