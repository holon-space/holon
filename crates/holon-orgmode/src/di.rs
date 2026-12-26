//! Dependency Injection pieces for the backend-blind OrgMode file-sync core.
//!
//! This module owns the backend-blind half of org-mode sync: the
//! ready/idle signals, [`OrgModeConfig`], vault seeding, and
//! [`register_org_file_sync_core`] — the fluxdi registration whose
//! [`FileSyncStarted`] marker spawns the `FileSyncController` over whatever
//! `BlockReader` / `DocumentManager` / `BlockOrdering` seams the container
//! provides. The Turso-backed seam impls (`CacheBlockReader`,
//! `LiveDocumentManager`) and the Turso container's `OrgModeModule` live at
//! the app composition root (`holon-app`), per ADR 0004.

use std::path::PathBuf;
use std::sync::Arc;

use fluxdi::Injector;
use fluxdi::Provider;
use fluxdi::Shared;
use holon_api::EntityUri;
use holon_api::block::Block;
use holon_core::block_ordering::BlockOrdering;
use holon_filesystem::AliasRegistrar;
use holon_filesystem::BlockChangeVerdict;
use holon_filesystem::BlockDelta;
use holon_filesystem::BlockReader;
use holon_filesystem::DocumentManager;
use holon_filesystem::FileSyncController;

use crate::file_watcher::FileEvent;
use crate::file_watcher::VaultFileWatcher;
use crate::home_authority::DocHome;
use crate::org_renderer::OrgRenderer;

