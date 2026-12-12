//! Windowed regression for "closing quick-open never returns keyboard focus"
//! (dogfood P1, bugfunnel `2026-09-03-closing-quick-open-never-returns-\
//! keyboard-focus`).
//!
//! `cmd+k` moves window focus to the modal's own text input. The
//! editor→window focus bridge (`editor_view::spawn_focus_binding`) is deduped
//! on the `focused_block` signal, and closing the overlay does not move that
//! signal — so unless `close` hands focus back, the window is left focusing a
//! widget that is no longer rendered while the engine still reports a focused
//! block. Every following keystroke is dropped.
//!
//! Every dismissal rung makes two independent assertions, so a fix that only
//! satisfies the oracle cannot pass:
//!   * `inv-window-focus-matches-engine-focus` is RUN against the live window
//!     (the composed windowed oracle for exactly this divergence) — against the
//!     live app that invariant reports `skipped` because the MCP snapshot hosts
//!     only `SutBackend`, so the windowed tier is the only place it can measure
//!     this sequence.
//!   * a typed character is dispatched and must be CONSUMED — the user-visible
//!     effect the driver reports as "dropped all N keystroke(s)".
//!
//! Three dismissal rungs, because `close` is the shared chokepoint but the
//! focus DESTINATION differs per path: Escape and click-away hand focus back
//! to the row that had it, Enter navigates away and the row unmounts.
//!
//! Rung: the windowed `SimUserDriver` (TestPlatform, real gpui action dispatch
//! and real focus handles). No headless rung reaches gpui window focus.

use std::sync::Arc;
use std::time::Duration;

use gpui::AssetSource;
use gpui::HeadlessAppContext;
use holon_api::EntityUri;
use holon_api::Key;
use holon_api::KeyChord;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveEngine;
use holon_frontend::user_driver::UserDriver;
use holon_gpui::RebindHandle;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::launch_holon_window_rebindable;
use holon_gpui::navigation_state::NavigationState;
use holon_gpui::window_key_bindings;
use holon_integration_tests::pbt::composed::invariants::window_focus;
use holon_integration_tests::pbt::window_slice::builders::compose_windowed_sut;
use holon_integration_tests::pbt::window_slice::seed::CHORD_TARGET_ID;
use holon_integration_tests::pbt::window_slice::seed::graft_chord_target_row;
use holon_integration_tests::test_environment::TestEnvironment;
use holon_pbt_core::ComponentSet;
use holon_pbt_core::composition::CapMap;
use holon_pbt_core::composition::run_selected;
use holon_pbt_core::invariant::InvariantResult;
use pbt_harness::sim_windowed_replay::SimUserDriver;

use crate::pbt_harness;
use crate::pbt_harness::settle::HANG_DEADLINE;
use crate::pbt_harness::settle::poll_until;
use crate::pbt_harness::settle::settle_window;
use crate::pbt_harness::windowed_wide::SETTLE_DEADLINE;

const FOCUS_INVARIANT: &str = "inv-window-focus-matches-engine-focus";

fn real_text_system() -> Arc<dyn gpui::PlatformTextSystem> {
    gpui_platform::current_text_system()
}

fn settle_frame(
    app: &HeadlessAppContext,
    bounds: &BoundsRegistry,
    runtime: &tokio::runtime::Runtime,
    env: &TestEnvironment,
) {
    let engine = env
        .reactive_engine
        .get()
        .expect("reactive engine after start_app");
    settle_window(
        app,
        bounds,
        engine.ui_watermark(),
        &mut || runtime.block_on(env.settle()),
        HANG_DEADLINE,
    )
    .unwrap_or_else(|e| panic!("window settle: {e}"));
}

/// The chord the app publishes for `action`, in the wire vocabulary
/// `send_key_chord` speaks.
fn published_chord(action: &str) -> KeyChord {
    let row = window_key_bindings()
        .into_iter()
        .find(|r| r.action == action)
        .unwrap_or_else(|| panic!("no window chord published for {action:?}"));
    let keys: Vec<Key> = row
        .chord
        .split('-')
        .map(|seg| {
            seg.parse::<Key>()
                .unwrap_or_else(|e| panic!("chord {:?} segment {seg:?}: {e}", row.chord))
        })
        .collect();
    KeyChord::new(&keys)
}

