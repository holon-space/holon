//! A user edit or delete that lands while Holon writes a vault file back
//! survives: every write-back compares the file with what it read, and on a
//! mismatch reads the file again and merges the user's edit into the next
//! write.
//!
//! The FileSystem double edits or deletes the target as the controller hands
//! it the bytes to write — after the read the write is based on, before the
//! replacement. One test per write-back path.
//!
//! @pbt kind harness
//! @pbt covers writeback-compare-and-rename — a write-back never overwrites or
//! recreates a file the user changed after Holon read it

#![cfg(feature = "di")]

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use holon_api::block::Block;
use holon_api::entity_uri::EntityUri;
use holon_core::block_ordering::BlockOrdering;
use holon_core::traits::Result as OrderingResult;
use holon_filesystem::BlockChangeVerdict;
use holon_filesystem::BlockDelta;
use holon_filesystem::BlockReader;
use holon_filesystem::DocumentManager;
use holon_filesystem::FileSyncController;
use holon_filesystem::RealFileSystem;
use holon_filesystem::WritebackDisclosure;
use holon_filesystem::fs_port::FileMeta;
use holon_filesystem::fs_port::FileStamp;
use holon_filesystem::fs_port::FileSystem;
use holon_filesystem::fs_port::ScannedEntries;
use holon_filesystem::fs_port::StampedRead;
use holon_filesystem::fs_port::WriteBack;
use holon_orgmode::file_sync_controller::new_org_sync_controller;
use tracing::field::Field;
use tracing::field::Visit;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::layer::SubscriberExt;

const DOC_ID: &str = "20261005T120000";

/// Un-normalized: the headline has no `:ID:`, so the first ingest writes the
/// file back.
const CONTENT: &str = ":PROPERTIES:\n:ID: 20261005T120000\n:END:\n#+TITLE: Notes\n* Buy milk\n";

/// Siblings stand in the order of the list.
pub(crate) type Store = Arc<Mutex<Vec<Block>>>;

fn params_id(params: &holon_api::StorageEntity) -> EntityUri {
    let id = params
        .get("id")
        .and_then(|v| v.as_string())
        .expect("every ingest op names the block it acts on");
    EntityUri::parse(id).expect("the ingest names blocks by uri")
}

/// The block store: pages and their blocks in one list. Applies creates,
/// updates and deletes, so a re-ingest and a cascade are observable.
#[derive(Clone, Default)]
pub(crate) struct World {
    pub(crate) store: Store,
}

impl World {
    fn with_page(title: &str) -> Self {
        let world = Self::default();
        let mut page = Block::new_text(EntityUri::block(DOC_ID), EntityUri::no_parent(), title);
        page.set_page(true);
        world.put(page);
        world
    }

    fn put(&self, block: Block) {
        let mut store = self.store.lock().unwrap();
        match store.iter_mut().find(|b| b.id == block.id) {
            Some(held) => *held = block,
            None => store.push(block),
        }
    }

    pub(crate) fn block(&self, id: &EntityUri) -> Option<Block> {
        let store = self.store.lock().unwrap();
        store.iter().find(|b| b.id == *id).cloned()
    }

    fn page(&self) -> Block {
        self.block(&EntityUri::block(DOC_ID)).expect("the page")
    }

    fn block_with_text(&self, text: &str) -> Option<Block> {
        self.store
            .lock()
            .unwrap()
            .iter()
            .find(|b| !b.is_page() && b.content == text)
            .cloned()
    }

    fn texts(&self) -> Vec<String> {
        self.store
            .lock()
            .unwrap()
            .iter()
            .filter(|b| !b.is_page())
            .map(|b| b.content.clone())
            .collect()
    }

    fn descendants(&self, root: &EntityUri) -> Vec<Block> {
        let store = self.store.lock().unwrap();
        let mut out = Vec::new();
        let mut frontier = vec![root.clone()];
        while let Some(parent) = frontier.pop() {
            for block in store.iter().filter(|b| b.parent_id == parent) {
                frontier.push(block.id.clone());
                out.push(block.clone());
            }
        }
        out
    }
}

#[async_trait]
impl BlockOrdering for World {
    async fn place(
        &self,
        id: &EntityUri,
        parent: &EntityUri,
        after: Option<&EntityUri>,
    ) -> OrderingResult<()> {
        let mut store = self.store.lock().unwrap();
        let slot = |store: &[Block], id: &EntityUri| store.iter().position(|b| b.id == *id);
        let at = slot(&store, id).expect("the block to place");
        let mut block = store.remove(at);
        block.parent_id = parent.clone();
        let at = after.map_or(0, |after| {
            slot(&store, after).expect("the block before") + 1
        });
        store.insert(at, block);
        Ok(())
    }
    async fn prev_sibling(&self, _: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        Ok(None)
    }
    async fn next_sibling(&self, _: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        Ok(None)
    }
    async fn first_child(&self, _: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        Ok(None)
    }
    async fn last_child(&self, _: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        Ok(None)
    }
    async fn children(&self, parent: &EntityUri) -> OrderingResult<Vec<EntityUri>> {
        Ok(self
            .store
            .lock()
            .unwrap()
            .iter()
            .filter(|b| b.parent_id == *parent)
            .map(|b| b.id.clone())
            .collect())
    }
    async fn create_in_tree(
        &self,
        parent_id: &EntityUri,
        _: Option<&EntityUri>,
        id: &EntityUri,
        content: holon_api::BlockContent,
        properties: &HashMap<String, holon_api::Value>,
        edges: &holon_api::BlockEdges,
    ) -> OrderingResult<bool> {
        let mut block = Block::new_text(
            id.clone(),
            parent_id.clone(),
            content.as_text().unwrap_or(""),
        );
        block.properties = properties.clone();
        edges.apply_to(&mut block);
        self.put(block);
        Ok(false)
    }
    async fn update_in_tree(&self, params: holon_api::StorageEntity) -> OrderingResult<()> {
        let id = params_id(&params);
        let mut store = self.store.lock().unwrap();
        if let Some(existing) = store.iter_mut().find(|b| b.id == id) {
            if let Some(text) = params.get("content").and_then(|v| v.as_string()) {
                existing.content = text.to_string();
            }
        }
        Ok(())
    }
    async fn delete_in_tree(&self, params: holon_api::StorageEntity) -> OrderingResult<()> {
        let id = params_id(&params);
        self.store.lock().unwrap().retain(|b| b.id != id);
        Ok(())
    }
}

#[async_trait]
impl BlockReader for World {
    async fn get_blocks(&self, doc_id: &EntityUri) -> anyhow::Result<Vec<Block>> {
        Ok(self.descendants(doc_id))
    }
    async fn doc_block_topology(
        &self,
        doc_id: &EntityUri,
    ) -> anyhow::Result<Vec<(EntityUri, EntityUri)>> {
        Ok(self
            .descendants(doc_id)
            .into_iter()
            .map(|b| (b.id, b.parent_id))
            .collect())
    }
    async fn get_block_authoritative(&self, id: &EntityUri) -> anyhow::Result<Option<Block>> {
        Ok(self.block(id))
    }
    async fn iter_documents_with_blocks(&self) -> anyhow::Result<Vec<(EntityUri, Vec<Block>)>> {
        let pages: Vec<EntityUri> = self
            .store
            .lock()
            .unwrap()
            .iter()
            .filter(|b| b.is_page())
            .map(|b| b.id.clone())
            .collect();
        Ok(pages
            .into_iter()
            .map(|id| {
                let blocks = self.descendants(&id);
                (id, blocks)
            })
            .collect())
    }
}

