//! Windowed rung for the `input_box` compose widget.
//!
//! `input_box` is the chat compose box: an ephemeral draft buffer that fires a
//! declaratively wired PN operation on submit, passing the typed text as the
//! operation's `modified_param`. Every other actionable widget dispatches an
//! `OperationDescriptor` (ADR 0024), and so must this one — there is no side
//! channel for "send a message".
//!
//! What the rung drives, through a real GPUI window and the production
//! `builders::render` pipeline: click the box to focus it, type, press Enter,
//! and observe what reached `BuilderServices::dispatch_intent_awaitable`.
//!
//! The properties under test:
//!   1. submit fires the wired op with the draft text bound to `modified_param`
//!   2. a successful dispatch leaves the box empty
//!   3. a failed dispatch gives the text back — the user never loses typed text
//!   4. what is typed while a send is on its way stays what it is, whatever the
//!      answer (`typed_text_outlives_every_answer`)
//!
//! Run: cargo test -p holon-gpui --features pbt --test
//! main input_box_windowed:: -- --test-threads=1

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use gpui::EntityInputHandler;
use gpui::TestAppContext;
use gpui::VisualTestContext;
use gpui::prelude::*;
use gpui::px;
use gpui_component::WindowExt;
use holon_api::EntityUri;
use holon_api::QueryLanguage;
use holon_api::Value;
use holon_api::render_dsl::parse_render_dsl;
use holon_api::render_types::RenderExpr;
use holon_api::widget_spec::DataRow;
use holon_frontend::QueryContext;
use holon_frontend::RenderContext;
use holon_frontend::WidgetState;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::operations::OperationIntent;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive_view_model::ReactiveViewModel;
use holon_gpui::entity_view_registry::LocalEntityScope;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::navigation_state::NavigationState;
use holon_gpui::render::builders::GpuiRenderContext;
use holon_gpui::render::builders::{self};
use holon_pbt_core::content_generators::extended_char;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;
use tokio::sync::oneshot;

/// A compose box wired to a harmless stub operation. `navigation.focus` stands
/// in for the real send op (later increment); what matters is that a declared
/// `action:` template becomes an `OperationWiring` and that `text_param` names
/// the parameter the typed text rides in.
const SRC: &str = "input_box(#{placeholder: \"Message\", submit_label: \"Send\", \
                   text_param: \"content\", action: navigation_focus(#{region: \"main\"})})";

/// Two compose boxes side by side, wired to the SAME operation and carrying no
/// row id — the shape under which any identity derived from (row, op name)
/// degenerates to one key for both.
const SRC_TWO: &str = "row(input_box(#{placeholder: \"A\", text_param: \"content\", \
                       action: navigation_focus(#{region: \"main\"})}), \
                       input_box(#{placeholder: \"B\", text_param: \"content\", \
                       action: navigation_focus(#{region: \"main\"})}))";

const TYPED: &str = "hello";

/// The verbatim text `RecordingServices` fails with. The compose box must
/// surface exactly this, not a paraphrase of it.
const FAILURE_TEXT: &str = "recording services: dispatch armed to fail";

/// The verbatim wording an UNPROVEN ack carries. The strip must show exactly
/// this, and must never rewrite it into "failed".
const UNPROVEN_TEXT: &str =
    "'send_message' acked `outcome: unconfirmed` - dispatched, but delivery is NOT proven";

// ── Recording services ─────────────────────────────────────────────────

/// What the provider says about one send.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Answer {
    Proven,
    Unproven,
    Refused,
}

impl Answer {
    fn into_result(self) -> anyhow::Result<holon_core::Delivery> {
        match self {
            Answer::Proven => Ok(holon_core::Delivery::Proven),
            Answer::Unproven => Ok(holon_core::Delivery::Unproven {
                detail: UNPROVEN_TEXT.to_string(),
            }),
            Answer::Refused => Err(anyhow::anyhow!(FAILURE_TEXT)),
        }
    }
}

/// `BuilderServices` that records every awaited dispatch and can be armed to
/// fail the next one, or to hold each one until the test answers it. The eight
/// required trait methods delegate to the shared `StubBuilderServices`; only
/// the dispatch seam is ours.
struct RecordingServices {
    inner: holon_frontend::reactive::StubBuilderServices,
    /// The widget hands its dispatch to `runtime_handle()`; the stub's shared
    /// runtime is never driven inside a gpui test, so the seam owns a live
    /// multi-thread runtime that actually runs the task.
    rt: tokio::runtime::Runtime,
    dispatched: Mutex<Vec<OperationIntent>>,
    fail: AtomicBool,
    unproven: AtomicBool,
    hold: AtomicBool,
    /// The held dispatches, by their index in `dispatched`.
    held: Mutex<BTreeMap<usize, oneshot::Sender<Answer>>>,
}

impl RecordingServices {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: holon_frontend::reactive::StubBuilderServices::new(),
            rt: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("recording services runtime"),
            dispatched: Mutex::new(Vec::new()),
            fail: AtomicBool::new(false),
            unproven: AtomicBool::new(false),
            hold: AtomicBool::new(false),
            held: Mutex::new(BTreeMap::new()),
        })
    }

    /// Run the queued dispatch task ON THE TEST THREAD. gpui's `TestScheduler`
    /// panics the moment its executor is woken from another thread, so the
    /// widget's `runtime_handle().spawn(...)` must be driven here rather than
    /// by a worker.
    fn pump(&self) {
        self.rt.block_on(async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        });
    }

    fn arm_failure(&self) {
        self.fail.store(true, Ordering::SeqCst);
    }

    /// Arm the next dispatch to succeed with delivery NOT proven — the
    /// provider's `{"outcome":"unconfirmed"}` as it reaches the widget.
    fn arm_unproven(&self) {
        self.unproven.store(true, Ordering::SeqCst);
    }

    fn dispatched(&self) -> Vec<OperationIntent> {
        self.dispatched.lock().unwrap().clone()
    }

    fn hold_answers(&self) {
        self.hold.store(true, Ordering::SeqCst);
    }

    /// Answer the oldest held dispatch and return its index; `None` when no
    /// dispatch is held.
    fn answer(&self, answer: Answer) -> Option<usize> {
        let (index, hold) = self.held.lock().unwrap().pop_first()?;
        hold.send(answer).expect("the dispatch awaits its answer");
        Some(index)
    }

    fn record(&self, intent: OperationIntent) -> Answer {
        self.dispatched.lock().unwrap().push(intent);
        if self.fail.swap(false, Ordering::SeqCst) {
            Answer::Refused
        } else if self.unproven.swap(false, Ordering::SeqCst) {
            Answer::Unproven
        } else {
            Answer::Proven
        }
    }
}

impl BuilderServices for RecordingServices {
    fn write_tier_admits(&self, subject: &holon_api::EntityUri) -> bool {
        self.inner.write_tier_admits(subject)
    }

    fn interpret(&self, expr: &RenderExpr, ctx: &RenderContext) -> ReactiveViewModel {
        self.inner.interpret(expr, ctx)
    }
    fn value_fn_lookup<'a>(
        &'a self,
        ctx: &'a RenderContext,
    ) -> Box<dyn holon_api::render_eval::ValueFnLookup + 'a> {
        self.inner.value_fn_lookup(ctx)
    }
    /// Loud rather than delegating: a handle to the inner stub would drop this
    /// fixture's dispatch record, so the assertions would read an empty log.
    fn clone_arc(&self) -> Arc<dyn BuilderServices> {
        unimplemented!("RecordingServices::clone_arc — a handle would drop the dispatch record")
    }
    fn get_block_data(&self, id: &EntityUri) -> (RenderExpr, Vec<Arc<DataRow>>) {
        self.inner.get_block_data(id)
    }
    fn link_classifier(&self) -> &holon_api::link_parser::LinkTargetClassifier {
        self.inner.link_classifier()
    }
    fn resolve_profile(&self, row: &DataRow) -> Option<holon_api::RenderProfile> {
        self.inner.resolve_profile(row)
    }
    fn entity_operations(
        &self,
        entity_name: &str,
    ) -> Vec<holon_api::render_types::OperationDescriptor> {
        self.inner.entity_operations(entity_name)
    }
    fn watch_query(
        &self,
        query: &str,
        lang: QueryLanguage,
        ctx: Option<QueryContext>,
    ) -> anyhow::Result<holon_api::EnrichedChangeStream> {
        self.inner.watch_query(query, lang, ctx)
    }
    fn widget_state(&self, id: &str) -> WidgetState {
        self.inner.widget_state(id)
    }
    fn search_link_candidates(
        &self,
        filter: &str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = anyhow::Result<Vec<holon_api::LinkCandidate>>>
                + Send
                + 'static,
        >,
    > {
        self.inner.search_link_candidates(filter)
    }
    fn runtime_handle(&self) -> tokio::runtime::Handle {
        self.rt.handle().clone()
    }
    fn dispatch_intent(&self, intent: OperationIntent) {
        let _ = self.record(intent);
    }
    fn dispatch_intent_awaitable(
        &self,
        intent: OperationIntent,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = anyhow::Result<holon_core::Delivery>> + Send + 'static,
        >,
    > {
        let armed = self.record(intent);
        if !self.hold.load(Ordering::SeqCst) {
            return Box::pin(std::future::ready(armed.into_result()));
        }
        let (hold, answer) = oneshot::channel();
        let index = self.dispatched.lock().unwrap().len() - 1;
        self.held.lock().unwrap().insert(index, hold);
        Box::pin(async move { answer.await?.into_result() })
    }
    fn present_op(
        &self,
        op: holon_api::render_types::OperationDescriptor,
        ctx_params: HashMap<String, Value>,
    ) {
        self.inner.present_op(op, ctx_params)
    }
}

// ── Fixture ────────────────────────────────────────────────────────────

/// Renders one interpreted ViewModel through the production
/// `builders::render`. Separate from `support::ReactiveFixtureView` only
/// because a text input needs the window's first layer to be a
/// `gpui_component::Root`.
struct ComposeFixture {
    vm: Arc<ReactiveViewModel>,
    services: Arc<dyn BuilderServices>,
    bounds: BoundsRegistry,
    cache: holon_gpui::entity_view_registry::EntityCache,
    src: &'static str,
    /// Off: the node is there, but nothing renders it.
    shown: bool,
}

impl ComposeFixture {
    /// Re-run interpretation and push the fresh tree down through
    /// `with_update` — the production structural-rebuild path (`ReactiveShell`
    /// does the same on every re-interpretation).
    fn reinterpret(&mut self) {
        let expr = parse_render_dsl(self.src).expect("input_box src parses");
        let interp = holon_frontend::shadow_builders::build_shadow_interpreter();
        let fresh = interp.interpret(&expr, &RenderContext::default(), &*self.services);
        self.vm = Arc::new(self.vm.with_update(&fresh));
    }
}

impl gpui::Render for ComposeFixture {
    fn render(
        &mut self,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        self.bounds
            .begin_pass(holon_frontend::render_epoch::EngineSeq::default());
        let gctx = GpuiRenderContext::new(
            RenderContext::default(),
            self.services.clone(),
            self.bounds.clone(),
            LocalEntityScope::new().with_cache(self.cache.clone()),
            NavigationState::new(),
            window,
            cx,
        );
        gpui::div()
            .size_full()
            .flex_1()
            .flex()
            .flex_col()
            .overflow_hidden()
            .children(self.shown.then(|| builders::render(&self.vm, &gctx)))
    }
}

struct Rig {
    vm: Arc<ReactiveViewModel>,
    services: Arc<RecordingServices>,
    bounds: BoundsRegistry,
    fixture: gpui::Entity<ComposeFixture>,
    cache: holon_gpui::entity_view_registry::EntityCache,
}

fn mount(cx: &mut TestAppContext) -> (Rig, &mut VisualTestContext) {
    mount_src(cx, SRC)
}

fn mount_src<'a>(
    cx: &'a mut TestAppContext,
    src: &'static str,
) -> (Rig, &'a mut VisualTestContext) {
    cx.update(gpui_component::init);
    let services = RecordingServices::new();
    let dyn_services: Arc<dyn BuilderServices> = services.clone();

    let expr = parse_render_dsl(src).expect("input_box src parses");
    let interp = holon_frontend::shadow_builders::build_shadow_interpreter();
    let vm = Arc::new(interp.interpret(&expr, &RenderContext::default(), &*dyn_services));

    let bounds = BoundsRegistry::new();
    let cache: holon_gpui::entity_view_registry::EntityCache = Default::default();
    let slot: std::rc::Rc<std::cell::RefCell<Option<gpui::Entity<ComposeFixture>>>> =
        Default::default();
    let (_root, vcx) = cx.add_window_view({
        let vm = vm.clone();
        let services = dyn_services.clone();
        let bounds = bounds.clone();
        let cache = cache.clone();
        let slot = slot.clone();
        move |window, cx| {
            let fixture = cx.new(|_| ComposeFixture {
                vm,
                services,
                bounds,
                cache,
                src,
                shown: true,
            });
            *slot.borrow_mut() = Some(fixture.clone());
            gpui_component::Root::new(fixture, window, cx)
        }
    });
    vcx.run_until_parked();
    bounds.flush();
    let fixture = slot.borrow_mut().take().expect("fixture entity captured");
    (
        Rig {
            vm,
            services,
            bounds,
            fixture,
            cache,
        },
        vcx,
    )
}

