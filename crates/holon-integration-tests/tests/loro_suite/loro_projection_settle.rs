//! The projection's settle predicate against the sink it feeds.
//!
//! Settled means every change in BOTH projected documents is in the sink. The
//! sink hook runs mid-apply — after the pass drained the pending facts, before
//! the rows land — which is the window a quiescence poll can hit.
//!
//! @pbt kind harness
//! @pbt covers loro-projection-settle — no settle while a change is in flight
//! or owed

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use anyhow::Result;
use holon_api::commit_clock::CommitSource;
use holon_core::OriginTaggedWrites;
use holon_core::ProjectionPass;
use holon_integration_tests::pbt::engine_views::engine_caught_up;
use holon_loro::CONTENT_RAW;
use holon_loro::CONTENT_TYPE;
use holon_loro::DocScope;
use holon_loro::LoroDocument;
use holon_loro::LoroDocumentStore;
use holon_loro::LoroProjection;
use holon_loro::STABLE_ID;
use holon_loro::SinkReader;
use holon_loro::TREE_NAME;
use loro::Frontiers;
use loro::TreeID;
use tokio::sync::RwLock;

use super::projection_harness::MemorySink;
use super::projection_harness::delete_block_in;
use super::projection_harness::insert_root_block;
use super::projection_harness::insert_root_block_in;

const SETTLE_LIMIT: Duration = Duration::from_secs(30);

struct Fixture {
    _tempdir: tempfile::TempDir,
    doc_store: Arc<RwLock<LoroDocumentStore>>,
    global: Arc<LoroDocument>,
    layout: Arc<LoroDocument>,
    sink: Arc<MemorySink>,
    projection: Arc<LoroProjection>,
    degraded: Arc<holon_conditions::ConditionBus>,
    engine: Arc<holon_views::engine::ViewEngine>,
}

impl Fixture {
    async fn new() -> Result<Self> {
        let tempdir = tempfile::tempdir()?;
        let doc_store = Arc::new(RwLock::new(LoroDocumentStore::new(
            tempdir.path().to_path_buf(),
        )));
        let global = doc_store.read().await.get_doc(DocScope::Global).await?;
        let layout = doc_store.read().await.get_doc(DocScope::Layout).await?;
        let sink = Arc::new(MemorySink::new());
        let degraded = Arc::new(holon_conditions::ConditionBus::new());
        let (clock, engine) = holon_integration_tests::pbt::engine_views::start_views_engine();
        let projection = Arc::new(LoroProjection::new(
            doc_store.clone(),
            Frontiers::default(),
            sink.clone() as Arc<dyn OriginTaggedWrites>,
            sink.clone() as Arc<dyn SinkReader>,
            tempdir.path().join("sidecar").join("sc.sync"),
            holon_api::block_read_model::BlockReadModel::new(),
            degraded.clone(),
            clock,
            engine.clone(),
        ));
        projection.install_doc_subscriptions().await?;
        projection.arm();
        Ok(Self {
            _tempdir: tempdir,
            doc_store,
            global,
            layout,
            sink,
            projection,
            degraded,
            engine,
        })
    }

    fn settled(&self) -> bool {
        settled(&self.projection, &self.global, &self.layout)
    }

