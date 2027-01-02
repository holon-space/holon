//! A page that closes gives its views back at once, also when nobody writes any
//! more. Each way to open one goes through its own forwarding tasks.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use holon::api::backend_engine::BackendEngine;
use holon::api::backend_engine::WatchViewKind;
use holon::testing::e2e_test_helpers::E2ETestContext;
use holon_api::EntityUri;
use holon_api::QueryEngine;
use holon_api::QueryLanguage;
use holon_api::Value;
use holon_api::render_requirements::RenderRequirements;
use holon_turso::matview_lease::MatviewStatsSnapshot;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;
use tokio_stream::StreamExt as _;

use crate::watch_context_membership_leak::block_engine;
use crate::watch_context_membership_leak::leaf_sql;

/// The idle views that the database keeps.
const KEPT: usize = 20;
const LIMIT: Duration = Duration::from_secs(20);
const BLOCKS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Way {
    /// The raw rows, as the MCP server reads them.
    Rows,
    /// The rows with their computed fields, as a page with its own query.
    Enriched,
    /// One view for all pages, with a key for each.
    Keyed,
    /// A page with its drawing.
    Drawn,
}

fn way() -> impl Strategy<Value = Way> {
    prop_oneof![
        Just(Way::Rows),
        Just(Way::Enriched),
        Just(Way::Keyed),
        Just(Way::Drawn)
    ]
}

#[derive(Debug, Clone)]
struct Page {
    way: Way,
    block: usize,
    /// The place in the order of the closings.
    closes: u8,
}

fn pages() -> impl Strategy<Value = Vec<Page>> {
    let page = (way(), 0..BLOCKS, any::<u8>()).prop_map(|(way, block, closes)| Page {
        way,
        block,
        closes,
    });
    proptest::collection::vec(page, 1..5)
}

fn block(n: usize) -> EntityUri {
    EntityUri::block(&format!("close-{n}"))
}

fn sql(n: usize) -> String {
    format!("SELECT id, content FROM block WHERE id = 'block:close-{n}'")
}

/// Open the page and read its first rows. Dropping the answer closes it.
async fn open(engine: &Arc<BackendEngine>, way: Way, n: usize) -> Box<dyn Send> {
    match way {
        Way::Rows => {
            let rows = engine.query_and_watch(sql(n), HashMap::new(), None).await;
            let mut rows = rows.expect("open the rows");
            rows.next().await.expect("the first rows");
            Box::new(rows)
        }
        Way::Enriched => {
            let rows = QueryEngine::watch_query(
                &**engine,
                &sql(n),
                QueryLanguage::HolonSql,
                HashMap::new(),
                None,
                RenderRequirements::none(),
            )
            .await;
            let mut rows = rows.expect("open the enriched rows");
            rows.next().await.expect("the first rows");
            Box::new(rows)
        }
        Way::Keyed => {
            let block = block(n);
            let rows = engine
                .query_and_watch_keyed(
                    leaf_sql(),
                    &format!("close:{block}"),
                    block.as_str(),
                    WatchViewKind::Leaf,
                )
                .await;
            let mut rows = rows.expect("open the keyed rows");
            rows.next().await.expect("the first rows");
            Box::new(rows)
        }
        Way::Drawn => {
            let handle = holon::api::watch_ui(engine.clone(), block(n)).await;
            let mut handle = handle.expect("open the page");
            handle.recv().await.expect("the first drawing");
            Box::new(handle)
        }
    }
}

async fn given_back(engine: &BackendEngine, start: MatviewStatsSnapshot) -> Result<(), String> {
    let deadline = Instant::now() + LIMIT;
    loop {
        let now = engine.db_handle().matview_stats();
        if now == start {
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(format!(
                "all pages are closed and nobody writes, and views are still in use: {now:?}, \
                 before the first page {start:?}"
            ));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn open_and_close(
    engine: &Arc<BackendEngine>,
    start: MatviewStatsSnapshot,
    pages: &[Page],
) -> Result<(), String> {
    let mut opened = Vec::new();
    for page in pages {
        opened.push((page.closes, open(engine, page.way, page.block).await));
    }
    let now = engine.db_handle().matview_stats();
    if now.active_leases < start.active_leases + pages.len() as u64 {
        return Err(format!(
            "{} pages are open and hold {now:?}, before the first page {start:?}",
            pages.len()
        ));
    }
    opened.sort_by_key(|(closes, _)| *closes);
    for page in opened {
        drop(page);
    }
    given_back(engine, start).await
}

async fn watch_views(engine: &BackendEngine) -> usize {
    engine
        .db_handle()
        .query(
            "SELECT name FROM sqlite_master WHERE type='view' AND name LIKE 'watch_view_%'",
            HashMap::new(),
        )
        .await
        .expect("list the views")
        .len()
}

async fn start() -> (E2ETestContext, MatviewStatsSnapshot) {
    let ctx = E2ETestContext::from_engine(block_engine().await.expect("engine"));
    for n in 0..BLOCKS {
        let fields = HashMap::from([
            ("id".into(), Value::String(block(n).to_string())),
            ("content".into(), Value::String(format!("text {n}"))),
            (
                "parent_id".into(),
                Value::String("sentinel:no_parent".into()),
            ),
        ]);
        ctx.execute_op("block", "create", fields)
            .await
            .expect("create a block");
    }
    let stats = ctx.service().engine().db_handle().matview_stats();
    (ctx, stats)
}

#[test]
fn a_closed_page_gives_its_views_back_on_a_quiet_database() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let (ctx, at_start) = runtime.block_on(start());
    let engine = ctx.service().engine().clone();

    for way in [Way::Rows, Way::Enriched, Way::Keyed, Way::Drawn] {
        let pages = [Page {
            way,
            block: 0,
            closes: 0,
        }];
        runtime
            .block_on(open_and_close(&engine, at_start, &pages))
            .unwrap_or_else(|e| panic!("one page, {way:?}: {e}"));
    }

    TestRunner::new(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&pages(), |pages| {
        runtime
            .block_on(open_and_close(&engine, at_start, &pages))
            .map_err(TestCaseError::fail)
    })
    .unwrap_or_else(|e| panic!("{e}"));

    // More pages than the database keeps views, each with a query of its own.
    runtime.block_on(async {
        for n in 0..KEPT + 5 {
            drop(open(&engine, Way::Enriched, 100 + n).await);
        }
        let most = at_start.leased_views as usize + KEPT;
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let now = watch_views(&engine).await;
            if now <= most {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "nobody writes, and {now} views stay in the file, at most {most} may"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    });
}
