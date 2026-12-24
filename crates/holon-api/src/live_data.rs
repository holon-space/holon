//! CDC-aware self-updating collection keyed by entity ID.
//!
//! Uses `futures_signals::signal_map::MutableBTreeMap` for reactive storage:
//! change events are broadcast natively as `MapDiff` values — no separate
//! version channel needed.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use anyhow::Result;
use futures_signals::signal_map::MutableBTreeMap;
use futures_signals::signal_map::MutableBTreeMapEntries;
use futures_signals::signal_map::MutableBTreeMapLockRef;
use futures_signals::signal_map::MutableSignalMap;
use tokio::sync::Notify;

use crate::Change;
use crate::StorageEntity;
use crate::Value;
use crate::delivery_ledger::DeliveryLedger;
use crate::delivery_ledger::DemuxId;
use crate::delivery_ledger::Seq;
use crate::delivery_ledger::ViewKey;

pub mod group_by;
pub mod home_by;
pub mod supervision;

/// Pull `_rowid` (set by `process_cdc_event`) out of a row's data, if present.
fn extract_rowid(data: &StorageEntity) -> Option<String> {
    match data.get("_rowid")? {
        Value::String(s) => Some(s.clone()),
        Value::Integer(i) => Some(i.to_string()),
        _ => None,
    }
}

/// A live, CDC-driven collection of items keyed by entity ID.
///
/// `T` is the item type. Items are parsed from `StorageEntity` (HashMap<String,
/// Value>) via the `parse_fn` provided at construction.
/// CDC events (Created/Updated/Deleted) are applied incrementally.
///
/// Change notifications are emitted reactively via `MutableBTreeMap`'s signal
/// map. Consumers can subscribe via [`signal_map()`](Self::signal_map) for
/// push-based cache invalidation.
///
/// Both `id_fn` and `parse_fn` return `Result` — if they fail, it's a
/// programming error (wrong table, schema mismatch) and should be loud, not
/// silently swallowed.
type IdFn = Box<dyn Fn(&StorageEntity) -> Result<String> + Send + Sync>;
type ParseFn<T> = Box<dyn Fn(&StorageEntity) -> Result<T> + Send + Sync>;

pub struct LiveData<T: Clone + Send + Sync + 'static> {
    items: MutableBTreeMap<String, Arc<T>>,
    id_fn: IdFn,
    parse_fn: ParseFn<T>,
    /// Highest `BatchMetadata.seq` this mirror has applied via `subscribe`'s
    /// CDC stream. Tests use this with `cdc_emitted_watermark()` to wait for
    /// the mirror to catch up — see `wait_for_seq`. `0` until the first
    /// CDC batch is applied (initial-load rows don't carry a seq).
    last_consumed_seq: Arc<AtomicU64>,
    /// Signalled after every `last_consumed_seq` advance so `wait_for_seq`
    /// can wake immediately instead of polling on a 1ms timer.
    seq_advanced: Arc<Notify>,
    /// Signalled after *any* mutation of `items` — CDC `apply_changes`,
    /// the `subscribe` actor, and the optimistic `insert` bypass alike.
    /// `wait_until` waits on this so it wakes regardless of how the awaited
    /// rows arrived (unlike `seq_advanced`, which fires only for seq-tagged
    /// CDC batches).
    items_changed: Arc<Notify>,
    /// Maps Turso's internal `rowid` (strings, populated from `_rowid` in
    /// CDC `data`) to the user-defined key produced by `id_fn`.
    ///
    /// Why: matview rows without an `id` column (e.g. `focus_roots`,
    /// `block_tags`) make `process_cdc_event` fall back to `change.id`
    /// (the rowid) for `Change::Deleted.id`, while `Created/Updated`
    /// events flow through the user's `id_fn` which usually computes a
    /// composite key from the row data. Without this map the delete
    /// would silently miss the existing entry, leaving the LiveData
    /// stale relative to its underlying matview — exactly the
    /// `right_sidebar` `focus_roots` flake after `NavigateBack`.
    rowid_to_key: Mutex<HashMap<String, String>>,
    /// Per-key trace contexts of the CDC batches that last touched a key, for
    /// consumers that run on their own task and so cannot see the applying
    /// span. The `futures-signals` map between them carries values only, so a
    /// downstream projection (org write-back) has no other way to name the
    /// interaction it serves.
    ///
    /// Written before the keys reach the signal map, so a consumer woken by
    /// the signal always finds the provenance already there.
    provenance: Mutex<HashMap<String, Vec<crate::streaming::BatchTraceContext>>>,
    /// Runs with the key of every delete just before it is applied, while the
    /// map is still write-locked, so no reader sees the removal before the
    /// hook ran.
    on_delete: OnceLock<DeleteHook>,
}

type DeleteHook = Box<dyn Fn(&str) + Send + Sync>;

/// Keys retained in [`LiveData::provenance`] before the log is dropped whole.
///
/// Only mirrors whose rows carry `_change_origin` record anything, and the
/// only consumer drains per key on every diff, so the steady state is a
/// handful of entries; reaching the cap means the consumer is gone and the
/// log would otherwise grow for the life of the process.
const PROVENANCE_MAX_KEYS: usize = 4096;