/// Documents written back from the write-back holder in this process.
///
/// Liveness evidence, not a metric. The holder is the ONLY write-back path
/// now, so a suite that asserts on-disk org content while this stays at zero
/// proved nothing about it — the content it checked came from the ingest
/// direction or from the authoritative bulk pass. Suites that mean to exercise
/// write-back gate on this being non-zero.
static DOCS_WRITTEN_FROM_HOLDER: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn note_doc_written_from_holder() {
    DOCS_WRITTEN_FROM_HOLDER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// How many documents this process wrote back from the holder.
pub fn docs_written_from_holder() -> u64 {
    DOCS_WRITTEN_FROM_HOLDER.load(std::sync::atomic::Ordering::Relaxed)
}

/// Signal that indicates the FileWatcher is ready to receive file change
/// events: the vault's writable files are ingested. The read-only backlog
/// follows; [`VaultBacklogDrained`] says when it ends.
///
/// Tests can wait on this signal to ensure the file watcher is established
/// before making external file modifications.
#[derive(Clone)]
pub struct FileWatcherReadySignal {
    receiver: tokio::sync::watch::Receiver<Option<Result<(), String>>>,
}

impl FileWatcherReadySignal {
    /// Create a new ready signal (sender/receiver pair)
    pub fn new() -> (FileWatcherReadySender, Self) {
        let (tx, rx) = tokio::sync::watch::channel(None);
        (FileWatcherReadySender { sender: tx }, Self { receiver: rx })
    }

    /// Consume the wrapper and return the inner watch receiver so
    /// downstream consumers (e.g. holon-frontend) can call `borrow()`
    /// without depending on `holon-orgmode`.
    pub fn into_receiver(self) -> tokio::sync::watch::Receiver<Option<Result<(), String>>> {
        self.receiver
    }

    /// Check if startup has completed (either success or failure).
    pub fn is_completed(&self) -> bool {
        self.receiver.borrow().is_some()
    }

    /// Wait until the file watcher signals readiness.
    ///
    /// Returns `Ok(())` on success, `Err` if the FileSyncController startup
    /// failed. Errors are propagated — never swallowed.
    #[tracing::instrument(skip(self), name = "FileWatcherReadySignal.wait_ready")]
    pub async fn wait_ready(&self) -> anyhow::Result<()> {
        let mut receiver = self.receiver.clone();
        // Wait until the value is Some(_)
        let result = receiver.wait_for(|v| v.is_some()).await.map_err(|_| {
            anyhow::anyhow!("FileWatcherReadySignal sender dropped without signaling")
        })?;
        match result.as_ref().unwrap() {
            Ok(()) => Ok(()),
            Err(msg) => Err(anyhow::anyhow!(
                "FileSyncController startup failed: {}",
                msg
            )),
        }
    }
}

/// Every file of the vault is ingested, the read-only backlog included
/// (D108.a). `Err` names the backlog files that failed.
#[derive(Clone)]
pub struct VaultBacklogDrained(FileWatcherReadySignal);

impl VaultBacklogDrained {
    pub fn new() -> (FileWatcherReadySender, Self) {
        let (sender, signal) = FileWatcherReadySignal::new();
        (sender, Self(signal))
    }

    pub async fn wait_drained(&self) -> anyhow::Result<()> {
        self.0.wait_ready().await
    }
}

/// What every side waiting on the controller's start reads when the
/// controller ends without reporting it.
const CONTROLLER_ENDED: &str = "the file sync controller ended before it reported the initial scan";

/// Sender half of the FileWatcher ready signal
pub struct FileWatcherReadySender {
    sender: GateSlot,
}

impl FileWatcherReadySender {
    /// Signal successful readiness.
    pub fn signal_ready(self) {
        let _ = self.sender.send(Some(Ok(())));
    }

    /// Signal that startup failed. The error message propagates to the waiter.
    pub fn signal_error(self, error: String) {
        let _ = self.sender.send(Some(Err(error)));
    }

    /// The answer this signal's waiter reads if the controller never signals.
    /// The sender itself does NOT carry it — see [`Unanswered`].
    fn unanswered(&self) -> Unanswered {
        Unanswered {
            slot: self.sender.clone(),
            unanswered: CONTROLLER_ENDED,
        }
    }
}

/// The answer a side waiting on the controller reads when the controller ends
/// without sending one.
///
/// The controller's panic handler owns these, NOT the controller task
/// (`spawn_file_sync_controller`): a waiter woken by a sender that the unwind
/// dropped would run before the handler disclosed the death, so on a panic the
/// handler answers [`answer`](Self::answer) itself, after the disclosure. This
/// `Drop` is what answers the OTHER way out — a task aborted at shutdown,
/// where nothing panics and nothing is disclosed.
struct Unanswered {
    slot: GateSlot,
    unanswered: &'static str,
}

impl Unanswered {
    fn answer(&self) {
        self.slot.send_if_modified(|outcome| {
            if outcome.is_some() {
                return false;
            }
            tracing::error!("[OrgMode] {}", self.unanswered);
            *outcome = Some(Err(self.unanswered.to_string()));
            true
        });
    }
}

impl Drop for Unanswered {
    fn drop(&mut self) {
        self.answer();
    }
}

/// Orders a container's programmatic boot seed after the org initial scan.
///
/// The vault files own their blocks: the scan ingests them first, then the
/// seeder fills in only what the files lack, and the controller's boot phase
/// (fileless-page materialization, the copy-on-write seed baseline) runs over
/// the seeded store. A container that seeds registers this gate; without it
/// the controller ends its boot right after the scan. The seeder takes its
/// [`seed_answer`](Self::seed_answer) before it waits and MUST send it once
/// [`wait_scanned`](Self::wait_scanned) returns.
#[derive(Clone)]
pub struct BootSeedGate {
    scanned: GateSlot,
    seeded: GateSlot,
}

type GateSlot = tokio::sync::watch::Sender<Option<Result<(), String>>>;

impl BootSeedGate {
    pub fn new() -> Self {
        Self {
            scanned: tokio::sync::watch::channel(None).0,
            seeded: tokio::sync::watch::channel(None).0,
        }
    }

    /// The initial scan's outcome: `Err` when the scan as a whole could not
    /// run. Files it refused are disclosed per file and do not fail it.
    pub async fn wait_scanned(
        &self,
        shutdown: &holon_api::lifecycle::SessionShutdown,
    ) -> Result<(), String> {
        Self::wait(&self.scanned, shutdown, "the org initial scan").await
    }

    pub fn seed_answer(&self) -> BootSeedAnswer {
        BootSeedAnswer {
            slot: self.seeded.clone(),
            unanswered: "the boot seed ended without reporting its outcome",
        }
    }

    /// The controller's end of the scan gate. It carries no unanswered
    /// guarantee of its own: [`Unanswered`] does, and the controller's panic
    /// handler holds it, so a disclosure always stands before this answer.
    fn scan_report(&self) -> ScanReport {
        ScanReport {
            slot: self.scanned.clone(),
        }
    }

    fn scan_unanswered(&self) -> Unanswered {
        Unanswered {
            slot: self.scanned.clone(),
            unanswered: CONTROLLER_ENDED,
        }
    }

    async fn wait_seeded(
        &self,
        shutdown: &holon_api::lifecycle::SessionShutdown,
    ) -> Result<(), String> {
        Self::wait(&self.seeded, shutdown, "the boot seed").await
    }

    async fn wait(
        slot: &GateSlot,
        shutdown: &holon_api::lifecycle::SessionShutdown,
        what: &str,
    ) -> Result<(), String> {
        let mut outcome = slot.subscribe();
        tokio::select! {
            ready = outcome.wait_for(Option::is_some) => ready
                .expect("the gate holds its own sender")
                .clone()
                .expect("wait_for returned on Some"),
            () = shutdown.cancelled() => {
                Err(format!("the session shut down before {what} reported"))
            }
        }
    }
}

/// One side's answer through a [`BootSeedGate`]. Dropped unsent — its task
/// panicked or was aborted — it answers `Err`, so the waiting side fails loud
/// instead of parking.
pub struct BootSeedAnswer {
    slot: GateSlot,
    unanswered: &'static str,
}

impl BootSeedAnswer {
    pub fn send(self, outcome: Result<(), String>) {
        self.slot.send_replace(Some(outcome));
    }
}

/// How the controller reports the initial scan to the seeder.
struct ScanReport {
    slot: GateSlot,
}

impl ScanReport {
    fn send(self, outcome: Result<(), String>) {
        self.slot.send_replace(Some(outcome));
    }
}

impl Drop for BootSeedAnswer {
    fn drop(&mut self) {
        self.slot.send_if_modified(|outcome| {
            if outcome.is_some() {
                return false;
            }
            tracing::error!("[OrgMode] boot seed gate: {}", self.unanswered);
            *outcome = Some(Err(self.unanswered.to_string()));
            true
        });
    }
}

impl Default for BootSeedGate {
    fn default() -> Self {
        Self::new()
    }
}

/// Event-driven idle signal for the FileSyncController loop.
///
/// The controller's background task calls [`mark_progress`] after each
/// iteration where it actually processed an event (file change or block
/// change). A settle reads the targets it carries: the processed-change
/// watermark and [`writeback_unsettled`].
///
/// [`mark_progress`]: OrgSyncIdleSignal::mark_progress
/// [`writeback_unsettled`]: OrgSyncIdleSignal::writeback_unsettled
#[derive(Debug)]
pub struct OrgSyncIdleSignal {
    /// Mid-fold state of the `home_by` stream that feeds the write-back loop.
    ///
    /// The loop's own [`tick`](Self::tick) says nothing while that fold is
    /// running: the work exists but has not been handed over, so a settle
    /// polling only the tick sees quiescence and reads disk too early. Set once
    /// at wiring; `None` in a container with no block feed.
    writeback_fold: std::sync::OnceLock<Arc<holon_api::live_data::home_by::HomeByProgress>>,
    /// Monotonic count of completed loop iterations. Bumped after every
    /// processed event (file or block change).
    tick: std::sync::atomic::AtomicU64,
    /// Wakes the tasks waiting in [`Self::wait_for_change_seq`].
    notify: tokio::sync::Notify,
    /// Highest fully-processed `FileChange.seq` (ADR 0011). Advanced by the
    /// controller loop after each change — forwarded ones after
    /// `on_file_changed` returns, filtered ones immediately — strictly in
    /// delivery order, so `seq <= watermark` means "that change (and every
    /// earlier one) has been processed".
    change_seq: std::sync::atomic::AtomicU64,
    /// The [`change_seq`](Self::change_seq) a completed poll pass read when it
    /// started. A watcher can drop an event, so a change at or below it is on
    /// disk AND was re-stat'ed; only then has its file surely been ingested.
    polled_change_seq: std::sync::atomic::AtomicU64,
    /// The poll passes that completed.
    polls: std::sync::atomic::AtomicU64,
    /// Starts a poll pass before the next poll tick.
    poll_requested: tokio::sync::Notify,
    /// The discovery scans asked for with [`Self::request_scan`].
    scans_asked: std::sync::atomic::AtomicU64,
    /// The highest ask that a whole discovery scan answered.
    scans_answered: std::sync::atomic::AtomicU64,
    scan_requested: tokio::sync::Notify,
    /// Passes the loop has entered and not yet finished.
    ///
    /// [`tick`](Self::tick) advances only when a pass COMPLETES, so a waiter
    /// that samples only the tick cannot tell a running pass — a write-back
    /// render is several authority reads plus disk — from an idle loop, and
    /// reads a half-written vault.
    in_pass: std::sync::atomic::AtomicUsize,
    /// A debounced bulk re-render is armed and its 50ms tick has not fired.
    bulk_pending: std::sync::atomic::AtomicBool,
    /// Re-render requests handed to the loop and not yet processed. Neither
    /// the tick nor `in_pass` sees a request still in the channel, and a
    /// shutdown must name what it would leave unwritten.
    queued_renders: Arc<QueuedRenders>,
    writeback_net: holon_net_shell::Shell,
    /// The block feed's delivery cursor: the write-back fold applies a CDC
    /// batch once every render it implies is queued.
    writeback_feed: Arc<holon_api::live_data::DeliveryCursor>,
    /// Requests to the watch loop to drop its ingest writer. Set once, at
    /// wiring; unset in a container whose loop is never built.
    backlog_seal: std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<BacklogSealRequest>>,
    /// Set at wiring when the user has a command after a file write.
    post_write_command: std::sync::OnceLock<holon_filesystem::post_write_command::PostWriteCommand>,
    /// Questions to the watch loop, which owns the controller. Set as
    /// `backlog_seal` is.
    hold_questions: std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<HoldQuestion>>,
}

const FOLD_RUNNING: &str = "the home_by fold is running";

/// Answered by the watch loop once its ingest writer is dropped.
type BacklogSealRequest = tokio::sync::oneshot::Sender<()>;

/// A page, and where the watch loop answers why its file is held.
type HoldQuestion = (
    holon_api::EntityUri,
    tokio::sync::oneshot::Sender<Option<String>>,
);

#[async_trait::async_trait]
impl holon_filesystem::ShareFileHolds for OrgSyncIdleSignal {
    async fn hold_of(&self, page: &holon_api::EntityUri) -> anyhow::Result<Option<String>> {
        let questions = self
            .hold_questions
            .get()
            .ok_or_else(|| anyhow::anyhow!("the file sync has not started yet"))?;
        let (answer, answered) = tokio::sync::oneshot::channel();
        questions
            .send((page.clone(), answer))
            .map_err(|_| anyhow::anyhow!("the file sync has ended"))?;
        answered
            .await
            .map_err(|_| anyhow::anyhow!("the file sync ended before it answered"))
    }
}

/// Re-render requests in the write-back channel, counted per document.
#[derive(Debug, Default)]
pub struct QueuedRenders(std::sync::Mutex<std::collections::BTreeMap<String, usize>>);

impl QueuedRenders {
    fn key(rerender: &OrgRerender) -> String {
        match rerender {
            OrgRerender::Block { doc, .. } | OrgRerender::Seed { doc, .. } => doc.to_string(),
            OrgRerender::Reset => "<write-back restart>".to_string(),
            OrgRerender::All => "<every tracked file>".to_string(),
        }
    }

    fn queued(&self, rerender: &OrgRerender) {
        *self
            .0
            .lock()
            .expect("queued renders poisoned")
            .entry(Self::key(rerender))
            .or_insert(0) += 1;
    }

    fn done(&self, keys: Vec<String>) {
        let mut queued = self.0.lock().expect("queued renders poisoned");
        for key in keys {
            let count = queued
                .get_mut(&key)
                .unwrap_or_else(|| panic!("a processed re-render of {key} was never queued"));
            *count -= 1;
            if *count == 0 {
                queued.remove(&key);
            }
        }
    }

    /// The documents with a queued re-render.
    pub fn documents(&self) -> Vec<String> {
        self.0
            .lock()
            .expect("queued renders poisoned")
            .keys()
            .cloned()
            .collect()
    }
}

impl OrgSyncIdleSignal {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            tick: std::sync::atomic::AtomicU64::new(0),
            notify: tokio::sync::Notify::new(),
            change_seq: std::sync::atomic::AtomicU64::new(0),
            polled_change_seq: std::sync::atomic::AtomicU64::new(0),
            polls: std::sync::atomic::AtomicU64::new(0),
            poll_requested: tokio::sync::Notify::new(),
            scans_asked: std::sync::atomic::AtomicU64::new(0),
            scans_answered: std::sync::atomic::AtomicU64::new(0),
            scan_requested: tokio::sync::Notify::new(),
            in_pass: std::sync::atomic::AtomicUsize::new(0),
            bulk_pending: std::sync::atomic::AtomicBool::new(false),
            writeback_fold: std::sync::OnceLock::new(),
            backlog_seal: std::sync::OnceLock::new(),
            post_write_command: std::sync::OnceLock::new(),
            hold_questions: std::sync::OnceLock::new(),
            queued_renders: Arc::new(QueuedRenders::default()),
            writeback_feed: Arc::default(),
            writeback_net: holon_net_shell::Shell::new(holon_filesystem::writeback_net::net())
                .expect("the write-back net loads"),
        })
    }

    pub fn queued_renders(&self) -> &QueuedRenders {
        &self.queued_renders
    }

    /// The block feed's cursor for the write-back consumer.
    pub fn writeback_feed(&self) -> &Arc<holon_api::live_data::DeliveryCursor> {
        &self.writeback_feed
    }

    /// Resolves at the next pass end or loop progress.
    pub fn progressed(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }

    /// The user's command after a file write, if there is one.
    pub fn post_write_command(
        &self,
    ) -> Option<&holon_filesystem::post_write_command::PostWriteCommand> {
        self.post_write_command.get()
    }

    /// The per-file write-back net the controller drives.
    pub fn writeback_net(&self) -> &holon_net_shell::Shell {
        &self.writeback_net
    }

    /// What the write-back is still doing, empty when it has written every
    /// change handed to it. The upstream legs (the Loro projection, CDC) are
    /// the caller's to check.
    pub fn writeback_unsettled(&self) -> Vec<&'static str> {
        self.writeback_busy(
            self.writeback_net
                .read(holon_filesystem::writeback_net::unsettled),
        )
    }

    /// What a shutdown still waits for: [`Self::writeback_unsettled`] without
    /// the files whose ingest run already failed.
    pub fn writeback_stop_waits_for(&self) -> Vec<&'static str> {
        self.writeback_busy(
            self.writeback_net
                .read(holon_filesystem::writeback_net::stop_waits_for),
        )
    }

    /// [`Self::writeback_stop_waits_for`] for a caller that waits for the
    /// [`Self::writeback_feed`] to apply through a sequence instead: those
    /// applies come after the fold handed over every render they imply.
    pub fn writeback_owes_handed_over(&self) -> Vec<&'static str> {
        let mut busy = self.writeback_stop_waits_for();
        busy.retain(|b| *b != FOLD_RUNNING);
        busy
    }

    fn writeback_busy(&self, behind: Vec<String>) -> Vec<&'static str> {
        let mut busy = Vec::new();
        if self.in_pass.load(std::sync::atomic::Ordering::Acquire) > 0 {
            busy.push("a write-back pass is running");
        }
        if self.bulk_pending.load(std::sync::atomic::Ordering::Acquire) {
            busy.push("a bulk re-render is owed");
        }
        if self.writeback_fold_in_flight() {
            busy.push(FOLD_RUNNING);
        }
        if !self.queued_renders.documents().is_empty() {
            busy.push("document re-renders are queued");
        }
        if !behind.is_empty() {
            busy.push("a file is behind its store");
        }
        busy
    }

    /// Publish the write-back `home_by` stream's fold state. Called once, at
    /// wiring, by whoever builds that stream.
    pub fn attach_writeback_fold(
        &self,
        progress: Arc<holon_api::live_data::home_by::HomeByProgress>,
    ) {
        self.writeback_fold
            .set(progress)
            .map_err(|_| "writeback fold progress already attached")
            .expect("attach_writeback_fold is called once per container");
    }

    fn attach_backlog_seal(&self, seal: tokio::sync::mpsc::UnboundedSender<BacklogSealRequest>) {
        self.backlog_seal
            .set(seal)
            .map_err(|_| "backlog seal already attached")
            .expect("the watch loop is built once per container");
    }

    /// Stop the read-only backlog import: the watch loop drops its ingest
    /// writer between two files, so no file is left half imported, and keeps
    /// running the write-back. Returns once no import can start any more.
    #[tracing::instrument(skip(self), name = "OrgSyncIdleSignal.seal_backlog")]
    pub async fn seal_backlog(&self) {
        // No loop was built, or it has ended (its receiver or the answer
        // dropped): either way nothing imports.
        let Some(seal) = self.backlog_seal.get() else {
            return;
        };
        let (answer, answered) = tokio::sync::oneshot::channel();
        if seal.send(answer).is_ok() {
            let _ = answered.await;
        }
    }

    /// Whether the org-writeback stream has been spawned in this container.
    pub fn writeback_spawned(&self) -> bool {
        self.writeback_fold.get().is_some()
    }

    /// `true` while the write-back's `home_by` fold owes its consumer output —
    /// i.e. work is in flight that the tick cannot yet show. `false` when no
    /// fold is wired: a container without one has no such window.
    pub fn writeback_fold_in_flight(&self) -> bool {
        self.writeback_fold.get().is_some_and(|p| p.is_folding())
    }

    /// Current tick value. Increases monotonically.
    pub fn current_tick(&self) -> u64 {
        self.tick.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Advance the processed-change watermark (monotonic) and wake waiters.
    pub fn advance_change_seq(&self, seq: u64) {
        self.change_seq
            .fetch_max(seq, std::sync::atomic::Ordering::Release);
        self.notify.notify_waiters();
    }

    /// Highest fully-processed `FileChange.seq`.
    pub fn processed_change_seq(&self) -> u64 {
        self.change_seq.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Record a poll pass that started at processed seq `seq` and completed.
    pub fn advance_polled_change_seq(&self, seq: u64) {
        self.polls
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        self.polled_change_seq
            .fetch_max(seq, std::sync::atomic::Ordering::Release);
        self.notify.notify_waiters();
    }

    /// The poll passes that completed so far.
    pub fn polls(&self) -> u64 {
        self.polls.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Highest change seq a completed poll pass started after.
    pub fn polled_change_seq(&self) -> u64 {
        self.polled_change_seq
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Ask the loop for a poll pass now instead of at its next tick.
    pub fn request_poll(&self) {
        self.poll_requested.notify_one();
    }

    /// Ask the loop for a discovery scan now instead of at its next tick.
    /// [`Self::scans_answered`] reaches the returned number once a scan that
    /// began after this call has ended.
    pub fn request_scan(&self) -> u64 {
        let ask = self
            .scans_asked
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1;
        self.scan_requested.notify_one();
        ask
    }

    /// The highest number of [`Self::request_scan`] that a whole scan
    /// answered. A scan of the loop's own tick answers none.
    pub fn scans_answered(&self) -> u64 {
        self.scans_answered
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Wait until the processed-change watermark reaches `seq`, or `timeout`
    /// elapses. Returns `true` when the watermark was reached.
    pub async fn wait_for_change_seq(&self, seq: u64, timeout: std::time::Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // Subscribe BEFORE checking to avoid missing a wake.
            let notified = self.notify.notified();
            if self.processed_change_seq() >= seq {
                return true;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let _ = tokio::time::timeout(remaining, notified).await;
        }
    }

    /// Bracket one loop pass. The guard decrements on drop, so a pass that
    /// returns early or panics cannot leave the loop looking busy forever.
    pub fn enter_pass(self: &Arc<Self>) -> PassGuard {
        self.in_pass
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        PassGuard(self.clone())
    }

    /// `true` while the loop is inside a pass it has not finished, or owes the
    /// debounced bulk re-render its 50ms tick has not yet delivered.
    pub fn pass_in_flight(&self) -> bool {
        self.in_pass.load(std::sync::atomic::Ordering::Acquire) > 0
            || self.bulk_pending.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Record whether a debounced bulk re-render is owed. Armed work the loop
    /// has not started is as invisible to the tick as work it is doing.
    pub fn set_bulk_pending(&self, pending: bool) {
        self.bulk_pending
            .store(pending, std::sync::atomic::Ordering::Release);
    }

    /// Called by the controller loop after each processed event.
    pub fn mark_progress(&self) {
        self.tick.fetch_add(1, std::sync::atomic::Ordering::Release);
        self.notify.notify_waiters();
    }
}

/// Holds [`OrgSyncIdleSignal::pass_in_flight`] true for one loop pass.
pub struct PassGuard(Arc<OrgSyncIdleSignal>);

impl Drop for PassGuard {
    fn drop(&mut self) {
        self.0
            .in_pass
            .fetch_sub(1, std::sync::atomic::Ordering::Release);
        self.0.notify.notify_waiters();
    }
}

/// Scan a directory recursively for vault files of any registered format.
///
/// Delegates to `file_watcher::scan_directory` — the gitignore-aware walk
/// behind the `FileSystem` port (ADR 0011), filtered to the registry's union.
async fn scan_vault_files(
    fs: &dyn holon_filesystem::FileSystem,
    dir: &std::path::Path,
    formats: &holon_core::FormatRegistry,
) -> std::io::Result<Vec<PathBuf>> {
    #[cfg(feature = "crash-injection")]
    if holon_filesystem::crash_injection::fires("scan_vault_files") {
        return Err(std::io::Error::other(
            "[crash-injection] walking the vault fails",
        ));
    }
    Ok(crate::file_watcher::scan_directory(fs, dir, formats)
        .await?
        .files)
}

/// Configuration for OrgMode integration
#[derive(Clone, Debug)]
pub struct OrgModeConfig {
    /// Root directory containing .org files
    pub root_directory: PathBuf,
    /// Shell command to run after each org file write (e.g. "jj new").
    /// Runs in root_directory with HOLON_FILE env var set to the written path.
    pub post_write_hook: Option<String>,
    /// `(filename, content)` documents seeded through the `FileSystem` port
    /// when no org file in the vault declares their `#+ID` (ADR 0011). Filled
    /// by the app wiring from `holon_frontend::DEFAULT_ASSETS`; empty = no
    /// seeding.
    pub seed_assets: Vec<(String, String)>,
}

impl OrgModeConfig {
    pub fn new(root_directory: PathBuf) -> Self {
        // Canonicalize to resolve symlinks (e.g., /var -> /private/var on
        // macOS) This ensures path comparisons work correctly when file watcher
        // reports canonicalized paths
        let root_directory = std::fs::canonicalize(&root_directory).unwrap_or(root_directory);
        Self {
            root_directory,
            post_write_hook: None,
            seed_assets: Vec::new(),
        }
    }
}

/// Write each of `config.seed_assets` whose `#+ID` no org file in the vault
/// declares, through the `FileSystem` port. Keyed on the id, not the file name,
/// so a page the user moved into another file is not written a second time.
/// Never writes over an existing file at the asset's path.
/// Reads each file only up to its first headline, where the id carriers end.
/// Must finish before anything scans the vault (the initial
/// `OrgModeSyncProvider::sync` and the controller's initial scan).
pub async fn seed_default_org_assets(
    fs: &dyn holon_filesystem::FileSystem,
    config: &OrgModeConfig,
) -> anyhow::Result<()> {
    use anyhow::Context;
    use holon_core::FileFormatAdapter;

    if config.seed_assets.is_empty() {
        return Ok(());
    }
    let root = &config.root_directory;
    let org = crate::file_format::OrgFormatAdapter::new();
    let scanned = crate::file_watcher::scan_directory(
        fs,
        root,
        &crate::file_sync_controller::org_only_format_registry(),
    )
    .await
    .with_context(|| format!("scanning {}", root.display()))?;
    let headers = futures::future::try_join_all(scanned.files.iter().map(|path| async move {
        fs.read_lines_until(path, holon_org_format::is_headline)
            .await
            .map(|header| (path, header))
    }))
    .await?;
    let mut declared = std::collections::HashSet::new();
    for (path, header) in headers {
        match org.doc_id_from_content(&header) {
            Ok(Some(id)) => {
                declared.insert(id);
            }
            Ok(None) => {}
            // The scan that follows raises this file's error where the user
            // sees it.
            Err(e) => tracing::warn!(
                file = %path.display(),
                "the seed cannot read this file's `#+ID`, so it does not count as holding a \
                 seeded page: {e:#}"
            ),
        }
    }
    fs.create_dir_all(root)
        .await
        .with_context(|| format!("creating {}", root.display()))?;
    for (filename, content) in &config.seed_assets {
        let id = org
            .doc_id_from_content(content)
            .with_context(|| format!("bundled asset {filename}"))?
            .with_context(|| format!("bundled asset {filename} declares no `#+ID`"))?;
        if declared.contains(&id) {
            continue;
        }
        let path = root.join(filename);
        if fs.exists(&path) {
            tracing::warn!(
                file = %path.display(),
                "a file at the bundled asset's path declares no `#+ID: {id}`; the seed keeps \
                 that file and does not write the asset"
            );
            continue;
        }
        fs.write(&path, content.as_bytes())
            .await
            .with_context(|| format!("writing {filename}"))?;
    }
    Ok(())
}

/// Answered once the bundled assets are on disk, so the controller's initial
/// scan never reads a vault the asset seed is still writing. A container that
/// seeds assets in the background registers it and answers it exactly once.
#[derive(Clone)]
pub struct AssetSeedGate(GateSlot);

impl AssetSeedGate {
    pub fn new() -> Self {
        Self(tokio::sync::watch::channel(None).0)
    }

    pub fn answer(&self, outcome: Result<(), String>) {
        self.0.send_replace(Some(outcome));
    }

    async fn wait(&self, shutdown: &holon_api::lifecycle::SessionShutdown) -> Result<(), String> {
        BootSeedGate::wait(&self.0, shutdown, "the asset seed").await
    }
}

impl Default for AssetSeedGate {
    fn default() -> Self {
        Self::new()
    }
}

/// The container's registered file formats.
///
/// A container that binds a [`FormatRegistry`] (the app wiring does, with
/// org + cook) gets it verbatim. Otherwise the vault is single-format: a
/// container may still override the ONE adapter, and failing that it is org.
async fn resolve_format_registry(resolver: &Injector) -> Arc<holon_core::FormatRegistry> {
    if let Some(registry) = holon_core::resolve_if_bound_async::<holon_core::FormatRegistry>(
        resolver,
        "[OrgModeModule] vault format registry",
    )
    .await
    {
        return registry;
    }

    let classifier = holon_core::resolve_if_bound_async::<
        holon_api::link_parser::LinkTargetClassifier,
    >(resolver, "[OrgModeModule] vault link classifier")
    .await
    .map(|c| (*c).clone());
    let adapter = holon_core::resolve_if_bound_async::<dyn holon_core::FileFormatAdapter>(
        resolver,
        "[OrgModeModule] vault format adapter",
    )
    .await
    .unwrap_or_else(|| {
        // The container binds a registry-backed classifier; without one the
        // adapter falls back to the built-in entity schemes.
        let classifier = classifier.unwrap_or_default();
        Arc::new(crate::file_format::OrgFormatAdapter::with_classifier(
            classifier,
        )) as Arc<dyn holon_core::FileFormatAdapter>
    });
    Arc::new(
        holon_core::FormatRegistry::new(vec![adapter])
            .expect("one adapter cannot contest its own extensions"),
    )
}

// arch-gap: PN-DI-READS
/// Register the backend-blind file-sync core: FileSystem/FileChangeSource
/// port defaults, the ready/idle signals, OrgRenderer, and the
/// [`FileSyncStarted`] marker whose resolution spawns the controller over
/// whatever seams the container provides. Called by [`OrgModeModule`] (Turso)
/// and by the no-Turso container so both self-start identically.
pub fn register_org_file_sync_core(injector: &Injector) -> std::result::Result<(), fluxdi::Error> {
    use tracing::info;

    // FileSystem port (ADR 0011): default-bind the real-disk adapter.
    // First binding wins in fluxdi, so a test harness that registered an
    // in-memory FileSystem before this module keeps its binding — that
    // case is expected and disclosed below, any other provide error is not.
    match injector.try_provide::<dyn holon_filesystem::FileSystem>(Provider::root(|_| {
        Arc::new(holon_filesystem::RealFileSystem) as Arc<dyn holon_filesystem::FileSystem>
    })) {
        Ok(()) => {}
        // Published fluxdi (dev @ 24b6eebb) models this as a struct
        // `Error { kind, .. }`, not an enum variant.
        Err(e) if matches!(e.kind, fluxdi::ErrorKind::ProviderAlreadyRegistered) => {
            info!(
                "[OrgModeModule] dyn FileSystem already bound — keeping the existing \
                 (test-override) binding"
            );
        }
        Err(e) => return Err(e),
    }

    // FileChangeSource port (ADR 0011): default-bind the notify adapter.
    // Same first-binding-wins override contract as dyn FileSystem above.
    // The rename-pairing buffer inside the adapter gates on the vault's
    // extensions, so it is built from the registry rather than from `.org`:
    // otherwise a `.cook` rename reads as a foreign interposer.
    match injector.try_provide::<dyn holon_filesystem::FileChangeSource>(Provider::root(
        |resolver| {
            // SYNC resolve, deliberately: this port is also resolved from sync
            // contexts, and an async provider makes every one of those fail
            // with `AsyncFactoryRequiresAsyncResolve`. The composition root
            // binds the registry with a sync provider; a container binding
            // none watches org alone.
            let extensions: Vec<String> =
                match holon_core::resolve_if_bound::<holon_core::FormatRegistry>(
                    resolver,
                    "[OrgModeModule] vault watcher extensions",
                ) {
                    Some(formats) => formats.extensions().map(|e| e.to_string()).collect(),
                    None => vec!["org".to_string()],
                };
            Arc::new(holon_filesystem::NotifyWatcher::new_unarmed_for_extensions(
                extensions,
            )) as Arc<dyn holon_filesystem::FileChangeSource>
        },
    )) {
        Ok(()) => {}
        Err(e) if matches!(e.kind, fluxdi::ErrorKind::ProviderAlreadyRegistered) => {
            info!(
                "[OrgModeModule] dyn FileChangeSource already bound — keeping the existing \
                 (test-override) binding"
            );
        }
        Err(e) => return Err(e),
    }

    // Create and register FileWatcherReadySignal
    // Tests can wait on this to ensure file watcher is ready before external
    // mutations
    let (ready_sender, ready_signal) = FileWatcherReadySignal::new();
    let ready_signal = std::sync::Arc::new(std::sync::Mutex::new(Some(ready_signal)));
    injector.provide::<FileWatcherReadySignal>(Provider::root(move |_| {
        let signal = ready_signal
            .lock()
            .unwrap()
            .take()
            .expect("FileWatcherReadySignal factory called twice");
        Shared::new(signal)
    }));
    let (drained_sender, drained_signal) = VaultBacklogDrained::new();
    injector.provide::<VaultBacklogDrained>(Provider::root(move |_| {
        Shared::new(drained_signal.clone())
    }));
    // Store sender in Arc<Mutex> so we can move it into the spawned task later
    let ready_sender =
        std::sync::Arc::new(std::sync::Mutex::new(Some((ready_sender, drained_sender))));
    let ready_sender_for_factory = ready_sender.clone();

    // Create and register OrgSyncIdleSignal
    // Tests use this to skip mtime polling on the hot path.
    let idle_signal = OrgSyncIdleSignal::new();
    let idle_signal_for_factory = idle_signal.clone();
    injector.provide::<OrgSyncIdleSignal>(Provider::root(move |_| idle_signal_for_factory.clone()));
    let share_file_holds = idle_signal.clone();
    injector.provide::<dyn holon_filesystem::ShareFileHolds>(Provider::root(move |_| {
        share_file_holds.clone() as Arc<dyn holon_filesystem::ShareFileHolds>
    }));
    let writeback_feed = idle_signal.writeback_feed().clone();
    injector.provide::<holon_api::live_data::BlockFeedConsumer>(Provider::root(move |_| {
        Shared::new(holon_api::live_data::BlockFeedConsumer(
            writeback_feed.clone(),
        ))
    }));
    let idle_signal_for_loop = idle_signal;

    // Register OrgRenderer
    injector.provide::<OrgRenderer>(Provider::root(|_resolver| Shared::new(OrgRenderer)));

    // The write-back render, resolvable on its own so inspection callers (the
    // `render_org` MCP tool) answer from the same code path — and the same
    // seams — the FileSyncController writes through. Stateless, so this
    // instance and the controller's are interchangeable.
    injector.provide::<holon_filesystem::WritebackRenderer>(Provider::root_async(
        |resolver| async move {
            Shared::new(holon_filesystem::WritebackRenderer::new(
                resolver.resolve_async::<dyn BlockReader>().await,
                resolver.resolve_async::<dyn DocumentManager>().await,
                resolve_format_registry(&resolver).await,
            ))
        },
    ));

    // FileSyncStarted: resolving this marker builds the backend-blind
    // FileSyncController over the DI-provided seams and spawns its loop.
    // Root scope => built once. Both backends resolve it AFTER seeding
    // (Turso: in the OperationProvider factory below; no-Turso: after layout
    // seeding) — a side-effect-on-resolve start, the analog of the Turso
    // dispatcher pulling the provider set.
    {
        let ready_sender_for_fs = ready_sender_for_factory.clone();
        let idle_signal_for_fs = idle_signal_for_loop.clone();
        injector.provide::<FileSyncStarted>(Provider::root_async(move |resolver| {
            let ready_sender = ready_sender_for_fs.clone();
            let idle_signal = idle_signal_for_fs.clone();
            async move {
                // Before the org scan and the write-back spawn: both read the
                // children of share mounts.
                let files_unread = resolver
                    .optional_resolve_async::<holon_filesystem::SharesRehydrated>()
                    .await
                    .and_then(|shares| shares.files_unread.clone());
                let block_reader = resolver.resolve_async::<dyn BlockReader>().await;
                let doc_manager = resolver.resolve_async::<dyn DocumentManager>().await;
                let ordering = resolver.resolve_async::<dyn BlockOrdering>().await;
                let config = resolver.resolve::<OrgModeConfig>();
                let fs = resolver.resolve::<dyn holon_filesystem::FileSystem>();
                let clock = resolver.resolve::<holon_api::InjectedClock>().0.clone();
                let change_source = resolver.resolve::<dyn holon_filesystem::FileChangeSource>();
                let downstream = resolver
                    .optional_resolve_async::<dyn holon_core::DownstreamProjection>()
                    .await;
                let block_feed = resolver
                    .optional_resolve_async::<holon_api::live_data::BlockFeed>()
                    .await
                    .map(|bf| bf.0.clone());
                let formats = resolve_format_registry(&resolver).await;
                let formats_for_loop = formats.clone();
                // The alias registrar (doc_id ↔ path) is a Loro-backed seam
                // registered at the composition root — `dyn AliasRegistrar` in
                // both the Turso container (app `wiring.rs`, off
                // `LoroBlockOperations`) and the no-Turso/test container
                // (`LoroAliasRegistrar` directly). Absent in SqlOnly mode; the
                // controller then runs without it.
                let alias_registrar = resolver
                    .optional_resolve_async::<dyn AliasRegistrar>()
                    .await;

                // The read-only slice of the doc→home map, published to the
                // operation dispatcher. Absent in the org-standalone container,
                // which registers no dispatcher to read it.
                let read_only_docs =
                    holon_core::resolve_if_bound_async::<
                        std::sync::Arc<holon_core::ReadOnlyDocuments>,
                    >(&resolver, "[OrgModeModule] read-only document authority")
                    .await;

                // 3-way text merger for an outside edit of a block that Holon
                // changed too (spec 0008 §3.1). Present in both containers.
                let text_merge = resolver
                    .optional_resolve_async::<dyn holon_filesystem::ThreeWayTextMerge>()
                    .await;

                // Disclosure seam for shared-subtree write-back gaps (Inc 1).
                // Present in the app container (forwards to `ConditionBus`);
                // absent in test/no-Turso containers — then shared-subtree
                // edits that fail to materialize log at WARN instead of a
                // banner.
                let share_disclosure = resolver
                    .optional_resolve_async::<dyn holon_filesystem::ShareWritebackDisclosure>()
                    .await;

                // Disclosure seam for the write-back supervisor giving up.
                // Absent in test/no-Turso containers → a spent restart budget
                // is audible in the log only.
                let writeback_disclosure = resolver
                    .optional_resolve_async::<dyn holon_filesystem::WritebackDisclosure>()
                    .await;

                // Authoritative mount registry (Inc 3): lets the ingest guard
                // skip a shared-subtree projection file only when its page id
                // is a real mount node (not a user-authored `share-role`
                // drawer). Absent in test/SqlOnly containers → the guard never
                // skips.
                let mount_registry = resolver
                    .optional_resolve_async::<dyn holon_filesystem::MountRegistry>()
                    .await;

                // Writer for the declared-type rows a format derives from a
                // file. Absent in the no-Turso / org-standalone containers,
                // where no registered format emits any — a format that does
                // then refuses to ingest rather than dropping them.
                let typed_row_sink = resolver
                    .optional_resolve_async::<dyn holon_core::file_format::TypedRowSink>()
                    .await;

                let seed_handover =
                    resolver
                        .optional_resolve_async::<BootSeedGate>()
                        .await
                        .map(|gate| SeedHandover {
                            scan_answer: gate.scan_report(),
                            gate: (*gate).clone(),
                        });

                let asset_seed = resolver
                    .optional_resolve_async::<AssetSeedGate>()
                    .await
                    .map(|gate| (*gate).clone());

                let idle_signal_weak = std::sync::Arc::downgrade(&idle_signal);

                // Every task this provider spawns is session-scoped: it reads
                // the store, so it must stop before the store closes.
                let shutdown = resolver
                    .resolve_async::<holon_api::lifecycle::SessionShutdown>()
                    .await;

                // Keep an authoritative-read handle for the feed resolver
                // BEFORE the reader is moved into the controller: block routing
                // must read the `Page` tag from the write authority
                // (`block_raw`), not the lagging matview-backed feed (see
                // `resolve_doc_for_block`).
                let feed_block_reader = block_reader.clone();
                // The write-back holder's order authority. The same handle the
                // controller writes through, so `prev` and the rendered sibling
                // order can never come from two different stores.
                let home_ordering = ordering.clone();

                let mut controller = FileSyncController::with_formats(
                    block_reader,
                    doc_manager,
                    holon_filesystem::SyncFolders::of_org_folder(config.root_directory.clone()),
                    formats,
                    ordering,
                    fs.clone(),
                    clock,
                )
                .with_seed_assets(&config.seed_assets)
                .with_files_unread_since_a_join(files_unread);
                if let Some(downstream) = downstream {
                    controller = controller.with_downstream_projection(downstream);
                }
                if let Some(registrar) = alias_registrar {
                    controller = controller.with_alias_registrar(registrar);
                }
                if let Some(read_only_docs) = read_only_docs {
                    controller = controller.with_read_only_documents((*read_only_docs).clone());
                }
                if let Some(merger) = text_merge {
                    controller = controller.with_text_merge(merger);
                }
                if let Some(registry) = mount_registry {
                    controller = controller.with_mount_registry(registry);
                }
                if let Some(sink) = typed_row_sink {
                    controller = controller.with_typed_row_sink(sink);
                }
                // Shared-subtree materialization gaps are disclosed from the
                // WRITE-BACK path inside the controller — it is the only layer
                // that sees a real write attempt and knows the file the shared
                // content landed in.
                if let Some(disclosure) = share_disclosure {
                    controller = controller.with_share_disclosure(disclosure);
                }
                // The same seam the supervisor's give-up uses. The controller
                // raises it for a different persistent failure with the same
                // consequence: one document's fold stops converging, so its
                // edits stop reaching disk while everything else keeps working.
                if let Some(disclosure) = writeback_disclosure.clone() {
                    controller = controller.with_writeback_disclosure(disclosure);
                }
                if let Some(command) = config.post_write_hook.clone() {
                    let command = holon_filesystem::post_write_command::PostWriteCommand::new(
                        command,
                        config.root_directory.clone(),
                        writeback_disclosure.clone(),
                    );
                    idle_signal
                        .post_write_command
                        .set(command.clone())
                        .unwrap_or_else(|_| panic!("the controller is built once per container"));
                    controller = controller.with_post_write_command(command);
                }
                controller = controller.with_writeback_net(idle_signal.writeback_net.clone());

                // Image bytes for `[[file:…]]` blocks, so an image synced from
                // a peer materializes on disk. Absent in every container today
                // → `materialize_images` / `ingest_images` stay no-ops.
                if let Some(images) = resolver
                    .optional_resolve_async::<dyn holon_filesystem::ImageDataProvider>()
                    .await
                {
                    controller = controller.with_image_data(images);
                }

                // R3b: wire the C2b history store so the org-ingest doc-page
                // create records provenance (absent in org-standalone/no-Turso
                // wirings).
                if let Some(history) = resolver
                    .optional_resolve_async::<dyn holon_api::HistoryStore>()
                    .await
                {
                    controller = controller.with_history_store(history);
                }

                let (rerender_tx, rerender_rx) =
                    tokio::sync::mpsc::unbounded_channel::<Vec<RerenderMsg>>();
                let (seal_tx, seal_rx) = tokio::sync::mpsc::unbounded_channel();
                idle_signal.attach_backlog_seal(seal_tx);
                let (hold_tx, hold_rx) = tokio::sync::mpsc::unbounded_channel();
                idle_signal
                    .hold_questions
                    .set(hold_tx)
                    .expect("the watch loop is built once per container");
                if let Some(feed) = block_feed.clone() {
                    let tx = rerender_tx.clone();
                    let queued = idle_signal.queued_renders.clone();
                    // The authority's reads happen while the combinator is
                    // still folding, so they PEEK: the write-back pass below
                    // is the one that takes the provenance.
                    let feed_for_provenance = feed.clone();
                    let authority = Arc::new(
                        crate::home_authority::BlockHomeAuthority::new(
                            feed_block_reader.clone(),
                            home_ordering,
                        )
                        .with_provenance(Arc::new(move |id: &str| {
                            feed_for_provenance.provenance_for(id)
                        })),
                    );
                    let degraded = writeback_disclosure.clone();
                    let feed_for_stream = feed.clone();
                    // One progress handle across every supervised incarnation:
                    // a restart replaces the stream, not the question a settle
                    // asks of it.
                    let fold_progress =
                        Arc::new(holon_api::live_data::home_by::HomeByProgress::default());
                    idle_signal.attach_writeback_fold(fold_progress.clone());

                    // The write-back document mirror IS the `home_by`
                    // combinator's output, under let-it-die supervision: the
                    // supervisor holds the stream FACTORY, so a dead
                    // incarnation is replaced by a fresh subscription that
                    // re-seeds itself from the feed's `MapDiff::Replace`. Boot
                    // and recovery are structurally the same path — `Reset`
                    // precedes every incarnation, including the first.
                    let mut supervised = holon_api::live_data::supervision::spawn_supervised(
                        "org-writeback",
                        move || {
                            feed_for_stream.home_by_with_progress(
                                authority.clone(),
                                |block| holon_api::live_data::home_by::Stated {
                                    parent: (block.parent_id != holon_api::EntityUri::no_parent())
                                        .then(|| block.parent_id.as_str().to_string()),
                                    is_page: block.is_page(),
                                },
                                fold_progress.clone(),
                            )
                        },
                        move |component, restarts, err| {
                            disclose_writeback_down(
                                degraded.as_deref(),
                                &format!("{component} gave up after {restarts} restarts: {err:#}"),
                            )
                        },
                        &shutdown,
                    );

                    let writeback_cancel = shutdown.token();
                    let idle_signal_for_feed = idle_signal.clone();
                    spawn_writeback_task(
                        &shutdown,
                        "org-writeback-consumer",
                        writeback_disclosure.clone(),
                        async move {
                            use holon_api::live_data::home_by::Homed;
                            use holon_api::live_data::home_by::HomedDiff;
                            use holon_api::live_data::supervision::Supervised;

                            // The initial snapshot fans out one `Upsert` per
                            // block. Rendering each of them would be N
                            // per-block boot renders, which destabilises the
                            // cold-boot matview (the frontend's creation slot
                            // then resolves NO parent). So snapshot blocks SEED
                            // the holder and one debounced bulk pass renders
                            // them together; the set drains as the snapshot is
                            // consumed, after which everything routes
                            // per block.
                            let mut snapshot_pending: std::collections::HashSet<String> =
                                std::collections::HashSet::new();

                            // `biased`: shutdown wins over a backlog. Draining
                            // the rest would render documents off a store that
                            // is about to close, which is the failure this
                            // ordering exists to prevent.
                            while let Some(item) = tokio::select! {
                                biased;
                                () = writeback_cancel.cancelled() => None,
                                item = supervised.recv() => item,
                            } {
                                let requests = match item {
                                    Supervised::Diff(Homed::Through(seq)) => {
                                        // Everything before it is queued.
                                        idle_signal_for_feed.writeback_feed().applied_through(seq);
                                        continue;
                                    }
                                    Supervised::Reset => {
                                        snapshot_pending = feed.read().keys().cloned().collect();
                                        // Drop the dead incarnation's derived
                                        // state, then cover the incoming seed
                                        // with one bulk render off the
                                        // authority.
                                        vec![
                                            RerenderMsg::unattributed(OrgRerender::Reset),
                                            RerenderMsg::unattributed(OrgRerender::All),
                                        ]
                                    }
                                    Supervised::Diff(Homed::Burst(diffs)) => diffs
                                        .into_iter()
                                        .filter_map(|diff| {
                                            let (HomedDiff::Upsert { key, .. }
                                            | HomedDiff::Remove { key, .. }) = &diff;
                                            // The interaction that wrote this
                                            // block, taken from the feed rather
                                            // than from the ambient span: this
                                            // task is spawned at container
                                            // construction, so its span is the
                                            // process boot.
                                            let origins = feed.take_provenance(key);
                                            let seeding = snapshot_pending.remove(key);
                                            // `None` routes nothing at all —
                                            // see [`route_homed_block`].
                                            let rerender = match diff {
                                                HomedDiff::Upsert {
                                                    doc, prev, value, ..
                                                } => route_upsert(
                                                    &doc,
                                                    &value,
                                                    prev.as_deref(),
                                                    seeding,
                                                ),
                                                // The DEPARTURE. A retraction
                                                // always lands before the
                                                // matching `Upsert` at the new
                                                // document, so the source
                                                // document re-renders WITHOUT
                                                // the block whether it was
                                                // deleted or merely re-homed —
                                                // one uniform path, and no
                                                // authoritative presence-check
                                                // that would short-circuit a
                                                // move.
                                                HomedDiff::Remove { doc, key } => {
                                                    route_remove(&doc, &key)
                                                }
                                            }?;
                                            Some(RerenderMsg { rerender, origins })
                                        })
                                        .collect(),
                                };
                                if requests.is_empty() {
                                    continue;
                                }
                                for request in &requests {
                                    queued.queued(&request.rerender);
                                }
                                let _ = tx.send(requests);
                            }
                        },
                    );
                }
                drop(rerender_tx);

                let start_reported = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let (ready_sender, drained_sender) = ready_sender
                    .lock()
                    .unwrap()
                    .take()
                    .expect("FileSyncStarted is built once");
                // Taken BEFORE the senders move into the task, because the
                // panic handler — not the task — owes every one of these
                // answers.
                let unanswered: Vec<Unanswered> = [
                    Some(ready_sender.unanswered()),
                    Some(drained_sender.unanswered()),
                    seed_handover.as_ref().map(|h| h.gate.scan_unanswered()),
                ]
                .into_iter()
                .flatten()
                .collect();
                spawn_file_sync_controller(
                    &shutdown,
                    writeback_disclosure.clone(),
                    config.root_directory.clone(),
                    start_reported.clone(),
                    unanswered,
                    run_file_sync_controller(
                        controller,
                        config.root_directory.clone(),
                        idle_signal_weak,
                        rerender_rx,
                        seal_rx,
                        hold_rx,
                        (ready_sender, drained_sender),
                        seed_handover,
                        asset_seed,
                        fs,
                        change_source,
                        formats_for_loop,
                        shutdown.clone(),
                        start_reported,
                        SyncTicks::PRODUCTION,
                    ),
                );

                Shared::new(FileSyncStarted)
            }
        }));
    }

    Ok(())
}

/// Spawn the file-sync controller through the same single catch boundary as
/// the rest of the chain, with one disclosure more: a panic before
/// `start_reported` killed the controller mid-boot, so the vault is not
/// ingested at all — "edits do not reach disk" would understate it, and the
/// gates the start answers (the ready signal, the boot seed) only ever learn
/// that the controller "ended".
///
/// This handler also OWES every `unanswered` answer, so the sides waiting on
/// the start (the ready signal, the backlog, the boot seed) learn that the
/// controller ended only after the disclosure above stands. `start_reported`
/// says which of the two deaths this is, because the ready signal cannot: a
/// panic reaches this handler through the controller's own frame, and reading
/// that signal would see whatever the start had already sent.
fn spawn_file_sync_controller<F>(
    shutdown: &holon_api::lifecycle::SessionShutdown,
    disclosure: Option<Arc<dyn holon_filesystem::WritebackDisclosure>>,
    vault: PathBuf,
    start_reported: Arc<std::sync::atomic::AtomicBool>,
    unanswered: Vec<Unanswered>,
    task: F,
) where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    shutdown.spawn_disclosing_panic("file-sync-controller", task, move |message| {
        let cause = format!("the file sync controller panicked: {message}");
        if !start_reported.load(std::sync::atomic::Ordering::SeqCst) {
            if let Some(disclosure) = &disclosure {
                disclosure.vault_start_incomplete(&vault, "the initial scan", &cause);
            }
        }
        disclose_writeback_down(disclosure.as_deref(), &cause);
        for answer in &unanswered {
            answer.answer();
        }
    });
}

/// Spawn one task of the org write-back chain. When it panics, edits stop
/// reaching disk, so the panic is disclosed as degraded write-back.
fn spawn_writeback_task<F>(
    shutdown: &holon_api::lifecycle::SessionShutdown,
    component: &'static str,
    disclosure: Option<Arc<dyn holon_filesystem::WritebackDisclosure>>,
    task: F,
) where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    shutdown.spawn_disclosing_panic(component, task, move |message| {
        disclose_writeback_down(
            disclosure.as_deref(),
            &format!("{component} panicked: {message}"),
        )
    });
}

/// Org write-back is down for the rest of the process: edits still reach Loro
/// and SQL but no longer disk.
fn disclose_writeback_down(
    disclosure: Option<&dyn holon_filesystem::WritebackDisclosure>,
    detail: &str,
) {
    match disclosure {
        Some(d) => d.writeback_degraded(detail),
        None => tracing::error!(
            "{detail} — org write-back is DOWN for the rest of this process and no disclosure \
             seam is wired in this container"
        ),
    }
}

/// Marker resolved to start the backend-blind `FileSyncController`.
///
/// Registering the seams (`BlockReader` / `DocumentManager` / `BlockOrdering`)
/// and resolving this type spawns the controller over whatever the container
/// provides — no per-backend `spawn_*` call. Root-scoped, so the build+spawn
/// happens exactly once however many times it is resolved.
#[derive(Clone)]
pub struct FileSyncStarted;

/// A re-render request funnelled from the block-feed resolver task into the
/// org controller's single-owner `select!` loop (Phase 5: replaces the EventBus
/// `Consumer::ORG` block-event path).
pub enum OrgRerender {
    /// Fold this homed diff into the document's holder entry, then write the
    /// document back.
    Block {
        doc: EntityUri,
        delta: Box<holon_filesystem::BlockDelta>,
    },
    /// Fold into the holder WITHOUT writing: this diff belongs to a fresh
    /// subscription's initial snapshot, and the `All` that accompanies the
    /// snapshot renders every one of them in a single bulk pass. Per-block boot
    /// renders destabilise the cold-boot matview.
    Seed {
        doc: EntityUri,
        delta: Box<holon_filesystem::BlockDelta>,
    },
    /// The supervised stream restarted (or booted): drop all derived state. A
    /// complete re-seed follows on the next incarnation.
    Reset,
    /// No document could be resolved for a change, or a re-seed just landed —
    /// converge via a debounced re-render of every tracked file, read from the
    /// authority rather than the holder.
    All,
}

/// A re-render request plus the interactions that caused it.
///
/// The block feed publishes its diffs through a `futures-signals` map, which
/// carries values only, and both ends of this channel are tasks spawned at
/// container construction — so the writing context has to travel ON the
/// message or not at all.
pub struct RerenderMsg {
    pub rerender: OrgRerender,
    /// The writing contexts of the CDC batch behind this request: the parent
    /// first, consolidated co-writers after (ruling D3.a). Empty for boot
    /// seeding and for stream restarts, which no interaction asked for.
    pub origins: Vec<holon_api::BatchTraceContext>,
}

impl RerenderMsg {
    /// A request no interaction can claim.
    pub fn unattributed(rerender: OrgRerender) -> Self {
        Self {
            rerender,
            origins: Vec::new(),
        }
    }
}

/// The projection span for one coalesced write-back pass, tied to the
/// interactions the pass serves.
///
/// Attribution has to REPLACE the ambient parent — this runs on the controller
/// task, spawned at container construction, so that parent is the process boot,
/// the orphan this exists to remove. With nothing to bill (boot seeding, a
/// stream restart) the pass keeps that ambient parent instead: a boring parent
/// beats no parent.
pub fn block_feed_pass_span(drained: &[RerenderMsg]) -> tracing::Span {
    let origins: Vec<holon_api::BatchTraceContext> = drained
        .iter()
        .flat_map(|m| m.origins.iter().cloned())
        .collect();
    let contexts = holon_api::BatchTraceContext::resolve_all(&origins);
    if contexts.is_empty() {
        return tracing::info_span!("org.on_block_feed", messages = drained.len());
    }
    let span = tracing::info_span!(
        parent: None,
        "org.on_block_feed",
        messages = drained.len(),
    );
    holon_api::BatchTraceContext::attribute(&span, &contexts, "org.on_block_feed");
    span
}

/// Parse the combinator's document-relative previous-sibling id.
///
/// `home_by` carries ids as strings; the holder keys on [`EntityUri`]. An
/// unparseable id is a genuine defect in whatever minted it, so it surfaces as
/// an `Err` the caller escalates to a full re-render — never silently as
/// "first in its sibling group", which would reorder the document.
fn parse_prev(prev: Option<&str>) -> anyhow::Result<Option<EntityUri>> {
    match prev {
        None => Ok(None),
        Some(p) => Ok(Some(EntityUri::parse(p)?)),
    }
}

/// Where one block the feed homed is routed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockRoute {
    /// Render into this document.
    Document(EntityUri),
    /// Route nothing at all: the block is not vault content.
    Drop,
    /// No document owns the block — converge via the authoritative bulk pass.
    Recover,
}

/// The routing decision for one homed block, as a pure function of its home
/// and its own fields.
///
/// `Recover` is the designed recovery for vault content whose document cannot
/// be resolved, and it costs a re-render of EVERY tracked file — so only the
/// home that says a routing is MISSING may take it. A block the authority homed
/// `Untracked` appears in no tracked file at all: re-rendering the vault cannot
/// change anything about it.
pub fn route_homed_block(
    home: &DocHome,
    id: &EntityUri,
    parent_id: &EntityUri,
    properties: &std::collections::HashMap<String, holon_api::Value>,
) -> BlockRoute {
    if holon_api::is_proposal_block(properties) || holon_api::is_proposals_place(id, parent_id) {
        return BlockRoute::Drop;
    }
    match home {
        DocHome::Resolved(doc) => BlockRoute::Document(doc.clone()),
        DocHome::Untracked => BlockRoute::Drop,
        DocHome::Unresolvable(why) => {
            // ALLOW(fallback): the bulk recovery pass, disclosed here rather
            // than fired silently — an unannounced one is indistinguishable
            // from working routing. The break is named because the three
            // breaks ask for three different repairs.
            tracing::warn!(
                "[OrgMode] no document could be resolved for {id} (parent {parent_id}): {why} — \
                 converging through a re-render of every tracked file"
            );
            BlockRoute::Recover
        }
    }
}

/// The re-render request one homed `Upsert` becomes, or `None` when it routes
/// nowhere.
///
/// This is the production call site of [`route_homed_block`]: the feed loop
/// does no routing of its own, so a test driving this drives the real decision
/// AND the message the loop acts on, rather than a transcription of either.
pub fn route_upsert(
    home: &DocHome,
    block: &Block,
    prev: Option<&str>,
    seeding: bool,
) -> Option<OrgRerender> {
    let route = route_homed_block(home, &block.id, &block.parent_id, &block.properties);
    match (route, parse_prev(prev)) {
        (BlockRoute::Document(doc), Ok(prev)) => {
            let delta = Box::new(BlockDelta::Upsert {
                block: block.clone(),
                prev,
            });
            Some(if seeding {
                OrgRerender::Seed { doc, delta }
            } else {
                OrgRerender::Block { doc, delta }
            })
        }
        // Nothing owns this block: no document renders and no recovery arms.
        (BlockRoute::Drop, _) => None,
        // A document should own it but the walk could not name one, so recover
        // through the authoritative bulk pass.
        (BlockRoute::Recover, _) => Some(OrgRerender::All),
        (BlockRoute::Document(doc), Err(e)) => {
            tracing::error!(
                "[OrgMode] home_by homed block {} to {doc} with an unparseable \
                 previous sibling: {e} — falling back to full re-render",
                block.id
            );
            Some(OrgRerender::All)
        }
    }
}

/// The re-render request one homed `Remove` — a DEPARTURE — becomes, or `None`
/// when the document it left renders nothing.
///
/// A departure carries no block value, so the proposal predicates have nothing
/// to read; the home alone decides. Leaving an `Untracked` home means leaving
/// no document, which no file records — the vault-wide pass would re-render
/// every file to remove a block none of them contains.
pub fn route_remove(home: &DocHome, key: &str) -> Option<OrgRerender> {
    match (home, EntityUri::parse(key)) {
        (DocHome::Resolved(doc), Ok(id)) => Some(OrgRerender::Block {
            doc: doc.clone(),
            delta: Box::new(BlockDelta::Remove(id)),
        }),
        (DocHome::Untracked, _) => None,
        (DocHome::Unresolvable(why), _) => {
            // ALLOW(fallback): same vault-wide pass, same disclosure duty as
            // [`route_homed_block`] — a departure reaches this arm without
            // passing through it.
            tracing::warn!(
                "[OrgMode] no document could be resolved for the departing block {key}: {why} — \
                 converging through a re-render of every tracked file"
            );
            Some(OrgRerender::All)
        }
        (DocHome::Resolved(doc), Err(e)) => {
            tracing::error!(
                "[OrgMode] block feed Remove key {key:?} homed to {doc} is not a valid \
                 EntityUri: {e} — converging through a re-render of every tracked file"
            );
            Some(OrgRerender::All)
        }
    }
}

/// The controller's side of a [`BootSeedGate`]: its scan answer is taken when
/// the controller starts, so a controller that dies before the hand-over still
/// answers the seeder.
struct SeedHandover {
    gate: BootSeedGate,
    scan_answer: ScanReport,
}

/// Tell the seeder how the scan went and wait for its answer. A failed seed —
/// including one skipped because the scan could not run — is a boot failure.
async fn hand_over_to_boot_seed(
    handover: Option<SeedHandover>,
    scan: Result<(), String>,
    controller: &FileSyncController,
    root_directory: &std::path::Path,
    shutdown: &holon_api::lifecycle::SessionShutdown,
    failures: &mut Vec<(PathBuf, anyhow::Error)>,
) {
    let Some(SeedHandover { gate, scan_answer }) = handover else {
        return;
    };
    let scan_failed = scan.is_err();
    scan_answer.send(scan);
    if let Err(msg) = gate.wait_seeded(shutdown).await {
        let e = anyhow::anyhow!(msg);
        tracing::error!("[OrgMode] boot seed failed: {:#}", e);
        // One VaultStartIncomplete per vault stands at a time, so a seed the
        // failed scan skipped would hide the step that really failed.
        if !scan_failed {
            controller.disclose_start_incomplete("seeding the default layout", &e);
        }
        failures.push((root_directory.to_path_buf(), e));
    }
}

fn summarize_scan_failures(failures: &[(PathBuf, anyhow::Error)]) -> String {
    let summary = failures
        .iter()
        .map(|(p, e)| format!("{}: {}", p.display(), e))
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "OrgMode initial scan failed for {} file(s): {}",
        failures.len(),
        summary
    )
}

/// The vault's read-only files whose ids derive from their path
/// ([`DocumentIdentity::ByRecordedHome`](holon_core::DocumentIdentity)).
/// Nothing writes them back and none of their blocks can carry an id the boot
/// seed creates, so the watch loop ingests them after the boot, as its
/// lowest-priority work (D108.a).
struct VaultBacklog {
    pending: std::collections::VecDeque<PathBuf>,
}

impl VaultBacklog {
    /// Split `files` into the ones the boot ingests, in their order, and the
    /// backlog. A read-only format that reads ids from the content (LogSeq's
    /// `id::`) can name a seed block, so its files stay in the boot.
    fn partition(
        files: Vec<PathBuf>,
        formats: &holon_core::FormatRegistry,
    ) -> (Vec<PathBuf>, Self) {
        let mut boot = Vec::new();
        let mut pending = std::collections::VecDeque::new();
        for path in files {
            let adapter = formats
                .require(&path)
                .unwrap_or_else(|e| panic!("the vault walk returned a file: {e:#}"));
            match (adapter.write_tier(), adapter.document_identity()) {
                (holon_core::WriteTier::ReadOnly, holon_core::DocumentIdentity::ByRecordedHome) => {
                    pending.push_back(path)
                }
                _ => boot.push(path),
            }
        }
        (boot, Self { pending })
    }

    fn len(&self) -> usize {
        self.pending.len()
    }

    fn paths(&self) -> Vec<PathBuf> {
        self.pending.iter().cloned().collect()
    }

    /// The read of the next pending file, yielding its path. It only waits
    /// until the file is readable — the ingest reads it again — so a slow file
    /// parks the backlog's arm of the loop and nothing else.
    fn read_next(
        &mut self,
        fs: &Arc<dyn holon_filesystem::FileSystem>,
    ) -> Option<futures::future::BoxFuture<'static, PathBuf>> {
        let path = self.pending.pop_front()?;
        let fs = fs.clone();
        Some(Box::pin(async move {
            fs.read_to_string(&path).await.ok(); // ALLOW(ok): the ingest reads the file again and reports its failure
            path
        }))
    }
}

