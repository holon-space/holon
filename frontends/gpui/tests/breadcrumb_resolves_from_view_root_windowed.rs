//! The breadcrumb bar shows the path of the page the user is LOOKING AT, not
//! only of a block they have put the caret in.
//!
//! Both chrome bars sit ABOVE the main panel, so a bar that resolves late
//! inserts ~31px and reflows the panel mid-gesture — on the frame the soft
//! keyboard is also shrinking it (the sibling escape
//! `docs/Testing/bugfunnel/entries/2026-08-28-tab-strip-never-resolves-at-boot.
//! md`). The cold-boot leg is therefore the load-bearing one.
//!
//! Run: `cargo nextest run -p holon-gpui --test
//! main breadcrumb_resolves_from_view_root_windowed:: --features
//! holon-gpui/pbt`

use std::sync::Arc;
use std::time::Duration;

use gpui::AssetSource;
use gpui::HeadlessAppContext;
use gpui::PlatformTextSystem;
use holon_api::EntityUri;
use holon_api::Value;
use holon_frontend::operations::OperationIntent;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::user_driver::UserDriver;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::launch_holon_window_rebindable;
use holon_gpui::navigation_state::NavigationState;
use holon_gpui::share_ui::COPY_LABEL;
use holon_integration_tests::pbt::window_slice::seed::graft_displayed_text_tree;
use holon_integration_tests::test_environment::TestEnvironment;
use pbt_harness::sim_windowed_replay::SimUserDriver;

use crate::pbt_harness;
use crate::pbt_harness::settle::settle_window;

/// The row `graft_displayed_text_tree` hangs `c1`/`c2` under. Navigating Main
/// onto it is a zoom-in: a view root that is NOT itself a page, so the trail
/// still has to come from its page ancestor.
const ZOOM_ROW: &str = "parent";
/// The row the test taps, so the focused-block leg is a plain caret gesture.
const TAPPED_ROW: &str = "c1";
/// Its sibling. A click INSIDE the already-seated editor reaches no engine
/// seam, so it is not a caret movement and the bar keeps showing the root
/// (D97.a). Whenever the navigation already seated the caret on
/// [`TAPPED_ROW`], the caret gesture must land here instead.
const SIBLING_ROW: &str = "c2";

/// The row to tap so the gesture really moves the caret.
fn tap_target(seated: Option<EntityUri>) -> EntityUri {
    let tapped = EntityUri::block(TAPPED_ROW);
    if seated.as_ref() == Some(&tapped) {
        EntityUri::block(SIBLING_ROW)
    } else {
        tapped
    }
}

/// An OPEN main row the cursor is NOT sitting on: closing it moves no view.
const BACKGROUND_TAB_SQL: &str = "SELECT nh.id AS id FROM navigation_history nh WHERE nh.region = \
                                  'main' AND nh.closed_at IS NULL AND nh.id <> (SELECT \
                                  nc.history_id FROM navigation_cursor nc WHERE nc.region = \
                                  'main') LIMIT 1";

const ACTIVE_MAIN_ROOT_SQL: &str = "SELECT fr.root_id FROM focus_roots fr JOIN navigation_cursor \
                                    nc ON nc.history_id = fr.history_id WHERE fr.region = 'main' \
                                    AND nc.region = 'main'";

fn real_text_system() -> Arc<dyn PlatformTextSystem> {
    gpui_platform::current_text_system()
}

fn settle_frame(
    app: &HeadlessAppContext,
    bounds: &BoundsRegistry,
    runtime: &tokio::runtime::Runtime,
    env: &TestEnvironment,
    deadline: Duration,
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
        deadline,
    )
    .unwrap_or_else(|e| panic!("window settle: {e}"));
}

/// The Main region's view root, read from the tables the panel itself is a
/// view of — the oracle the bar is judged against.
fn main_root_rows(
    env: &TestEnvironment,
    runtime: &tokio::runtime::Runtime,
) -> Vec<holon_api::widget_spec::DataRow> {
    runtime
        .block_on(env.query_sql(ACTIVE_MAIN_ROOT_SQL))
        .expect("read the active Main root")
}

/// The page the layout's `:home:` names: Go Home and a new tab open it.
fn home_page(env: &TestEnvironment, runtime: &tokio::runtime::Runtime) -> EntityUri {
    let rows = runtime
        .block_on(env.query_sql(&format!(
            "SELECT json_extract(properties, '$.home') AS home FROM block \
             WHERE parent_id = '{}' AND json_extract(properties, '$.home') IS NOT NULL",
            holon_api::root_layout_block_uri()
        )))
        .expect("read the :home: setting");
    let [row] = rows.as_slice() else {
        panic!("exactly one layout block must set :home:, else Home is undefined: {rows:?}");
    };
    EntityUri::block(
        row.get("home")
            .and_then(|v| v.as_string())
            .expect(":home: is text"),
    )
}

