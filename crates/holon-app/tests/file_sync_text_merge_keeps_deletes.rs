//! A block edited in the app and, before the write-back, in its org file
//! merges both edits: text the app deleted stays deleted.
//!
//! Direct mode (no Loro store): the file-sync controller 3-way merges the
//! block's text with the merger the app wires (`TransientLoroTextMerge`).
//!
//! @pbt kind harness
//! @pbt covers file-sync-3way-text-merge — an external org edit and an in-app
//! edit of one block or of the page itself merge without resurrecting deleted
//! text

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use holon_api::block::Block;
use holon_api::entity_uri::EntityUri;
use holon_core::block_ordering::BlockOrdering;
use holon_core::consolidator::Seen;
use holon_core::traits::Result as OrderingResult;
use holon_filesystem::BlockDelta;
use holon_filesystem::BlockReader;
use holon_filesystem::DocumentManager;
use holon_filesystem::FileSystem;
use holon_filesystem::IngestOutcome;
use holon_filesystem::RealFileSystem;
use holon_filesystem::fs_port::FileMeta;
use holon_filesystem::fs_port::FileStamp;
use holon_filesystem::fs_port::ScannedEntries;
use holon_filesystem::fs_port::StampedRead;
use holon_filesystem::fs_port::WriteBack;
use holon_loro::TransientLoroTextMerge;
use holon_org_format::OrgDocumentExt;
use holon_org_format::OrgRenderer;
use holon_org_format::org_props;
use holon_orgmode::file_sync_controller::new_org_sync_controller;

const DOC_ID: &str = "20261009T090000";
const ALPHA: &str = "20261009T090001";

type Store = Arc<Mutex<HashMap<EntityUri, Block>>>;

/// The SQL store of Direct mode: it is the consolidator, and an ingest's
/// content update lands in it.
#[derive(Clone)]
struct StoreTree {
    store: Store,
    stop: StopBeforeWrite,
}

/// A process that ends before one of its writes, to the store or to the disk:
/// the write never returns, and the test drops the controller.
#[derive(Clone, Default)]
struct StopBeforeWrite {
    /// The writes that still arrive; `None` when no stop is to come.
    writes_left: Arc<Mutex<Option<usize>>>,
    /// The writes since the stop was set, for the message of a red case.
    writes: Arc<Mutex<Vec<String>>>,
    reached: Arc<tokio::sync::Notify>,
}

impl StopBeforeWrite {
    async fn pass(&self, write: &str, at: &Path) {
        let stops = match self.writes_left.lock().unwrap().as_mut() {
            None => false,
            Some(0) => true,
            Some(left) => {
                *left -= 1;
                false
            }
        };
        let name = at.file_name().unwrap_or_default().to_string_lossy();
        self.writes.lock().unwrap().push(format!("{write} {name}"));
        if stops {
            self.reached.notify_one();
            std::future::pending::<()>().await;
        }
    }
}

#[async_trait]
impl BlockOrdering for StoreTree {
    async fn place(
        &self,
        _: &EntityUri,
        _: &EntityUri,
        _: Option<&EntityUri>,
    ) -> OrderingResult<()> {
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
            .values()
            .filter(|b| b.parent_id == *parent)
            .map(|b| b.id.clone())
            .collect())
    }
    async fn ever_seen(&self, _: &EntityUri) -> OrderingResult<Seen> {
        Ok(Seen::Live)
    }
    fn has_upstream_consolidator(&self) -> bool {
        false
    }
    async fn update_in_tree(&self, params: holon_api::StorageEntity) -> OrderingResult<()> {
        self.stop.pass("update_in_tree", Path::new("")).await;
        let id = params
            .get("id")
            .and_then(|v| v.as_string())
            .expect("every ingest op names the block it acts on");
        let id = EntityUri::parse(id).expect("the ingest names blocks by uri");
        let mut store = self.store.lock().unwrap();
        let block = store
            .get_mut(&id)
            .unwrap_or_else(|| panic!("the ingest updates {id}, which the store does not hold"));
        if let Some(text) = params.get("content").and_then(|v| v.as_string()) {
            block.content = text.to_string();
        }
        for carrier in org_props::PARSER_CARRIERS {
            match params.get(*carrier) {
                Some(value) if *value == holon_api::Value::REMOVED => {
                    block.properties.remove(*carrier);
                }
                Some(value) => block.set_property(*carrier, value.clone()),
                None => {}
            }
        }
        Ok(())
    }
    async fn delete_in_tree(&self, params: holon_api::StorageEntity) -> OrderingResult<()> {
        panic!("this ingest deletes nothing, got delete_in_tree({params:?})");
    }
}

/// The `file` rows, which a restart reads back.
type Rows = Arc<Mutex<HashMap<EntityUri, holon_filesystem::FileProjection>>>;

struct StoreReader(Store, Rows, StopBeforeWrite);

#[async_trait]
impl BlockReader for StoreReader {
    async fn get_blocks(&self, doc_id: &EntityUri) -> anyhow::Result<Vec<Block>> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .values()
            .filter(|b| b.id != *doc_id)
            .cloned()
            .collect())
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
        let rows = self.1.lock().unwrap();
        Ok(rows.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
    }
    async fn persist_file_projection(
        &self,
        file: &EntityUri,
        _: &str,
        _: &str,
        projection: &holon_filesystem::FileProjection,
    ) -> anyhow::Result<()> {
        self.2.pass("persist_file_projection", Path::new("")).await;
        let mut rows = self.1.lock().unwrap();
        rows.insert(file.clone(), projection.clone());
        Ok(())
    }
    async fn record_file_hash(
        &self,
        file: &EntityUri,
        hash: &str,
        base_hash: &str,
    ) -> anyhow::Result<()> {
        self.2.pass("record_file_hash", Path::new("")).await;
        let mut rows = self.1.lock().unwrap();
        let row = rows
            .get_mut(file)
            .ok_or_else(|| anyhow::anyhow!("no file row {file}"))?;
        row.content_hash = hash.to_string();
        row.base_hash = base_hash.to_string();
        Ok(())
    }
}

#[derive(Clone, Default)]
struct PageStore {
    by_id: Arc<Mutex<HashMap<EntityUri, Block>>>,
    stop: StopBeforeWrite,
}

#[async_trait]
impl DocumentManager for PageStore {
    async fn find_by_parent_and_name(
        &self,
        parent_id: &EntityUri,
        title: &str,
    ) -> anyhow::Result<Option<Block>> {
        Ok(self
            .by_id
            .lock()
            .unwrap()
            .values()
            .find(|d| d.parent_id == *parent_id && d.is_page() && d.title() == title)
            .cloned())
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
        self.stop.pass("update_metadata", Path::new("")).await;
        self.by_id
            .lock()
            .unwrap()
            .insert(doc.id.clone(), doc.clone());
        Ok(())
    }
}

fn org_file(alpha: &str) -> String {
    format!(
        ":PROPERTIES:\n:ID: {DOC_ID}\n:END:\n#+TITLE: Notes\n\
         * {alpha}\n:PROPERTIES:\n:ID: {ALPHA}\n:END:\n"
    )
}

#[tokio::test]
async fn a_file_edit_does_not_bring_back_text_the_app_deleted() {
    let doc = EntityUri::block(DOC_ID);
    let alpha = EntityUri::block(ALPHA);
    let mut page = Block::new_text(doc.clone(), EntityUri::no_parent(), "Notes");
    page.set_page(true);
    let docs = PageStore::default();
    docs.by_id.lock().unwrap().insert(doc.clone(), page);
    let store: Store = Arc::default();
    store.lock().unwrap().insert(
        alpha.clone(),
        Block::new_text(alpha.clone(), doc.clone(), "abcdef"),
    );

    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let path = root.join("Notes.org");
    std::fs::write(&path, org_file("abcdef")).unwrap();

    let mut controller = new_org_sync_controller(
        Arc::new(StoreReader(
            store.clone(),
            Rows::default(),
            StopBeforeWrite::default(),
        )),
        Arc::new(docs),
        root,
        Arc::new(StoreTree {
            store: store.clone(),
            stop: StopBeforeWrite::default(),
        }),
        Arc::new(RealFileSystem),
        std::sync::Arc::new(holon_api::SystemClock),
    )
    .with_text_merge(Arc::new(TransientLoroTextMerge::default()));
    let first = controller
        .on_file_changed(&path)
        .await
        .expect("first ingest of the file");
    assert_eq!(
        store.lock().unwrap()[&alpha].content,
        "abcdef",
        "first ingest: {first:?}"
    );

    // The app deletes "cde"; before the write-back, an editor replaces "d"
    // with "ABC" and inserts "D" before "f".
    store.lock().unwrap().get_mut(&alpha).unwrap().content = "abf".to_string();
    std::fs::write(&path, org_file("abcABCeDf")).unwrap();
    let outcome = controller.on_file_changed(&path).await;

    assert_eq!(
        store.lock().unwrap()[&alpha].content,
        "abABCDf",
        "the merge of the app's delete of \"cde\" and the file's edit must keep \
         \"cde\" deleted and keep the file's \"ABC\" and \"D\" (ingest outcome {outcome:?})"
    );
}

