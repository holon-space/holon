//! The generic ingest contract, driven through the real dispatcher with a
//! fixture format adapter, so what is pinned is the contract every adapter
//! rides (org, markdown, cooklang, a future plugin), not one format's parser.
//!
//! Four obligations, one per dogfood entry
//! (`docs/Testing/bugfunnel/entries/2026-09-02-*`):
//!
//! 1. A parsed document's title and property bag reach the persisted document
//!    block, on the first ingest and on re-ingest.
//! 2. A refused parse leaves no document block: ingest of one file is atomic.
//! 3. A read-only-tier document is never a re-render candidate.
//! 4. A refusal raises a degraded condition naming the refusing format, and
//!    that condition is retracted when the file next ingests.

#![cfg(feature = "di")]

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use holon_api::block::Block;
use holon_api::entity_uri::EntityUri;
use holon_core::block_ordering::BlockOrdering;
use holon_core::file_format::FileFormatAdapter;
use holon_core::file_format::FileFormatParseResult;
use holon_core::file_format::FormatRegistry;
use holon_core::file_format::WriteTier;
use holon_core::file_format::WritebackDropVerdict;
use holon_core::traits::Result as OrderingResult;
use holon_filesystem::BlockReader;
use holon_filesystem::DocumentManager;
use holon_filesystem::FileProjection;
use holon_filesystem::FileSyncController;
use holon_filesystem::fs_port::RealFileSystem;
use holon_orgmode::file_format::OrgFormatAdapter;
use tracing::field::Field;
use tracing::field::Visit;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::layer::SubscriberExt;

// ── The fixture format ──────────────────────────────────────────────────────

/// A `.fixture` adapter: the SMALLEST thing that satisfies the trait while
/// standing in for any format. Its parse is scripted (metadata, or a refusal)
/// and its write tier is a knob; everything the contract does not speak to is
/// delegated to org so the fixture stays about the contract.
struct FixtureAdapter {
    tier: WriteTier,
    /// When set, `parse` refuses with this message — a format adapter saying
    /// "this file is not mine to read", the way cooklang refuses an unknown
    /// timer unit.
    refuse: Option<String>,
    /// Restricts `refuse` to paths whose file name contains this needle, so one
    /// registry can hold a format that reads one file and refuses its sibling.
    refuse_only: Option<String>,
    /// What the parsed document declares about itself. Shared with the test so
    /// it can stand for the user editing the file's metadata between ingests.
    props: Arc<Mutex<Vec<(String, String)>>>,
    /// The bare document id the format embeds, org's `#+ID:` in miniature.
    /// `None` is the cooklang shape — no identity in the file at all.
    embedded_doc_id: Option<String>,
    org: OrgFormatAdapter,
}

/// What a fixture file declares before any test edits it.
fn declared_props() -> Arc<Mutex<Vec<(String, String)>>> {
    Arc::new(Mutex::new(vec![
        ("servings".to_string(), "4".to_string()),
        ("source".to_string(), "Familienrezept".to_string()),
    ]))
}

impl FixtureAdapter {
    fn parsing(tier: WriteTier) -> Self {
        Self {
            tier,
            refuse: None,
            refuse_only: None,
            props: declared_props(),
            embedded_doc_id: None,
            org: OrgFormatAdapter::new(),
        }
    }

    /// A format that DOES embed its document's identity, the way org does —
    /// which is what makes the controller's cold-boot byte-identity skip
    /// reachable at all.
    fn with_embedded_doc_id(mut self, bare: &str) -> Self {
        self.embedded_doc_id = Some(bare.to_string());
        self
    }

    fn refusing(reason: &str) -> Self {
        Self {
            tier: WriteTier::ReadOnly,
            refuse: Some(reason.to_string()),
            refuse_only: None,
            props: declared_props(),
            embedded_doc_id: None,
            org: OrgFormatAdapter::new(),
        }
    }

    /// Refuses only the files whose name contains `needle`; reads the rest.
    fn refusing_only(reason: &str, needle: &str) -> Self {
        Self {
            refuse_only: Some(needle.to_string()),
            ..Self::refusing(reason)
        }
    }
}

