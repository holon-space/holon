//! Shared per-case windowed `ComposedSut<WideE2E>` boot/teardown helper.
//!
//! Extracted from `gpui_compose_sut_windowed.rs` (increment 3b) so the windowed
//! generated-sequence proptest loop (`gpui_composed_windowed_loop.rs`,
//! increment 4b) and the hand-built 3b tests share ONE copy of the intricate
//! gpui-thread window setup + `SimUserDriver` construction + leak-on-teardown
//! contract. This is deletion-scheduled scaffolding (Phase 1/2), so keeping a
//! single source avoids two copies drifting.

use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::time::Duration;

use gpui::AssetSource;
use gpui::HeadlessAppContext;
use gpui::PlatformTextSystem;
use holon_api::EntityUri;
use holon_api::Region;
use holon_api::perspective::PHONE_WIDTH_BREAKPOINT_PX;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::reactive::ReactiveEngine;
use holon_frontend::user_driver::UserDriver;
use holon_gpui::RebindHandle;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::launch_holon_window_rebindable;
use holon_gpui::navigation_state::NavigationState;
use holon_gpui::user_driver::derived_items;
use holon_integration_tests::pbt::ReferenceState;
use holon_integration_tests::pbt::composed::harness::ComposedSut;
use holon_integration_tests::pbt::composed::harness::SettleHook;
use holon_integration_tests::pbt::composed::wide_e2e::CONVERGE_BUDGET;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2E;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2EMachine;
use holon_integration_tests::pbt::composed::wide_e2e::WideHandle;
use holon_integration_tests::pbt::composed::wide_e2e::boot_and_seed_wide_windowed_base;
use holon_integration_tests::pbt::composed::wide_e2e::settle_within;
use holon_integration_tests::pbt::composed::wide_e2e::wide_e2e_ref;
use holon_integration_tests::pbt::composed::wide_e2e::windowed_composed_sut;
use holon_integration_tests::pbt::fixtures::NamedFixture;
use holon_integration_tests::pbt::fixtures::replay_steps;
use holon_integration_tests::pbt::op_write_cap::IdResolver;
use holon_integration_tests::pbt::window_slice::builders::WindowMountConvention;
use holon_integration_tests::pbt::window_slice::builders::overlay_windowed_caps;

use super::capture::FrameSink;
use super::settle::PUMP_TICKS;
use super::settle::Pump;
use super::settle::SettleError;
use super::settle::SettleTimeout;
use super::settle::pump_parks;
use super::settle::settle_window;
use super::sim_windowed_replay::SimUserDriver;

pub fn real_text_system() -> Arc<dyn PlatformTextSystem> {
    gpui_platform::current_text_system()
}

/// Resize a live window and return the viewport width the window reports back.
///
/// `Window::resize` alone is INERT on the headless platform:
/// `TestWindow::resize` stores the new bounds but never fires the platform
/// resize callback, so `Window::viewport_size` keeps serving its cached value
/// and no relayout runs. `Window::bounds_changed` is the public re-read gpui
/// exposes for exactly this, so a width sweep must pair the two or it measures
/// one layout N times.
///
/// The caller still has to settle afterwards: `bounds_changed` only schedules a
/// refresh.
pub fn resize_window(
    app: &mut HeadlessAppContext,
    window: gpui::AnyWindowHandle,
    width: f32,
    height: f32,
) -> f32 {
    app.update(|cx| {
        window
            .update(cx, |_, win, cx| {
                win.resize(gpui::size(gpui::px(width), gpui::px(height)));
                win.bounds_changed(cx);
                f32::from(win.viewport_size().width)
            })
            .expect("the window being resized is alive")
    })
}