#[async_trait]
impl DocumentManager for World {
    async fn find_by_parent_and_name(
        &self,
        parent_id: &EntityUri,
        title: &str,
    ) -> anyhow::Result<Option<Block>> {
        holon_filesystem::page_at_position(self.store.lock().unwrap().iter(), parent_id, title)
    }
    async fn create(&self, doc: Block) -> anyhow::Result<Block> {
        self.put(doc.clone());
        Ok(doc)
    }
    async fn get_by_id(&self, id: &EntityUri) -> anyhow::Result<Option<Block>> {
        Ok(self.block(id).filter(Block::is_page))
    }
    async fn update_metadata(&self, doc: &Block) -> anyhow::Result<()> {
        self.put(doc.clone());
        Ok(())
    }
}

/// What the user does to the target while Holon writes it back.
enum Interference {
    Edit(String),
    Delete,
    /// Atomically replace the file with its own bytes: a new stamp, the same
    /// content.
    RewriteSame,
    /// [`Interference::RewriteSame`] before every write, never disarmed.
    KeepRewritingSame,
}

fn rewrite_same(path: &Path) {
    let bytes = std::fs::read(path).unwrap();
    let temp = path.with_extension("org.rewrite");
    std::fs::write(&temp, bytes).unwrap();
    std::fs::rename(&temp, path).unwrap();
}

/// What happens to the target right after Holon's next write of it landed,
/// before Holon reads it back.
enum AfterWrite {
    Save(String),
    /// Holon's next read of the target fails.
    FailTheRead(std::io::ErrorKind),
}

/// Applies the armed interference to `target` when the controller hands it
/// bytes for that path, then lets the write proceed.
struct InterferesBeforeWrite {
    inner: RealFileSystem,
    target: PathBuf,
    armed: Mutex<Option<Interference>>,
    after_write: Mutex<Option<AfterWrite>>,
    failing_read: Mutex<Option<std::io::ErrorKind>>,
    fired: AtomicBool,
}

impl InterferesBeforeWrite {
    fn new(target: PathBuf) -> Self {
        Self {
            inner: RealFileSystem,
            target,
            armed: Mutex::new(None),
            after_write: Mutex::new(None),
            failing_read: Mutex::new(None),
            fired: AtomicBool::new(false),
        }
    }

    fn arm(&self, interference: Interference) {
        *self.armed.lock().unwrap() = Some(interference);
    }

    fn arm_after_write(&self, after: AfterWrite) {
        *self.after_write.lock().unwrap() = Some(after);
    }

    fn assert_fired_after_write(&self) {
        assert!(
            self.after_write.lock().unwrap().is_none()
                && self.failing_read.lock().unwrap().is_none(),
            "no write of {} landed and was read back, so this test proves nothing",
            self.target.display(),
        );
    }

    fn disarm(&self) {
        *self.armed.lock().unwrap() = None;
    }

    fn interfere(&self, path: &Path) {
        if path != self.target {
            return;
        }
        let mut armed = self.armed.lock().unwrap();
        match armed.take() {
            Some(Interference::Edit(bytes)) => std::fs::write(path, bytes).unwrap(),
            Some(Interference::Delete) => std::fs::remove_file(path).unwrap(),
            Some(Interference::RewriteSame) => rewrite_same(path),
            Some(Interference::KeepRewritingSame) => {
                rewrite_same(path);
                *armed = Some(Interference::KeepRewritingSame);
            }
            None => return,
        }
        self.fired.store(true, Ordering::SeqCst);
    }

    fn assert_fired(&self) {
        assert!(
            self.fired.load(Ordering::SeqCst),
            "the controller never wrote {} back, so this test proves nothing",
            self.target.display(),
        );
    }
}

#[async_trait]
impl FileSystem for InterferesBeforeWrite {
    async fn read_to_string(&self, path: &Path) -> std::io::Result<String> {
        if path == self.target {
            if let Some(kind) = self.failing_read.lock().unwrap().take() {
                return Err(std::io::Error::new(kind, "injected read error"));
            }
        }
        self.inner.read_to_string(path).await
    }
    async fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        self.inner.read(path).await
    }
    async fn read_stamped(&self, path: &Path) -> std::io::Result<StampedRead> {
        self.inner.read_stamped(path).await
    }
    async fn write(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        self.interfere(path);
        self.inner.write(path, contents).await
    }
    async fn write_if_unchanged(
        &self,
        path: &Path,
        expected: &FileStamp,
        contents: &[u8],
    ) -> std::io::Result<WriteBack> {
        self.interfere(path);
        let written = self
            .inner
            .write_if_unchanged(path, expected, contents)
            .await?;
        if path == self.target && written == WriteBack::Written {
            match self.after_write.lock().unwrap().take() {
                Some(AfterWrite::Save(text)) => std::fs::write(path, text).unwrap(),
                Some(AfterWrite::FailTheRead(kind)) => {
                    *self.failing_read.lock().unwrap() = Some(kind);
                }
                None => {}
            }
        }
        Ok(written)
    }
    async fn remove(&self, path: &Path) -> std::io::Result<()> {
        self.inner.remove(path).await
    }
    async fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.inner.create_dir_all(path).await
    }
    async fn scan_directory(&self, root: &Path) -> std::io::Result<ScannedEntries> {
        self.inner.scan_directory(root).await
    }
    async fn metadata(&self, path: &Path) -> std::io::Result<FileMeta> {
        self.inner.metadata(path).await
    }
    fn exists(&self, path: &Path) -> bool {
        self.inner.exists(path)
    }
    async fn read_own_file(&self, path: &std::path::Path) -> std::io::Result<Option<String>> {
        self.inner.read_own_file(path).await
    }
    async fn read_exchange_slot(
        &self,
        page: &std::path::Path,
        recorded: Option<u64>,
    ) -> std::io::Result<Option<holon_filesystem::fs_port::SlotText>> {
        self.inner.read_exchange_slot(page, recorded).await
    }
    fn list_dir(&self, dir: &Path) -> std::io::Result<Vec<std::path::PathBuf>> {
        self.inner.list_dir(dir)
    }
    fn entry_at(
        &self,
        path: &Path,
    ) -> std::io::Result<Option<holon_filesystem::state_dir::EntryKind>> {
        self.inner.entry_at(path)
    }
    fn create_dir(&self, path: &Path) -> std::io::Result<()> {
        self.inner.create_dir(path)
    }
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        self.inner.canonicalize(path)
    }
}

/// Records the write-back and ingest conditions as `<signal> <path>`.
#[derive(Default)]
struct Disclosures(Mutex<Vec<String>>);

impl Disclosures {
    fn record(&self, signal: &str, path: &Path) {
        self.0
            .lock()
            .unwrap()
            .push(format!("{signal} {}", path.display()));
    }

    /// Every path `signal` named.
    fn paths(&self, signal: &str) -> Vec<PathBuf> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|s| s.strip_prefix(signal)?.strip_prefix(' '))
            .map(PathBuf::from)
            .collect()
    }

    fn of(&self, signal: &str, path: &Path) -> usize {
        let wanted = format!("{signal} {}", path.display());
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|s| **s == wanted)
            .count()
    }
}