/// The backlog is ingested: one feed convergence, the page files it held
/// back, and the [`VaultBacklogDrained`] outcome.
async fn finish_backlog(
    controller: &mut FileSyncController,
    root_directory: &std::path::Path,
    total: usize,
    mut failures: Vec<(PathBuf, anyhow::Error)>,
    drained: FileWatcherReadySender,
) {
    if total > 0 {
        match controller.finish_backlog(30_000).await {
            Ok(()) => {
                if let Err(e) = controller.materialize_missing_page_files().await {
                    tracing::error!("[OrgMode] fileless-page materialization failed: {:#}", e);
                    controller
                        .disclose_start_incomplete("writing the files of pages that have none", &e);
                    failures.push((root_directory.to_path_buf(), e));
                }
            }
            Err(e) => {
                tracing::error!(
                    "[OrgMode] read-only backlog feed convergence failed: {:#}",
                    e
                );
                failures.push((root_directory.to_path_buf(), e));
            }
        }
        controller.disclose_backlog_ended();
    }
    if failures.is_empty() {
        tracing::info!("[OrgMode] read-only backlog ingested: {} file(s)", total);
        drained.signal_ready();
    } else {
        let msg = summarize_scan_failures(&failures);
        tracing::error!("[OrgMode] read-only backlog: {}", msg);
        controller.disclose_start_incomplete(
            "reading the read-only files",
            &anyhow::anyhow!(msg.clone()),
        );
        drained.signal_error(msg);
    }
}

