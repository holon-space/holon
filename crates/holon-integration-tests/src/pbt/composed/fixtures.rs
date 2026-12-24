//! Slice-agnostic test doubles for the composed-invariant catalog, plus a small
//! prelude so a per-invariant test module needs only
//! `use crate::pbt::composed::fixtures::*`.
//!
//! The SUT doubles ([`FixtureBackend`], [`BuggyEditor`], [`FixtureLoroLog`],
//! [`FixtureSqlProjection`], …) hand-craft states the real validating APIs
//! can't produce, to drive invariants to *failure*. They don't touch a real
//! backend — the catch tests run without Turso/Loro/MemoryBackend.
//!
//! The **reference** side is no longer faked here: slices and catch tests seed
//! the real [`ReferenceState`](crate::pbt::reference_state::ReferenceState)
//! oracle via [`seed_ref`](crate::pbt::composed::subsystem_seed::seed_ref) /
//! [`seed_ref_with_editor`](crate::pbt::composed::subsystem_seed::seed_ref_with_editor)
//! (F2 Stage 2 — the hand-rolled `FixtureRef`/`FixtureEditorRef`/`EditorModel`
//! ref models were retired). The text primitive both sides share lives in
//! `holon_frontend::editor_caret`.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;

pub use holon_api::Block;
pub use holon_api::BlockContent;
pub use holon_api::ContentType;
pub use holon_api::EntityUri;
use holon_pbt_core::capabilities::SutBackend;
use holon_pbt_core::capabilities::SutEditorMirrorRead;
use holon_pbt_core::capabilities::SutErrorLog;
use holon_pbt_core::capabilities::SutLoroLog;
use holon_pbt_core::capabilities::SutLoroTaskState;
use holon_pbt_core::capabilities::SutOrderKeys;
use holon_pbt_core::capabilities::SutRenderer;
use holon_pbt_core::capabilities::SutSqlProjection;
use holon_pbt_core::capabilities::SutViewSelection;
use holon_pbt_core::capabilities::WidgetSnapshot;
pub use holon_pbt_core::composition::CapMap;
use holon_pbt_core::composition::CapProvider;
use holon_pbt_core::composition::Config;
pub use holon_pbt_core::composition::run_selected;

// Prelude: the catalog a test drives, re-exported so `fixtures::*` is a
// one-line import. (Builders are slice-specific and imported from each slice
// directly.)
pub use super::catalog::composed_invariant_catalog;

pub fn uri(s: &str) -> EntityUri {
    EntityUri::parse(s).expect("valid test EntityUri")
}

// ─── Block-tree SUT/Ref doubles ──────────────────────────────────────────

/// A fixture SUT that returns a hand-crafted block list — used to drive the
/// structural invariants to *failure*, which the real `MemoryBackend` API
/// (which enforces the domain rules at write time) cannot construct. Same
/// `SutBackend` cap, so it composes through the identical selection path.
pub struct FixtureBackend {
    pub blocks: Vec<Block>,
}

#[async_trait::async_trait(?Send)]
impl SutBackend for FixtureBackend {
    async fn live_block_snapshot(&self) -> Vec<Block> {
        self.blocks.clone()
    }
    async fn block_raw_snapshot(&self) -> Vec<Block> {
        self.blocks.clone()
    }
    async fn live_focus_root_rows(&self) -> Vec<(String, String)> {
        Vec::new()
    }
}

impl CapProvider for FixtureBackend {
    fn register(self: Arc<Self>, caps: &mut CapMap) {
        caps.insert(self as Arc<dyn SutBackend>);
    }
}

pub fn fixture_slice(blocks: Vec<Block>) -> CapMap {
    Config::new().with(FixtureBackend { blocks }).build()
}

/// The order column a real projection carries beside its blocks. A SEPARATE
/// component from [`FixtureBackend`] so `fixture_slice` keeps projecting no
/// order keys at all — `inv-birth-contract-satisfied` then deselects there
/// (the honest answer for a double with no order column) instead of failing
/// every existing catch test on a facet that fixture never modelled.
pub struct FixtureOrderKeys {
    pub keys: Vec<(EntityUri, String)>,
}