/// Window widths for outline layout properties: phone widths from the app's
/// `MIN_WIDTH` (300, window_state.rs) below the 600 px
/// breakpoint and desktop widths at and above it. Fractional, because a phone's
/// logical width is physical px / density (1080 / 2.75 ≈ 392.7).
pub fn outline_width() -> impl proptest::strategy::Strategy<Value = f32> {
    proptest::prop_oneof![
        300.0f32..PHONE_WIDTH_BREAKPOINT_PX,
        PHONE_WIDTH_BREAKPOINT_PX..=1600.0
    ]
}

/// Static widths every [`outline_width`] property runs before the random draws:
/// common phones and both sides of the breakpoint.
pub const OUTLINE_WIDTH_EXAMPLES: [f32; 5] = [360.0, 393.0, 599.0, 600.0, 1200.0];

/// `*const HeadlessAppContext` behind a `Send` newtype so the window-settle
/// closure (a `SettleHook = Box<dyn Fn() + Send>`) can hold it. SAFETY: the
/// closure is only ever called on the gpui thread that owns the window, and
/// `app` is pinned for the driver's lifetime — the same single-thread contract
/// `SimUserDriver` relies on.
struct SendApp(*const HeadlessAppContext);
unsafe impl Send for SendApp {}
impl SendApp {
    // A `&self` accessor so a `move` closure captures the whole `SendApp`
    // (Send) rather than disjoint-capturing the raw-pointer field (2021
    // edition), which would be !Send.
    fn app(&self) -> &HeadlessAppContext {
        unsafe { &*self.0 }
    }
}

/// Boot the wide-seeded windowed `ComposedSut<WideE2E>` (a gpui window renderer
/// over a `compose_sut` session + the wide-seeded backend caps + the window's
/// `SimUserDriver` gesture caps, assembled by `overlay_windowed_caps`), hand it
/// to `run` to drive/check, then tear the window down. `app` stays pinned on
/// this frame for the whole call, so the `*const HeadlessAppContext` the settle
/// hook / `SimUserDriver` / `FrameSink` hold stays valid. `run` takes the SUT
/// by value and returns it (so it can call the by-value
/// `StateMachineTest::apply`). It also receives the harness's default
/// `wide_e2e_ref()` oracle — the windowed loop IGNORES that and supplies its
/// own windowed-cap-set oracle (same tree, narrower cap set), which is sound
/// because the seed tree is identical — and a `FrameSink` for opt-in pixel
/// capture (a no-op unless `HOLON_CAPTURE_DIR` is set).
///
/// `run` returns `Option<ComposedSut>`: `Some(sut)` is leaked on teardown
/// (avoids the gpui leak detector + a runtime drop in async context); `None`
/// means the caller already consumed/dropped the SUT (e.g. a caught panic
/// inside a `catch_unwind` drive loop), so teardown just leaks the app. ⚠
/// `--test-threads=1` mandatory (gpui not parallel-safe).
pub fn with_windowed_wide_sut(
    run: impl FnOnce(ComposedSut<WideE2E>, &ReferenceState, &FrameSink) -> Option<ComposedSut<WideE2E>>,
) {
    with_windowed_wide_sut_live(|sut, oracle, sink, _| run(sut, oracle, sink));
}

/// The rows the window's panels hold, for checks that must read what the
/// window draws rather than re-derive it from the engine.
pub struct LivePanels<'a> {
    app_ptr: *const HeadlessAppContext,
    rebind: &'a RebindHandle,
    engine: Arc<ReactiveEngine>,
    bounds: BoundsRegistry,
    settle_deadline: Arc<std::sync::Mutex<Duration>>,
    last_timeout: Arc<std::sync::Mutex<Option<SettleTimeout>>>,
}

/// The hang deadline of the per-check window settle.
pub const SETTLE_DEADLINE: Duration = Duration::from_secs(30);

