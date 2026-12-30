//! The trailing "open this nested page" chevron must survive a structural
//! rebuild (Martin dogfooding, 2026-08-08 — BugFunnel finding #5).
//!
//! A profile-driven `embedded_page` row (`hover_reveal_toggle: true`) is
//! re-synthesized on every recursive resolve, so its `expanded` `Mutable` is
//! reborn each rebuild and the ONLY thing that can carry the user's click
//! forward is the seed the builder reads:
//! `BuilderServices::block_expanded_view`. The production GPUI chevron handler
//! must therefore write THAT store — the store the widget reads — or the click
//! is discarded on the next frame and the page can never be opened.
//!
//! Both halves of the gesture are asserted, and the second is the one that was
//! red: the click flips the live VM (control), and a rebuilt VM comes back
//! OPEN (the defect).
//!
//! Run: `cargo test -p holon-gpui --test main nested_page_chevron_gate::`

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use gpui::TestAppContext;
use gpui::px;
use gpui::size;
use holon_api::Value;
use holon_api::render_types::RenderExpr;
use holon_api::widget_spec::DataRow;
use holon_frontend::RenderContext as FrontendRenderContext;
use holon_frontend::expand_toggle_id_for;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::StubBuilderServices;
use holon_frontend::reactive_view_model::ReactiveViewModel;
use holon_gpui::geometry::BoundsRegistry;
use support::ReactiveFixtureView;

use crate::pbt_harness::settle::HANG_DEADLINE;
use crate::pbt_harness::settle::pause_async;
use crate::support;

const GLYPH_COLLAPSED: &str = "\u{25B6}";
const GLYPH_EXPANDED: &str = "\u{25BC}";

const TARGET: &str = "nested-page";

/// The `embedded_page` render rule, verbatim in shape: a trailing
/// hover-revealed chevron over a lazily-materialised subtree.
const EMBEDDED_PAGE: &str = r#"expand_toggle(#{
    hover_reveal_toggle: true,
    header: text(col("content")),
    content: text("NESTED SUBTREE")
})"#;

/// `StubBuilderServices` plus the ONE capability under test: the view-local
/// expansion store, with `UiState`'s scheme-normalising key semantics. Shared
/// through `clone_arc` so the lazy content thunk sees the same store.
struct ExpandStoreServices {
    inner: StubBuilderServices,
    /// Own interpreter handle: `interpret` must pass THIS services impl down as
    /// `ba.services`, or the builders would read the inner stub's (empty)
    /// store.
    interpreter: Arc<holon_frontend::render_interpreter::RenderInterpreter<ReactiveViewModel>>,
    store: Arc<Mutex<HashMap<String, bool>>>,
    /// When true, `try_runtime_handle` hands out a real handle so the builder's
    /// live-follow subscription actually SPAWNS. The windowed tests leave it
    /// false (they exercise the click path and want no background writer);
    /// the live-follow tests set it, because a subscription that never runs is
    /// a line with no coverage.
    live_follow: bool,
    /// A per-fixture current-thread runtime whose handle backs every spawn
    /// (collection driver, live-follow subscription). `Some` only in the
    /// windowed (`#[gpui::test]`) constructor: the shared `StubBuilderServices`
    /// runtime is multi-thread, so a spawned driver runs on a `stub-builder-
    /// services` worker whose activity gpui's `TestScheduler` detects mid
    /// `run_until_parked` and panics "Your test is not deterministic". A
    /// current-thread runtime keeps that work on the test thread, and `pump`
    /// drives it deterministically between the click and the paint read. The
    /// `#[tokio::test]` paths keep `None` — they need the ambient multi-thread
    /// runtime `settle().await` drives.
    windowed_rt: Option<Arc<tokio::runtime::Runtime>>,
}