impl<T: Clone + Send + Sync + 'static> LiveData<T> {
    pub fn new(
        initial_rows: Vec<StorageEntity>,
        id_fn: impl Fn(&StorageEntity) -> Result<String> + Send + Sync + 'static,
        parse_fn: impl Fn(&StorageEntity) -> Result<T> + Send + Sync + 'static,
    ) -> Arc<Self> {
        let mut items = BTreeMap::new();
        let mut rowid_to_key: HashMap<String, String> = HashMap::new();
        for row in initial_rows {
            let id = (id_fn)(&row).expect("id_fn failed on initial row");
            let parsed = (parse_fn)(&row).expect("parse_fn failed on initial row");
            // Initial rows from `MatviewManager::query_view` carry `_rowid`
            // when it's available; record so subsequent CDC `Delete` events
            // (keyed by rowid for matviews without an `id` column) can find
            // the right entry to remove. Rows without `_rowid` (e.g. tables
            // where the entity id matches the user key directly) just skip
            // — the direct id removal in `apply_changes` handles them.
            if let Some(rowid) = extract_rowid(&row) {
                rowid_to_key.insert(rowid, id.clone());
            }
            items.insert(id, Arc::new(parsed));
        }

        Arc::new(Self {
            items: MutableBTreeMap::with_values(items),
            id_fn: Box::new(id_fn),
            parse_fn: Box::new(parse_fn),
            last_consumed_seq: Arc::new(AtomicU64::new(0)),
            seq_advanced: Arc::new(Notify::new()),
            items_changed: Arc::new(Notify::new()),
            rowid_to_key: Mutex::new(rowid_to_key),
            provenance: Mutex::new(HashMap::new()),
            on_delete: OnceLock::new(),
        })
    }

    /// Install the hook that runs for every CDC delete this mirror applies,
    /// before the removal is observable. It also runs for a key the mirror
    /// never held (a row refused at load). A mirror has one hook, and it must
    /// be installed before [`Self::subscribe`]: a later install panics.
    pub fn on_delete(&self, hook: impl Fn(&str) + Send + Sync + 'static) {
        assert!(
            self.on_delete.set(Box::new(hook)).is_ok(),
            "LiveData already has a delete hook, or is already subscribed"
        );
    }

    /// A panicking hook must not unwind the `subscribe` actor (the
    /// Created/Updated arm of `apply_changes_with_origins` says why).
    fn run_delete_hook(&self, key: &str) {
        if let Some(hook) = self.on_delete.get() {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook(key))).is_err() {
                tracing::error!(
                    "LiveData: delete hook panicked on key={key} — the delete is applied \
                     and the feed stays alive (degraded)"
                );
            }
        }
    }

    /// Highest CDC `seq` this mirror has applied. `0` means "no CDC batch
    /// applied yet" (initial-load rows are not seq-tagged).
    pub fn consumed_seq(&self) -> u64 {
        self.last_consumed_seq.load(Ordering::SeqCst)
    }

    /// Wait until this mirror is *quiescent* — no new CDC batch has been
    /// applied for `quiet_for`. Bounded by an overall `timeout`.
    ///
    /// Why not `wait_for_seq(target)` against `cdc_emitted_watermark()`? That
    /// API is fundamentally mismatched: `cdc_emitted_watermark` is a global
    /// counter incremented by *every* matview's batches, but each mirror only
    /// sees its own matview's batches (filtered by the `MatviewManager` demux).
    /// So a mirror's `consumed_seq` only reaches the global watermark by
    /// coincidence — every wait timed out (verified by trace 2026-05-19).
    ///
    /// Quiescence is what callers actually need: "the mirror has drained
    /// everything pending for its source." `apply_changes` calls
    /// `notify_waiters` after every successful batch, so we reset the
    /// quiet-deadline each time the notify fires and only return when the
    /// silence has lasted `quiet_for`.
    ///
    /// Returns silently if the overall `timeout` fires — callers treat that
    /// as a probe failure, not a hard fault.
    #[tracing::instrument(
        name = "live_data.wait_for_quiescent",
        skip_all,
        fields(
            quiet_for_ms = quiet_for.as_millis() as u64,
            timeout_ms = timeout.as_millis() as u64,
            batches_seen = tracing::field::Empty,
            final_seq = tracing::field::Empty,
            timed_out = tracing::field::Empty,
        )
    )]
    pub async fn wait_for_quiescent(
        &self,
        quiet_for: std::time::Duration,
        timeout: std::time::Duration,
    ) {
        let span = tracing::Span::current();
        let overall = tokio::time::sleep(timeout);
        tokio::pin!(overall);
        let mut batches_seen: u64 = 0;
        loop {
            // Arm the notification BEFORE the seq snapshot so a notify
            // landing between snapshot and await still wakes us.
            let notified = self.seq_advanced.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let quiet = tokio::time::sleep(quiet_for);
            tokio::pin!(quiet);
            tokio::select! {
                _ = &mut notified => {
                    batches_seen += 1;
                    // Loop and re-arm; another batch may be inbound.
                }
                _ = &mut quiet => {
                    span.record("batches_seen", batches_seen);
                    span.record("final_seq", self.consumed_seq());
                    span.record("timed_out", false);
                    return;
                }
                _ = &mut overall => {
                    span.record("batches_seen", batches_seen);
                    span.record("final_seq", self.consumed_seq());
                    span.record("timed_out", true);
                    return;
                }
            }
        }
    }

    /// Wait until `predicate` holds over the current item snapshot, or until
    /// `timeout` elapses. Returns `true` if the predicate was satisfied,
    /// `false` on timeout.
    ///
    /// This is the **positional** catch-up primitive: unlike
    /// [`wait_for_quiescent`](Self::wait_for_quiescent), which returns once the
    /// CDC stream has merely gone *quiet*, `wait_until` returns only once the
    /// caller's condition is observed in the data. That distinction is
    /// load-bearing for the block-sync cache wait it replaces
    /// (`wait_for_cache_caught_up`): a quiescence-only wait can return *before*
    /// the projection that produces the awaited rows has even begun (a
    /// momentary lull), reintroducing the stale-cache re-render race. A
    /// predicate over block presence/count cannot return early.
    ///
    /// The notification is armed BEFORE the snapshot so a CDC batch landing
    /// between the predicate check and the await still wakes us (no lost
    /// wakeup), mirroring `wait_for_quiescent`.
    pub async fn wait_until<F>(&self, mut predicate: F, timeout: std::time::Duration) -> bool
    where
        F: FnMut(&BTreeMap<String, Arc<T>>) -> bool,
    {
        let overall = tokio::time::sleep(timeout);
        tokio::pin!(overall);
        loop {
            // Arm the notification BEFORE reading so a mutation applied between
            // the read and the await is not missed.
            let notified = self.items_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if predicate(&self.items.lock_ref()) {
                return true;
            }

            tokio::select! {
                _ = &mut notified => {
                    // A new batch landed; re-check the predicate.
                }
                _ = &mut overall => {
                    // Final check in case the predicate became true exactly as
                    // the deadline fired.
                    return predicate(&self.items.lock_ref());
                }
            }
        }
    }

    /// Read the current snapshot. Returns a guard — hold briefly.
    ///
    /// The guard `Deref`s to `BTreeMap<String, Arc<T>>`, so callers can use
    /// `.get(&key)`, `.values()`, `.len()`, etc. directly.
    pub fn read(&self) -> MutableBTreeMapLockRef<'_, String, Arc<T>> {
        self.items.lock_ref()
    }

    /// Get a reactive signal map that emits `MapDiff` on every change.
    ///
    /// The signal emits an initial `MapDiff::Replace` with all current entries,
    /// followed by `MapDiff::Insert` / `MapDiff::Update` / `MapDiff::Remove`
    /// for each subsequent change.
    ///
    /// Use `SignalMapExt::for_each` (or `SignalMapExt::key_cloned`) to
    /// react to changes in a background task.
    pub fn signal_map(&self) -> MutableSignalMap<String, Arc<T>> {
        self.items.signal_map_cloned()
    }

    /// The same items as an ordered `SignalVec`, in key order.
    ///
    /// Widgets consume `VecDiff`, mirrors store a keyed map; this is the one
    /// bridge between them. The key produced by `id_fn` is the sort key, so a
    /// named source that wants a different display order must encode it in the
    /// key (the `focus_roots` mirror does exactly that with
    /// `"{region}\u{1F}{root_id}"`).
    pub fn entries_signal_vec(&self) -> MutableBTreeMapEntries<String, Arc<T>> {
        self.items.entries_cloned()
    }

    /// A mirror with no storage behind it — the holder itself is the
    /// authority, and [`insert`](Self::insert) / [`remove`](Self::remove) are
    /// the only ways in.
    ///
    /// [`new`](Self::new) is for a matview mirror, where rows arrive as
    /// `StorageEntity` and the two parse functions are that boundary. A holder
    /// written directly has no such boundary; giving it parse functions it can
    /// never legitimately reach would invite a `subscribe` that silently did
    /// the wrong thing, so they refuse instead.
    pub fn in_memory() -> AuthoredLiveData<T> {
        AuthoredLiveData(Self::new(
            Vec::new(),
            |_| {
                anyhow::bail!(
                    "this LiveData has no storage behind it — nothing can be ingested into it"
                )
            },
            |_| {
                anyhow::bail!(
                    "this LiveData has no storage behind it — nothing can be ingested into it"
                )
            },
        ))
    }

    /// Drop `key`, reporting whether it was there.
    ///
    /// The counterpart of [`insert`](Self::insert) for a directly-written
    /// holder. Returning the answer rather than swallowing it lets the caller
    /// avoid broadcasting a removal that removed nothing — a phantom clear
    /// tells a subscriber a condition ended that was never in effect.
    pub fn remove(&self, key: &str) -> bool {
        let existed = self.items.lock_mut().remove(&key.to_string()).is_some();
        if existed {
            self.items_changed.notify_waiters();
        }
        existed
    }

    /// Insert or update an item directly (bypasses CDC).
    ///
    /// Use this for optimistic cache updates after a write to ensure
    /// the LiveData is immediately consistent, without waiting for the
    /// CDC roundtrip through matview → stream → apply_changes.
    pub fn insert(&self, key: String, value: Arc<T>) {
        self.items.lock_mut().insert_cloned(key, value);
        self.items_changed.notify_waiters();
    }

    /// Apply a batch of CDC changes incrementally.
    pub fn apply_changes(&self, changes: Vec<Change<StorageEntity>>) {
        self.apply_changes_with_origins(changes, &[]);
    }

    /// Apply a batch and record `origins` as the provenance of every key the
    /// batch upserts, for [`take_provenance`](Self::take_provenance).
    ///
    /// `origins` is the batch's writing contexts — the parent first, the
    /// consolidated writers past it after (ruling D3.a). An empty slice
    /// records nothing: a mirror whose projection drops `_change_origin`
    /// has no provenance to offer and must not fabricate one.
    pub fn apply_changes_with_origins(
        &self,
        changes: Vec<Change<StorageEntity>>,
        origins: &[crate::streaming::BatchTraceContext],
    ) {
        let applied_any = !changes.is_empty();
        let mut lock = self.items.lock_mut();
        let mut rowid_map = self
            .rowid_to_key
            .lock()
            .expect("rowid_to_key mutex poisoned");
        // Held across the loop so every key's provenance is in place before
        // the signal map publishes it — the consumer wakes on that publish.
        let mut provenance = (!origins.is_empty())
            .then(|| self.provenance.lock().expect("provenance mutex poisoned"));
        for change in changes {
            match change {
                Change::Created { data, .. } | Change::Updated { data, .. } => {
                    // A single un-keyable / un-parseable CDC row must NOT kill
                    // the whole live feed. This runs on the detached
                    // `subscribe` actor task, so an `.expect()` panic here
                    // unwinds ONLY that task — tokio swallows it, the CDC
                    // stream is never drained again, and every downstream
                    // mirror (org write-back, link indexer, the ViewModel)
                    // silently freezes with no banner (BugFunnel row 24:
                    // "feed DIES silently mid-session, app looks healthy").
                    // That is the "silently degrades to look fine" anti-pattern
                    // this repo forbids. Fail LOUD (ERROR — captured by
                    // `inv-no-observed-errors` and visible in prod logs) and
                    // DROP just this row, keeping the feed alive for every
                    // subsequent good row (disclosed degradation).
                    let id = match (self.id_fn)(&data) {
                        Ok(id) => id,
                        Err(e) => {
                            tracing::error!(
                                "LiveData: id_fn failed on a CDC row — DROPPING this row \
                                 and keeping the feed alive (degraded): {e:#}; row={data:?}"
                            );
                            continue;
                        }
                    };
                    let parsed = match (self.parse_fn)(&data) {
                        Ok(parsed) => parsed,
                        Err(e) => {
                            tracing::error!(
                                "LiveData: parse_fn failed on CDC row id={id} — DROPPING \
                                 this row and keeping the feed alive (degraded): {e:#}"
                            );
                            continue;
                        }
                    };
                    if let Some(rowid) = extract_rowid(&data) {
                        rowid_map.insert(rowid, id.clone());
                    }
                    if let Some(log) = provenance.as_deref_mut() {
                        if log.len() >= PROVENANCE_MAX_KEYS && !log.contains_key(&id) {
                            tracing::warn!(
                                keys = log.len(),
                                "LiveData: provenance log hit its cap — nothing is draining it, \
                                 so write-back spans lose their link to the writing interaction \
                                 until a consumer reconnects"
                            );
                            log.clear();
                        }
                        log.insert(id.clone(), origins.to_vec());
                    }
                    lock.insert_cloned(id, Arc::new(parsed));
                }
                Change::Deleted { id, .. } => {
                    // For matviews without an `id` column, `process_cdc_event`
                    // sets `Change::Deleted.id` to the rowid string —
                    // `id_fn`'s composite key never matches that. Try direct
                    // removal first (the entity-id case), then fall back to
                    // the rowid → user-key map populated by Created/Updated.
                    if let Some(log) = provenance.as_deref_mut() {
                        let key = rowid_map.get(&id).cloned().unwrap_or_else(|| id.clone());
                        log.insert(key, origins.to_vec());
                    }
                    let key = if lock.contains_key(&id) {
                        id.clone()
                    } else {
                        rowid_map.get(&id).cloned().unwrap_or_else(|| id.clone())
                    };
                    self.run_delete_hook(&key);
                    if lock.remove(&id).is_some() {
                        // Direct match — drop any rowid mapping that pointed
                        // at this user key so the map doesn't grow stale.
                        rowid_map.retain(|_, v| v != &id);
                    } else if let Some(user_key) = rowid_map.remove(&id) {
                        lock.remove(&user_key);
                    }
                }
                Change::FieldsChanged { entity_id, .. } => {
                    // FieldsChanged is never produced for LiveData-backed
                    // matviews; its arrival signals an upstream defect. Surface
                    // it LOUDLY, but do not `panic!` — this actor is detached,
                    // so a panic here would silently kill the whole feed (see
                    // the Created/Updated arm above, BugFunnel row 24) instead
                    // of just flagging the bad change.
                    tracing::error!(
                        "LiveData: unexpected FieldsChanged for {entity_id} — ignoring \
                         this change and keeping the feed alive (upstream defect)"
                    );
                }
            }
        }
        drop(provenance);
        drop(rowid_map);
        drop(lock);
        if applied_any {
            self.items_changed.notify_waiters();
        }
    }

    /// Read, without consuming, the trace contexts of the batch that last
    /// touched `key`.
    ///
    /// For stages that run BEFORE the projection consuming the diff — the home
    /// authority reads a block to place it, then the write-back pass renders
    /// it. The pass is the one that takes.
    pub fn provenance_for(&self, key: &str) -> Vec<crate::streaming::BatchTraceContext> {
        self.provenance
            .lock()
            .expect("provenance mutex poisoned")
            .get(key)
            .cloned()
            .unwrap_or_default()
    }

    /// Take the trace contexts of the batch that last touched `key`, if the
    /// mirror behind it carries `_change_origin`.
    ///
    /// Draining: a projection attributes each diff once, and a key that is
    /// re-read without a new batch has no interaction left to name.
    pub fn take_provenance(&self, key: &str) -> Vec<crate::streaming::BatchTraceContext> {
        self.provenance
            .lock()
            .expect("provenance mutex poisoned")
            .remove(key)
            .unwrap_or_default()
    }

    /// Spawn a background task that listens to the CDC stream and applies
    /// changes.
    ///
    /// Each batch's `metadata.seq` is recorded after `apply_changes` returns,
    /// so callers can `wait_for_seq` until the mirror has caught up to a
    /// specific CDC watermark.
    ///
    /// `source_name` should identify the underlying table/matview (e.g.
    /// "block", "focus_roots") so traces can tell mirrors apart when one
    /// stops draining.
    pub fn subscribe<C, S>(self: &Arc<Self>, source_name: &'static str, mut stream: S)
    where
        C: Into<Change<StorageEntity>> + Send + 'static,
        S: tokio_stream::Stream<Item = crate::streaming::BatchWithMetadata<C>>
            + Send
            + Unpin
            + 'static,
    {
        use tracing::Instrument;
        self.on_delete.get_or_init(|| Box::new(|_| {}));
        let live = Arc::clone(self);
        let feed = crate::latency_e2e::Feed::fresh();
        let actor_span =
            tracing::info_span!(parent: None, "live_data.subscribe_actor", source = source_name);
        let actor = async move {
            use tokio_stream::StreamExt;
            let mut batches_seen: u64 = 0;
            loop {
                let next = async { stream.next().await }
                    .instrument(tracing::info_span!(
                        "live_data.stream_next",
                        source = source_name,
                    ))
                    .await;
                let Some(batch) = next else {
                    tracing::warn!(
                        source = source_name,
                        batches_seen,
                        last_seq = live.last_consumed_seq.load(Ordering::SeqCst),
                        "LiveData stream ended — actor exiting"
                    );
                    return;
                };
                batches_seen += 1;
                let received_at = std::time::Instant::now();
                let seq = batch.metadata.seq;
                // The actor outlives every interaction, so its own span is a
                // root. Applying a batch belongs to the interaction that WROTE
                // it: parent to the context the batch carried across the CDC
                // hop, so the `stage="rows"` event below joins that trace.
                let apply_span = tracing::info_span!(
                    parent: None,
                    "live_data.apply_batch",
                    source = source_name,
                    seq,
                );
                // The batch consolidates whatever landed in one commit window,
                // so it routinely serves several writers. The same contexts go
                // to the mirror, so a projection running on its own task can
                // name them too.
                let origins: Vec<crate::streaming::BatchTraceContext> = batch
                    .metadata
                    .trace_context
                    .iter()
                    .chain(batch.metadata.linked_contexts.iter())
                    .cloned()
                    .collect();
                let contexts = crate::streaming::BatchTraceContext::resolve_all(&origins);
                if !contexts.is_empty() {
                    crate::streaming::BatchTraceContext::attribute(
                        &apply_span,
                        &contexts,
                        "live_data.apply_batch",
                    );
                }
                let _apply_guard = apply_span.enter();
                let changes: Vec<Change<StorageEntity>> =
                    batch.inner.items.into_iter().map(Into::into).collect();
                let change_count = changes.len();
                // Entities this batch makes visible, each tagged with the
                // observable it is — feeds the e2e interaction-latency
                // correlator AFTER apply below.
                let touched = crate::latency_e2e::touched_entities(source_name, &changes);
                let t_rows = std::time::Instant::now();
                // Falsification hook for the latency-SLO gate: disarmed in
                // every real run, armed only by `latency_slo_gate.rs` to prove
                // its rungs can go red.
                //
                // Scaled by the batch's row count, so the armed delay models a
                // pipeline where each WRITE costs more. A flat per-batch sleep
                // does not: CDC delivers many rows per batch, so it barely
                // moves a per-write throughput measurement — the slowed arm
                // once measured FASTER than the clean one.
                #[cfg(feature = "slo-fault-injection")]
                if let Some(d) = crate::latency_slo::fault_injection::delivery_delay() {
                    std::thread::sleep(d * change_count.max(1) as u32);
                }
                live.apply_changes_with_origins(changes, &origins);
                crate::latency_e2e::rows_delivered(
                    source_name,
                    feed,
                    received_at,
                    touched.iter().map(|(id, obs)| (id.as_str(), *obs)),
                    &origins,
                );
                if seq > 0 {
                    live.last_consumed_seq.store(seq, Ordering::SeqCst);
                    live.seq_advanced.notify_waiters();
                }
                tracing::trace!(
                    source = source_name,
                    seq,
                    changes = change_count,
                    "LiveData batch applied"
                );
                // Latency stage (projection->rows): a CDC batch from the
                // matview lands and the reactive mirror applies it — the point
                // at which a projected change becomes visible to the view model
                // / widgets (final GPU paint excluded). Greppable via
                // target="holon_latency".
                if change_count > 0 {
                    tracing::info!(
                        target: "holon_latency",
                        stage = "rows",
                        source = source_name,
                        rows = change_count,
                        seq,
                        ms = t_rows.elapsed().as_millis() as u64,
                        "holon_latency",
                    );
                }
            }
        };
        tokio::spawn(actor.instrument(actor_span));
    }
}

