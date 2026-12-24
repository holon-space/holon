//! Shared projection convergence wait — the signal-level core behind both the
//! composed per-transition settle (`wide_e2e::converge_projections`) and the
//! `HeadlessFrontendComponent` boot settle. One implementation so the two
//! settles can never drift apart on which projections count as "drained".

use std::sync::Arc;
use std::time::Duration;

use holon::api::BackendEngine;
use holon_api::delivery_ledger::DeliveryLedger;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionKind;
use holon_filesystem::InMemoryFileSystem;
use holon_filesystem::change_source::FileChange;
use holon_filesystem::change_source::FileChangeSource;
use holon_filesystem::writeback_net;
use holon_loro::LoroSyncControllerHandle;
use holon_loro::loro_share_backend::LoroShareBackend;
use holon_net::exec::WhyNot;
use holon_orgmode::OrgSyncIdleSignal;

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
    pub(crate) org: Option<OrgProgress>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FeedProgress {
    /// The last batch the demux routed to the feed's subscription.
    pub(crate) routed: u64,
    pub(crate) consumed: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OrgProgress {
    /// The in-memory filesystem's last change seq.
    pub(crate) changed: u64,
    pub(crate) processed: u64,
    /// The change seq a completed poll pass started after: a change whose
    /// watcher event was lost is ingested only by that pass.
    pub(crate) polled: u64,
    pub(crate) writeback_unsettled: Vec<String>,
    /// What [`set_aside_unsaid`] says of the pages that wait at rest.
    pub(crate) set_aside_unsaid: Option<String>,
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
    if let Some(org) = &progress.org {
        // A shutdown leaves queued file changes to the next boot; a settle here
        // waits for them, because the next step reads what ingest made of them.
        if org.processed < org.changed {
            owed.push(Owed::Stage {
                stage: "org-ingest",
                target: format!("file change seq {}", org.changed),
                value: format!("processed seq {}", org.processed),
            });
        } else if org.polled < org.changed {
            // A poll pass reads disk after the queue drained: owed once ingest
            // is.
            owed.push(Owed::Stage {
                stage: "org-poll",
                target: format!("a poll pass started after file change seq {}", org.changed),
                value: format!("polled seq {}", org.polled),
            });
        }
        if !org.writeback_unsettled.is_empty() {
            owed.push(Owed::Stage {
                stage: "org-writeback",
                target: "nothing unsettled".into(),
                value: org.writeback_unsettled.join(", "),
            });
        }
        if let Some(unsaid) = &org.set_aside_unsaid {
            owed.push(Owed::Stage {
                stage: "org-set-aside",
                target: "a notice for each page that is set aside".into(),
                value: unsaid.clone(),
            });
        }
    }
    owed
}

/// The filesystem an org sync loop watches. Its loop sees only changes made
/// after it subscribed; the session's initial scan covers `scanned_through`.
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
    pub(crate) fn watch(fs: &InMemoryFileSystem) -> Self {
        let changes = FileChangeSource::subscribe(fs);
        Self {
            changes: std::sync::Mutex::new(changes),
            through: std::sync::atomic::AtomicU64::new(fs.last_change_seq()),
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
                    panic!("the in-memory filesystem dropped its change channel")
                }
            }
        }
        self.through.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// What the write-back still owes. A catch-up that waits out its backoff after
/// a refused write is the disclosed steady state of that file, not owed work.
fn writeback_owed(idle: &OrgSyncIdleSignal) -> Vec<String> {
    let mut owed = Vec::new();
    if idle.pass_in_flight() {
        owed.push("a write-back pass is running or a bulk re-render is owed".to_string());
    }
    if idle.writeback_fold_in_flight() {
        owed.push("the home_by fold is running".to_string());
    }
    let queued = idle.queued_renders().documents();
    if !queued.is_empty() {
        owed.push(format!("re-renders of {} are queued", queued.join(", ")));
    }
    let behind = idle.writeback_net().read(|exec| {
        exec.tokens()
            .subjects(writeback_net::BASE)
            .into_iter()
            .filter(|doc| {
                writeback_net::converged(exec, doc) == Err(writeback_net::NotConverged::ReadingDisk)
                    || writeback_net::CATCH_UP.iter().any(|t| {
                        matches!(
                            writeback_net::why_not(exec, t, doc),
                            None | Some(WhyNot::InFlight)
                        )
                    })
            })
            .map(|doc| doc.to_string())
            .collect::<Vec<_>>()
    });
    if !behind.is_empty() {
        owed.push(format!("{} behind its store", behind.join(", ")));
    }
    owed
}

