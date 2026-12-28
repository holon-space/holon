//! Shared projection convergence wait — the signal-level core behind both the
//! composed per-transition settle (`wide_e2e::converge_projections`) and the
//! `HeadlessFrontendComponent` boot settle. One implementation so the two
//! settles can never drift apart on which projections count as "drained".

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::FutureExt;
use holon::api::BackendEngine;
use holon_api::delivery_ledger::DeliveryLedger;
use holon_app::file_sync::FileSyncStarted;
use holon_app::file_sync::FileSyncState;
use holon_app::file_sync::MOST_NAMED;
use holon_app::file_sync::Stage;
use holon_filesystem::change_source::FileChange;
use holon_filesystem::change_source::FileChangeSource;
use holon_loro::LoroSyncControllerHandle;
use holon_loro::loro_share_backend::LoroShareBackend;

/// The SQL of the block matview the `BlockFeed` mirrors.
const BLOCK_FEED_SQL: &str = "SELECT * FROM block";

/// When [`converge_signals`] gives up.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Patience {
    /// A fixed wait from the start.
    Budget(Duration),
    /// As long as the SUT keeps doing work: give up after `stall` in which no
    /// stage and no work counter moved, or at `ceiling` regardless.
    WhileProgressing { stall: Duration, ceiling: Duration },
}

/// Why [`converge_signals`] gave up, and the stages still short of their
/// targets when it did.
#[derive(Clone, Debug)]
pub(crate) struct GaveUp {
    pub(crate) why: GaveUpWhy,
    pub(crate) owed: Vec<Owed>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum GaveUpWhy {
    Budget(Duration),
    Stalled { stall: Duration, waited: Duration },
    Ceiling(Duration),
}

impl std::fmt::Display for GaveUp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.why {
            GaveUpWhy::Budget(budget) => write!(f, "within {budget:?}")?,
            GaveUpWhy::Stalled { stall, waited } => write!(
                f,
                "after {waited:?}: no stage and no work counter moved for {stall:?}"
            )?,
            GaveUpWhy::Ceiling(ceiling) => write!(
                f,
                "within the {ceiling:?} ceiling, although work kept advancing"
            )?,
        }
        for owed in &self.owed {
            write!(f, "; {owed}")?;
        }
        Ok(())
    }
}

/// One stage short of its target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Owed {
    Delivery(holon_api::delivery_ledger::Owed),
    Stage {
        stage: &'static str,
        target: String,
        value: String,
    },
}

impl Owed {
    pub(crate) fn stage(&self) -> &'static str {
        match self {
            Owed::Delivery(owed) => owed.stage().name(),
            Owed::Stage { stage, .. } => stage,
        }
    }
}

impl std::fmt::Display for Owed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Owed::Delivery(owed) => write!(
                f,
                "stage {} at {}, target {}",
                self.stage(),
                owed.value(),
                owed.target()
            ),
            Owed::Stage {
                stage,
                target,
                value,
            } => write!(f, "stage {stage} at {value}, target {target}"),
        }
    }
}

/// Every stage's position against its target, read at one instant. `None`
/// for a stage this draw does not wire.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Progress {
    pub(crate) loro_settled: Option<bool>,
    pub(crate) shares_idle: Option<bool>,
    /// The engine's CDC deliveries, with its watch releases and
    /// registrations in flight.
    pub(crate) cdc: Option<DeliveryLedger>,
    pub(crate) block_feed: Option<FeedProgress>,
    pub(crate) file_sync_owes: Option<FileSyncOwes>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FileSyncOwes {
    why: String,
    /// The file it waits for has a notice that Holon cannot write it, so only
    /// the user or the disk can end the wait.
    told: bool,
}

/// How long nothing may move in any stage before a file that waits with a
/// notice counts as settled: the sync can still be on the way to a new try.
const TOLD_FILE_STILL: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FeedProgress {
    /// The last batch the demux routed to the feed's subscription.
    pub(crate) routed: u64,
    pub(crate) consumed: u64,
}