fn active_main_root(env: &TestEnvironment, runtime: &tokio::runtime::Runtime) -> EntityUri {
    let rows = main_root_rows(env, runtime);
    let raw = rows
        .first()
        .and_then(|r| r.get("root_id"))
        .and_then(|v| v.as_string())
        .expect(
            "the Main region must have an active root, else every claim below about the bar \
             following it is vacuous",
        )
        .to_string();
    EntityUri::parse(&raw).expect("focus_roots.root_id is a block URI")
}

/// Navigate through the production chokepoint the sidebar, quick-open and
/// wiki-links all dispatch through (`search_ui::navigate_to`'s intent).
fn navigate_main_to(services: &Arc<dyn BuilderServices>, target: &EntityUri) {
    services.dispatch_intent(OperationIntent::new(
        "navigation".into(),
        "focus".into(),
        [
            ("region".to_string(), Value::String("main".to_string())),
            ("block_id".to_string(), Value::String(target.to_string())),
        ]
        .into_iter()
        .collect(),
    ));
}

fn dispatch(services: &Arc<dyn BuilderServices>, op: &str, params: Vec<(&str, Value)>) {
    services.dispatch_intent(OperationIntent::new(
        "navigation".into(),
        op.to_string(),
        params
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    ));
}

/// Open MAIN tabs as `(history_id, root_id)`, insertion-ordered — the rows the
/// strip and `navigation.activate` address.
fn open_main_tabs(
    env: &TestEnvironment,
    runtime: &tokio::runtime::Runtime,
) -> Vec<(i64, EntityUri)> {
    runtime
        .block_on(env.query_sql(
            "SELECT history_id, root_id FROM focus_roots WHERE region = 'main' ORDER BY \
             history_id",
        ))
        .expect("read the open Main tabs")
        .iter()
        .map(|row| {
            let id = row
                .get("history_id")
                .and_then(|v| v.as_i64())
                .expect("focus_roots.history_id is an integer");
            let raw = row
                .get("root_id")
                .and_then(|v| v.as_string())
                .expect("focus_roots.root_id is a string");
            (id, EntityUri::parse(raw).expect("root_id is a block URI"))
        })
        .collect()
}

fn background_tab_id(env: &TestEnvironment, runtime: &tokio::runtime::Runtime) -> i64 {
    runtime
        .block_on(env.query_sql(BACKGROUND_TAB_SQL))
        .expect("read a background Main tab")
        .first()
        .and_then(|row| row.get("id"))
        .and_then(|v| v.as_i64())
        .expect("a second open Main tab to close in the background")
}