/// Ingest one pre-existing vault file; `false` when nothing of it was read. A
/// refusal is disclosed by its format's condition; any other error joins
/// `failures`.
async fn ingest_at_boot(
    controller: &mut FileSyncController,
    file_path: PathBuf,
    failures: &mut Vec<(PathBuf, anyhow::Error)>,
) -> bool {
    use holon_filesystem::IngestOutcome;
    let t_file = std::time::Instant::now();
    let result = controller.on_file_changed(&file_path).await;
    // A file that waits comes again before the scan ends.
    let read = matches!(
        result,
        Ok(IngestOutcome::Ingested | IngestOutcome::WaitsForScan)
    );
    record_boot_ingest(file_path, t_file, result, failures);
    read
}

fn record_boot_ingest(
    file_path: PathBuf,
    t_file: std::time::Instant,
    result: anyhow::Result<holon_filesystem::IngestOutcome>,
    failures: &mut Vec<(PathBuf, anyhow::Error)>,
) {
    tracing::info!(
        target: "holon_latency",
        stage = "boot_file",
        ms = t_file.elapsed().as_millis() as u64,
        path = %file_path.display(),
        "holon_latency",
    );
    match result {
        Ok(_) => {}
        // As a scan failure it would raise the start-failed banner for the
        // same file again.
        Err(e)
            if e.downcast_ref::<holon_filesystem::AdapterRefusal>()
                .is_some() =>
        {
            tracing::warn!(
                "[OrgMode] existing file {} not read: {:#}; disclosed as a condition, \
                 not as a failed scan",
                file_path.display(),
                e
            );
        }
        Err(e) => {
            tracing::error!(
                "[OrgMode] Failed to process existing file {}: {}",
                file_path.display(),
                e
            );
            failures.push((file_path, e));
        }
    }
}