impl ExpandStoreServices {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: StubBuilderServices::new(),
            interpreter: Arc::new(holon_frontend::shadow_builders::build_shadow_interpreter()),
            store: Arc::new(Mutex::new(HashMap::new())),
            live_follow: false,
            windowed_rt: None,
        })
    }

    /// Same store, but the live-follow subscription runs. For `#[tokio::test]`
    /// paths that `settle().await` under the ambient multi-thread runtime.
    fn live() -> Arc<Self> {
        Arc::new(Self {
            inner: StubBuilderServices::new(),
            interpreter: Arc::new(holon_frontend::shadow_builders::build_shadow_interpreter()),
            store: Arc::new(Mutex::new(HashMap::new())),
            live_follow: true,
            windowed_rt: None,
        })
    }

    /// Live-follow, but every spawn lands on a fixture-owned current-thread
    /// runtime the test drives with `pump` — so the collection driver runs on
    /// the test thread, never on a `stub-builder-services` worker gpui's
    /// `TestScheduler` would flag mid `run_until_parked`. Use in the windowed
    /// (`#[gpui::test]`) tests.
    fn live_windowed() -> Arc<Self> {
        Arc::new(Self {
            inner: StubBuilderServices::new(),
            interpreter: Arc::new(holon_frontend::shadow_builders::build_shadow_interpreter()),
            store: Arc::new(Mutex::new(HashMap::new())),
            live_follow: true,
            windowed_rt: Some(Arc::new(
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("fixture current-thread runtime"),
            )),
        })
    }

    /// The handle every spawn (driver, live-follow subscription) uses. The
    /// windowed runtime when present; otherwise the shared multi-thread stub.
    fn spawn_handle(&self) -> tokio::runtime::Handle {
        match &self.windowed_rt {
            Some(rt) => rt.handle().clone(),
            None => self.inner.runtime_handle(),
        }
    }

    /// Drive the windowed runtime on the calling (test) thread so the spawned
    /// collection driver reaches its initial population before the paint read.
    /// A no-op without a windowed runtime. Runs entirely before the next
    /// `run_until_parked`, so gpui never observes off-thread activity.
    fn pump(&self) {
        if let Some(rt) = &self.windowed_rt {
            rt.block_on(async {
                for _ in 0..512 {
                    tokio::task::yield_now().await;
                }
            });
        }
    }

    fn stored(&self) -> HashMap<String, bool> {
        self.store.lock().unwrap().clone()
    }
}

fn bare(target_id: &str) -> &str {
    target_id.strip_prefix("block:").unwrap_or(target_id)
}

impl BuilderServices for ExpandStoreServices {
    /// No vault backs these services, so no document is read-only.
    fn write_tier_admits(&self, _: &holon_api::EntityUri) -> bool {
        true
    }