/// The live draft the widget owns. Absent until `input_box` exists.
fn draft(rig: &Rig) -> Option<String> {
    rig.vm.draft.as_ref().map(|d| d.get_cloned())
}

/// The GPUI entity ids of every cached compose view, sorted. Distinguishes
/// "one view reused" from "one view SHARED by two nodes".
fn view_ids(rig: &Rig) -> Vec<gpui::EntityId> {
    let mut ids: Vec<_> = rig
        .cache
        .read()
        .unwrap()
        .values()
        .map(|e| e.entity_id())
        .collect();
    ids.sort();
    ids
}

/// The rendered compose boxes in visual order (top-to-bottom, then
/// left-to-right).
fn box_centers(rig: &Rig) -> Vec<gpui::Point<gpui::Pixels>> {
    let mut boxes: Vec<_> = rig
        .bounds
        .all_elements()
        .into_iter()
        .map(|(_, info)| info)
        .filter(|info| &*info.widget_type == "input_box")
        .collect();
    boxes.sort_by(|a, b| (a.y, a.x).partial_cmp(&(b.y, b.x)).expect("finite bounds"));
    boxes
        .into_iter()
        .map(|info| {
            gpui::point(
                px(info.x + info.width / 2.0),
                px(info.y + info.height / 2.0),
            )
        })
        .collect()
}

/// Click the centre of compose box `index` so it takes window focus.
///
/// Deliberately tolerant: with the widget missing there is nothing to click,
/// and the gesture must still run so the ASSERTIONS are what fail — an
/// `expect` here would report scaffolding, not the missing behavior.
fn focus_box(vcx: &mut VisualTestContext, rig: &Rig, index: usize) {
    if let Some(position) = box_centers(rig).get(index).copied() {
        vcx.simulate_mouse_move(position, None, Default::default());
        vcx.simulate_click(position, Default::default());
        vcx.run_until_parked();
    }
}