impl WritebackDisclosure for Disclosures {
    fn writeback_degraded(&self, _: &str) {}
    fn writeback_stalled(&self, path: &Path, _: &str) {
        self.record("stalled", path);
    }
    fn writeback_resumed(&self, path: &Path) {
        self.record("resumed", path);
    }
    fn ingest_refused(&self, path: &Path, _: &str, _: &str) {
        self.record("ingest_refused", path);
    }
    fn ingest_recovered(&self, _: &Path) {}
    fn shared_page_file_gone(&self, _: &Path) {}
    fn vault_file_emptied(&self, _: &Path, _: &str) {}
    fn writeback_lossy(&self, _: &Path, _: &str) {}
    fn writeback_faithful(&self, _: &Path) {}
    fn block_in_two_files(
        &self,
        _: &EntityUri,
        _: &EntityUri,
        _: Option<&Path>,
        _: &[&Path],
        _: bool,
    ) {
    }
    fn deleted_block_kept_in_file(&self, _: &EntityUri, _: &Path) {}
    fn deletion_undone(&self, _: &EntityUri, _: &Path, _: &[&Path]) {}
    fn undone_deletion_resolved(&self, _: &EntityUri) {}
    fn deletion_ended_by_edit(&self, _: &EntityUri, _: &Path) {}
    fn deleted_block_changed_in_holon(&self, _: &EntityUri, path: &Path) {
        self.record("deleted_block_changed_in_holon", path);
    }
    fn companion_page_id_overruled(&self, _: &str, _: &EntityUri, _: &EntityUri) {}
    fn file_edit_overruled(
        &self,
        _: &EntityUri,
        path: &Path,
        _: &str,
        _: holon_conditions::HolonChange,
        conflict_copy: &Path,
    ) {
        self.record("file_edit_overruled", path);
        self.record("conflict_copy", conflict_copy);
    }
    fn holon_edit_overruled(
        &self,
        _: &holon_api::EntityUri,
        _: &Path,
        _: &str,
        _: &[String],
        _: &Path,
    ) {
    }
    fn vault_sync_not_started(&self, _: &Path, _: &str) {}
    fn vault_state_unreadable(&self, _: &Path, _: &Path, _: &str) {}
    fn vault_start_incomplete(&self, _: &Path, _: &str, _: &str) {}
    fn vault_backlog_ingesting(&self, _: &Path, _: usize, _: usize) {}
    fn vault_backlog_ingested(&self, _: &Path) {}
    fn written_files_unrecorded(&self, _: &Path, _: &[&Path], _: &str) {}
    fn written_files_recorded(&self, _: &Path) {}
    fn deleted_block_gone_from_file(&self, _: &EntityUri) {}
    fn block_in_one_file_again(&self, _: &EntityUri) {}
}

/// Every WARN event's fields, rendered as `name=value` pairs.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

struct FieldsVisitor<'a>(&'a mut String);

impl Visit for FieldsVisitor<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write;
        write!(self.0, "{}={:?} ", field.name(), value).unwrap();
    }
}

impl<S: tracing::Subscriber> Layer<S> for Warnings {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        if *event.metadata().level() == tracing::Level::WARN {
            let mut fields = String::new();
            event.record(&mut FieldsVisitor(&mut fields));
            self.0.lock().unwrap().push(fields);
        }
    }
}

impl Warnings {
    fn naming(&self, path: &Path) -> usize {
        let path = path.display().to_string();
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|w| w.contains(&path))
            .count()
    }
}

struct Harness {
    _tmp: tempfile::TempDir,
    path: PathBuf,
    world: World,
    fs: Arc<InterferesBeforeWrite>,
    disclosed: Arc<Disclosures>,
    refused: holon_net_shell::Shell,
    controller: FileSyncController,
}

impl Harness {
    fn new(world: World) -> Self {
        Self::with_backoff(world, holon_filesystem::writeback_net::CATCH_UP_BACKOFF)
    }

    fn with_backoff(world: World, backoff: Duration) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let path = root.join("Notes.org");
        let fs = Arc::new(InterferesBeforeWrite::new(path.clone()));
        let disclosed = Arc::new(Disclosures::default());
        let refused =
            holon_net_shell::Shell::new(holon_filesystem::writeback_net::net_with_backoff(backoff))
                .expect("the write-back net loads");
        let controller = new_org_sync_controller(
            Arc::new(world.clone()),
            Arc::new(world.clone()),
            root,
            Arc::new(world.clone()),
            fs.clone(),
            std::sync::Arc::new(holon_api::SystemClock),
        )
        .with_writeback_disclosure(disclosed.clone())
        .with_writeback_net(refused.clone());
        Self {
            _tmp: tmp,
            path,
            world,
            fs,
            disclosed,
            refused,
            controller,
        }
    }

    /// A tracked `Notes.org` whose first ingest and normalization write-back
    /// already ran.
    async fn ingested() -> Self {
        Self::ingested_with(Self::new(World::with_page("Notes"))).await
    }

    /// [`Self::ingested`] whose catch-up retries wait an hour, so a write
    /// the disk did not take stays pending for the whole test.
    async fn ingested_with_held_retry() -> Self {
        Self::ingested_with(Self::with_backoff(
            World::with_page("Notes"),
            Duration::from_secs(3600),
        ))
        .await
    }

    async fn ingested_with(mut h: Self) -> Self {
        std::fs::write(&h.path, CONTENT).unwrap();
        let _ = h
            .controller
            .on_file_changed(&h.path)
            .await
            .expect("the first ingest completes");
        assert!(
            h.world.block_with_text("Buy milk").is_some(),
            "the fixture ingests its block"
        );
        h
    }

    fn disk(&self) -> String {
        std::fs::read_to_string(&self.path).unwrap()
    }

    /// The store edit a block-driven write-back renders.
    fn edit_store(&self) -> Block {
        let mut block = self
            .world
            .block_with_text("Buy milk")
            .expect("the fixture block");
        block.content = "Buy oat milk".to_string();
        self.world.put(block.clone());
        block
    }

    /// A line that only the store holds, last on the page.
    fn add_line_to_store(&self) -> Block {
        let mut block = Block::new_text(
            EntityUri::block("plants-1"),
            EntityUri::block(DOC_ID),
            "Water plants",
        );
        block.set_page(false);
        self.world.put(block.clone());
        block
    }

    async fn block_changed(&mut self, block: &Block) {
        let doc = EntityUri::block(DOC_ID);
        self.controller
            .seed_holder_from_authority(&doc)
            .await
            .expect("seed the holder");
        self.controller
            .on_block_changed(
                &doc,
                &BlockDelta::Upsert {
                    block: block.clone(),
                    prev: None,
                },
            )
            .await
            .map_or_else(
                |e| {
                    assert!(
                        holon_filesystem::already_disclosed(&e),
                        "the block-driven write-back failed: {e:#}"
                    )
                },
                |_| (),
            );
    }

    /// Runs the write-back net's retries until every file is settled. In this
    /// harness only a retry coming due moves the net, so each round waits
    /// for the earliest due retry.
    async fn settle(&mut self) {
        use holon_filesystem::writeback_net as wn;
        for _ in 0..50 {
            self.controller
                .drive_writeback_net()
                .await
                .expect("the write-back net runs");
            let unsettled = self.refused.read(wn::unsettled);
            if unsettled.is_empty() {
                return;
            }
            let due = self.refused.read(|exec| {
                unsettled
                    .iter()
                    .filter_map(|doc| wn::retry_due(exec, doc))
                    .min()
            });
            let due = due.unwrap_or_else(|| {
                panic!(
                    "the driven write-back net owes {unsettled:?} with no retry pending: {:?}",
                    self.converged(&unsettled)
                )
            });
            tokio::time::sleep(due.saturating_sub(self.refused.now())).await;
        }
        let unsettled = self.refused.read(wn::unsettled);
        panic!(
            "the write-back net did not settle within 50 retries: {:?}",
            self.converged(&unsettled)
        );
    }

    fn converged(
        &self,
        docs: &[String],
    ) -> Vec<(
        String,
        Result<(), holon_filesystem::writeback_net::NotConverged>,
    )> {
        self.refused.read(|exec| {
            docs.iter()
                .map(|doc| {
                    (
                        doc.clone(),
                        holon_filesystem::writeback_net::converged(exec, doc),
                    )
                })
                .collect()
        })
    }

    /// One poll tick: the tracked-file backstop, then new-file discovery.
    async fn poll(&mut self) {
        self.controller
            .poll_tracked_files()
            .await
            .expect("the poll backstop runs");
        self.controller
            .poll_new_files()
            .await
            .expect("the new-file discovery runs");
    }

    fn sorted_texts(&self) -> Vec<String> {
        let mut texts = self.world.texts();
        texts.sort();
        texts
    }
}