impl LivePanels<'_> {
    /// Set the hang deadline of the per-check window settle.
    pub fn set_settle_deadline(&self, deadline: Duration) {
        *self.settle_deadline.lock().unwrap() = deadline;
    }

    /// The timeout of the last per-check settle that timed out; taking it
    /// clears it.
    pub fn take_settle_timeout(&self) -> Option<SettleTimeout> {
        self.last_timeout.lock().unwrap().take()
    }

    pub fn lists(&self, region: Region) -> Vec<(EntityUri, Vec<EntityUri>)> {
        // SAFETY: the gpui thread owns `app`, pinned for this value's life.
        let app = unsafe { &mut *(self.app_ptr as *mut HeadlessAppContext) };
        app.update(|cx| self.rebind.live_panel_lists(region, cx))
    }

    /// Whether the last painted frame drew a widget bound to `row`.
    pub fn painted(&self, row: &EntityUri) -> bool {
        self.bounds.flush();
        self.bounds.find_by_entity_id(row.as_str()).is_some()
    }

    /// Panics when a list's live rows, as a multiset, differ from a fresh
    /// derivation of its current rows: the window dropped or duplicated one.
    pub fn assert_match_engine(&self) {
        for region in [Region::LeftSidebar, Region::Main, Region::RightSidebar] {
            for (watcher, live) in self.lists(region) {
                let mut live: Vec<String> = live.iter().map(|u| u.to_string()).collect();
                let mut derived: Vec<String> = derived_items(&self.engine, &watcher)
                    .iter()
                    .map(|u| u.to_string())
                    .collect();
                live.sort();
                derived.sort();
                assert_eq!(
                    live, derived,
                    "[inv-live-panel-items] {region:?} {watcher}: the window's list rows (left) \
                     differ from a fresh derivation of the list's rows (right)"
                );
            }
        }
    }
}

