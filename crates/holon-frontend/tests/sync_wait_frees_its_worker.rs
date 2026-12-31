//! The synchronous services of the reactive engine (`watch_query`,
//! `list_templates`, `resolve_block`) wait on a future that needs a free
//! runtime worker: it spawns a task, awaits it and sleeps, and every caller
//! enters before any finishes. Every call must return from runtime workers,
//! from threads outside the runtime and from threads
//! inside a current-thread runtime, at any worker count, with the same result.
//!
//! The watcher of a live query over the same engine parts: while a query that
//! failed waits for its next try, its error is the answer and the window owes
//! no delivery. A view that joins a running watcher after the block of its
//! query moved shows the rows of the new place.

use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use futures::StreamExt;
use holon_api::EntityUri;
use holon_api::QueryLanguage;
use holon_api::Value;
use holon_api::block::Block;
use holon_api::streaming::EnrichedChange;
use holon_core::storage::BlockQuerySource;
use holon_core::storage::BlockSnapshot;
use holon_core::storage::FocusRoot;
use holon_frontend::platform::BootDisclosure;
use holon_frontend::platform::BootStep;
use holon_frontend::platform::PlatformCapabilities;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveEngine;
use holon_frontend::template_placement::TemplateChoice;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

const DEADLINE: Duration = Duration::from_secs(30);

/// Lets no caller's future finish before all `expected` have entered, then
/// needs a worker (a spawned task) and the timer.
struct Gate {
    arrived: tokio::sync::watch::Sender<usize>,
    expected: usize,
}

impl Gate {
    fn new(expected: usize) -> Arc<Self> {
        Arc::new(Self {
            arrived: tokio::sync::watch::channel(0).0,
            expected,
        })
    }