#[tokio::test]
async fn ingest_normalization_keeps_an_edit_made_during_the_write() {
    let mut h = Harness::new(World::with_page("Notes"));
    std::fs::write(&h.path, CONTENT).unwrap();
    h.fs.arm(Interference::Edit(format!("{CONTENT}* Call mom\n")));

    let _ = h
        .controller
        .on_file_changed(&h.path)
        .await
        .expect("the ingest completes");
    h.fs.assert_fired();
    h.settle().await;
    let disk = h.disk();
    assert!(
        disk.contains("Call mom") && disk.contains("Buy milk"),
        "the normalization write-back overwrote the user's edit: {disk:?}"
    );
    assert!(
        h.world.block_with_text("Call mom").is_some(),
        "the edit was never ingested: {:?}",
        h.world.texts(),
    );
}

#[tokio::test]
async fn ingest_normalization_keeps_a_delete_made_during_the_write() {
    let mut h = Harness::new(World::with_page("Notes"));
    std::fs::write(&h.path, CONTENT).unwrap();
    h.fs.arm(Interference::Delete);

    let _ = h
        .controller
        .on_file_changed(&h.path)
        .await
        .expect("the ingest completes");
    h.fs.assert_fired();
    assert!(
        !h.path.exists(),
        "the normalization write-back recreated the deleted file"
    );

    h.poll().await;
    assert!(
        h.world.block_with_text("Buy milk").is_none(),
        "the delete never cascaded: {:?}",
        h.world.texts(),
    );
}

#[tokio::test]
async fn block_write_back_keeps_an_edit_made_during_the_write() {
    let mut h = Harness::ingested().await;
    let edit = format!("{}* Call mom\n", h.disk());
    h.fs.arm(Interference::Edit(edit));

    let block = h.edit_store();
    h.block_changed(&block).await;
    h.fs.assert_fired();
    h.settle().await;
    let disk = h.disk();
    assert!(
        disk.contains("Call mom") && disk.contains("Buy oat milk"),
        "the block write-back did not keep both edits: {disk:?}"
    );
    assert!(
        h.world.block_with_text("Call mom").is_some(),
        "the edit was never ingested: {:?}",
        h.world.texts(),
    );
}

#[tokio::test]
async fn block_write_back_keeps_a_delete_made_during_the_write() {
    let mut h = Harness::ingested().await;
    h.fs.arm(Interference::Delete);

    let block = h.edit_store();
    h.block_changed(&block).await;
    h.fs.assert_fired();
    assert!(
        !h.path.exists(),
        "the block write-back recreated the deleted file"
    );

    h.poll().await;
    assert!(
        h.world.block_with_text("Buy oat milk").is_none(),
        "the delete never cascaded: {:?}",
        h.world.texts(),
    );
}

#[tokio::test]
async fn re_render_keeps_an_edit_made_during_the_write() {
    let mut h = Harness::ingested().await;
    let edit = format!("{}* Call mom\n", h.disk());
    h.fs.arm(Interference::Edit(edit));

    h.edit_store();
    h.controller
        .re_render_all_tracked(&HashSet::new())
        .await
        .expect("the re-render runs");
    h.fs.assert_fired();
    h.settle().await;
    let disk = h.disk();
    assert!(
        disk.contains("Call mom") && disk.contains("Buy oat milk"),
        "the re-render did not keep both edits: {disk:?}"
    );
    assert!(
        h.world.block_with_text("Call mom").is_some(),
        "the edit was never ingested: {:?}",
        h.world.texts(),
    );
}

const USER_FILE: &str = "#+TITLE: Notes\n* Written by the user\n";

#[tokio::test]
async fn fileless_page_sweep_keeps_a_file_the_user_created_during_the_write() {
    let world = World::with_page("Notes");
    let mut child = Block::new_text(
        EntityUri::block("child-1"),
        EntityUri::block(DOC_ID),
        "Buy milk",
    );
    child.set_page(false);
    world.put(child);
    let mut h = Harness::new(world);
    h.fs.arm(Interference::Edit(USER_FILE.to_string()));

    h.controller
        .materialize_missing_page_files()
        .await
        .expect("the sweep runs");
    h.fs.assert_fired();
    assert_eq!(
        h.disk(),
        USER_FILE,
        "the fileless-page sweep overwrote the file the user created"
    );
}

#[tokio::test]
async fn page_identity_file_keeps_a_file_the_user_created_during_the_write() {
    let mut h = Harness::new(World::with_page("Notes"));
    h.fs.arm(Interference::Edit(USER_FILE.to_string()));

    let page = h.world.page();
    h.block_changed(&page).await;
    h.fs.assert_fired();
    assert!(
        h.disk().contains("Written by the user"),
        "the page identity file overwrote the file the user created: {:?}",
        h.disk(),
    );
}

#[tokio::test]
async fn ingest_normalization_lands_over_a_rewrite_of_the_same_bytes() {
    let mut h = Harness::new(World::with_page("Notes"));
    std::fs::write(&h.path, CONTENT).unwrap();
    h.fs.arm(Interference::RewriteSame);

    let _ = h
        .controller
        .on_file_changed(&h.path)
        .await
        .expect("the ingest completes");
    h.fs.assert_fired();
    h.settle().await;
    assert_ne!(
        h.disk(),
        CONTENT,
        "the normalization write-back was dropped although the file kept the bytes it was \
         rendered from"
    );
}

#[tokio::test]
async fn block_write_back_lands_over_a_rewrite_of_the_same_bytes() {
    let mut h = Harness::ingested().await;
    h.fs.arm(Interference::RewriteSame);

    let block = h.edit_store();
    h.block_changed(&block).await;
    h.fs.assert_fired();
    h.settle().await;
    assert!(
        h.disk().contains("Buy oat milk"),
        "the block write-back was dropped although the file kept the bytes it was rendered \
         from: {:?}",
        h.disk(),
    );

    h.poll().await;
    assert!(
        h.disk().contains("Buy oat milk"),
        "the poll reverted the write-back: {:?}",
        h.disk(),
    );
}