/// [`with_windowed_wide_sut`], and `run` also gets the window's
/// [`LivePanels`].
pub fn with_windowed_wide_sut_live(
    run: impl FnOnce(
        ComposedSut<WideE2E>,
        &ReferenceState,
        &FrameSink,
        &LivePanels,
    ) -> Option<ComposedSut<WideE2E>>,
) {
    let text_system = real_text_system();
    let assets: Arc<dyn AssetSource> = Arc::new(());
    let mut app = HeadlessAppContext::with_platform(text_system, assets, || {
        gpui_platform::current_headless_renderer()
    });

    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let resolver: IdResolver = Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()));
    let oracle = wide_e2e_ref();

    // Boot the WIDE-seeded, driver-DEFERRED base (session/reactive surfaced for
    // the window).
    let (bundle, scaffold) =
        runtime.block_on(async { boot_and_seed_wide_windowed_base(&resolver, &oracle).await });
    let session = bundle
        .session
        .clone()
        .expect("full_headless -> booted FrontendSession");
    let engine = bundle
        .reactive
        .clone()
        .expect("full_headless -> booted ReactiveEngine");

    // Attach the window over the booted session/reactive; Some(debug) so the
    // interaction pump populates interaction_tx for the SimUserDriver.
    let debug = Arc::new(holon_mcp::server::DebugServices::default());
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
                Some(debug.clone()),
                None,
                "Holon-ComposeSut-Windowed-Loop",
                cx,
            )
        })
        .expect("window opened over wide compose_sut session");

    let handle = WideHandle::from_bundle(&bundle);
    let mut settle_engine = {
        let (runtime, handle) = (runtime.clone(), handle.clone());
        move || runtime.block_on(settle_within(&handle, CONVERGE_BUDGET))
    };
    settle_window(
        &app,
        &bounds,
        engine.ui_watermark(),
        &mut settle_engine,
        Duration::from_secs(30),
    )
    .unwrap_or_else(|e| panic!("boot: {e}"));

    // Build the live windowed driver + overlay its gesture caps onto the wide
    // base.
    let interaction_tx = debug
        .interaction_tx
        .get()
        .expect("interaction_tx set by the window interaction pump")
        .clone();
    let app_ptr: *const HeadlessAppContext = &app;
    let driver: Arc<dyn UserDriver> = Arc::new(SimUserDriver::new(
        app_ptr,
        rebind.window(),
        bounds.clone(),
        engine.clone(),
        runtime.handle().clone(),
        interaction_tx,
    ));
    let geometry: Box<dyn GeometryProvider> = Box::new(bounds.clone());
    let frontend = bundle
        .frontend
        .clone()
        .expect("full_headless → booted HeadlessFrontendComponent");
    // Capture the settle handle (engine + frontend) before `bundle.caps` is
    // moved, so the windowed per-apply settle converges CDC + Loro + org like
    // the headless path.
    let overlaid = overlay_windowed_caps(
        bundle.caps,
        frontend,
        geometry,
        engine.clone(),
        driver,
        resolver.clone(),
        WindowMountConvention::PerBlockShell,
    );

    // The window settle the ComposedSut runs before each check, after its
    // engine settle.
    let settle_app = SendApp(app_ptr);
    let settle_bounds = bounds.clone();
    let watermark = engine.ui_watermark().clone();
    let settle_deadline = Arc::new(std::sync::Mutex::new(SETTLE_DEADLINE));
    let hook_deadline = settle_deadline.clone();
    let last_timeout = Arc::new(std::sync::Mutex::new(None));
    let hook_timeout = last_timeout.clone();
    let settle: SettleHook = Box::new(move || {
        let deadline = *hook_deadline.lock().unwrap();
        match settle_window(
            settle_app.app(),
            &settle_bounds,
            &watermark,
            &mut || settle_engine(),
            deadline,
        ) {
            Ok(_) => {}
            Err(SettleError::Timeout(t)) => {
                let msg = SettleError::Timeout(t.clone()).to_string();
                *hook_timeout.lock().unwrap() = Some(t);
                panic!("windowed settle: {msg}");
            }
            Err(e) => panic!("windowed settle: {e}"),
        }
    });

    // A dedicated runtime drives the apply/check leaf futures; the booted
    // backend keeps running on `runtime`'s worker threads (kept alive by the
    // outer Arc). The gpui thread is NOT runtime-entered, so `rt.block_on`
    // inside the harness is legal here; the window tasks a step or a check
    // pumps run inside that `block_on`, so none of them may block on tokio.
    let composed_rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("composed runtime");

    // Assemble the windowed SUT (the initial page-root focus is already
    // established on the base by `boot_and_seed_wide_windowed_base` via the
    // engine's `dispatch_intent_sync`).
    let pump_app = SendApp(app_ptr);
    let pump_bounds = bounds.clone();
    let sut = windowed_composed_sut(overlaid, handle, resolver, scaffold, composed_rt, settle)
        .with_ui_pump(std::rc::Rc::new(move || {
            assert!(
                pump_parks(|go_on| Pump::run_until_parked(pump_app.app(), go_on)),
                "window tasks still runnable after {PUMP_TICKS} ticks of a check's pump"
            );
            pump_bounds.flush();
        }));

    // Pixel-capture sink: enabled only when HOLON_CAPTURE_DIR is set. Created
    // here (after the window exists + has settled) and handed to `run` so
    // per-step capture has both the app context and the window handle.
    let sink = FrameSink::new(&app, rebind.window());

    // Hand the live SUT to the caller to drive + check, then take it back for
    // teardown.
    let live = LivePanels {
        app_ptr,
        rebind: &rebind,
        engine: engine.clone(),
        bounds: bounds.clone(),
        settle_deadline,
        last_timeout,
    };
    let sut = run(sut, &oracle, &sink, &live);
    drop(live);

    // Teardown (see the 3b tests): release window entities, shut down, leak the
    // !Send app
    // + the SUT (which transitively holds the session + the composed runtime)
    //   so no Drop runs
    // the gpui leak detector or shuts a runtime down in an async context. If
    // the caller already consumed the SUT (`None`), only the app is leaked.
    drop(rebind);
    app.update(|cx| cx.shutdown());
    app.run_until_parked();
    std::mem::forget(app);
    if let Some(sut) = sut {
        std::mem::forget(sut);
    }
}