/// The text of `ALPHA` that an overruled file edit discloses, and Holon's
/// change that overrules it.
fn overruled_text(
    bus: &holon_conditions::ConditionBus,
) -> Option<(String, holon_conditions::HolonChange)> {
    bus.current().into_iter().find_map(|c| match c.reason {
        holon_conditions::ConditionKind::FileEditOverruled {
            file_text, change, ..
        } if c.subject == EntityUri::block(ALPHA).as_str() => Some((file_text, change)),
        _ => None,
    })
}

/// Every conflict copy in `dir`, with its bytes.
fn conflict_copies(dir: &Path) -> Vec<(PathBuf, String)> {
    let mut copies: Vec<(PathBuf, String)> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| holon_core::conflict_copy::is_conflict_copy(path))
        .map(|path| {
            let text = std::fs::read_to_string(&path).unwrap();
            (path, text)
        })
        .collect();
    copies.sort();
    copies
}

/// A base text and two edits of it too large for the 3-way merge: the app
/// deletes one char, the editor reverses the whole line.
fn too_large_edits() -> (String, String, String) {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let base: String = (0..20_000)
        .map(|_| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            b"abcd"[(seed >> 62) as usize] as char
        })
        .collect();
    let mine = format!("{}{}", &base[..100], &base[101..]);
    let theirs: String = base.chars().rev().collect();
    (base, mine, theirs)
}

#[tokio::test]
async fn edits_too_large_to_merge_keep_both_texts_and_disclose_the_files() {
    let doc = EntityUri::block(DOC_ID);
    let alpha = EntityUri::block(ALPHA);
    let (base, mine, theirs) = too_large_edits();
    let mut page = Block::new_text(doc.clone(), EntityUri::no_parent(), "Notes");
    page.set_page(true);
    let docs = PageStore::default();
    docs.by_id.lock().unwrap().insert(doc.clone(), page);
    let store: Store = Arc::default();
    store.lock().unwrap().insert(
        alpha.clone(),
        Block::new_text(alpha.clone(), doc.clone(), base.clone()),
    );

    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let path = root.join("Notes.org");
    std::fs::write(&path, org_file(&base)).unwrap();

    let bus = Arc::new(holon_conditions::ConditionBus::new());
    let mut controller = new_org_sync_controller(
        Arc::new(StoreReader(
            store.clone(),
            Rows::default(),
            StopBeforeWrite::default(),
        )),
        Arc::new(docs.clone()),
        root.clone(),
        Arc::new(StoreTree {
            store: store.clone(),
            stop: StopBeforeWrite::default(),
        }),
        Arc::new(RealFileSystem),
        std::sync::Arc::new(holon_api::SystemClock),
    )
    .with_text_merge(Arc::new(TransientLoroTextMerge::default()))
    .with_writeback_disclosure(Arc::new(
        holon_app::loro_seams::WritebackDegradedDisclosure { bus: bus.clone() },
    ));
    let first = controller
        .on_file_changed(&path)
        .await
        .expect("first ingest of the file");
    assert_eq!(first, IngestOutcome::Ingested);

    store.lock().unwrap().get_mut(&alpha).unwrap().content = mine.clone();
    std::fs::write(&path, org_file(&theirs)).unwrap();
    let outcome = controller.on_file_changed(&path).await;

    assert!(
        store.lock().unwrap()[&alpha].content == mine,
        "the app's text must stand (ingest outcome {outcome:?})"
    );
    let (disclosed, change) =
        overruled_text(&bus).expect("the file's edit is disclosed as overruled");
    assert_eq!(
        change,
        holon_conditions::HolonChange::Edited {
            fields: vec!["text (the two edits are too large to merge)".to_string()]
        }
    );
    assert!(
        disclosed.contains(&theirs),
        "the disclosure must hold the file's text whole"
    );

    let copies = conflict_copies(&root);
    let [(copy, copy_text)] = copies.as_slice() else {
        panic!("the overruling write-back must leave exactly one conflict copy, found {copies:?}");
    };
    assert_eq!(
        copy_text,
        &org_file(&theirs),
        "the conflict copy must hold the editor's file byte-equal"
    );
    let named: Vec<String> = bus.current().iter().map(|c| format!("{c:?}")).collect();
    assert!(
        named
            .iter()
            .any(|c| c.contains("FileEditOverruled") && c.contains(&copy.display().to_string())),
        "the overruled-edit condition must name the conflict copy {}: {named:?}",
        copy.display()
    );

    drop(controller);
    let mut restarted = new_org_sync_controller(
        Arc::new(StoreReader(
            store.clone(),
            Rows::default(),
            StopBeforeWrite::default(),
        )),
        Arc::new(docs.clone()),
        root.clone(),
        Arc::new(StoreTree {
            store: store.clone(),
            stop: StopBeforeWrite::default(),
        }),
        Arc::new(RealFileSystem),
        std::sync::Arc::new(holon_api::SystemClock),
    )
    .with_text_merge(Arc::new(TransientLoroTextMerge::default()));
    let ingested = restarted
        .poll_new_files()
        .await
        .expect("the restart's scan of the vault");
    assert_eq!(
        ingested, 1,
        "the restart ingests Notes.org and never its conflict copy"
    );
    assert_eq!(
        conflict_copies(&root),
        copies,
        "the conflict copy must survive a restart unchanged"
    );
    assert!(
        store.lock().unwrap()[&alpha].content == mine,
        "after a restart the app's text must still stand"
    );
    assert_eq!(
        docs.by_id.lock().unwrap().len(),
        1,
        "the conflict copy must not become a document"
    );
}

/// The real file system, except that writing a conflict copy fails.
struct ConflictCopiesUnwritable;

#[async_trait]
impl FileSystem for ConflictCopiesUnwritable {
    async fn read_to_string(&self, path: &Path) -> std::io::Result<String> {
        RealFileSystem.read_to_string(path).await
    }
    async fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        RealFileSystem.read(path).await
    }
    async fn read_stamped(&self, path: &Path) -> std::io::Result<StampedRead> {
        RealFileSystem.read_stamped(path).await
    }
    async fn write_if_unchanged(
        &self,
        path: &Path,
        expected: &FileStamp,
        contents: &[u8],
    ) -> std::io::Result<WriteBack> {
        RealFileSystem
            .write_if_unchanged(path, expected, contents)
            .await
    }
    async fn write(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        if holon_core::conflict_copy::is_conflict_copy(path) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "conflict copies are unwritable here",
            ));
        }
        RealFileSystem.write(path, contents).await
    }
    async fn remove(&self, path: &Path) -> std::io::Result<()> {
        RealFileSystem.remove(path).await
    }
    async fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        RealFileSystem.rename(from, to).await
    }
    async fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFileSystem.create_dir_all(path).await
    }
    async fn scan_directory(&self, root: &Path) -> std::io::Result<ScannedEntries> {
        RealFileSystem.scan_directory(root).await
    }
    async fn metadata(&self, path: &Path) -> std::io::Result<FileMeta> {
        RealFileSystem.metadata(path).await
    }
    fn exists(&self, path: &Path) -> bool {
        RealFileSystem.exists(path)
    }
    async fn read_own_file(&self, path: &std::path::Path) -> std::io::Result<Option<String>> {
        RealFileSystem.read_own_file(path).await
    }
    async fn read_exchange_slot(
        &self,
        page: &std::path::Path,
        recorded: Option<u64>,
    ) -> std::io::Result<Option<holon_filesystem::fs_port::SlotText>> {
        RealFileSystem.read_exchange_slot(page, recorded).await
    }
    fn list_dir(&self, dir: &Path) -> std::io::Result<Vec<std::path::PathBuf>> {
        RealFileSystem.list_dir(dir)
    }
    fn entry_at(
        &self,
        path: &Path,
    ) -> std::io::Result<Option<holon_filesystem::state_dir::EntryKind>> {
        RealFileSystem.entry_at(path)
    }
    fn create_dir(&self, path: &Path) -> std::io::Result<()> {
        RealFileSystem.create_dir(path)
    }
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        RealFileSystem.canonicalize(path)
    }
}