#[tokio::test]
async fn block_write_back_discloses_a_file_that_keeps_rewriting_its_own_bytes() {
    let mut h = Harness::ingested().await;
    let before = h.disk();
    h.fs.arm(Interference::KeepRewritingSame);

    let block = h.edit_store();
    let doc = EntityUri::block(DOC_ID);
    h.controller
        .seed_holder_from_authority(&doc)
        .await
        .expect("seed the holder");
    let err = h
        .controller
        .on_block_changed(&doc, &BlockDelta::Upsert { block, prev: None })
        .await
        .expect_err("a write-back that can never land is an error, not a silent drop");
    h.fs.assert_fired();
    assert!(
        format!("{err:#}").contains("another process saved the file"),
        "the error does not name the condition: {err:#}"
    );
    assert_eq!(
        h.disclosed.of("stalled", &h.path),
        1,
        "the stalled write-back raises no write-back condition"
    );
    assert!(
        holon_filesystem::already_disclosed(&err),
        "the disclosed stall is not marked as disclosed, so the caller logs it again at \
         ERROR: {err:#}"
    );
    assert_eq!(h.disk(), before, "the file is not touched");
}

// The tests of a save or an error right after a write are fixed cases: each
// injects one fault at one step, and the whole-vault runner of
// `a_change_in_holon_reaches_its_files_whole` draws the save among other edits.

/// A save from a read before Holon's write, over that write, takes nothing
/// from the store on any path that writes the page.
#[tokio::test]
async fn a_save_of_older_text_over_holons_write_keeps_holons_new_line() {
    for re_render in [false, true] {
        let mut h = Harness::ingested().await;
        h.fs.arm_after_write(AfterWrite::Save(format!("{}* Call mom\n", h.disk())));

        let block = h.add_line_to_store();
        if re_render {
            h.controller
                .re_render_all_tracked(&HashSet::new())
                .await
                .expect("the re-render runs");
        } else {
            h.block_changed(&block).await;
        }
        h.fs.assert_fired_after_write();
        h.poll().await;
        h.settle().await;

        let mut on_disk = headlines(&h);
        on_disk.sort();
        let want = ["Buy milk", "Call mom", "Water plants"];
        assert_eq!(h.sorted_texts(), want, "re_render {re_render}");
        assert_eq!(on_disk, want, "re_render {re_render}");
    }
}

/// The user's save changes the line that Holon writes. It lands inside Holon's
/// write, or after it from a read before it.
/// Fixed cases, not a PBT: two instants on two write paths, all of them run.
#[tokio::test]
async fn a_save_of_the_line_that_holon_writes_leaves_both_texts() {
    for re_render in [false, true] {
        for after_the_write in [false, true] {
            println!("re_render {re_render}, after the write {after_the_write}");
            let mut h = Harness::ingested().await;
            let line = h.world.block_with_text("Buy milk").unwrap();
            let save = h.disk().replace("Buy milk", "Buy soy milk");
            if after_the_write {
                h.fs.arm_after_write(AfterWrite::Save(save));
            } else {
                h.fs.arm(Interference::Edit(save));
            }

            let block = h.edit_store();
            if re_render {
                h.controller
                    .re_render_all_tracked(&HashSet::new())
                    .await
                    .expect("the re-render runs");
            } else {
                h.block_changed(&block).await;
            }
            if after_the_write {
                h.fs.assert_fired_after_write();
            } else {
                h.fs.assert_fired();
            }
            h.poll().await;
            h.settle().await;

            assert_the_stores_line_stands(&h, line.id);
            assert_eq!(headlines(&h), ["Buy oat milk"]);
        }
    }
}

/// A save that puts the text from before Holon's write back over it: Holon's
/// change is not on disk, so the write-back is disclosed until its retry lands.
#[tokio::test]
async fn a_save_of_the_text_before_holons_write_is_disclosed_until_the_retry_lands() {
    let mut h = Harness::ingested().await;
    let before = h.disk();
    h.fs.arm_after_write(AfterWrite::Save(before.clone()));

    let block = h.edit_store();
    h.block_changed(&block).await;
    h.fs.assert_fired_after_write();
    assert_eq!(h.disk(), before, "the save stands until the retry");
    assert_eq!(h.disclosed.of("stalled", &h.path), 1);
    assert_eq!(h.disclosed.of("resumed", &h.path), 0);

    h.settle().await;
    assert_eq!(headlines(&h), ["Buy oat milk"]);
    assert_eq!(h.world.texts(), ["Buy oat milk"]);
    assert_eq!(h.disclosed.of("stalled", &h.path), 1);
    assert_eq!(h.disclosed.of("resumed", &h.path), 1);
}

/// A save of Holon's own text after its write is a save from a read of that
/// write: a line that the user deletes next was known to the user.
#[tokio::test]
async fn a_save_of_holons_own_text_moves_the_base_forward() {
    let mut h = Harness::ingested().await;
    let block = h.add_line_to_store();
    // The text Holon writes, taken from a run without a save.
    h.block_changed(&block).await;
    let holons = h.disk();
    assert_eq!(headlines(&h), ["Buy milk", "Water plants"]);

    let mut h = Harness::ingested().await;
    let holons = holons.replace(
        &id_on_disk(&holons, "Buy milk"),
        &id_on_disk(&h.disk(), "Buy milk"),
    );
    h.fs.arm_after_write(AfterWrite::Save(holons.clone()));
    let block = h.add_line_to_store();
    h.block_changed(&block).await;
    h.fs.assert_fired_after_write();
    assert_eq!(h.disk(), holons, "the save is Holon's text");
    assert_eq!(h.disclosed.of("stalled", &h.path), 0);

    std::fs::write(&h.path, without_line(&holons, "Water plants")).unwrap();
    h.poll().await;
    h.settle().await;
    assert_eq!(h.world.texts(), ["Buy milk"]);
    assert_eq!(headlines(&h), ["Buy milk"]);
}

/// A read-back that fails does not tell what the page holds: the write is
/// disclosed as failed, and its text, which is on the page, is no edit of the
/// user when Holon changes the line again. The kinds are those that say of a
/// write that it never reached the page, and one that does not.
#[tokio::test]
async fn a_failed_read_back_is_an_error_that_leaves_the_page_unknown() {
    use std::io::ErrorKind;
    for kind in [
        ErrorKind::AlreadyExists,
        ErrorKind::Unsupported,
        ErrorKind::ReadOnlyFilesystem,
        ErrorKind::PermissionDenied,
    ] {
        let mut h = Harness::ingested_with_held_retry().await;
        h.fs.arm_after_write(AfterWrite::FailTheRead(kind));
        let block = h.edit_store();
        let doc = EntityUri::block(DOC_ID);
        h.controller
            .seed_holder_from_authority(&doc)
            .await
            .expect("seed the holder");
        let err = h
            .controller
            .on_block_changed(
                &doc,
                &BlockDelta::Upsert {
                    block: block.clone(),
                    prev: None,
                },
            )
            .await
            .expect_err("a write whose page Holon cannot read is no landed write");
        h.fs.assert_fired_after_write();
        assert!(
            format!("{err:#}").contains("cannot read it back"),
            "{kind:?}: {err:#}"
        );
        assert_eq!(h.disclosed.of("stalled", &h.path), 1, "{kind:?}");
        assert_eq!(headlines(&h), ["Buy oat milk"], "{kind:?}");

        let mut again = block;
        again.content = "Buy soy milk".to_string();
        h.world.put(again.clone());
        h.block_changed(&again).await;
        assert_eq!(h.world.texts(), ["Buy soy milk"], "{kind:?}");
        assert_eq!(headlines(&h), ["Buy soy milk"], "{kind:?}");
        assert_eq!(
            h.disclosed.of("file_edit_overruled", &h.path),
            0,
            "{kind:?}: Holon's own text was read as an edit of the user"
        );
        assert_eq!(h.disclosed.of("resumed", &h.path), 1, "{kind:?}");
    }
}