/// The shared convergent block feed (`LiveData<Block>` over the block
/// matview's CDC stream at the composition root). Built once and shared by
/// every downstream sink that needs it (the Loro→SQL controller keeps it
/// alive; the link indexer drives `block_link` off it; the org controller's
/// re-render resolver reads it). A newtype so DI hands back the inner `Arc`
/// cleanly (`LiveData::new` already returns an `Arc`). Available in both
/// modes — the backing matview exists with or without Loro.
pub struct BlockFeed(pub Arc<LiveData<crate::block::Block>>);

/// The one consumer whose applies the [`BlockFeed`] subscription reports to
/// the delivery ledger. Provided only where that consumer is built: a
/// reporting cursor nobody applies through owes forever.
pub struct BlockFeedConsumer(pub Arc<DeliveryCursor>);

/// An owed child of a [`DeliveryCursor`]. Its parent stops owing the child's
/// batches when this handle drops, even while a router still holds the cursor
/// of a subscription it has not yet found closed.
#[derive(Debug)]
pub struct OwedChild(Arc<DeliveryCursor>);

impl OwedChild {
    pub fn cursor(&self) -> &Arc<DeliveryCursor> {
        &self.0
    }
}

impl Drop for OwedChild {
    fn drop(&mut self) {
        let parent = self.0.parent.as_ref().expect("an owed child has a parent");
        parent
            .children
            .lock()
            .expect("children mutex")
            .retain(|c| !std::ptr::eq(c.as_ptr(), Arc::as_ptr(&self.0)));
        let mut root = parent;
        while let Some(up) = &root.parent {
            root = up;
        }
        if let Some(wake) = root.release_wake.get() {
            wake.send_modify(|n| *n += 1);
        }
    }
}