/// Run ONLY the window/engine focus-coherence invariant over the live window's
/// composed `CapMap` and return its outcome. Panics only when the invariant is
/// DESELECTED — that would mean the windowed CapMap stopped supplying the caps
/// the oracle needs, which is a harness break, not a product verdict.
async fn focus_invariant_outcome(
    geometry: Box<dyn GeometryProvider>,
    engine: Arc<ReactiveEngine>,
    driver: Arc<dyn UserDriver>,
) -> InvariantResult {
    let sut_caps = compose_windowed_sut(&ComponentSet::full_gpui(), geometry, engine, driver);
    // The invariant declares no reference capability — it compares the SUT
    // against itself — so an empty ref map selects it and nothing else.
    let registry = vec![window_focus::wire()];
    let report = run_selected(&registry, &sut_caps, &CapMap::new()).await;
    report
        .ran
        .iter()
        .find(|(id, _)| id.0 == FOCUS_INVARIANT)
        .map(|(_, r)| r.clone())
        .unwrap_or_else(|| {
            panic!(
                "{FOCUS_INVARIANT} was DESELECTED from the windowed CapMap (deselected: {:?})",
                report.deselected.iter().map(|d| d.0).collect::<Vec<_>>(),
            )
        })
}

/// One booted TestPlatform window over a real engine, with the chord-target row
/// grafted and painted. `app` is boxed because `SimUserDriver` keeps a raw
/// pointer to it — the fixture must be movable without moving the app.
struct Fixture {
    app: Box<HeadlessAppContext>,
    runtime: Arc<tokio::runtime::Runtime>,
    engine: Arc<ReactiveEngine>,
    bounds: BoundsRegistry,
    driver: Arc<SimUserDriver>,
    rebind: RebindHandle,
    target: EntityUri,
    target_element: String,
    root_id: EntityUri,
    /// Owns the temp vault + backend for the window's lifetime.
    _env: TestEnvironment,
}

impl Fixture {
    /// The ordinary fixture: no editor-cell registry, the leg the GPUI app
    /// runs (D113.a), so keystrokes commit through the on-blur funnel.
    fn boot(window_name: &str) -> Self {
        Self::boot_inner(window_name, false)
    }

    /// For the two cases whose subject IS the cell leg: the slot's newborn is
    /// created in-process through the registry on the first keystroke.
    fn boot_with_cell_registry(window_name: &str) -> Self {
        Self::boot_inner(window_name, true)
    }

    fn boot_inner(window_name: &str, cell_registry: bool) -> Self {
        let text_system = real_text_system();
        let assets: Arc<dyn AssetSource> = Arc::new(());
        let mut app = Box::new(HeadlessAppContext::with_platform(
            text_system,
            assets,
            gpui_platform::current_headless_renderer,
        ));

        // The projector closes a keystroke's root on a worker: bind the workers
        // to the test's scope so a span collector sees that close.
        let scope = holon_integration_tests::test_tracing::ensure_test_scope();
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder.enable_all();
        holon_integration_tests::test_tracing::attach_scope_to_runtime(&mut builder, scope);
        let runtime = Arc::new(builder.build().expect("tokio runtime"));
        let env = runtime.block_on(async { TestEnvironment::new(runtime.clone()).unwrap() });
        if cell_registry {
            env.enable_block_cell_registry();
        }
        runtime.block_on(async { env.start_app(true).await.expect("start_app") });
        runtime
            .block_on(graft_chord_target_row(&env))
            .expect("graft the chord target row");

        let session = env.session_arc();
        let engine = env
            .reactive_engine
            .get()
            .cloned()
            .expect("reactive engine after start_app");
        let debug_services = env.debug_services().cloned().expect("debug services");

        let bounds = BoundsRegistry::new();
        let nav = NavigationState::new();
        let rebind = app
            .update(|cx| {
                launch_holon_window_rebindable(
                    session.clone(),
                    engine.clone(),
                    runtime.handle().clone(),
                    nav,
                    bounds.clone(),
                    Some(debug_services.clone()),
                    None,
                    None,
                    window_name,
                    cx,
                )
            })
            .expect("window opened");

        let target_element = format!("block:{CHORD_TARGET_ID}");
        settle_frame(&app, &bounds, &runtime, &env);
        let painted = bounds
            .all_elements()
            .iter()
            .any(|(_, info)| info.entity_id.as_deref() == Some(target_element.as_str()));
        assert!(
            painted,
            "boot precondition: the target row must paint before quick-open is opened"
        );

        let interaction_tx = debug_services
            .interaction_tx
            .get()
            .expect("interaction_tx set by the window interaction pump")
            .clone();
        // SAFETY: `app` is boxed and outlives the driver, and stays on this
        // (gpui) thread.
        let driver = Arc::new(SimUserDriver::new(
            &*app,
            rebind.window(),
            bounds.clone(),
            engine.clone(),
            runtime.handle().clone(),
            interaction_tx,
        ));

        // ALLOW(entity_uri_from_raw): the seed grafts this bare id; schemed
        // here.
        let target = EntityUri::from_raw(CHORD_TARGET_ID);
        let root_id = holon_api::root_layout_block_uri();
        Self {
            app,
            runtime,
            engine,
            bounds,
            driver,
            rebind,
            target,
            target_element,
            root_id,
            _env: env,
        }
    }