#[tokio::test]
async fn an_unwritable_conflict_copy_blocks_the_overruling_write_back_and_is_disclosed() {
    let doc = EntityUri::block(DOC_ID);
    let alpha = EntityUri::block(ALPHA);
    let (base, mine, theirs) = too_large_edits();
    let mut page = Block::new_text(doc.clone(), EntityUri::no_parent(), "Notes");
    page.set_page(true);
    let docs = PageStore::default();
    docs.by_id.lock().unwrap().insert(doc.clone(), page);
    let store: Store = Arc::default();
    store.lock().unwrap().insert(
        alpha.clone(),
        Block::new_text(alpha.clone(), doc.clone(), base.clone()),
    );

    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let path = root.join("Notes.org");
    std::fs::write(&path, org_file(&base)).unwrap();

    let bus = Arc::new(holon_conditions::ConditionBus::new());
    let mut controller = new_org_sync_controller(
        Arc::new(StoreReader(
            store.clone(),
            Rows::default(),
            StopBeforeWrite::default(),
        )),
        Arc::new(docs),
        root.clone(),
        Arc::new(StoreTree {
            store: store.clone(),
            stop: StopBeforeWrite::default(),
        }),
        Arc::new(ConflictCopiesUnwritable),
        std::sync::Arc::new(holon_api::SystemClock),
    )
    .with_text_merge(Arc::new(TransientLoroTextMerge::default()))
    .with_writeback_disclosure(Arc::new(
        holon_app::loro_seams::WritebackDegradedDisclosure { bus: bus.clone() },
    ));
    let first = controller
        .on_file_changed(&path)
        .await
        .expect("first ingest of the file");
    assert_eq!(first, IngestOutcome::Ingested);

    store.lock().unwrap().get_mut(&alpha).unwrap().content = mine;
    std::fs::write(&path, org_file(&theirs)).unwrap();
    let outcome = controller.on_file_changed(&path).await;

    let error = format!(
        "{:#}",
        outcome.expect_err("an unsaved conflict copy fails the ingest")
    );
    assert!(
        error.contains(".conflict-"),
        "the error must name the conflict copy it could not write: {error}"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        org_file(&theirs),
        "without its conflict copy the editor's file must not be overwritten"
    );
    let named: Vec<String> = bus.current().iter().map(|c| format!("{c:?}")).collect();
    assert!(
        named.iter().any(|c| c.contains(".conflict-")),
        "the unwritable conflict copy must be disclosed: {named:?}"
    );
}

/// The real file system without an atomic exchange, except that the first
/// write-back over a vault file can fail and write nothing, and that the
/// process can stop before each write.
struct RiggedFileSystem {
    refuses_next: Mutex<bool>,
    stop: StopBeforeWrite,
}

impl RiggedFileSystem {
    fn first_write_back_fails() -> Self {
        Self {
            refuses_next: Mutex::new(true),
            stop: StopBeforeWrite::default(),
        }
    }

    fn stops_at(stop: StopBeforeWrite) -> Self {
        Self {
            refuses_next: Mutex::new(false),
            stop,
        }
    }
}

#[async_trait]
impl FileSystem for RiggedFileSystem {
    async fn read_to_string(&self, path: &Path) -> std::io::Result<String> {
        RealFileSystem.read_to_string(path).await
    }
    async fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        RealFileSystem.read(path).await
    }
    async fn read_stamped(&self, path: &Path) -> std::io::Result<StampedRead> {
        RealFileSystem.read_stamped(path).await
    }
    async fn write_if_unchanged(
        &self,
        path: &Path,
        expected: &FileStamp,
        contents: &[u8],
    ) -> std::io::Result<WriteBack> {
        self.stop.pass("write_if_unchanged", path).await;
        let refuses = std::mem::replace(&mut *self.refuses_next.lock().unwrap(), false);
        if refuses {
            return Err(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "the first write-back fails here",
            ));
        }
        RealFileSystem
            .write_if_unchanged(path, expected, contents)
            .await
    }
    async fn write(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        self.stop.pass("write", path).await;
        RealFileSystem.write(path, contents).await
    }
    async fn remove(&self, path: &Path) -> std::io::Result<()> {
        self.stop.pass("remove", path).await;
        RealFileSystem.remove(path).await
    }
    async fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.stop.pass("rename", to).await;
        RealFileSystem.rename(from, to).await
    }
    async fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFileSystem.create_dir_all(path).await
    }
    async fn scan_directory(&self, root: &Path) -> std::io::Result<ScannedEntries> {
        RealFileSystem.scan_directory(root).await
    }
    async fn metadata(&self, path: &Path) -> std::io::Result<FileMeta> {
        RealFileSystem.metadata(path).await
    }
    fn exists(&self, path: &Path) -> bool {
        RealFileSystem.exists(path)
    }
    async fn read_own_file(&self, path: &std::path::Path) -> std::io::Result<Option<String>> {
        RealFileSystem.read_own_file(path).await
    }
    async fn read_exchange_slot(
        &self,
        page: &std::path::Path,
        recorded: Option<u64>,
    ) -> std::io::Result<Option<holon_filesystem::fs_port::SlotText>> {
        RealFileSystem.read_exchange_slot(page, recorded).await
    }
    fn list_dir(&self, dir: &Path) -> std::io::Result<Vec<std::path::PathBuf>> {
        RealFileSystem.list_dir(dir)
    }
    fn entry_at(
        &self,
        path: &Path,
    ) -> std::io::Result<Option<holon_filesystem::state_dir::EntryKind>> {
        RealFileSystem.entry_at(path)
    }
    fn create_dir(&self, path: &Path) -> std::io::Result<()> {
        RealFileSystem.create_dir(path)
    }
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        RealFileSystem.canonicalize(path)
    }
}

/// A vault of one file `file_name` whose block the app and an editor edited
/// too far apart to merge; `fs` is the controller's file system. Returns the
/// vault (kept alive by the `TempDir`), the file, the condition bus, the
/// editor's file text, and the controller.
async fn edited_too_far_apart(
    file_name: &str,
    fs: Arc<dyn FileSystem>,
) -> (
    tempfile::TempDir,
    PathBuf,
    Arc<holon_conditions::ConditionBus>,
    String,
    holon_filesystem::file_sync_controller::FileSyncController,
) {
    let doc = EntityUri::block(DOC_ID);
    let alpha = EntityUri::block(ALPHA);
    let (base, mine, theirs) = too_large_edits();
    let mut page = Block::new_text(doc.clone(), EntityUri::no_parent(), "Notes");
    page.set_page(true);
    let docs = PageStore::default();
    docs.by_id.lock().unwrap().insert(doc.clone(), page);
    let store: Store = Arc::default();
    store.lock().unwrap().insert(
        alpha.clone(),
        Block::new_text(alpha.clone(), doc.clone(), base.clone()),
    );

    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let path = root.join(file_name);
    std::fs::write(&path, org_file(&base)).unwrap();

    let bus = Arc::new(holon_conditions::ConditionBus::new());
    let mut controller = new_org_sync_controller(
        Arc::new(StoreReader(
            store.clone(),
            Rows::default(),
            StopBeforeWrite::default(),
        )),
        Arc::new(docs),
        root,
        Arc::new(StoreTree {
            store: store.clone(),
            stop: StopBeforeWrite::default(),
        }),
        fs,
        std::sync::Arc::new(holon_api::SystemClock),
    )
    .with_text_merge(Arc::new(TransientLoroTextMerge::default()))
    .with_writeback_disclosure(Arc::new(
        holon_app::loro_seams::WritebackDegradedDisclosure { bus: bus.clone() },
    ));
    let first = controller
        .on_file_changed(&path)
        .await
        .expect("first ingest of the file");
    assert_eq!(first, IngestOutcome::Ingested);

    store.lock().unwrap().get_mut(&alpha).unwrap().content = mine;
    let edited = org_file(&theirs);
    std::fs::write(&path, &edited).unwrap();
    (tmp, path, bus, edited, controller)
}

/// A file name long enough that the copy's suffix would push the copy's
/// name past the file system's limit still gets its conflict copy.
#[tokio::test]
async fn a_long_file_name_still_gets_its_conflict_copy() {
    let name = format!("{}.org", "n".repeat(226));
    let (_tmp, path, bus, edited, mut controller) =
        edited_too_far_apart(&name, Arc::new(RealFileSystem)).await;

    let outcome = controller
        .on_file_changed(&path)
        .await
        .expect("the overruling ingest of a file with a long name");
    assert_eq!(outcome, IngestOutcome::Ingested);

    let copies = conflict_copies(path.parent().unwrap());
    let [(copy, copy_text)] = copies.as_slice() else {
        panic!("the overruling write-back must leave exactly one conflict copy, found {copies:?}");
    };
    assert_eq!(copy_text, &edited, "the copy holds the editor's file");
    let named: Vec<String> = bus.current().iter().map(|c| format!("{c:?}")).collect();
    assert!(
        named
            .iter()
            .any(|c| c.contains("FileEditOverruled") && c.contains(&copy.display().to_string())),
        "the overruled-edit condition must name the conflict copy {}: {named:?}",
        copy.display()
    );
}

/// The write-back that overrules the file fails and is retried: the retry
/// saves no second copy of that text, and the condition still names the copy.
#[tokio::test]
async fn the_same_overruled_text_is_saved_once() {
    let (_tmp, path, bus, edited, mut controller) = edited_too_far_apart(
        "Notes.org",
        Arc::new(RiggedFileSystem::first_write_back_fails()),
    )
    .await;

    let outcome = controller
        .on_file_changed(&path)
        .await
        .expect("the ingest runs; the failed write-back is retried");
    assert_eq!(outcome, IngestOutcome::Ingested);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        edited,
        "premise: the first write-back writes nothing"
    );
    tokio::time::sleep(holon_filesystem::writeback_net::CATCH_UP_BACKOFF).await;
    controller
        .drive_writeback_net()
        .await
        .expect("the write-back net runs");
    assert_ne!(
        std::fs::read_to_string(&path).unwrap(),
        edited,
        "the retry never wrote the file"
    );

    let copies = conflict_copies(path.parent().unwrap());
    let [(copy, copy_text)] = copies.as_slice() else {
        panic!("one overruled text must leave exactly one conflict copy, found {copies:?}");
    };
    assert_eq!(copy_text, &edited, "the copy holds the editor's file");
    let named: Vec<String> = bus.current().iter().map(|c| format!("{c:?}")).collect();
    assert!(
        named
            .iter()
            .any(|c| c.contains("FileEditOverruled") && c.contains(&copy.display().to_string())),
        "the overruled-edit condition must name the conflict copy {}: {named:?}",
        copy.display()
    );
}