/// Re-stats every tracked file; a completed pass advances the polled watermark
/// to the change seq processed when it started.
async fn poll_pass(controller: &mut FileSyncController, idle: &OrgSyncIdleSignal) {
    let started_at = idle.processed_change_seq();
    match controller.poll_tracked_files().await {
        Ok(n) => {
            if n > 0 {
                tracing::debug!("[ORGSYNC_TRACE] poll ingested {} file(s)", n);
                idle.mark_progress();
            }
            idle.advance_polled_change_seq(started_at);
        }
        Err(e) => {
            tracing::debug!("[ORGSYNC_TRACE] poll ERROR: {}", e);
            tracing::error!("[OrgMode] poll_tracked_files error: {}", e);
        }
    }
}

/// How often the loop does each of its periodic passes.
struct SyncTicks {
    /// Re-stats every tracked file. One stat() per tracked file, so it scales
    /// with the vault; an `(mtime, size)` signature skips reading unchanged
    /// files.
    poll: std::time::Duration,
    /// Walks the full tree via `scan_directory` to pick up files created
    /// during notify's unarmed window on macOS. Expensive (rebuilds
    /// `ignore::WalkBuilder` gitignore DFAs) so deliberately infrequent.
    discovery: std::time::Duration,
    /// Drains an owed bulk re-render.
    rerender_flush: std::time::Duration,
}