#[async_trait::async_trait(?Send)]
impl SutOrderKeys for FixtureOrderKeys {
    async fn live_block_order_keys(&self) -> Vec<(EntityUri, String)> {
        self.keys.clone()
    }
}

impl CapProvider for FixtureOrderKeys {
    fn register(self: Arc<Self>, caps: &mut CapMap) {
        caps.insert(self as Arc<dyn SutOrderKeys>);
    }
}

pub fn fixture_slice_with_order_keys(
    blocks: Vec<Block>,
    order_keys: Vec<(EntityUri, String)>,
) -> CapMap {
    Config::new()
        .with(FixtureBackend { blocks })
        .with(FixtureOrderKeys { keys: order_keys })
        .build()
}

// ─── Editor (second SUT component) doubles ───────────────────────────────

/// A SUT editor with hand-set, deliberately-wrong live text/caret — drives
/// the editor invariants to *failure*, which a correct `InMemEditorComponent`
/// cannot produce. Same `SutEditorMirrorRead` cap, identical selection path.
pub struct BuggyEditor {
    pub block: EntityUri,
    pub text: String,
    pub caret: usize,
}

impl SutEditorMirrorRead for BuggyEditor {
    fn editor_caret_byte(&self, block_id: &EntityUri) -> Result<Option<usize>, String> {
        if block_id == &self.block {
            Ok(Some(self.caret))
        } else {
            Ok(None)
        }
    }
    fn editor_live_text(&self, block_id: &EntityUri) -> Result<String, String> {
        if block_id == &self.block {
            Ok(self.text.clone())
        } else {
            Err(format!("no editor for {block_id}"))
        }
    }
    fn editor_slash_menu_labels(
        &self,
        block_id: &EntityUri,
    ) -> Result<Option<Vec<String>>, String> {
        Err(format!(
            "the buggy editor double has no slash menu ({block_id})"
        ))
    }
}

impl CapProvider for BuggyEditor {
    fn register(self: Arc<Self>, caps: &mut CapMap) {
        caps.insert(self as Arc<dyn SutEditorMirrorRead>);
    }
}

pub fn buggy_editor_map(editor: BuggyEditor) -> CapMap {
    Config::new().with(editor).build()
}

// ─── Loro-log SUT double ─────────────────────────────────────────────────

/// A hand-crafted [`SutLoroLog`] SUT — a Loro store that can be told to *report
/// an error* (`had_errors`) or to hand back a *deliberately mis-ordered* child
/// list (`children`), neither of which the real `LoroBackendComponent` (a valid
/// CRDT) can produce. Same `SutLoroLog` cap, identical selection path, so the
/// Loro invariants' catch tests run with no real Loro tree.
#[derive(Default)]
pub struct FixtureLoroLog {
    pub had_errors: bool,
    /// `parent stable-id → ordered child stable-ids`, as `loro_children_of`
    /// reports them. A parent absent from the map yields `None` (the body skips
    /// it), matching a parent not represented in the tree.
    pub children: std::collections::HashMap<String, Vec<String>>,
}

#[async_trait::async_trait(?Send)]
impl SutLoroLog for FixtureLoroLog {
    async fn loro_had_errors(&self) -> bool {
        self.had_errors
    }
    async fn loro_children_of(&self, parent: &str) -> Option<Vec<String>> {
        self.children.get(parent).cloned()
    }
    /// Unused by the wired Loro invariants (`loro_no_errors`,
    /// `loro_children_match_ref` read only the two methods above); honest
    /// `None`.
    async fn loro_block_snapshot(&self) -> Option<Vec<Block>> {
        None
    }
    /// No live doc behind a fixture — honest `None` (the clock-sync seam then
    /// has nothing to sync, which is correct: fixtures drive no peers).
    async fn loro_lamport_height(&self) -> Option<u32> {
        None
    }
}

impl CapProvider for FixtureLoroLog {
    fn register(self: Arc<Self>, caps: &mut CapMap) {
        caps.insert(self as Arc<dyn SutLoroLog>);
    }
}

pub fn loro_log_map(log: FixtureLoroLog) -> CapMap {
    Config::new().with(log).build()
}

// ─── Error-log SUT double ─────────────────────────────────────────────────