    fn settle(&mut self) {
        settle_frame(&self.app, &self.bounds, &self.runtime, &self._env);
    }

    /// Which entities hold window focus in the committed frame, as the composed
    /// oracle reads them.
    fn window_focused(&self) -> Vec<String> {
        self.bounds
            .all_elements()
            .into_iter()
            .filter(|(_, info)| info.focused == Some(true))
            .filter_map(|(_, info)| info.entity_id.as_deref().map(str::to_string))
            .collect()
    }

    /// `(entity, widget_type, focused)` for every painted element that names an
    /// entity — the diagnostic a focus assertion needs to say WHY it failed.
    fn painted_entities(&self) -> Vec<(String, String, Option<bool>)> {
        self.bounds
            .all_elements()
            .into_iter()
            .filter_map(|(_, info)| {
                info.entity_id.as_deref().map(|e| {
                    (
                        e.to_string(),
                        info.widget_type.as_ref().to_string(),
                        info.focused,
                    )
                })
            })
            .collect()
    }

    fn modal_open(&mut self) -> bool {
        let rebind = &self.rebind;
        self.app.update(|cx| rebind.search_modal_open(cx))
    }

    /// Seat both focus authorities on the chord-target row and prove it.
    fn focus_target_row(&mut self) {
        self.engine.set_focus_with_caret(self.target.clone(), 0);
        self.settle();
        assert_eq!(
            self.window_focused(),
            vec![self.target_element.clone()],
            "baseline: the focused row's editor must hold window focus before cmd+k"
        );
    }

    /// Press the published `open_search` chord into the focused row.
    fn open_quick_open_from_row(&mut self) {
        let chord = published_chord("open_search");
        let root_tree = self.engine.snapshot_reactive(&self.root_id);
        self.runtime
            .block_on(self.driver.send_key_chord(
                &self.root_id,
                &root_tree,
                &self.target,
                &chord,
                Default::default(),
            ))
            .expect("cmd+k pressed into the focused row");
        self.settle();
        assert!(self.modal_open(), "cmd+k must open the quick-open modal");
    }

    fn focus_invariant(&self, context: &str) -> InvariantResult {
        let outcome = self.runtime.block_on(focus_invariant_outcome(
            Box::new(self.bounds.clone()),
            self.engine.clone(),
            self.driver.clone() as Arc<dyn UserDriver>,
        ));
        assert!(
            !matches!(outcome, InvariantResult::Fail(_)),
            "[{context}] {FOCUS_INVARIANT}: {outcome:?}"
        );
        outcome
    }

    /// Whether the window consumes a raw character within `deadline`.
    fn keystroke_lands(&self, key: &str, deadline: Duration) -> bool {
        self.runtime
            .block_on(
                self.driver
                    .send_raw_keystroke_until_handled(key, &[], deadline),
            )
            .is_ok()
    }