fn type_text(vcx: &mut VisualTestContext, text: &str) {
    if text.is_empty() {
        return;
    }
    let per_char: String = text
        .chars()
        .map(|c| c.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    vcx.simulate_keystrokes(&per_char);
    vcx.run_until_parked();
}

/// Press Enter and let GPUI's executor drain, but do NOT drive the op runtime
/// — the submit reaches its dispatch hop and parks there. This is what a
/// second Enter arriving "before the first dispatch resolves" means.
fn press_enter(vcx: &mut VisualTestContext) {
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
}

/// Dispatch hops to the op runtime and its result hops back onto gpui's
/// executor. Alternate the two, on this one thread, until both are idle.
fn settle(vcx: &mut VisualTestContext, rig: &Rig) {
    for _ in 0..20 {
        rig.services.pump();
        vcx.run_until_parked();
    }
    // Commit the last render pass so what the box painted is readable.
    rig.bounds.flush();
}

/// Click the compose box so it takes window focus, then type `text` and press
/// Enter — the real user gesture.
fn compose_and_submit(vcx: &mut VisualTestContext, rig: &Rig, text: &str) {
    focus_box(vcx, rig, 0);
    type_text(vcx, text);
    press_enter(vcx);
    settle(vcx, rig);
}

// ── Properties ─────────────────────────────────────────────────────────

/// PRIMARY. Typing into the compose box and pressing Enter fires the wired
/// operation ONCE, carrying the declared `bound_params` plus the typed text
/// under the wiring's `modified_param`.
#[gpui::test]
fn submit_dispatches_wired_op_with_typed_text_as_modified_param(cx: &mut TestAppContext) {
    let (rig, vcx) = mount(cx);
    compose_and_submit(vcx, &rig, TYPED);

    let dispatched = rig.services.dispatched();
    assert_eq!(
        dispatched.len(),
        1,
        "typing + Enter must fire the wired op exactly once; dispatched: {dispatched:?}"
    );
    let intent = &dispatched[0];
    assert_eq!(intent.entity_name.as_str(), "navigation");
    assert_eq!(intent.op_name, "focus");
    assert_eq!(
        intent.params.get("content"),
        Some(&Value::String(TYPED.to_string())),
        "the typed text must ride in the wiring's modified_param; params: {:?}",
        intent.params
    );
    assert_eq!(
        intent.params.get("region"),
        Some(&Value::String("main".to_string())),
        "declared bound_params must survive alongside the draft text"
    );
}

/// A successful dispatch leaves the box empty, ready for the next message.
#[gpui::test]
fn successful_submit_clears_the_draft(cx: &mut TestAppContext) {
    let (rig, vcx) = mount(cx);
    compose_and_submit(vcx, &rig, TYPED);

    assert_eq!(
        rig.services.dispatched().len(),
        1,
        "precondition: the submit must have dispatched"
    );
    assert_eq!(
        draft(&rig),
        Some(String::new()),
        "a successful dispatch must clear the draft"
    );
}

/// A FAILED dispatch keeps the buffer. Losing what the user typed because the
/// backend rejected the op is the one outcome a compose box must never have.
#[gpui::test]
fn failed_submit_keeps_the_draft(cx: &mut TestAppContext) {
    let (rig, vcx) = mount(cx);
    rig.services.arm_failure();
    compose_and_submit(vcx, &rig, TYPED);

    assert_eq!(
        rig.services.dispatched().len(),
        1,
        "precondition: the submit must have reached dispatch"
    );
    assert_eq!(
        draft(&rig),
        Some(TYPED.to_string()),
        "a failed dispatch must leave the typed text in the box"
    );
}

/// PRIMARY (in-flight guard). Two Enters pressed before the first dispatch
/// resolves must produce ONE dispatch, not two. The wired op is `once_only`:
/// a second dispatch is a duplicated irreversible external effect, and no
/// later increment can take it back.
#[gpui::test]
fn a_second_enter_while_in_flight_dispatches_nothing(cx: &mut TestAppContext) {
    let (rig, vcx) = mount(cx);
    focus_box(vcx, &rig, 0);
    type_text(vcx, TYPED);

    // The op runtime is not driven between these two — the first submit is
    // still parked on its dispatch hop when the second Enter arrives.
    press_enter(vcx);
    press_enter(vcx);
    settle(vcx, &rig);

    let dispatched = rig.services.dispatched();
    assert_eq!(
        dispatched.len(),
        1,
        "a submit while one is in flight must be inert; dispatched: {dispatched:?}"
    );
}

/// The guard belongs to the NODE, not to the view. Drop the cached compose
/// view while a send is in flight and the recreated one must still refuse to
/// send: a guard that comes back `Idle` with a fresh view is not a guard.
#[gpui::test]
fn the_in_flight_guard_outlives_its_view(cx: &mut TestAppContext) {
    let (rig, vcx) = mount(cx);
    focus_box(vcx, &rig, 0);
    type_text(vcx, TYPED);
    press_enter(vcx);

    rig.cache.write().unwrap().clear();
    vcx.update(|_, cx| {
        rig.fixture.update(cx, |f, cx| {
            f.reinterpret();
            cx.notify();
        })
    });
    vcx.run_until_parked();
    rig.bounds.flush();

    focus_box(vcx, &rig, 0);
    press_enter(vcx);
    settle(vcx, &rig);

    let dispatched = rig.services.dispatched();
    assert_eq!(
        dispatched.len(),
        1,
        "a compose view rebuilt mid-flight must not re-send; dispatched: {dispatched:?}"
    );
}

/// A failed dispatch surfaces the provider's error text VERBATIM on a
/// `CommandFailed` toast. A compose box that swallows the reason, or
/// paraphrases it into "send failed", leaves the user with no way to tell a
/// typo from an outage.
#[gpui::test]
fn failed_submit_toasts_the_provider_error_verbatim(cx: &mut TestAppContext) {
    let toasts: Arc<Mutex<Vec<holon_gpui::share_ui::DegradedToast>>> = Default::default();
    cx.update(|cx| {
        let sink = toasts.clone();
        cx.set_global(holon_gpui::share_ui::DegradedToastSink::new(move |t, _| {
            sink.lock().unwrap().push(t)
        }));
    });

    let (rig, vcx) = mount(cx);
    rig.services.arm_failure();
    compose_and_submit(vcx, &rig, TYPED);

    let got = toasts.lock().unwrap().clone();
    assert_eq!(
        got.len(),
        1,
        "a failed dispatch must raise exactly one degraded toast; got: {got:?}"
    );
    assert_eq!(
        got[0].kind,
        holon_gpui::share_ui::ToastKind::Local(holon_gpui::share_ui::LocalToastKind::CommandFailed),
        "a rejected compose submit is a failed command"
    );
    assert_eq!(
        got[0].detail.headline, FAILURE_TEXT,
        "the provider's error text must reach the toast verbatim"
    );
}

/// A structural rebuild must not lose what the user has typed, and must not
/// throw away the live text surface underneath it. This is the property that
/// justified NOT reusing `editable_text`, whose content is re-derived from a
/// row column on every CDC write.
#[gpui::test]
fn draft_and_text_surface_survive_a_structural_rebuild(cx: &mut TestAppContext) {
    let (rig, vcx) = mount(cx);
    focus_box(vcx, &rig, 0);
    type_text(vcx, TYPED);
    assert_eq!(
        draft(&rig),
        Some(TYPED.to_string()),
        "precondition: typing must reach the draft"
    );
    let before = view_ids(&rig);

    let rebuilt = vcx.update(|_, cx| {
        rig.fixture.update(cx, |f, cx| {
            f.reinterpret();
            cx.notify();
            f.vm.clone()
        })
    });
    vcx.run_until_parked();
    rig.bounds.flush();

    assert_eq!(
        rebuilt.draft.as_ref().map(|d| d.get_cloned()),
        Some(TYPED.to_string()),
        "a structural rebuild must carry the compose buffer onto the fresh node"
    );
    assert_eq!(
        view_ids(&rig),
        before,
        "the rebuild must reuse the SAME compose view — a fresh one drops the \
         caret, the selection, and any in-progress IME composition"
    );
}

/// Two compose boxes on screen at once are two independent buffers. They carry
/// no row id and share an operation name, so anything that keys their view on
/// (row, op) hands both of them one box.
#[gpui::test]
fn sibling_compose_boxes_do_not_share_a_buffer(cx: &mut TestAppContext) {
    let (rig, vcx) = mount_src(cx, SRC_TWO);
    let drafts: Vec<_> = rig
        .vm
        .children
        .iter()
        .map(|c| c.draft.clone().expect("each input_box carries a draft"))
        .collect();
    assert_eq!(drafts.len(), 2, "fixture must render two sibling boxes");
    assert_eq!(
        box_centers(&rig).len(),
        2,
        "both sibling boxes must reach the screen"
    );
    assert_eq!(
        view_ids(&rig).len(),
        2,
        "two boxes must own two views; one cached view means one shared buffer"
    );

    focus_box(vcx, &rig, 1);
    type_text(vcx, "world");

    assert_eq!(
        drafts[1].get_cloned(),
        "world",
        "typing into the second box must land in ITS draft"
    );
    assert_eq!(
        drafts[0].get_cloned(),
        "",
        "the first box must not receive the second box's text"
    );
}

/// A board draws only the text lines of a card, so a rebuild of its cards
/// cannot take text away that was typed there. The column is the control: the
/// same card paints its box there.
#[gpui::test]
fn a_board_card_paints_no_compose_box(cx: &mut TestAppContext) {
    fn boxes_in(node: &ReactiveViewModel) -> usize {
        usize::from(node.draft.is_some()) + node.children.iter().map(|c| boxes_in(c)).sum::<usize>()
    }
    for card in [SRC.to_string(), format!("row(text(\"hello\"), {SRC})")] {
        for (parent, src, painted) in [
            ("column", format!("column({card})"), 1),
            (
                "board",
                format!("board(board_lane(#{{title: \"L\"}}, {card}))"),
                0,
            ),
        ] {
            let (rig, _) = mount_src(cx, src.leak());
            assert_eq!(boxes_in(&rig.vm), 1, "the {parent} holds the box of {card}");
            assert_eq!(
                box_centers(&rig).len(),
                painted,
                "compose boxes a {parent} paints for {card}"
            );
        }
    }
}

/// Enter on an empty box sends nothing. A regression guard rather than a
/// red-first property — with the widget absent it holds vacuously.
#[gpui::test]
fn enter_on_an_empty_box_dispatches_nothing(cx: &mut TestAppContext) {
    let (rig, vcx) = mount(cx);
    compose_and_submit(vcx, &rig, "");

    assert!(
        rig.services.dispatched().is_empty(),
        "an empty compose box must not send: {:?}",
        rig.services.dispatched()
    );
}

// ── Per-submission compose id ──────────────────────────────────────────

/// The param key a compose id travels under. Pinned as a literal on purpose:
/// the `_` prefix is the wire contract that keeps it out of the remote call,
/// so the test states it rather than importing whatever prod happens to use.
const COMPOSE_PARAM: &str = "_compose_id";

fn compose_id_of(intent: &OperationIntent) -> String {
    match intent.params.get(COMPOSE_PARAM) {
        Some(Value::String(s)) => s.clone(),
        other => panic!(
            "every submission must carry its own `{COMPOSE_PARAM}`; got {other:?} in {:?}",
            intent.params
        ),
    }
}

/// PRIMARY (compose id). Sending the same words twice sends them twice. The
/// intent key fingerprints the params, so without a per-submission id a repeat
/// of "yes" / "ok" / "continue" is a byte-identical intent and the once-only
/// machine refuses it forever — the user simply cannot answer an agent twice.
#[gpui::test]
fn a_new_submission_carries_a_fresh_compose_id(cx: &mut TestAppContext) {
    let (rig, vcx) = mount(cx);
    compose_and_submit(vcx, &rig, "yes");
    assert_eq!(
        draft(&rig),
        Some(String::new()),
        "precondition: the first send was proven and cleared the box"
    );
    compose_and_submit(vcx, &rig, "yes");

    let dispatched = rig.services.dispatched();
    assert_eq!(dispatched.len(), 2, "both submissions must dispatch");
    assert_eq!(
        dispatched[0].params.get("content"),
        dispatched[1].params.get("content"),
        "precondition: the two submissions carry identical text"
    );
    assert_ne!(
        compose_id_of(&dispatched[0]),
        compose_id_of(&dispatched[1]),
        "a second submission of the same text must be a DIFFERENT submission"
    );
}

/// The other half of the contract: a RETRY of one submission is the same
/// submission. A compose id minted per dispatch would be a nonce, and a nonce
/// destroys the at-most-once protection the deterministic key exists for.
#[gpui::test]
fn a_retry_of_one_submission_reuses_its_compose_id(cx: &mut TestAppContext) {
    let (rig, vcx) = mount(cx);
    rig.services.arm_failure();
    compose_and_submit(vcx, &rig, TYPED);
    assert_eq!(
        draft(&rig),
        Some(TYPED.to_string()),
        "precondition: the failed send left the text in the box"
    );

    // Enter again on the SAME untouched draft — the same submission, retried.
    press_enter(vcx);
    settle(vcx, &rig);

    let dispatched = rig.services.dispatched();
    assert_eq!(dispatched.len(), 2, "the retry must reach dispatch");
    assert_eq!(
        compose_id_of(&dispatched[0]),
        compose_id_of(&dispatched[1]),
        "retrying one submission must not mint a new submission identity"
    );
}

/// The in-flight guard CLEARS after a failure. A guard that latches turns one
/// rejected send into a permanently dead compose box — the user types, presses
/// Enter, and nothing ever happens again.
#[gpui::test]
fn the_in_flight_guard_clears_after_a_failed_dispatch(cx: &mut TestAppContext) {
    let (rig, vcx) = mount(cx);
    rig.services.arm_failure();
    compose_and_submit(vcx, &rig, TYPED);
    assert_eq!(
        rig.services.dispatched().len(),
        1,
        "precondition: the first submit reached dispatch and failed"
    );

    press_enter(vcx);
    settle(vcx, &rig);

    assert_eq!(
        rig.services.dispatched().len(),
        2,
        "after a failure the box must accept the next Enter; dispatched: {:?}",
        rig.services.dispatched()
    );
}

// ── Three-state send feedback ──────────────────────────────────────────

/// Every send-status strip on screen, as (widget tag, painted text).
fn strips(rig: &Rig) -> Vec<(String, String)> {
    let mut found: Vec<_> = rig
        .bounds
        .all_elements()
        .into_iter()
        .map(|(_, info)| info)
        .filter(|info| info.widget_type.starts_with("send_status"))
        .map(|info| {
            (
                info.widget_type.to_string(),
                info.displayed_text
                    .as_deref()
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect();
    found.sort();
    found
}

/// PRIMARY (rendering). An UNPROVEN ack must reach the screen as its OWN
/// state: not a chat bubble (which would fabricate a record of a message that
/// may never have arrived), not the word "failed" (which invites the resend
/// this transport cannot make safe), and with no retry affordance at all.
#[gpui::test]
fn an_unproven_ack_renders_as_a_pending_send_strip(cx: &mut TestAppContext) {
    let (rig, vcx) = mount(cx);
    rig.services.arm_unproven();
    compose_and_submit(vcx, &rig, TYPED);

    let on_screen = strips(&rig);
    assert_eq!(
        on_screen.len(),
        1,
        "an unproven ack must show exactly one send-status strip; got {on_screen:?}"
    );
    let (tag, text) = &on_screen[0];
    assert_eq!(
        tag, "send_status_unconfirmed",
        "the strip must declare WHICH state it reports"
    );
    assert!(
        text.contains("sent, not acknowledged"),
        "the strip must name the state in those words; got: {text}"
    );
    assert!(
        !text.to_lowercase().contains("fail"),
        "an unproven send is not a failure and must not be worded as one; got: {text}"
    );
    assert!(
        text.contains(UNPROVEN_TEXT),
        "the provider's own wording must appear verbatim; got: {text}"
    );
    assert!(
        text.contains(TYPED),
        "the strip must record WHAT was sent unproven; got: {text}"
    );

    let bubbles = rig
        .bounds
        .all_elements()
        .into_iter()
        .filter(|(_, i)| i.widget_type.as_ref() == "chat_bubble")
        .count();
    assert_eq!(
        bubbles, 0,
        "an unproven message must never be rendered as a plain chat bubble"
    );

    assert_eq!(
        draft(&rig),
        Some(String::new()),
        "an unproven message is in its strip, not in the box, where Enter would send it again"
    );
}

/// The three outcomes are told apart on screen. Delivered shows no strip at
/// all (the box is clear and ready); unproven and refused show DIFFERENT
/// strips with different wording.
#[gpui::test]
fn the_three_send_outcomes_render_distinctly(cx: &mut TestAppContext) {
    let (delivered, vcx) = mount(cx);
    compose_and_submit(vcx, &delivered, TYPED);
    let delivered_strips = strips(&delivered);
    assert!(
        delivered_strips.is_empty(),
        "a proven delivery leaves no pending-send strip; got {delivered_strips:?}"
    );
    assert_eq!(
        draft(&delivered),
        Some(String::new()),
        "a proven delivery leaves the box empty"
    );

    let (unproven, vcx) = mount(cx);
    unproven.services.arm_unproven();
    compose_and_submit(vcx, &unproven, TYPED);
    let unproven_strips = strips(&unproven);

    let (refused, vcx) = mount(cx);
    refused.services.arm_failure();
    compose_and_submit(vcx, &refused, TYPED);
    let refused_strips = strips(&refused);

    assert_eq!(unproven_strips.len(), 1, "got {unproven_strips:?}");
    assert_eq!(refused_strips.len(), 1, "got {refused_strips:?}");
    assert_ne!(
        unproven_strips[0].0, refused_strips[0].0,
        "sent-not-acknowledged and refused must be different rendered states"
    );
    assert_ne!(
        unproven_strips[0].1, refused_strips[0].1,
        "the two strips must not read the same"
    );
    assert!(
        refused_strips[0].1.contains(FAILURE_TEXT),
        "a refusal must show the provider's text verbatim; got: {}",
        refused_strips[0].1
    );
    assert_eq!(
        draft(&refused),
        Some(TYPED.to_string()),
        "a refusal must keep the typed text"
    );
}

/// An unproven send raises NO toast. A toast fades; an unproven send stays
/// unproven until the message shows up in the transcript, so the disclosure
/// has to be the persistent strip. A toast here would also read as an error
/// report for a send that may well have landed.
#[gpui::test]
fn an_unproven_ack_raises_no_toast(cx: &mut TestAppContext) {
    let toasts: Arc<Mutex<Vec<holon_gpui::share_ui::DegradedToast>>> = Default::default();
    cx.update(|cx| {
        let sink = toasts.clone();
        cx.set_global(holon_gpui::share_ui::DegradedToastSink::new(move |t, _| {
            sink.lock().unwrap().push(t)
        }));
    });

    let (rig, vcx) = mount(cx);
    rig.services.arm_unproven();
    compose_and_submit(vcx, &rig, TYPED);

    assert_eq!(
        rig.services.dispatched().len(),
        1,
        "precondition: the submit reached dispatch"
    );
    assert_eq!(
        strips(&rig).len(),
        1,
        "precondition: the unproven state IS disclosed, by the persistent strip"
    );
    let got = toasts.lock().unwrap().clone();
    assert!(
        got.is_empty(),
        "an unproven send must not be announced by a fading toast; got: {got:?}"
    );
}

/// There is no retry affordance anywhere, in any state. The transport is
/// `retry_safe:false`: one tap of a retry button is a second message in
/// someone's live session, and nothing downstream can take it back.
#[gpui::test]
fn no_send_state_offers_a_retry(cx: &mut TestAppContext) {
    for arm in ["proven", "unproven", "refused"] {
        let (rig, vcx) = mount(cx);
        match arm {
            "unproven" => rig.services.arm_unproven(),
            "refused" => rig.services.arm_failure(),
            _ => {}
        }
        compose_and_submit(vcx, &rig, TYPED);

        let labels: Vec<String> = rig
            .bounds
            .all_elements()
            .into_iter()
            .filter_map(|(_, i)| i.displayed_text.as_deref().map(str::to_lowercase))
            .filter(|t| t.contains("retry") || t.contains("resend") || t.contains("try again"))
            .collect();
        assert!(
            labels.is_empty(),
            "the {arm} state must offer no retry affordance; found {labels:?}"
        );
    }
}

// ── Typing while a send is on its way ──────────────────────────────────

#[derive(Clone, Debug)]
enum Step {
    /// Type at the end of the box. The first letter replaces a composition.
    Type(String),
    /// Start a composition (dead key, input method) at the end of the box.
    Compose,
    /// Paste so many short lines at the end of the box.
    Lines(usize),
    /// Paste one line of so many letters without a break.
    LongLine(usize),
    /// Paste so many lines that each wrap.
    Paragraphs(usize),
    Delete,
    Enter,
    /// Send with a click on the button.
    Click,
    Undo,
    Redo,
    /// Redo until nothing is left to bring back, and twice more.
    RedoAll,
    /// Scroll the only strip to the end of its text and back.
    Read,
    Answer(Answer),
    /// Scroll up inside the box and get the answer there.
    LookUp(Answer),
    /// The focus is elsewhere when the answer comes.
    Blurred(Answer),
    /// The view goes away, the send in flight may get its answer without it,
    /// and the box is built again from the node.
    Away(Option<Answer>),
    /// Click "put back" on one of the refused messages, counted round.
    PutBack(usize),
    /// The same with the caret at the start of the box.
    PutBackAtStart(usize),
    /// Click "dismiss" on one of the messages in the strips, counted round.
    Dismiss(usize),
}

fn answer() -> impl Strategy<Value = Answer> {
    prop_oneof![
        1 => Just(Answer::Proven),
        1 => Just(Answer::Unproven),
        2 => Just(Answer::Refused),
    ]
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        5 => prop::collection::vec(extended_char(), 1..=3)
            .prop_map(|chars| Step::Type(chars.into_iter().collect())),
        2 => Just(Step::Type("ok".to_string())),
        2 => Just(Step::Compose),
        1 => (1..=200usize).prop_map(Step::Lines),
        1 => (1..=7usize).prop_map(Step::Lines),
        1 => (200..=3000usize).prop_map(Step::LongLine),
        1 => (2..=8usize).prop_map(Step::Paragraphs),
        2 => Just(Step::Delete),
        4 => Just(Step::Enter),
        2 => Just(Step::Click),
        2 => Just(Step::Read),
        5 => answer().prop_map(Step::Answer),
        1 => answer().prop_map(Step::LookUp),
        1 => answer().prop_map(Step::Blurred),
        2 => prop::option::of(answer()).prop_map(Step::Away),
        3 => (0..4usize).prop_map(Step::PutBack),
        1 => (0..4usize).prop_map(Step::PutBackAtStart),
        1 => (0..4usize).prop_map(Step::Dismiss),
    ]
}

/// Undo, and maybe redo, directly after a step that sets the text of the box.
fn undone() -> impl Strategy<Value = Vec<Step>> {
    use self::Answer::Refused;
    let typed = || {
        prop_oneof![
            Just(Step::Type("ok".into())),
            (1..=200usize).prop_map(Step::Lines)
        ]
    };
    let setter = prop_oneof![
        Just(vec![Step::Enter]),
        (0..4usize).prop_map(|n| vec![Step::PutBack(n)]),
        typed().prop_map(|text| vec![text, Step::Enter, Step::Answer(Refused)]),
        (typed(), typed()).prop_map(|(a, b)| vec![
            a,
            Step::Enter,
            b,
            Step::Answer(Refused),
            Step::PutBack(0)
        ]),
    ];
    let then = prop_oneof![
        Just(vec![Step::Undo]),
        Just(vec![Step::Undo, Step::Undo]),
        Just(vec![Step::Undo, Step::Redo]),
        Just(vec![Step::Undo, Step::Redo, Step::Undo]),
        step().prop_map(|step| vec![step, Step::Undo, Step::Undo]),
        step().prop_map(|step| vec![Step::Undo, step, Step::Redo]),
    ];
    (setter, then).prop_map(|(setter, then)| [setter, then].concat())
}

/// One or two refused messages, "Put back" with new text before and after it,
/// then undo over all of it and redo to the end.
fn owed() -> impl Strategy<Value = Vec<Step>> {
    use self::Answer::Refused;
    let typed = || prop::option::weighted(0.8, "[b-z]{1,8}".prop_map(Step::Type));
    let refused = |text: &str, during: Option<Step>| {
        let sent = [Step::Type(text.into()), Step::Enter];
        sent.into_iter()
            .chain(during)
            .chain([Step::Answer(Refused)])
            .collect::<Vec<_>>()
    };
    let one = typed().prop_map(move |during| refused("A", during));
    let two = (typed(), typed()).prop_map(move |(a, b)| {
        let first = refused("A", a.or(Some(Step::Type("a".into()))));
        [first, refused("B", b)].concat()
    });
    let taken_back = "[b-z]{1,8}".prop_map(|text| {
        let typed = [Step::Type("A".into()), Step::Enter, Step::Type(text)];
        let then = [Step::Undo, Step::Answer(Refused), Step::RedoAll];
        [&typed[..], &then].concat()
    });
    let undos = |n| prop::collection::vec(Just(Step::Undo), n);
    let before = (undos(0..=2), any::<bool>())
        .prop_map(|(undos, redo)| undos.into_iter().chain(redo.then_some(Step::RedoAll)));
    let put_back =
        (0..2usize, typed()).prop_map(|(n, after)| [Step::PutBack(n)].into_iter().chain(after));
    let between = prop_oneof![
        4 => Just(None),
        1 => (0..2usize).prop_map(|n| Some(Step::Dismiss(n))),
        1 => step().prop_map(Some),
    ];
    (
        prop_oneof![2 => one, 2 => two, 1 => taken_back],
        before,
        prop::collection::vec(put_back, 1..=2),
        undos(1..=5),
        between,
        0..=2usize,
    )
        .prop_map(|(sent, before, put_back, undos, between, redos)| {
            sent.into_iter()
                .chain(before)
                .chain(put_back.into_iter().flatten())
                .chain(undos)
                .chain(between)
                .chain(vec![Step::Redo; redos])
                .chain([Step::RedoAll])
                .collect()
        })
}

/// Two refused messages in the box, undo of both, one or both dismissed, then
/// redo to the end and undo again.
fn dismissed() -> impl Strategy<Value = Vec<Step>> {
    use self::Answer::Refused;
    let sent =
        || "[a-z]{1,8}".prop_map(|text| vec![Step::Type(text), Step::Enter, Step::Answer(Refused)]);
    (
        sent(),
        sent(),
        prop::collection::vec((0..2usize).prop_map(Step::Dismiss), 1..=2),
        1..=2usize,
    )
        .prop_map(|(first, second, dismissed, undos)| {
            [
                first,
                vec![Step::Undo],
                second,
                vec![Step::PutBack(0), Step::Undo, Step::Undo],
                dismissed,
                vec![Step::RedoAll],
                vec![Step::Undo; undos],
            ]
            .concat()
        })
}

/// A message is refused while redo owes the letters typed after it. The wait
/// ends by a redo, by new letters or with the view; then "Put back".
fn waits() -> impl Strategy<Value = Vec<Step>> {
    let typed = || "[b-z]{1,8}".prop_map(Step::Type);
    let end = prop_oneof![
        Just(Step::RedoAll),
        typed(),
        prop::option::of(answer()).prop_map(Step::Away)
    ];
    (typed(), prop::option::of(step()), end).prop_map(|(during, waiting, end)| {
        let arrived = || Step::Answer(Answer::Proven);
        let empty = [arrived(), Step::Enter, arrived()];
        let refused = [Step::Type("A".into()), Step::Enter, during, Step::Undo];
        empty
            .into_iter()
            .chain(refused)
            .chain([Step::Answer(Answer::Refused)])
            .chain(waiting)
            .chain([end, Step::PutBack(0)])
            .collect()
    })
}

/// The height of the window, and what the person does in it.
fn case() -> impl Strategy<Value = (f32, Vec<Step>)> {
    ((400..=1400u16).prop_map(f32::from), steps())
}

/// An answer while the person looks at another place than the caret, or while a
/// composition is open.
fn elsewhere() -> impl Strategy<Value = Vec<Step>> {
    let up = (9..=200usize, answer())
        .prop_map(|(n, answer)| vec![Step::Enter, Step::Lines(n), Step::LookUp(answer)]);
    let away = answer().prop_map(|answer| vec![Step::Enter, Step::Blurred(answer)]);
    let composing = Just(vec![
        Step::Enter,
        Step::Compose,
        Step::Answer(Answer::Refused),
        Step::PutBack(0),
    ]);
    prop_oneof![up, away, composing].prop_map(|then| [vec![Step::Type("ok".into())], then].concat())
}

/// The situations that the other parts seldom reach, from a box without a past.
fn opening() -> impl Strategy<Value = Vec<Step>> {
    use self::Answer::Refused;
    let sent = |then: Vec<Step>| [vec![Step::Type("ok".into()), Step::Enter], then].concat();
    let lines = prop_oneof![1 => Just(6), 2 => 7..=200usize];
    let read = (lines, answer()).prop_map(|(n, answer)| {
        vec![
            Step::Lines(n),
            Step::Enter,
            Step::Read,
            Step::Answer(answer),
        ]
    });
    let away = (prop::option::of(answer()), answer())
        .prop_map(move |(without, after)| sent(vec![Step::Away(without), Step::Answer(after)]));
    let blurred = Just(sent(vec![Step::Blurred(Refused)]));
    prop_oneof![8 => waits(), 5 => read, 4 => away, 1 => blurred]
}

/// An opening, then single steps, and whole sends with one step before the
/// answer.
fn steps() -> impl Strategy<Value = Vec<Step>> {
    let send = (step(), answer())
        .prop_map(|(during, answer)| vec![Step::Enter, during, Step::Answer(answer)]);
    let parts = prop::collection::vec(
        prop_oneof![
            8 => step().prop_map(|s| vec![s]),
            4 => send,
            2 => undone(),
            2 => owed(),
            1 => dismissed(),
            1 => waits(),
            1 => elsewhere()
        ],
        6..24,
    );
    (opening(), parts).prop_map(|(opening, parts)| [opening, parts.concat()].concat())
}

/// The fixed sequences, run before the drawn ones.
fn static_examples() -> Vec<(&'static str, Vec<Step>)> {
    use Step::*;

    use self::Answer::*;
    let text = |t: &str| Type(t.to_string());
    let refused = || vec![text("A"), Enter, text("b"), Answer(Refused)];
    vec![
        (
            "a proven send leaves the new text",
            vec![text("A"), Enter, text("B"), Answer(Proven), Enter],
        ),
        (
            "a refused text is not joined to the new text",
            vec![text("A"), Enter, text("B"), Answer(Refused), Enter],
        ),
        (
            "a refused text outlives the next send",
            vec![
                text("A"),
                Enter,
                text("B"),
                Answer(Refused),
                Enter,
                Answer(Proven),
                PutBack(0),
                Enter,
            ],
        ),
        (
            "an unconfirmed text outlives the next send",
            vec![
                text("A"),
                Enter,
                Answer(Unproven),
                text("B"),
                Enter,
                Answer(Proven),
                Dismiss(0),
            ],
        ),
        (
            "a retry keeps its id, an edited text gets a new one",
            vec![
                text("A"),
                Enter,
                Answer(Refused),
                Enter,
                Answer(Refused),
                text("B"),
                Enter,
            ],
        ),
        (
            "two refused texts are two entries, and both go in front",
            vec![
                text("A"),
                Enter,
                text("B"),
                Answer(Refused),
                Enter,
                text("C"),
                Answer(Refused),
                PutBack(1),
                PutBack(0),
                text("D"),
                Enter,
            ],
        ),
        (
            "Enter during a send takes nothing",
            vec![text("A"), Enter, text("B"), Enter, Answer(Proven), Enter],
        ),
        (
            "an answer reaches the view that is built again",
            vec![
                text("A"),
                Enter,
                text("B"),
                Away(None),
                Answer(Refused),
                Delete,
                PutBack(0),
                text("C"),
            ],
        ),
        (
            "an answer without a view waits in the node",
            vec![text("A"), Enter, Away(Some(Refused)), text("B"), Enter],
        ),
        (
            "a composition is text in the box",
            vec![
                text("A"),
                Enter,
                Compose,
                Answer(Refused),
                text("é"),
                Enter,
                Answer(Proven),
                PutBack(0),
            ],
        ),
        (
            "a composition goes out with its message and outlives its view",
            vec![text("A"), Compose, Away(None), Compose, Enter, text("B")],
        ),
        (
            "a long message on its way leaves the box in the window",
            vec![Lines(80), Enter, Read, text("B")],
        ),
        (
            "a long refused message keeps its buttons in sight",
            vec![
                Lines(80),
                Enter,
                text("B"),
                Answer(Refused),
                Read,
                PutBack(0),
            ],
        ),
        (
            "a long message that is not confirmed",
            vec![LongLine(3000), Click, Answer(Unproven), Read, Dismiss(0)],
        ),
        (
            "a message of one long line comes back",
            vec![LongLine(1500), Enter, Answer(Refused), text("B")],
        ),
        (
            "undo and redo of a text that is put back",
            vec![
                text("A"),
                Enter,
                text("B"),
                Answer(Refused),
                PutBack(0),
                Undo,
                Redo,
                Undo,
                Enter,
            ],
        ),
        (
            "undo and redo of a refused text that came back by itself",
            vec![
                Lines(80),
                Enter,
                Answer(Refused),
                Undo,
                Redo,
                Undo,
                text("B"),
                Undo,
            ],
        ),
        (
            "each redo brings the letters again when no edit is between",
            vec![text("A"), Undo, Redo, Undo, Redo],
        ),
        (
            "redo brings back what was typed before and after a put back",
            [
                refused(),
                vec![PutBack(0), text("a long new text"), Undo, Undo, Undo],
                vec![Redo; 5],
            ]
            .concat(),
        ),
        (
            "undo and redo in the text that was put back, then over all of it",
            [
                refused(),
                vec![PutBack(0), text("new"), Undo, Redo, Undo, Undo, RedoAll],
            ]
            .concat(),
        ),
        (
            "the same with a new edit in between",
            [
                refused(),
                vec![PutBack(0), text("new"), Undo, Undo, text("c")],
                vec![PutBack(0), text("d"), Undo, Undo, RedoAll],
            ]
            .concat(),
        ),
        (
            "redo over two messages that were put back",
            [
                refused(),
                vec![Enter, text("c"), Answer(Refused)],
                vec![PutBack(1), text("d"), PutBack(0), text("e")],
                vec![Undo; 5],
                vec![RedoAll],
            ]
            .concat(),
        ),
        (
            "a dismissed message takes nothing else with it",
            [
                refused(),
                vec![PutBack(0), text("new"), Undo, Undo, Undo],
                vec![Dismiss(0), RedoAll, Undo, Undo, RedoAll, Enter],
            ]
            .concat(),
        ),
        (
            "undo after a redo does not show a dismissed message again",
            [
                vec![text("ok"), Enter, Answer(Refused), Undo],
                vec![text("A"), Enter, Answer(Refused)],
                vec![PutBack(0), Undo, Undo, Dismiss(1), RedoAll, Undo],
            ]
            .concat(),
        ),
        (
            "the same after both messages were dismissed",
            [
                vec![text("ok"), Enter, Answer(Refused), Undo],
                vec![text("A"), Enter, Answer(Refused), PutBack(0)],
                vec![Undo, Undo, Dismiss(1), Dismiss(0), RedoAll, Undo],
            ]
            .concat(),
        ),
        (
            "a refused text does not cut off what a redo brings back",
            vec![text("A"), Enter, text("b"), Undo, Answer(Refused), RedoAll],
        ),
        (
            "six lines on their way are whole, a seventh scrolls",
            vec![Lines(6), Enter, Answer(Proven), Lines(7), Enter],
        ),
    ]
}

/// The marked text of a composition: a dead key.
const MARKED: char = '´';

#[derive(Clone, Debug)]
struct Message {
    text: String,
    /// Two sends carry the same compose id exactly when these are equal.
    id: usize,
}

/// A refused message that went back into the box.
struct Move {
    /// `None` when the message was dismissed before a redo.
    entry: Option<Kept>,
    before: String,
    /// The place of the caret in `before`.
    caret: usize,
    after: String,
    returned_before: Option<Message>,
    /// The history of the input that the move replaced.
    history: InputHistory,
}

/// An undo that the next redo takes back.
struct Undone {
    /// The text of the box before the undo.
    text: String,
    /// The order of the message and the history of its input, when the undo
    /// took back a move.
    moved: Option<(usize, InputHistory)>,
}

/// What the own undos of one input did. A text that comes back gets a new
/// input, and an undo of that brings the old input with its history.
#[derive(Default)]
struct InputHistory {
    own_undos: usize,
    /// For each own undo that no redo took back yet, whether it changed the
    /// text. The input may have had nothing to undo.
    undone: Vec<bool>,
    /// An edit came after an own undo. The input keeps its old redos through
    /// it and mixes them into a later redo.
    mixed: bool,
}

impl InputHistory {
    fn edit(&mut self) {
        self.mixed |= !self.undone.is_empty();
    }

    fn redo(&mut self) {
        while self.undone.pop() == Some(false) {}
    }
}

struct Kept {
    message: Message,
    answer: Answer,
    /// Counts the answers, so the strips stand in the order they came.
    order: usize,
}

/// What a compose box must hold, show and have sent.
#[derive(Default)]
struct Model {
    boxed: String,
    composing: bool,
    on_its_way: Option<Message>,
    /// Refused or unconfirmed, oldest first.
    kept: Vec<Kept>,
    /// The refused message that came back into the box.
    returned: Option<Message>,
    /// The moves that an undo takes back.
    undos: Vec<Move>,
    /// What the person took back since their last act. Redo owes all of it, up
    /// to the text of the first entry.
    undone: Vec<Undone>,
    history: InputHistory,
    answers: usize,
    sent: Vec<Message>,
    ids: usize,
    /// Every letter that was typed and that no act of the person took away.
    letters: Vec<char>,
    typed_during_send: bool,
    view_built_during_send: bool,
    /// The order of a refused message that waits in its strip, because redo
    /// owes letters to the empty box.
    waits: Option<usize>,
    /// The order of one whose wait is over and that is still in its strip,
    /// and which of `WAIT_ENDS` ended it.
    waited: Option<(usize, usize)>,
}

/// How often the drawn cases reach each situation of interest.
type Counts = BTreeMap<&'static str, usize>;

const REDO_LEFT_OUT: &str = "redo after an own undo and a new edit, left out";

/// How the wait of a refused message for a redo ended, and "Put back" of it
/// after that.
const WAIT_ENDS: [(&str, &str); 3] = [
    (
        "the wait for redo ends by a redo",
        "put back after a wait that a redo ended",
    ),
    (
        "the wait for redo ends by new letters",
        "put back after a wait that new letters ended",
    ),
    (
        "the wait for redo ends with the view",
        "put back after a wait that ended with the view",
    ),
];

const SITUATIONS: [&str; 49] = [
    "letters during a send, then proven",
    "letters during a send, then unproven",
    "letters during a send, then refused",
    "Enter during a send with new text in the box",
    "answer after the view was built again",
    "answer while there is no view",
    "refused with an empty box",
    "refused with a full box",
    "refused while a composition is the whole box",
    "send while a refused text is in the strip",
    "send while an unconfirmed text is in the strip",
    "put back with an empty box",
    "put back with a full box",
    "retry of a refused text",
    "send of an edited refused text",
    "send with the button",
    "more than six lines on their way",
    "more than six lines refused",
    "more than six lines not confirmed",
    "a long line without a break in a strip",
    "a strip in a window under 600 px",
    "a long strip is read to its end",
    "more strips than fit",
    "undo of a text that is put back",
    "undo of a refused text that came back by itself",
    "redo of a text that is put back",
    "undo of what the person did",
    "redo that must bring the text again",
    "the same after a second own undo of the input",
    "redo step after own undos",
    "redo to the end over a put back",
    "redo to the end over two put backs",
    "redo to the end after three or more undos",
    "redo of a put back whose message was dismissed",
    "undo after the redo of a dismissed message",
    "refused with an empty box while redo owes text",
    "step while a refused message waits for redo",
    WAIT_ENDS[0].0,
    WAIT_ENDS[0].1,
    WAIT_ENDS[1].0,
    WAIT_ENDS[1].1,
    WAIT_ENDS[2].0,
    WAIT_ENDS[2].1,
    "six lines in a strip, whole",
    REDO_LEFT_OUT,
    "caret in a text longer than the box",
    "answer while the caret is scrolled away",
    "a text comes back while the focus is elsewhere",
    "put back during a composition",
];

/// The order of a message that is in no strip any more.
const DISMISSED: usize = 0;

fn typed_letters(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars().filter(|c| *c != '\n')
}

impl Model {
    fn forget(&mut self, text: &str) {
        for c in typed_letters(text) {
            let at = self.letters.iter().position(|l| *l == c);
            self.letters
                .remove(at.expect("a letter in the box was typed"));
        }
    }

    fn type_text(&mut self, text: &str) {
        self.end_composition();
        self.history.edit();
        self.boxed.push_str(text);
        self.letters.extend(typed_letters(text));
        self.undone.clear();
        self.typed_during_send |= self.on_its_way.is_some();
    }

    fn compose(&mut self) {
        self.end_composition();
        self.history.edit();
        self.boxed.push(MARKED);
        self.undone.clear();
        self.letters.push(MARKED);
        self.composing = true;
    }

    /// The text that a composition ends with replaces its marked text.
    fn end_composition(&mut self) {
        if std::mem::take(&mut self.composing) {
            self.boxed.pop();
            self.forget(&MARKED.to_string());
        }
    }

    fn delete(&mut self) {
        if let Some(c) = self.boxed.pop() {
            self.history.edit();
            self.undone.clear();
            self.forget(&c.to_string());
        }
    }

    fn enter(&mut self, counts: &mut Counts) {
        let mut count = |what| *counts.entry(what).or_default() += 1;
        if self.boxed.is_empty() {
            return;
        }
        if self.on_its_way.is_some() {
            count("Enter during a send with new text in the box");
            return;
        }
        for kept in &self.kept {
            count(match kept.answer {
                Answer::Refused => "send while a refused text is in the strip",
                _ => "send while an unconfirmed text is in the strip",
            });
        }
        let text = std::mem::take(&mut self.boxed);
        self.history.edit();
        self.composing = false;
        self.undos.clear();
        self.undone.clear();
        let id = match self.returned.take() {
            Some(back) if back.text == text => {
                count("retry of a refused text");
                back.id
            }
            other => {
                if other.is_some() {
                    count("send of an edited refused text");
                }
                self.ids += 1;
                self.ids
            }
        };
        let message = Message { text, id };
        self.sent.push(message.clone());
        self.on_its_way = Some(message);
        self.typed_during_send = false;
        self.view_built_during_send = false;
    }

    fn answer(&mut self, answer: Answer, counts: &mut Counts) {
        let mut count = |what| *counts.entry(what).or_default() += 1;
        let Some(message) = self.on_its_way.take() else {
            return;
        };
        if self.typed_during_send {
            count(match answer {
                Answer::Proven => "letters during a send, then proven",
                Answer::Unproven => "letters during a send, then unproven",
                Answer::Refused => "letters during a send, then refused",
            });
        }
        if self.view_built_during_send {
            count("answer after the view was built again");
        }
        match answer {
            Answer::Proven => {}
            Answer::Refused if self.free() => {
                count("refused with an empty box");
                let entry = self.entry(message, answer);
                self.bring_back(entry);
            }
            Answer::Refused | Answer::Unproven => {
                if answer == Answer::Refused {
                    count(if self.boxed.is_empty() {
                        "refused with an empty box while redo owes text"
                    } else {
                        "refused with a full box"
                    });
                    if self.composing && self.boxed.chars().eq([MARKED]) {
                        count("refused while a composition is the whole box");
                    }
                }
                let entry = self.entry(message, answer);
                if answer == Answer::Refused && self.boxed.is_empty() {
                    self.waits = Some(entry.order);
                }
                self.kept.push(entry);
            }
        }
    }

    /// Nothing of the person is in the box or comes back into it with a redo.
    fn free(&self) -> bool {
        self.boxed.is_empty() && self.undone.is_empty()
    }

    fn entry(&mut self, message: Message, answer: Answer) -> Kept {
        self.answers += 1;
        Kept {
            message,
            answer,
            order: self.answers,
        }
    }

    fn bring_back(&mut self, entry: Kept) {
        let text = entry.message.text.clone();
        let before = std::mem::take(&mut self.boxed);
        let returned_before = self.returned.clone();
        self.composing = false;
        if before.is_empty() {
            self.boxed = text;
            self.returned = Some(entry.message.clone());
        } else {
            self.boxed = format!("{text}\n{before}");
        }
        self.undos.push(Move {
            entry: Some(entry),
            caret: before.len(),
            before,
            after: self.boxed.clone(),
            returned_before,
            history: std::mem::take(&mut self.history),
        });
    }

    /// Take back the last move when the box is as that move left it.
    /// The place of the caret then.
    fn undo_move(&mut self) -> Option<usize> {
        let last = self.undos.pop_if(|last| last.after == self.boxed)?;
        let history = std::mem::replace(&mut self.history, last.history);
        let order = match &last.entry {
            Some(entry) => {
                self.letters.extend(typed_letters(&entry.message.text));
                entry.order
            }
            None => DISMISSED,
        };
        self.undone.push(Undone {
            text: self.boxed.clone(),
            moved: Some((order, history)),
        });
        self.replace(last.before);
        self.composing = false;
        self.returned = last.returned_before;
        self.kept.extend(last.entry);
        self.kept.sort_by_key(|kept| kept.order);
        Some(last.caret)
    }

    /// The box holds `text` instead of its old one.
    fn replace(&mut self, text: String) {
        let before = std::mem::replace(&mut self.boxed, text);
        self.forget(&before);
        self.letters.extend(typed_letters(&self.boxed));
    }

    /// Take back the last undo when that took back a move.
    fn redo_move(&mut self, counts: &mut Counts) -> bool {
        let Some(Undone { text, moved }) = self.undone.pop_if(|last| last.moved.is_some()) else {
            return false;
        };
        let (order, history) = moved.expect("it took back a move");
        let at = self.kept.iter().position(|kept| kept.order == order);
        let entry = at.map(|at| self.kept.remove(at));
        let before = self.boxed.clone();
        let returned_before = self.returned.clone();
        match &entry {
            Some(entry) => {
                self.forget(&entry.message.text);
                if before.is_empty() {
                    self.returned = Some(entry.message.clone());
                }
            }
            None => {
                *counts
                    .entry("redo of a put back whose message was dismissed")
                    .or_default() += 1;
            }
        }
        self.replace(text);
        self.composing = false;
        self.undos.push(Move {
            entry,
            caret: before.len(),
            before,
            after: self.boxed.clone(),
            returned_before,
            history: std::mem::replace(&mut self.history, history),
        });
        true
    }

    /// The box holds `text` after its own undo or redo.
    fn adopt(&mut self, text: String, composing: bool) {
        self.replace(text);
        self.composing = composing;
    }

    /// The index among the refused entries and the entry itself, or `None`
    /// when nothing is refused.
    fn put_back(&mut self, n: usize, counts: &mut Counts) -> Option<usize> {
        let mut count = |what| *counts.entry(what).or_default() += 1;
        let refused: Vec<usize> = (0..self.kept.len())
            .filter(|i| self.kept[*i].answer == Answer::Refused)
            .collect();
        let button = n.checked_rem(refused.len())?;
        let entry = self.kept.remove(refused[button]);
        count(if self.boxed.is_empty() {
            "put back with an empty box"
        } else {
            "put back with a full box"
        });
        if self.composing {
            count("put back during a composition");
        }
        if let Some((_, end)) = self.waited.filter(|(order, _)| *order == entry.order) {
            count(WAIT_ENDS[end].1);
        }
        self.undone.clear();
        self.bring_back(entry);
        Some(button)
    }

    /// Counts what `step` did to the wait of a refused message.
    fn follow_wait(&mut self, step: &Step, counts: &mut Counts) {
        let mut count = |what| *counts.entry(what).or_default() += 1;
        let Some(order) = self.waits else {
            return;
        };
        if self.kept.iter().all(|kept| kept.order != order) {
            self.waits = None;
            return;
        }
        count("step while a refused message waits for redo");
        if self.undone.is_empty() {
            self.waits = None;
            let end = match step {
                Step::Redo | Step::RedoAll => 0,
                Step::Away(_) => 2,
                // "Put back" of another message, which counts for no end.
                Step::PutBack(_) | Step::PutBackAtStart(_) => return,
                _ => 1,
            };
            count(WAIT_ENDS[end].0);
            self.waited = Some((order, end));
        }
    }

    fn dismiss(&mut self, n: usize) -> Option<usize> {
        let button = n.checked_rem(self.kept.len())?;
        let kept = self.kept.remove(button);
        self.forget(&kept.message.text);
        Some(button)
    }

    /// The strips from top to bottom, as (widget tag, painted text).
    fn strips(&self) -> Vec<(String, String)> {
        let kept = self.kept.iter().map(|kept| match kept.answer {
            Answer::Refused => (
                "send_status_refused",
                format!("not sent\n{}\n{FAILURE_TEXT}", kept.message.text),
            ),
            _ => (
                "send_status_unconfirmed",
                format!(
                    "sent, not acknowledged\n{}\n{UNPROVEN_TEXT}",
                    kept.message.text
                ),
            ),
        });
        let returned = self
            .returned
            .iter()
            .map(|_| ("send_status_returned", format!("not sent\n{FAILURE_TEXT}")));
        let sending = self
            .on_its_way
            .iter()
            .map(|message| ("send_status_sending", format!("sending…\n{}", message.text)));
        kept.chain(returned)
            .chain(sending)
            .map(|(tag, text)| (tag.to_string(), text))
            .collect()
    }
}

/// The painted elements of the widget types that `wanted` accepts, from top to
/// bottom.
fn painted(rig: &Rig, wanted: impl Fn(&str) -> bool) -> Vec<holon_frontend::geometry::ElementInfo> {
    let mut found: Vec<_> = rig
        .bounds
        .all_elements()
        .into_iter()
        .map(|(_, info)| info)
        .filter(|info| wanted(&info.widget_type))
        .collect();
    found.sort_by(|a, b| a.clip.layout.y.total_cmp(&b.clip.layout.y));
    found
}

/// The strips on screen, without the clock time of an unconfirmed one.
fn painted_strips(rig: &Rig) -> Vec<(String, String)> {
    painted(rig, |t| t.starts_with("send_status"))
        .into_iter()
        .map(|info| {
            let text = info.displayed_text.as_deref().expect("a strip has a text");
            let (headline, rest) = text.split_once('\n').expect("a strip has two lines");
            let headline = headline.split(" — ").next().expect("a first part");
            (info.widget_type.to_string(), format!("{headline}\n{rest}"))
        })
        .collect()
}

type Place = holon_frontend::geometry::ElementInfo;

/// Nothing of the element is cut off.
fn whole(place: &Place) -> bool {
    place.height + 0.5 >= place.clip.layout.height && place.width + 0.5 >= place.clip.layout.width
}

fn bottom(place: &Place) -> f32 {
    place.clip.layout.y + place.clip.layout.height
}

/// Turn the wheel over the middle of the element.
fn wheel(vcx: &mut VisualTestContext, rig: &Rig, over: &Place, dy: f32) {
    let position = gpui::point(
        px(over.x + over.width / 2.0),
        px(over.y + over.height / 2.0),
    );
    vcx.simulate_mouse_move(position, None, Default::default());
    vcx.simulate_event(gpui::ScrollWheelEvent {
        position,
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.0), px(dy))),
        ..Default::default()
    });
    settle(vcx, rig);
}