/// Registers every page as a shared page, from the moment that it is shared.
#[derive(Clone, Default)]
struct EachPageIsShared(Arc<std::sync::atomic::AtomicBool>);

#[async_trait]
impl holon_filesystem::MountRegistry for EachPageIsShared {
    async fn registered_mount(
        &self,
        _: &EntityUri,
    ) -> anyhow::Result<Option<holon_filesystem::MountKind>> {
        let shared = self.0.load(std::sync::atomic::Ordering::SeqCst);
        Ok(shared.then_some(holon_filesystem::MountKind::PageShare))
    }
}

/// The headlines of each Base that Holon keeps below `root`.
fn bases(root: &Path) -> Vec<Vec<String>> {
    std::fs::read_dir(root.join(".holon/bases"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_none_or(|e| e != "intent"))
        .map(|path| headlines(&std::fs::read_to_string(&path).unwrap()))
        .collect()
}

fn headlines(text: &str) -> Vec<String> {
    let lines = text.lines().filter_map(|l| l.strip_prefix("* "));
    lines.map(str::to_string).collect()
}

/// The Base, Holon's edit, and the merge when the edits are of two words. The
/// user saves "Saved 0".
const FORMS: [(&str, &str, Option<&str>); 2] = [
    ("Headline 0", "edit 0", None),
    ("Block 0", "Block 7", Some("Saved 7")),
];

/// Holon's edit of a shared page is in no file, because the file system has no
/// atomic exchange. Then the user saves other words over the same headline:
/// against the last text that is in the file, each side's words stay readable.
/// Fixed cases, no draw: the save comes as an event or before a start.
#[tokio::test]
async fn a_save_after_a_refused_exchange_keeps_both_edits() {
    let mut wrong = Vec::new();
    for restarts in [false, true] {
        for (base, in_holon, merge) in FORMS {
            let case = save_after_a_refused_exchange(restarts, base, in_holon, merge);
            if let Err(e) = tokio::spawn(case).await {
                wrong.push(format!("restarts={restarts} {in_holon:?}: {e}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

async fn save_after_a_refused_exchange(
    restarts: bool,
    base: &'static str,
    in_holon: &'static str,
    merge: Option<&'static str>,
) {
    let doc = EntityUri::block(DOC_ID);
    let alpha = EntityUri::block(ALPHA);
    let mut page = Block::new_text(doc.clone(), EntityUri::no_parent(), "Notes");
    page.set_page(true);
    let docs = PageStore::default();
    docs.by_id.lock().unwrap().insert(doc.clone(), page);
    let store: Store = Arc::default();
    let rows = Rows::default();
    let block = Block::new_text(alpha.clone(), doc.clone(), base);
    store.lock().unwrap().insert(alpha.clone(), block.clone());

    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let path = root.join("Notes.org");
    std::fs::write(&path, org_file(base)).unwrap();
    let pages = EachPageIsShared::default();
    let bus = Arc::new(holon_conditions::ConditionBus::new());
    // `RiggedFileSystem` has no atomic exchange, as a volume without
    // one.
    let start = |fs: Arc<dyn FileSystem>| {
        new_org_sync_controller(
            Arc::new(StoreReader(
                store.clone(),
                rows.clone(),
                StopBeforeWrite::default(),
            )),
            Arc::new(docs.clone()),
            root.clone(),
            Arc::new(StoreTree {
                store: store.clone(),
                stop: StopBeforeWrite::default(),
            }),
            fs,
            std::sync::Arc::new(holon_api::SystemClock),
        )
        .with_mount_registry(Arc::new(pages.clone()))
        .with_text_merge(Arc::new(TransientLoroTextMerge::default()))
        .with_writeback_disclosure(Arc::new(
            holon_app::loro_seams::WritebackDegradedDisclosure { bus: bus.clone() },
        ))
    };
    let told = || -> Vec<String> { bus.current().iter().map(|c| format!("{c:?}")).collect() };
    let show = |step: &str| {
        println!(
            "restarts={restarts} {in_holon:?} | {step} | Base {:?} | file {:?} | store {:?}",
            bases(&root),
            headlines(&std::fs::read_to_string(&path).unwrap()),
            store.lock().unwrap()[&alpha].content
        );
    };

    let mut controller = start(Arc::new(RiggedFileSystem::first_write_back_fails()));
    let first = controller.on_file_changed(&path).await;
    assert_eq!(first.expect("first ingest"), IngestOutcome::Ingested);
    pages.0.store(true, std::sync::atomic::Ordering::SeqCst);
    show("shared");

    let edited = Block {
        content: in_holon.to_string(),
        ..block
    };
    store.lock().unwrap().insert(alpha.clone(), edited.clone());
    controller
        .seed_holder_from_authority(&doc)
        .await
        .expect("seed the holder");
    let delta = BlockDelta::Upsert {
        block: edited,
        prev: None,
    };
    controller
        .on_block_changed(&doc, &delta)
        .await
        .expect("a refused exchange is disclosed, no error");
    show("Holon's edit");
    let refused = told();
    assert!(
        refused.iter().any(|c| c.contains("SwapRefused")),
        "premise: the exchange is refused: {refused:?}"
    );
    assert_eq!(
        (bases(&root), std::fs::read_to_string(&path).unwrap()),
        (vec![vec![base.to_string()]], org_file(base)),
        "a refused write changes neither the file nor the Base"
    );

    std::fs::write(&path, org_file("Saved 0")).unwrap();
    show("the user's save");
    if restarts {
        drop(controller);
        controller = start(Arc::new(RealFileSystem));
        controller.initialize().await.expect("the start");
        controller.poll_new_files().await.expect("the start's scan");
    } else {
        let read = controller
            .on_file_changed(&path)
            .await
            .expect("the save is read");
        println!("restarts={restarts} {in_holon:?} | the save is read: {read:?}");
    }
    show("the save is read");
    let merged = store.lock().unwrap()[&alpha].content.clone();
    let copies = conflict_copies(&root);
    let named = told();
    let in_copy = |word: &str| {
        copies.iter().any(|(_, text)| text.contains(word))
            && named.iter().any(|c| {
                c.contains("Overruled") && c.contains(&format!("subject: {:?}", alpha.as_str()))
            })
    };
    match merge {
        Some(merge) => assert_eq!(
            (merged.as_str(), copies.len()),
            (merge, 0),
            "restarts={restarts}: the edits of two words merge"
        ),
        None => {
            for word in ["edit", "Saved"] {
                assert!(
                    merged.contains(word) || in_copy(word),
                    "restarts={restarts}: {word:?} is neither in the block {merged:?} nor in a copy that a notice names: {copies:?} {named:?}"
                );
            }
        }
    }
    if restarts {
        assert_eq!(
            headlines(&std::fs::read_to_string(&path).unwrap()),
            [merged],
            "with an exchange the merge reaches the file"
        );
    }
}

/// The part of the file whose text and fields both sides change.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Part {
    /// Above the first headline.
    Page,
    Block,
}

/// One edit, by Holon or in the file. The two sides edit different lines
/// where the edit is one of text, so that a merge has one right answer.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Edit {
    None,
    ChangesALine,
    /// Above the keyword line that stands in the page's text.
    AddsALineAbove,
    /// Directly above the line that the other side changes, which the text
    /// merge takes for two edits of one word.
    AddsALineAtTheOthers,
    DeletesALine,
    /// The same words on both sides.
    SameWords,
    Title,
    ChangesADrawerKey,
    DropsADrawerKey,
    AddsADrawerKey,
    TaskKeywords,
    ChangesAHeaderLine,
    DropsAHeaderLine,
    ChangesTheKeywordLineInTheText,
}

impl Edit {
    const OF_TEXT: [Edit; 7] = [
        Edit::None,
        Edit::ChangesALine,
        Edit::AddsALineAbove,
        Edit::AddsALineAtTheOthers,
        Edit::DeletesALine,
        Edit::SameWords,
        Edit::Title,
    ];
    const OF_PAGE_FIELDS: [Edit; 7] = [
        Edit::ChangesADrawerKey,
        Edit::DropsADrawerKey,
        Edit::AddsADrawerKey,
        Edit::TaskKeywords,
        Edit::ChangesAHeaderLine,
        Edit::DropsAHeaderLine,
        Edit::ChangesTheKeywordLineInTheText,
    ];

    fn field(self) -> Option<&'static str> {
        match self {
            Edit::Title => Some("title"),
            Edit::ChangesADrawerKey | Edit::DropsADrawerKey => Some("kind"),
            Edit::TaskKeywords => Some("task keywords"),
            Edit::ChangesAHeaderLine | Edit::DropsAHeaderLine => Some("author"),
            Edit::ChangesTheKeywordLineInTheText => Some("startup"),
            Edit::None
            | Edit::ChangesALine
            | Edit::AddsALineAbove
            | Edit::AddsALineAtTheOthers
            | Edit::DeletesALine
            | Edit::SameWords
            | Edit::AddsADrawerKey => None,
        }
    }

    /// Whether no merge can keep this edit and `other`.
    fn conflicts_with(self, other: Edit) -> bool {
        let one_word = [
            (Edit::ChangesALine, Edit::AddsALineAtTheOthers),
            (Edit::AddsALineAtTheOthers, Edit::ChangesALine),
        ];
        (self.field().is_some() && self.field() == other.field())
            || one_word.contains(&(self, other))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Side {
    Holon,
    File,
}

/// What a file says about its page, or about its block.
#[derive(Clone, Debug, PartialEq)]
struct Fields {
    title: String,
    drawer: Vec<(String, String)>,
    task_keywords: String,
    header: Vec<String>,
    lines: Vec<String>,
    text_from: Side,
    /// The file has a second id line, a blank line below its text, and CRLF:
    /// the page's row then has each field that a file can give it.
    every_field: bool,
}

const KEYWORD_LINE: &str = "#+STARTUP: ";

/// A line of an example: the person wrote it without the comma that Holon
/// writes before it.
const AUTHORED_LINE: &str = "*as written*";

impl Fields {
    fn first(part: Part) -> Self {
        let page = part == Part::Page;
        let title = if page { "Notes" } else { "Alpha" };
        let mut lines = vec!["first", "second", "upper"];
        if page {
            lines.push("#+STARTUP: base");
        }
        lines.extend(["middle", "third", "fourth", "fifth", "last"]);
        lines.extend(["#+begin_example", AUTHORED_LINE, "#+end_example"]);
        Self {
            title: title.to_string(),
            drawer: vec![
                ("kind".to_string(), "base".to_string()),
                ("rest".to_string(), "stays".to_string()),
            ],
            task_keywords: "TODO DOING | DONE".to_string(),
            header: vec!["#+AUTHOR: base".to_string(), "#+EMAIL: stays".to_string()],
            lines: lines.into_iter().map(str::to_string).collect(),
            text_from: Side::File,
            every_field: false,
        }
    }

    fn edit(&mut self, edit: Edit, side: Side) {
        let holon = side == Side::Holon;
        let word = if holon { "holon" } else { "file" };
        let at =
            |lines: &[String], line: &str| lines.iter().position(|l| l.starts_with(line)).unwrap();
        match edit {
            Edit::None => {}
            Edit::ChangesALine => {
                let at = at(&self.lines, if holon { "middle" } else { "last" });
                self.lines[at].push_str(&format!(" of {word}"));
            }
            Edit::AddsALineAbove => {
                let at = at(&self.lines, if holon { "first" } else { "second" });
                self.lines.insert(at + 1, format!("added by {word}"));
            }
            Edit::AddsALineAtTheOthers => {
                let at = at(&self.lines, if holon { "last" } else { "middle" });
                self.lines.insert(at, format!("added by {word}"));
            }
            Edit::DeletesALine => {
                let at = at(&self.lines, if holon { "third" } else { "fourth" });
                self.lines.remove(at);
            }
            Edit::SameWords => {
                if let Some(at) = self.lines.iter().position(|l| l == "fifth") {
                    self.lines[at].push_str(" of both");
                }
            }
            Edit::Title => self.title = format!("Title of {word}"),
            Edit::ChangesADrawerKey => {
                match self.drawer.iter_mut().find(|(key, _)| key == "kind") {
                    Some((_, value)) => *value = word.to_string(),
                    None => self.drawer.push(("kind".to_string(), word.to_string())),
                }
            }
            Edit::DropsADrawerKey => self.drawer.retain(|(key, _)| key != "kind"),
            Edit::AddsADrawerKey => self.drawer.push((format!("of_{word}"), "new".to_string())),
            Edit::TaskKeywords => {
                self.task_keywords = format!("TODO {} | DONE", word.to_uppercase());
            }
            Edit::ChangesAHeaderLine => {
                self.header.retain(|line| !line.starts_with("#+AUTHOR"));
                self.header.insert(0, format!("#+AUTHOR: {word}"));
            }
            Edit::DropsAHeaderLine => {
                self.header.remove(0);
            }
            Edit::ChangesTheKeywordLineInTheText => {
                let at = at(&self.lines, KEYWORD_LINE);
                self.lines[at] = format!("{KEYWORD_LINE}{word}");
            }
        }
    }

    fn says_the_same(&self, other: &Self) -> bool {
        let text_from = self.text_from;
        *self
            == Self {
                text_from,
                ..other.clone()
            }
    }

    /// Who wrote the lines of the text when `file` was read last: its bytes
    /// stay while the text is the same.
    fn text_as_written(&self, file: &Self) -> Side {
        let text = |fields: &Self| {
            let mut lines = fields.lines.clone();
            lines.retain(|line| !line.starts_with(KEYWORD_LINE));
            lines
        };
        if text(self) == text(file) {
            file.text_from
        } else {
            Side::Holon
        }
    }

    /// Holon's `edit` of the stored `row`, which says what `self` says.
    fn edit_row(&mut self, part: Part, edit: Edit, row: &mut Block) {
        self.edit(edit, Side::Holon);
        if part == Part::Block {
            row.content = format!("{}\n{}", self.title, self.lines.join("\n"));
            return;
        }
        match edit {
            Edit::Title => row.set_file_title(Some(self.title.clone())),
            Edit::ChangesADrawerKey | Edit::DropsADrawerKey | Edit::AddsADrawerKey => {
                let mut drawer = row.file_drawer().unwrap().unwrap();
                drawer.retain(|key, _| key == "ID");
                for (key, value) in &self.drawer {
                    drawer.insert(key.clone(), value.as_str().into());
                }
                row.set_file_drawer(Some(drawer));
            }
            Edit::TaskKeywords => {
                let mut states = row.todo_keywords().unwrap();
                states[1].keyword = "HOLON".to_string();
                row.set_todo_keywords(Some(states));
            }
            Edit::ChangesAHeaderLine
            | Edit::DropsAHeaderLine
            | Edit::ChangesTheKeywordLineInTheText => {
                let mut stored = row.header_keyword_lines().unwrap();
                let (from, to) = match edit {
                    Edit::ChangesTheKeywordLineInTheText => (KEYWORD_LINE, "#+STARTUP: holon\n"),
                    _ => ("#+AUTHOR: ", "#+AUTHOR: holon\n"),
                };
                let at = stored.iter().position(|l| l.raw.starts_with(from)).unwrap();
                if edit == Edit::DropsAHeaderLine {
                    stored.remove(at);
                } else {
                    stored[at].raw = to.to_string();
                }
                row.set_header_keyword_lines(stored);
            }
            _ => {
                let name = row.title();
                let text: Vec<&str> = self
                    .lines
                    .iter()
                    .filter(|line| !line.starts_with(KEYWORD_LINE))
                    .map(String::as_str)
                    .collect();
                row.content = format!("{name}\n{}", text.join("\n"));
            }
        }
    }

    fn in_file(&self, part: Part) -> String {
        let mut text = format!("{}\n", self.lines.join("\n"));
        if self.text_from == Side::Holon {
            text = text.replace(AUTHORED_LINE, &format!(",{AUTHORED_LINE}"));
        }
        if part == Part::Block {
            return format!("{}{text}", org_file(&self.title));
        }
        let drawer: String = self
            .drawer
            .iter()
            .map(|(key, value)| format!(":{key}: {value}\n"))
            .collect();
        let mut header: String = self.header.iter().map(|line| format!("{line}\n")).collect();
        if self.every_field {
            header.push_str(&format!("#+ID: {DOC_ID}\n"));
            text.push('\n');
        }
        let file = org_file("Alpha")
            .replacen(":END:\n", &format!("{drawer}:END:\n"), 1)
            .replace(
                "#+TITLE: Notes\n",
                &format!(
                    "#+TITLE: {}\n#+TODO: {}\n{header}{text}",
                    self.title, self.task_keywords
                ),
            );
        if self.every_field {
            file.replace('\n', "\r\n")
        } else {
            file
        }
    }
}

/// The fields of a page's row that come from its file.
const PAGE_FIELDS: [&str; 9] = [
    org_props::TITLE,
    org_props::TODO_KEYWORDS,
    org_props::FILE_PROPERTIES,
    org_props::HEADER_LINES,
    org_props::HEADER_PLACES,
    org_props::BLANK_LINES,
    org_props::LINE_BREAKS,
    org_props::AUTHORED_TEXT,
    org_props::FILE_ID_KEYWORD,
];

/// The builds of this renderer version stored no drawer of a page.
const LAST_VERSION_WITHOUT_DRAWERS: u32 = 2;

/// What an older build, or a fault, left of the page's row.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Row {
    Whole,
    /// It lacks this field, or each one.
    Lacks(Option<&'static str>),
    /// This field holds text that no reader takes, or each one does.
    Unreadable(Option<&'static str>),
}

impl Row {
    /// Every state but the whole row. The title is plain text, and the task
    /// keywords have an old form that takes any text.
    fn damaged() -> impl Iterator<Item = Row> {
        let each = || PAGE_FIELDS.into_iter().map(Some).chain([None]);
        let plain = [Some(org_props::TITLE), Some(org_props::TODO_KEYWORDS)];
        let coded = each().filter(move |field| !plain.contains(field));
        each().map(Row::Lacks).chain(coded.map(Row::Unreadable))
    }

    /// Damages `row`, but not the fields that Holon's `edit` wrote.
    fn damage(self, edit: Edit, row: &mut Block) {
        let written: &[&str] = match edit {
            Edit::Title => &[org_props::TITLE],
            Edit::TaskKeywords => &[org_props::TODO_KEYWORDS],
            Edit::ChangesADrawerKey | Edit::DropsADrawerKey | Edit::AddsADrawerKey => {
                &[org_props::FILE_PROPERTIES]
            }
            Edit::ChangesAHeaderLine
            | Edit::DropsAHeaderLine
            | Edit::ChangesTheKeywordLineInTheText => {
                &[org_props::HEADER_LINES, org_props::HEADER_PLACES]
            }
            _ => &[],
        };
        let (Row::Lacks(field) | Row::Unreadable(field)) = self else {
            return;
        };
        let fields = PAGE_FIELDS
            .into_iter()
            .filter(|key| field.is_none_or(|field| field == *key) && !written.contains(key));
        for key in fields {
            let lacks = matches!(self, Row::Lacks(_));
            if lacks {
                row.properties.remove(key);
            } else if key.starts_with('_') {
                row.set_property(key, "{");
            }
        }
    }
}

/// What the last run left of its record of the file.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Record {
    Whole,
    /// The empty hash that a write leaves until its end.
    BehindStore,
    NoRow,
    BaseGone,
    NoBaseHash,
    BehindStoreNoBase,
    /// Whole, but the store lost the page.
    PageGone,
}

impl Record {
    fn has_base(self, in_file: Edit) -> bool {
        match self {
            Record::Whole | Record::BehindStore => true,
            Record::BaseGone | Record::NoBaseHash => in_file == Edit::None,
            Record::NoRow | Record::BehindStoreNoBase | Record::PageGone => false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct NewerText {
    part: Part,
    row: Row,
    in_holon: Edit,
    in_file: Edit,
    record: Record,
    /// The renderer version that recorded the file.
    version: u32,
    /// Holon ships the page with its first text.
    shipped: bool,
    /// The start before stops in front of this write, counted from 0.
    stop: Option<usize>,
    /// The file is edited after that stop.
    edited_late: bool,
    /// The start before only read the unchanged file, and Holon's edit too
    /// comes after it.
    holon_late: bool,
}

/// How a case ended.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Met {
    AsTheModelSays,
    /// Known gap #1935: the row holds a hash of the file, its base is gone,
    /// and Holon and the file both changed. The model has no answer.
    KnownGap1935 {
        keeps_holons_text: bool,
    },
}

/// More writes than a start has that reads the file and writes it.
const WRITES: usize = 16;

/// More writes than the read of an unchanged file has.
const WRITES_OF_A_READ: usize = 4;

/// The write of a start that stores the base, after the merge is in the store.
/// The next start merges the file's change again.
const BEFORE_BASE: usize = 1;

/// The write of a start before which the base on disk is new and the `file` row
/// still names the old one, so the next start has no base.
const BETWEEN_BASE_AND_ROW: usize = 2;
const BETWEEN_BASE_AND_ROW_AFTER_A_COPY: usize = 3;

/// The write of a start that follows the write of the file.
const AFTER_THE_FILE: usize = 6;

/// Holon stopped after it stored a change and before it wrote the file. The
/// next start keeps that change beside the file's own; where both changed one
/// field, Holon's value stands and a disclosed copy keeps the file. Without a
/// base it takes the file's text, and the copy keeps Holon's, unless the row
/// holds a hash of the file. A file that nobody changed since its record never
/// wins, whichever version recorded it.
///
/// No draw: the lists are short, and every combination of them runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn text_newer_than_its_file_outlives_a_start() {
    each_newer_text_meets_its_file(|case| case.row == Row::Whole && case.stop.is_none()).await;
}

/// A start that stops before one of its writes loses nothing of this: the next
/// one merges, or a disclosed copy keeps the text that it did not take.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn text_newer_than_its_file_outlives_a_stopped_start() {
    each_newer_text_meets_its_file(|case| case.stop.is_some() && !case.edited_late).await;
}

/// The same when the file changes only after that stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn text_newer_than_its_file_outlives_a_file_edit_after_a_stopped_start() {
    each_newer_text_meets_its_file(|case| case.edited_late && !case.holon_late).await;
}

/// The first read of a file records the base, so edits after it are merged. A
/// read that stops before its record leaves what the next start knows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn edits_after_the_first_read_of_a_file_outlive_a_start() {
    each_newer_text_meets_its_file(|case| case.holon_late).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "known gap #1935: an unsaved edit is lost when the merge base is gone"]
async fn an_edit_beside_a_changed_file_without_a_base_is_kept() {
    let met = newer_text_meets_its_file(NewerText {
        part: Part::Block,
        row: Row::Whole,
        in_holon: Edit::ChangesALine,
        in_file: Edit::ChangesALine,
        record: Record::NoBaseHash,
        version: holon_filesystem::RENDERER_VERSION.parse().unwrap(),
        shipped: false,
        stop: None,
        edited_late: false,
        holon_late: false,
    })
    .await;
    assert!(
        !matches!(
            met,
            Met::KnownGap1935 {
                keeps_holons_text: false
            }
        ),
        "neither the page nor a conflict copy has Holon's text"
    );
}

/// A field that the page's row lacks, or that no reader takes, is unknown and
/// not deleted: the file's stands, also through Holon's later write.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_field_that_the_row_of_a_page_lacks_stays_in_its_file() {
    each_newer_text_meets_its_file(|case| case.row != Row::Whole).await;
}

async fn each_newer_text_meets_its_file(takes: fn(&NewerText) -> bool) {
    let current: u32 = holon_filesystem::RENDERER_VERSION.parse().unwrap();
    let page_edits = || Edit::OF_TEXT.into_iter().chain(Edit::OF_PAGE_FIELDS);
    let mut cases = Vec::new();
    for part in [Part::Page, Part::Block] {
        let edits: Vec<Edit> = match part {
            Part::Page => page_edits().collect(),
            Part::Block => Edit::OF_TEXT.into(),
        };
        for (&in_holon, &in_file) in edits.iter().flat_map(|h| edits.iter().map(move |f| (h, f))) {
            // Two new titles of a block are two edits of one line of text.
            if part == Part::Block && in_holon == Edit::Title && in_file == Edit::Title {
                continue;
            }
            for record in [
                Record::Whole,
                Record::BehindStore,
                Record::NoRow,
                Record::BaseGone,
                Record::NoBaseHash,
                Record::BehindStoreNoBase,
                Record::PageGone,
            ] {
                if record == Record::PageGone && in_holon != Edit::None {
                    continue;
                }
                // Without a base the drawer and the header lines are not
                // compared.
                if !record.has_base(in_file)
                    && in_holon != Edit::TaskKeywords
                    && Edit::OF_PAGE_FIELDS.contains(&in_holon)
                {
                    continue;
                }
                for version in 1..=current {
                    // Every older version is read alike: the pairs of edits
                    // meet the last one only.
                    let both_edited = in_holon != Edit::None && in_file != Edit::None;
                    if version + 1 < current && both_edited {
                        continue;
                    }
                    // The start skips such a file, and the renderer keeps the
                    // keyword line at its old number in the longer text.
                    let skipped = in_file == Edit::None
                        && version == current
                        && !matches!(
                            record,
                            Record::NoRow | Record::BehindStore | Record::BehindStoreNoBase
                        );
                    if skipped && part == Part::Page && in_holon == Edit::AddsALineAbove {
                        continue;
                    }
                    // The start skips such a file, and only a real tree can
                    // tell it that the page is gone.
                    if record == Record::PageGone && version == current && in_file == Edit::None {
                        continue;
                    }
                    for shipped in [false, true] {
                        // Holon's own edit is no shipped text.
                        if shipped && in_holon != Edit::None {
                            continue;
                        }
                        cases.push(NewerText {
                            part,
                            row: Row::Whole,
                            in_holon,
                            in_file,
                            record,
                            version,
                            shipped,
                            stop: None,
                            edited_late: false,
                            holon_late: false,
                        });
                    }
                }
            }
            for row in Row::damaged().filter(|_| part == Part::Page) {
                // One field alone meets the edits of the file only.
                let alone = !matches!(row, Row::Lacks(None) | Row::Unreadable(None));
                if alone && in_holon != Edit::None {
                    continue;
                }
                for (record, version) in [
                    (Record::BehindStore, current),
                    (Record::Whole, current),
                    (Record::Whole, LAST_VERSION_WITHOUT_DRAWERS),
                ] {
                    // The start skips such a file.
                    let recorded_now = version != LAST_VERSION_WITHOUT_DRAWERS;
                    if in_file == Edit::None && record == Record::Whole && recorded_now {
                        continue;
                    }
                    cases.push(NewerText {
                        part,
                        row,
                        in_holon,
                        in_file,
                        record,
                        version,
                        shipped: false,
                        stop: None,
                        edited_late: false,
                        holon_late: false,
                    });
                }
            }
            let a_stop_can_split = [
                Edit::None,
                Edit::ChangesALine,
                Edit::AddsALineAtTheOthers,
                Edit::Title,
                Edit::ChangesADrawerKey,
                Edit::ChangesAHeaderLine,
            ];
            if in_holon == Edit::None || !a_stop_can_split.contains(&in_file) {
                continue;
            }
            for (stop, edited_late) in
                (0..WRITES).flat_map(|stop| [(stop, false), (stop, in_file != Edit::None)])
            {
                // A late edit of a block that Holon wrote before the stop is
                // merged from the text before that write: Holon's change comes
                // twice, and no copy tells it.
                let comes_twice = matches!(
                    in_holon,
                    Edit::AddsALineAbove | Edit::AddsALineAtTheOthers | Edit::DeletesALine
                );
                if part == Part::Block && comes_twice && edited_late && stop == AFTER_THE_FILE {
                    continue;
                }
                cases.push(NewerText {
                    part,
                    row: Row::Whole,
                    in_holon,
                    in_file,
                    record: Record::BehindStore,
                    version: current,
                    shipped: false,
                    stop: Some(stop),
                    edited_late,
                    holon_late: false,
                });
            }
            // Without a base the drawer and the header lines are not compared.
            if in_holon != Edit::TaskKeywords && Edit::OF_PAGE_FIELDS.contains(&in_holon) {
                continue;
            }
            // The start after that read skips the file, and the renderer keeps
            // the keyword line at its old number in the longer text.
            if part == Part::Page && in_holon == Edit::AddsALineAbove && in_file == Edit::None {
                continue;
            }
            for (record, version) in [
                (Record::NoBaseHash, current),
                (Record::BaseGone, current),
                (Record::Whole, current - 1),
                (Record::NoRow, current),
                (Record::BehindStore, current),
                (Record::BehindStoreNoBase, current),
            ] {
                cases.extend((0..WRITES_OF_A_READ).map(|stop| NewerText {
                    part,
                    row: Row::Whole,
                    in_holon,
                    in_file,
                    record,
                    version,
                    shipped: false,
                    stop: Some(stop),
                    edited_late: true,
                    holon_late: true,
                }));
            }
        }
    }
    cases.retain(takes);
    let began = std::time::Instant::now();
    let runs: Vec<_> = cases
        .iter()
        .map(|&case| tokio::spawn(newer_text_meets_its_file(case)))
        .collect();
    let mut wrong = Vec::new();
    let mut gap_1935 = Vec::new();
    for (case, run) in cases.iter().zip(runs) {
        match run.await {
            Ok(Met::AsTheModelSays) => {}
            Ok(Met::KnownGap1935 { keeps_holons_text }) => gap_1935.push(keeps_holons_text),
            Err(e) => wrong.push(format!("WRONG {case:?}: {e}")),
        }
    }
    println!(
        "newer text: {} cases in {:?}, {} wrong, known gap #1935 left out: {}, of these {} lose \
         Holon's text",
        cases.len(),
        began.elapsed(),
        wrong.len(),
        gap_1935.len(),
        gap_1935.iter().filter(|kept| !**kept).count()
    );
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

async fn newer_text_meets_its_file(case: NewerText) -> Met {
    let NewerText {
        part,
        row: row_state,
        in_holon,
        in_file,
        record,
        version,
        shipped,
        stop: stop_before,
        edited_late,
        holon_late,
    } = case;
    let stop = StopBeforeWrite::default();
    let doc = EntityUri::block(DOC_ID);
    let alpha = EntityUri::block(ALPHA);
    let docs = PageStore {
        stop: stop.clone(),
        ..Default::default()
    };
    let mut page = Block::new_text(doc.clone(), EntityUri::no_parent(), "Notes");
    page.set_page(true);
    page.set_file_title(Some("Notes".to_string()));
    docs.by_id.lock().unwrap().insert(doc.clone(), page);
    let store: Store = Arc::default();
    store.lock().unwrap().insert(
        alpha.clone(),
        Block::new_text(alpha.clone(), doc.clone(), "Alpha"),
    );
    let rows = Rows::default();
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let path = root.join("Notes.org");
    let mut first = Fields::first(part);
    first.every_field = row_state != Row::Whole;
    let before = first.in_file(part);
    std::fs::write(&path, &before).unwrap();
    let bus = Arc::new(holon_conditions::ConditionBus::new());
    let start = || {
        let controller = new_org_sync_controller(
            Arc::new(StoreReader(store.clone(), rows.clone(), stop.clone())),
            Arc::new(docs.clone()),
            root.clone(),
            Arc::new(StoreTree {
                store: store.clone(),
                stop: stop.clone(),
            }),
            Arc::new(RiggedFileSystem::stops_at(stop.clone())),
            Arc::new(holon_api::SystemClock),
        )
        .with_text_merge(Arc::new(TransientLoroTextMerge::default()))
        .with_writeback_disclosure(Arc::new(
            holon_app::loro_seams::WritebackDegradedDisclosure { bus: bus.clone() },
        ));
        if shipped {
            controller.with_seed_assets(&[("Notes.org".to_string(), before.clone())])
        } else {
            controller
        }
    };
    let mut first_run = start();
    let _ = first_run.on_file_changed(&path).await.expect("the read");
    // The premise: the store had an Alpha that the first file overruled.
    for (copy, _) in conflict_copies(&root) {
        std::fs::remove_file(copy).unwrap();
    }

    let mut holons = first.clone();
    let edit_in_holon = |holons: &mut Fields| {
        let mut pages = docs.by_id.lock().unwrap();
        let mut blocks = store.lock().unwrap();
        let row = match part {
            Part::Page => pages.get_mut(&doc).unwrap(),
            Part::Block => blocks.get_mut(&alpha).unwrap(),
        };
        assert!(row.content.contains("middle"), "{row:?}");
        if first.every_field {
            for field in PAGE_FIELDS {
                assert!(row.get_property(field).is_some(), "no {field}: {row:?}");
            }
        }
        holons.edit_row(part, in_holon, row);
        row_state.damage(in_holon, row);
    };
    if !holon_late {
        edit_in_holon(&mut holons);
    }
    for row in rows.lock().unwrap().values_mut() {
        row.content_hash = hash_of_version(version, &before);
        if matches!(record, Record::NoBaseHash | Record::BehindStoreNoBase) {
            row.base_hash = String::new();
        }
        if matches!(record, Record::BehindStore | Record::BehindStoreNoBase) {
            row.content_hash = String::new();
        }
    }
    match record {
        Record::NoRow => rows.lock().unwrap().clear(),
        Record::BaseGone => std::fs::remove_dir_all(root.join(".holon/bases")).unwrap(),
        Record::PageGone => docs.by_id.lock().unwrap().clear(),
        _ => {}
    }
    let mut base = first.clone();
    let mut on_disk = first.clone();
    if !edited_late {
        on_disk.edit(in_file, Side::File);
        std::fs::write(&path, on_disk.in_file(part)).unwrap();
    }
    let mut read_to_its_end = false;
    if let Some(writes) = stop_before {
        *stop.writes_left.lock().unwrap() = Some(writes);
        stop.writes.lock().unwrap().clear();
        let mut controller = start();
        let whole_run = Box::pin(async {
            controller.initialize().await.expect("the start");
            let _ = controller.on_file_changed(&path).await.expect("the read");
            if holon_late {
                return;
            }
            controller
                .re_render_all_tracked(&Default::default())
                .await
                .expect("the write");
            controller.stamp_written_hashes().await.expect("the record");
        });
        let stopped = tokio::select! {
            () = whole_run => false,
            () = stop.reached.notified() => true,
        };
        let most = if holon_late { WRITES_OF_A_READ } else { WRITES };
        assert!(
            !stopped || writes + 1 < most,
            "a start has more writes than {most}"
        );
        *stop.writes_left.lock().unwrap() = None;
        eprintln!("STOP {case:?}: {:?}", stop.writes.lock().unwrap());
        read_to_its_end = !stopped;
    }
    if edited_late {
        let left = std::fs::read_to_string(&path).unwrap();
        if holon_late {
            assert_eq!(left, before, "the read of an unchanged file wrote it");
            edit_in_holon(&mut holons);
        }
        if left != before {
            base = holons.clone();
            base.text_from = holons.text_as_written(&first);
            assert_eq!(left, base.in_file(part), "the file after the stop");
            // The next start knows this text from the record of the write.
            on_disk = base.clone();
        }
        on_disk.edit(in_file, Side::File);
        std::fs::write(&path, on_disk.in_file(part)).unwrap();
    }

    let file_row = rows
        .lock()
        .unwrap()
        .iter()
        .next()
        .map(|(uri, row)| (uri.clone(), row.content_hash.clone(), row.base_hash.clone()));
    let holds_a_hash = file_row
        .as_ref()
        .is_some_and(|(_, hash, _)| !hash.is_empty());
    let has_base = if holon_late {
        let stands = match &file_row {
            Some((uri, _, base_hash)) => {
                let bases = holon_filesystem::base_sidecar::BaseSidecars::new(
                    &root,
                    Arc::new(RealFileSystem),
                );
                bases.get(uri, base_hash).await.unwrap().is_some()
            }
            None => false,
        };
        // No read stores a base again that its row names.
        let recorded = read_to_its_end && record != Record::BaseGone;
        stands || recorded || (holds_a_hash && in_file == Edit::None)
    } else {
        record.has_base(in_file)
    };
    let one_field = in_holon.conflicts_with(in_file) && !holons.says_the_same(&base);
    let conflict = has_base && one_field && !holons.says_the_same(&on_disk);
    let mut expected = if !has_base || holons.says_the_same(&base) {
        on_disk.clone()
    } else if one_field {
        holons.clone()
    } else {
        let mut both = first.clone();
        both.edit(in_file, Side::File);
        if !(in_file == Edit::SameWords && in_holon == Edit::SameWords) {
            both.edit(in_holon, Side::Holon);
        }
        both
    };
    expected.text_from = expected.text_as_written(&on_disk);
    let only_shipped = shipped && holons.says_the_same(&first);
    let compared = |fields: &Fields| {
        let mut lines = fields.lines.clone();
        lines.retain(|line| !line.starts_with(KEYWORD_LINE));
        (fields.title.clone(), fields.task_keywords.clone(), lines)
    };
    let file_wins = !has_base
        && record != Record::PageGone
        && compared(&holons) != compared(&on_disk)
        && !only_shipped;
    let known_gap = file_wins && holds_a_hash && in_holon != Edit::None;
    let overruled = file_wins && !holds_a_hash;
    let as_text = |text: &str| {
        without_keyword_line(&text.replace(&format!(",{AUTHORED_LINE}"), AUTHORED_LINE))
    };
    let has_the_text_of_holon = |text: &str| {
        as_text(text).contains(&without_keyword_line(&holons.lines.join("\n")))
            && text.contains(&holons.title)
            && (part == Part::Block || text.contains(&holons.task_keywords))
    };
    let merged = expected.clone();
    let mut settled = Settled::Merged;
    let mut controller = first_run;
    for at in ["the first start", "the second start"] {
        // The save of a running Holon: no pass of a start writes the file.
        let running = at == "the first start"
            && record == Record::Whole
            && version.to_string() == holon_filesystem::RENDERER_VERSION
            && in_file != Edit::None
            && row_state == Row::Whole
            && !holon_late;
        if !running {
            controller = start();
            controller.initialize().await.expect("the start");
        }
        let read = controller.on_file_changed(&path).await;
        let page = docs.by_id.lock().unwrap()[&doc].clone();
        let block = store.lock().unwrap()[&alpha].clone();
        let written =
            OrgRenderer::render_document(&page, std::slice::from_ref(&block), &path, &doc).unwrap();
        if known_gap {
            let copies = conflict_copies(&root);
            let mut texts = copies.iter().map(|(_, kept)| kept).chain([&written.text]);
            return Met::KnownGap1935 {
                keeps_holons_text: texts.any(|text| has_the_text_of_holon(text)),
            };
        }
        if running && !holons.says_the_same(&base) {
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                written.text,
                "the read of a running Holon writes the merge into the file"
            );
        }
        if at == "the first start" {
            let one_place = (in_holon, in_file)
                == (
                    Edit::ChangesTheKeywordLineInTheText,
                    Edit::AddsALineAtTheOthers,
                );
            if one_place && written.text != expected.in_file(part) {
                let line = expected
                    .lines
                    .iter()
                    .position(|l| l.starts_with(KEYWORD_LINE));
                expected.lines.swap(line.unwrap(), line.unwrap() + 1);
            }
            let mut file_line_twice = merged.clone();
            if let Some(at) = merged.lines.iter().position(|l| l == "added by file") {
                file_line_twice
                    .lines
                    .insert(at, "added by file".to_string());
            }
            let either_hand = |fields: &Fields, settled: Settled| {
                [Side::File, Side::Holon]
                    .map(|text_from| {
                        let fields = Fields {
                            text_from,
                            ..fields.clone()
                        };
                        (fields, settled)
                    })
                    .to_vec()
            };
            let allowed = match stop_before {
                _ if holon_late => Vec::new(),
                Some(BEFORE_BASE) if !edited_late => either_hand(&file_line_twice, Settled::Merged),
                Some(BETWEEN_BASE_AND_ROW | BETWEEN_BASE_AND_ROW_AFTER_A_COPY) if !edited_late => {
                    vec![(on_disk.clone(), Settled::TookTheFile)]
                }
                Some(_) if edited_late => either_hand(&holons, Settled::KeptHolons),
                _ => Vec::new(),
            };
            if written.text != expected.in_file(part) {
                let other = allowed
                    .into_iter()
                    .find(|(fields, _)| fields.in_file(part) == written.text);
                if let Some(other) = other {
                    (expected, settled) = other;
                }
            }
        }
        assert_eq!(
            written.text,
            expected.in_file(part),
            "{at}: read {read:?}, page {page:?}, block {block:?}, copies {:?}",
            conflict_copies(&root)
        );
    }
    controller
        .re_render_all_tracked(&Default::default())
        .await
        .expect("the write");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        expected.in_file(part),
        "the bytes of the file"
    );
    if row_state != Row::Whole {
        store.lock().unwrap().get_mut(&alpha).unwrap().content = "Alpha later".to_string();
        controller
            .re_render_all_tracked(&Default::default())
            .await
            .expect("the later write");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            expected
                .in_file(part)
                .replacen("* Alpha", "* Alpha later", 1),
            "the file after a later edit of a block in Holon"
        );
    }
    let copies = conflict_copies(&root);
    let (overruled, conflict) = match settled {
        Settled::Merged => (overruled, conflict),
        // Without a base only the text is compared.
        Settled::TookTheFile => (compared(&merged) != compared(&on_disk), false),
        Settled::KeptHolons => (false, true),
    };
    let same_text = !has_base && holons.says_the_same(&on_disk);
    let needless = (stop_before.is_some() && !holon_late) || (part == Part::Block && same_text);
    let demanded = usize::from(overruled || conflict);
    assert!(
        (demanded..=demanded + usize::from(needless)).contains(&copies.len()),
        "{demanded} demanded, settled {settled:?}, copies {copies:?}"
    );
    let told = bus.current();
    let is_told = |copy: &Path, of_file: bool| {
        told.iter().any(|c| match &c.reason {
            holon_conditions::ConditionKind::HolonEditOverruled { conflict_copy, .. } => {
                !of_file && c.subject == doc.as_str() && Path::new(conflict_copy) == copy
            }
            holon_conditions::ConditionKind::FileEditOverruled { conflict_copy, .. } => {
                let subject = match part {
                    Part::Block => &alpha,
                    Part::Page => &doc,
                };
                of_file && c.subject == subject.as_str() && Path::new(conflict_copy) == copy
            }
            _ => false,
        })
    };
    if demanded == 0 {
        for (copy, _) in &copies {
            assert!(
                is_told(copy, true) || is_told(copy, false),
                "no notice names {copy:?}: {told:?}"
            );
        }
        return Met::AsTheModelSays;
    }
    let holds_the_loser = |kept: &str| {
        if conflict {
            kept == on_disk.in_file(part)
        } else if settled == Settled::TookTheFile {
            as_text(kept) == as_text(&merged.in_file(part))
        } else {
            has_the_text_of_holon(kept)
        }
    };
    assert!(
        copies
            .iter()
            .any(|(copy, kept)| holds_the_loser(kept) && is_told(copy, conflict)),
        "settled {settled:?}, no copy with a notice holds the other text: {copies:?}, {told:?}"
    );
    Met::AsTheModelSays
}

/// What the starts after a stop made of the two texts.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Settled {
    Merged,
    /// The merge is in the copy.
    TookTheFile,
    /// The file is in the copy.
    KeptHolons,
}

/// The renderer keeps that line at its number in a text that Holon changed.
fn without_keyword_line(text: &str) -> String {
    let lines = text.lines().filter(|line| !line.starts_with(KEYWORD_LINE));
    lines.collect::<Vec<_>>().join("\n")
}

/// The hash under which the renderer `version` recorded a file.
fn hash_of_version(version: u32, file: &str) -> String {
    use sha2::Digest;
    format!(
        "{:x}",
        sha2::Sha256::digest(format!("{version}\0Store\0{file}"))
    )
}