/// The stages of `progress` short of their targets; empty = settled.
pub(crate) fn owed(progress: &Progress) -> Vec<Owed> {
    let mut owed = Vec::new();
    if progress.loro_settled == Some(false) {
        owed.push(Owed::Stage {
            stage: "loro",
            target: "the authority's oplog frontiers".into(),
            value: "an older synced frontier".into(),
        });
    }
    if progress.shares_idle == Some(false) {
        owed.push(Owed::Stage {
            stage: "share-projection",
            target: "every share worker idle".into(),
            value: "a share worker with work pending".into(),
        });
    }
    if let Some(cdc) = &progress.cdc {
        owed.extend(cdc.owed().into_iter().map(Owed::Delivery));
    }
    if let Some(feed) = &progress.block_feed
        && feed.consumed < feed.routed
    {
        owed.push(Owed::Stage {
            stage: "block-feed",
            target: format!("routed seq {}", feed.routed),
            value: format!("consumed seq {}", feed.consumed),
        });
    }
    if let Some(why) = &progress.file_sync_owes {
        owed.push(Owed::Stage {
            stage: "file-sync",
            target: "at rest".into(),
            value: why.why.clone(),
        });
    }
    owed
}

/// The filesystem the file sync watches. It hears only of changes made after
/// it subscribed; its first look covers `scanned_through`.
pub(crate) struct OrgFiles<'a> {
    pub(crate) emitted: &'a EmittedChanges,
    pub(crate) scanned_through: u64,
}

/// The highest change seq the filesystem broadcast to its watchers. A refused
/// write-back ticks the clock without a broadcast, so the clock overstates it.
pub(crate) struct EmittedChanges {
    changes: std::sync::Mutex<tokio::sync::broadcast::Receiver<FileChange>>,
    through: std::sync::atomic::AtomicU64,
}

impl EmittedChanges {
    /// `through`: the last change before this call.
    pub(crate) fn watch(files: &dyn FileChangeSource, through: u64) -> Self {
        Self {
            changes: std::sync::Mutex::new(files.subscribe()),
            through: std::sync::atomic::AtomicU64::new(through),
        }
    }