fn click_button(vcx: &mut VisualTestContext, rig: &Rig, tag: &str, n: usize) -> Result<(), String> {
    let find = || {
        let buttons = painted(rig, |t| t == tag);
        let found = buttons.get(n).cloned();
        found.ok_or_else(|| format!("no `{tag}` button {n}; {} on screen", buttons.len()))
    };
    let mut info = find()?;
    if !whole(&info) {
        let seen = painted(rig, |t| t.starts_with("send_status"))
            .into_iter()
            .find(|strip| strip.height > 0.0)
            .ok_or("no strip is in sight")?;
        wheel(vcx, rig, &seen, 100_000.0);
        let text = &painted(rig, |t| t == "input_box_text")[0];
        // Upwards everything is at its end, so the way down is the distance.
        let below = bottom(&find()?) - text.clip.layout.y + 12.0;
        let seen = painted(rig, |t| t.starts_with("send_status")).remove(0);
        wheel(vcx, rig, &seen, -below.max(0.0));
        info = find()?;
        if !whole(&info) {
            return Err(format!("`{tag}` {n} is out of reach: {:?}", info.clip));
        }
    }
    let at = gpui::point(
        px(info.x + info.width / 2.0),
        px(info.y + info.height / 2.0),
    );
    vcx.simulate_mouse_move(at, None, Default::default());
    // A double click with no frame between: the second one meets a strip whose
    // message is already gone.
    vcx.update(|window, cx| {
        for click_count in [1, 2] {
            window.dispatch_event(
                gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                    button: gpui::MouseButton::Left,
                    position: at,
                    click_count,
                    ..Default::default()
                }),
                cx,
            );
            window.dispatch_event(
                gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                    button: gpui::MouseButton::Left,
                    position: at,
                    click_count,
                    ..Default::default()
                }),
                cx,
            );
        }
    });
    Ok(())
}