impl SyncTicks {
    const PRODUCTION: Self = Self {
        poll: std::time::Duration::from_secs(5),
        discovery: std::time::Duration::from_secs(2),
        rerender_flush: std::time::Duration::from_millis(50),
    };

    fn every(period: std::time::Duration) -> tokio::time::Interval {
        let mut tick = tokio::time::interval(period);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tick
    }
}

/// What the discovery scans saw of the loop's progress.
#[derive(Default)]
struct Discovery {
    tick_at_last_scan: Option<u64>,
    tick_at_last_stamp: Option<u64>,
}

impl Discovery {
    /// Picks up new files. The loop is idle when nothing was processed since
    /// the scan before; the hashes of the files it wrote are recorded then,
    /// and at a clean stop. A failed record is retried only after the loop
    /// processes something.
    async fn pass(&mut self, controller: &mut FileSyncController, idle: &OrgSyncIdleSignal) {
        let tick = Some(idle.current_tick());
        if tick == self.tick_at_last_scan
            && tick != self.tick_at_last_stamp
            && controller.owes_hash_stamps()
            && idle.writeback_unsettled().is_empty()
        {
            self.tick_at_last_stamp = tick;
            if let Err(e) = controller.stamp_written_hashes().await {
                tracing::error!("[OrgMode] at idle: {:#}", e);
            }
        }
        match controller.poll_new_files().await {
            Ok(n) if n > 0 => {
                tracing::debug!("[ORGSYNC_TRACE] discovery ingested {} new file(s)", n);
                idle.mark_progress();
            }
            Ok(_) => {}
            Err(e) => {
                tracing::debug!("[ORGSYNC_TRACE] discovery ERROR: {}", e);
                tracing::error!("[OrgMode] poll_new_files error: {}", e);
            }
        }
        self.tick_at_last_scan = Some(idle.current_tick());
    }
}