#[test]
fn the_breadcrumb_follows_the_view_root_and_then_the_focus() {
    let text_system = real_text_system();
    let assets: Arc<dyn AssetSource> = Arc::new(());
    let mut app = HeadlessAppContext::with_platform(text_system, assets, || {
        gpui_platform::current_headless_renderer()
    });

    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let env = runtime
        .block_on(async { TestEnvironment::new(runtime.clone()) })
        .expect("test environment");
    runtime.block_on(async { env.start_app(true).await.expect("start_app") });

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
                "Holon-Breadcrumb-View-Root",
                cx,
            )
        })
        .expect("window opened");
    settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(30));

    // THE COLD-BOOT CLAIM. Nothing has been navigated, tapped or typed yet:
    // this is the frame the user is handed when the app opens.
    assert_eq!(
        engine.ui_state().focused_block(),
        None,
        "a cold boot must leave nothing focused, else this is the focused-block case and proves \
         nothing about the view root",
    );

    let root = active_main_root(&env, &runtime);
    let (block, segments) = app.update(|cx| {
        (
            rebind.breadcrumb_block(cx),
            rebind.drawn_breadcrumb_segments(cx),
        )
    });
    eprintln!("[breadcrumb-view-root/boot] root={root} bar_block={block:?} segments={segments:?}");

    assert_eq!(
        block.as_ref(),
        Some(&root),
        "with nothing focused the breadcrumb bar must show the path of the page Main is open on \
         ({root}); it shows {block:?}. Until the user's first tap the bar draws nothing and then \
         appears all at once, reflowing the panel under their finger.",
    );
    assert!(
        segments.is_some_and(|n| n > 0),
        "the bar resolved {root} but drew {segments:?} segments — a bar with no segments renders \
         nothing, which is the pop-in this test exists to prevent",
    );

    // Give the outline something to zoom into and tap.
    runtime
        .block_on(graft_displayed_text_tree(&env))
        .expect("graft a page and navigate Main onto it");
    runtime.block_on(env.settle());
    settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));

    // Navigating Main moves the bar with the view.
    let services: Arc<dyn BuilderServices> = engine.clone();
    let zoom = EntityUri::block(ZOOM_ROW);
    navigate_main_to(&services, &zoom);
    runtime.block_on(env.settle());
    settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));

    let zoomed_root = active_main_root(&env, &runtime);
    assert_eq!(
        zoomed_root, zoom,
        "the zoom navigation must land Main on {zoom}",
    );
    let (block, segments) = app.update(|cx| {
        (
            rebind.breadcrumb_block(cx),
            rebind.drawn_breadcrumb_segments(cx),
        )
    });
    eprintln!(
        "[breadcrumb-view-root/zoomed] root={zoomed_root} bar_block={block:?} \
         segments={segments:?} focus={:?}",
        engine.ui_state().focused_block(),
    );
    // The navigation SEATED the caret in the destination (D97.a) — so the bar
    // cannot be deciding by "did the focused id change": it did. What makes
    // the root win is that the user has not taken the caret themselves.
    assert_eq!(
        engine.ui_state().focused_block(),
        Some(EntityUri::block(TAPPED_ROW)),
        "the jump must seat the caret on {zoom}'s first child, else the claim below is vacuous",
    );
    assert_eq!(
        block.as_ref(),
        Some(&zoom),
        "navigating Main to {zoom} must move the breadcrumb with it; the bar still shows \
         {block:?}",
    );
    assert!(
        segments.is_some_and(|n| n > 0),
        "the zoomed-in row is not itself a page, so its trail is its page ancestor — drew \
         {segments:?} segments",
    );

    // Focusing a block hands the bar back to that block. The jump above already
    // seated the caret on TAPPED_ROW, and re-clicking the row the caret holds
    // is not a movement, so this leg taps its sibling.
    let interaction_tx = debug_services
        .interaction_tx
        .get()
        .expect("interaction_tx set by the window interaction pump")
        .clone();
    let app_ptr: *const HeadlessAppContext = &app;
    let driver = SimUserDriver::new(
        app_ptr,
        rebind.window(),
        bounds.clone(),
        engine.clone(),
        runtime.handle().clone(),
        interaction_tx,
    );
    let tapped = tap_target(engine.ui_state().focused_block());
    runtime
        .block_on(async { driver.click_entity(&tapped, "main").await })
        .expect("tap the outline row to put the caret in it");
    settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));

    assert_eq!(
        engine.ui_state().focused_block().as_ref(),
        Some(&tapped),
        "the tap must leave the caret on {tapped}, else the claim below is vacuous",
    );
    let block = app.update(|cx| rebind.breadcrumb_block(cx));
    eprintln!("[breadcrumb-view-root/focused] tapped={tapped} bar_block={block:?}");
    assert_eq!(
        block.as_ref(),
        Some(&tapped),
        "a focused block owns the bar: it must show {tapped}'s trail, not {block:?}",
    );

    // BACK. It moves the region cursor without naming a target, so it neither
    // sets the focus nor counts as a page change — the caret stays on the row
    // the user left behind, on a page that is no longer displayed. The bar
    // belongs to the view, so it must follow Back rather than keep drawing the
    // departed page's trail.
    dispatch(
        &services,
        "go_back",
        vec![("region", Value::String("main".into()))],
    );
    runtime.block_on(env.settle());
    settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));

    let back_root = active_main_root(&env, &runtime);
    assert_ne!(
        back_root, zoom,
        "Back must actually move the Main view off {zoom}, else this leg is vacuous",
    );
    let (block, segments) = app.update(|cx| {
        (
            rebind.breadcrumb_block(cx),
            rebind.drawn_breadcrumb_segments(cx),
        )
    });
    eprintln!(
        "[breadcrumb-view-root/back] root={back_root} bar_block={block:?} segments={segments:?} \
         focus={:?}",
        engine.ui_state().focused_block(),
    );
    assert_eq!(
        block.as_ref(),
        Some(&back_root),
        "after Back the Main view shows {back_root}; the bar shows {block:?}. A bar left on the \
         departed page is worse than an empty one — it names a page the user is no longer on.",
    );
    assert!(
        segments.is_some_and(|n| n > 0),
        "the returned-to view drew {segments:?} segments",
    );

    // TAB SWITCH. `activate` moves the cursor between already-open tabs, again
    // without touching the focus.
    dispatch(
        &services,
        "open_tab",
        vec![
            ("region", Value::String("main".into())),
            ("block_id", Value::String(zoom.to_string())),
        ],
    );
    runtime.block_on(env.settle());
    settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));

    let tabs = open_main_tabs(&env, &runtime);
    let current = active_main_root(&env, &runtime);
    let (target_id, target_root) = tabs
        .iter()
        .find(|(_, root)| root != &current)
        .cloned()
        .unwrap_or_else(|| {
            panic!("need a second open tab to switch to; open tabs are {tabs:?}, current {current}")
        });

    dispatch(
        &services,
        "activate",
        vec![
            ("region", Value::String("main".into())),
            ("history_id", Value::Integer(target_id)),
        ],
    );
    runtime.block_on(env.settle());
    settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));

    let switched_root = active_main_root(&env, &runtime);
    assert_eq!(
        switched_root, target_root,
        "the tab switch must land Main on {target_root}, else this leg is vacuous",
    );
    let block = app.update(|cx| rebind.breadcrumb_block(cx));
    eprintln!(
        "[breadcrumb-view-root/activate] root={switched_root} bar_block={block:?} focus={:?}",
        engine.ui_state().focused_block(),
    );
    assert_eq!(
        block.as_ref(),
        Some(&switched_root),
        "switching tabs must move the bar to the switched-to tab ({switched_root}); it shows \
         {block:?}",
    );

    // A BACKGROUND tab closing moves no view and no caret, so the bar must not
    // move either. `navigation.close` carries no region, so the mirror bumps
    // the view generation for it regardless — the bar must survive that.
    let recaret = tap_target(engine.ui_state().focused_block());
    runtime
        .block_on(async { driver.click_entity(&recaret, "main").await })
        .expect("put the caret back in an outline row");
    settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));
    let bar_before_close = app.update(|cx| rebind.breadcrumb_block(cx));
    assert_eq!(
        bar_before_close.as_ref(),
        Some(&recaret),
        "the caret must own the bar before the close, else this leg is vacuous",
    );

    let root_before_close = active_main_root(&env, &runtime);
    let background = background_tab_id(&env, &runtime);
    let gen_before = engine.ui_state().main_view_generation();
    dispatch(
        &services,
        "close",
        vec![("history_id", Value::Integer(background))],
    );
    runtime.block_on(env.settle());
    settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));

    let root_after_close = active_main_root(&env, &runtime);
    let block = app.update(|cx| rebind.breadcrumb_block(cx));
    eprintln!(
        "[breadcrumb-view-root/bg-close] root={root_before_close}->{root_after_close} \
         bar_block={block:?} view_gen={gen_before}->{} focus={:?}",
        engine.ui_state().main_view_generation(),
        engine.ui_state().focused_block(),
    );
    assert_eq!(
        root_after_close, root_before_close,
        "closing a BACKGROUND tab must not move the Main view root, else this leg is vacuous",
    );
    assert_eq!(
        engine.ui_state().focused_block().as_ref(),
        Some(&recaret),
        "closing a background tab must not move the caret, else this leg is vacuous",
    );
    assert_eq!(
        block.as_ref(),
        Some(&recaret),
        "closing a background tab moved neither the view nor the caret, so the bar must stay on \
         {recaret}; it shows {block:?}. A view-generation bump alone is not a reason to steal the \
         bar from a live caret.",
    );

    // Going home clears the focus and moves the Main view root to Home. The bar
    // must let go of the block the user left and follow the new view root.
    let home = home_page(&env, &runtime);
    assert_ne!(
        home, root_before_close,
        "Home must differ from the page the user is on, else this leg cannot see the move",
    );
    services.dispatch_intent(OperationIntent::new(
        "navigation".into(),
        "go_home".into(),
        [("region".to_string(), Value::String("main".to_string()))]
            .into_iter()
            .collect(),
    ));
    runtime.block_on(env.settle());
    settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));

    assert_eq!(
        engine.ui_state().focused_block(),
        None,
        "go_home must clear the focus, else this leg never reaches the view-root fallback",
    );
    assert_eq!(
        active_main_root(&env, &runtime),
        home,
        "go_home must make Home the Main view root, else the claim below is about the wrong root",
    );
    let block = app.update(|cx| rebind.breadcrumb_block(cx));
    eprintln!("[breadcrumb-view-root/home] bar_block={block:?}");
    assert_eq!(
        block.as_ref(),
        Some(&home),
        "with no focus the bar follows the view root onto Home; it still shows {block:?}",
    );

    drop(driver);
    drop(rebind);
    app.update(|cx| cx.shutdown());
    app.run_until_parked();
    std::mem::forget(app);
    std::mem::forget(env);
}