    /// `(id, content)` of every child row of `parent`, in `sort_key` order.
    /// The birth oracle: navigation must add none, the first keystroke
    /// exactly one.
    fn children_of(&self, parent: &str) -> Vec<(String, String)> {
        let sql = format!(
            "SELECT id, content FROM block_raw WHERE parent_id = '{parent}' ORDER BY sort_key"
        );
        self.runtime
            .block_on(self._env.query_sql(&sql))
            .expect("read the destination's children")
            .iter()
            .map(|row| {
                let id = row
                    .get("id")
                    .and_then(|v| v.as_string())
                    .expect("block_raw.id is text")
                    .to_string();
                let content = row
                    .get("content")
                    .and_then(|v| v.as_string())
                    .unwrap_or_default()
                    .to_string();
                (id, content)
            })
            .collect()
    }

    fn shutdown(mut self) {
        drop(self.driver);
        drop(self.rebind);
        self.app.update(|cx| cx.shutdown());
        self.app.run_until_parked();
        std::mem::forget(self.app);
        std::mem::forget(self._env);
    }
}

/// Escape: the overlay closes and the row that had the caret gets it back.
///
/// `Skipped` is not a pass on this path. Against the live app the oracle
/// reports `skipped` (the MCP snapshot hosts only `SutBackend`), which is how
/// the defect stayed invisible; the windowed tier must MEASURE it.
#[test]
fn closing_quick_open_hands_keyboard_focus_back() {
    let mut f = Fixture::boot("Holon-TestPlatform-QuickOpenFocus");
    f.focus_target_row();
    f.open_quick_open_from_row();

    // Raw keystroke, not `send_key_chord`: the modal holds window focus, so a
    // chord press would block on the row's focus barrier instead of reaching
    // the overlay's key handler.
    f.runtime
        .block_on(f.driver.send_raw_keystroke("escape", &[]))
        .expect("escape pressed into the open overlay");
    f.settle();
    assert!(!f.modal_open(), "escape must close the quick-open modal");

    let outcome = f.focus_invariant("after escape closed quick-open");
    assert!(
        matches!(outcome, InvariantResult::Ok),
        "after escape {FOCUS_INVARIANT} must measure and pass, got {outcome:?}"
    );
    assert_eq!(
        f.window_focused(),
        vec![f.target_element.clone()],
        "after escape the previously-focused row's editor must hold window focus again"
    );
    assert!(
        f.keystroke_lands("x", Duration::from_secs(5)),
        "a character typed after escape must land in the restored editor"
    );
    f.shutdown();
}

/// Click-away: a real mouse-down outside the panel dismisses the overlay
/// through `on_mouse_down_out`, and it must hand focus back exactly like
/// Escape. Separate rung because the gesture reaches `close` through a
/// different handler.
#[test]
fn clicking_away_from_quick_open_hands_keyboard_focus_back() {
    let mut f = Fixture::boot("Holon-TestPlatform-QuickOpenClickAway");
    f.focus_target_row();
    f.open_quick_open_from_row();

    // Top-left corner: the panel is centred, `max_w` 640 and `pt` 80, so this
    // point belongs to the dimmed backdrop and to no tracked entity.
    f.driver.click_point(5.0, 5.0);
    f.settle();
    assert!(
        !f.modal_open(),
        "a mouse-down outside the panel must close the quick-open modal"
    );

    let outcome = f.focus_invariant("after click-away closed quick-open");
    assert!(
        matches!(outcome, InvariantResult::Ok),
        "after click-away {FOCUS_INVARIANT} must measure and pass, got {outcome:?}"
    );
    assert_eq!(
        f.window_focused(),
        vec![f.target_element.clone()],
        "after click-away the previously-focused row's editor must hold window focus again"
    );
    assert!(
        f.keystroke_lands("q", Duration::from_secs(5)),
        "a character typed after click-away must land in the restored editor"
    );
    f.shutdown();
}