    async fn pass(&self) {
        let mut rx = self.arrived.subscribe();
        self.arrived.send_modify(|n| *n += 1);
        rx.wait_for(|n| *n >= self.expected)
            .await
            .expect("the gate's sender lives as long as the case");
        tokio::spawn(async {}).await.expect("the gate task joins");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

struct GatedEngine {
    gate: Arc<Gate>,
    outcome: Result<(), String>,
}

#[async_trait::async_trait]
impl holon_api::QueryEngine for GatedEngine {
    async fn lookup_block_path(&self, _: &EntityUri) -> Result<String> {
        anyhow::bail!("GatedEngine has no blocks")
    }

    async fn watch_query(
        &self,
        _: &str,
        _: QueryLanguage,
        _: std::collections::HashMap<String, Value>,
        _: Option<holon_api::QueryContext>,
        _: holon_api::render_requirements::RenderRequirements,
    ) -> Result<holon_api::EnrichedChangeStream> {
        self.gate.pass().await;
        match &self.outcome {
            Ok(()) => Ok(tokio_stream::wrappers::ReceiverStream::new(
                tokio::sync::mpsc::channel(1).1,
            )),
            Err(msg) => Err(anyhow::anyhow!(msg.clone())),
        }
    }

    async fn delivery_owed(&self) -> Result<Vec<holon_api::delivery_ledger::Owed>> {
        anyhow::bail!("GatedEngine does not track delivery")
    }

    fn routed_through(&self) -> Result<u64> {
        Ok(0)
    }

    fn emitted_through(&self) -> Result<u64> {
        Ok(0)
    }

    fn operations_in_flight(&self) -> usize {
        0
    }

    fn progress(&self) -> holon_api::query_engine::EngineProgress {
        Default::default()
    }

    async fn search_link_candidates(&self, _: &str) -> Result<Vec<holon_api::LinkCandidate>> {
        anyhow::bail!("GatedEngine has no blocks")
    }

    async fn block_content_by_id(&self, _: &EntityUri) -> Result<Option<String>> {
        anyhow::bail!("GatedEngine has no blocks")
    }

    async fn block_task_state_by_id(&self, _: &EntityUri) -> Result<Option<String>> {
        anyhow::bail!("GatedEngine has no blocks")
    }
}

struct GatedSnapshots {
    gate: Arc<Gate>,
    outcome: Result<Vec<Block>, String>,
}

#[async_trait::async_trait]
impl BlockQuerySource for GatedSnapshots {
    async fn snapshot(
        &self,
    ) -> std::result::Result<BlockSnapshot, Box<dyn std::error::Error + Send + Sync>> {
        self.gate.pass().await;
        match &self.outcome {
            Ok(blocks) => Ok(BlockSnapshot::from_ordered(
                blocks.clone(),
                std::iter::empty::<FocusRoot>(),
            )),
            Err(msg) => Err(msg.clone().into()),
        }
    }
}

struct NoUi;

#[async_trait::async_trait]
impl holon_api::UiWatcher for NoUi {
    async fn watch_ui(self: Arc<Self>, _: EntityUri) -> Result<holon_api::WatchHandle> {
        anyhow::bail!("NoUi watches no UI")
    }
}

/// Every row has the same profile without operations.
struct PlainProfile;

impl holon_api::entity_profile::ProfileResolving for PlainProfile {
    fn resolve(
        &self,
        _: &std::collections::HashMap<String, Value>,
    ) -> Arc<holon_api::RenderProfile> {
        Arc::new(holon_api::RenderProfile {
            name: "plain".into(),
            render: holon_api::render_types::RenderExpr::FunctionCall {
                name: "row".into(),
                args: vec![],
            },
            operations: vec![],
            variants: vec![],
        })
    }

    fn resolve_with_computed(
        &self,
        row: &std::collections::HashMap<String, Value>,
    ) -> (
        Arc<holon_api::RenderProfile>,
        std::collections::HashMap<String, Value>,
    ) {
        (self.resolve(row), Default::default())
    }

    fn resolve_batch(
        &self,
        rows: &[std::collections::HashMap<String, Value>],
    ) -> Vec<Arc<holon_api::RenderProfile>> {
        rows.iter().map(|row| self.resolve(row)).collect()
    }
}

fn build_engine(
    rt: &tokio::runtime::Handle,
    gate: &Arc<Gate>,
    watch: Result<(), String>,
    snapshot: Result<Vec<Block>, String>,
) -> Arc<ReactiveEngine> {
    engine_over(
        rt,
        Arc::new(GatedEngine {
            gate: gate.clone(),
            outcome: watch,
        }),
        GatedSnapshots {
            gate: gate.clone(),
            outcome: snapshot,
        },
    )
}

fn engine_over(
    rt: &tokio::runtime::Handle,
    queries: Arc<dyn holon_api::QueryEngine>,
    snapshots: GatedSnapshots,
) -> Arc<ReactiveEngine> {
    let _entered = rt.enter();
    let disclosure = BootDisclosure::new(PlatformCapabilities::current());
    disclosure.performed(BootStep::ThemeAndPreferences);
    disclosure.performed(BootStep::PublishErrorTracker);
    let parts = holon_frontend::SessionParts::with_capabilities(
        Some(queries),
        Arc::new(snapshots),
        None,
        Arc::new(NoUi),
        Arc::new(PlainProfile),
        holon_api::link_parser::LinkTargetClassifier::default(),
        disclosure.finish(),
    );
    let session = Arc::new(holon_frontend::FrontendSession::from_parts(parts));
    Arc::new(ReactiveEngine::new(
        session,
        rt.clone(),
        Arc::new(holon_frontend::shadow_builders::build_shadow_interpreter()),
        |_, _| unreachable!("the synchronous services interpret nothing"),
        Arc::new(OnceLock::new()),
        Arc::new(holon_core::NoReadOnlyDocuments),
    ))
}

#[derive(Clone, Debug)]
enum Marker {
    Absent,
    Named {
        key: &'static str,
        name: String,
    },
    Blank {
        key: &'static str,
        name: &'static str,
    },
    NotString {
        key: &'static str,
        value: i64,
    },
}

#[derive(Clone, Debug)]
struct DrawnBlock {
    bare: String,
    content: String,
    marker: Marker,
    template_vars: bool,
}

impl DrawnBlock {
    fn build(&self) -> Block {
        let mut block = Block::new_text(
            EntityUri::block(&self.bare),
            EntityUri::no_parent(),
            self.content.clone(),
        );
        let marker = match &self.marker {
            Marker::Absent => None,
            Marker::Named { key, name } => Some((key, Value::String(name.clone()))),
            Marker::Blank { key, name } => Some((key, Value::String(name.to_string()))),
            Marker::NotString { key, value } => Some((key, Value::Integer(*value))),
        };
        if let Some((key, value)) = marker {
            block.properties.insert(key.to_string(), value);
        }
        if self.template_vars {
            block
                .properties
                .insert("template_vars".into(), Value::String("x".into()));
        }
        block
    }

    fn template(&self, built: &Block) -> Option<TemplateChoice> {
        let name = match &self.marker {
            Marker::Named { name, .. } => name.clone(),
            Marker::Blank { .. } => built.content.clone(),
            Marker::Absent | Marker::NotString { .. } => return None,
        };
        Some(TemplateChoice {
            template_id: built.id.as_str().to_string(),
            name,
        })
    }
}

#[derive(Clone, Copy, Debug)]
enum Placement {
    Worker,
    OutsideRuntime,
    /// Inside `block_on` of a current-thread runtime of the caller's own.
    InsideCurrentThread,
    /// Holding the enter guard of a current-thread runtime of its own.
    EnteredCurrentThread,
}

fn current_thread() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("a current-thread runtime builds")
}

#[derive(Clone, Debug)]
enum Op {
    WatchQuery(QueryLanguage),
    ListTemplates,
    /// `Some(i)` resolves the block at `i` modulo the block count; `None` or
    /// no blocks resolves an id no block has.
    ResolveBlock(Option<usize>),
}

#[derive(Clone, Debug)]
struct Case {
    workers: usize,
    callers: Vec<(Placement, Op)>,
    watch: Result<(), String>,
    snapshot: Result<Vec<DrawnBlock>, String>,
}

#[derive(Clone, Debug)]
enum Call {
    Watch(QueryLanguage),
    Templates,
    Resolve(String),
}

#[derive(Clone, Debug, PartialEq)]
enum Outcome {
    Watch(Result<(), String>),
    Templates(Vec<TemplateChoice>),
    Resolved(Option<Box<Block>>),
    Panicked(String),
}

fn sorted(mut templates: Vec<TemplateChoice>) -> Vec<TemplateChoice> {
    templates.sort_by(|a, b| (&a.template_id, &a.name).cmp(&(&b.template_id, &b.name)));
    templates
}

fn panic_text(payload: Box<dyn std::any::Any + Send>) -> String {
    match payload.downcast::<String>() {
        Ok(s) => *s,
        Err(payload) => match payload.downcast::<&'static str>() {
            Ok(s) => s.to_string(),
            Err(_) => "<non-string panic payload>".to_string(),
        },
    }
}