    /// ExpandStoreServices is a test double with no backend to await: it
    /// dispatches and reports that nothing was proven, rather than
    /// inheriting a claim it cannot make.
    fn dispatch_intent_awaitable(
        &self,
        intent: holon_frontend::operations::OperationIntent,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = anyhow::Result<holon_core::Delivery>> + Send + 'static,
        >,
    > {
        self.dispatch_intent(intent);
        Box::pin(std::future::ready(Ok(holon_core::Delivery::Unproven {
            detail: "ExpandStoreServices: test double, no delivery to prove".to_string(),
        })))
    }

    fn interpret(&self, expr: &RenderExpr, ctx: &FrontendRenderContext) -> ReactiveViewModel {
        self.interpreter.interpret(expr, ctx, self)
    }
    fn value_fn_lookup<'a>(
        &'a self,
        ctx: &'a FrontendRenderContext,
    ) -> Box<dyn holon_api::render_eval::ValueFnLookup + 'a> {
        self.interpreter.value_fn_lookup(self, ctx)
    }
    fn clone_arc(&self) -> Arc<dyn BuilderServices> {
        Arc::new(Self {
            inner: StubBuilderServices::new(),
            interpreter: self.interpreter.clone(),
            store: self.store.clone(),
            live_follow: self.live_follow,
            windowed_rt: self.windowed_rt.clone(),
        })
    }
    fn get_block_data(
        &self,
        id: &holon_api::EntityUri,
    ) -> (RenderExpr, Vec<Arc<holon_api::widget_spec::DataRow>>) {
        self.inner.get_block_data(id)
    }
    fn link_classifier(&self) -> &holon_api::link_parser::LinkTargetClassifier {
        self.inner.link_classifier()
    }
    /// A `from descendants` live_query resolves its context path through the
    /// engine before it watches; without one it paints a degraded banner.
    fn query_engine(&self) -> Option<Arc<dyn holon_api::QueryEngine>> {
        Some(Arc::new(support::DeclaresNothingQueryEngine::open()))
    }
    fn resolve_profile(
        &self,
        row: &holon_api::widget_spec::DataRow,
    ) -> Option<holon_api::RowProfile> {
        self.inner.resolve_profile(row)
    }
    fn entity_operations(
        &self,
        entity_name: &str,
    ) -> Vec<holon_api::render_types::OperationDescriptor> {
        self.inner.entity_operations(entity_name)
    }
    /// Ok + an immediately-closed stream: `shared_live_query_build` only checks
    /// Ok-vs-Err before dropping it, so this is what lets a `live_query(...)`
    /// build a real node instead of an error node.
    fn watch_query(
        &self,
        _: &str,
        _: holon_api::QueryLanguage,
        _: Option<holon_frontend::QueryContext>,
    ) -> anyhow::Result<holon_api::EnrichedChangeStream> {
        let (_tx, rx) = tokio::sync::mpsc::channel(1);
        Ok(tokio_stream::wrappers::ReceiverStream::new(rx))
    }

    /// Production-shaped: a DRIVER-BACKED collection whose `items` start EMPTY
    /// and are filled by the driver `start_reactive_views` spawns. Mirrors
    /// `ReactiveEngine::watch_query_live`, which starts the tree it returns.
    fn watch_query_live(
        &self,
        _: String,
        _: holon_api::QueryLanguage,
        item_template: RenderExpr,
        _: Option<holon_frontend::reactive::WatchContext>,
        services: Arc<dyn BuilderServices>,
    ) -> (holon_api::EntityUri, holon_frontend::LiveBlock) {
        let provider: Arc<dyn holon_api::ReactiveRowProvider> = Arc::new(ChildRowProvider::new());
        let view = holon_frontend::reactive_view::ReactiveView::new_collection(
            holon_frontend::reactive_view::CollectionConfig {
                layout: holon_frontend::reactive_view_model::CollectionVariant::list(0.0),
                item_template,
                sort_key: None,
                virtual_child: None,
                rules: Vec::new(),
                // The embedded page this `from descendants` collection renders
                // inside — what production derives from the `QueryContext`'s
                // `current_block_id`. No CHILD_ROWS id equals it, so no row is
                // a context root.
                context_root_id: Some(format!("block:{TARGET}")),
            },
            provider,
            None,
            None,
        );
        let tree = ReactiveViewModel {
            collection: Some(Arc::new(view)),
            ..ReactiveViewModel::from_widget("list", HashMap::new())
        };
        holon_frontend::reactive_view::start_reactive_views(&tree, &services, &self.spawn_handle());
        let live_block = holon_frontend::LiveBlock {
            tree,
            structural_changes: Box::pin(futures::stream::pending()),
            watch_guard: None,
            first_delivery: None,
        };
        // ALLOW(entity_uri_from_raw): synthetic canned-watcher key
        (
            holon_api::EntityUri::from_raw("query:nested-page-descendants"),
            live_block,
        )
    }
    fn widget_state(&self, id: &str) -> holon_frontend::WidgetState {
        self.inner.widget_state(id)
    }
    fn set_widget_open(&self, id: &str, open: bool) {
        self.inner.set_widget_open(id, open)
    }
    fn dispatch_intent(&self, intent: holon_frontend::operations::OperationIntent) {
        self.inner.dispatch_intent(intent)
    }
    fn present_op(
        &self,
        op: holon_api::render_types::OperationDescriptor,
        ctx_params: HashMap<String, Value>,
    ) {
        self.inner.present_op(op, ctx_params)
    }
    fn runtime_handle(&self) -> tokio::runtime::Handle {
        self.spawn_handle()
    }
    fn try_runtime_handle(&self) -> Option<tokio::runtime::Handle> {
        self.live_follow.then(|| self.spawn_handle())
    }
    fn search_link_candidates(
        &self,
        q: &str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = anyhow::Result<Vec<holon_api::LinkCandidate>>>
                + Send
                + 'static,
        >,
    > {
        self.inner.search_link_candidates(q)
    }
    fn block_expanded_view(&self, target_id: &str) -> Option<bool> {
        self.store.lock().unwrap().get(bare(target_id)).copied()
    }
    fn set_block_expanded_view(&self, target_id: &str, expanded: bool) {
        self.store
            .lock()
            .unwrap()
            .insert(bare(target_id).to_string(), expanded);
    }
}