    pub(crate) fn through(&self) -> u64 {
        use tokio::sync::broadcast::error::TryRecvError;
        let mut changes = self.changes.lock().expect("emitted changes poisoned");
        loop {
            match changes.try_recv() {
                Ok(change) => {
                    self.through
                        .fetch_max(change.seq, std::sync::atomic::Ordering::Relaxed);
                }
                // The retained changes are the newest, so their max covers the
                // skipped ones.
                Err(TryRecvError::Lagged(_)) => {}
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Closed) => {
                    panic!("the files of the vault dropped their change channel")
                }
            }
        }
        self.through.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// `None` at rest. Panics when the file sync does not run any more: that never
/// counts as settled.
fn file_sync_owes(
    sync: &FileSyncStarted,
    files: Option<&OrgFiles>,
    database_follows: bool,
) -> Option<FileSyncOwes> {
    let state = sync.handle.state();
    let (heard, watched) = {
        let state = state.borrow();
        (state.file_changes_heard, state.unwatched.is_none())
    };
    // Without a watcher only the listings find a change: a test that edits a
    // file waits for the text.
    if watched && let Some(owes) = files.and_then(|files| not_heard_yet(heard, files)) {
        return Some(owes);
    }
    match sync.handle.wait_at_rest().now_or_never() {
        Some(Ok(())) => None,
        Some(Err(e)) => panic!("converge_signals: {e:#}"),
        None => {
            let state = sync.handle.state().borrow().clone();
            (database_follows || !state.no_more_comes()).then(|| FileSyncOwes {
                told: waits_with_a_notice(
                    &state,
                    holon_filesystem::crash_injection::any_change_fails(),
                ),
                why: format!("{state:?}"),
            })
        }
    }
}

/// What the file sync owes for a change of a file that it does not know of.
fn not_heard_yet(heard: u64, files: &OrgFiles) -> Option<FileSyncOwes> {
    let changed = files.emitted.through();
    (changed > heard.max(files.scanned_through)).then(|| FileSyncOwes {
        why: format!("heard of file change {heard}, the last one is {changed}"),
        told: false,
    })
}

/// The store call of a take-in failed. Only a test that makes it fail may rest
/// here: in each other test it is a call that never ends.
const TAKE_IN_END_NOT_KNOWN: &str = " has open = 0, marked = 1";

fn waits_with_a_notice(state: &FileSyncState, a_test_fails_changes: bool) -> bool {
    let told = |owed: &String| {
        state.not_written.iter().any(|told| {
            owed.strip_prefix(&told.file).is_some_and(|what| {
                what.starts_with(" lacks change ")
                    || what.starts_with(" shows ")
                    || what == " is not taken in yet"
                    || a_test_fails_changes && what == TAKE_IN_END_NOT_KNOWN
            })
        })
    };
    state.stage == Stage::Ready
        && (1..MOST_NAMED).contains(&state.not_at_rest.len())
        && state.not_at_rest.iter().all(told)
}

/// The signals a settle reads. An absent one is a stage this draw does not
/// wire, so there is nothing to wait for.
pub(crate) struct Signals<'a> {
    pub(crate) engine: Option<&'a Arc<BackendEngine>>,
    pub(crate) sync: Option<Arc<LoroSyncControllerHandle>>,
    pub(crate) shares: Option<Arc<LoroShareBackend>>,
    pub(crate) org_files: Option<OrgFiles<'a>>,
    pub(crate) file_sync: Option<Arc<FileSyncStarted>>,
    /// `false`: the test made the start of the Loro projection fail, so the
    /// file sync says for ever that the database is behind.
    pub(crate) database_follows: bool,
    pub(crate) block_feed: Option<Arc<holon_api::live_data::LiveData<holon_api::Block>>>,
}

impl Signals<'_> {
    async fn progress(&self) -> Progress {
        let loro_settled = match &self.sync {
            Some(sync) => Some(
                sync.is_settled()
                    .await
                    .expect("converge_signals: Loro settle predicate failed"),
            ),
            None => None,
        };
        // A placement change wakes a share's projection worker, which writes
        // the share root's SQL parent after Loro already settled.
        let shares_idle =
            self.shares.as_ref().map(|shares| {
                futures::FutureExt::now_or_never(shares.wait_for_workers_idle(
                    holon_loro::loro_share_backend::SettleScope::LocalWrites,
                ))
                .is_some()
            });
        let cdc = self.engine.map(|engine| {
            let mut ledger = engine.matview_manager().delivery_ledger();
            ledger.watch_releases_began(engine.watch_releases_in_flight());
            ledger.watch_registrations_began(engine.watch_registrations_in_flight());
            ledger
        });
        let block_feed = self.block_feed.as_ref().map(|feed| {
            let engine = self
                .engine
                .expect("converge_signals: a block feed is a CDC consumer, so it needs the engine");
            let view = holon::sync::MatviewManager::compute_view_name(BLOCK_FEED_SQL);
            FeedProgress {
                routed: engine.matview_manager().last_routed(&view),
                consumed: feed.consumed_seq(),
            }
        });
        // Read after `cdc`: the file sync knows only what it heard, and its
        // feed is one of the deliveries there.
        let file_sync_owes = self
            .file_sync
            .as_deref()
            .and_then(|sync| file_sync_owes(sync, self.org_files.as_ref(), self.database_follows));
        Progress {
            loro_settled,
            shares_idle,
            cdc,
            block_feed,
            file_sync_owes,
        }
    }
}

/// The stages of `signals` short of their targets now.
pub(crate) async fn owed_now(signals: &Signals<'_>) -> Vec<Owed> {
    owed(&signals.progress().await)
}

