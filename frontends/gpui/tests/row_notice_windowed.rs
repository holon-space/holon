//! The words about a row come and go in a window that stays open: the painted
//! row listens to its own notice, and nothing else tells the window of it.
//! Fixed steps, no drawn cases: `row_notices_follow_the_bus` draws them below
//! the window, this answers only whether one change reaches the paint.
//!
//! Run: `cargo test -p holon-gpui --features pbt --test main
//! row_notice_windowed:: -- --test-threads=1`

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;

use gpui::AssetSource;
use gpui::HeadlessAppContext;
use holon_api::EntityUri;
use holon_conditions::Condition;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionKind;
use holon_frontend::geometry::ElementInfo;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::reactive::BuilderServices;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::launch_holon_window_rebindable;
use holon_gpui::navigation_state::NavigationState;
use holon_integration_tests::pbt::composed::builder::compose_sut_windowed_base_seeded;
use holon_integration_tests::pbt::op_write_cap::IdResolver;
use holon_pbt_core::ComponentSet;
use holon_pbt_core::capabilities::CapRegion;
use holon_pbt_core::capabilities::SutFocusWrite;

use crate::pbt_harness::capture::FrameSink;
use crate::pbt_harness::settle::settle_window_until;
use crate::pbt_harness::settle::wait_until;
use crate::pbt_harness::windowed_wide::SETTLE_DEADLINE;
use crate::pbt_harness::windowed_wide::real_text_system;

const ORG: &str = "#+ID: notice-page
* the waiting row
:PROPERTIES:
:ID: notice-waiter
:END:
* the row below
:PROPERTIES:
:ID: notice-below
:END:
";
const WAITER: &str = "block:notice-waiter";

fn text(bounds: &BoundsRegistry, words: &str) -> Option<ElementInfo> {
    let mut all = bounds.all_elements().into_iter();
    all.find_map(|(_, i)| (i.displayed_text.as_deref() == Some(words)).then_some(i))
}

#[test]
fn a_notice_comes_and_goes_on_an_open_page() {
    // SAFETY: single-threaded test setup, before any window or runtime thread
    // reads the environment.
    unsafe { std::env::set_var("HOLON_INITIAL_WINDOW_SIZE", "1512x900") };
    let assets: Arc<dyn AssetSource> = Arc::new(());
    let mut app = HeadlessAppContext::with_platform(real_text_system(), assets, || {
        gpui_platform::current_headless_renderer()
    });
    let runtime = Arc::new(tokio::runtime::Runtime::new().unwrap());
    let resolver: IdResolver = Arc::new(Mutex::new(BTreeMap::new()));
    let set = ComponentSet::full_headless();
    let bundle = runtime.block_on(async {
        compose_sut_windowed_base_seeded(&set, &resolver, &[("notice-page.org", ORG)], &[]).await
    });
    let session = bundle.session.clone().unwrap();
    let engine = bundle.reactive.clone().unwrap();
    let frontend = bundle.frontend.clone().unwrap();
    runtime.block_on(async {
        frontend
            .apply_navigate_focus(CapRegion::Main, &EntityUri::block("notice-page"))
            .await;
    });
    let bus = Arc::new(ConditionBus::new());
    runtime.spawn(engine.row_notices().follow(Arc::clone(&bus)));

    let bounds = BoundsRegistry::new();
    let rebind = app
        .update(|cx| {
            launch_holon_window_rebindable(
                session.clone(),
                engine.clone(),
                runtime.handle().clone(),
                NavigationState::new(),
                bounds.clone(),
                None,
                None,
                None,
                "Holon-RowNotice-Windowed",
                cx,
            )
        })
        .unwrap();
    let sink = FrameSink::new(&app, rebind.window());
    let settle = |what: &str, holds: &dyn Fn(&BoundsRegistry) -> bool| {
        settle_window_until(&app, &bounds, engine.ui_watermark(), holds, SETTLE_DEADLINE)
            .unwrap_or_else(|e| panic!("{what}: {e}"));
        sink.capture_action(what);
    };
    // No settle here: its poke draws a frame, which would hide a notice that
    // does not ask for one.
    let painted = |what: &str, holds: &dyn Fn(&BoundsRegistry) -> bool| {
        let mut pump = || {
            app.run_until_parked();
            bounds.flush();
        };
        let shown = wait_until(
            &app,
            engine.ui_watermark(),
            &mut pump,
            &mut || holds(&bounds),
            SETTLE_DEADLINE,
        );
        assert!(shown, "{what}: the window did not paint the change");
        sink.capture_action(what);
    };
    let below = || text(&bounds, "the row below").unwrap().y;

    let condition = Condition {
        subject: WAITER.to_string(),
        reason: ConditionKind::RequiredTargetMissing {
            targets: vec!["block:nowhere".to_string()],
        },
    };
    let words = condition.reason.profile().label();
    settle("before", &|b| text(b, "the row below").is_some());
    let without = (text(&bounds, words).is_some(), below());
    let pitch = without.1 - text(&bounds, "the waiting row").unwrap().y;

    bus.emit(condition.clone());
    painted("with the notice", &|b| text(b, words).is_some());
    let notice = text(&bounds, words).unwrap();
    let title = text(&bounds, "the waiting row").unwrap();
    let with = below();

    bus.clear(&condition.condition_key());
    painted("after", &|b| text(b, words).is_none());
    let after = below();

    // Teardown before the assertions, so a red does not also trip the gpui leak
    // detector.
    drop(rebind);
    app.update(|cx| cx.shutdown());
    app.run_until_parked();
    std::mem::forget(app);
    std::mem::forget(bundle);

    assert!(!without.0, "no notice, no words");
    assert_eq!(notice.entity_id.as_deref(), Some(WAITER));
    assert!(notice.has_visible_area(), "{notice:?}");
    assert!(
        title.y + title.height <= notice.y && notice.y + notice.height <= with,
        "the notice has its own line between {title:?} and the next row at {with}: {notice:?}"
    );
    assert_eq!(pitch, 42.0, "an empty notice takes no space");
    assert_eq!(after, without.1, "the row is as high as before the notice");
}