/// A fresh structural build of the embedded-page row — exactly what a
/// recursive resolve produces on every snapshot.
fn build(services: &Arc<ExpandStoreServices>) -> Arc<ReactiveViewModel> {
    holon_frontend::shadow_builders::register_render_dsl_widget_names();
    let expr =
        holon_api::render_dsl::parse_render_dsl(EMBEDDED_PAGE).expect("embedded_page DSL parses");
    let mut row = DataRow::new();
    row.insert("id".into(), Value::String(format!("block:{TARGET}")));
    row.insert("content".into(), Value::String("A Nested Page".into()));
    let ctx = FrontendRenderContext::for_row(Arc::new(row));
    Arc::new(services.interpret(&expr, &ctx))
}

struct Painted {
    glyph: String,
    center: gpui::Point<gpui::Pixels>,
}

/// Render `vm` in a real window, click the trailing chevron, and report what
/// the chevron painted BEFORE the click.
fn click_chevron(
    cx: &mut TestAppContext,
    vm: Arc<ReactiveViewModel>,
    services: Arc<dyn BuilderServices>,
) -> Painted {
    let bounds = BoundsRegistry::new();
    let (_view, vcx) = cx.add_window_view({
        let bounds = bounds.clone();
        move |_, _| {
            ReactiveFixtureView::with_services_and_bounds(
                vm,
                services,
                size(px(800.0), px(600.0)),
                bounds,
            )
        }
    });
    vcx.run_until_parked();
    bounds.flush();

    let el_id = expand_toggle_id_for(TARGET);
    let info = bounds
        .all_elements()
        .into_iter()
        .find(|(id, _)| *id == el_id)
        .map(|(_, i)| i)
        .unwrap_or_else(|| panic!("no chevron registered under {el_id}"));
    let glyph = info
        .displayed_text
        .as_deref()
        .unwrap_or_else(|| {
            panic!("the chevron must record the glyph it paints; open-vs-closed is unreadable")
        })
        .to_string();
    let center = gpui::point(
        px(info.x + info.width / 2.0),
        px(info.y + info.height / 2.0),
    );

    vcx.simulate_mouse_move(center, None, Default::default());
    vcx.simulate_click(center, Default::default());
    vcx.run_until_parked();

    Painted { glyph, center }
}

/// The painted glyph of a freshly-rendered VM.
fn painted_glyph(
    cx: &mut TestAppContext,
    vm: Arc<ReactiveViewModel>,
    services: Arc<dyn BuilderServices>,
) -> String {
    let bounds = BoundsRegistry::new();
    let (_view, vcx) = cx.add_window_view({
        let bounds = bounds.clone();
        move |_, _| {
            ReactiveFixtureView::with_services_and_bounds(
                vm,
                services,
                size(px(800.0), px(600.0)),
                bounds,
            )
        }
    });
    vcx.run_until_parked();
    bounds.flush();
    let el_id = expand_toggle_id_for(TARGET);
    bounds
        .all_elements()
        .into_iter()
        .find(|(id, _)| *id == el_id)
        .and_then(|(_, i)| i.displayed_text.as_deref().map(str::to_string))
        .unwrap_or_else(|| panic!("no chevron glyph registered under {el_id}"))
}

/// CONTROL: the click reaches the production handler and flips the live row.
/// Green before and after the fix — it is what proves the red below is about
/// the store, not about a missed hit-test.
#[gpui::test]
fn chevron_click_opens_the_live_row(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let services = ExpandStoreServices::new();
    let vm = build(&services);
    let before = click_chevron(cx, vm.clone(), services.clone());
    assert_eq!(
        before.glyph, GLYPH_COLLAPSED,
        "a nested page starts collapsed; clicked at {:?}",
        before.center
    );
    assert!(
        vm.expanded.as_ref().expect("expand_toggle gate").get(),
        "the chevron click must open the row it was clicked on"
    );
}

/// THE DEFECT: the page must still be open after the structural rebuild that
/// a recursive resolve performs on the very next snapshot. Red while the
/// handler writes only `set_field(collapsed)` and the gate seeds from
/// `block_expanded_view`.
#[gpui::test]
fn chevron_click_survives_the_structural_rebuild(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let services = ExpandStoreServices::new();
    click_chevron(cx, build(&services), services.clone());

    let rebuilt = build(&services);
    assert!(
        rebuilt.expanded.as_ref().expect("expand_toggle gate").get(),
        "the rebuilt row re-seeded CLOSED: the gate reads a store the production chevron handler \
         never writes, so every resolve discards the click"
    );
    assert!(
        rebuilt
            .lazy_slot
            .as_ref()
            .expect("expand_toggle carries a lazy content slot")
            .materialize_if_gated()
            .is_some(),
        "an open nested page must materialise its subtree"
    );
    assert_eq!(
        painted_glyph(cx, rebuilt, services),
        GLYPH_EXPANDED,
        "the rebuilt row must paint the open chevron"
    );
}