/// The pages that are set aside, when fewer notices than pages say so. A page
/// that is set aside is settled, so without this a settle takes a page that
/// waits in silence for one that is done.
fn set_aside_unsaid(idle: &OrgSyncIdleSignal, conditions: Option<&ConditionBus>) -> Option<String> {
    let pages: Vec<String> = idle
        .writeback_set_aside()
        .into_iter()
        .map(|(doc, why)| format!("{doc} {why:?}"))
        .collect();
    let said = conditions.map_or(0, |bus| {
        bus.current()
            .iter()
            .filter(|c| {
                matches!(&c.reason, ConditionKind::WritebackDegraded(detail)
                    if detail.starts_with(writeback_net::SET_ASIDE_NOTICE))
            })
            .count()
    });
    (said < pages.len()).then(|| format!("{said} notices for {}", pages.join(", ")))
}

/// The signals a settle reads. An absent one is a stage this draw does not
/// wire, so there is nothing to wait for.
pub(crate) struct Signals<'a> {
    pub(crate) engine: Option<&'a Arc<BackendEngine>>,
    pub(crate) sync: Option<Arc<LoroSyncControllerHandle>>,
    pub(crate) shares: Option<Arc<LoroShareBackend>>,
    pub(crate) org_idle: Option<Arc<OrgSyncIdleSignal>>,
    pub(crate) org_files: Option<OrgFiles<'a>>,
    pub(crate) block_feed: Option<Arc<holon_api::live_data::LiveData<holon_api::Block>>>,
    pub(crate) conditions: Option<Arc<ConditionBus>>,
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
        let org = self.org_idle.as_ref().map(|idle| {
            let files = self
                .org_files
                .as_ref()
                .expect("converge_signals: an org sync loop reads the in-memory filesystem");
            OrgProgress {
                changed: files.emitted.through(),
                processed: idle.processed_change_seq().max(files.scanned_through),
                polled: idle.polled_change_seq().max(files.scanned_through),
                writeback_unsettled: writeback_owed(idle),
                set_aside_unsaid: set_aside_unsaid(idle, self.conditions.as_deref()),
            }
        });
        Progress {
            loro_settled,
            shares_idle,
            cdc,
            block_feed,
            org,
        }
    }

    /// Asks for the poll pass that `owing` waits for, once per file change: the
    /// loop's own tick would leave each such wait waiting out its period.
    fn request_owed_poll(&self, progress: &Progress, owing: &[Owed], requested_for: &mut u64) {
        if let (Some(idle), Some(org)) = (&self.org_idle, &progress.org)
            && owing.iter().any(|o| o.stage() == "org-poll")
            && org.changed > *requested_for
        {
            idle.request_poll();
            *requested_for = org.changed;
        }
    }
}

/// The stages of `signals` short of their targets now; asks for the poll pass
/// they wait for, like the settle.
pub(crate) async fn owed_now(signals: &Signals<'_>, poll_requested_for: &mut u64) -> Vec<Owed> {
    let progress = signals.progress().await;
    let owing = owed(&progress);
    signals.request_owed_poll(&progress, &owing, poll_requested_for);
    owing
}