/// A hand-crafted [`SutErrorLog`] SUT — its `error_count` can be set non-zero
/// to inject what a clean frontend session can't, so the `inv-no-errors` catch
/// test runs without a real `FrontendSession`. Same `SutErrorLog` cap,
/// identical selection path.
#[derive(Default)]
pub struct FixtureErrorLog {
    pub error_count: usize,
    pub context: Vec<String>,
}

#[async_trait::async_trait(?Send)]
impl SutErrorLog for FixtureErrorLog {
    async fn app_error_count(&self) -> usize {
        self.error_count
    }
    async fn app_error_context(&self) -> Vec<String> {
        self.context.clone()
    }
}

impl CapProvider for FixtureErrorLog {
    fn register(self: Arc<Self>, caps: &mut CapMap) {
        caps.insert(self as Arc<dyn SutErrorLog>);
    }
}

pub fn error_log_map(log: FixtureErrorLog) -> CapMap {
    Config::new().with(log).build()
}

// ─── SQL-projection SUT double ────────────────────────────────────────────

/// A hand-crafted [`SutSqlProjection`] SUT — its `block_content` map can be set
/// to *diverge* from the reference, which the real `SqlProjectionComponent`
/// (writing through the production block operations) cannot produce. Same
/// `SutSqlProjection` cap, identical selection path, so the SQL-projection
/// invariants' catch tests run with no real Turso engine. Only the methods the
/// wired SQL invariants read carry data; the rest are honest empties.
#[derive(Default)]
pub struct FixtureSqlProjection {
    /// `id → content` as the SQL `block_raw.content` projection reports it.
    pub content: HashMap<EntityUri, String>,
    /// `id → task_state` as the SQL `json_extract(properties,'$.task_state')`
    /// projection reports it — set on the catch path to *diverge* from the Loro
    /// projection, which a synced store can't produce.
    pub task_state: HashMap<EntityUri, String>,
}

#[async_trait::async_trait(?Send)]
impl SutSqlProjection for FixtureSqlProjection {
    async fn block_content(&self, id: &EntityUri) -> Option<String> {
        self.content.get(id).cloned()
    }

    async fn all_block_ids(&self) -> BTreeSet<EntityUri> {
        // Union of both projections so `inv-task-state-storage-coherence`
        // (which iterates `all_block_ids`) visits the task_state-only ids too.
        self.content
            .keys()
            .chain(self.task_state.keys())
            .cloned()
            .collect()
    }

    // ─── honest empties (no wired invariant reads these on the catch path) ──
    async fn block_row(&self, _: &EntityUri) -> Option<Vec<String>> {
        None
    }
    async fn sorted_children(&self, _: &EntityUri) -> Vec<EntityUri> {
        Vec::new()
    }
    async fn watch_row_count(&self, _: &str) -> Option<usize> {
        None
    }
    async fn block_raw_row(&self, _: &EntityUri) -> Option<Vec<String>> {
        None
    }
    async fn block_tag_block_ids(&self) -> BTreeSet<EntityUri> {
        BTreeSet::new()
    }
    async fn block_task_state(&self, id: &EntityUri) -> Option<String> {
        self.task_state.get(id).cloned()
    }
    async fn block_link_targets(&self, _: &EntityUri) -> Vec<(String, Option<EntityUri>)> {
        Vec::new()
    }
}

impl CapProvider for FixtureSqlProjection {
    fn register(self: Arc<Self>, caps: &mut CapMap) {
        caps.insert(self as Arc<dyn SutSqlProjection>);
    }
}

/// Build a SUT `CapMap` exposing only `SutSqlProjection` over a hand-set
/// `id → content` map.
pub fn sql_projection_map(content: Vec<(EntityUri, &str)>) -> CapMap {
    let content = content
        .into_iter()
        .map(|(id, c)| (id, c.to_string()))
        .collect();
    Config::new()
        .with(FixtureSqlProjection {
            content,
            task_state: HashMap::new(),
        })
        .build()
}

// ─── Loro task_state SUT double ───────────────────────────────────────────

/// A hand-crafted [`SutLoroTaskState`] SUT — its `id → task_state` map is the
/// Loro projection side of `inv-task-state-storage-coherence`. Paired with a
/// [`FixtureSqlProjection`] whose `task_state` map *disagrees*, it drives the
/// coherence invariant to failure — a Loro↔SQL desync the synced
/// `LoroBackendComponent`/`SqlProjectionComponent` pair can't produce.
#[derive(Default)]
pub struct FixtureLoroTaskState {
    /// `id → task_state` as the Loro `properties["task_state"]` projection
    /// reports it. An id absent from the map yields `None`.
    pub task_state: HashMap<EntityUri, String>,
}