    /// The views engine feeds the commit clock on its own thread, so a pass
    /// can return before the settle it leads to.
    async fn assert_settles(&self, what: &str) {
        tokio::time::timeout(SETTLE_LIMIT, self.projection.wait_settled())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "{what}: not settled within {SETTLE_LIMIT:?}, open: {}",
                    self.open().join(", ")
                )
            })
            .expect("the settle wait reads");
    }

    /// What keeps the projection from being settled. The layout watermark has
    /// no reader, so it is named only when nothing else is open.
    fn open(&self) -> Vec<String> {
        let head = self
            .global
            .with_read(|d| Ok(d.oplog_frontiers()))
            .expect("reading the oplog frontiers under the read guard");
        let watermark = self.projection.last_synced_value();
        let mut open = Vec::new();
        if watermark != head {
            open.push(format!("global watermark {watermark:?} behind {head:?}"));
        }
        if !self.projection.pending_is_empty() {
            open.push("pending changes".to_string());
        }
        for source in [CommitSource::LoroGlobal, CommitSource::LoroLayout] {
            let stamps = self.projection.commit_clock().outstanding(source);
            if !stamps.is_empty() {
                open.push(format!("unfed {source:?} stamps {stamps:?}"));
            }
        }
        if open.is_empty() {
            open.push("layout watermark".to_string());
        }
        open
    }

    /// Asked at once, and again after the engine fed all it was given: a late
    /// feed cannot stand in for the reason the caller expects.
    #[track_caller]
    fn assert_not_settled(&self, why: &str) -> Result<()> {
        assert!(!self.settled(), "{why}");
        engine_caught_up(&self.engine)?;
        assert!(!self.settled(), "{why} (asked after the feed)");
        Ok(())
    }

    /// One pass with a folder in the place of the sidecar file, which refuses
    /// the write for every user, root included.
    async fn project_with_unwritable_sidecar(&self) -> Result<ProjectionPass> {
        let sidecar = self._tempdir.path().join("sidecar").join("sc.sync");
        if sidecar.exists() {
            std::fs::remove_file(&sidecar).expect("the sidecar file makes room");
        }
        std::fs::create_dir_all(&sidecar).expect("the folder takes the sidecar's place");
        let pass = self.projection.project().await;
        std::fs::remove_dir(&sidecar).expect("the folder is still there and empty");
        pass
    }

    /// Record the settle verdict at the moment the sink write starts.
    fn observe_settle_mid_apply(&self) -> Arc<StdMutex<Vec<bool>>> {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let (engine, projection, global, layout, out) = (
            self.engine.clone(),
            self.projection.clone(),
            self.global.clone(),
            self.layout.clone(),
            seen.clone(),
        );
        self.sink.set_apply_hook(Arc::new(move || {
            engine_caught_up(&engine).expect("the views engine handles the pass's feeds");
            out.lock()
                .unwrap()
                .push(settled(&projection, &global, &layout));
        }));
        seen
    }
}

fn settled(projection: &LoroProjection, global: &LoroDocument, layout: &LoroDocument) -> bool {
    let frontiers = |doc: &LoroDocument| {
        doc.with_read(|d| Ok(d.oplog_frontiers()))
            .expect("reading the oplog frontiers under the read guard")
    };
    projection.is_settled_at(&frontiers(global), &frontiers(layout))
}

fn insert_child_in(doc: &LoroDocument, parent: TreeID, stable_id: &str) -> Result<()> {
    doc.with_write(holon_loro::WriteOrigin::Probe("settle"), |txn| {
        let tree = txn.get_tree(TREE_NAME);
        let node = tree.create(Some(parent))?;
        let meta = tree.get_meta(node)?;
        meta.insert(STABLE_ID, loro::LoroValue::from(stable_id))?;
        meta.insert(CONTENT_TYPE, loro::LoroValue::from("text"))?;
        meta.ensure_mergeable_text(CONTENT_RAW)?
            .insert(0, stable_id)?;
        txn.commit();
        Ok(())
    })
}

#[tokio::test]
async fn a_layout_create_is_not_settled_before_its_row_lands() -> Result<()> {
    let fx = Fixture::new().await?;
    insert_root_block(&fx.doc_store, "global-id", "global").await?;
    let parent = insert_root_block_in(&fx.doc_store, DocScope::Layout, "panel-id", "panel").await?;
    assert_eq!(fx.projection.project().await?, ProjectionPass::Converged);
    fx.assert_settles("the seed pass over both documents").await;

    insert_child_in(&fx.layout, parent, "panel-child-id")?;
    fx.assert_not_settled("a committed layout create is owed to the sink")?;

    let mid_apply = fx.observe_settle_mid_apply();
    assert_eq!(fx.projection.project().await?, ProjectionPass::Converged);
    assert_eq!(
        *mid_apply.lock().unwrap(),
        [false],
        "the layout create's pass reported settled while its row was still in flight"
    );
    assert!(
        fx.sink
            .row_ids()
            .iter()
            .any(|i: &String| i == "block:panel-child-id"),
        "the create reached the sink: {:?}",
        fx.sink.row_ids()
    );
    fx.assert_settles("the pass that landed the row").await;
    Ok(())
}