// ── The live-follow subscription: which `collapsed` edges are DURABLE ────
//
// The nested-page gate and the outline fold are two different affordances over
// one row. `collapsed` belongs to the LEADING `tree_item` chevron; the view
// store belongs to the TRAILING nested-page chevron. The subscription that
// follows external `collapsed` changes may therefore only propagate the FOLD
// direction: a remote fold closes what it hides, but a remote UNFOLD of the
// outline row must not open — and eagerly materialise — a nested page nobody
// clicked.

/// Build against a caller-owned row cell, so a test can drive an external
/// `collapsed` edge the way CDC does.
fn build_over(
    services: &Arc<ExpandStoreServices>,
    row: &futures_signals::signal::Mutable<Arc<DataRow>>,
) -> Arc<ReactiveViewModel> {
    holon_frontend::shadow_builders::register_render_dsl_widget_names();
    let expr =
        holon_api::render_dsl::parse_render_dsl(EMBEDDED_PAGE).expect("embedded_page DSL parses");
    let ctx = FrontendRenderContext::for_row_mutable(row.read_only());
    Arc::new(services.interpret(&expr, &ctx))
}

fn row_with(collapsed: bool) -> Arc<DataRow> {
    let mut row = DataRow::new();
    row.insert("id".into(), Value::String(format!("block:{TARGET}")));
    row.insert("content".into(), Value::String("A Nested Page".into()));
    row.insert("collapsed".into(), Value::Integer(i64::from(collapsed)));
    Arc::new(row)
}

/// Let the spawned subscription observe the edge.
async fn settle() {
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    pause_async(HANG_DEADLINE.at_most(std::time::Duration::from_millis(50))).await;
}

/// THE REGRESSION the round-1 fix introduced: unfolding the OUTLINE row (the
/// leading `tree_item` chevron, which owns `collapsed`) must not open the
/// TRAILING nested-page gate. A durable unfold write turns every outline
/// unfold into a persistent eager subtree load — the exact "auto-expand every
/// nested page" class that ruled out seeding the gate from `collapsed`.
#[tokio::test]
async fn an_external_unfold_leaves_the_nested_page_closed() {
    let services = ExpandStoreServices::live();
    let row = futures_signals::signal::Mutable::new(row_with(true));
    let vm = build_over(&services, &row);
    assert!(
        !vm.expanded.as_ref().expect("gate").get(),
        "a folded row starts with its nested page closed"
    );

    // External unfold of the OUTLINE row: collapsed 1 -> 0.
    row.set(row_with(false));
    settle().await;

    assert_eq!(
        services.stored(),
        HashMap::new(),
        "unfolding the outline row must write NOTHING to the nested-page view \
         store — that store is the trailing chevron's, and a durable entry here \
         opens a page the user never clicked"
    );

    let rebuilt = build_over(&services, &row);
    assert!(
        !rebuilt.expanded.as_ref().expect("gate").get(),
        "the rebuilt row must still be closed after an external unfold"
    );
    assert!(
        rebuilt
            .lazy_slot
            .as_ref()
            .expect("lazy slot")
            .materialize_if_gated()
            .is_none(),
        "an unclicked nested page must not materialise its subtree"
    );
}

/// The direction that IS durable: a remote fold closes the nested page, and the
/// close survives the rebuild. Without this the fold half would be unasserted
/// and a directional guard could silently drop it.
#[tokio::test]
async fn an_external_fold_closes_the_nested_page_across_a_rebuild() {
    let services = ExpandStoreServices::live();
    let row = futures_signals::signal::Mutable::new(row_with(false));
    // The user opened it — exactly what the production chevron handler records.
    services.set_block_expanded_view(TARGET, true);
    let vm = build_over(&services, &row);
    assert!(
        vm.expanded.as_ref().expect("gate").get(),
        "the clicked page starts open"
    );

    // External fold: collapsed 0 -> 1.
    row.set(row_with(true));
    settle().await;

    assert_eq!(
        services.stored().get(TARGET),
        Some(&false),
        "a remote fold must close the nested page durably, or the rebuild would \
         re-open it from the stale click"
    );
    let rebuilt = build_over(&services, &row);
    assert!(
        !rebuilt.expanded.as_ref().expect("gate").get(),
        "the rebuilt row must be closed after an external fold"
    );
}

