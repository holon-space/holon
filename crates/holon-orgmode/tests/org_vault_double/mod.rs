//! An org vault of one document on a real directory, driven through the real
//! `FileSyncController`, with store doubles that apply every write.

#![allow(dead_code)] // each test file uses its own subset

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use holon_api::block::Block;
use holon_api::capability::Consolidator;
use holon_api::entity_uri::EntityUri;
use holon_core::block_ordering::BlockOrdering;
use holon_core::traits::Result as OrderingResult;
use holon_filesystem::BlockReader;
use holon_filesystem::DocumentManager;
use holon_filesystem::FileSystem;
use holon_filesystem::RealFileSystem;
use holon_orgmode::file_sync_controller::new_org_sync_controller;

pub const DOC_ID: &str = "20260908T090000";

pub type Store = Arc<Mutex<HashMap<EntityUri, Block>>>;

/// Child ids by parent, so a document's blocks are found without a walk over
/// every stored block of a many-file vault.
pub type Children = Arc<Mutex<HashMap<EntityUri, Vec<EntityUri>>>>;

/// The `file` rows by file uri: what a restart reads back, as the `file` table
/// keeps it across a restart.
pub type Rows = Arc<Mutex<HashMap<EntityUri, holon_filesystem::FileProjection>>>;

/// Applies creates, updates AND deletes. The delete leg is the point: it is the
/// operation a 0-byte parse emits for every block of the document.
#[derive(Clone, Default)]
struct ApplyingOrdering {
    store: Store,
    children: Children,
}

fn params_id(params: &holon_api::StorageEntity) -> EntityUri {
    let id = params
        .get("id")
        .and_then(|v| v.as_string())
        .expect("every ingest op names the block it acts on");
    EntityUri::parse(id).expect("the ingest names blocks by uri")
}

#[async_trait]
impl BlockOrdering for ApplyingOrdering {
    async fn place(
        &self,
        id: &EntityUri,
        parent: &EntityUri,
        after: Option<&EntityUri>,
    ) -> OrderingResult<()> {
        let mut children = self.children.lock().unwrap();
        for siblings in children.values_mut() {
            siblings.retain(|c| c != id);
        }
        let siblings = children.entry(parent.clone()).or_default();
        let at = match after {
            Some(after) => {
                siblings
                    .iter()
                    .position(|c| c == after)
                    .unwrap_or_else(|| panic!("place {id} after {after}, no child of {parent}"))
                    + 1
            }
            None => 0,
        };
        siblings.insert(at, id.clone());
        if let Some(block) = self.store.lock().unwrap().get_mut(id) {
            block.parent_id = parent.clone();
        }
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
            .children
            .lock()
            .unwrap()
            .get(parent)
            .cloned()
            .unwrap_or_default())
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
        if let Some(old) = self.store.lock().unwrap().insert(id.clone(), block) {
            self.unlink(&old);
        }
        self.children
            .lock()
            .unwrap()
            .entry(parent_id.clone())
            .or_default()
            .push(id.clone());
        Ok(false)
    }
    async fn update_in_tree(&self, params: holon_api::StorageEntity) -> OrderingResult<()> {
        let id = params_id(&params);
        let mut store = self.store.lock().unwrap();
        if let Some(existing) = store.get_mut(&id) {
            if let Some(text) = params.get("content").and_then(|v| v.as_string()) {
                existing.content = text.to_string();
            }
        }
        Ok(())
    }
    async fn delete_in_tree(&self, params: holon_api::StorageEntity) -> OrderingResult<()> {
        let removed = self.store.lock().unwrap().remove(&params_id(&params));
        if let Some(old) = removed {
            self.unlink(&old);
        }
        Ok(())
    }
}

impl ApplyingOrdering {
    fn unlink(&self, block: &Block) {
        if let Some(siblings) = self.children.lock().unwrap().get_mut(&block.parent_id) {
            siblings.retain(|id| *id != block.id);
        }
    }
}

struct StoreReader(Store, Children, Rows);