#[tokio::test]
async fn a_pass_that_owes_a_withheld_op_is_not_settled() -> Result<()> {
    let fx = Fixture::new().await?;
    insert_root_block(&fx.doc_store, "keep-id", "kept").await?;
    let gone = insert_root_block(&fx.doc_store, "gone-id", "removed later").await?;
    assert_eq!(fx.projection.project().await?, ProjectionPass::Converged);

    delete_block_in(&fx.doc_store, DocScope::Global, gone).await?;
    let half_born = fx
        .global
        .with_write(holon_loro::WriteOrigin::Probe("settle"), |txn| {
            Ok(txn.get_tree(TREE_NAME).create(None)?)
        })?;
    assert_eq!(
        fx.projection.project().await?,
        ProjectionPass::Incomplete { withheld: 1 }
    );
    fx.assert_not_settled(
        "the withheld delete is still owed to the sink, so the projection is not settled",
    )?;
    // The half-born node also keeps the clock unfed, so ask the watermark too.
    assert_ne!(
        fx.projection.last_synced_value(),
        fx.global.with_read(|d| Ok(d.oplog_frontiers()))?,
        "the watermark passed a delete the sink does not have"
    );

    delete_block_in(&fx.doc_store, DocScope::Global, half_born).await?;
    assert_eq!(fx.projection.project().await?, ProjectionPass::Converged);
    assert_eq!(fx.sink.row_ids(), ["block:keep-id"]);
    fx.assert_settles("the pass that paid the withheld delete")
        .await;
    Ok(())
}

fn model_holds(fx: &Fixture, id: &str) -> bool {
    use holon_api::block_read_model::BlockDeltaSource;
    fx.projection
        .read_model()
        .as_ref()
        .blocks()
        .read()
        .contains_key(id)
}

/// A snapshot with an unreadable live node is not published to the read
/// model, so the commits it walked stay unfed until a settled pass.
#[tokio::test]
async fn a_pass_over_an_unsettled_snapshot_reports_unsettled_until_the_node_settles() -> Result<()>
{
    let fx = Fixture::new().await?;
    insert_root_block(&fx.doc_store, "seed-id", "seed").await?;
    assert_eq!(fx.projection.project().await?, ProjectionPass::Converged);

    let half_born = fx
        .global
        .with_write(holon_loro::WriteOrigin::Probe("settle"), |txn| {
            Ok(txn.get_tree(TREE_NAME).create(None)?)
        })?;
    insert_root_block(&fx.doc_store, "late-id", "late").await?;
    for _ in 0..2 {
        let clock = fx.projection.commit_clock();
        assert_eq!(
            fx.projection.project().await?,
            ProjectionPass::Unsettled,
            "a Converged pass ends the run loop's re-drive while global stamps {:?} and layout \
             stamps {:?} are unfed",
            clock.outstanding(CommitSource::LoroGlobal),
            clock.outstanding(CommitSource::LoroLayout),
        );
        engine_caught_up(&fx.engine)?;
        assert!(
            !fx.settled() || model_holds(&fx, "block:late-id"),
            "settled while the read model lacks block:late-id"
        );
    }

    fx.global
        .with_write(holon_loro::WriteOrigin::Probe("settle"), |txn| {
            holon_loro::write_stable_id(txn, half_born, "grown-id")?;
            let meta = txn.get_tree(TREE_NAME).get_meta(half_born)?;
            meta.insert(CONTENT_TYPE, loro::LoroValue::from("text"))?;
            meta.ensure_mergeable_text(CONTENT_RAW)?
                .insert(0, "grown")?;
            Ok(())
        })?;
    assert_eq!(fx.projection.project().await?, ProjectionPass::Converged);
    fx.assert_settles("the pass after the node settled").await;
    assert!(model_holds(&fx, "block:late-id") && model_holds(&fx, "block:grown-id"));
    Ok(())
}