/// One CDC subscription's progress: the last batch `seq` routed to it, and
/// the last one its consumer applied.
#[derive(Debug, Default)]
pub struct DeliveryCursor {
    sent: AtomicU64,
    applied: AtomicU64,
    taken: std::sync::atomic::AtomicBool,
    /// Set on an owed child: its batches reach the parent's consumer, so the
    /// parent's `applied` is the child's.
    parent: Option<Arc<DeliveryCursor>>,
    children: std::sync::Mutex<Vec<std::sync::Weak<DeliveryCursor>>>,
    /// The seq this cursor was sent when its subscriber's re-query failed,
    /// and why.
    requery_failure: std::sync::Mutex<Option<(u64, String)>>,
    /// The change counter of the ledger this cursor reports to.
    ledger_changed: std::sync::OnceLock<Arc<tokio::sync::watch::Sender<u64>>>,
    /// Bumped on a root cursor when an owed child below it drops: the debt
    /// it releases moves no seq a waiter could see.
    release_wake: std::sync::OnceLock<tokio::sync::watch::Sender<u64>>,
}

impl DeliveryCursor {
    /// Wake `wake`'s receivers whenever an owed child of this root cursor
    /// drops.
    pub fn wake_on_release(&self, wake: tokio::sync::watch::Sender<u64>) {
        assert!(self.parent.is_none(), "only a root cursor wakes on release");
        assert!(
            self.release_wake.set(wake).is_ok(),
            "a cursor wakes one receiver set on release"
        );
    }