impl FileFormatAdapter for FixtureAdapter {
    fn extensions(&self) -> &'static [&'static str] {
        &["fixture"]
    }

    fn write_tier(&self) -> WriteTier {
        self.tier
    }

    fn format_name(&self) -> &'static str {
        "fixture"
    }

    fn parse(
        &self,
        path: &Path,
        content: &str,
        parent_dir_id: &EntityUri,
        root: &Path,
    ) -> anyhow::Result<FileFormatParseResult> {
        if let Some(reason) = &self.refuse {
            let mine = self.refuse_only.as_ref().is_none_or(|needle| {
                path.file_name()
                    .is_some_and(|n| n.to_string_lossy().contains(needle.as_str()))
            });
            if mine {
                anyhow::bail!("{}: {reason}", path.display());
            }
        }
        let rel = path.strip_prefix(root).unwrap_or(path);
        let file_id = EntityUri::file(&rel.to_string_lossy());
        let mut document = Block::new_text(
            file_id.clone(),
            parent_dir_id.clone(),
            DECLARED_TITLE.to_string(),
        );
        document.set_page(true);
        for (key, value) in self.props.lock().unwrap().iter() {
            document.set_property(key.clone(), value.clone());
        }

        let blocks = content
            .lines()
            .filter(|l| !l.trim().is_empty())
            .enumerate()
            .map(|(i, line)| {
                Block::new_text(
                    EntityUri::block(&format!("{}::b::{i}", file_id.id())),
                    file_id.clone(),
                    line.trim().to_string(),
                )
            })
            .collect();

        Ok(FileFormatParseResult {
            document,
            blocks,
            blocks_needing_ids: Vec::new(),
            typed_rows: Vec::new(),
        })
    }

    fn render_document(
        &self,
        document: &Block,
        blocks: &[Block],
        path: &Path,
        id: &EntityUri,
    ) -> anyhow::Result<holon_api::Rendered> {
        self.org.render_document(document, blocks, path, id)
    }

    fn render_blocks(
        &self,
        blocks: &[Block],
        path: &Path,
        id: &EntityUri,
    ) -> anyhow::Result<holon_api::Rendered> {
        self.org.render_blocks(blocks, path, id)
    }

    fn doc_id_from_content(&self, _: &str) -> anyhow::Result<Option<EntityUri>> {
        // `None` is the cooklang shape: the format embeds no identity, so the
        // controller resolves the document by its path-derived name chain.
        Ok(self.embedded_doc_id.as_deref().map(EntityUri::block))
    }

    fn build_block_params(
        &self,
        block: &Block,
        parent_id: &EntityUri,
        document_uri: &EntityUri,
        previous: Option<&Block>,
    ) -> holon_api::StorageEntity {
        self.org
            .build_block_params(block, parent_id, document_uri, previous)
    }

    fn content_differs(&self, a: &Block, b: &Block) -> bool {
        a.content != b.content
    }

    fn writeback_drops(
        &self,
        _: &Path,
        _: &str,
        _: &str,
        _: &[(&Path, &str)],
        _: &HashSet<String>,
        _: &Path,
    ) -> anyhow::Result<WritebackDropVerdict> {
        Ok(WritebackDropVerdict::default())
    }
}

/// The title the fixture's parsed document declares — deliberately NOT the file
/// stem, which is what the walk would name the page.
const DECLARED_TITLE: &str = "Spaghetti Carbonara";

// ── Store doubles ───────────────────────────────────────────────────────────

/// A document store that behaves like the real one on the two axes this
/// contract touches: it REMEMBERS what was created, and it answers
/// `find_by_parent_and_name` from that memory — so "did the ingest leave a
/// document block behind?" is an honest question to ask it.
#[derive(Default)]
struct RecordingDocManager {
    docs: Mutex<HashMap<EntityUri, Block>>,
}

impl RecordingDocManager {
    fn get(&self, id: &EntityUri) -> Option<Block> {
        self.docs.lock().unwrap().get(id).cloned()
    }

    /// Every page the store holds, by title — the sidebar's view of the vault.
    fn titles(&self) -> Vec<String> {
        self.docs
            .lock()
            .unwrap()
            .values()
            .map(Block::title)
            .collect()
    }
}

#[async_trait]
impl DocumentManager for RecordingDocManager {
    async fn find_by_parent_and_name(
        &self,
        parent_id: &EntityUri,
        title: &str,
    ) -> anyhow::Result<Option<Block>> {
        holon_filesystem::page_at_position(self.docs.lock().unwrap().values(), parent_id, title)
    }

    async fn create(&self, doc: Block) -> anyhow::Result<Block> {
        self.docs
            .lock()
            .unwrap()
            .insert(doc.id.clone(), doc.clone());
        Ok(doc)
    }

    async fn get_by_id(&self, id: &EntityUri) -> anyhow::Result<Option<Block>> {
        Ok(self.get(id))
    }

    async fn update_metadata(&self, doc: &Block) -> anyhow::Result<()> {
        self.docs
            .lock()
            .unwrap()
            .insert(doc.id.clone(), doc.clone());
        Ok(())
    }
}

/// Block store double: holds whatever the ingest places into it, and the
/// `file` rows the controller stamps — the cold-boot skip's whole input.
#[derive(Default)]
struct RecordingReader {
    blocks: Mutex<Vec<Block>>,
    file_rows: Mutex<Vec<(EntityUri, FileProjection)>>,
}

impl RecordingReader {
    fn file_row(&self) -> (EntityUri, FileProjection) {
        self.file_rows
            .lock()
            .unwrap()
            .first()
            .cloned()
            .expect("an ingest stamps the file row it hashed")
    }

    /// Replace the persisted rows with `row` — the test standing for a boot
    /// that loads a row an earlier one wrote, damaged or intact.
    fn seed_file_row(&self, row: (EntityUri, FileProjection)) {
        *self.file_rows.lock().unwrap() = vec![row];
    }
}

#[async_trait]
impl BlockReader for RecordingReader {
    async fn get_blocks(&self, doc_id: &EntityUri) -> anyhow::Result<Vec<Block>> {
        Ok(self
            .blocks
            .lock()
            .unwrap()
            .iter()
            .filter(|b| b.parent_id == *doc_id && !b.is_page())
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
        Ok(self
            .blocks
            .lock()
            .unwrap()
            .iter()
            .find(|b| b.id == *id)
            .cloned())
    }

    async fn iter_documents_with_blocks(&self) -> anyhow::Result<Vec<(EntityUri, Vec<Block>)>> {
        Ok(Vec::new())
    }

    async fn load_file_projections(&self) -> anyhow::Result<Vec<(EntityUri, FileProjection)>> {
        Ok(self.file_rows.lock().unwrap().clone())
    }

    /// The double stores what production's ONE UPSERT writes: the whole
    /// projection, never a hash on its own.
    async fn persist_file_projection(
        &self,
        file_id: &EntityUri,
        _: &str,
        _: &str,
        projection: &FileProjection,
    ) -> anyhow::Result<()> {
        self.seed_file_row((file_id.clone(), projection.clone()));
        Ok(())
    }
}

/// The consolidator's downstream sink. `create_in_tree` reporting `true` means
/// a separate consolidator persisted the create, and the controller then
/// REFUSES to proceed without a sink for it — so the double must be present for
/// the ingest to run at all. Nothing to flush: this harness's ordering writes
/// straight into the block store.
struct DirectProjection;

#[async_trait]
impl holon_core::downstream_projection::DownstreamProjection for DirectProjection {
    async fn flush(
        &self,
    ) -> holon_core::traits::Result<holon_core::downstream_projection::ProjectionPass> {
        Ok(holon_core::downstream_projection::ProjectionPass::Converged)
    }