/// A flush that gives up on an unsettled pass discloses it through the
/// projection, which must raise the banner the run loop's next converged pass
/// clears.
#[tokio::test]
async fn a_disclosed_unsettled_flush_raises_the_run_loops_banner() -> Result<()> {
    use holon_core::DownstreamProjection;

    let fx = Fixture::new().await?;
    fx.global
        .with_write(holon_loro::WriteOrigin::Probe("settle"), |txn| {
            Ok(txn.get_tree(TREE_NAME).create(None)?)
        })?;
    assert_eq!(
        DownstreamProjection::flush(fx.projection.as_ref())
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?,
        ProjectionPass::Unsettled
    );
    fx.projection
        .disclose_degraded(ProjectionPass::UNSETTLED_REASON.to_string());

    let current = fx.degraded.current();
    assert_eq!(current.len(), 1, "{current:?}");
    assert_eq!(
        current[0].condition_key(),
        holon_loro::loro_sync_controller::projection_degraded_key()
    );
    assert!(
        format!("{:?}", current[0].reason).contains(ProjectionPass::UNSETTLED_REASON),
        "{current:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_pass_whose_sidecar_write_fails_is_not_settled_and_recovers() -> Result<()> {
    let fx = Fixture::new().await?;
    insert_root_block(&fx.doc_store, "a-id", "a").await?;
    assert_eq!(fx.projection.project().await?, ProjectionPass::Converged);

    let b = insert_root_block(&fx.doc_store, "b-id", "b").await?;
    let err = fx
        .project_with_unwritable_sidecar()
        .await
        .expect_err("an unwritable sidecar fails the pass");
    assert!(format!("{err:#}").contains("sidecar"), "{err:#}");
    fx.assert_not_settled("a pass that returned Err reported settled")?;

    delete_block_in(&fx.doc_store, DocScope::Global, b).await?;
    assert_eq!(fx.projection.project().await?, ProjectionPass::Converged);
    assert_eq!(
        fx.sink.row_ids(),
        ["block:a-id"],
        "the delete after the failed pass never reached the sink"
    );
    fx.assert_settles("the pass after the failed one").await;
    Ok(())
}

/// A layout commit that lands while the pass reads the global doc: the
/// layout read takes its facts, so the pass that writes its row settles, and
/// the next pass has nothing to walk.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_to_one_doc_while_the_pass_reads_the_other_settles_in_that_pass() -> Result<()> {
    let fx = Fixture::new().await?;
    insert_root_block(&fx.doc_store, "global-id", "global").await?;
    let parent = insert_root_block_in(&fx.doc_store, DocScope::Layout, "panel-id", "panel").await?;
    assert_eq!(fx.projection.project().await?, ProjectionPass::Converged);

    let fired = std::sync::atomic::AtomicBool::new(false);
    let layout = fx.layout.clone();
    fx.projection.set_read_seam(Arc::new(move |source| {
        if source != CommitSource::LoroGlobal
            || fired.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let layout = layout.clone();
        std::thread::spawn(move || insert_child_in(&layout, parent, "panel-child-id"))
            .join()
            .unwrap()
            .expect("the layout commit lands while only the global doc is read");
    }));
    assert_eq!(fx.projection.project().await?, ProjectionPass::Converged);
    assert!(
        fx.sink
            .row_ids()
            .iter()
            .any(|i: &String| i == "block:panel-child-id"),
        "the layout read took the commit's facts: {:?}",
        fx.sink.row_ids()
    );

    let full_before = holon_loro::projection_stats::snapshot().full_passes;
    assert_eq!(fx.projection.project().await?, ProjectionPass::Converged);
    assert_eq!(
        holon_loro::projection_stats::snapshot().full_passes - full_before,
        0,
        "the pass after the one that wrote every row walked the whole tree"
    );
    fx.assert_settles("the pass that read both documents").await;
    Ok(())
}