/// Focus the box with a click on its last line, the caret at its end.
fn focus_end(vcx: &mut VisualTestContext, rig: &Rig) {
    let info = painted(rig, |t| t == "input_box_text").remove(0);
    let at = gpui::point(
        px(info.x + info.width / 3.0),
        px(info.y + info.height - 14.0),
    );
    vcx.simulate_mouse_move(at, None, Default::default());
    vcx.simulate_click(at, Default::default());
    vcx.run_until_parked();
    to_end(vcx);
}

fn composes(vcx: &mut VisualTestContext) -> bool {
    focused_input(vcx).update_in(vcx, |state, window, cx| {
        state.marked_text_range(window, cx).is_some()
    })
}

/// The caret is at `wanted`, and goes to the end for the next step.
fn caret_kept(vcx: &mut VisualTestContext, wanted: usize) -> Result<(), String> {
    let at = focused_input(vcx).read_with(vcx, |state, _| state.cursor());
    to_end(vcx);
    if at == wanted {
        Ok(())
    } else {
        Err(format!("the caret is at {at}, not at {wanted}"))
    }
}

fn to_end(vcx: &mut VisualTestContext) {
    // The input scrolls to the line of the caret first, and only once that is
    // laid out to its row in the line.
    for _ in 0..2 {
        focused_input(vcx).update_in(vcx, |state, _, cx| {
            state.set_cursor_offset(state.value().len(), cx)
        });
        vcx.run_until_parked();
    }
}