    /// A cursor whose routed batches this one owes while the returned handle
    /// lives, until this cursor's consumer applies through them.
    pub fn owed_child(self: &Arc<Self>) -> OwedChild {
        let child = Arc::new(Self {
            parent: Some(self.clone()),
            ..Self::default()
        });
        self.children
            .lock()
            .expect("children mutex")
            .push(Arc::downgrade(&child));
        OwedChild(child)
    }

    fn live_children(&self) -> Vec<Arc<Self>> {
        let children = self.children.lock().expect("children mutex");
        children
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .collect()
    }

    pub fn sent(&self) -> u64 {
        self.sent.load(Ordering::Acquire)
    }

    /// The highest seq routed to this cursor or to a live owed child.
    pub fn sent_with_children(&self) -> u64 {
        self.live_children()
            .iter()
            .map(|child| child.sent())
            .fold(self.sent(), u64::max)
    }

    pub fn applied(&self) -> u64 {
        match &self.parent {
            Some(parent) => parent.applied(),
            None => self.applied.load(Ordering::Acquire),
        }
    }

    /// Some batch routed to this cursor or a live owed child is not applied.
    pub fn is_lagging(&self) -> bool {
        self.applied() < self.sent_with_children()
    }

    /// The subscriber failed to re-query what it was sent so far; it owes
    /// that until it applies through it.
    pub fn requery_failed(&self, cause: String) {
        *self.requery_failure.lock().expect("requery failure mutex") = Some((self.sent(), cause));
    }