fn call(engine: &ReactiveEngine, call: &Call) -> Outcome {
    catch_unwind(AssertUnwindSafe(|| match call {
        Call::Watch(lang) => Outcome::Watch(
            BuilderServices::watch_query(engine, "from block", *lang, None)
                .map(drop)
                .map_err(|e| format!("{e:#}")),
        ),
        Call::Templates => Outcome::Templates(sorted(BuilderServices::list_templates(engine))),
        Call::Resolve(id) => {
            Outcome::Resolved(BuilderServices::resolve_block(engine, id).map(Box::new))
        }
    }))
    .unwrap_or_else(|payload| Outcome::Panicked(panic_text(payload)))
}

fn run_case(case: &Case) -> Result<(), String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(case.workers)
        .enable_time()
        .build()
        .expect("a multi-thread runtime builds");
    let drawn = case.snapshot.clone();
    let blocks: Result<Vec<Block>, String> = drawn
        .as_ref()
        .map(|ds| ds.iter().map(DrawnBlock::build).collect())
        .map_err(Clone::clone);
    let calls: Vec<Call> = case
        .callers
        .iter()
        .map(|(_, op)| match op {
            Op::WatchQuery(lang) => Call::Watch(*lang),
            Op::ListTemplates => Call::Templates,
            Op::ResolveBlock(pick) => Call::Resolve(match (pick, &blocks) {
                (Some(i), Ok(bs)) if !bs.is_empty() => bs[i % bs.len()].id.as_str().to_string(),
                _ => "block:ABSENT".to_string(),
            }),
        })
        .collect();
    let gate = Gate::new(calls.len());
    let engine = build_engine(rt.handle(), &gate, case.watch.clone(), blocks.clone());
    let (tx, rx) = mpsc::channel();
    for (i, ((placement, _), c)) in case.callers.iter().zip(&calls).enumerate() {
        let (engine, c, tx) = (engine.clone(), c.clone(), tx.clone());
        let run = move || {
            let out = call(&engine, &c);
            tx.send((i, out))
                .expect("the test thread waits for every caller");
        };
        match placement {
            Placement::Worker => drop(rt.spawn(async move { run() })),
            Placement::OutsideRuntime => drop(std::thread::spawn(run)),
            Placement::InsideCurrentThread => drop(std::thread::spawn(move || {
                current_thread().block_on(async move { run() })
            })),
            Placement::EnteredCurrentThread => drop(std::thread::spawn(move || {
                let own = current_thread();
                let _entered = own.enter();
                run()
            })),
        }
    }
    drop(tx);
    let placements: Vec<Placement> = case.callers.iter().map(|(p, _)| *p).collect();
    let deadline = Instant::now() + DEADLINE;
    let mut outcomes: Vec<Option<Outcome>> = vec![None; calls.len()];
    for _ in 0..calls.len() {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok((i, out)) => outcomes[i] = Some(out),
            Err(e) => {
                let missing: Vec<usize> = (0..calls.len())
                    .filter(|i| outcomes[*i].is_none())
                    .collect();
                rt.shutdown_background();
                return Err(format!(
                    "W={} K={} placements={placements:?} calls={calls:?}: callers {missing:?} \
                     did not return within {DEADLINE:?} ({e})",
                    case.workers,
                    calls.len()
                ));
            }
        }
    }
    {
        let _entered = rt.enter();
        drop(engine);
    }
    rt.shutdown_background();
    let templates = |ds: &Vec<DrawnBlock>, bs: &Vec<Block>| {
        sorted(
            ds.iter()
                .zip(bs)
                .filter_map(|(d, b)| d.template(b))
                .collect(),
        )
    };
    for (i, (c, got)) in calls.iter().zip(outcomes).enumerate() {
        let got = got.expect("every caller returned");
        let expected = match (c, &drawn, &blocks) {
            (Call::Watch(_), _, _) => Outcome::Watch(case.watch.clone()),
            (Call::Templates, Ok(ds), Ok(bs)) => Outcome::Templates(templates(ds, bs)),
            (Call::Templates, _, _) => Outcome::Templates(Vec::new()),
            (Call::Resolve(id), _, Ok(bs)) => Outcome::Resolved(
                bs.iter()
                    .find(|b| b.id.as_str() == id)
                    .cloned()
                    .map(Box::new),
            ),
            (Call::Resolve(_), _, Err(_)) => Outcome::Resolved(None),
        };
        if got != expected {
            return Err(format!(
                "W={} K={} placements={placements:?}: caller {i} ({c:?}) returned {got:?}, \
                 expected {expected:?}",
                case.workers,
                calls.len()
            ));
        }
    }
    Ok(())
}

fn marker() -> impl Strategy<Value = Marker> {
    let key = prop::sample::select(vec!["template", "TEMPLATE", "Template"]);
    prop_oneof![
        Just(Marker::Absent),
        (key.clone(), "[a-z][a-z-]{0,8}").prop_map(|(key, name)| Marker::Named { key, name }),
        (key.clone(), prop::sample::select(vec!["", "  "]))
            .prop_map(|(key, name)| Marker::Blank { key, name }),
        (key, any::<i64>()).prop_map(|(key, value)| Marker::NotString { key, value }),
    ]
}

