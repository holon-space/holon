//! A person types a word in Holon and quits at once.

use holon_api::streaming::Batch;
use holon_api::streaming::BatchMetadata;
use holon_api::streaming::BatchWithMetadata;

use super::*;

/// Less than the time that a quit gives the file sync to hear the store.
const HELD: Duration = Duration::from_secs(2);

/// The router of the store's changes passes nothing on for [`HELD`]: it waits
/// for a lock after its next batch, which is for nobody.
fn hold_router(app: &TestEnvironment) {
    let engine = app.engine();
    let delivered = engine.matview_manager().delivery_changed();
    let (locks, locked) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _lock = delivered.borrow();
        locks.send(()).expect("the test waits");
        std::thread::sleep(HELD);
    });
    locked.recv().expect("the lock");
    let batch = BatchWithMetadata {
        inner: Batch { items: Vec::new() },
        metadata: BatchMetadata {
            relation_name: "nobody".to_string(),
            seq: engine.db_handle().cdc_emitted_watermark(),
            ..BatchMetadata::default()
        },
    };
    let sent = engine.db_handle().cdc_broadcast().send(batch);
    sent.expect("the router listens");
}

/// The words that are missing in the files after a quit, and all faults after
/// the next start.
async fn type_and_quit(
    rt: &Arc<tokio::runtime::Runtime>,
    loro: bool,
    times: usize,
) -> Result<Vec<String>> {
    let mut vault = Vault::open(rt, loro, 12).await?;
    vault.app.start_app(true).await?;
    vault.rest("the first start").await?;
    for nth in 0..times {
        hold_router(&vault.app);
        let before = vault.app.engine().db_handle().cdc_emitted_watermark();
        vault.act(Act::Type(nth, nth), true).await?;
        // Each change that the word makes has a higher number than `before`.
        let views = vault.app.engine().matview_manager();
        let routed = views.delivery_ledger().routed_through().0;
        println!("[quit] {nth}: before the word {before}, passed on {routed}");
        anyhow::ensure!(routed <= before, "the word is not on its way at the quit");
        vault.stop().await?;
        let in_files = vault.files()?;
        for page in &vault.pages {
            let there = typed(&in_files[&page.file].text);
            let lacks = page.words.iter().filter(|word| !there.contains(word));
            let lacks = lacks.map(|word| format!("{} lacks {word} after quit {nth}", page.file));
            vault.broken.extend(lacks);
        }
        vault.app.start_app(true).await?;
        vault.rest(&format!("the start after quit {nth}")).await?;
    }
    vault.stop().await?;
    Ok(vault.broken)
}

fn check(loro: bool, times: usize) {
    SpanCollector::global();
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    // The held router keeps its thread.
    builder.worker_threads(8).enable_all();
    attach_scope_to_runtime(&mut builder, begin_test_scope());
    let rt = Arc::new(builder.build().expect("tokio runtime"));
    let broken = rt.block_on(type_and_quit(&rt, loro, times));
    let broken = broken.unwrap_or_else(|e| panic!("{e:#}"));
    assert!(broken.is_empty(), "{broken:#?}");
}

/// Fixed case: the order of the answer, the router and the quit is the whole
/// input, and it is forced.
#[test]
fn a_word_typed_directly_before_the_quit_is_in_the_file_loro() {
    check(true, 3);
}

#[test]
fn a_word_typed_directly_before_the_quit_is_in_the_file_store() {
    check(false, 3);
}