/// Phone-width window of the creation-slot cases (360 is the smallest Android
/// width class).
const PHONE_W: f32 = 360.0;
const PHONE_H: f32 = 780.0;

/// The invariant "no breadcrumb error text in a legal state", read from what
/// the window PAINTED (the bounds registry), not from the bar's state.
fn assert_no_error_text(bounds: &BoundsRegistry, label: &str) {
    let snap = holon_layout_testing::snapshot::snapshot_from_provider(bounds);
    let errors: Vec<String> = snap
        .entries
        .iter()
        .filter_map(|(_, info)| info.displayed_text.as_deref())
        .filter(|text| text.starts_with("Breadcrumb unavailable"))
        .map(str::to_string)
        .collect();
    assert!(
        errors.is_empty(),
        "{label}: the title row paints breadcrumb error text in a legal state: {errors:?}"
    );
}

/// How the caret reaches its place in a case.
#[derive(Clone, Copy, Debug)]
enum CaretBy {
    /// The navigation's own async seat (two frames: the view move, then the
    /// seat).
    Navigation,
    /// A user tap after the seat: on the creation slot, or on an outline row.
    Tap,
}

/// The caret on a creation slot is a legal state: the bar shows the view
/// root's trail, never "Breadcrumb unavailable".
///
/// A fixed list, not a proptest: each case drives a real window (seconds per
/// case), and the observable's input space is these four cells (empty leaf or
/// non-empty row × seated or tapped caret); a read-only page seats no caret.
#[test]
fn the_bar_paints_no_error_when_the_caret_sits_on_a_creation_slot() {
    use holon_frontend::row_origin::Caret;
    use holon_frontend::row_origin::RowOrigin;

    let assets: Arc<dyn AssetSource> = Arc::new(());
    let mut app = HeadlessAppContext::with_platform(real_text_system(), assets, || {
        gpui_platform::current_headless_renderer()
    });
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let env = runtime
        .block_on(async { TestEnvironment::new(runtime.clone()) })
        .expect("test environment");
    runtime.block_on(async { env.start_app(true).await.expect("start_app") });
    let session = env.session_arc();
    let engine = env
        .reactive_engine
        .get()
        .cloned()
        .expect("reactive engine after start_app");
    let debug_services = env.debug_services().cloned().expect("debug services");
    let bounds = BoundsRegistry::new();
    let rebind = app
        .update(|cx| {
            launch_holon_window_rebindable(
                session.clone(),
                engine.clone(),
                runtime.handle().clone(),
                NavigationState::new(),
                bounds.clone(),
                Some(debug_services.clone()),
                None,
                None,
                "Holon-Breadcrumb-Slot",
                cx,
            )
        })
        .expect("window opened");
    let reported =
        pbt_harness::windowed_wide::resize_window(&mut app, rebind.window(), PHONE_W, PHONE_H);
    assert_eq!(
        reported, PHONE_W,
        "the window reports {reported}px after a resize to {PHONE_W}px"
    );
    settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(30));
    runtime
        .block_on(graft_displayed_text_tree(&env))
        .expect("graft a page and navigate Main onto it");
    runtime.block_on(env.settle());
    settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));

    let interaction_tx = debug_services
        .interaction_tx
        .get()
        .expect("interaction_tx set by the window interaction pump")
        .clone();
    let app_ptr: *const HeadlessAppContext = &app;
    let driver = SimUserDriver::new(
        app_ptr,
        rebind.window(),
        bounds.clone(),
        engine.clone(),
        runtime.handle().clone(),
        interaction_tx,
    );
    let services: Arc<dyn BuilderServices> = engine.clone();

    // `TAPPED_ROW` has no children: zooming Main into it shows an empty
    // writable page. `ZOOM_ROW` shows its two children.
    let empty_leaf = EntityUri::block(TAPPED_ROW);
    let zoom = EntityUri::block(ZOOM_ROW);
    let cases = [
        (&empty_leaf, CaretBy::Navigation),
        (&empty_leaf, CaretBy::Tap),
        (&zoom, CaretBy::Navigation),
        (&zoom, CaretBy::Tap),
    ];
    for (target, by) in cases {
        let label = format!("{target} caret by {by:?}");
        navigate_main_to(&services, target);
        runtime.block_on(env.settle());
        settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));
        assert_eq!(
            &active_main_root(&env, &runtime),
            target,
            "{label}: the navigation must land Main on {target}"
        );
        let seated = engine.ui_state().caret();
        eprintln!("[breadcrumb-slot] {label} seated={seated:?}");
        if target == &empty_leaf {
            let slot = RowOrigin::creation_placeholder_id(target);
            assert_eq!(
                seated,
                Caret::Slot(EntityUri::parse(&slot).expect("slot id parses")),
                "vacuity: {label}: the navigation must seat the caret on {target}'s creation slot"
            );
        }
        assert_no_error_text(&bounds, &format!("{label}, after the seat"));
        let expected_bar = match by {
            CaretBy::Navigation => target.clone(),
            CaretBy::Tap => {
                let tapped = match &seated {
                    Caret::Slot(slot) => {
                        let snap = holon_layout_testing::snapshot::snapshot_from_provider(&bounds);
                        let (_, info) = snap
                            .entries
                            .iter()
                            .find(|(_, info)| info.entity_id.as_deref() == Some(slot.as_str()))
                            .unwrap_or_else(|| {
                                panic!("vacuity: {label}: the slot {slot} is not painted")
                            });
                        driver.click_point(info.x + info.width / 2.0, info.y + info.height / 2.0);
                        target.clone()
                    }
                    Caret::Block(block) => {
                        let tapped = tap_target(Some(block.clone()));
                        runtime
                            .block_on(async { driver.click_entity(&tapped, "main").await })
                            .expect("tap an outline row");
                        tapped
                    }
                    Caret::Unfocused => panic!("vacuity: {label}: the navigation seated no caret"),
                };
                settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));
                eprintln!(
                    "[breadcrumb-slot] {label} after tap caret={:?}",
                    engine.ui_state().caret()
                );
                assert_no_error_text(&bounds, &format!("{label}, after the tap"));
                tapped
            }
        };
        let (block, segments) = app.update(|cx| {
            (
                rebind.breadcrumb_block(cx),
                rebind.drawn_breadcrumb_segments(cx),
            )
        });
        eprintln!("[breadcrumb-slot] {label} bar_block={block:?} segments={segments:?}");
        assert_eq!(
            block.as_ref(),
            Some(&expected_bar),
            "{label}: the bar must show {expected_bar}'s trail; it shows {block:?}"
        );
        assert!(
            segments.is_some_and(|n| n > 0),
            "{label}: {expected_bar} is not a page, so its trail is its page ancestor; drew \
             {segments:?} segments"
        );
    }

    drop(driver);
    drop(rebind);
    app.update(|cx| cx.shutdown());
    app.run_until_parked();
    std::mem::forget(app);
    std::mem::forget(env);
}