    async fn flush_against_sink(
        &self,
    ) -> holon_core::traits::Result<holon_core::downstream_projection::ProjectionPass> {
        self.flush().await
    }

    fn disclose_degraded(&self, why: String) {
        panic!("a converged projection has nothing to disclose: {why}");
    }

    async fn consolidator_behind_sink(&self) -> holon_core::traits::Result<bool> {
        Ok(false)
    }
}

/// A projection whose every pass walks a snapshot with a half-born node: the
/// rows land, the read model stays stale.
#[derive(Default)]
struct UnsettledProjection {
    passes: Mutex<usize>,
    disclosed: Mutex<Vec<String>>,
}

#[async_trait]
impl holon_core::downstream_projection::DownstreamProjection for UnsettledProjection {
    async fn flush(
        &self,
    ) -> holon_core::traits::Result<holon_core::downstream_projection::ProjectionPass> {
        *self.passes.lock().unwrap() += 1;
        Ok(holon_core::downstream_projection::ProjectionPass::Unsettled)
    }

    async fn flush_against_sink(
        &self,
    ) -> holon_core::traits::Result<holon_core::downstream_projection::ProjectionPass> {
        self.flush().await
    }

    async fn consolidator_behind_sink(&self) -> holon_core::traits::Result<bool> {
        Ok(false)
    }