    /// Feeds this cursor to `ledger` as view `key`. Unless `primed`, the view
    /// has applied nothing yet.
    pub fn feed(&self, ledger: &mut DeliveryLedger, key: ViewKey, primed: bool) {
        // Read before `sent`: the failure's seq is never above a later `sent`.
        let failure = self
            .requery_failure
            .lock()
            .expect("requery failure mutex")
            .clone();
        if let Some((at, cause)) = failure {
            ledger.sent(key.clone(), Seq(at));
            ledger.requery_failed(key.clone(), cause);
        }
        ledger.sent(key.clone(), Seq(self.sent_with_children()));
        if primed {
            ledger.applied(key, Seq(self.applied()));
        }
    }

    /// Whether a subscription took this cursor through [`reporting_cursor`],
    /// i.e. something routes batches to it.
    pub fn is_taken(&self) -> bool {
        self.taken.load(Ordering::Acquire)
    }

    /// Called by the router before it hands the subscriber batch `seq`.
    pub fn routed(&self, seq: u64) {
        self.sent.fetch_max(seq, Ordering::Release);
    }

    /// Called by the consumer once batch `seq` is applied.
    pub fn applied_through(&self, seq: u64) {
        assert!(
            self.parent.is_none(),
            "an owed child's batches are applied through its parent"
        );
        self.applied.fetch_max(seq, Ordering::Release);
        if let Some(changed) = self.ledger_changed.get() {
            changed.send_modify(|n| *n += 1);
        }
    }