/// Where the caret was painted.
fn caret(vcx: &mut VisualTestContext) -> Option<gpui::Bounds<gpui::Pixels>> {
    focused_input(vcx).read_with(vcx, |state, _| {
        let at = state.cursor();
        state.range_to_bounds(&(at..at))
    })
}

fn focused_input(vcx: &mut VisualTestContext) -> gpui::Entity<gpui_component::input::InputState> {
    vcx.update(|window, cx| window.focused_input(cx))
        .expect("the compose box has the focus")
}

fn set_shown(vcx: &mut VisualTestContext, rig: &Rig, shown: bool) {
    vcx.update(|_, cx| {
        rig.fixture.update(cx, |f, cx| {
            f.shown = shown;
            f.reinterpret();
            cx.notify();
        })
    });
    vcx.run_until_parked();
    rig.bounds.flush();
}

fn shown_text(vcx: &mut VisualTestContext) -> String {
    focused_input(vcx).read_with(vcx, |state, _| state.value().to_string())
}

/// The input's own undo, on what the person did in the box. How much it takes
/// depends on the clock, so the model follows the box. A redo must bring the
/// text again, except in a history that is `mixed`.
fn own_undo(
    vcx: &mut VisualTestContext,
    rig: &Rig,
    model: &mut Model,
    counts: &mut Counts,
) -> Result<(), String> {
    let mut count = |what| *counts.entry(what).or_default() += 1;
    let mut act = |undo: bool| {
        if undo {
            vcx.dispatch_action(gpui_component::input::Undo);
        } else {
            vcx.dispatch_action(gpui_component::input::Redo);
        }
        settle(vcx, rig);
        shown_text(vcx)
    };
    let before = model.boxed.clone();
    let after = act(true);
    model.history.own_undos += 1;
    if after != before {
        count("undo of what the person did");
        if model.history.mixed {
            count(REDO_LEFT_OUT);
        } else {
            count("redo that must bring the text again");
            if model.history.own_undos > 1 {
                count("the same after a second own undo of the input");
            }
            let back = act(false);
            if back != before {
                return Err(format!("redo gives {back:?}, not {before:?}"));
            }
            let again = act(true);
            if again != after {
                return Err(format!("undo gives {after:?}, and after a redo {again:?}"));
            }
        }
    }
    model.history.undone.push(after != before);
    if after != before {
        model.undone.push(Undone {
            text: before,
            moved: None,
        });
    }
    to_end(vcx);
    model.adopt(after, composes(vcx));
    Ok(())
}