#[async_trait]
impl BlockReader for StoreReader {
    async fn get_blocks(&self, doc_id: &EntityUri) -> anyhow::Result<Vec<Block>> {
        let store = self.0.lock().unwrap();
        let children = self.1.lock().unwrap();
        let mut blocks = Vec::new();
        let mut open = vec![doc_id.clone()];
        while let Some(parent) = open.pop() {
            for id in children.get(&parent).into_iter().flatten() {
                blocks.push(store[id].clone());
                open.push(id.clone());
            }
        }
        Ok(blocks)
    }
    async fn doc_block_topology(
        &self,
        doc_id: &EntityUri,
    ) -> anyhow::Result<Vec<(EntityUri, EntityUri)>> {
        Ok(self
            .get_blocks(doc_id)
            .await?
            .into_iter()
            .map(|b| (b.id, b.parent_id))
            .collect())
    }
    async fn get_block_authoritative(&self, id: &EntityUri) -> anyhow::Result<Option<Block>> {
        Ok(self.0.lock().unwrap().get(id).cloned())
    }
    async fn iter_documents_with_blocks(&self) -> anyhow::Result<Vec<(EntityUri, Vec<Block>)>> {
        Ok(Vec::new())
    }
    async fn load_file_projections(
        &self,
    ) -> anyhow::Result<Vec<(EntityUri, holon_filesystem::FileProjection)>> {
        Ok(self
            .2
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect())
    }
    async fn persist_file_projection(
        &self,
        file: &EntityUri,
        _: &str,
        _: &str,
        projection: &holon_filesystem::FileProjection,
    ) -> anyhow::Result<()> {
        let mut rows = self.2.lock().unwrap();
        projection.take_page_from(rows.values_mut());
        rows.insert(file.clone(), projection.clone());
        Ok(())
    }
    async fn record_file_hash(
        &self,
        file: &EntityUri,
        hash: &str,
        base_hash: &str,
    ) -> anyhow::Result<()> {
        let mut rows = self.2.lock().unwrap();
        let row = rows
            .get_mut(file)
            .ok_or_else(|| anyhow::anyhow!("no file row {file}"))?;
        row.content_hash = hash.to_string();
        row.base_hash = base_hash.to_string();
        Ok(())
    }
}

/// The alias a file's ingest records, as production's registrar keeps it.
#[derive(Default)]
pub struct MapAliasRegistrar(Mutex<HashMap<EntityUri, PathBuf>>);

#[async_trait]
impl holon_filesystem::sync_ports::AliasRegistrar for MapAliasRegistrar {
    async fn register_alias(&self, doc_id: &EntityUri, path: &Path) {
        self.0
            .lock()
            .unwrap()
            .insert(doc_id.clone(), path.to_path_buf());
    }
    async fn forget_aliases_to(&self, path: &Path) {
        self.0.lock().unwrap().retain(|_, p| p != path);
    }
    async fn resolve_alias_to_path(&self, doc_id: &EntityUri) -> Option<PathBuf> {
        self.0.lock().unwrap().get(doc_id).cloned()
    }
}

#[derive(Clone, Default)]
pub struct PageStore {
    pub by_id: Arc<Mutex<HashMap<EntityUri, Block>>>,
}

#[async_trait]
impl DocumentManager for PageStore {
    async fn find_by_parent_and_name(
        &self,
        parent_id: &EntityUri,
        title: &str,
    ) -> anyhow::Result<Option<Block>> {
        holon_filesystem::page_at_position(self.by_id.lock().unwrap().values(), parent_id, title)
    }
    async fn create(&self, doc: Block) -> anyhow::Result<Block> {
        self.by_id
            .lock()
            .unwrap()
            .insert(doc.id.clone(), doc.clone());
        Ok(doc)
    }
    async fn get_by_id(&self, id: &EntityUri) -> anyhow::Result<Option<Block>> {
        Ok(self
            .by_id
            .lock()
            .unwrap()
            .get(id)
            .filter(|b| b.is_page())
            .cloned())
    }
    async fn update_metadata(&self, doc: &Block) -> anyhow::Result<()> {
        self.by_id
            .lock()
            .unwrap()
            .insert(doc.id.clone(), doc.clone());
        Ok(())
    }
}

