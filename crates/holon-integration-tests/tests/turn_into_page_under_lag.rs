#![cfg(feature = "pbt")]
//! "Turn into page" asks whether the page of the line's title has content.
//! That answer must come from the write authority: a projection that has not
//! caught up on a sentence typed a moment ago shows an empty page.
//!
//! An example, no property: the only input is the order "typed, asked,
//! projected", which the lag forces.
//!
//! ## Why this binary holds exactly ONE test
//!
//! Same reason as `projector_lag_lock.rs`: the lag is a process-global
//! environment variable read by the projector on every pass, so a second test
//! here would silently run under it.
//!
//! @pbt kind harness
//! @pbt covers turn-into-page-read-authority — text typed into the page
//! directly before the command is seen under projection lag

use std::collections::HashMap;
use std::sync::Arc;

use holon_api::Value;
use holon_api::link_parser::PageId;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;

/// Far wider than the race needs; the point is determinism, not calibration.
const LAG_MS: &str = "600";

const TYPED: &str = "Big Plan\nTyped just now.";

async fn page_text(world: &TestEnvironment, page: &str) -> Option<String> {
    let rows = world
        .query_sql(&format!(
            "SELECT content FROM block_raw WHERE id = '{page}'"
        ))
        .await
        .expect("query the projection");
    let content = rows.first()?.get("content")?;
    content.as_string().map(str::to_string)
}

#[test]
fn text_typed_directly_before_the_command_keeps_the_page() {
    // SAFETY: single-threaded test entry, before any engine, runtime or
    // projector task exists, and this binary holds no other test (module docs).
    unsafe {
        std::env::set_var("HOLON_TEST_PROJECTOR_LAG_MS", LAG_MS);
    }

    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("build runtime"),
    );
    rt.clone().block_on(async move {
        let page = PageId::for_path("Home/Big Plan").expect("page id");
        let page = page.as_str();
        let world = TestEnvironmentBuilder::new()
            .with_org_file(
                "Home.org",
                "#+ID: home\n* Big Plan\n:PROPERTIES:\n:ID: line\n:END:\n",
            )
            .with_org_file(
                "Home/Big Plan.org",
                format!("#+ID: {}\n", page.trim_start_matches("block:")),
            )
            .build(rt.clone())
            .await
            .expect("boot the vault");
        world.settle().await;

        let text = |s: &str| Value::String(s.to_string());
        let typed = HashMap::from([
            ("id".to_string(), text(page)),
            ("field".to_string(), text("content")),
            ("value".to_string(), text(TYPED)),
        ]);
        world
            .execute_operation("block", "set_field", typed)
            .await
            .expect("type into the page");
        assert_eq!(
            page_text(&world, page).await.as_deref(),
            Some("Big Plan"),
            "the projection already has the typed text, so this run does not exercise the lag \
             window at all — raise HOLON_TEST_PROJECTOR_LAG_MS"
        );
        let command = HashMap::from([("target".to_string(), text("block:line"))]);
        let outcome = world
            .execute_operation("block", "convert_block_to_page", command)
            .await;

        world.settle().await;
        assert_eq!(page_text(&world, page).await.as_deref(), Some(TYPED));
        let notice = format!("{:#}", outcome.expect_err("a page with text is refused"));
        assert!(notice.contains("Big Plan"), "names the page: {notice}");
    });
}