/// The input's own redo, see `own_undo`.
fn own_redo(
    vcx: &mut VisualTestContext,
    rig: &Rig,
    model: &mut Model,
    counts: &mut Counts,
) -> Result<(), String> {
    vcx.dispatch_action(gpui_component::input::Redo);
    settle(vcx, rig);
    let after = shown_text(vcx);
    let undone = model.undone.pop();
    if model.history.mixed {
        *counts.entry(REDO_LEFT_OUT).or_default() += 1;
    } else {
        if undone.is_some() {
            *counts.entry("redo step after own undos").or_default() += 1;
        }
        let wanted = undone.map_or(model.boxed.clone(), |undone| undone.text);
        if after != wanted {
            return Err(format!("redo gives {after:?}, not {wanted:?}"));
        }
    }
    model.history.redo();
    to_end(vcx);
    model.adopt(after, composes(vcx));
    Ok(())
}

fn redo(
    vcx: &mut VisualTestContext,
    rig: &Rig,
    model: &mut Model,
    counts: &mut Counts,
) -> Result<(), String> {
    if !model.redo_move(counts) {
        return own_redo(vcx, rig, model, counts);
    }
    *counts.entry("redo of a text that is put back").or_default() += 1;
    vcx.dispatch_action(gpui_component::input::Redo);
    settle(vcx, rig);
    let shown = shown_text(vcx);
    if shown != model.boxed {
        return Err(format!("redo gives {shown:?}, not {:?}", model.boxed));
    }
    Ok(())
}

fn paste(vcx: &mut VisualTestContext, model: &mut Model, text: String) {
    model.type_text(&text);
    vcx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
    vcx.dispatch_action(gpui_component::input::Paste);
}

fn letters() -> impl Iterator<Item = char> {
    ('a'..='z').cycle()
}

/// One step on the model and on the real box. `outcomes` holds the answer of
/// each dispatch that has one.
fn apply(
    vcx: &mut VisualTestContext,
    rig: &Rig,
    model: &mut Model,
    outcomes: &mut BTreeMap<usize, Answer>,
    counts: &mut Counts,
    step: &Step,
) -> Result<(), String> {
    let mut release = |answer: Answer| {
        let index = rig
            .services
            .answer(answer)
            .ok_or("no dispatch waits for an answer")?;
        outcomes.insert(index, answer);
        Ok::<(), String>(())
    };
    match step {
        Step::Type(text) => {
            model.type_text(text);
            for c in text.chars() {
                let key = if c == ' ' {
                    "space".to_string()
                } else {
                    c.to_string()
                };
                vcx.simulate_keystrokes(&key);
            }
        }
        Step::Compose => {
            model.compose();
            focused_input(vcx).update_in(vcx, |state, window, cx| {
                state.replace_and_mark_text_in_range(None, &MARKED.to_string(), None, window, cx)
            });
        }
        Step::Lines(n) => {
            let lines: Vec<String> = letters().take(*n).map(String::from).collect();
            paste(vcx, model, lines.join("\n"));
        }
        Step::Paragraphs(n) => {
            let letters: Vec<char> = letters().take(n * 300).collect();
            let lines: Vec<String> = letters.chunks(300).map(String::from_iter).collect();
            paste(vcx, model, lines.join("\n"));
        }
        Step::LongLine(n) => paste(vcx, model, letters().take(*n).collect()),
        // An input method takes the backspace of a composition for itself.
        Step::Delete if model.composing => {}
        Step::Delete => {
            model.delete();
            vcx.simulate_keystrokes("backspace");
        }
        Step::Enter => {
            let sent = model.sent.len();
            model.enter(counts);
            press_enter(vcx);
            settle(vcx, rig);
            if model.sent.len() > sent {
                new_strip_in_sight(rig)?;
            }
        }
        Step::Click => {
            let sent = model.sent.len();
            model.enter(counts);
            click_button(vcx, rig, "input_box_submit", 0)?;
            settle(vcx, rig);
            if model.sent.len() > sent {
                *counts.entry("send with the button").or_default() += 1;
                new_strip_in_sight(rig)?;
            }
            focus_end(vcx, rig);
        }
        Step::Undo => {
            let back_by_itself = model
                .undos
                .last()
                .is_some_and(|last| last.before.is_empty());
            let after_dismissed = model.undos.iter().any(|undo| undo.entry.is_none());
            if let Some(wanted) = model.undo_move() {
                let what = if back_by_itself {
                    "undo of a refused text that came back by itself"
                } else {
                    "undo of a text that is put back"
                };
                *counts.entry(what).or_default() += 1;
                if after_dismissed {
                    *counts
                        .entry("undo after the redo of a dismissed message")
                        .or_default() += 1;
                }
                vcx.dispatch_action(gpui_component::input::Undo);
                settle(vcx, rig);
                caret_kept(vcx, wanted)?;
            } else {
                own_undo(vcx, rig, model, counts)?;
            }
        }
        Step::Redo => redo(vcx, rig, model, counts)?,
        Step::RedoAll => {
            let owed = model.undone.first().map(|first| first.text.clone());
            let moves = model.undone.iter().filter(|u| u.moved.is_some()).count();
            for (reached, what) in [
                (moves > 0, "redo to the end over a put back"),
                (moves > 1, "redo to the end over two put backs"),
                (
                    model.undone.len() > 2,
                    "redo to the end after three or more undos",
                ),
            ] {
                if reached {
                    *counts.entry(what).or_default() += 1;
                }
            }
            for _ in 0..model.undone.len() + 2 {
                redo(vcx, rig, model, counts)?;
            }
            let shown = shown_text(vcx);
            if let Some(owed) = owed.filter(|owed| !model.history.mixed && *owed != shown) {
                return Err(format!(
                    "redo to the end gives {shown:?}, and undo took {owed:?}"
                ));
            }
        }
        Step::Read => read_to_the_end(vcx, rig, counts)?,
        Step::Answer(answer) => {
            if model.on_its_way.is_some() {
                model.answer(*answer, counts);
                release(*answer)?;
            }
        }
        Step::LookUp(answer) => {
            if model.on_its_way.is_some() && !model.boxed.is_empty() {
                let text = painted(rig, |t| t == "input_box_text").remove(0);
                let start = caret(vcx);
                wheel(vcx, rig, &text, 100_000.0);
                // The box moves when a strip comes or goes, so the place is
                // the one inside the box.
                let place = |vcx: &mut VisualTestContext| {
                    let text = painted(rig, |t| t == "input_box_text").remove(0);
                    caret(vcx).map(|caret| f32::from(caret.top()) - text.y)
                };
                if caret(vcx) != start {
                    *counts
                        .entry("answer while the caret is scrolled away")
                        .or_default() += 1;
                }
                let before = place(vcx);
                model.answer(*answer, counts);
                release(*answer)?;
                settle(vcx, rig);
                settle(vcx, rig);
                let after = place(vcx);
                if before != after {
                    return Err(format!(
                        "the box scrolled by itself: {before:?} to {after:?}"
                    ));
                }
                to_end(vcx);
            }
        }
        Step::Blurred(answer) => {
            if model.on_its_way.is_some() {
                vcx.update(|window, cx| window.blur(cx));
                settle(vcx, rig);
                let back = model.free() && *answer == Answer::Refused;
                model.answer(*answer, counts);
                release(*answer)?;
                settle(vcx, rig);
                if back {
                    *counts
                        .entry("a text comes back while the focus is elsewhere")
                        .or_default() += 1;
                }
                let focused = vcx.update(|window, cx| window.focused(cx));
                focus_end(vcx, rig);
                if focused.is_some() {
                    return Err("the box takes the focus".into());
                }
            }
        }
        Step::Away(answer) => {
            // A composition ends with its view; its text stays.
            model.composing = false;
            model.undos.clear();
            model.undone.clear();
            model.history = InputHistory::default();
            set_shown(vcx, rig, false);
            rig.cache.write().unwrap().clear();
            vcx.run_until_parked();
            if let (Some(answer), Some(_)) = (answer, &model.on_its_way) {
                *counts.entry("answer while there is no view").or_default() += 1;
                model.answer(*answer, counts);
                release(*answer)?;
                settle(vcx, rig);
            }
            model.view_built_during_send = true;
            set_shown(vcx, rig, true);
            focus_end(vcx, rig);
        }
        Step::PutBack(n) => {
            if let Some(button) = model.put_back(*n, counts) {
                click_button(vcx, rig, "send_put_back", button)?;
            }
        }
        Step::PutBackAtStart(n) => {
            let old = model.boxed.len();
            // The caret of a composition is at its end.
            let caret = if model.composing { old } else { 0 };
            if let Some(button) = model.put_back(*n, counts) {
                focused_input(vcx)
                    .update_in(vcx, |state, _, cx| state.set_cursor_offset(caret, cx));
                model.undos.last_mut().expect("a put back is a move").caret = caret;
                click_button(vcx, rig, "send_put_back", button)?;
                settle(vcx, rig);
                caret_kept(vcx, model.boxed.len() - old + caret)?;
            }
        }
        Step::Dismiss(n) => {
            if let Some(button) = model.dismiss(*n) {
                click_button(vcx, rig, "send_dismiss", button)?;
            }
        }
    }
    settle(vcx, rig);
    Ok(())
}