    fn disclose_degraded(&self, why: String) {
        self.disclosed.lock().unwrap().push(why);
    }
}

/// Ordering double that lands `create_in_tree` into the block store, so the
/// blocks an ingest emits are observable the way production's are.
struct RecordingOrdering {
    reader: Arc<RecordingReader>,
}

#[async_trait]
impl BlockOrdering for RecordingOrdering {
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
    async fn children(&self, parent_id: &EntityUri) -> OrderingResult<Vec<EntityUri>> {
        Ok(self
            .reader
            .blocks
            .lock()
            .unwrap()
            .iter()
            .filter(|b| b.parent_id == *parent_id)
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
            content.as_text().unwrap_or_default().to_string(),
        );
        block.properties = properties.clone();
        block.tags = edges.tags.clone();
        let mut blocks = self.reader.blocks.lock().unwrap();
        match blocks.iter_mut().find(|b| b.id == *id) {
            Some(existing) => *existing = block,
            None => blocks.push(block),
        }
        Ok(true)
    }
    async fn update_in_tree(&self, _: holon_api::StorageEntity) -> OrderingResult<()> {
        Ok(())
    }
    async fn delete_in_tree(&self, _: holon_api::StorageEntity) -> OrderingResult<()> {
        Ok(())
    }
}

// ── Harness ─────────────────────────────────────────────────────────────────

struct Vault {
    controller: FileSyncController,
    docs: Arc<RecordingDocManager>,
    /// The metadata the fixture file declares; edit it between ingests to stand
    /// for the user changing the file's own metadata.
    props: Arc<Mutex<Vec<(String, String)>>>,
    reader: Arc<RecordingReader>,
    root: PathBuf,
    formats: Arc<FormatRegistry>,
    _tmp: tempfile::TempDir,
    file: PathBuf,
}

impl Vault {
    /// A SECOND controller over the same store and vault — a reboot. Its
    /// read-only registry is fresh, as a restarted process's is, so what it
    /// ends up holding is exactly what this boot decided.
    fn reboot(&self) -> (FileSyncController, Arc<holon_core::ReadOnlyDocuments>) {
        let read_only = Arc::new(holon_core::ReadOnlyDocuments::new());
        let controller = FileSyncController::with_formats(
            self.reader.clone(),
            self.docs.clone(),
            holon_filesystem::SyncFolders::of_org_folder(self.root.clone()),
            self.formats.clone(),
            Arc::new(RecordingOrdering {
                reader: self.reader.clone(),
            }),
            Arc::new(RealFileSystem),
            std::sync::Arc::new(holon_api::SystemClock),
        )
        .with_downstream_projection(Arc::new(DirectProjection))
        .with_read_only_documents(read_only.clone());
        (controller, read_only)
    }
}

impl Vault {
    /// The one stored document block.
    fn document(&self) -> Block {
        self.docs
            .docs
            .lock()
            .unwrap()
            .values()
            .next()
            .cloned()
            .expect("a successful ingest stores a document block")
    }
}

fn vault(adapter: FixtureAdapter, contents: &str) -> Vault {
    vault_with_projection(adapter, contents, Arc::new(DirectProjection))
}

fn vault_with_projection(
    adapter: FixtureAdapter,
    contents: &str,
    projection: Arc<dyn holon_core::downstream_projection::DownstreamProjection>,
) -> Vault {
    let tmp = tempfile::tempdir().unwrap();
    // macOS hands out `/var/...` temp dirs that canonicalize to
    // `/private/var/...`; the controller strips the root prefix from each path,
    // so both must agree.
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let file = root.join("Spaghetti-Carbonara.fixture");
    std::fs::write(&file, contents).unwrap();

    let reader = Arc::new(RecordingReader::default());
    let docs = Arc::new(RecordingDocManager::default());
    let props = adapter.props.clone();
    let formats = Arc::new(FormatRegistry::new(vec![Arc::new(adapter)]).unwrap());
    let controller = FileSyncController::with_formats(
        reader.clone(),
        docs.clone(),
        holon_filesystem::SyncFolders::of_org_folder(root.clone()),
        formats.clone(),
        Arc::new(RecordingOrdering {
            reader: reader.clone(),
        }),
        Arc::new(RealFileSystem),
        std::sync::Arc::new(holon_api::SystemClock),
    )
    .with_downstream_projection(projection)
    .with_read_only_documents(Arc::new(holon_core::ReadOnlyDocuments::new()));
    Vault {
        controller,
        docs,
        props,
        reader,
        root,
        formats,
        _tmp: tmp,
        file,
    }
}

// ── 1. Parsed document metadata survives storage ────────────────────────────

/// Entry `a-cook-recipe-loses-its-title-and-all-its-metadata`, stated
/// generically: whatever an adapter's parsed document declares about itself —
/// its title and every property — is on the stored document block afterwards.
/// The adapter's return value already carried them; what was never pinned is
/// the hop from there into the store.
#[tokio::test]
async fn a_parsed_documents_title_and_properties_reach_the_document_block() {
    let mut v = vault(
        FixtureAdapter::parsing(WriteTier::ReadOnly),
        "Boil water\nStir\n",
    );
    let path = v.file.clone();
    let _ = v
        .controller
        .on_file_changed(&path)
        .await
        .expect("the fixture file ingests");

    let doc = v
        .docs
        .docs
        .lock()
        .unwrap()
        .values()
        .next()
        .cloned()
        .expect("a successful ingest stores a document block");

    assert_eq!(
        doc.get_property_str(holon_core::DOCUMENT_TITLE_KEY)
            .as_deref(),
        Some(DECLARED_TITLE),
        "the document's DECLARED title never reached the store — the page renders \
         the file stem and the title the file states is lost",
    );
    assert_eq!(
        doc.get_property_str("servings").as_deref(),
        Some("4"),
        "the parsed document's properties never reached the store — `servings` \
         exists nowhere in the system, with no error",
    );
    assert_eq!(
        doc.get_property_str("source").as_deref(),
        Some("Familienrezept"),
        "the parsed document's properties never reached the store",
    );
}

/// A vault with one half-born node must still open: the ingest's rows are
/// written, so the ingest completes, and the stale read model is disclosed.
#[tokio::test]
async fn an_unsettled_projection_completes_the_ingest_and_raises_the_banner() {
    let projection = Arc::new(UnsettledProjection::default());
    let mut v = vault_with_projection(
        FixtureAdapter::parsing(WriteTier::ReadOnly),
        "Boil water\nStir\n",
        projection.clone(),
    );
    let path = v.file.clone();
    assert_eq!(
        v.controller
            .on_file_changed(&path)
            .await
            .expect("an unsettled pass wrote the ingest's rows, so the ingest completes"),
        holon_filesystem::IngestOutcome::Ingested,
    );
    v.document();

    assert!(
        *projection.passes.lock().unwrap() > 0,
        "the ingest never flushed"
    );
    let disclosed = projection.disclosed.lock().unwrap();
    assert!(
        !disclosed.is_empty()
            && disclosed.iter().all(|why| why
                .contains(holon_core::downstream_projection::ProjectionPass::UNSETTLED_REASON)),
        "the stale read model was never disclosed: {disclosed:?}"
    );
}

/// The contract holds on RE-ingest too — a second pass must not drop what the
/// first stored, nor mint a second page for the same file.
#[tokio::test]
async fn re_ingest_keeps_the_documents_metadata_and_mints_no_second_page() {
    let mut v = vault(FixtureAdapter::parsing(WriteTier::ReadOnly), "Boil water\n");
    let path = v.file.clone();
    let _ = v.controller.on_file_changed(&path).await.unwrap();
    std::fs::write(&path, "Boil water\nStir\n").unwrap();
    let _ = v
        .controller
        .on_file_changed(&path)
        .await
        .expect("the edited fixture file re-ingests");

    assert_eq!(
        v.docs.titles().len(),
        1,
        "a re-ingest minted a SECOND page for one file: {:?}",
        v.docs.titles(),
    );
    let doc = v
        .docs
        .docs
        .lock()
        .unwrap()
        .values()
        .next()
        .cloned()
        .unwrap();
    assert_eq!(
        doc.get_property_str(holon_core::DOCUMENT_TITLE_KEY)
            .as_deref(),
        Some(DECLARED_TITLE),
        "the re-ingest dropped the document's declared title",
    );
    assert_eq!(
        doc.get_property_str("servings").as_deref(),
        Some("4"),
        "the re-ingest dropped the document's properties",
    );
}

/// The file is the authority for its own metadata in BOTH directions: a key the
/// user deleted from it is gone from the document block after the next ingest.
/// Entry `2026-09-03-deleted-file-metadata-survives-re-ingest`.
#[tokio::test]
async fn re_ingest_removes_metadata_the_file_no_longer_declares() {
    let mut v = vault(FixtureAdapter::parsing(WriteTier::ReadOnly), "Boil water\n");
    let path = v.file.clone();
    let _ = v.controller.on_file_changed(&path).await.unwrap();

    v.props.lock().unwrap().retain(|(k, _)| k != "source");
    std::fs::write(&path, "Boil water\nStir\n").unwrap();
    let _ = v
        .controller
        .on_file_changed(&path)
        .await
        .expect("the edited fixture file re-ingests");

    let doc = v.document();
    assert_eq!(
        doc.get_property_str("source"),
        None,
        "the property the user DELETED from the file is still on the document \
         block — the store shows metadata the file does not have. Props: {:?}",
        doc.properties,
    );
    assert_eq!(
        doc.get_property_str("servings").as_deref(),
        Some("4"),
        "the removal swept a property the file still declares",
    );
    assert_eq!(
        doc.get_property_str(holon_core::DOCUMENT_TITLE_KEY)
            .as_deref(),
        Some(DECLARED_TITLE),
        "the removal swept the document's declared title",
    );
}

// ── 2. A refused parse is atomic ────────────────────────────────────────────

/// Entry `a-refused-cook-file-still-leaves-a-document-block`: an adapter that
/// refuses a file must leave NOTHING of it in the store. A document block for
/// a file whose content was never read is an empty page in the sidebar and a
/// permanent write-tier refusal about changes that exist only because the file
/// was refused.
#[tokio::test]
async fn a_refused_parse_leaves_no_document_block() {
    let mut v = vault(
        FixtureAdapter::refusing("unknown timer unit"),
        "Boil water for ~{5%Minuten}\n",
    );
    let path = v.file.clone();
    let outcome = v.controller.on_file_changed(&path).await;

    let err = outcome.expect_err("a refused parse must fail the ingest, loudly");
    let rendered = format!("{err:#}");
    assert!(
        rendered.contains("unknown timer unit"),
        "the refusal must carry the adapter's reason; got: {rendered}",
    );
    assert!(
        rendered.contains("Spaghetti-Carbonara.fixture"),
        "the refusal must name the file that was refused; got: {rendered}",
    );
    assert!(
        v.docs.titles().is_empty(),
        "a REFUSED file left a document block behind: {:?} — the sidebar grows an \
         empty page for a file nothing was read from, and every later write-back \
         trips the tier gate over it",
        v.docs.titles(),
    );
}

// ── 3. A read-only tier is not a re-render candidate ────────────────────────

/// Entry `re-render-all-tracked-renders-read-only-cook-files`: the debounced
/// re-render walks every TRACKED file. A read-only-tier document must be
/// skipped by the CALLER, so the write-tier gate — whose own message reads
/// "reaching this render means a write path skipped the gate" — is never asked
/// about a healthy file.
#[tokio::test]
async fn a_read_only_document_is_not_a_re_render_candidate() {
    let mut v = vault(FixtureAdapter::parsing(WriteTier::ReadOnly), "Boil water\n");
    let path = v.file.clone();
    let _ = v.controller.on_file_changed(&path).await.unwrap();

    v.controller
        .re_render_all_tracked(&HashSet::new())
        .await
        .expect(
            "the debounced re-render raised the write-tier gate over a read-only \
             file — an ERROR on the ordinary success path, once per ingest",
        );

    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        after, "Boil water\n",
        "the re-render wrote over an authoritative read-only file",
    );
}