// ── F1: an opened nested page must PAINT its children ───────────────────
//
// Dogfood 2026-08-08 finding F1: the chevron flips, `describe_ui` replaces the
// UNEVALUATED node with a `live_query` node, and the window paints NOTHING.
// Gate state and materialisation flags — what the tests above assert —
// evidently do not imply painted child rows. This block asserts the painted
// result.
//
// Faithfulness is the whole point here, so the fixture uses the REAL
// `embedded_page` content shape (a `live_query`, not a static `text`) and a
// DRIVER-BACKED collection: rows live behind a `ReactiveRowProvider` and appear
// only once the view's driver runs, exactly as production's streaming
// `watch_query_live` delivers them. The shared windowed harness
// (`support::TestServices::watch_query_live`) instead hands back a
// `new_static_with_layout` collection whose rows are ALREADY populated and
// whose `start()` is a documented no-op — a fixture that paints without any
// driver and therefore cannot see this bug at all.

const EMBEDDED_PAGE_LIVE: &str = r#"expand_toggle(#{
    hover_reveal_toggle: true,
    header: text(col("content")),
    content: live_query(#{
        prql: "from descendants",
        item_template: tree(#{parent_id: col("parent_id"), sortkey: col("sort_key"), item_template: text(col("content"))})
    })
})"#;

/// The nested page's two real children, as the dogfood vault had them.
const CHILD_ROWS: &[(&str, &str)] = &[
    ("block:child-buy-milk", "buy milk"),
    ("block:child-see-journals", "see Journals now"),
];

/// Rows behind a driver, like production's streaming rowset — NOT pre-populated
/// into the view's `items`.
struct ChildRowProvider {
    rows: Vec<Arc<DataRow>>,
}

impl ChildRowProvider {
    fn new() -> Self {
        let rows = CHILD_ROWS
            .iter()
            .map(|(id, content)| {
                let mut row = DataRow::new();
                row.insert("id".into(), Value::String((*id).into()));
                row.insert("content".into(), Value::String((*content).into()));
                row.insert("parent_id".into(), Value::String(format!("block:{TARGET}")));
                row.insert("sort_key".into(), Value::String("a0".into()));
                Arc::new(row)
            })
            .collect();
        Self { rows }
    }
}

impl holon_api::ReactiveRowProvider for ChildRowProvider {
    fn rows_snapshot(&self) -> Vec<Arc<DataRow>> {
        self.rows.clone()
    }

    fn rows_signal_vec(
        &self,
    ) -> std::pin::Pin<Box<dyn futures_signals::signal_vec::SignalVec<Item = Arc<DataRow>> + Send>>
    {
        let v = futures_signals::signal_vec::MutableVec::new_with_values(self.rows.clone());
        Box::pin(v.signal_vec_cloned())
    }

    fn keyed_rows_signal_vec(
        &self,
    ) -> std::pin::Pin<
        Box<
            dyn futures_signals::signal_vec::SignalVec<Item = (holon_api::RowKey, Arc<DataRow>)>
                + Send,
        >,
    > {
        let keyed: Vec<(holon_api::RowKey, Arc<DataRow>)> = self
            .rows
            .iter()
            .map(|r| {
                let id = r
                    .get("id")
                    .and_then(|v| v.as_string())
                    .expect("provider row carries an id");
                // ALLOW(entity_uri_from_raw): synthetic fixture row id
                (
                    (
                        holon_api::EntityUri::from_raw(id),
                        holon_api::Occurrence::Canonical,
                    ),
                    r.clone(),
                )
            })
            .collect();
        let v = futures_signals::signal_vec::MutableVec::new_with_values(keyed);
        Box::pin(v.signal_vec_cloned())
    }

    fn cache_identity(&self) -> u64 {
        0xF1_C0_DE
    }
}

/// Every `text` node the window actually painted, by displayed text.
fn painted_texts(bounds: &BoundsRegistry) -> Vec<String> {
    bounds
        .all_elements()
        .into_iter()
        .filter_map(|(_, i)| i.displayed_text.as_deref().map(str::to_string))
        .collect()
}