/// A document with two identified headlines, so the blocks the ingest stores
/// keep stable ids across re-ingests and a disappearance is unambiguous.
pub fn full_content() -> String {
    format!(
        ":PROPERTIES:\n:ID: {DOC_ID}\n:END:\n#+TITLE: Notes\n\
         * Buy milk\n:PROPERTIES:\n:ID: 20260908T090001\n:END:\n\
         * Call the dentist\n:PROPERTIES:\n:ID: 20260908T090002\n:END:\n"
    )
}

/// Records the disclosure seam's calls, so a test asserts on the signal the
/// frontend's banner is built from rather than on a log line.
#[derive(Default)]
pub struct Disclosures(Mutex<Vec<String>>, Mutex<Vec<String>>);

impl Disclosures {
    pub fn calls(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    /// Each ambiguous-crash-write condition as `<path>: <block ids>`.
    pub fn ambiguous(&self) -> Vec<String> {
        self.1.lock().unwrap().clone()
    }
}

impl holon_filesystem::WritebackDisclosure for Disclosures {
    fn writeback_degraded(&self, _: &str) {}
    fn crash_write_ambiguous(&self, path: &std::path::Path, blocks: &[holon_api::EntityUri]) {
        self.1
            .lock()
            .unwrap()
            .push(format!("{}: {blocks:?}", path.display()));
    }
    fn writeback_stalled(&self, path: &std::path::Path, detail: &str) {
        self.0
            .lock()
            .unwrap()
            .push(format!("stalled {}: {detail}", path.display()));
    }
    fn writeback_resumed(&self, _: &std::path::Path) {}
    fn ingest_refused(&self, path: &std::path::Path, _: &str, reason: &str) {
        self.0
            .lock()
            .unwrap()
            .push(format!("refused {}: {reason}", path.display()));
    }
    fn ingest_recovered(&self, path: &std::path::Path) {
        self.0
            .lock()
            .unwrap()
            .push(format!("recovered {}", path.display()));
    }
    fn vault_file_emptied(&self, path: &std::path::Path, _: &str) {
        self.0
            .lock()
            .unwrap()
            .push(format!("emptied {}", path.display()));
    }
    fn mount_swap_refused(&self, path: &std::path::Path, cause: &str) {
        self.0
            .lock()
            .unwrap()
            .push(format!("swap refused {}: {cause}", path.display()));
    }
    fn share_file_held(&self, path: &std::path::Path, reason: &str, of: holon_conditions::HeldFor) {
        self.0
            .lock()
            .unwrap()
            .push(format!("held {} {of:?}: {reason}", path.display()));
    }
    fn container_title_refused(&self, path: &std::path::Path, block: &holon_api::EntityUri) {
        self.0.lock().unwrap().push(format!(
            "container title refused {} {block}",
            path.display()
        ));
    }
    fn file_copy_kept(
        &self,
        path: &std::path::Path,
        copies: &[std::path::PathBuf],
        of: holon_conditions::KeptCopy,
    ) {
        self.0
            .lock()
            .unwrap()
            .push(format!("copy kept {} {of:?}: {copies:?}", path.display()));
    }
    fn file_condition_cleared(&self, path: &std::path::Path, kind: &'static str) {
        self.0
            .lock()
            .unwrap()
            .push(format!("cleared {} {kind}", path.display()));
    }
    fn writeback_lossy(&self, path: &std::path::Path, detail: &str) {
        self.0
            .lock()
            .unwrap()
            .push(format!("lossy {}: {detail}", path.display()));
    }
    fn writeback_faithful(&self, _: &std::path::Path) {}

    fn block_in_two_files(
        &self,
        block_id: &holon_api::EntityUri,
        _: &holon_api::EntityUri,
        _: Option<&std::path::Path>,
        copy_files: &[&std::path::Path],
        _: bool,
    ) {
        self.0
            .lock()
            .unwrap()
            .push(format!("two files {block_id} {copy_files:?}"));
    }

    fn deleted_block_kept_in_file(&self, _: &holon_api::EntityUri, _: &std::path::Path) {}

    fn deletion_undone(
        &self,
        _: &holon_api::EntityUri,
        _: &std::path::Path,
        _: &[&std::path::Path],
    ) {
    }

