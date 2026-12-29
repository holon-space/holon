//! A page draws while another writer changes its lines without a pause.
//!
//! The writer writes to `block_raw`, the way every store projection writes.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use holon::api::backend_engine::BackendEngine;
use holon::api::ui_watcher::watch_ui;
use holon::di::test_helpers::create_test_engine;
use holon_api::EntityUri;
use holon_api::UiEvent;
use holon_api::WatchHandle;
use proptest::prelude::*;

const PAGE: &str = "block:page";
const OTHER_PAGE: &str = "block:other-page";
/// Only the drawing with the page's new query holds this id.
const SIGN: &str = "block:nowhere";
const IN_TIME: Duration = Duration::from_secs(2);

async fn write(engine: &BackendEngine, statements: Vec<String>) {
    let statements = statements.into_iter().map(|sql| (sql, Vec::new()));
    engine
        .db_handle()
        .transaction(statements.collect())
        .await
        .expect("write");
}

async fn open(engine: &Arc<BackendEngine>) -> WatchHandle {
    let page = EntityUri::parse(PAGE).expect("a block uri");
    watch_ui(engine.clone(), page).await.expect("watch")
}

/// Waits for a drawing that holds `sign`.
async fn draws(watch: &mut WatchHandle, sign: &str) {
    loop {
        let event = watch.recv().await.expect("the watch goes on");
        if let UiEvent::Structure { render_expr, .. } = &event
            && format!("{render_expr:?}").contains(sign)
        {
            return;
        }
    }
}

/// Another writer sets the text of one line of `written` after the other. The
/// watched page then gets a query child: its drawing with the query comes in
/// time, whether the page was open before or opens now.
async fn draws_beside_a_writer(
    written: &str,
    lines: usize,
    open_before: bool,
) -> Result<(), TestCaseError> {
    let engine = create_test_engine().await.expect("boot an engine");
    let mut setup: Vec<String> = [PAGE, OTHER_PAGE]
        .iter()
        .flat_map(|id| {
            [
                format!(
                    "INSERT INTO block_raw (id, parent_id, content) VALUES ('{id}', \
                     'sentinel:no_parent', 'a page')"
                ),
                format!("INSERT INTO block_tags (block_id, tag) VALUES ('{id}', 'Page')"),
            ]
        })
        .collect();
    setup.extend((0..lines).map(|i| {
        format!(
            "INSERT INTO block_raw (id, parent_id, content) VALUES ('block:line-{i}', \
             '{written}', 'line')"
        )
    }));
    write(&engine, setup).await;
    let mut watch = None;
    if open_before {
        let mut open = open(&engine).await;
        draws(&mut open, "").await;
        watch = Some(open);
    }

    let writes = Arc::new(AtomicUsize::new(0));
    let writer = tokio::spawn({
        let (engine, writes) = (engine.clone(), writes.clone());
        async move {
            loop {
                let n = writes.fetch_add(1, Ordering::Relaxed);
                let line = n % lines;
                let update = format!(
                    "UPDATE block_raw SET content = 'text {n}' WHERE id = 'block:line-{line}'"
                );
                write(&engine, vec![update]).await;
            }
        }
    });
    while writes.load(Ordering::Relaxed) < 10 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    let query = format!(
        "INSERT INTO block_raw (id, parent_id, content, content_type, source_language) VALUES \
         ('{PAGE}::query', '{PAGE}', 'SELECT * FROM block WHERE parent_id = ''{SIGN}''', 'source', \
         'holon_sql')"
    );
    write(&engine, vec![query]).await;
    let written_before = writes.load(Ordering::Relaxed);
    let started = Instant::now();
    let mut watch = match watch {
        Some(watch) => watch,
        None => open(&engine).await,
    };
    let drawn = tokio::time::timeout(IN_TIME, draws(&mut watch, SIGN)).await;
    let beside = writes.load(Ordering::Relaxed) - written_before;
    writer.abort();
    prop_assert!(
        drawn.is_ok(),
        "{lines} lines of {written}, open before: {open_before}: no drawing in {:?} beside \
         {beside} writes",
        started.elapsed()
    );
    prop_assert!(!writer.await.expect_err("the writer never ends").is_panic());
    Ok(())
}

fn the_page_draws_beside_a_writer_of(written: &str) {
    let config = ProptestConfig {
        failure_persistence: None,
        max_shrink_iters: 4,
        ..ProptestConfig::with_cases(12)
    };
    proptest!(config, |(lines in 1..100usize, open_before: bool)| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(draws_beside_a_writer(written, lines, open_before))?;
    });
}

#[test]
fn a_page_draws_beside_a_writer_of_its_lines() {
    the_page_draws_beside_a_writer_of(PAGE);
}

/// The same load without a change of the page: it shows that a red of the test
/// above is not the load of the writer.
#[test]
fn a_page_draws_beside_a_writer_of_another_page() {
    the_page_draws_beside_a_writer_of(OTHER_PAGE);
}