/// THE DOGFOOD SYMPTOM AS A TEST: click the trailing chevron, then assert the
/// nested page's children are on screen. Gate + materialisation flags are
/// asserted first so a failure here cannot be confused with "the toggle did not
/// flip" — if those pass and this fails, the gate opened onto nothing, which is
/// exactly what Martin saw.
#[gpui::test]
fn an_opened_nested_page_paints_its_children(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let services = ExpandStoreServices::live_windowed();

    holon_frontend::shadow_builders::register_render_dsl_widget_names();
    let expr = holon_api::render_dsl::parse_render_dsl(EMBEDDED_PAGE_LIVE)
        .expect("embedded_page live DSL parses");
    let ctx = FrontendRenderContext::for_row(row_with(false));
    let vm = Arc::new(services.interpret(&expr, &ctx));

    let bounds = BoundsRegistry::new();
    let (_view, vcx) = cx.add_window_view({
        let bounds = bounds.clone();
        let vm = vm.clone();
        let services = services.clone() as Arc<dyn BuilderServices>;
        move |_, _| {
            ReactiveFixtureView::with_services_and_bounds(
                vm,
                services,
                size(px(800.0), px(600.0)),
                bounds,
            )
        }
    });
    vcx.run_until_parked();
    bounds.flush();

    let el_id = expand_toggle_id_for(TARGET);
    let info = bounds
        .all_elements()
        .into_iter()
        .find(|(id, _)| *id == el_id)
        .map(|(_, i)| i)
        .unwrap_or_else(|| panic!("no chevron registered under {el_id}"));
    let center = gpui::point(
        px(info.x + info.width / 2.0),
        px(info.y + info.height / 2.0),
    );

    vcx.simulate_mouse_move(center, None, Default::default());
    vcx.simulate_click(center, Default::default());
    vcx.run_until_parked();
    // The click materialised the live_query content and spawned its collection
    // driver onto the fixture runtime; drive that runtime on THIS thread so the
    // driver populates `items` before the paint read below, then re-render so
    // gpui observes the populated collection.
    services.pump();
    vcx.run_until_parked();
    bounds.flush();

    // Preconditions: the affordance really opened. These are the assertions the
    // round-1 tests made, and they are NOT the property under test.
    assert!(
        vm.expanded.as_ref().expect("gate").get(),
        "precondition: the chevron click must open the gate"
    );
    assert!(
        vm.lazy_slot
            .as_ref()
            .expect("lazy slot")
            .materialize_if_gated()
            .is_some(),
        "precondition: the open gate must materialise the live_query content"
    );

    // THE PROPERTY: the page's children are on screen.
    let painted = painted_texts(&bounds);
    for (_, content) in CHILD_ROWS {
        assert!(
            painted.iter().any(|t| t.contains(content)),
            "an opened nested page must PAINT its children: {content:?} is not among the \
             painted text of the window. The gate is open and the content materialised, so \
             the row opened onto nothing.\npainted = {painted:#?}"
        );
    }
}

// ── PROBE: the REAL shipped `embedded_page` profile ──────────────────────
//
// Every fixture above hand-writes its DSL. This probe loads the SHIPPED
// `embedded_page` render string out of
// `assets/default/types/block_profile.yaml` and reports what the materialised
// content node actually IS at render time — the routing in
// `render/builders/expand_toggle.rs` keys on `widget_name() ==
// Some("live_query")`, so a wrapped node would silently take the `Panel`-shell
// branch and collapse to 0px.

/// The `render:` string of one `variants:` entry, extracted from the shipped
/// yaml. No yaml crate is available to this test target, so this is a
/// deterministic indent-driven extraction of the folded block, guarded by the
/// caller's content assertions.
fn shipped_render_expr(variant: &str) -> String {
    let path = std::path::PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR at run time"),
    )
    .join("../../assets/default/types/block_profile.yaml");
    let yaml = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("shipped profile yaml at {}: {e}", path.display()));

    let mut lines = yaml.lines();
    lines
        .by_ref()
        .find(|l| l.trim() == format!("- name: {variant}"))
        .unwrap_or_else(|| panic!("variant {variant} in {}", path.display()));

    let render_line = lines
        .by_ref()
        .take_while(|l| !l.trim().starts_with("- name:"))
        .find(|l| l.trim_start().starts_with("render:"))
        .unwrap_or_else(|| panic!("a render: key inside variant {variant}"));
    assert_eq!(
        render_line.trim(),
        "render: >-",
        "this extractor only understands the folded-block form"
    );

    let body_indent = render_line.len() - render_line.trim_start().len() + 2;
    let body: Vec<&str> = lines
        .take_while(|l| l.trim().is_empty() || l.len() - l.trim_start().len() >= body_indent)
        .collect();
    body.iter()
        .map(|l| l.get(body_indent..).unwrap_or("").to_string())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// One-level structural readout of a node, for the probe log.