/// Backend-blind FileSyncController driver: initialize, build the file watcher,
/// run the initial scan, hand over to the boot seed (when a [`BootSeedGate`]
/// is wired), signal readiness, arm the watcher, and run the main `select!`
/// loop. Shared by the Turso factory and the no-Turso bootstrap — neither path
/// knows which storage backend the controller's adapters use.
// Many arguments because this is the bootstrap seam both factories call with
// independently-built collaborators; grouping them is a wiring refactor.
#[allow(clippy::too_many_arguments)]
async fn run_file_sync_controller(
    mut controller: FileSyncController,
    root_directory: PathBuf,
    idle_signal_weak: std::sync::Weak<OrgSyncIdleSignal>,
    mut rerender_rx: tokio::sync::mpsc::UnboundedReceiver<Vec<RerenderMsg>>,
    mut seal_rx: tokio::sync::mpsc::UnboundedReceiver<BacklogSealRequest>,
    mut hold_rx: tokio::sync::mpsc::UnboundedReceiver<HoldQuestion>,
    (ready_sender, drained_sender): (FileWatcherReadySender, FileWatcherReadySender),
    mut seed_handover: Option<SeedHandover>,
    asset_seed: Option<AssetSeedGate>,
    fs: Arc<dyn holon_filesystem::FileSystem>,
    change_source: Arc<dyn holon_filesystem::FileChangeSource>,
    formats: Arc<holon_core::FormatRegistry>,
    shutdown: Arc<holon_api::lifecycle::SessionShutdown>,
    start_reported: Arc<std::sync::atomic::AtomicBool>,
    ticks: SyncTicks,
) {
    use tracing::Instrument;
    use tracing::error;
    use tracing::info;

    if let Some(gate) = asset_seed {
        if let Err(e) = gate.wait(&shutdown).await {
            controller.disclose_start_incomplete(
                "writing the default pages into the vault",
                &anyhow::anyhow!(e),
            );
        }
    }

    // Build the org filter bridge over the change-source port without arming
    // it yet — the slow recursive watch registration (9+s on macOS for the
    // notify adapter) is deferred until after signal_ready so the factory can
    // return immediately. The bridge subscribes before `initialize`, whose base
    // sweep writes the vault: a change it missed would stay unprocessed.
    let mut file_rx = tracing::info_span!("vault.startup.file_watcher_new_unarmed")
        .in_scope(|| {
            VaultFileWatcher::new(change_source.as_ref(), &root_directory, formats.clone())
        })
        .into_receiver();
    info!(
        "[OrgMode] File watcher built (unarmed) for: {}",
        root_directory.display()
    );

    let disclose_sync_not_started = controller.sync_not_started_disclosure();
    let init_result = async { controller.initialize().await }
        .instrument(tracing::info_span!("org.startup.controller_initialize"))
        .await;
    if let Err(e) = init_result {
        let msg = format!("FileSyncController initialization failed: {e:#}");
        error!("[OrgMode] {}", msg);
        // The loop below never runs: nothing syncs for the rest of the
        // process, and the user is told so.
        disclose_sync_not_started(&format!(
            "the file sync could not start, so changes to the files do not reach Holon and \
             edits in Holon do not reach the files: {e:#}"
        ));
        if let Some(handover) = seed_handover {
            handover.scan_answer.send(Err(msg.clone()));
        }
        drained_sender.signal_error(msg.clone());
        ready_sender.signal_error(msg);
        return;
    }

    // Initial scan ingests pre-existing files BEFORE
    // signal_ready so prime_seed_count's expected
    // block count can match immediately.
    //
    // Per-file failures are collected and propagated
    // through the ReadySignal — swallowing them at
    // ERROR-log level left downstream consumers
    // (LiveData mirrors, matview cursors) wedged
    // because partial-state writes never reconciled.
    let (scan_failures, mut backlog) = async {
        let org_files = match scan_vault_files(fs.as_ref(), &root_directory, &formats).await {
            Ok(files) => files,
            Err(e) => {
                let e = anyhow::Error::from(e)
                    .context(format!("initial scan of {}", root_directory.display()));
                controller.disclose_start_incomplete("reading the vault's files", &e);
                let scan = Err(format!("{e:#}"));
                let mut failures = vec![(root_directory.clone(), e)];
                hand_over_to_boot_seed(
                    seed_handover.take(),
                    scan,
                    &controller,
                    &root_directory,
                    &shutdown,
                    &mut failures,
                )
                .await;
                return (
                    failures,
                    VaultBacklog {
                        pending: Default::default(),
                    },
                );
            }
        };
        let (writable, backlog) = VaultBacklog::partition(org_files, &formats);
        controller.defer_to_backlog(&backlog.paths());
        let fs_warm = fs.clone();
        let preloaded: Vec<(std::path::PathBuf, Option<String>)> =
            futures::future::join_all(writable.into_iter().map(|p| {
                let fs_warm = fs_warm.clone();
                async move {
                    let content = fs_warm.read_to_string(&p).await.ok(); // ALLOW(ok): best-effort OS page-cache warmup; content is dropped below
                    (p, content)
                }
            }))
            .instrument(tracing::info_span!("org.initial_scan.parallel_read"))
            .await;
        let mut failures = Vec::new();
        // Boot ingest latency (Options 0+1): batch the per-file feed barrier.
        // `begin_initial_scan` makes each `on_file_changed` buffer its
        // feed-catch-up ids instead of paying an up-to-2s round-trip per file;
        // `finish_initial_scan` below does ONE convergence wait over the union
        // before `signal_ready`. `block_raw` is written synchronously per file,
        // so the per-file `get_blocks` count-check + `ordering.children`
        // propagation gate still cover intra-file correctness; only the
        // sidebar-facing `block`-matview feed is deferred. Scoped to the
        // initial scan — runtime edits keep the per-edit barrier.
        let files = preloaded.len();
        let t_scan = std::time::Instant::now();
        controller.begin_initial_scan();
        #[cfg(feature = "crash-injection")]
        if holon_filesystem::crash_injection::fires("initial_scan_ingest") {
            panic!("[crash-injection] the file-sync controller dies during the initial scan");
        }
        let mut all_read = true;
        for (file_path, _content) in preloaded {
            all_read &= ingest_at_boot(&mut controller, file_path, &mut failures).await;
        }
        for file_path in controller.take_waiting_files() {
            all_read &= ingest_at_boot(&mut controller, file_path, &mut failures).await;
        }
        // ONE end-of-scan convergence wait (30s loud ceiling). A stall becomes
        // a scan failure routed through the existing `signal_error` path below.
        // A file the scan refused is disclosed on its own and does not fail
        // the scan; a store that did not converge on the ingest does, since
        // the seed would then fill in blocks the files still own.
        let scan = match controller.finish_initial_scan(30_000).await {
            Ok(()) => Ok(()),
            Err(e) => {
                error!("[OrgMode] initial-scan feed convergence failed: {}", e);
                controller.disclose_start_incomplete("the initial scan", &e);
                let scan = Err(format!("{e:#}"));
                failures.push((root_directory.clone(), e));
                scan
            }
        };
        let converged = scan.is_ok();
        // The seed fills in what the files lack, so it runs on the ingested
        // vault, and the boot phase below (fileless-page materialization, the
        // copy-on-write seed baseline) runs on the seeded store.
        hand_over_to_boot_seed(
            seed_handover.take(),
            scan,
            &controller,
            &root_directory,
            &shutdown,
            &mut failures,
        )
        .await;
        if converged {
            if let Err(e) = controller.materialize_missing_page_files().await {
                error!("[OrgMode] fileless-page materialization failed: {}", e);
                controller
                    .disclose_start_incomplete("writing the files of pages that have none", &e);
                failures.push((root_directory.clone(), e));
            }
        }
        if let Err(e) = controller.settle_undone_deletions().await {
            error!(
                "[OrgMode] settling the undone deletions read at boot failed: {:#}",
                e
            );
            controller.disclose_start_incomplete("settling the deletions Holon undid", &e);
            failures.push((root_directory.clone(), e));
        }
        // Store-health sweep (BugFunnel row 295): repair title-less
        // (empty-content) `Page` doc-roots left by a broken convert/delete.
        // UNCONDITIONAL, after the scan — the ingest byte-identity fast-path
        // skips unchanged degraded files, so their heal cannot live in ingest;
        // it is a separate store-health concern owned by this one sweep (which
        // reaches the same heal implementation the file-watch path uses).
        // Idempotent; a healthy vault writes nothing.
        if let Err(e) = controller.heal_title_less_doc_roots().await {
            error!(
                "[OrgMode] title-less doc-root store-health sweep failed: {}",
                e
            );
            controller.disclose_start_incomplete("repairing pages without a title", &e);
            failures.push((root_directory.clone(), e));
        }
        // Boot seed/re-seed phase is over. From here a runtime user edit to a
        // copy-on-write seed doc (e.g. `block:__default__`) materializes its
        // vault file (copy-on-write); every boot re-seed write stayed virtual.
        controller.finish_boot_seeding();
        if all_read && failures.is_empty() {
            controller.files_read_since_the_join();
        }
        tracing::info!(
            target: "holon_latency",
            stage = "boot_ingest_total",
            ms = t_scan.elapsed().as_millis() as u64,
            files = files as u64,
            "holon_latency",
        );
        tracing::info!(
            "[OrgMode] initial scan complete: {} file(s) in {}ms, {} failure(s)",
            files,
            t_scan.elapsed().as_millis(),
            failures.len(),
        );
        (failures, backlog)
    }
    .instrument(tracing::info_span!("org.initial_scan.ingest"))
    .await;

    // Project rule: fail loud, never fake — but NEVER let one bad file kill
    // sync for every other file. A per-file initial-scan failure is surfaced
    // through the ready signal (`signal_error`), which the frontend turns into
    // a VISIBLE degraded-mode banner (see holon-app wiring `post_ready`), and
    // then we FALL THROUGH to arm() + the watch loop below so the healthy
    // files keep syncing and the user can fix the bad file live.
    //
    // Regression guard (dogfood 2026-07-10 ship-blocker): this used to
    // `return` early on ANY failure, so a single bad vault file left arm()
    // unspawned and every file's runtime sync dead while the window still
    // looked healthy — a silent sync death with no user-visible signal. The
    // detached-worker `panic!` that consumed this error at the wiring layer is
    // likewise replaced by the banner. Do NOT reinstate the early return.
    if !scan_failures.is_empty() {
        let msg = summarize_scan_failures(&scan_failures);
        error!("[OrgMode] {}", msg);
        ready_sender.signal_error(msg);
        // No early return — arm() + the watch loop run below regardless.
    } else {
        // Phase 1 fix: signal_ready BEFORE arm(). The
        // 9+ s `notify::watch(Recursive)` on macOS runs
        // detached in the background. Correctness during
        // the unarmed window is preserved by
        // `poll_external_changes`, which now also walks
        // the tree to discover new files via
        // `scan_directory` (see file_sync_controller.rs).
        // Without that Phase A→B extension, this fix
        // breaks `create_document`.
        ready_sender.signal_ready();
    }
    // The start reported its own outcome, whatever it was, so a panic from
    // here on is a runtime death and not an unfinished boot.
    start_reported.store(true, std::sync::atomic::Ordering::SeqCst);

    // Arm detached, on its own thread.
    // Holds a strong ref to the change source alive
    // forever via `pending::<()>().await` — dropping
    // it (e.g. the notify adapter's RecommendedWatcher)
    // silently stops event delivery into `file_rx`.
    // AbortOnDrop wraps the JoinHandle so this task
    // terminates when the outer file-watcher loop
    // exits via the Weak<OrgSyncIdleSignal> shutdown.
    let dir_for_arm = root_directory.clone();
    let source_for_arm = change_source.clone();
    let arm_task = tokio::spawn(
        async move {
            // Not `spawn_blocking`: the registration takes as long as the OS
            // takes, and a runtime shutting down waits for its blocking tasks.
            let (armed_tx, armed_rx) = tokio::sync::oneshot::channel();
            std::thread::Builder::new()
                .name("org-arm-watcher".into())
                .spawn(move || {
                    let r = source_for_arm.arm(&dir_for_arm);
                    // ALLOW(dropped-receiver): the controller shut down before
                    // the watch registered.
                    let _ = armed_tx.send((source_for_arm, r));
                })
                .expect("spawn the org watcher-arming thread");
            let r = armed_rx.await;
            match r {
                Ok((source, Ok(()))) => {
                    info!("[OrgMode] watcher armed");
                    let _kept = source;
                    std::future::pending::<()>().await;
                }
                Ok((_, Err(e))) => {
                    error!("[OrgMode] watch_recursive failed: {}", e);
                    disclose_sync_not_started(&format!(
                        "the vault could not be watched, so changes to its files are picked up \
                         by polling, up to 2 s late: {e}"
                    ));
                }
                Err(e) => {
                    error!("[OrgMode] the watcher-arming thread panicked: {}", e);
                    disclose_sync_not_started(&format!(
                        "watching the vault panicked, so changes to its files are picked up by \
                         polling, up to 2 s late: {e}"
                    ));
                }
            }
        }
        .instrument(tracing::info_span!("org.startup.arm_watcher_blocking")),
    );
    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _arm_keepalive = AbortOnDrop(arm_task);

    // Main loop: handle file changes and EventBus block events.
    //
    // `ticks.poll` and `ticks.discovery` backstop the notify-driven `file_rx`
    // path: a missed FSEvent is a latency blip of at most one period.
    let mut poll_tick = SyncTicks::every(ticks.poll);
    let mut discovery_tick = SyncTicks::every(ticks.discovery);
    // Coalesce mark_processed across bursty events; flushes
    // Coalesce orphan-event full re-renders. Events that
    // lack routing_doc_uri (and whose payload parent_id
    // doesn't resolve via on_block_changed) used to trigger
    // re_render_all_tracked per event — O(events × tracked
    // files) IO + segment-chain lookups during bursty
    // initial scans. The flag is set in the event arm; a
    // 50ms ticker drains it with a single re-render pass.
    let mut pending_full_rerender = false;
    let mut rerender_flush_tick = SyncTicks::every(ticks.rerender_flush);
    let mut discovery = Discovery::default();
    let backlog_total = backlog.len();
    let mut backlog_failures = Vec::new();
    let mut backlog_disclosed_at = std::time::Instant::now();
    let mut backlog_read = backlog.read_next(&fs);
    let mut drained_sender = Some(drained_sender);
    let mut ingest_writer = Some(controller.take_ingest_writer());
    if backlog_read.is_some() {
        info!(
            "[OrgMode] read-only backlog: {} file(s) after the boot",
            backlog_total
        );
        controller.disclose_backlog_progress(0, backlog_total);
    } else {
        finish_backlog(
            &mut controller,
            &root_directory,
            backlog_total,
            Vec::new(),
            drained_sender.take().expect("taken once"),
        )
        .await;
    }
    loop {
        // Session-alive check: if the strong refs to
        // OrgSyncIdleSignal have all been dropped, the
        // owning FrontendSession is gone — exit.
        let Some(idle_signal_for_task) = idle_signal_weak.upgrade() else {
            info!("[OrgMode] file-watcher loop exiting (session dropped)");
            return;
        };
        tokio::select! {
            // `biased`, first arm: the loop stops between operations rather
            // than mid-write, and a busy vault cannot starve the shutdown.
            biased;
            () = shutdown.cancelled() => {
                if let Err(e) = controller.stamp_written_hashes().await {
                    error!("[OrgMode] at stop: {:#}", e);
                }
                info!("[OrgMode] file-watcher loop exiting (session shutdown)");
                return;
            }
            // Before the backlog arm, else a long backlog starves the seal; between
            // two arms, so the backlog file in flight is complete.
            Some(answer) = seal_rx.recv() => {
                // A repeated seal, as from a second shutdown, finds the writer gone.
                let left = if ingest_writer.take().is_some() {
                    backlog.len() + usize::from(backlog_read.take().is_some())
                } else {
                    0
                };
                if left > 0 {
                    let msg = format!(
                        "the read-only backlog stopped at shutdown: {} of {backlog_total} \
                         file(s) ingested, the next boot ingests the other {left}",
                        backlog_total - left
                    );
                    info!("[OrgMode] {msg}");
                    drained_sender
                        .take()
                        .expect("a backlog with files left has not ended")
                        .signal_error(msg);
                }
                // The shutdown may have stopped waiting; the seal stands either way.
                let _ = answer.send(());
            }
            Some((page, answer)) = hold_rx.recv() => {
                // The end of the share may have stopped waiting.
                let _ = answer.send(controller.hold_of(&page));
            }
            Some((maybe_evt, change_seq)) = file_rx.recv() => {
                let _pass = idle_signal_for_task.enter_pass();
                match maybe_evt {
                    Some(FileEvent::Changed(file_path)) => {
                        tracing::debug!("[ORGSYNC_TRACE] file_rx -> on_file_changed({})", file_path.display());
                        if let Err(e) = controller.on_file_changed(&file_path).await {
                            tracing::debug!(
                                "[ORGSYNC_TRACE] on_file_changed ERROR for {}: {}",
                                file_path.display(), e
                            );
                            // The controller already disclosed a refusal (WARN + condition).
                            if e.downcast_ref::<holon_filesystem::AdapterRefusal>().is_none() {
                                error!(
                                    "[OrgMode] File change error {}: {}",
                                    file_path.display(), e
                                );
                            }
                        } else {
                            tracing::debug!("[ORGSYNC_TRACE] on_file_changed OK for {}", file_path.display());
                        }
                        idle_signal_for_task.mark_progress();
                    }
                    Some(FileEvent::Renamed { from, to }) => {
                        tracing::debug!("[ORGSYNC_TRACE] file_rx -> on_file_renamed({} -> {})", from.display(), to.display());
                        if let Err(e) = controller.on_file_renamed(&from, &to).await {
                            tracing::debug!(
                                "[ORGSYNC_TRACE] on_file_renamed ERROR for {} -> {}: {}",
                                from.display(), to.display(), e
                            );
                            // The controller already disclosed a refusal (WARN + condition).
                            if e.downcast_ref::<holon_filesystem::AdapterRefusal>().is_none() {
                                error!(
                                    "[OrgMode] File rename error {} -> {}: {}",
                                    from.display(), to.display(), e
                                );
                            }
                        } else {
                            tracing::debug!("[ORGSYNC_TRACE] on_file_renamed OK for {} -> {}", from.display(), to.display());
                        }
                        idle_signal_for_task.mark_progress();
                    }
                    None => {}
                }
                // Advance even on error / filtered events: the change was
                // handled (errors are surfaced above); a wedged watermark
                // would turn one logged failure into every later
                // wait_for_change_seq timing out.
                idle_signal_for_task.advance_change_seq(change_seq);
            }
            () = idle_signal_for_task.writeback_net.fired() => {
                let _pass = idle_signal_for_task.enter_pass();
                if let Err(e) = controller.drive_writeback_net().await {
                    error!("[OrgMode] write-back net error: {:#}", e);
                }
                idle_signal_for_task.mark_progress();
            }
            _ = poll_tick.tick() => {
                poll_pass(&mut controller, &idle_signal_for_task).await;
            }
            () = idle_signal_for_task.poll_requested.notified() => {
                poll_pass(&mut controller, &idle_signal_for_task).await;
            }
            _ = discovery_tick.tick() => {
                discovery.pass(&mut controller, &idle_signal_for_task).await;
            }
            () = idle_signal_for_task.scan_requested.notified() => {
                let asked = idle_signal_for_task
                    .scans_asked
                    .load(std::sync::atomic::Ordering::Acquire);
                discovery.pass(&mut controller, &idle_signal_for_task).await;
                idle_signal_for_task
                    .scans_answered
                    .store(asked, std::sync::atomic::Ordering::Release);
            }
            Some(mut drained) = rerender_rx.recv() => {
                // One message holds one whole burst of the feed, so no render
                // sees an order between two of its diffs. Draining the bursts
                // behind it spends one render per DOCUMENT on all of them.
                // Held for the whole pass, not just bumped at the end: a
                // waiter must see the pass busy through its renders.
                let _pass = idle_signal_for_task.enter_pass();
                while let Ok(next) = rerender_rx.try_recv() {
                    drained.extend(next);
                }
                let processed: Vec<String> =
                    drained.iter().map(|m| QueuedRenders::key(&m.rerender)).collect();
                let span = block_feed_pass_span(&drained);
                async {
                    // Order is preserved and `Reset` is a barrier: it means the
                    // stream that produced everything before it is gone, so any
                    // fold accumulated earlier in this batch must be discarded
                    // with the holder rather than rendered after the reset.
                    let mut pending_blocks: Vec<(EntityUri, BlockDelta)> = Vec::new();
                    for msg in drained {
                        match msg.rerender {
                            OrgRerender::Block { doc, delta } => {
                                pending_blocks.push((doc, *delta));
                            }
                            OrgRerender::Seed { doc, delta } => {
                                controller.apply_block_delta(&doc, &delta);
                            }
                            OrgRerender::Reset => {
                                pending_blocks.clear();
                                controller.reset_holder();
                            }
                            OrgRerender::All => {
                                pending_full_rerender = true;
                                idle_signal_for_task.set_bulk_pending(true);
                            }
                        }
                    }

                    if !pending_blocks.is_empty() {
                        for (doc, verdict) in
                            controller.on_block_changed_coalesced(&pending_blocks).await
                        {
                            match verdict {
                                Ok(BlockChangeVerdict::Handled) => { note_doc_written_from_holder(); }
                                // ALLOW(fallback): doc resolved to no tracked file → full re-render
                                Ok(BlockChangeVerdict::NeedsBulkPass) => {
                                    pending_full_rerender = true;
                                    idle_signal_for_task.set_bulk_pending(true);
                                }
                                Err(e) => assert!(
                                    holon_filesystem::already_disclosed(&e),
                                    "the controller returned an undisclosed write-back error \
                                     for {doc}: {e:#}"
                                ),
                            }
                        }
                    }
                }.instrument(span).await;
                idle_signal_for_task.queued_renders.done(processed);
                idle_signal_for_task.mark_progress();
            }
            _ = rerender_flush_tick.tick(), if pending_full_rerender => {
                // The heaviest pass in the loop — a re-render of EVERY tracked
                // file — and the one every supervised Reset routes through, so
                // boot and every restart pay it. Unguarded it was the largest
                // window in which a settle read quiet.
                let _pass = idle_signal_for_task.enter_pass();
                pending_full_rerender = false;
                idle_signal_for_task.set_bulk_pending(false);
                // Recovery reseeds carry no per-block Remove intent — departures and
                // deletions route as `OrgRerender::Block { Remove }` and ground per
                // file via `on_block_changed`, so the bulk pass never needs a
                // sanctioned set.
                if let Err(e) = controller
                    .re_render_all_tracked(&std::collections::HashSet::new())
                    .await
                {
                    error!("[OrgMode] re_render_all_tracked (debounced) error: {:#}", e);
                }
                idle_signal_for_task.mark_progress();
            }
            // Last under `biased`: a read-only file waits for every other arm.
            // Neither a pass nor progress — a settle waits for the user's
            // writes, not for the backlog.
            path = async {
                backlog_read.as_mut().expect("the arm runs only with a pending read").await
            }, if backlog_read.is_some() && ingest_writer.is_some() => {
                backlog_read = backlog.read_next(&fs);
                let t_file = std::time::Instant::now();
                let writer = ingest_writer.as_mut().expect("the arm guard holds the writer");
                let result = controller.ingest_backlog_file(writer.doc(&path)).await;
                record_boot_ingest(path, t_file, result, &mut backlog_failures);
                let done = backlog_total - backlog.len() - usize::from(backlog_read.is_some());
                if backlog_read.is_none() {
                    finish_backlog(
                        &mut controller,
                        &root_directory,
                        backlog_total,
                        std::mem::take(&mut backlog_failures),
                        drained_sender.take().expect("the backlog ends once"),
                    )
                    .await;
                } else if backlog_disclosed_at.elapsed() >= std::time::Duration::from_secs(1) {
                    backlog_disclosed_at = std::time::Instant::now();
                    controller.disclose_backlog_progress(done, backlog_total);
                }
            }
        }
    }
}

