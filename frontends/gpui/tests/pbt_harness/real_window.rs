//! A REAL root window over a REAL booted session, seeded with org files and
//! opened on one page.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;

use gpui::AssetSource;
use gpui::HeadlessAppContext;
use holon_api::EntityUri;
use holon_frontend::FrontendSession;
use holon_frontend::reactive::ReactiveEngine;
use holon_gpui::RebindHandle;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::launch_holon_window_rebindable_with_share;
use holon_gpui::navigation_state::NavigationState;
use holon_integration_tests::pbt::composed::builder::ComposedSut;
use holon_integration_tests::pbt::composed::builder::compose_sut_windowed_base_seeded;
use holon_integration_tests::pbt::op_write_cap::IdResolver;
use holon_pbt_core::ComponentSet;
use holon_pbt_core::EditorLeg;
use holon_pbt_core::capabilities::CapRegion;
use holon_pbt_core::capabilities::SutFocusWrite;

use super::settle::HANG_DEADLINE;
use super::settle::settle_window_until;
use super::windowed_wide::real_text_system;

pub struct RealWindow {
    pub app: HeadlessAppContext,
    pub bundle: ComposedSut,
    pub session: Arc<FrontendSession>,
    pub engine: Arc<ReactiveEngine>,
    pub bounds: BoundsRegistry,
    pub rebind: RebindHandle,
    pub runtime: Arc<tokio::runtime::Runtime>,
}

/// Boots the session over `files`, focuses the main region on `page`, opens
/// the window at `size` and settles until `ready` holds.
pub fn boot_real_window(
    (width, height): (f32, f32),
    files: &[(String, String)],
    page: &str,
    title: &str,
    ready: &dyn Fn(&BoundsRegistry) -> bool,
) -> RealWindow {
    // SAFETY: single-threaded test setup, before any window or runtime thread
    // reads the environment.
    unsafe { std::env::set_var("HOLON_INITIAL_WINDOW_SIZE", format!("{width}x{height}")) };
    let assets: Arc<dyn AssetSource> = Arc::new(());
    let mut app = HeadlessAppContext::with_platform(real_text_system(), assets, || {
        gpui_platform::current_headless_renderer()
    });
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let resolver: IdResolver = Arc::new(Mutex::new(BTreeMap::new()));
    let mut set = ComponentSet::full_headless();
    // As the app saves typed text; the set implies the per-letter cell.
    set.wiring.editor_leg = EditorLeg::Dispatch;
    let seed: Vec<_> = files
        .iter()
        .map(|(name, org)| (name.as_str(), org.as_str()))
        .collect();
    let bundle = runtime
        .block_on(async { compose_sut_windowed_base_seeded(&set, &resolver, &seed, &[]).await });
    let session = bundle.session.clone().expect("booted FrontendSession");
    let engine = bundle.reactive.clone().expect("booted ReactiveEngine");
    let frontend = bundle.frontend.clone().expect("booted frontend component");
    let bus = frontend.degraded_bus().expect("the session's degraded bus");
    let share_backend = runtime
        .block_on(frontend.share_backend())
        .expect("the session's share backend");
    runtime.block_on(async {
        frontend
            .apply_navigate_focus(CapRegion::Main, &EntityUri::block(page))
            .await;
    });

    let bounds = BoundsRegistry::new();
    let rebind = app
        .update(|cx| {
            launch_holon_window_rebindable_with_share(
                session.clone(),
                engine.clone(),
                runtime.handle().clone(),
                NavigationState::new(),
                bounds.clone(),
                None,
                bus.clone(),
                share_backend,
                title,
                cx,
            )
        })
        .expect("window opened over the booted session");
    settle_window_until(&app, &bounds, engine.ui_watermark(), ready, HANG_DEADLINE)
        .unwrap_or_else(|e| panic!("the window shows the page: {e}"));
    RealWindow {
        app,
        bundle,
        session,
        engine,
        bounds,
        rebind,
        runtime,
    }
}

impl RealWindow {
    pub fn shutdown(self) {
        let RealWindow {
            mut app,
            bundle,
            rebind,
            ..
        } = self;
        drop(rebind);
        app.update(|cx| cx.shutdown());
        app.run_until_parked();
        std::mem::forget(app);
        std::mem::forget(bundle);
    }
}
