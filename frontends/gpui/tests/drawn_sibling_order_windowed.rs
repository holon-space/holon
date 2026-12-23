//! The window draws siblings in the order of the store.
//!
//! Windowed because the headless snapshot draws a `live_query` without rows,
//! so the lines of the Journals feed exist only in the painted frame.
//!
//! Run with `--test-threads=1`: the gpui test platform holds thread-local
//! state.

use std::sync::Arc;

use gpui::AssetSource;
use gpui::HeadlessAppContext;
use holon_api::EntityUri;
use holon_frontend::user_driver::UserDriver;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::launch_holon_window_rebindable;
use holon_gpui::navigation_state::NavigationState;
use holon_integration_tests::pbt::window_slice::builders::window_wide;
use holon_integration_tests::pbt::window_slice::seed::JOURNALS_ID;
use holon_integration_tests::pbt::window_slice::seed::graft_empty_journal_day;
use holon_integration_tests::test_environment::TestEnvironment;
use holon_pbt_core::capabilities::SutLayout;

use crate::pbt_harness::settle::HANG_DEADLINE;
use crate::pbt_harness::settle::settle_window;
use crate::pbt_harness::sim_windowed_replay::SimUserDriver;

const DAY_ID: &str = "order-day";

/// A split mints a UUID, and every UUID sorts before an id that starts with
/// `z`. So a view that orders by id draws the new line above both of these.
const LINES: [(&str, &str); 2] = [("zz-line-1", "first line"), ("zz-line-2", "second line")];

/// `(id, sort_key, content)` of the day's children in store order.
async fn stored_lines(env: &TestEnvironment) -> Vec<(String, String, String)> {
    let rows = env
        .query_sql(&format!(
            "SELECT id, sort_key, content FROM block_raw WHERE parent_id = '{}' ORDER BY sort_key",
            EntityUri::block(DAY_ID)
        ))
        .await
        .expect("read the day's children");
    let col = |row: &holon_api::widget_spec::DataRow, name: &str| {
        row.get(name)
            .and_then(|v| v.as_string())
            .unwrap_or_else(|| panic!("child row without {name}: {row:?}"))
            .to_string()
    };
    rows.iter()
        .map(|r| (col(r, "id"), col(r, "sort_key"), col(r, "content")))
        .collect()
}

#[test]
fn enter_at_the_end_of_a_feed_line_draws_the_new_line_below_it() {
    let assets: Arc<dyn AssetSource> = Arc::new(());
    let mut app =
        HeadlessAppContext::with_platform(gpui_platform::current_text_system(), assets, || {
            gpui_platform::current_headless_renderer()
        });
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let env = runtime
        .block_on(async { TestEnvironment::new(runtime.clone()) })
        .expect("test environment");
    runtime.block_on(async { env.start_app(true).await.expect("start_app") });
    let session = env.session_arc();
    let engine = env.reactive_engine.get().cloned().expect("reactive engine");
    let debug_services = env.debug_services().cloned().expect("debug services");
    let bounds = BoundsRegistry::new();
    let rebind = app
        .update(|cx| {
            launch_holon_window_rebindable(
                session,
                engine.clone(),
                runtime.handle().clone(),
                NavigationState::new(),
                bounds.clone(),
                Some(debug_services.clone()),
                None,
                None,
                "Holon-Drawn-Sibling-Order",
                cx,
            )
        })
        .expect("window opened");
    let settle = |app: &HeadlessAppContext| {
        settle_window(
            app,
            &bounds,
            engine.ui_watermark(),
            &mut || runtime.block_on(env.settle()),
            HANG_DEADLINE,
        )
        .unwrap_or_else(|e| panic!("window settle: {e}"));
    };
    settle(&app);

    runtime
        .block_on(graft_empty_journal_day(&env, DAY_ID, "2026-12-31"))
        .expect("graft the day");
    for (id, content) in LINES {
        runtime
            .block_on(env.create_block(id, DAY_ID, content))
            .expect("graft a line of the day");
    }
    settle(&app);

    let interaction_tx = debug_services
        .interaction_tx
        .get()
        .expect("interaction_tx")
        .clone();
    let driver = SimUserDriver::new(
        &app,
        rebind.window(),
        bounds.clone(),
        engine.clone(),
        runtime.handle().clone(),
        interaction_tx,
    );
    let journals = EntityUri::block(JOURNALS_ID);
    runtime
        .block_on(async { driver.click_entity(&journals, "left_sidebar").await })
        .expect("open the Journals feed");
    settle(&app);

    let sut = window_wide(Box::new(bounds.clone()), engine.clone());
    // The day's lines from top to bottom, as `(id, y, text)`.
    let drawn_lines = |stored: &[(String, String, String)]| {
        let mut drawn: Vec<(String, f32, String)> = runtime
            .block_on(async { sut.rendered_elements().await })
            .into_iter()
            .filter(|e| matches!(e.widget_type.as_str(), "editable_text" | "rendered_text"))
            .filter_map(|e| {
                let id = e.entity_id?.to_string();
                stored
                    .iter()
                    .any(|(s, ..)| *s == id)
                    .then(|| (id, e.y, e.displayed_text.unwrap_or_default()))
            })
            .collect();
        drawn.sort_by(|a, b| a.1.total_cmp(&b.1));
        drawn.dedup_by(|a, b| a.0 == b.0);
        drawn
    };
    let drawn_ids =
        |lines: &[(String, f32, String)]| lines.iter().map(|l| l.0.clone()).collect::<Vec<_>>();
    let store_ids =
        |lines: &[(String, String, String)]| lines.iter().map(|l| l.0.clone()).collect::<Vec<_>>();

    let before = runtime.block_on(stored_lines(&env));
    assert_eq!(
        drawn_ids(&drawn_lines(&before)),
        store_ids(&before),
        "precondition: both lines are painted in store order before Enter"
    );

    let first = EntityUri::block(LINES[0].0);
    runtime
        .block_on(async { driver.click_entity(&first, "main").await })
        .expect("click the first line");
    settle(&app);
    for key in ["end", "enter"] {
        runtime
            .block_on(async { driver.send_raw_keystroke(key, &[]).await })
            .unwrap_or_else(|e| panic!("press {key}: {e}"));
    }
    settle(&app);

    let stored = runtime.block_on(stored_lines(&env));
    assert_eq!(
        stored.len(),
        3,
        "Enter makes one line in the store: {stored:?}"
    );
    assert_eq!(
        (
            stored[0].0.as_str(),
            stored[1].2.as_str(),
            stored[2].0.as_str()
        ),
        (first.as_str(), "", EntityUri::block(LINES[1].0).as_str()),
        "the store holds the new empty line directly after the line with the caret: {stored:?}"
    );
    let drawn = drawn_lines(&stored);
    assert_eq!(
        drawn_ids(&drawn),
        store_ids(&stored),
        "the Journals feed draws the lines of a day in another order than the store.\ndrawn, top \
         to bottom (id, y, text): {drawn:#?}\nstore (id, sort_key, text): {stored:#?}"
    );

    app.update(|cx| cx.shutdown());
    app.run_until_parked();
    std::mem::forget(app);
    std::mem::forget(env);
}