/// The destination's creation slot, which is the only editable row an EMPTY
/// destination has. `chord-target` is grafted childless on purpose.
fn destination_slot() -> String {
    // ALLOW(entity_uri_from_raw): the seed grafts this bare id; schemed here.
    holon_frontend::row_origin::RowOrigin::creation_placeholder_id(&EntityUri::from_raw(
        CHORD_TARGET_ID,
    ))
}

/// Enter on a hit navigates, so the row that held the caret UNMOUNTS and the
/// destination becomes the main region's view root. The destination itself
/// renders through the editor-less `page_title` variant, so seating the caret
/// on it would leave the keyboard dead — D97.a seats it on the destination's
/// first editable row instead.
///
/// This destination is empty, so that row is its creation SLOT: it takes the
/// caret without being born, and the first keystroke births through
/// `caret_block_for_edit`. Both halves are measured here — the seat (engine
/// focus, window focus, the oracle reaching `Ok`) and the birth (exactly one
/// real child, carrying the typed character) — because a seat that mounts no
/// live editor is indistinguishable from the bug it replaces.
#[test]
fn enter_navigating_out_of_quick_open_seats_a_caret() {
    let mut f = Fixture::boot("Holon-TestPlatform-QuickOpenEnter");
    f.focus_target_row();
    f.open_quick_open_from_row();

    for ch in "chord".chars() {
        f.runtime
            .block_on(f.driver.send_raw_keystroke(&ch.to_string(), &[]))
            .expect("query characters must reach the overlay's input");
    }
    f.settle();
    f.runtime
        .block_on(f.driver.send_raw_keystroke("enter", &[]))
        .expect("enter must be consumed by the overlay's key handler");
    f.settle();

    assert!(
        !f.modal_open(),
        "enter on a hit must close the quick-open modal"
    );
    let slot = destination_slot();
    assert_eq!(
        f.engine.focused_block().map(|u| u.to_string()),
        Some(slot.clone()),
        "enter must seat the caret on the empty destination's creation slot, not on the \
         destination itself (which renders no editor)"
    );
    assert_eq!(
        f.window_focused(),
        vec![slot.clone()],
        "the seated row's editor must hold WINDOW focus too, else the keyboard is dead \
         despite the engine reporting a caret. Painted: {:?}",
        f.painted_entities()
    );
    let outcome = f.focus_invariant("after enter navigated out of quick-open");
    assert!(
        matches!(outcome, InvariantResult::Ok),
        "the destination now has a mounted editor, so {FOCUS_INVARIANT} must MEASURE and \
         pass rather than skip; got {outcome:?}"
    );
    assert_eq!(
        f.children_of(&f.target.to_string()),
        Vec::<(String, String)>::new(),
        "navigation alone must create nothing"
    );

    assert!(
        f.keystroke_lands("v", Duration::from_secs(5)),
        "a character typed straight after the jump must land in the seated editor"
    );
    f.settle();
    let born = f.children_of(&f.target.to_string());
    assert_eq!(
        born.len(),
        1,
        "the first keystroke must birth EXACTLY one block under the destination, got {born:?}"
    );
    assert_eq!(
        born[0].1, "v",
        "the newborn must carry the typed character, got {born:?}"
    );
    f.shutdown();
}

/// The slot caret must not leak a blank block: jumping into an empty page and
/// then navigating away again — without typing — leaves the store exactly as
/// it was. This is the half a "birth on focus" implementation gets wrong, and
/// a blank newborn survives into the org write-back as an empty headline.
#[test]
fn a_jump_into_an_empty_page_left_again_births_nothing() {
    let mut f = Fixture::boot("Holon-TestPlatform-QuickOpenNoBirth");
    f.focus_target_row();
    f.open_quick_open_from_row();

    for ch in "chord".chars() {
        f.runtime
            .block_on(f.driver.send_raw_keystroke(&ch.to_string(), &[]))
            .expect("query characters must reach the overlay's input");
    }
    f.settle();
    f.runtime
        .block_on(f.driver.send_raw_keystroke("enter", &[]))
        .expect("enter must be consumed by the overlay's key handler");
    f.settle();
    assert_eq!(
        f.engine.focused_block().map(|u| u.to_string()),
        Some(destination_slot()),
        "the jump must seat the slot caret, else this rung proves nothing"
    );

    let before = f.runtime.block_on(f._env.non_page_block_rows()).len();

    f.runtime
        .block_on(async {
            f.engine
                .dispatch_intent_sync(holon_frontend::operations::OperationIntent::new(
                    "navigation".into(),
                    "go_home".to_string(),
                    [(
                        "region".to_string(),
                        holon_api::Value::String("main".into()),
                    )]
                    .into_iter()
                    .collect(),
                ))
                .await
        })
        .expect("navigate the main region away from the empty destination");
    f.settle();

    let after = f.runtime.block_on(f._env.non_page_block_rows()).len();
    assert_eq!(
        before, after,
        "leaving an empty destination the user never typed into must leave the block count \
         alone; a blank newborn here becomes an empty org headline on write-back"
    );
    f.shutdown();
}

