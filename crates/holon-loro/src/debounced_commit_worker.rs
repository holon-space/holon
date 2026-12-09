//! Generic debounced commit worker.
//!
//! Shared skeleton used by [`super::loro_share_backend::SaveWorker`] and
//! [`super::loro_share_backend::SyncWorker`]:
//!
//! 1. `LoroDoc::subscribe_root` → a `Notify` waker, optionally filtered by a
//!    caller-supplied predicate on `DiffEvent` (e.g. "local-origin commits
//!    only").
//! 2. Task loop: wait on notify, sleep for the debounce window, drain any
//!    notifications that piled up during the sleep (so a typing burst coalesces
//!    into a single work call), run the async work callback.
//!
//! The callback MUST NOT hold a Loro write lock across an await — the
//! outer `LoroShareBackend` relies on tight lock scopes to keep the
//! global doc available to other writers. The worker itself never
//! touches the doc; it only wakes on changes.
//!
//! Errors from the work callback are surfaced through `tracing::error!`
//! with the configured `worker_name` tag plus any per-error context the
//! callback provides. The loop does NOT exit on error and does not retry by
//! itself: the next commit or the stop runs the next call. A failed call
//! leaves its commits uncovered, so a stop runs one more call and returns its
//! result.
//!
//! TODO: `crates/holon/src/sync/loro_sync_controller.rs:179-184` has a
//! structurally similar `subscribe_root + Notify` pattern but without a
//! debounce window. Unifying it into this worker would require adding
//! `Duration::ZERO` handling (skip the sleep entirely). Not done in
//! this pass because the controller has a different lifecycle (explicit
//! `run_loop` + error counter) and folding it in would require more
//! surgery than a simple worker swap.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use futures::FutureExt;
use loro::LoroDoc;
use loro::event::DiffEvent;
use tokio::sync::Notify;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Duration;