/// The same walk must still re-render a WRITABLE document — the skip is the
/// tier's, not a blanket disabling of re-render.
#[tokio::test]
async fn a_writable_document_is_still_a_re_render_candidate() {
    let mut v = vault(
        FixtureAdapter::parsing(WriteTier::ReadWrite),
        "Boil water\n",
    );
    let path = v.file.clone();
    let _ = v.controller.on_file_changed(&path).await.unwrap();

    v.controller
        .re_render_all_tracked(&HashSet::new())
        .await
        .expect("a writable document re-renders");
}

/// INFO-level tracing capture, the shape `vault_path_escape.rs` uses for ERROR.
#[derive(Clone, Default)]
struct InfoCapture(Arc<Mutex<Vec<String>>>);

impl InfoCapture {
    fn skip_disclosures(&self) -> usize {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.contains("not a re-render candidate"))
            .count()
    }
}

struct MsgVisitor<'a>(&'a mut String);
impl Visit for MsgVisitor<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write;
        let _ = write!(self.0, "{}={:?} ", field.name(), value);
    }
}

impl<S: tracing::Subscriber> Layer<S> for InfoCapture {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        if *event.metadata().level() == tracing::Level::INFO {
            let mut buf = String::new();
            event.record(&mut MsgVisitor(&mut buf));
            self.0.lock().unwrap().push(buf);
        }
    }
}

/// The skip is disclosed once per file per incarnation. A supervisor `Reset`
/// starts a new one, so the same file's next skip is loud again.
#[tokio::test]
async fn a_reset_re_arms_the_read_only_skip_disclosure() {
    let cap = InfoCapture::default();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(cap.clone()));

    let mut v = vault(FixtureAdapter::parsing(WriteTier::ReadOnly), "Boil water\n");
    let path = v.file.clone();
    let _ = v.controller.on_file_changed(&path).await.unwrap();

    v.controller
        .re_render_all_tracked(&HashSet::new())
        .await
        .unwrap();
    v.controller
        .re_render_all_tracked(&HashSet::new())
        .await
        .unwrap();
    assert_eq!(
        cap.skip_disclosures(),
        1,
        "a healthy steady state was disclosed on every re-render burst",
    );

    v.controller.reset_holder();
    v.controller
        .re_render_all_tracked(&HashSet::new())
        .await
        .unwrap();
    assert_eq!(
        cap.skip_disclosures(),
        2,
        "the skip set outlived the incarnation it describes: after a Reset the \
         file is silently skipped and the set never shrinks",
    );
}