fn describe_node(label: &str, node: &ReactiveViewModel) {
    let props: Vec<String> = node.props.lock_ref().keys().cloned().collect();
    eprintln!(
        "[probe] {label}: widget_name = {:?}, collection = {}, slot = {}, lazy_slot = {}, \
         children = {}, props = {props:?}",
        node.widget_name(),
        node.collection.is_some(),
        node.slot.is_some(),
        node.lazy_slot.is_some(),
        node.children.len(),
    );
}

/// Render the given DSL in a real window, click the trailing chevron, and log
/// the materialised content node plus the full painted set.
fn probe_variant(cx: &mut TestAppContext, label: &str, dsl: &str) {
    eprintln!("\n[probe] ===== variant {label} =====");
    eprintln!("[probe] dsl =\n{dsl}");

    let services = ExpandStoreServices::live_windowed();
    holon_frontend::shadow_builders::register_render_dsl_widget_names();
    let expr = holon_api::render_dsl::parse_render_dsl(dsl)
        .unwrap_or_else(|e| panic!("shipped embedded_page DSL parses ({label}): {e}"));
    let ctx = FrontendRenderContext::for_row(row_with(false));
    let vm = Arc::new(services.interpret(&expr, &ctx));

    let bounds = BoundsRegistry::new();
    let (_view, vcx) = cx.add_window_view({
        let bounds = bounds.clone();
        let vm = vm.clone();
        let services = services.clone() as Arc<dyn BuilderServices>;
        move |_, _| {
            ReactiveFixtureView::with_services_and_bounds(
                vm,
                services,
                size(px(800.0), px(600.0)),
                bounds,
            )
        }
    });
    vcx.run_until_parked();
    bounds.flush();

    let el_id = expand_toggle_id_for(TARGET);
    let info = bounds
        .all_elements()
        .into_iter()
        .find(|(id, _)| *id == el_id)
        .map(|(_, i)| i)
        .unwrap_or_else(|| panic!("no chevron registered under {el_id} ({label})"));
    let center = gpui::point(
        px(info.x + info.width / 2.0),
        px(info.y + info.height / 2.0),
    );

    vcx.simulate_mouse_move(center, None, Default::default());
    vcx.simulate_click(center, Default::default());
    vcx.run_until_parked();
    // Drive the spawned collection driver on the test thread before the
    // readout, then re-render — see
    // `an_opened_nested_page_paints_its_children`.
    services.pump();
    vcx.run_until_parked();
    bounds.flush();

    assert!(
        vm.expanded.as_ref().expect("gate").get(),
        "the chevron click must open the gate ({label}) — otherwise the readout below is \
         about a missed hit-test, not about content shape"
    );

    match vm
        .lazy_slot
        .as_ref()
        .expect("lazy slot")
        .materialize_if_gated()
    {
        None => eprintln!("[probe] materialized widget_name = <NOT MATERIALIZED>"),
        Some(node) => {
            eprintln!(
                "[probe] materialized widget_name = {:?}",
                node.widget_name()
            );
            describe_node("materialized", &node);
            for (i, child) in node.children.iter().enumerate() {
                describe_node(&format!("materialized.child[{i}]"), child);
            }
        }
    }

    eprintln!("[probe] painted set ({label}):");
    for (id, i) in bounds.all_elements() {
        eprintln!(
            "[probe]   ({id:?}, {:?}, {:?}, x={}, y={}, w={}, h={})",
            i.widget_type, i.displayed_text, i.x, i.y, i.width, i.height
        );
    }
}

/// PROBE ONLY — it must PASS while printing, so the readout is obtained
/// regardless of what the shapes turn out to be.
#[gpui::test]
fn real_profile_embedded_page_probe(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);

    let real = shipped_render_expr("embedded_page");
    assert!(
        real.contains("expand_toggle(") && real.contains("live_query("),
        "mis-extracted the shipped embedded_page render string: {real:?}"
    );

    probe_variant(cx, "real-yaml", &real);
    probe_variant(
        cx,
        "real-yaml-minus-render_entity",
        &real.replace("render_entity()", r#"text(col("content"))"#),
    );
}