/// Opening and closing quick-open with NO focused editor must be
/// keystroke-neutral: it neither grants focus the user never asked for nor
/// leaves a zombie behind. On a fresh window nothing is focused and a raw
/// character is already unconsumed — the overlay round-trip must not change
/// that verdict in either direction.
#[test]
fn quick_open_round_trip_without_a_focused_editor_is_neutral() {
    let mut f = Fixture::boot("Holon-TestPlatform-QuickOpenNoFocus");
    assert_eq!(
        f.engine.focused_block(),
        None,
        "fresh window: no engine focus"
    );
    let before = f.keystroke_lands("w", Duration::from_secs(3));

    f.runtime
        .block_on(f.driver.send_raw_keystroke("k", &["cmd"]))
        .expect("cmd+k must open quick-open even with nothing focused");
    f.settle();
    assert!(f.modal_open(), "cmd+k must open the quick-open modal");
    f.runtime
        .block_on(f.driver.send_raw_keystroke("escape", &[]))
        .expect("escape pressed into the open overlay");
    f.settle();
    assert!(!f.modal_open(), "escape must close the quick-open modal");

    assert_eq!(
        f.engine.focused_block(),
        None,
        "the round trip moved engine focus"
    );
    assert!(
        f.window_focused().is_empty(),
        "the round trip left a window-focused editor: {:?}",
        f.window_focused()
    );
    f.focus_invariant("after escape with nothing focused");
    let after = f.keystroke_lands("y", Duration::from_secs(3));
    assert_eq!(
        before, after,
        "the overlay round trip changed whether a keystroke lands"
    );
    f.shutdown();
}