/// Wait until every stage reached its target: Loro synced to the authority's
/// frontiers, every CDC batch up to the emitted watermark routed and applied
/// by each reporting subscriber, the block feed caught up with what was
/// routed to it, and org ingest and write-back caught up with the
/// filesystem. Settled = two consecutive reads with nothing owed and nothing
/// moved, so work that a stage started between the reads is not missed.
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
            holon_filesystem::ingest_progress::snapshot(),
            holon_loro::projection_stats::snapshot(),
            signals.sync.as_ref().map(|s| s.last_synced_frontiers()),
        )
    };
    let mut last_work = work();
    let mut last_progress_at = started;
    let mut last = signals.progress().await;
    let mut polls_owed_by_stage = std::collections::BTreeMap::<&str, u32>::new();
    let mut poll_requested_for = 0;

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
        signals.request_owed_poll(&now_progress, &owing, &mut poll_requested_for);

        let now = tokio::time::Instant::now();
        let now_work = work();
        if now_progress != last || now_work != last_work {
            last_work = now_work;
            last_progress_at = now;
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
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    use holon_api::delivery_ledger::DemuxId;
    use holon_api::delivery_ledger::Seq;
    use holon_api::delivery_ledger::ViewKey;
    use holon_api::live_data::DeliveryCursor;
    use holon_api::live_data::reporting_to;
    use proptest::prelude::*;
    use tokio_stream::StreamExt;

    use super::*;

    const STAGES: [&str; 13] = [
        "loro",
        "share-projection",
        "cdc-routed",
        "cdc-applied",
        "cdc-primed",
        "cdc-requery",
        "watch-release",
        "watch-register",
        "block-feed",
        "org-ingest",
        "org-poll",
        "org-writeback",
        "org-set-aside",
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
            0u64..1_000,
        )
            .prop_map(|(emitted, ahead, views, routed, changed)| {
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
                    org: Some(OrgProgress {
                        changed,
                        processed: changed,
                        polled: changed,
                        writeback_unsettled: vec![],
                        set_aside_unsaid: None,
                    }),
                }
            })
    }

    /// `p` with only `stage` put `by` short of its target.
    fn behind(mut p: Progress, stage: &str, by: u64) -> Progress {
        let cdc = p.cdc.as_mut().expect("settled() wires cdc");
        let feed = p.block_feed.as_mut().expect("settled() wires the feed");
        let org = p.org.as_mut().expect("settled() wires org");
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
            "org-ingest" => org.changed += by,
            "org-poll" => {
                org.changed += by;
                org.processed += by;
            }
            "org-writeback" => org.writeback_unsettled.push("pending render".into()),
            "org-set-aside" => org.set_aside_unsaid = Some("0 notices for doc:a".into()),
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

    #[test]
    fn a_stage_left_unwired_owes_nothing() {
        let unwired = Progress {
            loro_settled: None,
            shares_idle: None,
            cdc: None,
            block_feed: None,
            org: None,
        };
        assert_eq!(owed(&unwired), vec![]);
    }

    fn engine_signals(engine: &Arc<BackendEngine>) -> Signals<'_> {
        Signals {
            engine: Some(engine),
            sync: None,
            shares: None,
            org_idle: None,
            org_files: None,
            block_feed: None,
            conditions: None,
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

    fn org_signals<'a>(
        idle: &Arc<OrgSyncIdleSignal>,
        emitted: &'a EmittedChanges,
        scanned_through: u64,
    ) -> Signals<'a> {
        Signals {
            engine: None,
            sync: None,
            shares: None,
            org_idle: Some(idle.clone()),
            org_files: Some(OrgFiles {
                emitted,
                scanned_through,
            }),
            block_feed: None,
            conditions: None,
        }
    }

    /// With no sync loop running, a file change after the boot scan is never
    /// ingested: the settle must name org-ingest instead of returning on a
    /// quiet filesystem.
    #[tokio::test]
    async fn an_unprocessed_file_change_is_owed_to_org_ingest() {
        let fs = InMemoryFileSystem::new();
        holon_filesystem::FileSystem::create_dir_all(&fs, std::path::Path::new("/vault"))
            .await
            .expect("create /vault");
        let emitted = EmittedChanges::watch(&fs);
        let scanned_through = fs.last_change_seq();
        let idle = OrgSyncIdleSignal::new();
        converge_signals(
            org_signals(&idle, &emitted, scanned_through),
            Patience::Budget(Duration::from_secs(5)),
        )
        .await
        .unwrap_or_else(|gave_up| panic!("nothing was written, yet {gave_up}"));

        holon_filesystem::FileSystem::write(&fs, std::path::Path::new("/vault/a.org"), b"* a\n")
            .await
            .expect("write a.org");
        let gave_up = converge_signals(
            org_signals(&idle, &emitted, scanned_through),
            Patience::Budget(Duration::from_millis(100)),
        )
        .await
        .expect_err("the change was never processed");
        assert_eq!(
            gave_up.owed.iter().map(|o| o.stage()).collect::<Vec<_>>(),
            vec!["org-ingest"],
            "{gave_up}"
        );
    }

    /// A processed change whose watcher event may have been lost holds the
    /// settle until a poll pass that started after it completes.
    #[tokio::test]
    async fn a_processed_change_is_owed_to_org_poll_until_a_later_pass() {
        let fs = InMemoryFileSystem::new();
        holon_filesystem::FileSystem::create_dir_all(&fs, std::path::Path::new("/vault"))
            .await
            .expect("create /vault");
        let emitted = EmittedChanges::watch(&fs);
        let scanned_through = fs.last_change_seq();
        let idle = OrgSyncIdleSignal::new();
        holon_filesystem::FileSystem::write(&fs, std::path::Path::new("/vault/a.org"), b"* a\n")
            .await
            .expect("write a.org");
        idle.advance_change_seq(fs.last_change_seq());
        let gave_up = converge_signals(
            org_signals(&idle, &emitted, scanned_through),
            Patience::Budget(Duration::from_millis(100)),
        )
        .await
        .expect_err("no poll pass started after the change");
        assert_eq!(
            gave_up.owed.iter().map(|o| o.stage()).collect::<Vec<_>>(),
            vec!["org-poll"],
            "{gave_up}"
        );

        idle.advance_polled_change_seq(fs.last_change_seq());
        converge_signals(
            org_signals(&idle, &emitted, scanned_through),
            Patience::Budget(Duration::from_secs(5)),
        )
        .await
        .unwrap_or_else(|gave_up| panic!("a later poll pass completed, yet {gave_up}"));
    }

    /// A patient settle still gives up once the ingest stops moving: it fails
    /// at the stall bound, long before its ceiling.
    #[tokio::test]
    async fn a_stalled_ingest_fails_at_the_stall_bound() {
        let fs = InMemoryFileSystem::new();
        holon_filesystem::FileSystem::create_dir_all(&fs, std::path::Path::new("/vault"))
            .await
            .expect("create /vault");
        let emitted = EmittedChanges::watch(&fs);
        let scanned_through = fs.last_change_seq();
        let idle = OrgSyncIdleSignal::new();
        holon_filesystem::FileSystem::write(&fs, std::path::Path::new("/vault/a.org"), b"* a\n")
            .await
            .expect("write a.org");
        let (stall, ceiling) = (Duration::from_millis(200), Duration::from_secs(60));
        let started = std::time::Instant::now();
        let gave_up = converge_signals(
            org_signals(&idle, &emitted, scanned_through),
            Patience::WhileProgressing { stall, ceiling },
        )
        .await
        .expect_err("the change is never processed");
        let took = started.elapsed();
        assert!(
            matches!(gave_up.why, GaveUpWhy::Stalled { .. }),
            "gave up after {took:?}: {gave_up}"
        );
        holon_api::duration_budget::DurationBudget::small("give-up on a stall", ceiling / 10)
            .check(took)
            .unwrap_or_else(|e| panic!("{e}: {gave_up}"));
        assert_eq!(
            gave_up.owed.iter().map(|o| o.stage()).collect::<Vec<_>>(),
            vec!["org-ingest"],
            "{gave_up}"
        );
    }

    /// A write-back pass in flight holds the settle, though no file changes.
    #[tokio::test]
    async fn a_running_writeback_pass_is_owed_to_org_writeback() {
        let fs = InMemoryFileSystem::new();
        let emitted = EmittedChanges::watch(&fs);
        let idle = OrgSyncIdleSignal::new();
        let pass = idle.enter_pass();
        let gave_up = converge_signals(
            org_signals(&idle, &emitted, fs.last_change_seq()),
            Patience::Budget(Duration::from_millis(100)),
        )
        .await
        .expect_err("the pass is still running");
        assert_eq!(
            gave_up.owed.iter().map(|o| o.stage()).collect::<Vec<_>>(),
            vec!["org-writeback"],
            "{gave_up}"
        );
        drop(pass);
        converge_signals(
            org_signals(&idle, &emitted, fs.last_change_seq()),
            Patience::Budget(Duration::from_secs(5)),
        )
        .await
        .unwrap_or_else(|gave_up| panic!("the pass ended, yet {gave_up}"));
    }

    /// The write-back windows a render can sit in that a test can hold from
    /// outside the controller. A queued render cannot: only the controller's
    /// own consumer queues one.
    #[derive(Clone, Copy, Debug)]
    enum Window {
        Pass,
        BulkDebounce,
        Fold,
        BehindItsStore,
    }

    /// An authority whose every read waits until `open`, so the fold over it
    /// stays mid-burst. `entered` fires at the first read.
    struct GatedAuthority {
        entered: Arc<tokio::sync::Notify>,
        open: tokio::sync::watch::Receiver<bool>,
    }

    impl GatedAuthority {
        async fn gate(&self) {
            self.entered.notify_one();
            self.open
                .clone()
                .wait_for(|open| *open)
                .await
                .expect("the gate's sender outlives the fold");
        }

        fn placement() -> holon_api::live_data::home_by::Placement<String> {
            holon_api::live_data::home_by::Placement {
                doc: "doc".to_string(),
                parent: None,
            }
        }
    }

    #[async_trait::async_trait]
    impl holon_api::live_data::home_by::HomeAuthority<String> for GatedAuthority {
        type Memo = ();

        async fn locate(
            &self,
            _: &str,
            _: &mut (),
        ) -> anyhow::Result<Option<holon_api::live_data::home_by::Placement<String>>> {
            self.gate().await;
            Ok(Some(Self::placement()))
        }
        async fn children_of(&self, _: &str, _: &mut ()) -> anyhow::Result<Vec<String>> {
            self.gate().await;
            Ok(Vec::new())
        }
        async fn subtree_of(&self, _: &str, _: &mut ()) -> anyhow::Result<Vec<String>> {
            self.gate().await;
            Ok(Vec::new())
        }
        async fn locate_batch(
            &self,
            ids: &[String],
            _: &mut (),
        ) -> anyhow::Result<
            std::collections::BTreeMap<String, holon_api::live_data::home_by::Placement<String>>,
        > {
            self.gate().await;
            Ok(ids
                .iter()
                .map(|id| (id.clone(), Self::placement()))
                .collect())
        }
    }

    const DOC: &str = "/vault/doc.org";

    /// A render held in `window`. [`Self::release`] writes it to disk and only
    /// then leaves the window, the order the write-back loop keeps.
    enum Held {
        Pass(holon_orgmode::di::PassGuard),
        BulkDebounce,
        Fold {
            open: tokio::sync::watch::Sender<bool>,
            /// The fold's source: dropping it ends the stream.
            _feed: Arc<holon_api::live_data::LiveData<String>>,
        },
        BehindItsStore,
    }

    async fn hold(window: Window, idle: &Arc<OrgSyncIdleSignal>) -> Held {
        match window {
            Window::Pass => Held::Pass(idle.enter_pass()),
            Window::BulkDebounce => {
                idle.set_bulk_pending(true);
                Held::BulkDebounce
            }
            Window::Fold => {
                let progress = Arc::new(holon_api::live_data::home_by::HomeByProgress::default());
                idle.attach_writeback_fold(progress.clone());
                let feed = holon_api::live_data::LiveData::<String>::new(
                    Vec::new(),
                    |_| unreachable!("the feed is filled by insert"),
                    |_| unreachable!("the feed is filled by insert"),
                );
                feed.insert("b1".to_string(), Arc::new("b1".to_string()));
                let entered = Arc::new(tokio::sync::Notify::new());
                let (open, gate) = tokio::sync::watch::channel(false);
                let authority = Arc::new(GatedAuthority {
                    entered: entered.clone(),
                    open: gate,
                });
                let stated = |_: &String| holon_api::live_data::home_by::Stated {
                    parent: None,
                    is_page: false,
                };
                let mut homed =
                    Box::pin(feed.home_by_with_progress::<String, _>(authority, stated, progress));
                // Polling on is what ends the burst.
                tokio::spawn(async move {
                    while let Some(item) = futures::StreamExt::next(&mut homed).await {
                        item.expect("the gated authority answers");
                    }
                });
                entered.notified().await;
                Held::Fold { open, _feed: feed }
            }
            Window::BehindItsStore => {
                idle.writeback_net().write(
                    writeback_net::AUTHORITY,
                    "doc",
                    writeback_net::content([("hash", "a2")]),
                );
                Held::BehindItsStore
            }
        }
    }

    async fn write_render(fs: &InMemoryFileSystem, idle: &OrgSyncIdleSignal, render: &str) {
        holon_filesystem::FileSystem::write(fs, std::path::Path::new(DOC), render.as_bytes())
            .await
            .expect("write the render");
        idle.advance_change_seq(fs.last_change_seq());
        idle.advance_polled_change_seq(fs.last_change_seq());
    }

    impl Held {
        async fn release(
            self,
            idle: &Arc<OrgSyncIdleSignal>,
            fs: &InMemoryFileSystem,
            render: &str,
        ) {
            match self {
                Held::Pass(pass) => {
                    write_render(fs, idle, render).await;
                    drop(pass);
                }
                Held::BulkDebounce => {
                    write_render(fs, idle, render).await;
                    idle.set_bulk_pending(false);
                }
                Held::Fold { open, .. } => {
                    write_render(fs, idle, render).await;
                    open.send(true).expect("the fold waits at the gate");
                }
                Held::BehindItsStore => {
                    let net = idle.writeback_net();
                    let requests = net.step().expect("the write-back net steps");
                    let [write] = &requests[..] else {
                        panic!("one catch-up write is owed, got {requests:?}")
                    };
                    assert_eq!(&*write.transition, writeback_net::CATCH_UP_WRITE);
                    write_render(fs, idle, render).await;
                    let doc = holon_net::exec::Subject::new("doc");
                    net.complete(
                        write,
                        holon_net::exec::EffectResult::Done(vec![
                            writeback_net::output(
                                writeback_net::BASE,
                                &doc,
                                [("hash", "h2"), ("authority", "a2")],
                            ),
                            writeback_net::output(writeback_net::ON_DISK, &doc, [("hash", "h2")]),
                        ]),
                    )
                    .expect("the catch-up write completes");
                }
            }
        }
    }

    /// `step`, failing loud when it hangs.
    async fn guarded<T>(step: String, future: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(5), future)
            .await
            .unwrap_or_else(|_| panic!("{step} did not end within 5 s"))
    }

    fn windows() -> impl Strategy<Value = Window> {
        prop_oneof![
            Just(Window::Pass),
            Just(Window::BulkDebounce),
            Just(Window::Fold),
            Just(Window::BehindItsStore),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 12, max_shrink_iters: 16, ..ProptestConfig::default() })]

        /// A render held in a write-back window holds the settle on stage
        /// org-writeback alone, and a disk read right after the settle that
        /// follows its release reads that render.
        #[test]
        fn a_disk_read_after_the_settle_reads_the_render_a_window_held(
            window in windows(),
            render in "\\* [a-z]{1,12}\n",
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build the runtime");
            rt.block_on(async {
                let fs = Arc::new(InMemoryFileSystem::new());
                holon_filesystem::FileSystem::create_dir_all(&*fs, std::path::Path::new("/vault"))
                    .await
                    .expect("create /vault");
                holon_filesystem::FileSystem::write(&*fs, std::path::Path::new(DOC), b"* older\n")
                    .await
                    .expect("write the older render");
                let emitted = EmittedChanges::watch(&fs);
                let scanned_through = fs.last_change_seq();
                let idle = OrgSyncIdleSignal::new();
                let net = idle.writeback_net();
                net.write(writeback_net::ON_DISK, "doc", writeback_net::content([("hash", "h1")]));
                net.write(
                    writeback_net::BASE,
                    "doc",
                    writeback_net::content([("hash", "h1"), ("authority", "a1")]),
                );
                net.write(writeback_net::AUTHORITY, "doc", writeback_net::content([("hash", "a1")]));
                assert_eq!(owed(&org_signals(&idle, &emitted, scanned_through).progress().await), vec![]);

                let held = guarded(format!("holding {window:?}"), hold(window, &idle)).await;
                let owing = owed(&org_signals(&idle, &emitted, scanned_through).progress().await);
                assert_eq!(
                    owing.iter().map(|o| o.stage()).collect::<Vec<_>>(),
                    vec!["org-writeback"],
                    "{window:?} held: {owing:?}"
                );

                let (settled, ()) = tokio::join!(
                    converge_signals(
                        org_signals(&idle, &emitted, scanned_through),
                        Patience::Budget(Duration::from_secs(5)),
                    ),
                    guarded(format!("releasing {window:?}"), held.release(&idle, &fs, &render)),
                );
                settled.unwrap_or_else(|gave_up| panic!("{window:?} released, yet {gave_up}"));
                let read = holon_filesystem::FileSystem::read_to_string(&*fs, std::path::Path::new(DOC))
                    .await
                    .expect("read the render");
                assert_eq!(read, render, "{window:?}");
            });
        }
    }

    /// Only detects a hang, as the session settle's own deadline does.
    const HANG: Duration = Duration::from_secs(60);

    async fn a_queued_render_holds_the_settle_until_the_loop_writes_it(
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
        let idle = env
            .injector()
            .expect("the app is running")
            .resolve::<OrgSyncIdleSignal>();
        let emitted = EmittedChanges::watch(&env.org_fs);
        let scanned_through = env.org_fs.last_change_seq();

        // The loop parks in its discovery scan, so it drains no render.
        env.org_fs.hold_scans();
        tokio::time::timeout(HANG, env.org_fs.scan_parked())
            .await
            .expect("the loop's discovery scan parks within the settle hang deadline");
        for title in &titles {
            env.update_block_content("b-1", title)
                .await
                .expect("edit the block");
        }
        // The edits also start the home_by fold, which is owed on its own.
        crate::polling::wait_until("the feed queues the render, the fold ends", HANG, || {
            let queued = idle.queued_renders().documents();
            let fold = idle.writeback_fold_in_flight();
            let pass = idle.pass_in_flight();
            async move {
                if queued.is_empty() || fold || pass {
                    crate::polling::Probe::NotYet(format!(
                        "queued {queued:?}, fold in flight {fold}, pass in flight {pass}"
                    ))
                } else {
                    crate::polling::Probe::Reached(())
                }
            }
        })
        .await
        .unwrap_or_else(|hung| panic!("{hung}"));
        let owing = owed(
            &org_signals(&idle, &emitted, scanned_through)
                .progress()
                .await,
        );
        let [
            Owed::Stage {
                stage: "org-writeback",
                value,
                ..
            },
        ] = &owing[..]
        else {
            panic!("a queued render must be owed to org-writeback alone, got {owing:?}")
        };
        assert!(
            value.starts_with("re-renders of ")
                && value.ends_with(" are queued")
                && !value.contains(", "),
            "a queued render is owed as queued, not as {value:?}"
        );

        env.org_fs.release_scans();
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
            "the write-back loop left doc.org without the newest render {newest:?}:\n{file}"
        );
    }

    /// The loop's own poll tick retries a held write-back and so leaves file
    /// changes behind it. A fixed point started there names org-poll while no
    /// pass comes, and ends once the loop can answer the pass it asks for.
    async fn a_fixed_point_asks_for_the_poll_pass_it_waits_for(
        runtime: Arc<tokio::runtime::Runtime>,
        titles: Vec<String>,
    ) {
        use crate::pbt::invariants::fixed_point::OwedProbe;
        use crate::pbt::invariants::fixed_point::fixed_point;
        use crate::pbt::invariants::fixed_point::fixed_point_within;
        use crate::pbt::invariants::fixed_point::with_owed_probe;

        let env = crate::TestEnvironmentBuilder::new()
            .with_org_file(
                "doc.org",
                "* Fixture Heading\n:PROPERTIES:\n:ID: b-1\n:END:\n",
            )
            .build(runtime)
            .await
            .expect("build the environment");
        env.settle().await;
        let idle = env
            .injector()
            .expect("the app is running")
            .resolve::<OrgSyncIdleSignal>();
        let scanned_through = env.org_fs.last_change_seq();
        let emitted = std::rc::Rc::new(EmittedChanges::watch(&env.org_fs));
        let doc = env.org_file_path("doc.org");

        env.org_fs.arm_write_churn(&doc);
        for title in &titles {
            env.update_block_content("b-1", title)
                .await
                .expect("edit the block");
        }
        crate::polling::wait_until("a tick leaves org-poll owed", HANG, || {
            let signals = org_signals(&idle, &emitted, scanned_through);
            async move {
                let owing = owed(&signals.progress().await);
                match &owing[..] {
                    [only] if only.stage() == "org-poll" => crate::polling::Probe::Reached(()),
                    _ => crate::polling::Probe::NotYet(format!("{owing:?}")),
                }
            }
        })
        .await
        .unwrap_or_else(|hung| panic!("{hung}"));
        env.org_fs.hold_scans();
        tokio::time::timeout(HANG, env.org_fs.scan_parked())
            .await
            .expect("the loop's discovery scan parks within the settle hang deadline");

        let poll_requested_for = std::rc::Rc::new(std::cell::Cell::new(0));
        let probe: OwedProbe = std::rc::Rc::new(move || {
            let (idle, emitted) = (idle.clone(), emitted.clone());
            let poll_requested_for = poll_requested_for.clone();
            Box::pin(async move {
                let mut requested_for = poll_requested_for.get();
                let signals = org_signals(&idle, &emitted, scanned_through);
                let owing = owed_now(&signals, &mut requested_for).await;
                poll_requested_for.set(requested_for);
                owing.iter().map(ToString::to_string).collect()
            })
        });
        let stuck = with_owed_probe(
            probe.clone(),
            fixed_point_within(Duration::from_millis(200), "parked", (), || async {}),
        )
        .await
        .expect_err("the parked loop runs no poll pass");
        assert!(stuck.contains("stage org-poll"), "{stuck}");

        env.org_fs.release_scans();
        with_owed_probe(probe, fixed_point("resumed", (), || async {}))
            .await
            .unwrap_or_else(|stuck| panic!("{stuck}"));

        env.org_fs.disarm_write_churn(&doc);
        env.settle().await;
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 4, max_shrink_iters: 4, failure_persistence: None, ..ProptestConfig::default() })]

        /// A held write-back's retries never keep a fixed point waiting, and a
        /// poll pass that never comes is named.
        #[test]
        fn a_fixed_point_ends_while_a_write_back_is_held(
            titles in proptest::collection::vec("[a-z]{3,10}", 1..4),
        ) {
            let runtime = Arc::new(
                tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("build the runtime"),
            );
            runtime.block_on(a_fixed_point_asks_for_the_poll_pass_it_waits_for(
                runtime.clone(),
                titles,
            ));
        }

        /// A render the write-back loop has queued but not drained holds the
        /// settle on stage org-writeback alone, and after the loop resumes a
        /// disk read right after the settle reads the render the loop wrote.
        #[test]
        fn a_disk_read_after_the_settle_reads_the_render_the_loop_drained(
            titles in proptest::collection::vec("[a-z]{3,10}", 1..4),
        ) {
            let runtime = Arc::new(
                tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("build the runtime"),
            );
            runtime.block_on(a_queued_render_holds_the_settle_until_the_loop_writes_it(
                runtime.clone(),
                titles,
            ));
        }
    }
}