/// A filter predicate for subscribe_root events. Return `true` to wake
/// the worker, `false` to ignore the event. Used by the sync worker to
/// skip `Import` events (remote-origin commits just applied by the sync
/// protocol) so re-syncing them back out doesn't churn forever.
///
/// Called synchronously inside the Loro callback — must be cheap and
/// must not block.
pub type EventFilter = Arc<dyn Fn(&DiffEvent<'_>) -> bool + Send + Sync>;

/// Always-fire filter: any commit wakes the worker.
pub fn any_commit() -> EventFilter {
    Arc::new(|_| true)
}

/// Only wake on local-origin commits (skip `Import` events applied by
/// the sync protocol).
pub fn local_only() -> EventFilter {
    Arc::new(|event| event.triggered_by == loro::EventTriggerKind::Local)
}

/// Work-tracking counters shared between the Loro callback and the
/// worker loop. `enqueued` counts accepted commit events; `completed`
/// is raised to the `enqueued` value a work call covered, once that
/// call returns. The worker is idle exactly when the two are equal.
struct Quiesce {
    enqueued: AtomicU64,
    completed: AtomicU64,
    idle: Notify,
}

impl Quiesce {
    fn is_idle(&self) -> bool {
        self.completed.load(Ordering::SeqCst) >= self.enqueued.load(Ordering::SeqCst)
    }
}

/// The error of a worker's stop: its last work call failed, or its task
/// panicked.
pub type StopError = Box<dyn std::error::Error + Send + Sync>;

/// Handle for a running debounced commit worker. [`Self::stop`] and
/// [`Self::cancel`] end the task and wait for it; dropping the handle aborts
/// the task without waiting. Either way the Loro callback is unregistered.
pub struct DebouncedCommitWorkerHandle {
    subscription: Option<loro::Subscription>,
    task: Option<JoinHandle<Result<(), StopError>>>,
    stop: Option<oneshot::Sender<()>>,
    worker_name: &'static str,
    quiesce: Arc<Quiesce>,
    #[cfg(test)]
    done: tokio::sync::watch::Receiver<()>,
    #[cfg(test)]
    release_on_end: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

impl DebouncedCommitWorkerHandle {
    /// A detachable view of this worker's idleness. Cloneable and
    /// independent of the handle's lifetime, so a caller can await
    /// quiescence without holding the lock that guards the handle.
    pub fn quiesce(&self) -> WorkerQuiesce {
        WorkerQuiesce(self.quiesce.clone())
    }
}

/// Observer of one worker's idleness, obtained from
/// [`DebouncedCommitWorkerHandle::quiesce`].
#[derive(Clone)]
pub struct WorkerQuiesce(Arc<Quiesce>);

impl WorkerQuiesce {
    /// True when every commit event accepted so far has been covered by
    /// a completed work call — no debounce window pending, no work call
    /// in flight.
    pub fn is_idle(&self) -> bool {
        self.0.is_idle()
    }

    /// Resolve once the worker is idle. A commit that arrives while
    /// waiting keeps the wait alive, so on return every side effect of
    /// every commit made before the call has hit its destination — for
    /// the save worker, that means the snapshot rename has completed
    /// and no `.tmp` of ours is on disk.
    ///
    /// Never times out, and never resolves if the worker task was
    /// aborted mid-work; a caller that needs a bound must impose one.
    pub async fn wait_idle(&self) {
        loop {
            let notified = self.0.idle.notified();
            tokio::pin!(notified);
            // Arm before the check so a completion racing the check
            // still wakes us.
            notified.as_mut().enable();
            if self.0.is_idle() {
                return;
            }
            notified.await;
        }
    }
}

impl DebouncedCommitWorkerHandle {
    /// Resolves once the worker's task has ended, whoever holds the handle.
    #[cfg(test)]
    pub(crate) fn finished(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut done = self.done.clone();
        async move { while done.changed().await.is_ok() {} }
    }

    /// [`Self::stop`] and [`Self::cancel`] send on `release` before they
    /// join, so a work call a test holds can complete; a drop does not.
    #[cfg(test)]
    pub(crate) fn release_on_end(&self, release: std::sync::mpsc::Sender<()>) {
        *self.release_on_end.lock().unwrap() = Some(release);
    }

    #[cfg(test)]
    fn release_held_work(&self) {
        if let Some(release) = self.release_on_end.lock().unwrap().take() {
            release.send(()).ok();
        }
    }

    /// Stop the worker: a commit still in its debounce window gets one last
    /// work call, a running work call completes, then the task ends. When
    /// this returns, no work call of this worker runs or starts. When the last
    /// work call failed, the stop runs one more and returns its error.
    pub async fn stop(mut self) -> Result<(), StopError> {
        drop(self.subscription.take());
        let task = self.task.take().expect("a handle ends once");
        // The task holds the receiver until it ends; if it already ended,
        // its join below reports why.
        self.stop.take().expect("a handle ends once").send(()).ok();
        #[cfg(test)]
        self.release_held_work();
        self.join(task).await
    }

    /// End the worker without the last work call: a commit in its debounce
    /// window is dropped, a running work call ends at its next await. When
    /// this returns, no work call of this worker runs or starts.
    pub async fn cancel(mut self) -> Result<(), StopError> {
        drop(self.subscription.take());
        let task = self.task.take().expect("a handle ends once");
        task.abort();
        #[cfg(test)]
        self.release_held_work();
        self.join(task).await
    }

    async fn join(&self, task: JoinHandle<Result<(), StopError>>) -> Result<(), StopError> {
        match task.await {
            Ok(last) => last.map_err(|e| format!("{} worker: {e:#}", self.worker_name).into()),
            Err(e) if e.is_cancelled() => Ok(()),
            Err(e) => Err(format!("{} worker: {e}", self.worker_name).into()),
        }
    }
}

impl Drop for DebouncedCommitWorkerHandle {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

/// Spawn a debounced commit worker.
///
/// The generic parameters are:
/// - `F`: the work factory — called each time the debounce fires. Must return a
///   fresh `Future` (so it can be called repeatedly). Using a factory rather
///   than a `FnMut() -> Future` lets the caller close over whatever `Arc` state
///   it needs and produce fresh futures without &mut bookkeeping.
/// - `Fut`: the future type the factory returns. Must be `Send` + the `Result`
///   it resolves to is printed via `{:#}` on error.
///
/// `worker_name` is used purely for `tracing` spans — something like
/// `"save"` or `"sync"`.
pub fn spawn<F, Fut>(
    doc: Arc<LoroDoc>,
    filter: EventFilter,
    debounce: Duration,
    worker_name: &'static str,
    mut work: F,
) -> DebouncedCommitWorkerHandle
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>> + Send + 'static,
{
    let notify = Arc::new(Notify::new());
    let notify_cb = notify.clone();
    let filter_cb = filter;
    let quiesce = Arc::new(Quiesce {
        enqueued: AtomicU64::new(0),
        completed: AtomicU64::new(0),
        idle: Notify::new(),
    });
    let quiesce_cb = quiesce.clone();
    let subscription = doc.subscribe_root(Arc::new(move |event| {
        if filter_cb(&event) {
            quiesce_cb.enqueued.fetch_add(1, Ordering::SeqCst);
            notify_cb.notify_one();
        }
    }));

    let quiesce_task = quiesce.clone();
    #[cfg(test)]
    let (done_tx, done) = tokio::sync::watch::channel(());
    let (stop, mut stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        #[cfg(test)]
        let _ends_with_the_task = done_tx;
        // The last work call failed and no call succeeded since.
        let mut failed = false;
        loop {
            let stopping = tokio::select! {
                biased;
                _ = &mut stopped => true,
                _ = notify.notified() => {
                    tokio::select! {
                        biased;
                        _ = &mut stopped => true,
                        // ALLOW(physical_time): tokio time, which the tests
                        // pause and advance.
                        _ = tokio::time::sleep(debounce) => false,
                    }
                }
            };
            if stopping && quiesce_task.is_idle() && !failed {
                return Ok(());
            }
            // Drain any notifications that fired during the sleep so
            // one work call covers the whole burst.
            while notify.notified().now_or_never().is_some() {}
            // Read the enqueue counter BEFORE the work call: anything
            // arriving during the call is deliberately not covered by
            // it, and leaves the worker non-idle for another round.
            let covered = quiesce_task.enqueued.load(Ordering::SeqCst);
            let outcome = work().await;
            quiesce_task.completed.fetch_max(covered, Ordering::SeqCst);
            quiesce_task.idle.notify_waiters();
            if stopping {
                return outcome;
            }
            failed = outcome.is_err();
            if let Err(e) = outcome {
                tracing::error!(
                    worker = worker_name,
                    error = %format!("{e:#}"),
                    "[debounced_commit_worker] work callback failed"
                );
            }
        }
    });

    DebouncedCommitWorkerHandle {
        subscription: Some(subscription),
        task: Some(task),
        stop: Some(stop),
        worker_name,
        quiesce,
        #[cfg(test)]
        done,
        #[cfg(test)]
        release_on_end: std::sync::Mutex::new(None),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use loro::TreeID;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn debounces_burst_into_single_work_call() {
        let doc = Arc::new(LoroDoc::new());
        let count = Arc::new(AtomicUsize::new(0));
        let count_cb = count.clone();
        let _worker = spawn(
            doc.clone(),
            any_commit(),
            Duration::from_millis(150),
            "test",
            move || {
                let c = count_cb.clone();
                async move {
                    c.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }
            },
        );

        for i in 0..100u32 {
            let tree = doc.get_tree("t");
            let node = tree.create(None::<TreeID>).unwrap();
            tree.get_meta(node).unwrap().insert("n", i as i64).unwrap();
            doc.commit();
            tokio::task::yield_now().await;
        }

        tokio::time::advance(Duration::from_millis(500)).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        let n = count.load(Ordering::Relaxed);
        assert!(n >= 1, "expected at least one work call, got {n}");
        assert!(
            n <= 3,
            "expected ≤3 work calls for a 100-commit burst, got {n}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn local_only_filter_skips_import_events() {
        // We can't directly generate Import events without a full sync
        // setup, so instead sanity-check that any_commit fires and
        // local_only also fires on plain local commits (which is what
        // `triggered_by == Local` means).
        let doc = Arc::new(LoroDoc::new());
        let count = Arc::new(AtomicUsize::new(0));
        let count_cb = count.clone();
        let _worker = spawn(
            doc.clone(),
            local_only(),
            Duration::from_millis(50),
            "test",
            move || {
                let c = count_cb.clone();
                async move {
                    c.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }
            },
        );

        let tree = doc.get_tree("t");
        let node = tree.create(None::<TreeID>).unwrap();
        tree.get_meta(node).unwrap().insert("n", 1i64).unwrap();
        doc.commit();
        tokio::task::yield_now().await;

        tokio::time::advance(Duration::from_millis(150)).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        assert!(
            count.load(Ordering::Relaxed) >= 1,
            "local-only filter should fire on Local commits"
        );
    }

    /// Where a stop lands: inside the debounce window of a pending commit,
    /// or while a work call is in its synchronous write.
    #[derive(Clone, Copy, Debug)]
    enum StopAt {
        DebounceWindow,
        InWrite,
        AfterCall,
    }

    /// How the worker is ended: with its last work call, or without it.
    #[derive(Clone, Copy, Debug)]
    enum End {
        Stop,
        Cancel,
    }

    /// Only detects a hang of an event wait.
    const HANG: Duration = Duration::from_secs(60);

    const WRITE_FAILED: &str = "the snapshot write failed";

    struct Probe {
        fails: bool,
        entered: std::sync::Mutex<std::sync::mpsc::Sender<()>>,
        gate: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        seq: AtomicU64,
        writes: std::sync::Mutex<Vec<u64>>,
    }

    /// Tells the test when the worker's work factory is dropped, which is
    /// when its task is gone.
    struct Gone(Option<tokio::sync::oneshot::Sender<()>>);

    impl Drop for Gone {
        fn drop(&mut self) {
            let tx = self.0.take().expect("dropped once");
            // The test may have failed and gone already; then nobody waits.
            tx.send(()).ok();
        }
    }

    fn stop_case(commits: usize, at: StopAt, end: End, fails: bool) -> Result<(), String> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| format!("tokio runtime: {e}"))?;
        rt.block_on(async move {
            let doc = Arc::new(LoroDoc::new());
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (gate_tx, gate_rx) = std::sync::mpsc::channel();
            let probe = Arc::new(Probe {
                fails,
                entered: std::sync::Mutex::new(entered_tx),
                gate: std::sync::Mutex::new(gate_rx),
                seq: AtomicU64::new(0),
                writes: std::sync::Mutex::new(Vec::new()),
            });
            let (gone_tx, gone_rx) = tokio::sync::oneshot::channel();
            let gone = Gone(Some(gone_tx));
            let debounce = match at {
                StopAt::DebounceWindow => Duration::from_secs(3600),
                StopAt::InWrite | StopAt::AfterCall => Duration::ZERO,
            };
            let p = probe.clone();
            let worker = spawn(doc.clone(), any_commit(), debounce, "test", move || {
                let _owned_by_the_task = &gone;
                let p = p.clone();
                async move {
                    p.entered
                        .lock()
                        .unwrap()
                        .send(())
                        .expect("the test holds the receiver");
                    // A synchronous write, as a snapshot save is: no abort
                    // can interrupt it.
                    p.gate
                        .lock()
                        .unwrap()
                        .recv()
                        .expect("the test holds the sender");
                    if p.fails {
                        return Err(WRITE_FAILED.into());
                    }
                    let n = p.seq.fetch_add(1, Ordering::SeqCst);
                    p.writes.lock().unwrap().push(n);
                    Ok(())
                }
            });
            if let StopAt::DebounceWindow | StopAt::AfterCall = at {
                for _ in 0..=commits {
                    gate_tx.send(()).expect("the probe holds the receiver");
                }
            }
            let tree = doc.get_tree("t");
            for i in 0..commits {
                let node = tree.create(None::<TreeID>).unwrap();
                tree.get_meta(node).unwrap().insert("n", i as i64).unwrap();
                doc.commit();
            }
            if let StopAt::InWrite = at {
                entered_rx
                    .recv_timeout(HANG)
                    .map_err(|e| format!("the work call never started: {e}"))?;
            }
            if let StopAt::AfterCall = at {
                tokio::time::timeout(HANG, worker.quiesce().wait_idle())
                    .await
                    .map_err(|_| "the worker never went idle: hung".to_string())?;
            }

            let mut stop = match end {
                End::Stop => worker.stop().boxed(),
                End::Cancel => worker.cancel().boxed(),
            };
            let early = (&mut stop).now_or_never();
            let early_seq = early
                .as_ref()
                .map(|_| probe.seq.fetch_add(1, Ordering::SeqCst));
            for _ in 0..=commits {
                gate_tx.send(()).expect("the probe holds the receiver");
            }
            let (stopped, stop_seq) = match (early, early_seq) {
                (Some(stopped), Some(seq)) => (stopped, seq),
                _ => {
                    let stopped = stop.await;
                    (stopped, probe.seq.fetch_add(1, Ordering::SeqCst))
                }
            };
            // A cancel cuts the call it lands in, so it reports no work
            // failure.
            let reports_failure = fails && matches!(end, End::Stop);
            match stopped {
                Ok(()) if reports_failure => {
                    return Err(format!(
                        "{commits} commit(s), {end:?} {at:?}: the last work call failed, the \
                         {end:?} returned Ok"
                    ));
                }
                Err(e) if reports_failure && e.to_string().contains(WRITE_FAILED) => {}
                Ok(()) => {}
                Err(e) => return Err(format!("{end:?}: {e}")),
            }
            tokio::time::timeout(HANG, gone_rx)
                .await
                .map_err(|_| "the worker task outlived its stop: hung".to_string())?
                .map_err(|e| format!("gone signal: {e}"))?;
            let late: Vec<u64> = probe
                .writes
                .lock()
                .unwrap()
                .iter()
                .copied()
                .filter(|&w| w > stop_seq)
                .collect();
            if late.is_empty() {
                Ok(())
            } else {
                Err(format!(
                    "{commits} commit(s), {end:?} {at:?}: {} work call(s) wrote after it returned",
                    late.len()
                ))
            }
        })
    }

    #[test]
    fn no_work_call_writes_after_stop_returns() {
        let failed = [
            (1, StopAt::InWrite, End::Stop, false),
            (1, StopAt::DebounceWindow, End::Stop, false),
            (1, StopAt::InWrite, End::Cancel, false),
            (1, StopAt::InWrite, End::Stop, true),
            (1, StopAt::DebounceWindow, End::Stop, true),
            (1, StopAt::InWrite, End::Cancel, true),
            (1, StopAt::AfterCall, End::Stop, false),
            (1, StopAt::AfterCall, End::Stop, true),
        ]
        .into_iter()
        .filter_map(|(commits, at, end, fails)| stop_case(commits, at, end, fails).err())
        .collect::<Vec<_>>();
        assert!(
            failed.is_empty(),
            "static example(s): {}",
            failed.join(" | ")
        );
        let mut runner = proptest::test_runner::TestRunner::new(proptest::test_runner::Config {
            cases: 48,
            failure_persistence: None,
            ..Default::default()
        });
        use proptest::prelude::*;
        let tally = std::sync::Mutex::new(std::collections::BTreeMap::<String, usize>::new());
        runner
            .run(
                &(
                    1usize..4,
                    prop_oneof![
                        Just(StopAt::DebounceWindow),
                        Just(StopAt::InWrite),
                        Just(StopAt::AfterCall)
                    ],
                    prop_oneof![Just(End::Stop), Just(End::Cancel)],
                    any::<bool>(),
                ),
                |(commits, at, end, fails)| {
                    let mut tally = tally.lock().unwrap();
                    for value in [
                        format!("{at:?}"),
                        format!("{end:?}"),
                        format!("fails={fails}"),
                    ] {
                        *tally.entry(value).or_default() += 1;
                    }
                    drop(tally);
                    stop_case(commits, at, end, fails).map_err(TestCaseError::fail)
                },
            )
            .unwrap_or_else(|e| panic!("{e}"));
        eprintln!(
            "[reach] stop_case drawn per value: {:?}",
            tally.lock().unwrap()
        );
    }
}