/// Typing into a creation slot creates the node BEFORE the character is
/// written, and the SQL row follows.
///
/// D112: the birth and the write were two independent `tokio::spawn`s, so the
/// character could reach the store before the node existed. On this leg the
/// write goes through the Loro cell, which resolves the node in the tree and
/// errors loudly when it is absent (`block_cell_registry.rs:150-152`) — and the
/// dispatcher never sees it, so no gate on the execute path could order it.
///
/// ONE character on purpose. The two-character case below belongs to a
/// different, older defect and would confound this one.
#[test]
fn typing_into_a_slot_creates_the_node_before_the_write() {
    // Opened BEFORE the SUT boots: the collector attributes spans per test
    // scope and installs its layer on first use, so one reached for afterwards
    // captures nothing and reading without a scope is a hard error.
    let _scope = holon_integration_tests::test_tracing::begin_test_scope();
    let spans = holon_integration_tests::test_tracing::SpanCollector::global();

    let mut f = Fixture::boot_with_cell_registry("Holon-TestPlatform-SlotBirthIsATextEdit");
    f.focus_target_row();
    f.open_quick_open_from_row();

    for ch in "chord".chars() {
        f.runtime
            .block_on(f.driver.send_raw_keystroke(&ch.to_string(), &[]))
            .expect("query characters must reach the overlay's input");
    }
    f.settle();
    f.runtime
        .block_on(f.driver.send_raw_keystroke("enter", &[]))
        .expect("enter must be consumed by the overlay's key handler");
    f.settle();

    assert_eq!(
        f.engine.focused_block().map(|u| u.to_string()),
        Some(destination_slot()),
        "the jump must seat the caret on the empty destination's creation slot, else this \
         rung proves nothing"
    );
    assert_eq!(
        f.children_of(&f.target.to_string()),
        Vec::<(String, String)>::new(),
        "seating alone must create nothing — the node appears with the first character"
    );

    // The premise assertion below names a boot that never warmed: without it,
    // an unpainted destination reaches the 5 s wait and reports as a product
    // failure. The wait stays; the assertion guards it.
    //
    // One failure in nine runs under load has been observed here, with
    // `keystroke_lands` false at that wait. Its cause is NOT established.
    // The ORDERING observable, not just the end state: no `block.create` may be
    // DISPATCHED at all. The node must come from the cell registry on the
    // keystroke's own path, so a create reaching the dispatcher means the
    // detached spawn is back and the content assertion below would be passing
    // only by winning a race.
    //
    // Read from the harness's own span collector rather than the frontend's
    // dispatch journal: the detached create called the session directly and
    // recorded no intent, so a journal-only assertion could not see the very
    // spawn this forbids.
    //
    // Reset here so the window is the TYPING, not the whole test: the fixture's
    // own seeding grafts its rows with ordinary `block.create` dispatches, and
    // those are not what this forbids.
    spans.reset();

    assert!(
        f.painted_entities()
            .iter()
            .any(|(id, _, _)| id == &destination_slot()),
        "the destination's creation slot must be PAINTED before typing — an empty paint list \
         here means the window never finished pre-warming, not that the product is wrong. \
         Painted: {:?}",
        f.painted_entities()
    );
    assert!(
        f.keystroke_lands("a", Duration::from_secs(5)),
        "the character typed into a seated slot must land"
    );
    f.settle();

    // `children_of` reads `block_raw`, so a passing assertion here is also the
    // proof that the SQL row followed the Loro node through the outbound
    // projector — the half of the design that is not visible in the tree.
    let dispatched = spans.dispatched_operations();
    assert!(
        !dispatched.contains(&("block".to_string(), "create".to_string())),
        "the node must be created in-process through the cell registry, so NO `block.create` \
         may reach the dispatcher for this gesture — one that does means the detached spawn is \
         back, and the content assertion below would then be passing only by winning a race. \
         Dispatched: {dispatched:?}"
    );

    let born = f.children_of(&f.target.to_string());
    assert_eq!(
        born.len(),
        1,
        "typing must birth EXACTLY one block under the destination, got {born:?}"
    );
    assert_eq!(
        born[0].1, "a",
        "the newborn must carry exactly the typed character, got {born:?}"
    );
    f.shutdown();
}

/// Typing two characters into a fresh slot must store them in typed order.
/// The first keystroke births the block; if the birth armed the newborn's
/// caret at 0, the editor that mounts for the newborn inserts every later
/// keystroke in front of the first (`"ab"` stored as `"ba"`, bugfunnel
/// 2026-09-10-second-keystroke-into-a-fresh-slot-inserts-at-caret-zero).
#[test]
fn a_second_keystroke_into_a_fresh_slot_appends_rather_than_prepends() {
    let mut f = Fixture::boot_with_cell_registry("Holon-TestPlatform-SlotCaretAdvance");
    f.focus_target_row();
    f.open_quick_open_from_row();

    for ch in "chord".chars() {
        f.runtime
            .block_on(f.driver.send_raw_keystroke(&ch.to_string(), &[]))
            .expect("query characters must reach the overlay's input");
    }
    f.settle();
    f.runtime
        .block_on(f.driver.send_raw_keystroke("enter", &[]))
        .expect("enter must be consumed by the overlay's key handler");
    f.settle();

    assert!(
        f.keystroke_lands("a", Duration::from_secs(5)),
        "the first character into a seated slot must land"
    );
    assert!(
        f.keystroke_lands("b", Duration::from_secs(5)),
        "the second character must land in the node the first one created"
    );
    f.settle();

    let born = f.children_of(&f.target.to_string());
    assert_eq!(
        born.len(),
        1,
        "typing must birth EXACTLY one block under the destination, got {born:?}"
    );
    assert_eq!(
        born[0].1, "ab",
        "the newborn must carry the characters in typed order — \"ba\" means the second \
         keystroke was inserted at caret 0 instead of after the first; got {born:?}"
    );
    f.shutdown();
}