// ── 3b. The cold-boot skip refuses a row that lost its membership ───────────

/// ERROR-level tracing capture, the sibling of [`InfoCapture`].
#[derive(Clone, Default)]
struct ErrorCapture(Arc<Mutex<Vec<String>>>);

impl ErrorCapture {
    fn mentions(&self, needle: &str) -> usize {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.contains(needle))
            .count()
    }
}

impl<S: tracing::Subscriber> Layer<S> for ErrorCapture {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        if *event.metadata().level() == tracing::Level::ERROR {
            let mut buf = String::new();
            event.record(&mut MsgVisitor(&mut buf));
            self.0.lock().unwrap().push(buf);
        }
    }
}

/// The membership the row carries is a boot's whole account of a read-only
/// file's blocks, because the skip that reads it never parses the file.
///
/// The skip is reachable only for a format that embeds its document's identity
/// — it resolves the doc id before it decides anything — so the fixture format
/// grows one here. Cooklang embeds none, which is why the `.cook` suite cannot
/// reach this branch at all.
///
/// A row that kept its hash and lost its blocks must NOT be skipped: the skip
/// would register none of the file's blocks and every one of them would accept
/// edits that can never reach the disk.
#[tokio::test]
async fn a_read_only_row_without_its_membership_refuses_the_cold_boot_skip() {
    let cap = ErrorCapture::default();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(cap.clone()));

    let mut v = vault(
        FixtureAdapter::parsing(WriteTier::ReadOnly).with_embedded_doc_id("fixture-doc"),
        "Boil water\nStir\n",
    );
    let path = v.file.clone();
    let _ = v
        .controller
        .on_file_changed(&path)
        .await
        .expect("boot 1 ingests the file");
    let (file_id, stamped) = v.reader.file_row();
    assert!(
        !stamped.read_only_blocks.is_empty(),
        "premise: boot 1 stamps the membership beside the hash, else there is no \
         intact row for the control below",
    );

    // The damaged row: the hash stands, so the next boot still believes the
    // file is unchanged and would take the skip.
    v.reader.seed_file_row((
        file_id.clone(),
        FileProjection {
            read_only_blocks: Vec::new(),
            ..stamped.clone()
        },
    ));
    v.reader.blocks.lock().unwrap().clear();

    let (mut damaged, registry) = v.reboot();
    damaged.initialize().await.expect("boot 2 initializes");
    let _ = damaged
        .on_file_changed(&path)
        .await
        .expect("boot 2 ingests the file");

    assert_eq!(
        cap.mentions("carries no `read_only_blocks`"),
        1,
        "the skip was taken over a row that declares nothing — every block of an \
         authoritative file is now editable, silently",
    );
    assert!(
        !v.reader.blocks.lock().unwrap().is_empty(),
        "the refused skip must fall through to the full ingest, which re-derives \
         the membership from the file itself",
    );
    let step = EntityUri::block("Spaghetti-Carbonara.fixture::b::0");
    assert!(
        registry.refusal_for_block(&step).is_some(),
        "after the repair the file's blocks must earn the refusal again",
    );

    // The control: with the row INTACT the skip is taken — no ERROR, no
    // re-ingest — and the membership still reaches the registry. Without it
    // the assertion above would pass for a branch that is simply unreachable.
    v.reader.seed_file_row((file_id, stamped));
    v.reader.blocks.lock().unwrap().clear();
    let (mut intact, registry) = v.reboot();
    intact.initialize().await.expect("boot 3 initializes");
    let _ = intact
        .on_file_changed(&path)
        .await
        .expect("boot 3 ingests the file");

    assert_eq!(
        cap.mentions("carries no `read_only_blocks`"),
        1,
        "an intact row raised the damaged-row ERROR",
    );
    assert!(
        v.reader.blocks.lock().unwrap().is_empty(),
        "boot 3 re-ingested a file whose row was intact — the cold-boot skip did \
         not fire, so this test is not exercising it",
    );
    assert!(
        registry.refusal_for_block(&step).is_some(),
        "the skipped boot must load the membership its skipped parse would have \
         declared, or the file's blocks are editable until something re-ingests",
    );
}

// ── 4. The degraded signal names the format and clears on recovery ──────────

/// Records what the controller disclosed about ingest, in order.
#[derive(Default)]
struct DisclosureLog {
    entries: Mutex<Vec<String>>,
    /// The refusal SUBJECTS alone, unmixed with the reason — the reason names
    /// the path too, so a rendered line cannot tell what the condition is keyed
    /// by.
    subjects: Mutex<Vec<PathBuf>>,
}

impl DisclosureLog {
    fn entries(&self) -> Vec<String> {
        self.entries.lock().unwrap().clone()
    }

    fn subject_names(&self) -> Vec<String> {
        self.subjects
            .lock()
            .unwrap()
            .iter()
            .map(|p| p.display().to_string())
            .collect()
    }
}

impl holon_filesystem::WritebackDisclosure for DisclosureLog {
    fn writeback_degraded(&self, _: &str) {}
    fn writeback_stalled(&self, _: &std::path::Path, _: &str) {}
    fn writeback_resumed(&self, _: &std::path::Path) {}

    fn ingest_refused(&self, path: &Path, format: &str, reason: &str) {
        self.subjects.lock().unwrap().push(path.to_path_buf());
        self.entries.lock().unwrap().push(format!(
            "refused {} format={format} reason={reason}",
            path.display()
        ));
    }

    fn ingest_recovered(&self, path: &Path) {
        self.entries
            .lock()
            .unwrap()
            .push(format!("recovered {}", path.display()));
    }