/// One change to a settle input, or a pass.
#[derive(Debug, Clone, Copy)]
enum Step {
    CommitBlock(CommitSource),
    CommitOutsideTheTree,
    /// A stamp the views engine owes, as its own thread holds it after a pass.
    MintStamp(CommitSource),
    /// The engine feeds the stamps it owes. A commit's stamp is the pass's to
    /// feed, so a feed that would cover one does not happen.
    FeedStamps(CommitSource),
    Project,
    /// A pass that writes its rows and feeds its stamps, then fails to
    /// persist the watermark, so the watermark stays behind.
    ProjectFailingSidecar,
    BootWatermark,
}

fn step() -> impl proptest::strategy::Strategy<Value = Step> {
    use proptest::prelude::*;
    let source = prop_oneof![
        Just(CommitSource::LoroGlobal),
        Just(CommitSource::LoroLayout)
    ];
    prop_oneof![
        3 => source.clone().prop_map(Step::CommitBlock),
        1 => Just(Step::CommitOutsideTheTree),
        2 => source.clone().prop_map(Step::MintStamp),
        2 => source.prop_map(Step::FeedStamps),
        3 => Just(Step::Project),
        1 => Just(Step::ProjectFailingSidecar),
        2 => Just(Step::BootWatermark),
    ]
}

type Waiter = std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>;

fn park(projection: &Arc<LoroProjection>) -> Waiter {
    let projection = projection.clone();
    // Unconstrained, a poll cannot yield before the settle read.
    Box::pin(tokio::task::unconstrained(async move {
        projection.wait_settled().await
    }))
}

/// One poll, with a waker no one calls: the wait returns in this poll only if
/// a wake it selects on fired since its last settle read.
fn poll_once(waiter: &mut Waiter) -> Result<bool> {
    let mut cx = std::task::Context::from_waker(futures::task::noop_waker_ref());
    match waiter.as_mut().poll(&mut cx) {
        std::task::Poll::Ready(settled) => settled.map(|()| true),
        std::task::Poll::Pending => Ok(false),
    }
}

/// Poll the parked wait (or park one): it returns iff the projection is
/// settled. One poll decides; no timeout.
fn check_wait(fx: &Fixture, slot: &StdMutex<Option<Waiter>>, at: &str) -> Result<()> {
    let settled = fx.settled();
    let mut slot = slot.lock().unwrap();
    let waiter = slot.get_or_insert_with(|| park(&fx.projection));
    assert_eq!(
        poll_once(waiter)?,
        settled,
        "{at}: the settle wait's return disagrees with is_settled = {settled}"
    );
    if settled {
        *slot = None;
    }
    Ok(())
}