#[async_trait::async_trait(?Send)]
impl SutLoroTaskState for FixtureLoroTaskState {
    async fn loro_task_states(&self) -> std::collections::BTreeMap<String, Option<String>> {
        self.task_state
            .iter()
            .map(|(id, state)| (id.as_str().to_string(), Some(state.clone())))
            .collect()
    }
}

impl CapProvider for FixtureLoroTaskState {
    fn register(self: Arc<Self>, caps: &mut CapMap) {
        caps.insert(self as Arc<dyn SutLoroTaskState>);
    }
}

/// Build a SUT `CapMap` hosting **both** `SutSqlProjection` and
/// `SutLoroTaskState` over hand-set `id → task_state` maps — the two-cap SUT
/// `inv-task-state-storage-coherence` needs. The SQL projection's
/// `all_block_ids` is driven by the SQL `task_state` map (the invariant
/// iterates it), and the per-side maps can be set to agree (positive) or
/// diverge (catch).
pub fn task_state_maps(sql: Vec<(EntityUri, &str)>, loro: Vec<(EntityUri, &str)>) -> CapMap {
    let to_map = |v: Vec<(EntityUri, &str)>| {
        v.into_iter()
            .map(|(id, s)| (id, s.to_string()))
            .collect::<HashMap<_, _>>()
    };
    Config::new()
        .with(FixtureSqlProjection {
            content: HashMap::new(),
            task_state: to_map(sql),
        })
        .with(FixtureLoroTaskState {
            task_state: to_map(loro),
        })
        .build()
}

// ─── Reference task_state double ──────────────────────────────────────────

/// A hand-crafted [`RefTaskState`] reference — its `id → task_state` map is the
/// canonical task_state `inv-task-state-storage-coherence` anchors BOTH SUT
/// stores against (F4). An id absent from the map yields `None`.
#[derive(Default)]
pub struct FixtureRefTaskState {
    pub task_state: HashMap<EntityUri, String>,
}

impl holon_pbt_core::capabilities::RefTaskState for FixtureRefTaskState {
    fn task_state_of(&self, id: &EntityUri) -> Option<String> {
        self.task_state.get(id).cloned()
    }

    fn accepts_task_state(&self, id: &EntityUri, stored: Option<&str>) -> bool {
        self.task_state_of(id).as_deref() == stored
    }
}

impl CapProvider for FixtureRefTaskState {
    fn register(self: Arc<Self>, caps: &mut CapMap) {
        caps.insert(self as Arc<dyn holon_pbt_core::capabilities::RefTaskState>);
    }
}

/// Build a reference `CapMap` hosting `RefTaskState` over a hand-set
/// `id → task_state` map — the ref side `inv-task-state-storage-coherence`
/// now needs to select and to compare both SUT stores against.
pub fn ref_task_state(states: Vec<(EntityUri, &str)>) -> CapMap {
    Config::new()
        .with(FixtureRefTaskState {
            task_state: states
                .into_iter()
                .map(|(id, s)| (id, s.to_string()))
                .collect(),
        })
        .build()
}

// ─── ViewModel SUT double ─────────────────────────────────────────────────

/// A hand-crafted [`SutViewSelection`] + [`SutRenderer`] SUT — its
/// `headless_error_node_count` can be set to a non-zero count, which a real
/// `HeadlessFrontendComponent` (rendering a valid tree) never produces. Same
/// caps, identical selection path, so the frontend invariants' catch tests run
/// with no real engine.
///
/// It carries `SutRenderer` because `inv-viewmodel-no-error-widgets` needs it
/// to reach per-block live trees; that half's teeth live at the body level
/// (`invariants::bodies::viewmodel_no_error_widgets::tests`), so here the
/// renderer is an honest EMPTY forest: a childless root, no per-block tree
/// resolves. Only `error_count` carries data.
pub struct FixtureViewModel {
    /// What `headless_error_node_count` reports: `None` = tree not ready
    /// (Skip), `Some(0)` = clean, `Some(n)` = `n` error widgets.
    pub error_count: Option<usize>,
}