/// Wait until every stage reached its target: Loro synced to the authority's
/// frontiers, every CDC batch up to the emitted watermark routed and applied
/// by each reporting subscriber, the block feed caught up with what was
/// routed to it, and the file sync at rest. Settled = two consecutive reads
/// with nothing owed and nothing moved, so work that a stage started between
/// the reads is not missed.
///
/// `patience` only guards against a hang; `Err` names each stage still short
/// of its target, and the caller MUST decide (the composed settle fails loud
/// on it).
pub(crate) async fn converge_signals(
    signals: Signals<'_>,
    patience: Patience,
) -> Result<(), GaveUp> {
    let started = tokio::time::Instant::now();
    let poll = Duration::from_millis(2);
    let work = || {
        (
            holon_loro::projection_stats::snapshot(),
            signals.sync.as_ref().map(|s| s.last_synced_frontiers()),
        )
    };
    let mut last_work = work();
    let mut last_progress_at = started;
    let mut last = signals.progress().await;
    let mut polls_owed_by_stage = std::collections::BTreeMap::<&str, u32>::new();

    loop {
        tokio::time::sleep(poll).await;
        let now_progress = signals.progress().await;
        let owing = owed(&now_progress);
        if owing.is_empty() && now_progress == last {
            tracing::debug!(target: "holon_settle", ?polls_owed_by_stage, "stages waited for");
            return Ok(());
        }
        for o in &owing {
            *polls_owed_by_stage.entry(o.stage()).or_default() += 1;
        }

        let now = tokio::time::Instant::now();
        let now_work = work();
        if now_progress != last || now_work != last_work {
            last_work = now_work;
            last_progress_at = now;
        }
        let told = now_progress.file_sync_owes.as_ref().is_some_and(|o| o.told);
        if told && owing.len() == 1 && now.duration_since(last_progress_at) >= TOLD_FILE_STILL {
            static ACCEPTED: AtomicU64 = AtomicU64::new(0);
            let count = ACCEPTED.fetch_add(1, Ordering::Relaxed) + 1;
            eprintln!("settle accepted wait {count} with a notice: {}", owing[0]);
            return Ok(());
        }
        last = now_progress;

        let waited = now.duration_since(started);
        let why = match patience {
            Patience::Budget(budget) if waited >= budget => Some(GaveUpWhy::Budget(budget)),
            Patience::WhileProgressing { ceiling, .. } if waited >= ceiling => {
                Some(GaveUpWhy::Ceiling(ceiling))
            }
            Patience::WhileProgressing { stall, .. }
                if now.duration_since(last_progress_at) >= stall =>
            {
                Some(GaveUpWhy::Stalled { stall, waited })
            }
            _ => None,
        };
        if let Some(why) = why {
            return Err(GaveUp { why, owed: owing });
        }
    }
}

#[cfg(test)]
mod tests {
    use holon_api::delivery_ledger::DemuxId;
    use holon_api::delivery_ledger::Seq;
    use holon_api::delivery_ledger::ViewKey;
    use holon_api::live_data::DeliveryCursor;
    use holon_api::live_data::reporting_to;
    use proptest::prelude::*;
    use tokio_stream::StreamExt;

    use super::*;

    const STAGES: [&str; 10] = [
        "loro",
        "share-projection",
        "cdc-routed",
        "cdc-applied",
        "cdc-primed",
        "cdc-requery",
        "watch-release",
        "watch-register",
        "block-feed",
        "file-sync",
    ];

    fn view(name: &str) -> ViewKey {
        ViewKey {
            name: name.into(),
            instance: 0,
        }
    }