/// Whether a caught panic payload's message contains `needle` — the windowed
/// minimizer's failure-signature classifier (moved here from the deleted
/// `windowed_replay` rebind service).
pub fn payload_signature_match(payload: &(dyn std::any::Any + Send), needle: &str) -> bool {
    let msg = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or("");
    msg.contains(needle)
}

/// Replay a post-boot fixture (capture JSON / `.feature` scenario) through a
/// freshly booted windowed `ComposedSut<WideE2E>` — the composed successor of
/// the phased driver-sync replay spine (increment 4c). The base is the
/// pre-booted, wide-seeded `full_headless` window (no `StartApp` / org-seed
/// ceremony — the wide seed IS the boot org), so fixtures must be POST-BOOT,
/// matching composed-keystone captures and re-authored `.feature`s; a fixture
/// that still encodes `StartApp`/seed steps fails loud at the precondition
/// assert inside `replay_steps`.
///
/// Returns `Err(panic payload)` on the first step/invariant failure so ddmin
/// oracles (the windowed minimizer) can classify the signature; replay binaries
/// re-raise it. ⚠ `--test-threads=1` semantics apply (one gpui window per
/// process at a time).
pub fn replay_fixture_windowed(
    label: &'static str,
    fixture: &NamedFixture,
) -> Result<(), Box<dyn std::any::Any + Send + 'static>> {
    let mut result: Result<(), Box<dyn std::any::Any + Send + 'static>> = Ok(());
    with_windowed_wide_sut(|sut, oracle, sink| {
        // The composed windowed base is full_headless-wired; a capture recorded
        // under a different wiring would replay against the wrong oracle — fail
        // loud, don't fake.
        if let Some(recorded) = &fixture.wiring {
            assert_eq!(
                *recorded, oracle.harness.wiring,
                "[{label}] fixture {:?} was recorded under wiring {recorded:?}, but the windowed \
                 composed base is fixed to {:?} — re-record or replay headless",
                fixture.name, oracle.harness.wiring
            );
        }
        // Boot frame: the wide-seeded window, settled and rendered.
        sink.capture_action("boot");
        match catch_unwind(AssertUnwindSafe(|| {
            replay_steps::<WideE2EMachine, ComposedSut<WideE2E>>(
                label,
                &fixture.steps,
                oracle.clone(),
                sut,
                |_| sink.capture_action("start"),
                |_, _| sink.capture_pass("step"),
                None,
            )
        })) {
            Ok(sut) => Some(sut),
            Err(payload) => {
                // One failure frame before re-raising, so the flipbook ends on
                // the frame that actually failed. The SUT was consumed and
                // dropped inside the unwind (this thread is not
                // runtime-entered, so its Drop is safe); teardown only leaks
                // the app.
                sink.capture_fail("failure", "");
                result = Err(payload);
                None
            }
        }
    });
    result
}

/// The active holon theme's `primaryMuted`, the creation-slot bullet colour.
/// Panics unless it is a builtin theme's value, so it is a theme file's colour.
pub fn theme_primary_muted(app: &mut HeadlessAppContext) -> holon_frontend::theme::Rgba8 {
    let got = holon_gpui::geometry::hsla_to_rgba8(app.update(|cx| {
        cx.global::<holon_gpui::render::builders::theme::PrimaryMuted>()
            .0
    }));
    let registry = holon_frontend::theme::ThemeRegistry::load(None);
    assert!(
        registry.available().iter().any(|(name, _)| {
            registry
                .get(name)
                .expect("listed theme loads")
                .colors
                .primary_muted
                == got
        }),
        "the applied primaryMuted {got:?} is no builtin theme's value"
    );
    got
}