    fn undone_deletion_resolved(&self, _: &holon_api::EntityUri) {}
    fn deletion_ended_by_edit(&self, _: &holon_api::EntityUri, _: &std::path::Path) {}
    fn companion_page_id_overruled(
        &self,
        _: &str,
        _: &holon_api::EntityUri,
        _: &holon_api::EntityUri,
    ) {
    }
    fn file_edit_overruled(
        &self,
        _: &holon_api::EntityUri,
        _: &std::path::Path,
        _: &str,
        _: holon_conditions::HolonChange,
        _: &std::path::Path,
    ) {
    }
    fn holon_edit_overruled(
        &self,
        _: &holon_api::EntityUri,
        file: &std::path::Path,
        _: &str,
        conflicts: &[String],
        copy: &std::path::Path,
    ) {
        self.0.lock().unwrap().push(format!(
            "{} overrules {conflicts:?}, kept in {}",
            file.display(),
            copy.display()
        ));
    }
    fn vault_sync_not_started(&self, _: &std::path::Path, _: &str) {}
    fn vault_state_unreadable(&self, _: &std::path::Path, _: &std::path::Path, _: &str) {}
    fn vault_start_incomplete(&self, _: &std::path::Path, _: &str, _: &str) {}
    fn vault_backlog_ingesting(&self, _: &std::path::Path, _: usize, _: usize) {}
    fn vault_backlog_ingested(&self, _: &std::path::Path) {}
    fn written_files_unrecorded(&self, _: &std::path::Path, _: &[&std::path::Path], _: &str) {}
    fn written_files_recorded(&self, _: &std::path::Path) {}

    fn deleted_block_gone_from_file(&self, _: &holon_api::EntityUri) {}

    fn block_in_one_file_again(&self, block_id: &holon_api::EntityUri) {
        self.0.lock().unwrap().push(format!("one file {block_id}"));
    }
}

pub struct Vault {
    pub controller: holon_filesystem::FileSyncController,
    pub store: Store,
    pub children: Children,
    pub rows: Rows,
    pub docs: PageStore,
    pub path: std::path::PathBuf,
    pub disclosures: Arc<Disclosures>,
    pub net: holon_net_shell::Shell,
    _tmp: tempfile::TempDir,
}

impl Vault {
    /// The stored blocks of the document, by id — the doc-root excluded.
    pub fn block_ids(&self) -> Vec<String> {
        let doc = EntityUri::block(DOC_ID);
        let mut ids: Vec<String> = self
            .store
            .lock()
            .unwrap()
            .values()
            .filter(|b| b.id != doc)
            .map(|b| b.id.as_str().to_string())
            .collect();
        ids.sort();
        ids
    }

    pub fn with_alias_registrar(self, registrar: Arc<MapAliasRegistrar>) -> Self {
        Self {
            controller: self.controller.with_alias_registrar(registrar),
            ..self
        }
    }

    /// Store `block` under its parent, as a Holon write does; a page also
    /// enters the page registry.
    pub fn put(&self, block: Block) {
        self.forget(&block.id);
        self.children
            .lock()
            .unwrap()
            .entry(block.parent_id.clone())
            .or_default()
            .push(block.id.clone());
        if block.is_page() {
            self.docs
                .by_id
                .lock()
                .unwrap()
                .insert(block.id.clone(), block.clone());
        }
        self.store.lock().unwrap().insert(block.id.clone(), block);
    }

    /// Who merges the edits of this vault's store: `Store` keeps no history.
    pub fn consolidator(&self) -> Consolidator {
        ApplyingOrdering::default().consolidator()
    }

    /// A new controller over the same files and store, as after a restart: the
    /// controller's memory and its write-back net start empty.
    pub fn restart(&self) -> holon_filesystem::FileSyncController {
        self.restart_over(Arc::new(RealFileSystem))
    }

    /// [`restart`](Self::restart) with the controller's file system `fs`.
    pub fn restart_over(&self, fs: Arc<dyn FileSystem>) -> holon_filesystem::FileSyncController {
        let ordering = ApplyingOrdering {
            store: self.store.clone(),
            children: self.children.clone(),
        };
        let root = self
            .path
            .parent()
            .expect("the vault file lies in its root")
            .to_path_buf();
        controller_over(
            root,
            &self.docs,
            ordering,
            self.rows.clone(),
            self.disclosures.clone(),
            fs,
        )
        .0
    }