    /// Every stage wired and at its target, with some views that applied
    /// through what they were sent.
    fn settled() -> impl Strategy<Value = Progress> {
        (
            0u64..1_000,
            0u64..3,
            proptest::collection::vec((0u64..1_000, 0u64..3), 0..3),
            0u64..1_000,
        )
            .prop_map(|(emitted, ahead, views, routed)| {
                let mut cdc = DeliveryLedger::default();
                cdc.emitted(Seq(emitted));
                cdc.routed(DemuxId(0), Seq(emitted + ahead));
                for (i, (sent, extra)) in views.into_iter().enumerate() {
                    let key = view(&format!("watch_view_{i}"));
                    cdc.sent(key.clone(), Seq(sent));
                    cdc.applied(key, Seq(sent + extra));
                }
                Progress {
                    loro_settled: Some(true),
                    shares_idle: Some(true),
                    cdc: Some(cdc),
                    block_feed: Some(FeedProgress {
                        routed,
                        consumed: routed,
                    }),
                    file_sync_owes: None,
                }
            })
    }

    /// `p` with only `stage` put `by` short of its target.
    fn behind(mut p: Progress, stage: &str, by: u64) -> Progress {
        let cdc = p.cdc.as_mut().expect("settled() wires cdc");
        let feed = p.block_feed.as_mut().expect("settled() wires the feed");
        let lagging = view("watch_view_x");
        match stage {
            "loro" => p.loro_settled = Some(false),
            "share-projection" => p.shares_idle = Some(false),
            "cdc-routed" => cdc.emitted(Seq(cdc.routed_through().0 + by)),
            "cdc-applied" => {
                cdc.sent(lagging.clone(), Seq(by));
                cdc.applied(lagging, Seq(0));
            }
            "cdc-primed" => cdc.sent(lagging, Seq(by)),
            "cdc-requery" => {
                cdc.sent(lagging.clone(), Seq(by));
                cdc.requery_failed(lagging, "database is locked".into());
            }
            "watch-release" => cdc.watch_releases_began(by),
            "watch-register" => cdc.watch_registrations_began(by),
            "block-feed" => feed.routed += by,
            "file-sync" => {
                p.file_sync_owes = Some(FileSyncOwes {
                    why: "a.org is not written".into(),
                    told: false,
                })
            }
            other => unreachable!("unknown stage {other}"),
        }
        p
    }