    /// Bump `changed` after each apply: the ledger fed by this cursor changed.
    pub fn reports_changes_to(&self, changed: &Arc<tokio::sync::watch::Sender<u64>>) {
        let set = self.ledger_changed.get_or_init(|| changed.clone());
        assert!(
            Arc::ptr_eq(set, changed),
            "a delivery cursor reports to one ledger"
        );
    }

    /// Called by the router for a batch that holds nothing for this
    /// subscriber: a caught-up subscriber is settled through it too. An owed
    /// child owes nothing for it, so it stays as it is.
    pub fn skipped(&self, seq: u64) {
        // Safe without a lock: the consumer only applies seqs up to `sent`,
        // and the router is the only writer of `sent`.
        if self.parent.is_none() && !self.is_lagging() {
            self.sent.fetch_max(seq, Ordering::Release);
            self.applied.fetch_max(seq, Ordering::Release);
        }
    }
}

/// The routed seq of every router that hands CDC batches to subscriptions. A
/// router counts while the handle [`Self::add`] returned lives.
#[derive(Debug, Default)]
pub struct Routers(std::sync::Mutex<Vec<std::sync::Weak<AtomicU64>>>);

impl Routers {
    /// A router that has routed every batch through `routed`.
    pub fn add(&self, routed: u64) -> Arc<AtomicU64> {
        let router = Arc::new(AtomicU64::new(routed));
        self.0
            .lock()
            .expect("routers mutex")
            .push(Arc::downgrade(&router));
        router
    }

    /// Feeds every live router to `ledger`; returns how many there were.
    pub fn feed(&self, ledger: &mut DeliveryLedger) -> usize {
        let mut routers = self.0.lock().expect("routers mutex");
        routers.retain(|r| r.strong_count() > 0);
        let live: Vec<Arc<AtomicU64>> = routers.iter().filter_map(|r| r.upgrade()).collect();
        for router in &live {
            ledger.routed(
                DemuxId(Arc::as_ptr(router) as usize as u64),
                Seq(router.load(Ordering::Acquire)),
            );
        }
        live.len()
    }
}

/// The engine batches a row set has applied, routed on to the consumers that
/// turn its rows into what the UI shows: each consumer owes the batch until it
/// reports it applied.
pub struct RowDelivery {
    label: String,
    state: futures_signals::signal::Mutable<Delivered>,
    in_batch: AtomicBool,
    consumers: Mutex<Vec<std::sync::Weak<DeliveryCursor>>>,
}

/// How many batches a row set applied, and the highest seq among them. A
/// snapshot batch can carry seq 0, so only the count tells two batches apart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Delivered {
    pub batches: u64,
    pub seq: u64,
}