    /// Delete `id` from the store and the page registry.
    pub fn forget(&self, id: &EntityUri) {
        self.docs.by_id.lock().unwrap().remove(id);
        if let Some(old) = self.store.lock().unwrap().remove(id) {
            if let Some(siblings) = self.children.lock().unwrap().get_mut(&old.parent_id) {
                siblings.retain(|c| c != id);
            }
        }
    }
}

pub fn vault() -> Vault {
    let uri = EntityUri::block(DOC_ID);
    let mut page = Block::new_text(uri.clone(), EntityUri::no_parent(), "Notes");
    page.set_page(true);
    let docs = PageStore::default();
    docs.by_id.lock().unwrap().insert(uri, page);

    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let path = root.join("Notes.org");
    std::fs::write(&path, full_content()).unwrap();
    let (controller, store, children, rows, disclosures, net) = parts_at(root, &docs);
    Vault {
        controller,
        store,
        children,
        rows,
        docs,
        path,
        disclosures,
        net,
        _tmp: tmp,
    }
}

/// The real controller over `root`, with store doubles that apply every write.
pub fn controller_at(
    root: std::path::PathBuf,
    docs: &PageStore,
) -> (
    holon_filesystem::FileSyncController,
    Store,
    Arc<Disclosures>,
    holon_net_shell::Shell,
) {
    let (controller, store, _, _, disclosures, net) = parts_at(root, docs);
    (controller, store, disclosures, net)
}

fn parts_at(
    root: std::path::PathBuf,
    docs: &PageStore,
) -> (
    holon_filesystem::FileSyncController,
    Store,
    Children,
    Rows,
    Arc<Disclosures>,
    holon_net_shell::Shell,
) {
    let ordering = ApplyingOrdering::default();
    let store = ordering.store.clone();
    let children = ordering.children.clone();
    let rows = Rows::default();
    let disclosures = Arc::new(Disclosures::default());
    let (controller, net) = controller_over(
        root,
        docs,
        ordering,
        rows.clone(),
        disclosures.clone(),
        Arc::new(RealFileSystem),
    );
    (controller, store, children, rows, disclosures, net)
}

fn controller_over(
    root: std::path::PathBuf,
    docs: &PageStore,
    ordering: ApplyingOrdering,
    rows: Rows,
    disclosures: Arc<Disclosures>,
    fs: Arc<dyn FileSystem>,
) -> (holon_filesystem::FileSyncController, holon_net_shell::Shell) {
    let net = holon_net_shell::Shell::new(holon_filesystem::writeback_net::net())
        .expect("the write-back net loads");
    let controller = new_org_sync_controller(
        Arc::new(StoreReader(
            ordering.store.clone(),
            ordering.children.clone(),
            rows,
        )),
        Arc::new(docs.clone()),
        root,
        Arc::new(ordering),
        fs,
        std::sync::Arc::new(holon_api::SystemClock),
    )
    .with_writeback_disclosure(disclosures)
    .with_writeback_net(net.clone());
    (controller, net)
}

/// The controller's initial scan as the file-sync task runs it: initialize, the
/// whole-file read of every file, then one ingest per file.
pub async fn initial_scan(dir: &std::path::Path) -> std::time::Duration {
    let root = std::fs::canonicalize(dir).unwrap();
    let (mut controller, _store, _disclosures, _net) =
        controller_at(root.clone(), &PageStore::default());
    let start = std::time::Instant::now();
    controller.initialize().await.unwrap();
    let files = RealFileSystem.scan_directory(&root).await.unwrap().files;
    futures::future::try_join_all(files.iter().map(|p| RealFileSystem.read_to_string(p)))
        .await
        .unwrap();
    controller.begin_initial_scan();
    for path in &files {
        let outcome = controller
            .on_file_changed(path)
            .await
            .unwrap_or_else(|e| panic!("ingest {}: {e:#}", path.display()));
        assert!(
            matches!(outcome, holon_filesystem::IngestOutcome::Ingested),
            "{} was not ingested: {outcome:?}",
            path.display()
        );
    }
    controller.finish_initial_scan(30_000).await.unwrap();
    start.elapsed()
}