fn drawn_blocks() -> impl Strategy<Value = Vec<DrawnBlock>> {
    prop::collection::hash_set("[a-z0-9]{1,8}", 0..5)
        .prop_flat_map(|ids| {
            let ids: Vec<String> = ids.into_iter().collect();
            let n = ids.len();
            (
                Just(ids),
                prop::collection::vec(("[a-zA-Z ]{0,10}", marker(), any::<bool>()), n),
            )
        })
        .prop_map(|(ids, rest)| {
            ids.into_iter()
                .zip(rest)
                .map(|(bare, (content, marker, template_vars))| DrawnBlock {
                    bare,
                    content,
                    marker,
                    template_vars,
                })
                .collect()
        })
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        prop_oneof![
            Just(QueryLanguage::HolonPrql),
            Just(QueryLanguage::HolonGql),
            Just(QueryLanguage::HolonSql),
        ]
        .prop_map(Op::WatchQuery),
        Just(Op::ListTemplates),
        proptest::option::of(any::<usize>()).prop_map(Op::ResolveBlock),
    ]
}

fn engine_case() -> impl Strategy<Value = Case> {
    (2usize..=4)
        .prop_flat_map(|w| {
            let all_workers =
                prop::collection::vec(op().prop_map(|op| (Placement::Worker, op)), 1..=2 * w + 1);
            let placement = prop_oneof![
                Just(Placement::Worker),
                Just(Placement::OutsideRuntime),
                Just(Placement::InsideCurrentThread),
                Just(Placement::EnteredCurrentThread),
            ];
            let mixed = prop::collection::vec((placement, op()), 1..=2 * w + 1);
            (
                Just(w),
                prop_oneof![all_workers, mixed],
                prop_oneof![Just(Ok(())), "[a-z ]{1,12}".prop_map(Err)],
                prop_oneof![drawn_blocks().prop_map(Ok), "[a-z ]{1,12}".prop_map(Err)],
            )
        })
        .prop_map(|(workers, callers, watch, snapshot)| Case {
            workers,
            callers,
            watch,
            snapshot,
        })
}

fn static_cases() -> Vec<Case> {
    let drawn = |bare: &str, content: &str, marker: Marker, template_vars| DrawnBlock {
        bare: bare.into(),
        content: content.into(),
        marker,
        template_vars,
    };
    vec![
        Case {
            workers: 2,
            callers: vec![
                (Placement::Worker, Op::WatchQuery(QueryLanguage::HolonPrql)),
                (Placement::Worker, Op::WatchQuery(QueryLanguage::HolonPrql)),
            ],
            watch: Ok(()),
            snapshot: Ok(Vec::new()),
        },
        Case {
            workers: 2,
            callers: vec![
                (Placement::Worker, Op::WatchQuery(QueryLanguage::HolonGql)),
                (Placement::Worker, Op::ListTemplates),
                (Placement::Worker, Op::ResolveBlock(Some(0))),
            ],
            watch: Err("engine gone".into()),
            snapshot: Ok(vec![
                drawn(
                    "a1",
                    "Daily",
                    Marker::Named {
                        key: "TEMPLATE",
                        name: "daily-note".into(),
                    },
                    true,
                ),
                drawn(
                    "b2",
                    "Weekly review",
                    Marker::Blank {
                        key: "template",
                        name: "  ",
                    },
                    false,
                ),
                drawn(
                    "c3",
                    "Plain",
                    Marker::NotString {
                        key: "Template",
                        value: 7,
                    },
                    true,
                ),
            ]),
        },
        Case {
            workers: 3,
            callers: vec![
                (Placement::Worker, Op::WatchQuery(QueryLanguage::HolonSql)),
                (Placement::OutsideRuntime, Op::ListTemplates),
                (Placement::Worker, Op::ListTemplates),
                (Placement::Worker, Op::ResolveBlock(Some(1))),
            ],
            watch: Ok(()),
            snapshot: Err("store closed".into()),
        },
        Case {
            workers: 2,
            callers: vec![
                (Placement::Worker, Op::ListTemplates),
                (
                    Placement::InsideCurrentThread,
                    Op::WatchQuery(QueryLanguage::HolonPrql),
                ),
                (Placement::EnteredCurrentThread, Op::ResolveBlock(Some(0))),
                (Placement::InsideCurrentThread, Op::ListTemplates),
                (
                    Placement::EnteredCurrentThread,
                    Op::WatchQuery(QueryLanguage::HolonSql),
                ),
            ],
            watch: Err("engine gone".into()),
            snapshot: Ok(vec![drawn(
                "d4",
                "Standup",
                Marker::Named {
                    key: "template",
                    name: "standup".into(),
                },
                false,
            )]),
        },
    ]
}