/// A stalled write-back is disclosed for its file and retried until it lands.
#[tokio::test]
async fn ingest_normalization_discloses_a_file_that_keeps_rewriting_its_own_bytes() {
    let warnings = Warnings::default();
    let _subscriber =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(warnings.clone()));
    let mut h = Harness::new(World::with_page("Notes"));
    std::fs::write(&h.path, CONTENT).unwrap();
    h.fs.arm(Interference::KeepRewritingSame);

    let _ =
        h.controller.on_file_changed(&h.path).await.expect(
            "the store holds the whole file, so a stalled write-back is not an ingest failure",
        );
    h.fs.assert_fired();
    assert_eq!(h.disk(), CONTENT, "the file is not touched");
    assert!(
        h.world.block_with_text("Buy milk").is_some(),
        "the ingest landed in the store"
    );
    assert_eq!(
        h.disclosed.of("ingest_refused", &h.path),
        0,
        "a stalled write-back is reported as a refused ingest"
    );
    assert_eq!(
        h.disclosed.of("stalled", &h.path),
        1,
        "the stalled write-back raises no write-back condition"
    );
    assert_eq!(
        h.refused
            .read(holon_filesystem::writeback_net::failed_writebacks)
            .len(),
        1,
        "the shutdown guard does not learn of the stalled write-back: {:?}",
        h.refused
            .read(holon_filesystem::writeback_net::failed_writebacks)
    );
    assert!(
        warnings.naming(&h.path) > 0,
        "no WARN names the stalled file: {:?}",
        warnings.0.lock().unwrap()
    );

    assert_eq!(
        h.disclosed.of("resumed", &h.path),
        0,
        "the condition was lifted although nothing was written"
    );

    h.fs.disarm();
    h.settle().await;
    assert_ne!(h.disk(), CONTENT, "the retry never wrote the stalled file");
    assert_eq!(h.disclosed.of("resumed", &h.path), 1);
    assert!(
        h.refused
            .read(holon_filesystem::writeback_net::failed_writebacks)
            .is_empty()
    );

    let block = h.edit_store();
    h.block_changed(&block).await;
    assert!(
        h.disk().contains("Buy oat milk"),
        "the next block edit never reached the file: {:?}",
        h.disk()
    );
}

/// The user's line edit on disk after a block write-back that did not land
/// reaches the store at once, next to the store's edit.
#[tokio::test]
async fn an_external_edit_after_a_write_that_did_not_land_is_ingested_at_once() {
    let mut h = Harness::ingested_with_held_retry().await;
    h.fs.arm(Interference::KeepRewritingSame);
    let block = h.edit_store();
    h.block_changed(&block).await;
    h.fs.assert_fired();
    assert_eq!(
        h.refused
            .read(holon_filesystem::writeback_net::failed_writebacks)
            .len(),
        1,
        "the block write-back landed, so nothing is pending"
    );
    h.fs.disarm();

    std::fs::write(&h.path, format!("{}* Call dad\n", h.disk())).unwrap();
    let _ = h
        .controller
        .on_file_changed(&h.path)
        .await
        .expect("the external edit is ingested");
    assert!(
        h.world.block_with_text("Call dad").is_some(),
        "the external edit waits for the write's retry: {:?}",
        h.world.texts(),
    );
    assert!(
        h.world.block_with_text("Buy oat milk").is_some(),
        "the ingest dropped the store's edit: {:?}",
        h.world.texts(),
    );
}

#[tokio::test]
async fn an_external_edit_without_a_failed_write_back_is_ingested() {
    let mut h = Harness::ingested_with_held_retry().await;
    std::fs::write(&h.path, format!("{}* Call dad\n", h.disk())).unwrap();
    let _ = h
        .controller
        .on_file_changed(&h.path)
        .await
        .expect("the external edit is ingested");
    assert!(
        h.world.block_with_text("Call dad").is_some(),
        "the external edit did not reach the store: {:?}",
        h.world.texts(),
    );
}

#[tokio::test]
async fn a_store_edit_without_an_external_edit_is_written_back() {
    let mut h = Harness::ingested_with_held_retry().await;
    let block = h.edit_store();
    h.block_changed(&block).await;
    assert!(
        h.disk().contains("Buy oat milk"),
        "the store edit did not reach disk: {:?}",
        h.disk()
    );
}

/// `CONTENT` plus a second id-less headline.
const TWO: &str =
    ":PROPERTIES:\n:ID: 20261005T120000\n:END:\n#+TITLE: Notes\n* Buy milk\n* Call mom\n";

/// A first ingest of `content` whose normalization write-back stalls on a file
/// that keeps rewriting its own bytes. Returns the id the ingest gave
/// "Buy milk".
async fn stalled_ingest_of(h: &mut Harness, content: &str) -> EntityUri {
    std::fs::write(&h.path, content).unwrap();
    h.fs.arm(Interference::KeepRewritingSame);
    let _ = h
        .controller
        .on_file_changed(&h.path)
        .await
        .expect("a stalled normalization is not an ingest failure");
    h.fs.assert_fired();
    assert_eq!(
        h.disk(),
        content,
        "the stalled normalization touched the file"
    );
    h.world
        .block_with_text("Buy milk")
        .expect("the ingest landed in the store")
        .id
}

async fn stalled_ingest(h: &mut Harness) -> EntityUri {
    stalled_ingest_of(h, CONTENT).await
}

/// A first ingest of `content` whose normalization write-back lands.
async fn ingest_of(h: &mut Harness, content: &str) -> EntityUri {
    std::fs::write(&h.path, content).unwrap();
    let _ = h
        .controller
        .on_file_changed(&h.path)
        .await
        .expect("the first ingest completes");
    assert_ne!(h.disk(), content, "the normalization did not write");
    h.world
        .block_with_text("Buy milk")
        .expect("the ingest landed in the store")
        .id
}

/// Neither the poll nor the retry of the stalled write re-ingests the file
/// over the store edit.
#[tokio::test]
async fn a_store_edit_made_during_an_ingest_stall_survives_and_reaches_disk() {
    let mut h = Harness::new(World::with_page("Notes"));
    let id = stalled_ingest(&mut h).await;
    h.edit_store();

    h.poll().await;
    h.fs.disarm();
    h.settle().await;
    h.poll().await;
    assert_eq!(
        h.world.block_with_text("Buy oat milk").map(|b| b.id),
        Some(id.clone()),
        "a poll re-ingested the unchanged file over the store edit: {:?}",
        h.world.texts(),
    );

    let block = h.world.block_with_text("Buy oat milk").unwrap();
    h.block_changed(&block).await;
    assert!(
        h.disk().contains("Buy oat milk"),
        "the next block edit never reached disk: {:?}",
        h.disk()
    );
    assert_eq!(
        h.world.block_with_text("Buy oat milk").map(|b| b.id),
        Some(id)
    );
    assert_eq!(h.disclosed.of("resumed", &h.path), 1);
    assert!(
        h.refused
            .read(holon_filesystem::writeback_net::failed_writebacks)
            .is_empty()
    );
}