    fn vault_file_emptied(&self, path: &Path, _: &str) {
        self.entries
            .lock()
            .unwrap()
            .push(format!("emptied {}", path.display()));
    }
    fn writeback_lossy(&self, _: &std::path::Path, _: &str) {}
    fn writeback_faithful(&self, _: &std::path::Path) {}

    fn block_in_two_files(
        &self,
        block_id: &holon_api::EntityUri,
        _: &holon_api::EntityUri,
        _: Option<&Path>,
        copy_files: &[&Path],
        conflict: bool,
    ) {
        self.entries.lock().unwrap().push(format!(
            "two files {block_id} {copy_files:?} conflict={conflict}"
        ));
    }

    fn deleted_block_kept_in_file(&self, block_id: &holon_api::EntityUri, file: &Path) {
        self.entries
            .lock()
            .unwrap()
            .push(format!("kept {block_id} {}", file.display()));
    }

    fn deletion_undone(
        &self,
        _: &holon_api::EntityUri,
        _: &std::path::Path,
        _: &[&std::path::Path],
    ) {
    }

    fn undone_deletion_resolved(&self, _: &holon_api::EntityUri) {}
    fn deletion_ended_by_edit(&self, _: &holon_api::EntityUri, _: &std::path::Path) {}
    fn deleted_block_changed_in_holon(&self, _: &holon_api::EntityUri, _: &std::path::Path) {}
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
        _: &std::path::Path,
        _: &str,
        _: &[String],
        _: &std::path::Path,
    ) {
    }
    fn vault_sync_not_started(&self, _: &std::path::Path, _: &str) {}
    fn vault_state_unreadable(&self, _: &std::path::Path, _: &std::path::Path, _: &str) {}
    fn vault_start_incomplete(&self, _: &std::path::Path, _: &str, _: &str) {}
    fn vault_backlog_ingesting(&self, _: &std::path::Path, _: usize, _: usize) {}
    fn vault_backlog_ingested(&self, _: &std::path::Path) {}
    fn written_files_unrecorded(&self, _: &std::path::Path, _: &[&std::path::Path], _: &str) {}
    fn written_files_recorded(&self, _: &std::path::Path) {}

    fn deleted_block_gone_from_file(&self, block_id: &holon_api::EntityUri) {
        self.entries
            .lock()
            .unwrap()
            .push(format!("kept gone {block_id}"));
    }

    fn block_in_one_file_again(&self, block_id: &holon_api::EntityUri) {
        self.entries
            .lock()
            .unwrap()
            .push(format!("one file {block_id}"));
    }
}

/// Entry `the-degraded-toast-is-stale-and-calls-cook-files-org`: the refusal
/// signal must name the FORMAT that refused (from the registry, never a
/// hard-coded "org"), be keyed by the FILE, and be RETRACTED the moment that
/// file's next ingest succeeds — a banner that outlives its own repair trains
/// the user to disbelieve every banner.
#[tokio::test]
async fn a_refusal_names_its_format_and_is_retracted_when_the_file_ingests() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let file = root.join("Spaghetti-Carbonara.fixture");
    std::fs::write(&file, "Boil water\n").unwrap();

    let log = Arc::new(DisclosureLog::default());
    let reader = Arc::new(RecordingReader::default());
    let docs = Arc::new(RecordingDocManager::default());

    // The refusing adapter first: the file is bad on this boot.
    let refusing = Arc::new(
        FormatRegistry::new(vec![Arc::new(FixtureAdapter::refusing(
            "unknown timer unit",
        ))])
        .unwrap(),
    );
    let mut controller = FileSyncController::with_formats(
        reader.clone(),
        docs.clone(),
        holon_filesystem::SyncFolders::of_org_folder(root.clone()),
        refusing,
        Arc::new(RecordingOrdering {
            reader: reader.clone(),
        }),
        Arc::new(RealFileSystem),
        std::sync::Arc::new(holon_api::SystemClock),
    )
    .with_downstream_projection(Arc::new(DirectProjection))
    .with_writeback_disclosure(log.clone());

    let _ = controller
        .on_file_changed(&file)
        .await
        .expect_err("the refusing adapter refuses");

    let refusal = log.entries().first().cloned().expect(
        "a refused file raised NO degraded condition — the app looks healthy while \
         one of its files is not ingested",
    );
    assert!(
        refusal.contains("format=fixture"),
        "the condition must name the format that refused, from the registry — a \
         message naming the wrong format sends the reader to look for a defect the \
         file cannot have. Got: {refusal}",
    );
    assert!(
        refusal.contains("unknown timer unit"),
        "the condition must carry the adapter's reason. Got: {refusal}",
    );
    assert!(
        refusal.contains("Spaghetti-Carbonara.fixture"),
        "the condition must name the file, so a repair lifts that file's banner and \
         leaves the others standing. Got: {refusal}",
    );

    // The file is repaired on disk: a parsing adapter now reads it.
    let parsing = Arc::new(
        FormatRegistry::new(vec![Arc::new(FixtureAdapter::parsing(WriteTier::ReadOnly))]).unwrap(),
    );
    let mut repaired = FileSyncController::with_formats(
        reader.clone(),
        docs.clone(),
        holon_filesystem::SyncFolders::of_org_folder(root.clone()),
        parsing,
        Arc::new(RecordingOrdering {
            reader: reader.clone(),
        }),
        Arc::new(RealFileSystem),
        std::sync::Arc::new(holon_api::SystemClock),
    )
    .with_downstream_projection(Arc::new(DirectProjection))
    .with_writeback_disclosure(log.clone());

    let _ = repaired
        .on_file_changed(&file)
        .await
        .expect("the repaired file ingests");

    let entries = log.entries();
    assert!(
        entries.iter().any(|e| e.starts_with("recovered ")),
        "the repaired file's successful ingest retracted NOTHING — the degraded \
         banner survives the fix it describes. Log: {entries:?}",
    );
}