/// A view root with no row: its trail cannot resolve, so the bar paints the
/// error line. The id is long, as real block ids are, so the line is clipped
/// at phone width.
const MISSING_ROOT: &str = "no-such-block-0123456789abcdef0123456789abcdef";
/// The tap happens at this width: at 360 the macOS title row (80 px traffic
/// light pad, debug-only buttons) leaves the trail 0 px; Android has 12 px pad.
const TAP_W: f32 = 480.0;
const MIN_TAP_W: f32 = 24.0;

/// A tap on the clipped breadcrumb error line opens a toast with the full
/// text; at phone width the toast lies inside the window.
///
/// One fixed case, not a proptest: the error text comes from the query layer,
/// not from a value the test can draw; the toast's own wrapping is judged by
/// the banner and toast rungs over `disclosure_text()`.
#[test]
fn a_tap_on_the_breadcrumb_error_opens_a_toast_with_the_full_text() {
    use holon_frontend::geometry::GeometryProvider;
    use holon_gpui::breadcrumb::BREADCRUMB_ERROR_ID;
    use holon_gpui::share_ui::TOAST_LINE;

    let assets: Arc<dyn AssetSource> = Arc::new(());
    let mut app = HeadlessAppContext::with_platform(real_text_system(), assets, || {
        gpui_platform::current_headless_renderer()
    });
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let test_env = runtime
        .block_on(async { TestEnvironment::new(runtime.clone()) })
        .expect("test environment");
    runtime.block_on(async { test_env.start_app(true).await.expect("start_app") });
    let session = test_env.session_arc();
    let engine = test_env
        .reactive_engine
        .get()
        .cloned()
        .expect("reactive engine after start_app");
    let debug_services = test_env.debug_services().cloned().expect("debug services");
    let bounds = BoundsRegistry::new();
    let rebind = app
        .update(|cx| {
            launch_holon_window_rebindable(
                session.clone(),
                engine.clone(),
                runtime.handle().clone(),
                NavigationState::new(),
                bounds.clone(),
                Some(debug_services.clone()),
                None,
                None,
                "Holon-Breadcrumb-ErrorToast",
                cx,
            )
        })
        .expect("window opened");
    let reported =
        pbt_harness::windowed_wide::resize_window(&mut app, rebind.window(), TAP_W, PHONE_H);
    assert_eq!(reported, TAP_W, "the window reports {reported}px");
    settle_frame(&app, &bounds, &runtime, &test_env, Duration::from_secs(30));

    let services: Arc<dyn BuilderServices> = engine.clone();
    navigate_main_to(&services, &EntityUri::block(MISSING_ROOT));
    runtime.block_on(test_env.settle());
    settle_frame(&app, &bounds, &runtime, &test_env, Duration::from_secs(60));

    let error = bounds.element_info(BREADCRUMB_ERROR_ID).unwrap_or_else(|| {
        panic!("vacuity: a view root with no row painted no {BREADCRUMB_ERROR_ID} line")
    });
    let full = error
        .displayed_text
        .as_deref()
        .expect("the error line records its text")
        .to_string();
    assert!(
        full.contains(MISSING_ROOT),
        "vacuity: the error line names another cause: {full:?}"
    );
    assert!(
        error.width >= MIN_TAP_W,
        "vacuity: the error line is {}px wide at {TAP_W}px, too narrow to tap",
        error.width
    );

    let interaction_tx = debug_services
        .interaction_tx
        .get()
        .expect("interaction_tx set by the window interaction pump")
        .clone();
    let app_ptr: *const HeadlessAppContext = &app;
    let driver = SimUserDriver::new(
        app_ptr,
        rebind.window(),
        bounds.clone(),
        engine.clone(),
        runtime.handle().clone(),
        interaction_tx,
    );
    let (x, y) = error.center();
    driver.click_point(x, y);
    settle_frame(&app, &bounds, &runtime, &test_env, Duration::from_secs(30));
    let reported =
        pbt_harness::windowed_wide::resize_window(&mut app, rebind.window(), PHONE_W, PHONE_H);
    assert_eq!(reported, PHONE_W, "the window reports {reported}px");
    settle_frame(&app, &bounds, &runtime, &test_env, Duration::from_secs(30));

    let toast: Vec<(String, holon_frontend::geometry::ElementInfo)> = bounds
        .all_elements()
        .into_iter()
        .filter(|(id, _)| id.starts_with(TOAST_LINE))
        .collect();
    let painted: Vec<String> = toast
        .iter()
        .filter_map(|(_, i)| i.displayed_text.as_deref().map(str::to_string))
        .collect();

    // No banner is up in this window, so a "Copy" painted after the tap is the
    // toast's.
    let copy = bounds
        .all_elements()
        .into_iter()
        .find(|(_, i)| i.displayed_text.as_deref() == Some(COPY_LABEL))
        .map(|(_, i)| i);
    let copied = copy.map(|c| {
        app.update(|cx| {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                "clipboard before the copy".to_string(),
            ))
        });
        let (x, y) = c.center();
        driver.click_point(x, y);
        settle_frame(&app, &bounds, &runtime, &test_env, Duration::from_secs(30));
        app.update(|cx| cx.read_from_clipboard())
            .and_then(|item| item.text())
    });

    drop(driver);
    drop(rebind);
    app.update(|cx| cx.shutdown());
    app.run_until_parked();
    std::mem::forget(app);
    std::mem::forget(test_env);

    let mut misses = Vec::new();
    if !painted.iter().any(|l| l.contains(MISSING_ROOT)) {
        misses.push(format!(
            "a tap on the breadcrumb error {full:?} opened no toast line with the full text; \
             toast lines: {painted:?}"
        ));
    }
    match copied {
        None => misses.push(format!("the error toast offers no {COPY_LABEL:?} control")),
        Some(Some(got)) if got.contains(MISSING_ROOT) => {}
        Some(got) => misses.push(format!(
            "{COPY_LABEL:?} on the error toast left {got:?} on the clipboard, not the full text"
        )),
    }
    assert!(misses.is_empty(), "{}", misses.join("\n"));
    pbt_harness::text_fit::assert_text_inside_window(&toast, PHONE_W, "the breadcrumb error toast");
}