#[tokio::test]
async fn an_edit_on_disk_during_an_ingest_stall_ingests_over_the_parsed_base() {
    let mut h = Harness::new(World::with_page("Notes"));
    let id = stalled_ingest(&mut h).await;
    h.edit_store();
    let edit = format!("{CONTENT}* Call mom\n");
    std::fs::write(&h.path, &edit).unwrap();

    h.poll().await;
    h.fs.disarm();
    h.settle().await;
    assert!(
        h.world.block_with_text("Call mom").is_some(),
        "the edit on disk was not ingested: {:?}",
        h.world.texts(),
    );
    assert_eq!(
        h.world.block_with_text("Buy oat milk").map(|b| b.id),
        Some(id.clone()),
        "the re-ingest replaced the block the store edited: {:?}",
        h.world.texts(),
    );

    let block = h.world.block_with_text("Buy oat milk").unwrap();
    h.block_changed(&block).await;
    let disk = h.disk();
    assert!(
        disk.contains("Buy oat milk") && disk.contains("Call mom"),
        "the next block edit never reached disk: {disk:?}"
    );
    assert!(
        h.refused
            .read(holon_filesystem::writeback_net::failed_writebacks)
            .is_empty()
    );
}

fn headlines(h: &Harness) -> Vec<String> {
    h.disk()
        .lines()
        .filter_map(|line| line.strip_prefix("* ").map(str::to_string))
        .collect()
}

/// The store texts and the file's headlines, when the two differ or hold
/// other lines than `want`, or a notice says that Holon changed a line.
fn wrong_lines(h: &Harness, want: &[&str]) -> Option<String> {
    let on_disk = headlines(h);
    let told = h.disclosed.paths("deleted_block_changed_in_holon").len();
    (h.world.texts() != want || on_disk != want || told != 0).then(|| {
        format!(
            "want {want:?}, the store holds {:?}, the file {on_disk:?}, {told} notices",
            h.world.texts()
        )
    })
}

/// The id the file states for the headline `text`.
fn id_on_disk(disk: &str, text: &str) -> String {
    let (_, below) = disk
        .split_once(&format!("* {text}\n"))
        .expect("the line is on disk");
    let id = below.lines().find_map(|line| line.strip_prefix(":ID: "));
    id.expect("the line states its id").to_string()
}

/// The file without the headline `text` and its drawer.
fn without_line(disk: &str, text: &str) -> String {
    let start = disk
        .find(&format!("* {text}"))
        .expect("the line is on disk");
    let end = disk[start + 1..]
        .find("\n* ")
        .map_or(disk.len(), |i| start + 2 + i);
    format!("{}{}", &disk[..start], &disk[end..])
}

/// Without a stall, a line the user deletes on disk leaves the store,
/// whichever line it is and in whichever order the lines stand.
#[tokio::test]
async fn a_line_deleted_on_disk_after_the_first_ingest_stays_deleted() {
    for lines in [["Buy milk", "Call mom"], ["Call mom", "Buy milk"]] {
        for (deleted, stays) in [(lines[0], lines[1]), (lines[1], lines[0])] {
            let mut h = Harness::new(World::with_page("Notes"));
            let content = CONTENT.replace("* Buy milk\n", "")
                + lines.map(|line| format!("* {line}\n")).concat().as_str();
            ingest_of(&mut h, &content).await;
            std::fs::write(&h.path, without_line(&h.disk(), deleted)).unwrap();

            h.poll().await;
            assert_eq!(wrong_lines(&h, &[stays]), None, "{lines:?} - {deleted}");
            let block = h.world.block_with_text(stays).unwrap();
            h.block_changed(&block).await;
            assert_eq!(wrong_lines(&h, &[stays]), None, "{lines:?} - {deleted}");
        }
    }
}

#[tokio::test]
#[ignore = "D97 state machine Inc 2: the stalled ingest leaves an id-less diff base, so the re-ingest cannot bind the deleted line to its block"]
async fn a_line_deleted_on_disk_during_an_ingest_stall_stays_deleted() {
    let mut h = Harness::new(World::with_page("Notes"));
    stalled_ingest_of(&mut h, TWO).await;
    std::fs::write(&h.path, CONTENT).unwrap();

    h.poll().await;
    h.fs.disarm();
    h.poll().await;
    assert_eq!(
        h.sorted_texts(),
        ["Buy milk"],
        "the line the user deleted is still in the store"
    );
    assert!(!h.disk().contains("Call mom"), "{:?}", h.disk());

    let block = h.world.block_with_text("Buy milk").unwrap();
    h.block_changed(&block).await;
    assert!(
        !h.disk().contains("Call mom"),
        "the next write-back put the deleted line back: {:?}",
        h.disk()
    );
}

/// The line edited in the store and on disk is one block with its id. This
/// controller has no text merger, so the store's line stands, and a condition
/// and a conflict copy keep the file's line visible.
fn assert_the_stores_line_stands(h: &Harness, id: EntityUri) {
    assert_eq!(
        h.sorted_texts(),
        ["Buy oat milk"],
        "the line edited in two places split into two blocks"
    );
    assert_eq!(
        h.world.block_with_text("Buy oat milk").map(|b| b.id),
        Some(id),
        "the edited line lost its id"
    );
    assert_eq!(h.disclosed.of("file_edit_overruled", &h.path), 1);
    let copies = h.disclosed.paths("conflict_copy");
    assert_eq!(copies.len(), 1, "{copies:?}");
    let copy = std::fs::read_to_string(&copies[0]).expect("the conflict copy is on disk");
    assert!(copy.contains("* Buy soy milk"), "{copy:?}");
}

#[tokio::test]
async fn a_line_edited_in_the_store_and_on_disk_after_the_first_ingest_stays_one_block() {
    let mut h = Harness::new(World::with_page("Notes"));
    let id = ingest_of(&mut h, CONTENT).await;
    h.edit_store();
    std::fs::write(&h.path, h.disk().replace("Buy milk", "Buy soy milk")).unwrap();

    h.poll().await;
    h.settle().await;
    assert_the_stores_line_stands(&h, id);
    let disk = h.disk();
    assert!(
        disk.contains("* Buy oat milk") && !disk.contains("Buy soy milk"),
        "the write-back did not put the store's line into the file: {disk:?}"
    );
}

#[tokio::test]
#[ignore = "D97 state machine Inc 2: the stalled ingest leaves an id-less diff base, so the re-ingest mints a new block for the edited line"]
async fn a_line_edited_in_the_store_and_on_disk_during_an_ingest_stall_stays_one_block() {
    let mut h = Harness::new(World::with_page("Notes"));
    let id = stalled_ingest(&mut h).await;
    h.edit_store();
    std::fs::write(&h.path, CONTENT.replace("Buy milk", "Buy soy milk")).unwrap();

    h.poll().await;
    h.fs.disarm();
    h.poll().await;
    assert_the_stores_line_stands(&h, id);

    let block = h.world.block_with_text("Buy oat milk").unwrap();
    h.block_changed(&block).await;
    assert_eq!(h.disk().matches("\n* ").count(), 1, "{:?}", h.disk());
}