impl RowDelivery {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            state: futures_signals::signal::Mutable::new(Delivered::default()),
            in_batch: AtomicBool::new(false),
            consumers: Mutex::new(Vec::new()),
        }
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    /// The highest seq the row set applied. Every row diff of that batch was
    /// emitted before this reads it.
    pub fn seq(&self) -> u64 {
        self.state.get().seq
    }

    /// Every row diff of the batches counted here was emitted before this
    /// reads it.
    pub fn delivered_so_far(&self) -> Delivered {
        self.state.get()
    }

    /// The rows of a batch follow; [`Self::delivered`] ends it.
    pub fn begin(&self) {
        self.in_batch.store(true, Ordering::Release);
    }

    /// The rows can hold a part of a batch that is not counted yet.
    pub fn in_batch(&self) -> bool {
        self.in_batch.load(Ordering::Acquire)
    }

    /// Changes after each [`Self::delivered`], also for a batch that changed
    /// no row or carried no new seq.
    pub fn delivered_signal(&self) -> futures_signals::signal::MutableSignal<Delivered> {
        self.state.signal()
    }

    /// The seq after each [`Self::delivered`], repeated for a batch with no
    /// new seq.
    pub fn seq_signal(&self) -> impl futures_signals::signal::Signal<Item = u64> + Send {
        self.state.signal_ref(|state| state.seq)
    }

    /// Route the row set's batches to `cursor`: it owes the current batch and
    /// every later one until its consumer applies through them.
    pub fn attach(&self, cursor: &Arc<DeliveryCursor>) {
        let mut consumers = self.consumers.lock().expect("consumers mutex");
        cursor.taken.store(true, Ordering::Release);
        cursor.routed(self.seq());
        consumers.push(Arc::downgrade(cursor));
    }

    /// The row set applied batch `seq`: call after its row diffs are emitted,
    /// before the watcher reports `seq` applied.
    pub fn delivered(&self, seq: u64) {
        let mut consumers = self.consumers.lock().expect("consumers mutex");
        consumers.retain(|weak| match weak.upgrade() {
            Some(cursor) => {
                cursor.routed(seq);
                true
            }
            None => false,
        });
        let mut state = self.state.lock_mut();
        state.batches += 1;
        state.seq = state.seq.max(seq);
        // Before the unlock wakes a consumer, which must not find the batch
        // still open: no later wake comes for it.
        self.in_batch.store(false, Ordering::Release);
    }
}

tokio::task_local! {
    static REPORTING_CURSOR: Arc<DeliveryCursor>;
}

/// Run `subscribe` so that the CDC subscription it makes reports to `cursor`;
/// its consumer then calls [`DeliveryCursor::applied_through`] per batch.
pub async fn reporting_to<F: std::future::Future>(
    cursor: Arc<DeliveryCursor>,
    subscribe: F,
) -> F::Output {
    REPORTING_CURSOR.scope(cursor, subscribe).await
}

/// The cursor of the enclosing [`reporting_to`], if any.
pub fn reporting_cursor() -> Option<Arc<DeliveryCursor>> {
    let cursor = REPORTING_CURSOR.try_with(Arc::clone).ok()?; // ALLOW(ok): outside a scope no consumer reports
    cursor.taken.store(true, Ordering::Release);
    Some(cursor)
}

/// A [`LiveData`] whose HOLDER is the authority — the handle
/// [`LiveData::in_memory`] returns.
///
/// It exists for one reason: [`replace_all`](Self::replace_all) lives here and
/// nowhere else. A whole-set replacement invalidates the CDC bookkeeping a
/// matview mirror keeps (`rowid_to_key`, which is how a CDC delete finds its
/// key, and the per-key `provenance` log), and the mirror has no way to
/// rebuild either from a set it did not ingest. Rather than leave the two
/// silently stale on a mirror, the operation is simply not reachable from one:
/// `LiveData::new` yields an `Arc<LiveData<T>>` with no `replace_all` on it.
///
/// Everything else forwards by `Deref`, so a holder still reads and writes
/// through the ordinary API.
///
/// The guarantee is CRATE-SCOPED: the tuple field is private, so no crate
/// outside `holon-api` can wrap a CDC-fed mirror, but `in_memory` constructs
/// it from inside. Within this module, wrapping a `LiveData::new` mirror is
/// still possible and still wrong.
pub struct AuthoredLiveData<T: Clone + Send + Sync + 'static>(Arc<LiveData<T>>);

impl<T: Clone + Send + Sync + 'static> AuthoredLiveData<T> {
    /// Replace the whole content in ONE generation — the atomic re-snapshot.
    ///
    /// `MutableBTreeMap::replace_cloned` emits a single `MapDiff::Replace`, so
    /// a subscriber never observes the intermediate empty state a
    /// clear-then-insert would publish. A producer that re-derives its whole
    /// set (the Loro projection's reseed) must use this: delivered as removes
    /// followed by inserts, a grouping combinator downstream sees every group
    /// go empty and blanks the surface (Reactivity.md corollary 3).
    pub fn replace_all(&self, items: BTreeMap<String, Arc<T>>) {
        self.0.items.lock_mut().replace_cloned(items);
        self.0.items_changed.notify_waiters();
    }

    /// The shared handle a consumer reads through.
    pub fn shared(&self) -> Arc<LiveData<T>> {
        self.0.clone()
    }
}

impl<T: Clone + Send + Sync + 'static> std::ops::Deref for AuthoredLiveData<T> {
    type Target = LiveData<T>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(test)]
mod tests;