#[cfg(test)]
mod boot_seed_gate_tests {
    use holon_api::lifecycle::SessionShutdown;

    use super::*;

    #[tokio::test]
    async fn an_answer_dropped_unsent_wakes_the_waiter_with_an_error() {
        let gate = BootSeedGate::new();
        let shutdown = SessionShutdown::new();
        let answer = gate.scan_unanswered();
        let controller = tokio::spawn(async move {
            let _answer = answer;
            panic!("the controller dies before it reports the scan");
        });
        assert!(controller.await.unwrap_err().is_panic());
        let err = gate
            .wait_scanned(&shutdown)
            .await
            .expect_err("a dead controller must not read as a successful scan");
        assert!(err.contains("ended before it reported"), "got: {err}");
    }

    #[tokio::test]
    async fn a_sent_answer_is_not_overwritten_when_it_drops() {
        let gate = BootSeedGate::new();
        gate.seed_answer().send(Ok(()));
        assert_eq!(gate.wait_seeded(&SessionShutdown::new()).await, Ok(()));
    }

    #[tokio::test]
    async fn the_wait_ends_when_the_session_shuts_down() {
        let gate = BootSeedGate::new();
        let _unanswered = gate.seed_answer();
        let shutdown = SessionShutdown::new();
        shutdown.token().cancel();
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            gate.wait_seeded(&shutdown),
        )
        .await
        .expect("the wait must observe the shutdown")
        .expect_err("no seed was reported");
        assert!(err.contains("shut down"), "got: {err}");
    }
}

#[cfg(test)]
mod writeback_panic_tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct Recorder {
        degraded: Mutex<Vec<String>>,
        incomplete_start: Mutex<Vec<String>>,
        /// Read at the moment the incomplete start is disclosed: the gate must
        /// still be unanswered then.
        gate_under_disclosure: Mutex<Option<BootSeedGate>>,
        gate_was_unanswered: Mutex<Vec<bool>>,
    }

    impl holon_filesystem::WritebackDisclosure for Recorder {
        fn writeback_degraded(&self, detail: &str) {
            self.degraded.lock().unwrap().push(detail.to_string());
        }
        fn writeback_stalled(&self, _: &std::path::Path, _: &str) {}
        fn writeback_resumed(&self, _: &std::path::Path) {}
        fn writeback_lossy(&self, _: &std::path::Path, _: &str) {}
        fn writeback_faithful(&self, _: &std::path::Path) {}
        fn ingest_refused(&self, _: &std::path::Path, _: &str, _: &str) {}
        fn ingest_recovered(&self, _: &std::path::Path) {}
        fn vault_file_emptied(&self, _: &std::path::Path, _: &str) {}
        fn block_in_two_files(
            &self,
            _: &holon_api::EntityUri,
            _: &holon_api::EntityUri,
            _: Option<&std::path::Path>,
            _: &[&std::path::Path],
            _: bool,
        ) {
        }
        fn block_in_one_file_again(&self, _: &holon_api::EntityUri) {}
        fn deleted_block_kept_in_file(&self, _: &holon_api::EntityUri, _: &std::path::Path) {}
        fn deletion_undone(
            &self,
            _: &holon_api::EntityUri,
            _: &std::path::Path,
            _: &[&std::path::Path],
        ) {
        }
        fn undone_deletion_resolved(&self, _: &holon_api::EntityUri) {}
        fn deletion_ended_by_edit(&self, _: &holon_api::EntityUri, _: &std::path::Path) {}
        fn deleted_block_changed_in_holon(&self, _: &holon_api::EntityUri, _: &std::path::Path) {}
        fn companion_page_id_overruled(
            &self,
            _: &str,
            _: &holon_api::EntityUri,
            _: &holon_api::EntityUri,
        ) {
        }
        fn file_edit_overruled(
            &self,
            _: &holon_api::EntityUri,
            _: &std::path::Path,
            _: &str,
            _: holon_conditions::HolonChange,
            _: &std::path::Path,
        ) {
        }
        fn holon_edit_overruled(
            &self,
            _: &holon_api::EntityUri,
            _: &std::path::Path,
            _: &str,
            _: &[String],
            _: &std::path::Path,
        ) {
        }
        fn vault_sync_not_started(&self, _: &std::path::Path, _: &str) {}
        fn vault_state_unreadable(&self, _: &std::path::Path, _: &std::path::Path, _: &str) {}
        fn vault_start_incomplete(&self, _: &std::path::Path, step: &str, cause: &str) {
            if let Some(gate) = self.gate_under_disclosure.lock().unwrap().as_ref() {
                self.gate_was_unanswered
                    .lock()
                    .unwrap()
                    .push(gate.scanned.borrow().is_none());
            }
            self.incomplete_start
                .lock()
                .unwrap()
                .push(format!("{step}: {cause}"));
        }
        fn vault_backlog_ingesting(&self, _: &std::path::Path, _: usize, _: usize) {}
        fn vault_backlog_ingested(&self, _: &std::path::Path) {}
        fn written_files_unrecorded(&self, _: &std::path::Path, _: &[&std::path::Path], _: &str) {}
        fn written_files_recorded(&self, _: &std::path::Path) {}
        fn deleted_block_gone_from_file(&self, _: &holon_api::EntityUri) {}
    }

    #[tokio::test]
    async fn a_panicking_writeback_consumer_raises_writeback_degraded() {
        let shutdown = holon_api::lifecycle::SessionShutdown::new();
        let recorder = Arc::new(Recorder::default());

        spawn_writeback_task(
            &shutdown,
            "org-writeback-consumer",
            Some(recorder.clone() as Arc<dyn holon_filesystem::WritebackDisclosure>),
            async { panic!("the consumer panicked on a diff") },
        );
        shutdown
            .shutdown(holon_api::lifecycle::DEFAULT_SHUTDOWN_TIMEOUT)
            .await
            .expect("a panicked task has stopped");

        assert_eq!(
            *recorder.degraded.lock().unwrap(),
            vec!["org-writeback-consumer panicked: the consumer panicked on a diff".to_string()],
            "a dead write-back consumer must raise WritebackDegraded"
        );
    }

    /// The order the boot depends on: whatever wakes on the scan gate finds
    /// the death already disclosed, so a reader of the conditions can never
    /// see an unexplained "the controller ended".
    #[tokio::test]
    async fn a_controller_that_panics_discloses_before_it_answers_the_scan_gate() {
        let shutdown = holon_api::lifecycle::SessionShutdown::new();
        let recorder = Arc::new(Recorder::default());
        let gate = BootSeedGate::new();

        spawn_file_sync_controller(
            &shutdown,
            Some(recorder.clone() as Arc<dyn holon_filesystem::WritebackDisclosure>),
            PathBuf::from("/vault"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            vec![gate.scan_unanswered()],
            async { panic!("the controller dies during the initial scan") },
        );

        let err = gate
            .wait_scanned(&shutdown)
            .await
            .expect_err("a dead controller must not read as a successful scan");
        let disclosed = recorder.incomplete_start.lock().unwrap().clone();
        assert_eq!(
            disclosed.len(),
            1,
            "the scan answer arrived before the disclosure stood: {disclosed:?}"
        );
        assert!(
            disclosed[0].starts_with("the initial scan: the file sync controller panicked"),
            "got: {}",
            disclosed[0]
        );
        assert!(err.contains("ended before it reported"), "got: {err}");
    }

    /// A controller that reported its start and dies later did not fail to
    /// start: the write-back disclosure stands alone.
    #[tokio::test]
    async fn a_controller_that_panics_after_the_start_raises_no_incomplete_start() {
        let shutdown = holon_api::lifecycle::SessionShutdown::new();
        let recorder = Arc::new(Recorder::default());

        spawn_file_sync_controller(
            &shutdown,
            Some(recorder.clone() as Arc<dyn holon_filesystem::WritebackDisclosure>),
            PathBuf::from("/vault"),
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
            Vec::new(),
            async { panic!("the loop dies on an edit") },
        );
        shutdown
            .shutdown(holon_api::lifecycle::DEFAULT_SHUTDOWN_TIMEOUT)
            .await
            .expect("a panicked task has stopped");

        assert_eq!(
            *recorder.incomplete_start.lock().unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(recorder.degraded.lock().unwrap().len(), 1);
    }

    /// No second task can observe this order: the handler never yields, so a
    /// waiter woken by `answer()` sits in the worker's LIFO slot until the
    /// handler has returned. The gate is read inside the disclosure instead.
    #[tokio::test]
    async fn the_scan_gate_is_still_unanswered_when_the_death_is_disclosed() {
        let shutdown = holon_api::lifecycle::SessionShutdown::new();
        let recorder = Arc::new(Recorder::default());
        let gate = BootSeedGate::new();
        *recorder.gate_under_disclosure.lock().unwrap() = Some(gate.clone());

        spawn_file_sync_controller(
            &shutdown,
            Some(recorder.clone() as Arc<dyn holon_filesystem::WritebackDisclosure>),
            PathBuf::from("/vault"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            vec![gate.scan_unanswered()],
            async { panic!("the controller dies during the initial scan") },
        );
        let _ = gate
            .wait_scanned(&shutdown)
            .await
            .expect_err("a dead controller must not read as a successful scan");

        assert_eq!(
            *recorder.gate_was_unanswered.lock().unwrap(),
            vec![true],
            "the scan gate was already answered when the death was disclosed"
        );
    }
}