#[async_trait::async_trait(?Send)]
impl SutViewSelection for FixtureViewModel {
    async fn headless_error_node_count(&self) -> Option<usize> {
        self.error_count
    }
    async fn drain_vm_emissions(&mut self) -> Vec<String> {
        Vec::new()
    }
    async fn current_view(&self) -> String {
        "all".to_string()
    }
}

#[async_trait::async_trait(?Send)]
impl SutRenderer for FixtureViewModel {
    async fn collection_row_ids(
        &self,
        _: &EntityUri,
    ) -> Option<std::collections::BTreeSet<EntityUri>> {
        None
    }
    async fn widget_tree_snapshot(&self) -> WidgetSnapshot {
        WidgetSnapshot {
            kind: "column".to_string(),
            entity_id: None,
            props: Default::default(),
            operations: Vec::new(),
            children: Vec::new(),
        }
    }
    async fn widget_tree_snapshot_fresh(&self) -> WidgetSnapshot {
        self.widget_tree_snapshot().await
    }
    async fn widget_tree_for(&self, _: &EntityUri) -> Option<WidgetSnapshot> {
        None
    }
    async fn render_tree_of(&self, _: &EntityUri) -> Option<String> {
        None
    }
    async fn root_data_row_ids(&self) -> std::collections::BTreeSet<EntityUri> {
        std::collections::BTreeSet::new()
    }
    async fn root_content_comparison(&self, _: &[String]) -> Option<(Vec<String>, Vec<String>)> {
        None
    }
    async fn root_render_ready(&self) -> bool {
        false
    }
    async fn root_render_kind(&self) -> Option<String> {
        None
    }
}

impl CapProvider for FixtureViewModel {
    fn register(self: Arc<Self>, caps: &mut CapMap) {
        caps.insert(self.clone() as Arc<dyn SutViewSelection>);
        caps.insert(self as Arc<dyn SutRenderer>);
    }
}

/// Build a SUT `CapMap` exposing `SutViewSelection` + `SutRenderer` with a
/// fixed root error count over an empty per-block forest.
pub fn viewmodel_map(error_count: Option<usize>) -> CapMap {
    Config::new().with(FixtureViewModel { error_count }).build()
}

/// A reference model with no block whose render it predicts.
pub struct FixtureNoRenderSources;

impl holon_pbt_core::capabilities::RefRenderSources for FixtureNoRenderSources {
    fn expected_block_renders(
        &self,
    ) -> std::collections::BTreeMap<EntityUri, holon_pbt_core::capabilities::ExpectedBlockRender>
    {
        std::collections::BTreeMap::new()
    }
}

impl CapProvider for FixtureNoRenderSources {
    fn register(self: Arc<Self>, caps: &mut CapMap) {
        caps.insert(self as Arc<dyn holon_pbt_core::capabilities::RefRenderSources>);
    }
}

/// Build a reference `CapMap` hosting `RefRenderSources` with nothing to
/// predict.
pub fn no_render_sources_ref() -> CapMap {
    Config::new().with(FixtureNoRenderSources).build()
}

/// A hand-crafted [`ComposedBudget`] SUT — returns a canned
/// [`SqlBudgetReport`], so the `inv-sql-budget` catch test can inject an
/// *enforced* violation without a real span collector / `MetricsSut` lifecycle
/// (the production [`ComposedSpanMetrics`] needs
/// `note_transition_start`/`freeze_for_check` driven by the harness, which the
/// teeth don't run). Same `ComposedBudget` cap, identical selection path.
///
/// [`ComposedBudget`]: crate::pbt::composed::span_metrics::ComposedBudget
/// [`ComposedSpanMetrics`]: crate::pbt::composed::span_metrics::ComposedSpanMetrics
#[cfg(feature = "otel-testing")]
#[derive(Default)]
pub struct FixtureBudget {
    pub enforce: bool,
    pub errors: Vec<String>,
    /// SQL statements the modelled window observed. A clean report over 0 of
    /// them is `Skipped`, not `Ok`, so a fixture that means "clean and
    /// exercised" must set this.
    pub observed_statements: usize,
}