/// A block-driven write-back of a store edit whose pre-ingest's normalization
/// stalls. Returns the edited block.
async fn pre_ingest_stall(h: &mut Harness) -> Block {
    let block = h.edit_store();
    let doc = EntityUri::block(DOC_ID);
    h.controller
        .seed_holder_from_authority(&doc)
        .await
        .expect("seed the holder");
    // A file without its document id makes the pre-ingest stamp it, i.e. write.
    let without_doc_id = h
        .disk()
        .strip_prefix(":PROPERTIES:\n:ID: 20261005T120000\n:END:\n")
        .expect("the normalized file opens with its document id")
        .to_string();
    std::fs::write(&h.path, without_doc_id).unwrap();
    h.fs.arm(Interference::KeepRewritingSame);

    let verdicts = h
        .controller
        .on_block_changed_coalesced(&[(
            doc,
            BlockDelta::Upsert {
                block: block.clone(),
                prev: None,
            },
        )])
        .await;
    let (_, verdict) = verdicts.into_iter().next().expect("one document");
    assert!(verdict.is_err(), "the stalled write-back was not reported");
    h.fs.assert_fired();
    assert_eq!(
        h.refused
            .read(holon_filesystem::writeback_net::failed_writebacks)
            .len(),
        1
    );
    h.fs.disarm();
    h.poll().await;
    h.poll().await;
    block
}

/// The stall stays disclosed until a write carries the edit to disk.
#[tokio::test]
async fn a_block_edit_whose_pre_ingest_stalls_stays_disclosed_until_it_reaches_disk() {
    let mut h = Harness::ingested().await;
    let block = pre_ingest_stall(&mut h).await;
    assert!(
        h.disk().contains("Buy oat milk")
            || h.refused
                .read(holon_filesystem::writeback_net::failed_writebacks)
                .len()
                == 1,
        "the stall was retracted although the edit is not on disk: {:?}",
        h.disk()
    );

    h.block_changed(&block).await;
    h.settle().await;
    assert!(h.disk().contains("Buy oat milk"), "{:?}", h.disk());
    assert!(
        h.refused
            .read(holon_filesystem::writeback_net::failed_writebacks)
            .is_empty()
    );
}

#[tokio::test]
async fn a_block_edit_whose_pre_ingest_stalls_stays_in_the_store() {
    let mut h = Harness::ingested().await;
    pre_ingest_stall(&mut h).await;
    assert_eq!(
        h.sorted_texts(),
        ["Buy oat milk"],
        "the store lost the edit while its write-back stalled"
    );
}

#[tokio::test]
async fn a_file_deleted_during_an_ingest_stall_leaves_no_refused_write_back() {
    let mut h = Harness::new(World::with_page("Notes"));
    stalled_ingest(&mut h).await;
    std::fs::remove_file(&h.path).unwrap();

    h.poll().await;
    h.settle().await;
    h.poll().await;
    assert!(!h.path.exists(), "a poll recreated the deleted file");
    assert!(
        h.world.texts().is_empty(),
        "the deletion did not reach the store: {:?}",
        h.world.texts()
    );
    assert!(
        h.refused
            .read(holon_filesystem::writeback_net::failed_writebacks)
            .is_empty(),
        "the shutdown guard still reports the deleted file: {:?}",
        h.refused
            .read(holon_filesystem::writeback_net::failed_writebacks)
    );
    assert_eq!(h.disclosed.of("resumed", &h.path), 1);
}

#[tokio::test]
async fn a_block_edit_after_an_ingest_stall_reaches_disk() {
    let mut h = Harness::new(World::with_page("Notes"));
    let id = stalled_ingest(&mut h).await;
    h.fs.disarm();

    let block = h.edit_store();
    h.block_changed(&block).await;
    h.settle().await;
    assert!(
        h.disk().contains("Buy oat milk"),
        "the block edit after the stall never reached disk: {:?}",
        h.disk()
    );
    assert_eq!(
        h.world.block_with_text("Buy oat milk").map(|b| b.id),
        Some(id),
        "the block edit re-ingested the stale file: {:?}",
        h.world.texts(),
    );
    assert!(
        h.refused
            .read(holon_filesystem::writeback_net::failed_writebacks)
            .is_empty()
    );
}

/// A block edit whose file changed on disk lands after the ingest of that
/// change normalizes the file.
#[tokio::test]
async fn a_block_edit_lands_after_a_pre_ingest_that_normalizes_the_file() {
    let mut h = Harness::ingested().await;
    let doc = EntityUri::block(DOC_ID);
    h.controller
        .seed_holder_from_authority(&doc)
        .await
        .expect("seed the holder");
    let block = h.edit_store();
    // A file without its document id makes the pre-ingest stamp it, i.e. write.
    let without_doc_id = h
        .disk()
        .strip_prefix(":PROPERTIES:\n:ID: 20261005T120000\n:END:\n")
        .expect("the normalized file opens with its document id")
        .to_string();
    std::fs::write(&h.path, without_doc_id).unwrap();

    let verdicts = h
        .controller
        .on_block_changed_coalesced(&[(doc, BlockDelta::Upsert { block, prev: None })])
        .await;
    let (_, verdict) = verdicts.into_iter().next().expect("one document");
    assert_eq!(
        verdict.expect("the block-driven write-back runs"),
        BlockChangeVerdict::Handled,
        "the write-back was based on the bytes from before the pre-ingest wrote the file"
    );
    assert!(
        h.disk().contains("Buy oat milk"),
        "the render was dropped: {:?}",
        h.disk()
    );
}

const OTHER_ID: &str = "20261005T130000";
const OTHER: &str = ":PROPERTIES:\n:ID: 20261005T130000\n:END:\n#+TITLE: Other\n* Water plants\n";

/// `re_render_all_tracked` walks its tracked files in hash order, so each
/// round can put the churning file before or after the other one.
#[tokio::test]
async fn re_render_writes_the_other_files_while_one_file_keeps_rewriting_its_own_bytes() {
    for round in 0..12 {
        let world = World::with_page("Notes");
        let mut other_page =
            Block::new_text(EntityUri::block(OTHER_ID), EntityUri::no_parent(), "Other");
        other_page.set_page(true);
        world.put(other_page);
        let mut h = Harness::new(world);
        let other_path = h.path.with_file_name("Other.org");
        std::fs::write(&h.path, CONTENT).unwrap();
        std::fs::write(&other_path, OTHER).unwrap();
        for path in [h.path.clone(), other_path.clone()] {
            let _ = h
                .controller
                .on_file_changed(&path)
                .await
                .expect("the first ingest completes");
        }
        let notes_before = h.disk();
        h.fs.arm(Interference::KeepRewritingSame);

        h.edit_store();
        let mut plants = h
            .world
            .block_with_text("Water plants")
            .expect("the other file's block");
        plants.content = "Water plants NOW".to_string();
        h.world.put(plants);
        h.controller
            .re_render_all_tracked(&HashSet::new())
            .await
            .expect("one file that cannot be written does not fail the pass");
        h.fs.assert_fired();

        let other = std::fs::read_to_string(&other_path).unwrap();
        assert!(
            other.contains("Water plants NOW"),
            "round {round}: the churning file stopped the pass before the other file: {other:?}"
        );
        assert_eq!(
            h.disk(),
            notes_before,
            "round {round}: the churning file is not touched"
        );
        assert_eq!(
            h.disclosed.of("stalled", &h.path),
            1,
            "round {round}: the churning file's stalled write-back is not disclosed"
        );
        assert_eq!(
            h.refused
                .read(holon_filesystem::writeback_net::failed_writebacks)
                .len(),
            1,
            "round {round}: {:?}",
            h.refused
                .read(holon_filesystem::writeback_net::failed_writebacks)
        );
    }
}