#[test]
fn sync_wait_on_the_runtime_returns_from_every_caller_placement() {
    for case in static_cases() {
        run_case(&case).unwrap_or_else(|e| panic!("{e}"));
    }
    let mut runner = TestRunner::new(Config {
        cases: 64,
        max_shrink_iters: 8,
        max_shrink_time: 120_000,
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(&engine_case(), |case| {
            run_case(&case).map_err(TestCaseError::fail)
        })
        .unwrap_or_else(|e| panic!("{e}"));
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Try {
    /// The table is not there yet: the watcher tries again.
    Fails,
    /// The query can never succeed: the watcher stops.
    Refused,
    Delivers,
}

/// Each `watch_query` ends as the next drawn try says, once it is let go.
struct TriedEngine {
    tries: Vec<Try>,
    begun: std::sync::atomic::AtomicUsize,
    go: tokio::sync::Semaphore,
}

#[async_trait::async_trait]
impl holon_api::QueryEngine for TriedEngine {
    async fn lookup_block_path(&self, _: &EntityUri) -> Result<String> {
        anyhow::bail!("TriedEngine has no blocks")
    }

    async fn watch_query(
        &self,
        _: &str,
        _: QueryLanguage,
        _: std::collections::HashMap<String, Value>,
        _: Option<holon_api::QueryContext>,
        _: holon_api::render_requirements::RenderRequirements,
    ) -> Result<holon_api::EnrichedChangeStream> {
        holon_api::live_data::reporting_cursor().expect("the watcher reports to a cursor");
        let n = self.begun.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.go.acquire().await.expect("never closed").forget();
        match self.tries[n] {
            Try::Fails => Err(anyhow::anyhow!("no such table")),
            Try::Refused => Err(holon_api::QueryRefused("no such column".into()).into()),
            Try::Delivers => {
                let (tx, rx) = tokio::sync::mpsc::channel(1);
                tokio::spawn(async move {
                    tx.send(holon_api::BatchWithMetadata {
                        inner: holon_api::Batch { items: vec![] },
                        metadata: Default::default(),
                    })
                    .await
                    .expect("the watcher reads its stream");
                    tx.closed().await;
                });
                Ok(tokio_stream::wrappers::ReceiverStream::new(rx))
            }
        }
    }

    async fn delivery_owed(&self) -> Result<Vec<holon_api::delivery_ledger::Owed>> {
        Ok(vec![])
    }

    fn routed_through(&self) -> Result<u64> {
        Ok(0)
    }

    fn emitted_through(&self) -> Result<u64> {
        Ok(0)
    }

    fn operations_in_flight(&self) -> usize {
        0
    }

    fn progress(&self) -> holon_api::query_engine::EngineProgress {
        Default::default()
    }

    async fn search_link_candidates(&self, _: &str) -> Result<Vec<holon_api::LinkCandidate>> {
        anyhow::bail!("TriedEngine has no blocks")
    }

    async fn block_content_by_id(&self, _: &EntityUri) -> Result<Option<String>> {
        anyhow::bail!("TriedEngine has no blocks")
    }

    async fn block_task_state_by_id(&self, _: &EntityUri) -> Result<Option<String>> {
        anyhow::bail!("TriedEngine has no blocks")
    }
}

/// Shorter than the shortest pause between two tries.
const BEFORE_THE_NEXT_TRY: Duration = Duration::from_millis(100);

async fn within(
    limit: Duration,
    what: &str,
    met: impl Fn() -> bool,
) -> std::result::Result<(), TestCaseError> {
    let ends = tokio::time::Instant::now() + limit;
    while !met() {
        prop_assert!(tokio::time::Instant::now() < ends, "{}", what);
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    Ok(())
}

proptest! {
    /// Assures that a window with a failing query comes to rest: it owes a
    /// delivery during each try and nothing between two tries or at the end.
    #[test]
    fn a_failed_query_owes_nothing_until_its_next_try(
        failures in 0usize..8,
        last in prop_oneof![Just(Try::Refused), Just(Try::Delivers)],
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("a current-thread runtime builds");
        let mut tries = vec![Try::Fails; failures];
        tries.push(last);
        let queries = Arc::new(TriedEngine {
            tries: tries.clone(),
            begun: Default::default(),
            go: tokio::sync::Semaphore::new(0),
        });
        let engine = engine_over(
            rt.handle(),
            queries.clone(),
            GatedSnapshots { gate: Gate::new(0), outcome: Ok(vec![]) },
        );
        rt.block_on(async {
            let (_, mut view) = engine.watch_query_live(
                "SELECT id FROM later".into(),
                QueryLanguage::HolonSql,
                holon_api::render_types::RenderExpr::FunctionCall {
                    name: "table".into(),
                    args: vec![],
                },
                None,
                engine.clone(),
            );
            let mut first = view.first_delivery.take();
            prop_assert!(first.is_some(), "a new view has no answer yet");
            let watermark = engine.ui_watermark();
            for (n, tried) in tries.iter().enumerate() {
                within(Duration::from_secs(6), "the watcher tries", || {
                    queries.begun.load(std::sync::atomic::Ordering::SeqCst) == n + 1
                })
                .await?;
                prop_assert!(!watermark.owed().is_empty(), "try {} of {:?} is owed", n, tries);
                queries.go.add_permits(1);
                within(
                    BEFORE_THE_NEXT_TRY,
                    &format!("still owed after try {n} of {tries:?} ended as {tried:?}"),
                    || watermark.owed().is_empty(),
                )
                .await?;
                if let Some(first) = first.take() {
                    let shown = tokio::time::timeout(BEFORE_THE_NEXT_TRY, first).await;
                    prop_assert!(shown.is_ok(), "the first answer shows");
                }
            }
            Ok(())
        })?;
    }
}

/// One block whose path changes when it moves. A watch delivers one row named
/// by the path that it looks from.
#[derive(Default)]
struct MovingBlock {
    parent: std::sync::atomic::AtomicUsize,
    lookup_takes: std::sync::atomic::AtomicU64,
    lookup_fails: std::sync::atomic::AtomicBool,
    start_takes: std::sync::atomic::AtomicU64,
    deleted: std::sync::atomic::AtomicBool,
    running: Arc<std::sync::Mutex<Vec<(String, RowSender)>>>,
}

type RowSender = tokio::sync::mpsc::Sender<holon_api::BatchWithMetadata<EnrichedChange>>;

const MOVING: &str = "moving";

/// The rows of a watch that looks from below `parent`: `n` tells them apart.
fn row_below(parent: &str, n: usize) -> EntityUri {
    EntityUri::block(&format!("{parent}-row-{n}"))
}

fn batch_of(items: Vec<EnrichedChange>) -> holon_api::BatchWithMetadata<EnrichedChange> {
    holon_api::BatchWithMetadata {
        inner: holon_api::Batch { items },
        metadata: Default::default(),
    }
}

fn created(id: &EntityUri) -> EnrichedChange {
    let row = [("id".into(), Value::String(id.to_string()))]
        .into_iter()
        .collect();
    holon_api::Change::Created {
        data: holon_api::widget_spec::EnrichedRow::from_raw(row, |_| Default::default()),
        origin: local(),
    }
}

fn local() -> holon_api::ChangeOrigin {
    holon_api::ChangeOrigin::Local {
        operation_id: None,
        trace_id: None,
    }
}

impl MovingBlock {
    fn parent(&self) -> String {
        format!("parent-{}", self.parent.load(SeqCst))
    }

    /// The parents that the running watches look from.
    fn looks_from(&self) -> Vec<String> {
        let running = self.running.lock().unwrap();
        running.iter().map(|(from, _)| from.clone()).collect()
    }

    fn each_running_watch_sends(&self, items: impl Fn(&str) -> Vec<EnrichedChange>) {
        for (from, rows) in self.running.lock().unwrap().iter() {
            rows.try_send(batch_of(items(from)))
                .expect("room for a batch");
        }
    }
}

#[async_trait::async_trait]
impl holon_api::QueryEngine for MovingBlock {
    async fn lookup_block_path(&self, _: &EntityUri) -> Result<String> {
        let path = format!("/block:{}/block:{MOVING}/", self.parent());
        let fails = self.lookup_fails.load(SeqCst) || self.deleted.load(SeqCst);
        tokio::time::sleep(Duration::from_millis(self.lookup_takes.load(SeqCst))).await;
        anyhow::ensure!(!fails, "the path is not there");
        Ok(path)
    }

    async fn watch_query(
        &self,
        _: &str,
        _: QueryLanguage,
        _: std::collections::HashMap<String, Value>,
        context: Option<holon_api::QueryContext>,
        _: holon_api::render_requirements::RenderRequirements,
    ) -> Result<holon_api::EnrichedChangeStream> {
        holon_api::live_data::reporting_cursor().expect("the watcher reports to a cursor");
        let path = format!("{:?}", context.expect("a context").path_context);
        let from = path
            .split_once("/block:")
            .and_then(|(_, rest)| rest.split_once('/'))
            .expect("a path below a parent")
            .0
            .to_string();
        tokio::time::sleep(Duration::from_millis(self.start_takes.load(SeqCst))).await;
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let rows = match self.deleted.load(SeqCst) {
            true => vec![],
            false => vec![created(&row_below(&from, 0))],
        };
        tx.try_send(batch_of(rows)).expect("room for a batch");
        self.running.lock().unwrap().push((from, tx.clone()));
        let running = self.running.clone();
        tokio::spawn(async move {
            tx.closed().await;
            running
                .lock()
                .unwrap()
                .retain(|(_, other)| !other.same_channel(&tx));
        });
        Ok(tokio_stream::wrappers::ReceiverStream::new(rx))
    }

    async fn delivery_owed(&self) -> Result<Vec<holon_api::delivery_ledger::Owed>> {
        Ok(vec![])
    }

    fn routed_through(&self) -> Result<u64> {
        Ok(0)
    }

    fn emitted_through(&self) -> Result<u64> {
        Ok(0)
    }

    fn operations_in_flight(&self) -> usize {
        0
    }

    fn progress(&self) -> holon_api::query_engine::EngineProgress {
        Default::default()
    }

    async fn search_link_candidates(&self, _: &str) -> Result<Vec<holon_api::LinkCandidate>> {
        anyhow::bail!("MovingBlock has no blocks")
    }

    async fn block_content_by_id(&self, _: &EntityUri) -> Result<Option<String>> {
        anyhow::bail!("MovingBlock has no blocks")
    }

    async fn block_task_state_by_id(&self, _: &EntityUri) -> Result<Option<String>> {
        anyhow::bail!("MovingBlock has no blocks")
    }
}

#[derive(Clone, Debug)]
enum ViewStep {
    /// So many views open at the same moment.
    Open(usize),
    CloseOldest,
    /// The block moves. A running watch that looks from there gets its row;
    /// `true`: one that looks from another place loses its rows.
    Move(usize, bool),
    /// The running watch sends one more row.
    RowArrives,
    /// The block goes away with its rows.
    Delete,
    Restore,
    LookupTakes(u64),
    /// The start of a watch takes so long.
    StartTakes(u64),
    LookupFails(bool),
    Pass(u64),
    /// Time for each retry; then the watch looks from where the last view
    /// that opened after the last move found the block.
    Rest,
}

fn view_step() -> impl Strategy<Value = ViewStep> {
    prop_oneof![
        4 => (1usize..3).prop_map(ViewStep::Open),
        1 => Just(ViewStep::CloseOldest),
        3 => (0usize..3, any::<bool>()).prop_map(|(to, clears)| ViewStep::Move(to, clears)),
        2 => Just(ViewStep::RowArrives),
        2 => (0u64..6).prop_map(ViewStep::LookupTakes),
        2 => (0u64..6).prop_map(ViewStep::StartTakes),
        1 => any::<bool>().prop_map(ViewStep::LookupFails),
        1 => Just(ViewStep::Delete),
        1 => Just(ViewStep::Restore),
        3 => (0u64..8).prop_map(ViewStep::Pass),
    ]
}

/// `None`: the view shows its error, not a list.
fn ids_of(view: &holon_frontend::LiveBlock) -> Option<std::collections::BTreeSet<EntityUri>> {
    let list = view.tree.collection.as_ref()?;
    let rows = list.children_snapshot();
    Some(
        rows.iter()
            .map(|child| child.entity_id().expect("a row has an id"))
            .collect(),
    )
}

fn deleted(from: &str, rows_sent: usize) -> Vec<EnrichedChange> {
    (0..=rows_sent)
        .map(|n| holon_api::Change::Deleted {
            id: row_below(from, n).to_string(),
            origin: local(),
        })
        .collect()
}

/// So many milliseconds after the store lost rows, a list may be empty.
const SEEN_AFTER: u64 = 3;

struct OpenView {
    view: holon_frontend::LiveBlock,
    /// While it runs, the view says "Loading…".
    loads: Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>>,
    /// The block did not move or go away since the view opened.
    unmoved: bool,
    /// Its list had rows at the last look.
    shows: bool,
}

fn a_new_view_looks_from_the_place_of_its_block(
    steps: &[ViewStep],
) -> std::result::Result<(), TestCaseError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("a current-thread runtime builds");
    let queries = Arc::new(MovingBlock::default());
    let engine = engine_over(
        rt.handle(),
        queries.clone(),
        GatedSnapshots {
            gate: Gate::new(0),
            outcome: Ok(vec![]),
        },
    );
    let list = holon_api::render_dsl::parse_render_dsl("list(#{item_template: text(col(\"id\"))})")
        .expect("the list parses");
    rt.block_on(async {
        let mut views = std::collections::VecDeque::<OpenView>::new();
        let mut key = None;
        let mut rows_sent = 0;
        let mut may_empty = 0;
        // The end lets each lookup succeed, and a last view looks again.
        let end = [
            ViewStep::LookupFails(false),
            ViewStep::Rest,
            ViewStep::Restore,
            ViewStep::Open(1),
            ViewStep::Pass(6_000),
        ];
        for step in steps.iter().chain(&end) {
            let mut passes = 0;
            match step {
                ViewStep::Open(count) => {
                    for _ in 0..*count {
                        let shown = views
                            .front()
                            .and(key.as_ref())
                            .map(|key| engine.registry_row_ids(key).expect("a watched query"));
                        let (opened, mut view) = engine.watch_query_live(
                            "from descendants".into(),
                            QueryLanguage::HolonPrql,
                            list.clone(),
                            Some(holon_frontend::reactive::WatchContext::Within(
                                EntityUri::block(MOVING),
                            )),
                            engine.clone(),
                        );
                        let failed = engine.ensure_watching(&opened).error().is_some();
                        key = Some(opened);
                        let loads = view.first_delivery.take();
                        prop_assert_eq!(
                            loads.is_some(),
                            !failed && shown.is_none_or(|shown| shown.is_empty()),
                            "a view loads while it has neither rows nor an error"
                        );
                        views.push_back(OpenView {
                            view,
                            loads,
                            unmoved: true,
                            shows: false,
                        });
                    }
                }
                ViewStep::CloseOldest => drop(views.pop_front()),
                ViewStep::Move(to, clears) => {
                    queries.parent.store(*to, SeqCst);
                    let place = queries.parent();
                    let there = !queries.deleted.load(SeqCst);
                    if *clears {
                        may_empty = SEEN_AFTER;
                    }
                    queries.each_running_watch_sends(|from| match from == place {
                        true if there => vec![created(&row_below(from, 0))],
                        true => vec![],
                        false if *clears => deleted(from, rows_sent),
                        false => vec![],
                    });
                    views.iter_mut().for_each(|view| view.unmoved = false);
                }
                ViewStep::Delete => {
                    queries.deleted.store(true, SeqCst);
                    queries.each_running_watch_sends(|from| deleted(from, rows_sent));
                    views.iter_mut().for_each(|view| view.unmoved = false);
                }
                ViewStep::Restore => {
                    queries.deleted.store(false, SeqCst);
                    may_empty = SEEN_AFTER;
                    let place = queries.parent();
                    queries.each_running_watch_sends(|from| match from == place {
                        true => vec![created(&row_below(from, 0))],
                        false => vec![],
                    });
                }
                ViewStep::RowArrives if queries.deleted.load(SeqCst) => {}
                ViewStep::RowArrives => {
                    rows_sent += 1;
                    queries.each_running_watch_sends(|from| {
                        vec![created(&row_below(from, rows_sent))]
                    });
                }
                ViewStep::LookupTakes(ms) => queries.lookup_takes.store(*ms, SeqCst),
                ViewStep::StartTakes(ms) => queries.start_takes.store(*ms, SeqCst),
                ViewStep::LookupFails(fails) => queries.lookup_fails.store(*fails, SeqCst),
                ViewStep::Pass(ms) => passes = *ms,
                ViewStep::Rest => passes = 6_000,
            }
            for _ in 0..passes {
                tokio::time::sleep(Duration::from_millis(1)).await;
                let Some(key) = key.as_ref().filter(|_| !views.is_empty()) else {
                    continue;
                };
                let rows = engine.registry_row_ids(key).expect("a watched query");
                let error = engine.ensure_watching(key).error();
                let from: std::collections::BTreeSet<_> = rows
                    .iter()
                    .map(|id| {
                        id.as_str()
                            .split_once("-row-")
                            .expect("a row")
                            .0
                            .to_string()
                    })
                    .collect();
                prop_assert!(from.len() <= 1, "rows of two places: {:?}", rows);
                prop_assert!(
                    error.is_none() || rows.is_empty(),
                    "an error hides the rows {:?}",
                    rows
                );
                may_empty = match queries.deleted.load(SeqCst) {
                    true => SEEN_AFTER,
                    false => may_empty.max(1) - 1,
                };
                for open in &mut views {
                    let shows = ids_of(&open.view).is_some_and(|rows| !rows.is_empty());
                    prop_assert!(
                        shows || !open.shows || may_empty > 0,
                        "a list is empty for a moment"
                    );
                    open.shows = shows;
                    let Some(loads) = open.loads.as_mut() else {
                        continue;
                    };
                    if futures::poll!(loads.as_mut()).is_ready() {
                        open.loads = None;
                        prop_assert!(
                            !rows.is_empty() || error.is_some() || !open.unmoved,
                            "a view stops loading with neither rows nor an error"
                        );
                    }
                    prop_assert!(
                        open.loads.is_none() || rows.is_empty(),
                        "a view says that it loads over the rows {:?}",
                        rows
                    );
                }
            }
            if matches!(step, ViewStep::Rest)
                && !queries.deleted.load(SeqCst)
                && views.back().is_some_and(|open| open.unmoved)
            {
                prop_assert_eq!(queries.looks_from(), vec![queries.parent()]);
            }
        }
        // As the window does: an error gives way to the list again.
        for open in &mut views {
            let changes = &mut open.view.structural_changes;
            while let std::task::Poll::Ready(tree) = futures::poll!(changes.next()) {
                open.view.tree = tree.expect("the watcher runs");
            }
            let services: Arc<dyn BuilderServices> = engine.clone();
            holon_frontend::reactive_view::start_reactive_views(
                &open.view.tree,
                &services,
                engine.runtime_handle(),
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let parent = queries.parent();
        prop_assert_eq!(queries.looks_from(), vec![parent.clone()]);
        let key = key.expect("the end opens a view");
        prop_assert_eq!(engine.ensure_watching(&key).error(), None);
        let rows = engine.registry_row_ids(&key).expect("a watched query");
        prop_assert!(rows.iter().all(|id| id.as_str().contains(&parent)));
        prop_assert_eq!(engine.ui_watermark().owed(), Vec::<String>::new());
        for (n, open) in views.iter().enumerate() {
            prop_assert!(open.loads.is_none(), "view {} still loads", n);
            prop_assert_eq!(
                ids_of(&open.view),
                Some(rows.clone()),
                "the list of view {}",
                n
            );
        }
        prop_assert_eq!(engine.active_watcher_count(), 1);
        drop(views);
        tokio::time::sleep(Duration::from_millis(1)).await;
        prop_assert_eq!(engine.active_watcher_count(), 0);
        prop_assert_eq!(engine.watcher_registry_len(), 0);
        prop_assert_eq!(queries.looks_from(), Vec::<String>::new());
        Ok(())
    })
}

/// Assures that a view opened after its block moved looks from the new place,
/// also while an older view of the same query is open, and that the older
/// view follows it.
#[test]
fn each_view_of_a_moved_block_shows_the_rows_of_its_place() {
    use ViewStep::*;
    let fixed: [&[ViewStep]; 11] = [
        &[Open(1), Pass(3), Move(1, false), Open(1), Pass(3)],
        &[Open(1), Pass(3), Move(1, true), Pass(3), Open(1), Pass(3)],
        // The block moves during the lookup of the second view.
        &[
            Open(1),
            Pass(3),
            Move(1, false),
            LookupTakes(4),
            Open(1),
            Pass(2),
            Move(2, false),
            Open(1),
        ],
        // Two views join before the first rows are there.
        &[LookupTakes(4), Open(1), Pass(1), Move(1, false), Open(2)],
        // Rows arrive while the new place is looked up, and right after.
        &[
            Open(1),
            Pass(3),
            Move(1, false),
            LookupTakes(4),
            Open(1),
            Pass(2),
            RowArrives,
            Pass(3),
            RowArrives,
        ],
        // A view closes, and the block moves again, while the watch starts
        // anew.
        &[
            Open(2),
            Pass(3),
            Move(1, false),
            StartTakes(5),
            Open(1),
            Pass(2),
            CloseOldest,
            Pass(1),
            Move(2, false),
            Pass(1),
            Open(1),
            Pass(9),
        ],
        // The block goes away while the watch starts anew.
        &[
            Open(1),
            Pass(3),
            Move(1, false),
            StartTakes(5),
            Open(1),
            Pass(2),
            Delete,
            Pass(9),
            Open(1),
            Pass(3),
        ],
        // The move is undone while the watch starts anew, and after it.
        &[
            Open(1),
            Pass(3),
            Move(1, false),
            StartTakes(5),
            Open(1),
            Pass(2),
            Move(0, false),
            Pass(9),
            Open(1),
            Pass(9),
        ],
        &[
            Open(1),
            Pass(3),
            Move(1, true),
            Move(0, true),
            Open(1),
            Pass(3),
        ],
        // Rows arrive for a view that waits for the lookup.
        &[
            Open(1),
            Pass(3),
            Move(1, true),
            Pass(3),
            LookupTakes(5),
            Open(1),
            RowArrives,
            Pass(3),
        ],
        // The lookup fails for a view that has rows, and for one without.
        &[
            Open(1),
            Pass(3),
            LookupFails(true),
            Open(1),
            Pass(3),
            Move(1, true),
            Pass(3),
            Open(1),
            Pass(3),
        ],
    ];
    for steps in fixed {
        a_new_view_looks_from_the_place_of_its_block(steps)
            .unwrap_or_else(|e| panic!("{e}\n{steps:?}"));
    }
    proptest!(|(steps in prop::collection::vec(view_step(), 1..14))| {
        a_new_view_looks_from_the_place_of_its_block(&steps)?;
    });
}