#[cfg(feature = "otel-testing")]
impl crate::pbt::composed::span_metrics::ComposedBudget for FixtureBudget {
    fn budget_report(&self) -> crate::pbt::invariants::bodies::sql_budget::SqlBudgetReport {
        crate::pbt::invariants::bodies::sql_budget::SqlBudgetReport {
            enforce: self.enforce,
            errors: self.errors.clone(),
            observed_statements: self.observed_statements,
        }
    }

    fn window_started_swept(&self) -> bool {
        true
    }
}

#[cfg(feature = "otel-testing")]
impl CapProvider for FixtureBudget {
    fn register(self: Arc<Self>, caps: &mut CapMap) {
        caps.insert(self as Arc<dyn crate::pbt::composed::span_metrics::ComposedBudget>);
    }
}

/// Build a SUT `CapMap` exposing only `ComposedBudget` over a canned report.
#[cfg(feature = "otel-testing")]
pub fn budget_map(b: FixtureBudget) -> CapMap {
    Config::new().with(b).build()
}

/// A hand-crafted [`ComposedTrend`] SUT over a PLANTED counter series, so the
/// `inv-complexity-class-trend` teeth can inject an accumulating transition
/// without driving a whole growing sequence through a real backend.
///
/// The series is fed through the production [`TrendAccumulator`] — the fit
/// under test is the real one, only its input is synthetic.
///
/// [`ComposedTrend`]: crate::pbt::composed::complexity_trend::ComposedTrend
/// [`TrendAccumulator`]: crate::pbt::complexity_trend::TrendAccumulator
pub struct FixtureTrend {
    pub kind: String,
    pub class: crate::pbt::complexity_trend::ComplexityClass,
    pub reads: Vec<usize>,
    /// Arms the gate for this fixture — the teeth's stand-in for
    /// `HOLON_TREND_BUDGET`, with no process environment to race a sibling
    /// test.
    pub enforce: bool,
}

impl crate::pbt::composed::complexity_trend::ComposedTrend for FixtureTrend {
    fn trend_report(&self) -> crate::pbt::complexity_trend::TrendReport {
        let mut acc = crate::pbt::complexity_trend::TrendAccumulator::new();
        for (i, reads) in self.reads.iter().enumerate() {
            acc.record(self.kind.clone(), self.class, *reads, 2, i + 1);
        }
        let mut report = acc.report();
        report.enforce = self.enforce;
        report
    }
}

impl CapProvider for FixtureTrend {
    fn register(self: Arc<Self>, caps: &mut CapMap) {
        caps.insert(self as Arc<dyn crate::pbt::composed::complexity_trend::ComposedTrend>);
    }
}

/// Build a SUT `CapMap` exposing only `ComposedTrend` over a planted series.
pub fn trend_map(t: FixtureTrend) -> CapMap {
    Config::new().with(t).build()
}

/// A hand-crafted [`SettleLatency`] SUT — a canned per-transition settle
/// duration, so the `inv-settle-budget` teeth can inject the vault-scale
/// latency regime without booting a 25k-block vault.
///
/// [`SettleLatency`]: crate::pbt::composed::settle_latency::SettleLatency
pub struct FixtureSettleLatency {
    pub elapsed: Option<std::time::Duration>,
}

impl crate::pbt::composed::settle_latency::SettleLatency for FixtureSettleLatency {
    fn last_settle(&self) -> Option<crate::pbt::invariants::bodies::settle_budget::SettleSample> {
        self.elapsed.map(
            |elapsed| crate::pbt::invariants::bodies::settle_budget::SettleSample {
                action: "NavigateFocus".to_string(),
                elapsed,
                class: crate::pbt::invariants::bodies::settle_budget::SettleClass::Op(
                    holon::api::operation_dispatcher::OpClass::Interaction,
                ),
            },
        )
    }
}

impl CapProvider for FixtureSettleLatency {
    fn register(self: Arc<Self>, caps: &mut CapMap) {
        caps.insert(self as Arc<dyn crate::pbt::composed::settle_latency::SettleLatency>);
    }
}

/// Build a SUT `CapMap` exposing only `SettleLatency` over a canned duration.
pub fn settle_map(elapsed: Option<std::time::Duration>) -> CapMap {
    Config::new().with(FixtureSettleLatency { elapsed }).build()
}