    proptest! {
        /// A settle can only end when nothing is owed, so no single stage
        /// short of its target may go unnamed, whatever the others do.
        #[test]
        fn one_stage_behind_is_owed_by_name(
            p in settled(),
            stage in proptest::sample::select(&STAGES[..]),
            by in 1u64..100,
        ) {
            prop_assert_eq!(owed(&p), vec![]);
            let owing = owed(&behind(p, stage, by));
            prop_assert_eq!(owing.len(), 1, "{:?}", owing);
            prop_assert_eq!(owing[0].stage(), stage);
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum OnDisk {
        Save,
        Remove,
        /// A write of Holon that the disk refuses: it takes a number, and no
        /// watcher hears of it.
        RefusedWrite,
    }

    proptest! {
        /// A file change is owed until the file sync heard of it or looked
        /// after it, and a write that changed nothing is never owed.
        #[test]
        fn a_file_change_is_owed_until_the_file_sync_heard_of_it(
            steps in proptest::collection::vec(
                (
                    prop_oneof![Just(OnDisk::Save), Just(OnDisk::Remove), Just(OnDisk::RefusedWrite)],
                    any::<bool>(),
                    any::<bool>(),
                ),
                1..12,
            ),
        ) {
            use futures::executor::block_on as run;
            use holon_filesystem::FileSystem;

            let files = holon_filesystem::InMemoryFileSystem::new();
            let page = std::path::Path::new("/vault/page.org");
            files.mkdir_all(std::path::Path::new("/vault"));
            run(files.write(page, b"first")).unwrap();
            let mut scanned_through = files.last_change_seq();
            let emitted = EmittedChanges::watch(&files, scanned_through);
            let (mut heard, mut open) = (0, false);
            for (i, (step, hears, looks)) in steps.into_iter().enumerate() {
                let before = files.last_change_seq();
                match step {
                    OnDisk::Save => run(files.write(page, i.to_string().as_bytes())).unwrap(),
                    OnDisk::Remove if files.exists(page) => run(files.remove(page)).unwrap(),
                    OnDisk::Remove => {}
                    OnDisk::RefusedWrite if files.exists(page) => {
                        let stamp = run(files.read_stamped(page)).unwrap().stamp;
                        files.arm_write_failure(page);
                        run(files.write_if_unchanged(page, &stamp, b"holon"))
                            .expect_err("the disk refuses the write");
                        files.clear_write_faults(page);
                    }
                    OnDisk::RefusedWrite => {}
                }
                open |= !matches!(step, OnDisk::RefusedWrite) && files.last_change_seq() > before;
                let owes = |heard, scanned_through| {
                    not_heard_yet(heard, &OrgFiles { emitted: &emitted, scanned_through }).is_some()
                };
                prop_assert_eq!(owes(heard, scanned_through), open, "after step {} {:?}", i, step);
                if hears {
                    heard = files.last_change_seq();
                }
                if looks {
                    scanned_through = files.last_change_seq();
                }
                open &= !(hears || looks);
                prop_assert_eq!(owes(heard, scanned_through), open, "heard {} looked {}", hears, looks);
            }
        }
    }

    /// A table, no PBT: the wait and the notice differ only in the file, the
    /// kind of the wait and the stage.
    #[test]
    fn only_a_wait_for_a_file_with_a_notice_counts_as_told() {
        for (stage, owed, told) in [
            (
                Stage::Ready,
                vec!["a.org lacks change 3 of its page, it has 2"],
                true,
            ),
            (Stage::Ready, vec!["a.org is not taken in yet"], true),
            (Stage::Ready, vec!["a.org has open = 0, marked = 1"], true),
            (Stage::Ready, vec!["b.org has open = 0, marked = 1"], false),
            (Stage::Ready, vec!["a.org has open = 1, marked = 1"], false),
            (
                Stage::Ready,
                vec!["a.org shows t:1, its last sync is t:2"],
                true,
            ),
            (
                Stage::Ready,
                vec!["b.org lacks change 3 of its page, it has 2"],
                false,
            ),
            (Stage::Ready, vec!["a.org had no look yet"], false),
            (Stage::Ready, vec!["a.org 2 is not taken in yet"], false),
            (Stage::FirstLooks, vec!["a.org is not taken in yet"], false),
            (
                Stage::Ready,
                vec!["a.org is not taken in yet", "b.org is not taken in yet"],
                false,
            ),
            (Stage::Ready, vec![], false),
        ] {
            let state = FileSyncState {
                stage,
                not_at_rest: owed.into_iter().map(String::from).collect(),
                unwatched: None,
                file_changes_heard: 0,
                not_written: vec![holon_app::file_sync::NotWritten {
                    file: "a.org".into(),
                    why: "the disk refuses it".into(),
                }],
                texts_waiting: Default::default(),
            };
            assert_eq!(waits_with_a_notice(&state, true), told, "{state:?}");
            let excused = state
                .not_at_rest
                .iter()
                .any(|w| w.ends_with(TAKE_IN_END_NOT_KNOWN));
            assert_eq!(
                waits_with_a_notice(&state, false),
                told && !excused,
                "no test fails a change: {state:?}"
            );
        }
    }

    #[test]
    fn a_stage_left_unwired_owes_nothing() {
        let unwired = Progress {
            loro_settled: None,
            shares_idle: None,
            cdc: None,
            block_feed: None,
            file_sync_owes: None,
        };
        assert_eq!(owed(&unwired), vec![]);
    }

    fn engine_signals(engine: &Arc<BackendEngine>) -> Signals<'_> {
        Signals {
            engine: Some(engine),
            sync: None,
            shares: None,
            org_files: None,
            file_sync: None,
            database_follows: true,
            block_feed: None,
        }
    }

    /// A keyed watch whose consumer applies each batch only after
    /// `apply_delay`, or never when `None`. Returns the cursor and the
    /// count of applied batches.
    async fn slow_keyed_watch(
        engine: &Arc<BackendEngine>,
        apply_delay: Option<Duration>,
    ) -> (Arc<DeliveryCursor>, Arc<AtomicU64>) {
        create_probe_table(engine).await;
        let cursor = Arc::new(DeliveryCursor::default());
        let (_view, mut stream) = reporting_to(
            cursor.clone(),
            engine.matview_manager().ensure_and_subscribe(
                "SELECT id, owner AS watch_key FROM settle_probe",
                Some("mine"),
            ),
        )
        .await
        .expect("watch the probe view");
        let applied = Arc::new(AtomicU64::new(0));
        let (consumer_cursor, consumer_applied) = (cursor.clone(), applied.clone());
        tokio::spawn(async move {
            while let Some(batch) = stream.next().await {
                match apply_delay {
                    Some(delay) => tokio::time::sleep(delay).await,
                    None => std::future::pending().await,
                }
                consumer_applied.fetch_add(1, Ordering::SeqCst);
                consumer_cursor.applied_through(batch.metadata.seq);
            }
        });
        (cursor, applied)
    }

    async fn create_probe_table(engine: &Arc<BackendEngine>) {
        engine
            .db_handle()
            .execute_ddl("CREATE TABLE settle_probe (id TEXT PRIMARY KEY, owner TEXT NOT NULL)")
            .await
            .expect("create the probe table");
    }

    async fn insert(engine: &Arc<BackendEngine>, id: &str, owner: &str) {
        engine
            .db_handle()
            .execute(
                &format!("INSERT INTO settle_probe (id, owner) VALUES ('{id}', '{owner}')"),
                vec![],
            )
            .await
            .expect("insert a probe row");
    }

    /// The settle waits for a slow subscriber to apply its batch, and a batch
    /// with nothing for that subscriber neither holds the settle nor leaves the
    /// subscriber's cursor behind.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_settle_waits_for_a_slow_subscriber_to_apply() {
        let engine = holon::di::test_helpers::create_test_engine()
            .await
            .expect("test engine");
        let (cursor, applied) = slow_keyed_watch(&engine, Some(Duration::from_millis(400))).await;

        insert(&engine, "a", "mine").await;
        converge_signals(
            engine_signals(&engine),
            Patience::Budget(Duration::from_secs(30)),
        )
        .await
        .unwrap_or_else(|gave_up| panic!("settle gave up {gave_up}"));
        assert_eq!(
            applied.load(Ordering::SeqCst),
            1,
            "the settle returned before the subscriber applied the batch routed to it"
        );

        let before = cursor.applied();
        insert(&engine, "b", "someone else").await;
        converge_signals(
            engine_signals(&engine),
            Patience::Budget(Duration::from_secs(30)),
        )
        .await
        .unwrap_or_else(|gave_up| panic!("settle gave up {gave_up}"));
        assert_eq!(
            applied.load(Ordering::SeqCst),
            1,
            "the other owner's row reached this watch"
        );
        assert!(
            cursor.applied() > before && !cursor.is_lagging(),
            "a batch filtered to empty left the caught-up cursor at {before} (now sent {}, applied {})",
            cursor.sent(),
            cursor.applied()
        );
    }