/// How the caret reaches a block that the same gesture creates.
#[derive(Debug, Clone, Copy)]
enum Newborn {
    /// The first keystroke on a creation slot births the block.
    SlotKeystroke,
    /// Enter in a row splits it; the caret moves to the new half.
    EnterSplit,
}

fn path_of(env: &TestEnvironment, runtime: &tokio::runtime::Runtime, block: &EntityUri) -> bool {
    let sql = format!(
        "SELECT path FROM block_with_path WHERE id = '{}'",
        block.to_string().replace('\'', "''")
    );
    !runtime
        .block_on(env.query_sql(&sql))
        .unwrap_or_else(|e| panic!("read the path row of {block}: {e:#}"))
        .is_empty()
}

/// A block the caret names before its `block_with_path` row lands is pending,
/// not broken: once the row exists, the bar shows that block's trail and no
/// error, even when the row lands after the caret. Every gesture that seats
/// the caret on a block it creates in the same step takes this order.
///
/// A fixed list, not a proptest: each case drives a real window (seconds per
/// case), and the input space is the set of gestures that create the caret's
/// block.
#[test]
fn the_bar_follows_the_caret_onto_a_block_created_in_the_same_gesture() {
    use holon_frontend::row_origin::Caret;

    let assets: Arc<dyn AssetSource> = Arc::new(());
    let mut app = HeadlessAppContext::with_platform(real_text_system(), assets, || {
        gpui_platform::current_headless_renderer()
    });
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let env = runtime
        .block_on(async { TestEnvironment::new(runtime.clone()) })
        .expect("test environment");
    runtime.block_on(async { env.start_app(true).await.expect("start_app") });
    let session = env.session_arc();
    let engine = env
        .reactive_engine
        .get()
        .cloned()
        .expect("reactive engine after start_app");
    let debug_services = env.debug_services().cloned().expect("debug services");
    let bounds = BoundsRegistry::new();
    let rebind = app
        .update(|cx| {
            launch_holon_window_rebindable(
                session.clone(),
                engine.clone(),
                runtime.handle().clone(),
                NavigationState::new(),
                bounds.clone(),
                Some(debug_services.clone()),
                None,
                None,
                "Holon-Breadcrumb-Newborn",
                cx,
            )
        })
        .expect("window opened");
    pbt_harness::windowed_wide::resize_window(&mut app, rebind.window(), PHONE_W, PHONE_H);
    settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(30));
    runtime
        .block_on(graft_displayed_text_tree(&env))
        .expect("graft a page and navigate Main onto it");
    runtime.block_on(env.settle());
    settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));

    let interaction_tx = debug_services
        .interaction_tx
        .get()
        .expect("interaction_tx set by the window interaction pump")
        .clone();
    let app_ptr: *const HeadlessAppContext = &app;
    let driver = SimUserDriver::new(
        app_ptr,
        rebind.window(),
        bounds.clone(),
        engine.clone(),
        runtime.handle().clone(),
        interaction_tx,
    );
    let services: Arc<dyn BuilderServices> = engine.clone();

    for gesture in [Newborn::SlotKeystroke, Newborn::EnterSplit] {
        let label = format!("{gesture:?}");
        let before = match gesture {
            Newborn::SlotKeystroke => {
                let leaf = EntityUri::block(TAPPED_ROW);
                navigate_main_to(&services, &leaf);
                runtime.block_on(env.settle());
                settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));
                let Caret::Slot(slot) = engine.ui_state().caret() else {
                    panic!(
                        "vacuity: {label}: Main on the empty {leaf} must seat the caret on its \
                         creation slot; caret {:?}",
                        engine.ui_state().caret()
                    )
                };
                let before = engine.ui_state().focused_block();
                runtime
                    .block_on(driver.send_raw_keystroke("x", &[]))
                    .unwrap_or_else(|e| panic!("{label}: type into the slot {slot}: {e:#}"));
                before
            }
            Newborn::EnterSplit => {
                let zoom = EntityUri::block(ZOOM_ROW);
                navigate_main_to(&services, &zoom);
                runtime.block_on(env.settle());
                settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));
                let row = tap_target(engine.ui_state().focused_block());
                runtime
                    .block_on(async { driver.click_entity(&row, "main").await })
                    .unwrap_or_else(|e| panic!("{label}: tap {row}: {e:#}"));
                settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));
                let before = engine.ui_state().focused_block();
                assert_eq!(
                    before.as_ref(),
                    Some(&row),
                    "vacuity: {label}: the tap must put the caret in {row}"
                );
                runtime
                    .block_on(driver.send_raw_keystroke("enter", &[]))
                    .unwrap_or_else(|e| panic!("{label}: Enter in {row}: {e:#}"));
                before
            }
        };
        runtime.block_on(env.settle());
        settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));

        let newborn = engine
            .ui_state()
            .focused_block()
            .unwrap_or_else(|| panic!("vacuity: {label}: the gesture left no caret"));
        assert_ne!(
            Some(&newborn),
            before.as_ref(),
            "vacuity: {label}: the caret must move onto the block the gesture created"
        );
        assert!(
            path_of(&env, &runtime, &newborn),
            "{label}: {newborn} was created and the engine settled, but block_with_path has no \
             row for it"
        );
        assert_no_error_text(&bounds, &format!("{label}, caret on the newborn {newborn}"));
        let block = app.update(|cx| rebind.breadcrumb_block(cx));
        assert_eq!(
            block.as_ref(),
            Some(&newborn),
            "{label}: the bar must show the trail of the caret's newborn {newborn}; it shows \
             {block:?}"
        );
    }

    // The pending state ends: a caret block whose row never lands is an error.
    let ghost = EntityUri::block(MISSING_ROOT);
    holon_frontend::reactive::BuilderServices::set_focus(&*engine, Some(ghost.clone()));
    runtime.block_on(env.settle());
    settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));
    let snap = holon_layout_testing::snapshot::snapshot_from_provider(&bounds);
    let errors: Vec<&str> = snap
        .entries
        .iter()
        .filter_map(|(_, info)| info.displayed_text.as_deref())
        .filter(|text| text.starts_with("Breadcrumb unavailable"))
        .collect();
    assert!(
        errors
            .iter()
            .any(|e| e.contains(MISSING_ROOT) && e.contains("never landed")),
        "a caret on {ghost}, which has no row, must end in a painted error; errors {errors:?}"
    );

    drop(driver);
    drop(rebind);
    app.update(|cx| cx.shutdown());
    app.run_until_parked();
    std::mem::forget(app);
    std::mem::forget(env);
}
