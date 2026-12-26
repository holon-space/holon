//! A reader of the persisted document (snapshot plus log) is excluded while a
//! save holds the store's save lock, so it never sees a snapshot and a log that
//! belong to different moments. Nothing to draw: one writer beside one reader.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use holon_loro::DocScope;
use holon_loro::LoroDocumentStore;

const EDITS: usize = 200;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_beside_saves_holds_each_acknowledged_edit() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = LoroDocumentStore::new(dir.path().to_path_buf());
    let doc = store.get_doc(DocScope::Global).await.unwrap();
    doc.insert_text("body", 0, &"text ".repeat(4000)).unwrap();
    store.save_all().await.unwrap();
    let start = doc.with_read(|d| Ok(d.get_text("body").len_unicode()));
    let start = start.unwrap();

    let saved = Arc::new(AtomicUsize::new(0));
    let writer = tokio::spawn({
        let (store, saved) = (store.clone(), Arc::clone(&saved));
        async move {
            for n in 1..=EDITS {
                doc.insert_text("body", 0, "x").unwrap();
                // Into the log first, then into a snapshot with an empty log.
                store.save_all().await.unwrap();
                saved.store(n, Ordering::SeqCst);
                store.checkpoint().await.unwrap();
            }
        }
    });

    let mut reads = 0;
    while !writer.is_finished() {
        let before = saved.load(Ordering::SeqCst);
        let (read, _) = store.read_persisted(DocScope::Global).await.unwrap();
        let held = read.get_text("body").len_unicode() - start;
        assert!(held >= before, "read {held} edits, {before} were saved");
        reads += 1;
    }
    writer.await.unwrap();
    assert!(reads > 10, "only {reads} reads ran beside the saves");
}