    /// A watch whose consumer has gone owes no apply. Its enriching stream
    /// still accepts the next batch and only closes behind it, so the
    /// subscription stays registered with that batch routed and unapplied.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_watch_whose_consumer_left_does_not_hold_the_settle() {
        let engine = holon::di::test_helpers::create_test_engine()
            .await
            .expect("test engine");
        create_probe_table(&engine).await;
        for i in 0..50 {
            insert(&engine, &format!("before-{i}"), "mine").await;
        }
        let cursor = Arc::new(DeliveryCursor::default());
        let (_view, raw) = reporting_to(
            cursor.clone(),
            engine
                .matview_manager()
                .ensure_and_subscribe("SELECT id, owner FROM settle_probe", None),
        )
        .await
        .expect("watch the probe view");
        drop(holon::api::ui_watcher::enrich_stream(
            raw,
            engine.profile_resolver().clone(),
            Default::default(),
        ));
        drop(cursor);

        insert(&engine, "after", "mine").await;
        converge_signals(
            engine_signals(&engine),
            Patience::Budget(Duration::from_secs(5)),
        )
        .await
        .unwrap_or_else(|gave_up| panic!("settle gave up {gave_up}"));
    }

    /// A deadline that fires names the stage, its target and where it stands.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_deadline_names_the_stage_its_target_and_its_value() {
        let engine = holon::di::test_helpers::create_test_engine()
            .await
            .expect("test engine");
        let (cursor, _) = slow_keyed_watch(&engine, None).await;
        let applied_before = cursor.applied();

        insert(&engine, "a", "mine").await;
        let gave_up = converge_signals(
            engine_signals(&engine),
            Patience::Budget(Duration::from_millis(300)),
        )
        .await
        .expect_err("a subscriber that never applies cannot settle");

        let expected = Owed::Delivery(holon_api::delivery_ledger::Owed::Applied {
            view: gave_up
                .owed
                .iter()
                .find_map(|o| match o {
                    Owed::Delivery(holon_api::delivery_ledger::Owed::Applied { view, .. }) => {
                        Some(view.clone())
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("no view owes an apply: {gave_up}")),
            sent: Seq(cursor.sent()),
            applied: Seq(applied_before),
        });
        assert!(
            gave_up.owed.contains(&expected),
            "{gave_up}\nlacks: {expected}"
        );
    }

    /// A patient settle still gives up once nothing moves: it fails at the
    /// stall bound, long before its ceiling.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_stage_fails_at_the_stall_bound() {
        let engine = holon::di::test_helpers::create_test_engine()
            .await
            .expect("test engine");
        let _watch = slow_keyed_watch(&engine, None).await;
        insert(&engine, "a", "mine").await;
        let (stall, ceiling) = (Duration::from_millis(200), Duration::from_secs(60));
        let started = std::time::Instant::now();
        let gave_up = converge_signals(
            engine_signals(&engine),
            Patience::WhileProgressing { stall, ceiling },
        )
        .await
        .expect_err("a subscriber that never applies cannot settle");
        let took = started.elapsed();
        assert!(
            matches!(gave_up.why, GaveUpWhy::Stalled { .. }),
            "gave up after {took:?}: {gave_up}"
        );
        holon_api::duration_budget::DurationBudget::small("give-up on a stall", ceiling / 10)
            .check(took)
            .unwrap_or_else(|e| panic!("{e}: {gave_up}"));
    }

    async fn the_newest_edit_is_in_the_file_after_the_settle(
        runtime: Arc<tokio::runtime::Runtime>,
        titles: Vec<String>,
    ) {
        let env = crate::TestEnvironmentBuilder::new()
            .with_org_file(
                "doc.org",
                "* Fixture Heading\n:PROPERTIES:\n:ID: b-1\n:END:\n",
            )
            .build(runtime)
            .await
            .expect("build the environment");
        env.settle().await;
        for title in &titles {
            env.update_block_content("b-1", title)
                .await
                .expect("edit the block");
        }
        env.settle().await;
        let file = holon_filesystem::FileSystem::read_to_string(
            &*env.org_fs,
            &env.org_file_path("doc.org"),
        )
        .await
        .expect("read doc.org");
        let newest = titles.last().expect("at least one edit");
        assert!(
            file.contains(&format!("* {newest}\n")),
            "the settle returned before doc.org had the newest title {newest:?}:\n{file}"
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 4, max_shrink_iters: 4, failure_persistence: None, ..ProptestConfig::default() })]

        /// The settle waits for the file sync to write each edit.
        #[test]
        fn a_disk_read_after_the_settle_reads_the_newest_edit(
            titles in proptest::collection::vec("[a-z]{3,10}", 1..4),
        ) {
            let runtime = Arc::new(
                tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("build the runtime"),
            );
            runtime.block_on(the_newest_edit_is_in_the_file_after_the_settle(
                runtime.clone(),
                titles,
            ));
        }
    }
}