/// The condition's SUBJECT is the file, asserted on its own: a rendered line
/// folds in the reason, which already names the path, so it holds whatever the
/// keying is. One refused file among healthy siblings of the same format must
/// raise one condition, named after that file — key it by the format instead
/// and one file's repair lifts every other refused file's banner.
#[tokio::test]
async fn a_refusal_is_keyed_by_the_file_not_by_its_format() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let good = root.join("Linsensuppe.fixture");
    let bad = root.join("Spaghetti-Carbonara.fixture");
    std::fs::write(&good, "Boil water\n").unwrap();
    std::fs::write(&bad, "Boil water for ~{5%Minuten}\n").unwrap();

    let log = Arc::new(DisclosureLog::default());
    let reader = Arc::new(RecordingReader::default());
    let docs = Arc::new(RecordingDocManager::default());
    let formats = Arc::new(
        FormatRegistry::new(vec![Arc::new(FixtureAdapter::refusing_only(
            "unknown timer unit",
            "Spaghetti",
        ))])
        .unwrap(),
    );
    let mut controller = FileSyncController::with_formats(
        reader.clone(),
        docs.clone(),
        holon_filesystem::SyncFolders::of_org_folder(root.clone()),
        formats,
        Arc::new(RecordingOrdering {
            reader: reader.clone(),
        }),
        Arc::new(RealFileSystem),
        std::sync::Arc::new(holon_api::SystemClock),
    )
    .with_downstream_projection(Arc::new(DirectProjection))
    .with_writeback_disclosure(log.clone());

    let _ = controller
        .on_file_changed(&good)
        .await
        .expect("the healthy sibling ingests");
    let _ = controller
        .on_file_changed(&bad)
        .await
        .expect_err("the adapter refuses the bad file");

    assert_eq!(
        log.subject_names(),
        vec![bad.display().to_string()],
        "the refusal is not keyed by the file it is about, so one file's repair \
         clears every other refused file's banner",
    );
}

// ── 5. A first ingest claims no work it does not do ─────────────────────────

/// WARN-level tracing capture, the sibling of [`InfoCapture`] and
/// [`ErrorCapture`].
#[derive(Clone, Default)]
struct WarnCapture(Arc<Mutex<Vec<String>>>);

impl WarnCapture {
    fn mentioning(&self, needle: &str) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.contains(needle))
            .cloned()
            .collect()
    }
}

impl<S: tracing::Subscriber> Layer<S> for WarnCapture {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        if *event.metadata().level() == tracing::Level::WARN {
            let mut buf = String::new();
            event.record(&mut MsgVisitor(&mut buf));
            self.0.lock().unwrap().push(buf);
        }
    }
}

/// Entry `2026-09-11-the-boot-scan-announces-a-vault-wide-re-render-it-never-runs`.
///
/// Every block of a file ingested for the FIRST time is, by definition, absent
/// from the store when the cross-doc membership guard asks which document
/// authoritatively owns it. That question is ordinary — the guard's own
/// contract reads "an id-less / brand-new / unknown block resolves to `None` →
/// normal ingest" — but the ancestor walk answered it by announcing a re-render
/// of every tracked file. One boot over Martin's vault printed 2535 such lines
/// and armed no bulk pass at all.
///
/// A disclosure of a consequence that does not follow is worse than silence:
/// it is the fail-loud channel reporting a fault where there is none, and it
/// sent a lane hunting a re-render storm that never happened.
#[tokio::test]
async fn a_first_ingest_announces_no_vault_wide_re_render() {
    let cap = WarnCapture::default();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(cap.clone()));

    let mut v = vault(
        FixtureAdapter::parsing(WriteTier::ReadWrite),
        "Boil water\nStir\nServe\n",
    );
    // A nested file ingested BEFORE its folder companion — the order an
    // initial scan hands files over in, where a chain's upper rows genuinely
    // have not landed yet.
    let nested = v.root.join("Sub").join("Tiramisu.fixture");
    std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
    std::fs::write(&nested, "Whip eggs\nSoak biscuits\n").unwrap();
    let companion = v.root.join("Sub.fixture");
    std::fs::write(&companion, "The folder companion\n").unwrap();

    for path in [v.file.clone(), nested, companion] {
        let _ = v
            .controller
            .on_file_changed(&path)
            .await
            .unwrap_or_else(|e| panic!("{} ingests: {e}", path.display()));
    }

    let breaks = cap.mentioning("[nearest_page_ancestor]");
    assert!(
        breaks.is_empty(),
        "an ordinary first ingest reported {} broken ancestor walk(s). Every one is a block \
         this very ingest is about to create, asked about before it exists — the guard's own \
         contract calls that answer normal ingest. The lines were:\n{}",
        breaks.len(),
        breaks.join("\n"),
    );

    let claims = cap.mentioning("re-render of every tracked file");
    assert!(
        claims.is_empty(),
        "an ordinary first ingest announced {} vault-wide re-render(s) that no routing \
         decision asked for — the walk narrates a consequence only its caller knows, and \
         these callers collapse every 'no page' answer to `None` and re-render nothing. \
         The lines were:\n{}",
        claims.len(),
        claims.join("\n"),
    );
}