/// A keystroke into a focused row of the window is one `interaction.key`
/// trace, and the frame that draws its local echo is a stage of it.
///
/// Rung: the windowed driver, because only a drawn frame ends the echo stage.
/// An example, not a PBT: the generated key sequences run headless in
/// `interaction_sequence_trace`; this rung adds only the drawn frame.
#[test]
fn a_window_keystroke_is_one_key_trace_with_its_local_echo_frame() {
    let _scope = holon_integration_tests::test_tracing::begin_test_scope();
    let spans = holon_integration_tests::test_tracing::SpanCollector::global();

    let mut f = Fixture::boot("Holon-TestPlatform-KeystrokeTrace");
    f.focus_target_row();
    spans.reset();
    f.runtime
        .block_on(f.driver.send_raw_keystroke("x", &[]))
        .expect("the focused row's editor consumes a character");
    let window = f.rebind.window();
    let mut finished = Vec::new();
    let mut released = Err("the root is open".to_string());
    let closed = poll_until(SETTLE_DEADLINE, || {
        f.settle();
        // The test platform draws without a frame request, so the next-frame
        // callbacks a display link would run are delivered here.
        f.app.update(|cx| {
            window
                .update(cx, |_, window, cx| window.simulate_next_frame(cx))
                .expect("deliver the next frame")
        });
        finished = spans.finished_spans();
        let keys: Vec<_> = finished
            .iter()
            .filter(|s| s.name == "interaction.key")
            .collect();
        released = Err("the root is open".to_string());
        if !keys.is_empty() {
            released =
                holon_integration_tests::test_tracing::check_roots_released(&finished, &keys);
        }
        released.is_ok()
    });
    assert!(
        closed,
        "the keystroke's interaction.key root never closed and released ({released:?}); finished: {:?}; pending clocks: {:?}",
        finished
            .iter()
            .map(|s| s.name.as_ref())
            .collect::<std::collections::BTreeSet<_>>(),
        holon_api::latency_e2e::pending_targets(),
    );
    let roots: Vec<_> = finished
        .iter()
        .filter(|s| s.name == "interaction.key")
        .collect();
    assert_eq!(roots.len(), 1, "one key event, one root: {roots:?}");
    let root = roots[0];
    let attr = |key: &str| {
        root.attributes
            .iter()
            .find(|kv| kv.key.as_str() == key)
            .map(|kv| kv.value.as_str().to_string())
    };
    assert_eq!(attr("key").as_deref(), Some("text"));
    assert_eq!(attr("block"), Some(f.target.to_string()));
    let echo: Vec<_> = finished
        .iter()
        .filter(|s| s.name == "editor.local_echo_frame")
        .collect();
    assert_eq!(echo.len(), 1, "one drawn echo frame per keystroke");
    assert_eq!(echo[0].parent_span_id, root.span_context.span_id());
    assert_eq!(
        echo[0].span_context.trace_id(),
        root.span_context.trace_id(),
        "the echo frame is a stage of the keystroke's trace"
    );
    // A root also closes when its clock expires or retires; only a block
    // mirror's delivery is the e2e sample.
    let mut under_root = vec![root.span_context.span_id()];
    loop {
        let reached = under_root.len();
        for s in &finished {
            let id = s.span_context.span_id();
            if under_root.contains(&s.parent_span_id) && !under_root.contains(&id) {
                under_root.push(id);
            }
        }
        if under_root.len() == reached {
            break;
        }
    }
    let visible: Vec<_> = finished
        .iter()
        .filter(|s| {
            let has = |key: &str, value: &str| {
                s.attributes
                    .iter()
                    .any(|kv| kv.key.as_str() == key && kv.value.as_str() == value)
            };
            s.name == "interaction.visible"
                && under_root.contains(&s.parent_span_id)
                && has("action", "set_field")
                && has("source", "block")
        })
        .collect();
    assert_eq!(
        visible.len(),
        1,
        "the keystroke's set_field closes one e2e sample on a block delivery: {visible:?}"
    );
    f.shutdown();
}