/// The state line of the message that was just sent.
fn new_strip_in_sight(rig: &Rig) -> Result<(), String> {
    let strips = painted(rig, |t| t == "send_status_sending");
    let strip = strips
        .first()
        .ok_or("the message on its way has no strip")?;
    let layout = strip.clip.layout;
    if strip.y > layout.y + 0.5 || strip.height + 0.5 < layout.height.min(LINE) {
        return Err(format!("the new strip is out of sight: {:?}", strip.clip));
    }
    Ok(())
}

fn read_to_the_end(
    vcx: &mut VisualTestContext,
    rig: &Rig,
    counts: &mut Counts,
) -> Result<(), String> {
    let texts = painted(rig, |t| t == "send_text");
    let [text] = &texts[..] else {
        return Ok(());
    };
    if whole(text) {
        return Ok(());
    }
    *counts.entry("a long strip is read to its end").or_default() += 1;
    wheel(vcx, rig, text, -100_000.0);
    let end = painted(rig, |t| t == "send_text").remove(0);
    let wrong = hidden_buttons(rig);
    wheel(vcx, rig, text, 100_000.0);
    if (end.y + end.height - bottom(&end)).abs() > 1.0 || end.height < 1.0 {
        return Err(format!(
            "the end of the text is out of reach: {:?}",
            end.clip
        ));
    }
    wrong.map_or(Ok(()), Err)
}

fn hidden_buttons(rig: &Rig) -> Option<String> {
    painted(rig, |t| t == "send_put_back" || t == "send_dismiss")
        .into_iter()
        .find(|button| !whole(button))
        .map(|button| {
            format!(
                "`{}` is out of sight: {:?}",
                button.widget_type, button.clip
            )
        })
}

/// The height of one drawn line of the small text in a strip, rounded up.
const LINE: f32 = 20.0;

/// What is wrong with the places of the box and its strips.
fn misplaced(
    vcx: &mut VisualTestContext,
    rig: &Rig,
    model: &Model,
    counts: &mut Counts,
) -> Vec<String> {
    let mut wrong = Vec::new();
    let mut count = |what| *counts.entry(what).or_default() += 1;
    let window = vcx.update(|window, _| f32::from(window.viewport_size().height));
    let text = painted(rig, |t| t == "input_box_text").remove(0);
    let submit = painted(rig, |t| t == "input_box_submit").remove(0);
    for place in [&text, &submit] {
        if !whole(place) || place.height < LINE {
            wrong.push(format!(
                "`{}` is not whole in the window of {window}: {:?}",
                place.widget_type, place.clip
            ));
        }
    }

    match caret(vcx) {
        Some(caret)
            if f32::from(caret.top()) >= text.y - 1.0
                && f32::from(caret.bottom()) <= text.y + text.height + 1.0 => {}
        caret => wrong.push(format!(
            "the caret is at {caret:?}, the box at {:?}",
            text.clip
        )),
    }
    if model.boxed.lines().count() > 8 {
        count("caret in a text longer than the box");
    }

    let strips = painted(rig, |t| t.starts_with("send_status"));
    let texts = painted(rig, |t| t == "send_text");
    let Some(first) = strips.first() else {
        return wrong;
    };
    if window < 600.0 {
        count("a strip in a window under 600 px");
    }
    for (strip, text) in strips.iter().zip(&texts) {
        let shown = strip.displayed_text.as_deref().expect("a strip has a text");
        if text.clip.layout.height > 6.0 * LINE {
            match &*strip.widget_type {
                "send_status_sending" => count("more than six lines on their way"),
                "send_status_refused" => count("more than six lines refused"),
                "send_status_unconfirmed" => count("more than six lines not confirmed"),
                _ => {}
            }
        }
        if shown.lines().any(|line| line.len() >= 200) {
            count("a long line without a break in a strip");
        }
    }
    let seen: f32 = strips.iter().map(|strip| strip.height).sum();
    if seen > window / 3.0 + 1.0 {
        wrong.push(format!("the strips take {seen} of {window}"));
    }
    if strips.iter().any(|strip| !whole(strip)) {
        count("more strips than fit");
    }
    if let ([strip], [text]) = (&strips[..], &texts[..]) {
        if !whole(strip) {
            wrong.push(format!("the only strip is cut off: {:?}", first.clip));
        }
        wrong.extend(hidden_buttons(rig));
        if text.height > 6.0 * LINE {
            wrong.push(format!("the strip shows {} of its text", text.height));
        }
        let fits = strip.height - text.height + text.clip.layout.height <= window / 3.0;
        let lines = (text.clip.layout.height / LINE).round() as usize;
        if lines <= 6 && fits {
            if lines == 6 {
                count("six lines in a strip, whole");
            }
            if !whole(text) {
                wrong.push(format!("{lines} lines are cut off: {:?}", text.clip));
            }
        }
    }
    wrong
}

/// Everything that is wrong with the real box after a step.
fn violations(
    vcx: &mut VisualTestContext,
    rig: &Rig,
    model: &Model,
    outcomes: &BTreeMap<usize, Answer>,
) -> Vec<String> {
    let mut wrong = Vec::new();
    let boxed = draft(rig).expect("the box has a draft");
    let on_screen = shown_text(vcx);
    let strips = painted_strips(rig);
    let dispatched = rig.services.dispatched();
    let sent: Vec<String> = dispatched
        .iter()
        .map(|intent| match intent.params.get("content") {
            Some(Value::String(text)) => text.clone(),
            other => panic!("a send carries its text, got {other:?}"),
        })
        .collect();

    // Independent of the model's idea of WHERE a letter is.
    let mut places = on_screen.clone();
    for (index, text) in sent.iter().enumerate() {
        if matches!(outcomes.get(&index), None | Some(Answer::Proven)) {
            places.push_str(text);
        }
    }
    for (_, text) in strips.iter().filter(|(t, _)| t != "send_status_sending") {
        let (_headline, rest) = text.split_once('\n').expect("a strip has two lines");
        // The provider's words would stand in for a letter that is gone.
        places.push_str(&rest.replace(FAILURE_TEXT, "").replace(UNPROVEN_TEXT, ""));
    }
    let mut places: Vec<char> = places.chars().collect();
    let mut lost = String::new();
    for letter in &model.letters {
        match places.iter().position(|c| c == letter) {
            Some(at) => drop(places.swap_remove(at)),
            None => lost.push(*letter),
        }
    }
    if !lost.is_empty() {
        wrong.push(format!("typed letters that are nowhere: {lost:?}"));
    }

    if on_screen != model.boxed {
        wrong.push(format!(
            "the box shows {on_screen:?}, not {:?}",
            model.boxed
        ));
    }
    if boxed != on_screen {
        wrong.push(format!("the node holds {boxed:?}, the box {on_screen:?}"));
    }
    let expected_sent: Vec<&String> = model.sent.iter().map(|m| &m.text).collect();
    if !sent.iter().eq(expected_sent.iter().copied()) {
        wrong.push(format!("sent {sent:?}, not {expected_sent:?}"));
    } else {
        let ids: Vec<String> = dispatched.iter().map(compose_id_of).collect();
        for (i, a) in model.sent.iter().enumerate() {
            for (j, b) in model.sent.iter().enumerate().skip(i + 1) {
                if (ids[i] == ids[j]) != (a.id == b.id) {
                    wrong.push(format!(
                        "sends {i} {:?} and {j} {:?}: same id is {}, must be {}",
                        a.text,
                        b.text,
                        ids[i] == ids[j],
                        a.id == b.id
                    ));
                }
            }
        }
    }
    let expected = model.strips();
    if strips != expected {
        wrong.push(format!("the strips are {strips:?}, not {expected:?}"));
    }
    wrong
}

/// Run one sequence to its end and report every step that went wrong.
fn run_case(
    cx: &mut TestAppContext,
    height: f32,
    steps: &[Step],
    counts: &mut Counts,
) -> Result<(), String> {
    let (rig, vcx) = mount(cx);
    vcx.simulate_resize(gpui::size(px(1000.0), px(height)));
    settle(vcx, &rig);
    rig.services.hold_answers();
    focus_end(vcx, &rig);
    let mut model = Model::default();
    let mut outcomes = BTreeMap::new();
    let mut report = Vec::new();
    // The last send gets an answer too, so that no case ends in the middle, and
    // each case ends with all that redo owes.
    let last = [Step::Answer(Answer::Proven), Step::RedoAll];
    for (n, step) in steps.iter().chain(&last).enumerate() {
        let applied = apply(vcx, &rig, &mut model, &mut outcomes, counts, step);
        model.follow_wait(step, counts);
        report.extend(
            applied
                .err()
                .into_iter()
                .chain(violations(vcx, &rig, &model, &outcomes))
                .chain(misplaced(vcx, &rig, &model, counts))
                .map(|wrong| format!("  after step {n} {step:?}: {wrong}")),
        );
    }
    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    if report.is_empty() {
        Ok(())
    } else {
        report.insert(0, format!("  window height {height}"));
        Err(report.join("\n"))
    }
}

const DRAWN_CASES: u32 = 96;

/// PRIMARY (typing during a send). Whatever a person types, sends, puts back
/// and dismisses, and whenever each answer comes: no letter is lost, each
/// message goes out once with the text that was in the box at Enter, and the
/// box is touched only by the person or by a text that comes back into an empty
/// box. Undo and redo take such a text out and in again. However long the
/// texts are, the box and its caret stay in the window.
#[gpui::test]
fn typed_text_outlives_every_answer(cx: &mut TestAppContext) {
    let mut failed = Vec::new();
    for (name, steps) in static_examples() {
        if let Err(report) = run_case(cx, 1080.0, &steps, &mut Counts::new()) {
            failed.push(format!("{name}\n{report}"));
        }
    }
    assert!(failed.is_empty(), "fixed cases:\n{}", failed.join("\n"));
    drawn_cases(cx);
}

/// The same property on as many cases again: one test with all of them comes
/// too near to the time limit of a test on a busy machine.
#[gpui::test]
fn typed_text_outlives_every_answer_more_cases(cx: &mut TestAppContext) {
    drawn_cases(cx);
}

fn drawn_cases(cx: &mut TestAppContext) {
    let cx = RefCell::new(cx);
    let counts = RefCell::new(Counts::new());
    TestRunner::new(Config {
        cases: DRAWN_CASES,
        failure_persistence: None,
        ..Config::default()
    })
    .run(&case(), |(height, steps)| {
        run_case(
            &mut cx.borrow_mut(),
            height,
            &steps,
            &mut counts.borrow_mut(),
        )
        .map_err(TestCaseError::fail)
    })
    .unwrap_or_else(|e| panic!("{e}"));

    let counts = counts.into_inner();
    for what in SITUATIONS {
        println!("{:>5}  {what}", counts.get(what).copied().unwrap_or(0));
    }
    let never: Vec<_> = SITUATIONS
        .iter()
        .filter(|what| !counts.contains_key(*what))
        .collect();
    assert!(never.is_empty(), "no drawn case reached {never:?}");
}