/// Invariant W: after every step a waiter parked before it has returned iff
/// `is_settled` holds. A pass's own engine feeds land mid-apply, before its
/// end, so only the pass's end can wake the waiter on its last change.
async fn every_settle_change_wakes_the_wait(steps: &[Step]) -> Result<()> {
    let fx = Arc::new(Fixture::new().await?);
    let waiter: Arc<StdMutex<Option<Waiter>>> = Arc::new(StdMutex::new(None));
    let fed_in_last_apply: Arc<StdMutex<Option<u64>>> = Arc::new(StdMutex::new(None));
    {
        let (fx_hook, waiter, fed_in_last_apply) = (
            Arc::downgrade(&fx),
            waiter.clone(),
            fed_in_last_apply.clone(),
        );
        let fed = fx.projection.commit_clock().fed();
        fx.sink.set_apply_hook(Arc::new(move || {
            let fx = fx_hook.upgrade().expect("the fixture outlives its passes");
            engine_caught_up(&fx.engine).expect("the views engine handles the pass's feeds");
            check_wait(&fx, &waiter, "mid-apply").expect("the settle wait reads");
            *fed_in_last_apply.lock().unwrap() = Some(*fed.borrow());
        }));
    }
    let fed = fx.projection.commit_clock().fed();
    let mut owed = std::collections::HashSet::new();
    check_wait(&fx, &waiter, "start")?;
    for (i, step) in steps.iter().copied().enumerate() {
        let clock = fx.projection.commit_clock();
        let id = format!("wake-{i}");
        match step {
            Step::CommitBlock(CommitSource::LoroGlobal) => {
                insert_root_block_in(&fx.doc_store, DocScope::Global, &id, &id).await?;
            }
            Step::CommitBlock(_) => {
                insert_root_block_in(&fx.doc_store, DocScope::Layout, &id, &id).await?;
            }
            Step::CommitOutsideTheTree => {
                fx.global
                    .with_write(holon_loro::WriteOrigin::Probe("settle"), |txn| {
                        txn.get_map("settle_wake_probe").insert("n", i as i64)?;
                        Ok(())
                    })?;
            }
            Step::MintStamp(source) => {
                owed.insert(clock.mint(source));
            }
            Step::FeedStamps(source) => {
                let outstanding = clock.outstanding(source);
                let owed_first = outstanding.iter().take_while(|s| owed.contains(*s)).count();
                if let Some(&cover) = outstanding[..owed_first].last() {
                    clock.feed_through(source, cover)?;
                }
            }
            Step::Project | Step::ProjectFailingSidecar => {
                *fed_in_last_apply.lock().unwrap() = None;
                if let Step::Project = step {
                    fx.projection.project().await?;
                } else {
                    // A pass with nothing to write returns before the sidecar.
                    if let Err(e) = fx.project_with_unwritable_sidecar().await {
                        assert!(format!("{e:#}").contains("sidecar"), "{e:#}");
                    }
                }
                engine_caught_up(&fx.engine)?;
                if let Some(at_apply) = *fed_in_last_apply.lock().unwrap() {
                    assert_eq!(
                        *fed.borrow(),
                        at_apply,
                        "step {i}: a feed after the pass's last apply would mask its end's wake"
                    );
                }
            }
            Step::BootWatermark => {
                let frontiers = fx.global.with_read(|doc| Ok(doc.oplog_frontiers()))?;
                fx.projection.set_boot_watermark(frontiers);
            }
        }
        check_wait(&fx, &waiter, &format!("after step {i} {step:?}"))?;
    }
    Ok(())
}

fn run_steps(steps: &[Step]) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(every_settle_change_wakes_the_wait(steps))
}

/// Fixed cases, run before the drawn ones.
const EXAMPLES: &[&[Step]] = &[
    // A stamp fed after the last pass: only the `fed` arm can wake.
    &[
        Step::CommitBlock(CommitSource::LoroGlobal),
        Step::CommitBlock(CommitSource::LoroLayout),
        Step::Project,
        Step::MintStamp(CommitSource::LoroGlobal),
        Step::FeedStamps(CommitSource::LoroGlobal),
        Step::MintStamp(CommitSource::LoroLayout),
        Step::FeedStamps(CommitSource::LoroLayout),
    ],
    // The stamps are fed mid-apply: only the end of the pass can wake.
    &[Step::CommitBlock(CommitSource::LoroGlobal), Step::Project],
    // The boot write is the last change: only its own wake can wake.
    &[
        Step::CommitBlock(CommitSource::LoroGlobal),
        Step::CommitBlock(CommitSource::LoroLayout),
        Step::Project,
        Step::CommitBlock(CommitSource::LoroGlobal),
        Step::ProjectFailingSidecar,
        Step::BootWatermark,
    ],
];

#[test]
fn every_settle_input_change_wakes_a_parked_wait() {
    use proptest::test_runner::Config;
    use proptest::test_runner::TestCaseError;
    use proptest::test_runner::TestRunner;
    for steps in EXAMPLES {
        run_steps(steps).unwrap_or_else(|e| panic!("example {steps:?}: {e:#}"));
    }
    TestRunner::new(Config {
        cases: 48,
        failure_persistence: None,
        ..Config::default()
    })
    .run(&proptest::collection::vec(step(), 1..14), |steps| {
        run_steps(&steps).map_err(|e| TestCaseError::fail(format!("{e:#}")))
    })
    .unwrap();
}
