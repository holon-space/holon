//! At rest, file sync makes no file call that grows with the vault.
//!
//! The production loop runs over a counting file system on a paused clock. A
//! vault and the same vault four times over rest for the same window; the
//! file calls of the second may exceed those of the first only by the budget
//! of a slow scan per added file.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use fluxdi::Injector;
use fluxdi::Provider;
use fluxdi::Shared;
use holon_api::block::Block;
use holon_api::entity_uri::EntityUri;
use holon_api::lifecycle::SessionShutdown;
use holon_core::block_ordering::BlockOrdering;
use holon_core::consolidator::Seen;
use holon_core::traits::Result as OrderingResult;
use holon_filesystem::FileSystem;
use holon_filesystem::InMemoryFileSystem;
use holon_orgmode::OrgModeConfig;
use holon_orgmode::di::FileSyncStarted;
use holon_orgmode::di::FileWatcherReadySignal;
use holon_orgmode::di::OrgSyncIdleSignal;
use holon_orgmode::di::VaultBacklogDrained;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use crate::counting_fs::CountingFs;
use crate::counting_fs::Counts;
use crate::counting_fs::Kind;
use crate::org_vault_double::ApplyingOrdering;
use crate::org_vault_double::Disclosures;
use crate::org_vault_double::PageStore;
use crate::org_vault_double::Refusals;
use crate::org_vault_double::Rows;
use crate::org_vault_double::StoreReader;

const SLOW_PERIOD: Duration = Duration::from_secs(300);
/// Not on an edge of the 2 s, 5 s, 60 s or 300 s timers.
const WINDOW_START: Duration = Duration::from_secs(331);
const WINDOW: Duration = Duration::from_secs(600);
const HANG_GUARD: Duration = Duration::from_secs(120);
const PROBE_BOUND: Duration = Duration::from_secs(30);
static PROBES: AtomicUsize = AtomicUsize::new(0);
const COPIES: usize = 4;
const STOPPED: &str = "file sync has stopped";

/// The calls a window may add for each added file: one slow scan per slow
/// period stats each file once and walks over it once.
fn budget_per_added_file(kind: Kind) -> u64 {
    match kind {
        Kind::Stat | Kind::WalkedEntries => WINDOW.as_secs() / SLOW_PERIOD.as_secs(),
        Kind::Read | Kind::Write | Kind::Walk => 0,
    }
}

/// The store refuses each block whose id carries this mark.
const STORE_REFUSES: &str = "refused-by-store";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Class {
    Healthy,
    WrittenByHolon,
    Empty,
    RefusedByParser,
    RefusedByStore,
    ClaimedDocument,
    ClaimedBlockSlug,
    NamedPage,
    UnrecordedHome,
}

impl Class {
    const ALL: [Class; 9] = [
        Class::Healthy,
        Class::WrittenByHolon,
        Class::Empty,
        Class::RefusedByParser,
        Class::RefusedByStore,
        Class::ClaimedDocument,
        Class::ClaimedBlockSlug,
        Class::NamedPage,
        Class::UnrecordedHome,
    ];

    /// The words of the disclosure that refuses a file of this class in a
    /// vault of `classes`.
    fn reason(self, classes: &[Class]) -> &'static str {
        match self {
            Class::Healthy | Class::WrittenByHolon | Class::Empty => "",
            Class::RefusedByParser => "was REFUSED by the org adapter",
            Class::RefusedByStore => "[double] the store refuses",
            Class::ClaimedDocument => "DUPLICATE DOCUMENT ID",
            Class::ClaimedBlockSlug => "DUPLICATE BLOCK ID",
            Class::NamedPage => "SHARED PAGE NAME",
            // A file whose `#+ID:` does not parse can be the file of any page,
            // so beside it no file can take a page by its name alone.
            Class::UnrecordedHome if classes.contains(&Class::RefusedByParser) => {
                "UNSETTLED DOCUMENT IDENTITY"
            }
            Class::UnrecordedHome => "PAGE HOME UNKNOWN",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Change {
    None,
    Edit,
    NewFile,
    Delete,
    Rename,
}

#[derive(Debug, Clone)]
struct Case {
    depth: usize,
    folder_pages: bool,
    files_per_folder: usize,
    classes: Vec<Class>,
    change: Change,
    restart: bool,
}

fn page(id: &str, headline_id: &str) -> String {
    format!("#+ID: {id}\n* Headline of {id}\n:PROPERTIES:\n:ID: {headline_id}\n:END:\n")
}

/// One copy of the case's vault below `root/c<copy>`.
struct Copy {
    folders: Vec<PathBuf>,
    files: Vec<(PathBuf, String)>,
    /// Pages the store holds without a file: Holon writes them at the start.
    holon_pages: Vec<String>,
    /// Pages the store holds whose home no record names.
    unrecorded_pages: Vec<String>,
    /// Written after the start, once the store lost the row of the document
    /// `.0`: a slug whose store authority names no document is contested.
    contested: Vec<(String, PathBuf, String)>,
    /// Files that wait refused: one of each group is refused with the reason.
    waiting: Vec<(&'static str, Vec<PathBuf>)>,
}

fn copy_of(case: &Case, root: &Path, copy: usize) -> Copy {
    let tag = format!("c{copy}");
    let mut folders = vec![root.join(&tag)];
    for d in 1..=case.depth {
        let next = folders.last().unwrap().join(format!("d{d}"));
        folders.push(next);
    }
    let mut files = Vec::new();
    if case.folder_pages {
        for (i, folder) in folders.iter().enumerate() {
            let id = format!("{tag}-folder{i}");
            files.push((folder.with_extension("org"), page(&id, &format!("{id}-h"))));
        }
    }
    for (i, folder) in folders.iter().enumerate() {
        for j in 0..case.files_per_folder {
            let id = format!("{tag}-f{i}-{j}");
            files.push((
                folder.join(format!("f{j}.org")),
                page(&id, &format!("{id}-h")),
            ));
        }
    }
    let mut holon_pages = Vec::new();
    let mut unrecorded_pages = Vec::new();
    let mut contested = Vec::new();
    let mut waiting = Vec::new();
    for (k, class) in case.classes.iter().enumerate() {
        let folder = &folders[k % folders.len()];
        let id = format!("{tag}-k{k}");
        let a = folder.join(format!("k{k}a.org"));
        let b = folder.join(format!("k{k}b.org"));
        let reason = class.reason(&case.classes);
        match class {
            Class::Healthy => files.push((a, page(&id, &format!("{id}-h")))),
            Class::WrittenByHolon => holon_pages.push(id),
            Class::Empty => files.push((a, String::new())),
            Class::RefusedByParser => {
                waiting.push((reason, vec![a.clone()]));
                files.push((a, page(&format!("block:{id}"), &id)))
            }
            Class::RefusedByStore => {
                waiting.push((reason, vec![a.clone()]));
                files.push((
                    a,
                    page(
                        &format!("{id}-{STORE_REFUSES}"),
                        &format!("{id}-{STORE_REFUSES}-h"),
                    ),
                ))
            }
            Class::ClaimedDocument => {
                waiting.push((reason, vec![a.clone(), b.clone()]));
                files.push((a, page(&id, &format!("{id}-ha"))));
                files.push((b, page(&id, &format!("{id}-hb"))));
            }
            Class::ClaimedBlockSlug => {
                waiting.push((reason, vec![b.clone()]));
                files.push((a, page(&format!("{id}-a"), &format!("{id}-slug"))));
                contested.push((
                    format!("{id}-a"),
                    b,
                    page(&format!("{id}-b"), &format!("{id}-slug")),
                ));
            }
            // Two names that differ in spacing only are two files on disk and
            // one page; the file whose `#+ID:` names the page holds it.
            Class::NamedPage => {
                let holder = folder.join(format!("k{k}  n.org"));
                let named = folder.join(format!("k{k} n.org"));
                waiting.push((reason, vec![named.clone()]));
                files.push((holder, page(&id, &format!("{id}-h"))));
                files.push((named, "* A headline without an id\n".to_string()));
            }
            // A page of an earlier session, named by an org file that does
            // not declare its blocks and by a recipe beside it that its
            // format refuses, so it is no rival.
            Class::UnrecordedHome => {
                let name = format!("{tag}-u{k}");
                let org = root.join(format!("{name}.org"));
                waiting.push((reason, vec![org.clone()]));
                files.push((org, "* A headline without an id\n".to_string()));
                files.push((
                    root.join(format!("{name}.{RECIPE}")),
                    "a recipe".to_string(),
                ));
                unrecorded_pages.push(name);
            }
        }
    }
    Copy {
        folders,
        files,
        holon_pages,
        unrecorded_pages,
        contested,
        waiting,
    }
}

/// The store doubles, shared by every boot of one vault.
#[derive(Clone, Default)]
struct Store {
    ordering: ApplyingOrdering,
    rows: Rows,
    refusals: Refusals,
    keeps_records: Arc<AtomicBool>,
    /// The calls of the loop on the store doubles.
    calls: Arc<AtomicUsize>,
    docs: PageStore,
    /// Each boot fails its first load of the file rows.
    forgets_homes: Arc<AtomicBool>,
}

impl Store {
    fn put_page(&self, id: &str) {
        let uri = EntityUri::block(id);
        let mut page = Block::new_text(uri.clone(), EntityUri::no_parent(), id);
        page.set_page(true);
        let child_id = EntityUri::block(&format!("{id}-h"));
        let child = Block::new_text(child_id.clone(), uri.clone(), "written by Holon");
        self.docs
            .by_id
            .lock()
            .unwrap()
            .insert(uri.clone(), page.clone());
        let mut store = self.ordering.store.lock().unwrap();
        store.insert(uri.clone(), page);
        store.insert(child_id.clone(), child);
        self.ordering
            .children
            .lock()
            .unwrap()
            .entry(uri)
            .or_default()
            .push(child_id);
    }

    fn reader(&self) -> StoreReader {
        StoreReader(
            self.ordering.store.clone(),
            self.ordering.children.clone(),
            self.rows.clone(),
            self.refusals.clone(),
            self.keeps_records.clone(),
        )
    }
}

/// The pages and the blocks live in one database in the product: a page
/// created here is a block that the name chain of a deletion reads.
struct OneDatabase(Store);

#[async_trait]
impl holon_filesystem::DocumentManager for OneDatabase {
    async fn find_by_parent_and_name(
        &self,
        parent_id: &EntityUri,
        title: &str,
    ) -> anyhow::Result<Option<Block>> {
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        self.0.docs.find_by_parent_and_name(parent_id, title).await
    }
    async fn create(&self, doc: Block) -> anyhow::Result<Block> {
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        self.0
            .ordering
            .store
            .lock()
            .unwrap()
            .insert(doc.id.clone(), doc.clone());
        self.0.docs.create(doc).await
    }
    async fn get_by_id(&self, id: &EntityUri) -> anyhow::Result<Option<Block>> {
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        self.0.docs.get_by_id(id).await
    }
    async fn update_metadata(&self, doc: &Block) -> anyhow::Result<()> {
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        self.0
            .ordering
            .store
            .lock()
            .unwrap()
            .insert(doc.id.clone(), doc.clone());
        self.0.docs.update_metadata(doc).await
    }
}

/// The store, except that the first load of the file rows fails while
/// `forgets` is set.
struct ForgetsHomes {
    inner: StoreReader,
    calls: Arc<AtomicUsize>,
    forgets: AtomicBool,
}

#[async_trait]
impl holon_filesystem::BlockReader for ForgetsHomes {
    async fn get_blocks(&self, doc_id: &EntityUri) -> anyhow::Result<Vec<Block>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get_blocks(doc_id).await
    }
    async fn doc_block_topology(
        &self,
        doc_id: &EntityUri,
    ) -> anyhow::Result<Vec<(EntityUri, EntityUri)>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.doc_block_topology(doc_id).await
    }
    async fn get_block_authoritative(&self, id: &EntityUri) -> anyhow::Result<Option<Block>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get_block_authoritative(id).await
    }
    async fn iter_documents_with_blocks(&self) -> anyhow::Result<Vec<(EntityUri, Vec<Block>)>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.iter_documents_with_blocks().await
    }
    async fn load_file_projections(
        &self,
    ) -> anyhow::Result<Vec<(EntityUri, holon_filesystem::FileProjection)>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match self.forgets.swap(false, Ordering::SeqCst) {
            true => anyhow::bail!("[double] the store cannot load the file rows"),
            false => self.inner.load_file_projections().await,
        }
    }
    async fn persist_file_projection(
        &self,
        file: &EntityUri,
        a: &str,
        b: &str,
        projection: &holon_filesystem::FileProjection,
    ) -> anyhow::Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner
            .persist_file_projection(file, a, b, projection)
            .await
    }
    async fn record_file_hash(
        &self,
        file: &EntityUri,
        hash: &str,
        base_hash: &str,
    ) -> anyhow::Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.record_file_hash(file, hash, base_hash).await
    }
    async fn load_ingest_refusals(
        &self,
    ) -> anyhow::Result<Vec<(EntityUri, holon_filesystem::sync_ports::IngestRefusal)>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.load_ingest_refusals().await
    }
    async fn record_ingest_refusal(
        &self,
        file: &EntityUri,
        a: &str,
        b: &str,
        refusal: &holon_filesystem::sync_ports::IngestRefusal,
    ) -> anyhow::Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.record_ingest_refusal(file, a, b, refusal).await
    }
    async fn clear_ingest_refusal(&self, file: &EntityUri) -> anyhow::Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.clear_ingest_refusal(file).await
    }
    async fn wait_for_blocks_in_feed(&self, ids: &[String], timeout_ms: u64) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.wait_for_blocks_in_feed(ids, timeout_ms).await
    }
    async fn blocks_in_feed_count(&self, ids: &[String]) -> usize {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.blocks_in_feed_count(ids).await
    }
}

const RECIPE: &str = "recipe";

/// A format whose files name their page by their path, as a plugin's do, and
/// whose parser refuses every file.
struct RefusedRecipes;

impl holon_core::FileFormatAdapter for RefusedRecipes {
    fn extensions(&self) -> &'static [&'static str] {
        &[RECIPE]
    }
    fn write_tier(&self) -> holon_core::WriteTier {
        holon_core::WriteTier::ReadOnly
    }
    fn document_identity(&self) -> holon_core::DocumentIdentity {
        holon_core::DocumentIdentity::ByRecordedHome
    }
    fn parse(
        &self,
        path: &Path,
        _: &str,
        _: &EntityUri,
        _: &Path,
    ) -> anyhow::Result<holon_core::FileFormatParseResult> {
        anyhow::bail!("[double] the recipe {} does not parse", path.display())
    }
    fn render_document(
        &self,
        _: &Block,
        _: &[Block],
        path: &Path,
        _: &EntityUri,
    ) -> anyhow::Result<holon_api::Rendered> {
        anyhow::bail!("[double] recipes are read-only: {}", path.display())
    }
    fn render_blocks(
        &self,
        _: &[Block],
        path: &Path,
        _: &EntityUri,
    ) -> anyhow::Result<holon_api::Rendered> {
        anyhow::bail!("[double] recipes are read-only: {}", path.display())
    }
    fn doc_id_from_content(&self, _: &str) -> anyhow::Result<Option<EntityUri>> {
        Ok(None)
    }
    fn build_block_params(
        &self,
        block: &Block,
        _: &EntityUri,
        _: &EntityUri,
        _: Option<&Block>,
    ) -> holon_api::StorageEntity {
        panic!("[double] a refused recipe has no block {}", block.id)
    }
    fn content_differs(&self, a: &Block, _: &Block) -> bool {
        panic!("[double] a refused recipe has no block {}", a.id)
    }
    fn format_name(&self) -> &'static str {
        RECIPE
    }
    fn writeback_drops(
        &self,
        path: &Path,
        _: &str,
        _: &str,
        _: &[(&Path, &str)],
        _: &std::collections::HashSet<String>,
        _: &Path,
    ) -> anyhow::Result<holon_core::file_format::WritebackDropVerdict> {
        anyhow::bail!("[double] recipes are read-only: {}", path.display())
    }
}

struct RefusingOrdering(ApplyingOrdering, Arc<AtomicUsize>);

fn refuses(id: &EntityUri) -> OrderingResult<()> {
    match id.as_str().contains(STORE_REFUSES) {
        true => Err(format!("[double] the store refuses {id}").into()),
        false => Ok(()),
    }
}

#[async_trait]
impl BlockOrdering for RefusingOrdering {
    async fn place(
        &self,
        id: &EntityUri,
        parent: &EntityUri,
        after: Option<&EntityUri>,
    ) -> OrderingResult<()> {
        self.1.fetch_add(1, Ordering::SeqCst);
        self.0.place(id, parent, after).await
    }
    async fn prev_sibling(&self, id: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        self.1.fetch_add(1, Ordering::SeqCst);
        self.0.prev_sibling(id).await
    }
    async fn next_sibling(&self, id: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        self.1.fetch_add(1, Ordering::SeqCst);
        self.0.next_sibling(id).await
    }
    async fn first_child(&self, parent: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        self.1.fetch_add(1, Ordering::SeqCst);
        self.0.first_child(parent).await
    }
    async fn last_child(&self, parent: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        self.1.fetch_add(1, Ordering::SeqCst);
        self.0.last_child(parent).await
    }
    async fn create_in_tree(
        &self,
        parent_id: &EntityUri,
        after: Option<&EntityUri>,
        id: &EntityUri,
        content: holon_api::BlockContent,
        properties: &std::collections::HashMap<String, holon_api::Value>,
        edges: &holon_api::BlockEdges,
    ) -> OrderingResult<bool> {
        self.1.fetch_add(1, Ordering::SeqCst);
        refuses(id)?;
        self.0
            .create_in_tree(parent_id, after, id, content, properties, edges)
            .await
    }
    async fn update_in_tree(&self, params: holon_api::StorageEntity) -> OrderingResult<()> {
        self.1.fetch_add(1, Ordering::SeqCst);
        self.0.update_in_tree(params).await
    }
    async fn delete_in_tree(&self, params: holon_api::StorageEntity) -> OrderingResult<()> {
        self.1.fetch_add(1, Ordering::SeqCst);
        self.0.delete_in_tree(params).await
    }
    async fn children(&self, parent: &EntityUri) -> OrderingResult<Vec<EntityUri>> {
        self.1.fetch_add(1, Ordering::SeqCst);
        self.0.children(parent).await
    }
    async fn ever_seen(&self, id: &EntityUri) -> OrderingResult<Seen> {
        self.1.fetch_add(1, Ordering::SeqCst);
        self.0.ever_seen(id).await
    }
    async fn reseed_content(&self, blocks: &[(EntityUri, String)]) -> OrderingResult<usize> {
        self.1.fetch_add(1, Ordering::SeqCst);
        self.0.reseed_content(blocks).await
    }
}

/// One boot of the production file-sync loop.
struct Session {
    injector: Injector,
    shutdown: Arc<SessionShutdown>,
    idle: Arc<OrgSyncIdleSignal>,
    started: tokio::time::Instant,
    ready: anyhow::Result<()>,
    drained: anyhow::Result<()>,
    disclosures: Arc<Disclosures>,
}

async fn boot(
    root: &Path,
    fs: &Arc<CountingFs>,
    mem: &Arc<InMemoryFileSystem>,
    store: &Store,
) -> Session {
    let injector = Injector::root();
    let shutdown = Arc::new(SessionShutdown::new());
    let disclosures = Arc::new(Disclosures::default());
    {
        let fs = fs.clone();
        injector
            .provide::<dyn FileSystem>(Provider::root(move |_| fs.clone() as Arc<dyn FileSystem>));
        let mem = mem.clone();
        injector.provide::<dyn holon_filesystem::FileChangeSource>(Provider::root(move |_| {
            mem.clone() as Arc<dyn holon_filesystem::FileChangeSource>
        }));
        let root = root.to_path_buf();
        injector.provide::<OrgModeConfig>(Provider::root(move |_| {
            Shared::new(OrgModeConfig::new(root.clone()))
        }));
        let s = store.clone();
        injector.provide::<dyn holon_filesystem::BlockReader>(Provider::root(move |_| {
            Arc::new(ForgetsHomes {
                inner: s.reader(),
                calls: s.calls.clone(),
                forgets: AtomicBool::new(s.forgets_homes.load(Ordering::SeqCst)),
            }) as Arc<dyn holon_filesystem::BlockReader>
        }));
        injector.provide::<holon_core::FormatRegistry>(Provider::root(|_| {
            Shared::new(
                holon_core::FormatRegistry::new(vec![
                    Arc::new(
                        holon_orgmode::file_format::OrgFormatAdapter::with_classifier(
                            Default::default(),
                        ),
                    ),
                    Arc::new(RefusedRecipes),
                ])
                .expect("org and recipes share no extension"),
            )
        }));
        let s = store.clone();
        injector.provide::<dyn holon_filesystem::DocumentManager>(Provider::root(move |_| {
            Arc::new(OneDatabase(s.clone())) as Arc<dyn holon_filesystem::DocumentManager>
        }));
        let (ordering, calls) = (store.ordering.clone(), store.calls.clone());
        injector.provide::<dyn BlockOrdering>(Provider::root(move |_| {
            Arc::new(RefusingOrdering(ordering.clone(), calls.clone())) as Arc<dyn BlockOrdering>
        }));
        let d = disclosures.clone();
        injector.provide::<dyn holon_filesystem::WritebackDisclosure>(Provider::root(move |_| {
            d.clone() as Arc<dyn holon_filesystem::WritebackDisclosure>
        }));
        injector.provide::<holon_api::InjectedClock>(Provider::root(|_| {
            Shared::new(holon_api::InjectedClock(Arc::new(holon_api::SystemClock)))
        }));
        let s = shutdown.clone();
        injector.provide::<SessionShutdown>(Provider::root(move |_| s.clone()));
    }
    holon_orgmode::di::register_org_file_sync_core(&injector)
        .expect("the file sync core registers");
    let started = tokio::time::Instant::now();
    injector.resolve_async::<FileSyncStarted>().await;
    let idle = injector.resolve::<OrgSyncIdleSignal>();
    let ready = injector
        .resolve::<FileWatcherReadySignal>()
        .wait_ready()
        .await;
    let drained = injector
        .resolve::<VaultBacklogDrained>()
        .wait_drained()
        .await;
    Session {
        injector,
        shutdown,
        idle,
        started,
        ready,
        drained,
        disclosures,
    }
}

/// A row names its file by the percent-encoded path below the root.
fn is_row_of(file: &EntityUri, path: &Path) -> bool {
    let depth = file.as_str().matches('/').count() + 1;
    let names: Vec<String> = path
        .iter()
        .map(|part| part.to_string_lossy().into_owned())
        .collect();
    names.len() >= depth && EntityUri::file(&names[names.len() - depth..].join("/")) == *file
}

impl Session {
    /// A living loop answers a new file whose headline has no id: an `:ID:`
    /// line, or a disclosure that names it when a planted fault refuses it.
    /// The file is read and not the store, whose lock a dead loop can have
    /// poisoned.
    async fn lives(&self, root: &Path, mem: &InMemoryFileSystem) -> Result<(), String> {
        let n = PROBES.fetch_add(1, Ordering::SeqCst);
        let probe = root.join(format!("probe-{n}.org"));
        mem.write(&probe, format!("#+ID: probe-{n}\n{NO_ID}").as_bytes())
            .await
            .unwrap();
        let named = probe.display().to_string();
        let deadline = tokio::time::Instant::now() + PROBE_BOUND;
        while tokio::time::Instant::now() < deadline {
            let text = mem.read_to_string(&probe).await.unwrap();
            if text.lines().any(|l| l.trim_start().starts_with(":ID:"))
                || self.disclosures.calls().iter().any(|c| c.contains(&named))
            {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(format!(
            "{STOPPED}: {} has no :ID: line and no disclosure {PROBE_BOUND:?} after it was written; disclosures: {:?}",
            probe.display(),
            self.disclosures.calls()
        ))
    }

    async fn stop(self) {
        self.shutdown
            .shutdown(Duration::from_secs(30))
            .await
            .unwrap_or_else(|e| panic!("the session did not stop: {e:?}"));
        drop(self.injector);
    }

    /// The occurrences of the write-back net, or only those it minted for an
    /// auto firing.
    fn net_occurrences(&self, minted_only: bool) -> usize {
        self.idle.writeback_net().read(|exec| {
            exec.occurrences()
                .filter(|(id, _)| {
                    !minted_only || matches!(id, holon_net::exec::OccurrenceId::Minted { .. })
                })
                .count()
        })
    }

    /// Which drawn file is not in its class, if one is not.
    fn out_of_class(&self, vault: &[Copy], store: &Store) -> Vec<String> {
        let calls = self.disclosures.calls();
        let rows = store.rows.lock().unwrap();
        let tracked = |path: &PathBuf| {
            rows.iter()
                .any(|(file, row)| row.document_id.is_some() && is_row_of(file, path))
        };
        let mut why = Vec::new();
        for (reason, group) in vault.iter().flat_map(|c| &c.waiting) {
            let refusal = group.iter().find_map(|path| {
                let refused = format!("refused {}: ", path.display());
                calls
                    .iter()
                    .rposition(|call| call.starts_with(&refused) && call.contains(reason))
                    .map(|at| (path, at))
            });
            match refusal {
                None => why.push(format!(
                    "no disclosure refuses a file of {group:?} with {reason:?}"
                )),
                Some((path, at)) => {
                    let recovered = format!("recovered {}", path.display());
                    if calls[at..].contains(&recovered) {
                        why.push(format!("{} recovered after its refusal", path.display()));
                    }
                    if tracked(path) {
                        why.push(format!(
                            "{} is refused with {reason:?} and has a document row",
                            path.display()
                        ));
                    }
                }
            }
        }
        for id in vault.iter().flat_map(|c| &c.holon_pages) {
            let doc = EntityUri::block(id);
            if !rows
                .values()
                .any(|row| row.document_id.as_ref() == Some(&doc))
            {
                why.push(format!("Holon wrote no file of the page {id}"));
            }
        }
        let refused: Vec<String> = vault
            .iter()
            .flat_map(|c| c.waiting.iter().flat_map(|(_, group)| group))
            .map(|path| path.display().to_string())
            .collect();
        let unstamped: Vec<String> = rows
            .iter()
            .filter(|(_, row)| row.content_hash.is_empty() && row.document_id.is_some())
            .map(|(file, _)| file.to_string())
            .filter(|file| {
                let rel = file.trim_start_matches("file:");
                !refused.iter().any(|path| path.ends_with(rel))
            })
            .collect();
        if !unstamped.is_empty() {
            why.push(format!("files without a stored hash: {unstamped:?}"));
        }
        if !why.is_empty() {
            why.push(format!("ready: {:?}; disclosures: {calls:?}", self.ready));
        }
        why
    }

    /// Each unsettled document with the transitions it waits for.
    fn unsettled_transitions(&self) -> Vec<String> {
        use holon_filesystem::writeback_net as net;
        self.idle.writeback_net().read(|exec| {
            net::unsettled(exec)
                .into_iter()
                .map(|doc| {
                    let waits: Vec<String> = std::iter::once(net::READ_DISK)
                        .chain(net::CATCH_UP)
                        .map(|t| {
                            format!(
                                "{t}: why_not {:?}, mark {:?}",
                                net::why_not(exec, t, &doc),
                                exec.mark(t, &doc).map(|m| &m.cause)
                            )
                        })
                        .collect();
                    format!(
                        "document {doc} ({:?}): {}",
                        net::converged(exec, &doc),
                        waits.join(", ")
                    )
                })
                .collect()
        })
    }

    /// Why the loop is not at rest, if it is not.
    fn unrest(&self) -> Vec<String> {
        let mut why = Vec::new();
        if let Err(e) = &self.drained {
            why.push(format!("the backlog did not drain: {e:#}"));
        }
        let unsettled = self.idle.writeback_unsettled();
        if !unsettled.is_empty() {
            why.push(format!(
                "the write-back net is not settled: {unsettled:?}: {}",
                self.unsettled_transitions().join("; ")
            ));
        }
        if self.idle.pass_in_flight() {
            why.push("a pass is in flight".to_string());
        }
        why
    }
}

/// What one vault cost in the window.
#[derive(Debug)]
struct Rest {
    files: u64,
    /// The calls before the window: the boot and the changes.
    before: Counts,
    calls: Counts,
    net_occurrences: usize,
    store_calls: usize,
    /// Each (kind, path, calls) over the budget of one added file.
    over_on_one_path: Vec<(Kind, PathBuf, u64)>,
}

async fn apply_change(change: Change, mem: &InMemoryFileSystem, copy: &Copy, tag: usize) {
    let folder = &copy.folders[0];
    let first = folder.join("f0.org");
    match change {
        Change::None => {}
        Change::Edit => {
            let id = format!("c{tag}-f0-0");
            let text = format!("{}* An edit\n", page(&id, &format!("{id}-h")));
            mem.write(&first, text.as_bytes()).await.unwrap();
        }
        Change::NewFile => {
            let id = format!("c{tag}-new");
            mem.write(
                &folder.join("new.org"),
                page(&id, &format!("{id}-h")).as_bytes(),
            )
            .await
            .unwrap();
        }
        Change::Delete => mem.remove(&first).await.unwrap(),
        Change::Rename => mem
            .rename(&first, &folder.join("renamed.org"))
            .await
            .unwrap(),
    }
}

impl Store {
    /// A new title with no event: the file of the page owes a move.
    fn retitle(&self, id: &str, title: &str) {
        let uri = EntityUri::block(id);
        let mut store = self.ordering.store.lock().unwrap();
        let old = store.get(&uri).expect("the page is in the store").clone();
        let mut page = Block::new_text(uri.clone(), old.parent_id.clone(), title);
        page.set_page(true);
        self.docs
            .by_id
            .lock()
            .unwrap()
            .insert(uri.clone(), page.clone());
        store.insert(uri, page);
    }

    /// The store lost the row of `id`: its parent lists it no more.
    fn lose_row(&self, id: &EntityUri) {
        let row = self.ordering.store.lock().unwrap().remove(id);
        let row = row.unwrap_or_else(|| panic!("the store holds no row {id}"));
        let mut children = self.ordering.children.lock().unwrap();
        let siblings = children
            .get_mut(&row.parent_id)
            .unwrap_or_else(|| panic!("the parent of {id} lists no children"));
        siblings.retain(|c| c != id);
    }
}

struct Planted {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    mem: Arc<InMemoryFileSystem>,
    store: Store,
    vault: Vec<Copy>,
}

async fn plant(case: &Case, copies: usize) -> Planted {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let mem = Arc::new(InMemoryFileSystem::new());
    mem.mkdir_all(&root);
    let store = Store::default();
    let vault: Vec<Copy> = (0..copies).map(|c| copy_of(case, &root, c)).collect();
    for copy in &vault {
        for folder in &copy.folders {
            mem.mkdir_all(folder);
        }
        for (path, text) in &copy.files {
            mem.write(path, text.as_bytes()).await.unwrap();
        }
        for id in &copy.holon_pages {
            store.put_page(id);
        }
        for id in &copy.unrecorded_pages {
            store.put_page(id);
            store.forgets_homes.store(true, Ordering::SeqCst);
        }
    }
    Planted {
        _tmp: tmp,
        root,
        mem,
        store,
        vault,
    }
}

/// Runs `fut` on a paused clock of its own, with a wall-clock hang guard.
fn on_paused_clock<T: Send + 'static>(
    what: String,
    fut: impl std::future::Future<Output = T> + Send + 'static,
) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        let _ = tx.send(rt.block_on(fut)); // ALLOW(dropped-receiver): the hang guard fired and stopped waiting
    });
    match rx.recv_timeout(HANG_GUARD) {
        Ok(out) => out,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            panic!("hang guard: {what} did not finish within {HANG_GUARD:?} of wall time")
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            panic!("{what} panicked; its message is above")
        }
    }
}

async fn rest_of(case: &Case, copies: usize) -> Result<Rest, String> {
    let Planted {
        _tmp,
        root,
        mem,
        store,
        vault,
    } = plant(case, copies).await;
    let fs = Arc::new(CountingFs::new(mem.clone()));
    let mut session = boot(&root, &fs, &mem, &store).await;
    for (tag, copy) in vault.iter().enumerate() {
        apply_change(case.change, &mem, copy, tag).await;
    }
    if case.restart {
        tokio::time::sleep(Duration::from_secs(30)).await;
        session.lives(&root, &mem).await?;
        session.stop().await;
        session = boot(&root, &fs, &mem, &store).await;
    }
    // The claims that only a file written after the boot meets.
    contest(&vault, &store, &mem).await;
    tokio::time::sleep_until(session.started + WINDOW_START).await;
    let mut unrest = session.out_of_class(&vault, &store);
    unrest.extend(session.unrest());
    if !unrest.is_empty() {
        // A dead loop is named as such, not as unrest.
        session.lives(&root, &mem).await?;
        return Err(format!(
            "the vault of {copies} cop(ies) is not at rest {WINDOW_START:?} after the start: {}",
            unrest.join("; ")
        ));
    }
    let (calls_before, net_before) = (fs.counts(), session.net_occurrences(false));
    let (paths_before, store_before) = (fs.calls_by_path(), store.calls.load(Ordering::SeqCst));
    tokio::time::sleep(WINDOW).await;
    let mut over_on_one_path: Vec<(Kind, PathBuf, u64)> = fs
        .calls_by_path()
        .into_iter()
        .map(|((kind, path), n)| {
            let before = paths_before
                .get(&(kind, path.clone()))
                .copied()
                .unwrap_or(0);
            (kind, path, n - before)
        })
        .filter(|(kind, _, n)| *n > budget_per_added_file(*kind))
        .collect();
    over_on_one_path.sort_by(|a, b| (a.0.name(), &a.1).cmp(&(b.0.name(), &b.1)));
    let rest = Rest {
        files: mem.scan_directory(&root).await.unwrap().files.len() as u64,
        before: calls_before,
        calls: fs.counts().since(&calls_before),
        net_occurrences: session.net_occurrences(false) - net_before,
        store_calls: store.calls.load(Ordering::SeqCst) - store_before,
        over_on_one_path,
    };
    // A meter that cannot see the probe cannot see a firing in the window.
    let minted = session.net_occurrences(true);
    session.lives(&root, &mem).await?;
    if session.net_occurrences(true) <= minted {
        return Err(format!(
            "the net meter is blind: {minted} minted occurrence(s) of the write-back net before the probe file and {} after it",
            session.net_occurrences(true)
        ));
    }
    session.stop().await;
    Ok(rest)
}

/// Takes the document rows of the contested slugs out of the store and writes
/// the second files.
async fn contest(vault: &[Copy], store: &Store, mem: &InMemoryFileSystem) {
    for copy in vault {
        for (doc, refused, text) in &copy.contested {
            store.lose_row(&EntityUri::block(doc));
            mem.write(refused, text.as_bytes()).await.unwrap();
        }
    }
}

fn rest_paused(case: &Case, copies: usize) -> Result<Rest, String> {
    let case = case.clone();
    on_paused_clock(format!("a vault of {copies} cop(ies)"), async move {
        rest_of(&case, copies).await
    })
}

/// The idle property: the red names the kind, both counts and the budget.
fn idle_cost_holds(case: &Case) -> Result<(), String> {
    let one = rest_paused(case, 1)?;
    let many = rest_paused(case, COPIES)?;
    let mut faults = Vec::new();
    if one.calls.of(Kind::Walk) != many.calls.of(Kind::Walk) {
        faults.push(format!(
            "walk: {} walks for {} files, {} for {} files; a walk count must not grow with the vault",
            one.calls.of(Kind::Walk),
            one.files,
            many.calls.of(Kind::Walk),
            many.files
        ));
    }
    let added = many.files - one.files;
    for kind in Kind::ALL.into_iter().filter(|k| *k != Kind::Walk) {
        let budget = added * budget_per_added_file(kind);
        let (n, n4) = (one.calls.of(kind), many.calls.of(kind));
        if n4 > n + budget {
            faults.push(format!(
                "{}: {n} for {} files, {n4} for {} files in a window of {WINDOW:?}; budget for the {added} added files {budget}",
                kind.name(),
                one.files,
                many.files
            ));
        }
    }
    for rest in [&one, &many] {
        if rest.net_occurrences > 0 {
            faults.push(format!(
                "net occurrences: {} new occurrence(s) of the write-back net in the window for {} files; budget 0",
                rest.net_occurrences, rest.files
            ));
        }
        if rest.store_calls > 0 {
            faults.push(format!(
                "store calls: {} call(s) on the store doubles in the window for {} files; budget 0",
                rest.store_calls, rest.files
            ));
        }
        if !rest.over_on_one_path.is_empty() {
            let over: Vec<String> = rest
                .over_on_one_path
                .iter()
                .map(|(kind, path, n)| format!("{} {} {n}", kind.name(), path.display()))
                .collect();
            faults.push(format!(
                "one path: over the limit of one path in the window for {} files (stat {}, read 0, write 0): {}",
                rest.files,
                budget_per_added_file(Kind::Stat),
                over.join(", ")
            ));
        }
    }
    match faults.is_empty() {
        true => Ok(()),
        false => Err(format!(
            "COUNTER idle cost of {case:?}:\n  {}\n  calls for {} files: {}\n  calls for {} files: {}",
            faults.join("\n  "),
            one.files,
            one.calls,
            many.files,
            many.calls
        )),
    }
}

/// The (class, restart) pairs a run must draw. A contested block id is not
/// drawn with a restart: block claims live in memory only, and a boot that
/// skips an unchanged file does not fill them, so no claim refuses the second
/// file.
fn required_pairs() -> Vec<(Class, bool)> {
    Class::ALL
        .iter()
        .flat_map(|c| [(*c, false), (*c, true)])
        .filter(|pair| *pair != (Class::ClaimedBlockSlug, true))
        .collect()
}

/// Random vaults that hold `class`, with `restart`, among other classes.
fn case_strategy((class, restart): (Class, bool)) -> impl Strategy<Value = Case> {
    (
        0..=2usize,
        any::<bool>(),
        1..=2usize,
        proptest::sample::subsequence(Class::ALL.to_vec(), 0..=Class::ALL.len()),
        prop_oneof![
            Just(Change::None),
            Just(Change::Edit),
            Just(Change::NewFile),
            Just(Change::Delete),
            Just(Change::Rename),
        ],
    )
        .prop_map(
            move |(depth, folder_pages, files_per_folder, mut classes, change)| {
                classes.retain(|c| *c != class && !(restart && *c == Class::ClaimedBlockSlug));
                classes.insert(0, class);
                Case {
                    depth,
                    folder_pages,
                    files_per_folder,
                    classes,
                    change,
                    restart,
                }
            },
        )
}

fn alone(class: Class) -> Case {
    Case {
        depth: 0,
        folder_pages: false,
        files_per_folder: 1,
        classes: vec![class],
        change: Change::None,
        restart: false,
    }
}

/// One fixed vault whose files are known: each walk returns each file once.
#[test]
fn the_counts_of_one_fixed_vault_are_those_of_its_files() {
    let case = Case {
        depth: 1,
        folder_pages: false,
        files_per_folder: 1,
        classes: vec![Class::Healthy],
        change: Change::None,
        restart: false,
    };
    let rest = rest_paused(&case, 1).expect("the fixed vault comes to rest");
    eprintln!(
        "fixed vault: {} files: before the window {}; in the window {}",
        rest.files, rest.before, rest.calls
    );
    assert_eq!(
        rest.files, 5,
        "the fixed vault holds f0 in two folders, one healthy file and the two folder pages Holon writes"
    );
    assert!(
        rest.before.of(Kind::Read) >= 3 && rest.before.of(Kind::Walk) >= 1,
        "the boot walks the vault and reads its three files through the counted port: {}",
        rest.before
    );
    let walks = rest.calls.of(Kind::Walk);
    assert_eq!(
        rest.calls.of(Kind::WalkedEntries),
        walks * rest.files,
        "each walk returns each file once"
    );
}

/// Fails with each section that has lines. A line of a stopped loop goes
/// under a header of its own: it is no fault of a living loop.
fn assert_no_lines(sections: Vec<(&str, Vec<String>)>) {
    let (mut text, mut stopped) = (Vec::new(), Vec::new());
    for (header, lines) in sections {
        let (dead, lines): (Vec<String>, Vec<String>) =
            lines.into_iter().partition(|l| l.contains(STOPPED));
        stopped.extend(dead);
        if !lines.is_empty() {
            text.push(format!("{header}:\n{}", lines.join("\n")));
        }
    }
    if !stopped.is_empty() {
        text.push(format!("FILE SYNC HAS STOPPED:\n{}", stopped.join("\n")));
    }
    assert!(text.is_empty(), "{}", text.join("\n"));
}

/// The red of each class alone, so one class does not hide another.
#[test]
fn each_class_alone_costs_nothing_at_rest() {
    let faults: Vec<String> = Class::ALL
        .into_iter()
        .filter_map(|class| {
            idle_cost_holds(&alone(class))
                .err()
                .map(|e| format!("{class:?}: {e}"))
        })
        .collect();
    assert_no_lines(vec![("IDLE COST", faults)]);
}

#[test]
fn an_idle_vault_costs_no_file_calls() {
    type Draws = std::collections::BTreeMap<(Class, bool), usize>;
    let count = |draws: &mut Draws, case: &Case| {
        for class in &case.classes {
            *draws.entry((*class, case.restart)).or_default() += 1;
        }
    };
    let mut fixed = Draws::new();
    let beside_a_refused_parse = Case {
        classes: vec![Class::RefusedByParser, Class::UnrecordedHome],
        ..alone(Class::UnrecordedHome)
    };
    let pairs_alone = required_pairs().into_iter().map(|(class, restart)| Case {
        restart,
        ..alone(class)
    });
    for case in pairs_alone.chain([beside_a_refused_parse]) {
        count(&mut fixed, &case);
        if let Err(e) = idle_cost_holds(&case) {
            panic!("fixed case: {e}");
        }
    }
    let random = Mutex::new(Draws::new());
    let changes = Mutex::new(std::collections::BTreeMap::<Change, usize>::new());
    let mut result = Ok(());
    for pair in required_pairs() {
        let mut runner = TestRunner::new(ProptestConfig {
            cases: 1,
            max_shrink_iters: 16,
            failure_persistence: None,
            ..ProptestConfig::default()
        });
        result = runner.run(&case_strategy(pair), |case| {
            count(&mut random.lock().unwrap(), &case);
            *changes.lock().unwrap().entry(case.change).or_default() += 1;
            idle_cost_holds(&case).map_err(TestCaseError::fail)
        });
        if result.is_err() {
            break;
        }
    }
    let (random, changes) = (random.into_inner().unwrap(), changes.into_inner().unwrap());
    eprintln!("drawn (class, restart): fixed {fixed:?}; random {random:?}; changes {changes:?}");
    if let Err(e) = result {
        panic!("{e}");
    }
    let never: Vec<(Class, bool)> = required_pairs()
        .into_iter()
        .filter(|pair| !random.contains_key(pair))
        .collect();
    assert!(
        never.is_empty(),
        "(class, restart) never drawn at random: {never:?}"
    );
}

/// The net and the loop read one clock: a write the disk refused is tried
/// again at the next drive after the paused clock passed its backoff, with no
/// real time. The drive is the 5 s tick of the loop.
#[test]
fn a_paused_clock_moves_a_retry_of_the_net() {
    // The clock has one origin per process: set it before this paused runtime.
    holon_api::Clock::now(&holon_api::SystemClock);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    rt.block_on(async {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let mem = Arc::new(InMemoryFileSystem::new());
        mem.mkdir_all(&root);
        let file = root.join("plain.org");
        mem.write(&file, b"* A headline without an id\n")
            .await
            .unwrap();
        mem.arm_write_failure(&file);
        let fs = Arc::new(CountingFs::new(mem.clone()));
        let session = boot(&root, &fs, &mem, &Store::default()).await;
        let net = session.idle.writeback_net();
        let (net_then, loop_then) = (net.now(), tokio::time::Instant::now());
        let unwritten = mem.read_to_string(&file).await.unwrap();
        mem.clear_write_faults(&file);
        tokio::time::sleep(Duration::from_secs(6)).await;
        let written = mem.read_to_string(&file).await.unwrap();
        assert_eq!(
            net.now() - net_then,
            loop_then.elapsed(),
            "the net clock moves with the paused clock of the loop"
        );
        assert!(
            written.contains(":ID:") && written != unwritten,
            "the refused write was not tried again within 6 s of the paused clock: {written:?}"
        );
        session.lives(&root, &mem).await.unwrap();
        session.stop().await;
    });
}

const JOB_BOUND: Duration = Duration::from_secs(150);
const LOST_CHANGE_BOUND: Duration = Duration::from_secs(310);
/// The slow scan sees the lost deletion, then the claim lifts.
const LOST_CLAIMANT_BOUND: Duration = Duration::from_secs(460);
const POLL_PERIOD: Duration = Duration::from_secs(5);
/// A read fault that ends within the three tries of the net.
const SHORT_FAULT: Duration = Duration::from_secs(4);
/// A restart before the cause ends boots over a job that waits.
const RESTART_AT: Duration = Duration::from_secs(300);
const NO_ID: &str = "* A headline without an id\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Claim {
    Document,
    BlockSlug,
    NamedPage,
    UnrecordedHome,
}

/// Why the file of `Job::LostEditOfWaiting` waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Waiting {
    /// A good `#+ID:` and another fault in its text, so its claim is known.
    RefusedByParser,
    /// The file had a page and was emptied.
    Emptied,
    ClaimedDocument,
}

/// How the `#+ID:` that does not parse ends, with its event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum ParseEnd {
    TakenIn,
    StillRefused,
    IdRemoved,
    Deleted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Job {
    LostEdit,
    LostDeletion,
    LostNewFile,
    RefusedWrite,
    StalledNotice,
    OwedMove,
    RefusedFile(Claim),
    LostClaimantDeletion,
    UnsettledIdentity,
    HashOfHolonWrite,
    HashOfRename,
    DiskReadRetry,
    UndoneDeletionsSave,
    /// A file that waits in its class, edited with its event lost.
    LostEditOfWaiting(Waiting),
    /// A file that takes its page by its name, beside a file whose `#+ID:`
    /// does not parse.
    UnsettledByParse(ParseEnd),
    /// Not in `ALL`: a read fault that outlasts the tries of the net.
    LongDiskReadFault,
}

impl Job {
    const ALL: [Job; 23] = [
        Job::LostEdit,
        Job::LostDeletion,
        Job::LostNewFile,
        Job::RefusedWrite,
        Job::StalledNotice,
        Job::OwedMove,
        Job::RefusedFile(Claim::Document),
        Job::RefusedFile(Claim::BlockSlug),
        Job::RefusedFile(Claim::NamedPage),
        Job::RefusedFile(Claim::UnrecordedHome),
        Job::LostClaimantDeletion,
        Job::UnsettledIdentity,
        Job::HashOfHolonWrite,
        Job::HashOfRename,
        Job::DiskReadRetry,
        Job::UndoneDeletionsSave,
        Job::LostEditOfWaiting(Waiting::RefusedByParser),
        Job::LostEditOfWaiting(Waiting::Emptied),
        Job::LostEditOfWaiting(Waiting::ClaimedDocument),
        Job::UnsettledByParse(ParseEnd::TakenIn),
        Job::UnsettledByParse(ParseEnd::StillRefused),
        Job::UnsettledByParse(ParseEnd::IdRemoved),
        Job::UnsettledByParse(ParseEnd::Deleted),
    ];

    fn bound(self) -> Duration {
        match self {
            Job::LostEdit | Job::LostDeletion | Job::LostNewFile | Job::LostEditOfWaiting(_) => {
                LOST_CHANGE_BOUND
            }
            Job::LostClaimantDeletion => LOST_CLAIMANT_BOUND,
            _ => JOB_BOUND,
        }
    }

    fn cause(self) -> &'static str {
        match self {
            Job::LostEdit => "an edit whose event was lost",
            Job::LostDeletion => "a deletion whose event was lost",
            Job::LostNewFile => "a new file whose event was lost",
            Job::RefusedWrite | Job::StalledNotice => "a write-back the disk refused",
            Job::OwedMove => "a page move the disk refused",
            Job::RefusedFile(_) => "a claimant that went away",
            Job::LostClaimantDeletion => "a claimant deleted with its event lost",
            Job::UnsettledIdentity => "a claimant whose stat failed",
            Job::HashOfHolonWrite => "a file Holon wrote",
            Job::HashOfRename => "a renamed file",
            Job::DiskReadRetry | Job::LongDiskReadFault => "a disk read that failed",
            Job::UndoneDeletionsSave => "a save of the undone deletions that failed",
            Job::LostEditOfWaiting(_) => "an edit of a waiting file whose event was lost",
            Job::UnsettledByParse(_) => "a file whose `#+ID:` does not parse",
        }
    }

    /// Whether the waiting file has no `#+ID:` that names its page.
    fn takes_its_page_by_name(self, restart: bool) -> bool {
        match self {
            Job::RefusedFile(Claim::NamedPage | Claim::UnrecordedHome) => true,
            Job::RefusedWrite | Job::StalledNotice => restart,
            _ => false,
        }
    }

    /// After a restart none of these waits. A block claim lives in memory
    /// only; the start tries the move once, and a refused try is not owed; a
    /// boot takes in the file whose claimant's stat fails. The hash of
    /// Holon's write is due before the restart. #1900: when the question of an
    /// empty file is open at the stop and its page has text in Holon, the
    /// start writes this text into the file.
    fn waits_after_a_restart(self) -> bool {
        !matches!(
            self,
            Job::RefusedFile(Claim::BlockSlug)
                | Job::OwedMove
                | Job::UnsettledIdentity
                | Job::HashOfHolonWrite
                | Job::LostEditOfWaiting(Waiting::Emptied)
        )
    }
}

#[derive(Debug, Clone)]
struct JobCase {
    vault: Case,
    jobs: Vec<Job>,
    /// The folder of the waiting files.
    place: usize,
    restart: bool,
    /// The hash of Holon's write is due `JOB_BOUND` after the boot, and not
    /// after the end of the causes of the other jobs.
    hash_from_boot: bool,
}

/// The files of the `n`th job of a vault.
struct JobFiles {
    id: String,
    a: PathBuf,
    b: PathBuf,
    /// The file that waits, once its refusal is known.
    waiting: Option<PathBuf>,
    /// The file Holon wrote had a row without a hash when it appeared.
    premise: bool,
    /// Whether the row of the file Holon wrote had a hash `JOB_BOUND` after
    /// the boot, when the case counts its bound from the boot.
    stamped_in_bound: Option<bool>,
    /// When the fault of the job began, and the counts of `calls_of_a_try`
    /// then.
    fault: Option<(tokio::time::Instant, Vec<u64>)>,
}

impl JobFiles {
    fn of(n: usize, folder: &Path) -> Self {
        Self {
            id: format!("j{n}"),
            a: folder.join(format!("j{n}a.org")),
            b: folder.join(format!("j{n}b.org")),
            waiting: None,
            premise: false,
            stamped_in_bound: None,
            fault: None,
        }
    }

    fn edited(&self) -> String {
        format!(
            "{}* An edit\n:PROPERTIES:\n:ID: {}-edit\n:END:\n",
            page(&self.id, &format!("{}-h", self.id)),
            self.id
        )
    }

    /// The file of a page at the root, named by its title.
    fn titled(&self, root: &Path, title: &str) -> PathBuf {
        root.join(format!("{title}.org"))
    }

    fn moved_title(&self) -> String {
        format!("{}-moved", self.id)
    }

    fn holder(&self) -> PathBuf {
        self.a.with_file_name(format!("{}  n.org", self.id))
    }

    fn named(&self) -> PathBuf {
        self.a.with_file_name(format!("{} n.org", self.id))
    }

    fn unrecorded(&self, root: &Path, ext: &str) -> PathBuf {
        root.join(format!("{}-u.{ext}", self.id))
    }

    fn with_copy(&self, page_of: &str) -> String {
        format!(
            "{}** Child\n:PROPERTIES:\n:ID: {}-y\n:END:\n",
            self.without_child(page_of),
            self.id
        )
    }

    fn without_child(&self, page_of: &str) -> String {
        format!(
            "#+ID: {}-{page_of}\n* Kept\n:PROPERTIES:\n:ID: {}-x\n:END:\n",
            self.id, self.id
        )
    }

    /// A page whose `#+ID:` does not parse.
    fn unparsed(&self) -> String {
        page(&format!("block:{}", self.id), &self.id)
    }

    /// A page with a good `#+ID:` that the parser refuses: its priority
    /// cookie and drawer key disagree.
    fn refused_by_parser(&self) -> String {
        format!(
            "#+ID: {}\n* [#A] A headline\n:PROPERTIES:\n:ID: {}-h\n:priority: B\n:END:\n",
            self.id, self.id
        )
    }

    /// The headline of a waiting file whose blocks have no id.
    fn headline(&self, of: &str) -> String {
        format!("{of} {}", self.id)
    }
}

/// The calls of one try while the fault of `job` stands. The call made most
/// often counts the tries.
fn calls_of_a_try(job: Job, f: &JobFiles, root: &Path) -> Vec<(Kind, PathBuf)> {
    match job {
        Job::RefusedWrite | Job::StalledNotice => vec![(Kind::Write, f.a.clone())],
        // A try reads the waiting file again, or only asks for its claimant.
        Job::UnsettledIdentity => vec![(Kind::Read, f.b.clone()), (Kind::Stat, f.a.clone())],
        Job::OwedMove => vec![(Kind::Write, f.titled(root, &f.moved_title()))],
        Job::DiskReadRetry | Job::LongDiskReadFault => vec![(Kind::Read, f.a.clone())],
        // A save creates `.loro` before it writes the file in it.
        Job::UndoneDeletionsSave => vec![(Kind::Write, root.join(".loro"))],
        _ => vec![],
    }
}

struct Run {
    planted: Planted,
    fs: Arc<CountingFs>,
    session: Session,
}

impl Run {
    /// Stops the loop, then boots a new one over the same files and store:
    /// two loops never run at once.
    async fn restart(&mut self) -> Result<(), String> {
        self.session
            .lives(&self.planted.root, &self.planted.mem)
            .await?;
        self.session
            .shutdown
            .shutdown(Duration::from_secs(30))
            .await
            .unwrap_or_else(|e| panic!("the session did not stop: {e:?}"));
        let next = boot(
            &self.planted.root,
            &self.fs,
            &self.planted.mem,
            &self.planted.store,
        )
        .await;
        drop(std::mem::replace(&mut self.session, next));
        Ok(())
    }

    fn has_block(&self, id: &str) -> bool {
        self.planted
            .store
            .ordering
            .store
            .lock()
            .unwrap()
            .contains_key(&EntityUri::block(id))
    }

    fn row(&self, path: &Path) -> Option<holon_filesystem::FileProjection> {
        self.planted
            .store
            .rows
            .lock()
            .unwrap()
            .iter()
            .find(|(file, _)| is_row_of(file, path))
            .map(|(_, row)| row.clone())
    }

    fn has_document(&self, path: &Path) -> bool {
        self.row(path).is_some_and(|row| row.document_id.is_some())
    }

    fn has_hash(&self, path: &Path) -> bool {
        self.row(path)
            .is_some_and(|row| row.document_id.is_some() && !row.content_hash.is_empty())
    }

    /// The last disclosure that refuses `path` with `reason`.
    fn refused(&self, path: &Path, reason: &str) -> bool {
        let refused = format!("refused {}: ", path.display());
        self.session
            .disclosures
            .calls()
            .iter()
            .any(|call| call.starts_with(&refused) && call.contains(reason))
    }

    /// How often each of `calls_of_a_try` was made.
    fn calls_of_tries(&self, job: Job, f: &JobFiles) -> Vec<u64> {
        calls_of_a_try(job, f, &self.planted.root)
            .into_iter()
            .map(|(kind, path)| self.fs.calls_on(kind, &path))
            .collect()
    }

    /// The tries of `job` since its fault, and the time since its fault.
    fn since_fault(&self, job: Job, f: &JobFiles) -> (u64, Duration) {
        let (from, before) = f
            .fault
            .as_ref()
            .unwrap_or_else(|| panic!("{job:?}: the fault has not begun"));
        let tries = self
            .calls_of_tries(job, f)
            .iter()
            .zip(before)
            .map(|(now, before)| now - before)
            .max()
            .unwrap_or_else(|| panic!("{job:?} has no failing call"));
        (tries, from.elapsed())
    }

    fn undone_record(&self) -> PathBuf {
        self.planted
            .root
            .join(".loro")
            .join(holon_filesystem::undone_deletions_file::FILE_NAME)
    }

    async fn text(&self, path: &Path) -> Option<String> {
        match self.planted.mem.read_to_string(path).await {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => panic!("read {}: {e}", path.display()),
        }
    }
}

/// Files that exist before the first boot.
async fn before_boot(job: Job, f: &JobFiles, p: &Planted) {
    let write = |path: PathBuf, text: String| async move {
        p.mem.write(&path, text.as_bytes()).await.unwrap()
    };
    match job {
        Job::LostEdit
        | Job::LostDeletion
        | Job::HashOfRename
        | Job::DiskReadRetry
        | Job::LongDiskReadFault
        | Job::LostEditOfWaiting(Waiting::Emptied) => {
            write(f.a.clone(), page(&f.id, &format!("{}-h", f.id))).await
        }
        Job::LostEditOfWaiting(Waiting::RefusedByParser) => {
            write(f.a.clone(), f.refused_by_parser()).await
        }
        Job::LostNewFile => {}
        Job::HashOfHolonWrite => p.store.put_page(&f.id),
        Job::OwedMove => {
            write(
                f.titled(&p.root, &f.id),
                page(&f.id, &format!("{}-h", f.id)),
            )
            .await
        }
        Job::RefusedWrite | Job::StalledNotice => {
            write(f.a.clone(), NO_ID.to_string()).await;
            p.mem.arm_write_failure(&f.a);
        }
        Job::RefusedFile(Claim::Document)
        | Job::LostClaimantDeletion
        | Job::LostEditOfWaiting(Waiting::ClaimedDocument) => {
            write(f.a.clone(), page(&f.id, &format!("{}-ha", f.id))).await;
            write(f.b.clone(), page(&f.id, &format!("{}-hb", f.id))).await;
        }
        Job::RefusedFile(Claim::BlockSlug) => {
            write(
                f.a.clone(),
                page(&format!("{}-a", f.id), &format!("{}-slug", f.id)),
            )
            .await
        }
        Job::RefusedFile(Claim::NamedPage) => {
            write(f.holder(), page(&f.id, &format!("{}-h", f.id))).await;
            write(f.named(), format!("* {}\n", f.headline("Named"))).await;
        }
        Job::RefusedFile(Claim::UnrecordedHome) => {
            write(
                f.unrecorded(&p.root, "org"),
                format!("* {}\n", f.headline("Unrecorded")),
            )
            .await;
            write(f.unrecorded(&p.root, RECIPE), "a recipe".to_string()).await;
            p.store.put_page(&format!("{}-u", f.id));
            p.store.forgets_homes.store(true, Ordering::SeqCst);
        }
        Job::UnsettledIdentity => write(f.a.clone(), page(&f.id, &format!("{}-ha", f.id))).await,
        Job::UndoneDeletionsSave => write(f.a.clone(), f.with_copy("a")).await,
        // The files of an unrecorded home without the recipe: once the
        // `#+ID:` ends, no rival is left.
        Job::UnsettledByParse(_) => {
            write(f.a.clone(), f.unparsed()).await;
            write(
                f.unrecorded(&p.root, "org"),
                format!("* {}\n", f.headline("Unrecorded")),
            )
            .await;
            p.store.put_page(&format!("{}-u", f.id));
            p.store.forgets_homes.store(true, Ordering::SeqCst);
        }
    }
}

/// The causes that need a running loop.
async fn start(job: Job, f: &JobFiles, run: &Run) {
    let mem = &run.planted.mem;
    match job {
        Job::RefusedFile(Claim::BlockSlug) => {
            run.planted
                .store
                .lose_row(&EntityUri::block(&format!("{}-a", f.id)));
            let b = page(&format!("{}-b", f.id), &format!("{}-slug", f.id));
            mem.write(&f.b, b.as_bytes()).await.unwrap();
        }
        Job::UnsettledIdentity => {
            run.fs.fail(Kind::Stat, &f.a);
            mem.lose_next_change(&f.a);
            mem.remove(&f.a).await.unwrap();
            let b = page(&f.id, &format!("{}-hb", f.id));
            mem.write(&f.b, b.as_bytes()).await.unwrap();
        }
        Job::OwedMove => {
            let old = f.titled(&run.planted.root, &f.id);
            let held = page(&format!("block:{}", f.id), &format!("{}-h", f.id));
            mem.write(&old, held.as_bytes()).await.unwrap();
            // The hold is in place before the page gets its new title.
            tokio::time::sleep(Duration::from_secs(1)).await;
            run.planted.store.retitle(&f.id, &f.moved_title());
            // `arm_write_failure` needs a file that exists; the new name has
            // none.
            run.fs
                .fail(Kind::Write, &f.titled(&run.planted.root, &f.moved_title()));
            let repaired = page(&f.id, &format!("{}-h", f.id));
            mem.write(&old, repaired.as_bytes()).await.unwrap();
        }
        Job::LostEditOfWaiting(Waiting::Emptied) => mem.write(&f.a, b"").await.unwrap(),
        Job::LongDiskReadFault => {
            run.fs.fail(Kind::Read, &f.a);
            mem.write(&f.a, f.edited().as_bytes()).await.unwrap();
        }
        Job::UndoneDeletionsSave => {
            mem.write(&f.b, f.with_copy("b").as_bytes()).await.unwrap();
            // The copy is ingested before its block leaves its own file.
            tokio::time::sleep(Duration::from_secs(1)).await;
            run.fs.fail(Kind::Write, &run.planted.root.join(".loro"));
            mem.write(&f.a, f.without_child("a").as_bytes())
                .await
                .unwrap();
        }
        _ => {}
    }
}

/// The block that only the waiting file of `job` brings, once Holon takes the
/// file in.
fn own_block(job: Job, f: &JobFiles, waiting: &Path) -> Own {
    match job {
        Job::RefusedFile(Claim::Document)
        | Job::LostClaimantDeletion
        | Job::UnsettledIdentity
        | Job::LostEditOfWaiting(Waiting::ClaimedDocument) => {
            let side = if waiting == f.a { "a" } else { "b" };
            Own::Id(format!("{}-h{side}", f.id))
        }
        Job::RefusedFile(Claim::BlockSlug) => Own::Id(format!("{}-b", f.id)),
        Job::RefusedFile(Claim::NamedPage) => Own::Content(f.headline("Named")),
        Job::RefusedFile(Claim::UnrecordedHome) | Job::UnsettledByParse(_) => {
            Own::Content(f.headline("Unrecorded"))
        }
        Job::LostEditOfWaiting(Waiting::RefusedByParser) => Own::Id(format!("{}-h", f.id)),
        _ => panic!("{job:?} has no waiting file"),
    }
}

enum Own {
    Id(String),
    Content(String),
}

impl Run {
    fn holds(&self, own: &Own) -> bool {
        match own {
            Own::Id(id) => self.has_block(id),
            Own::Content(text) => self
                .planted
                .store
                .ordering
                .store
                .lock()
                .unwrap()
                .values()
                .any(|b| b.content == *text),
        }
    }

    fn row_of_page(&self, id: &str) -> Option<holon_filesystem::FileProjection> {
        let doc = EntityUri::block(id);
        self.planted
            .store
            .rows
            .lock()
            .unwrap()
            .values()
            .find(|row| row.document_id.as_ref() == Some(&doc))
            .cloned()
    }
}

/// Why the job does not wait at the end of its cause, if it does not: a job
/// that is done before its cause ends proves nothing.
async fn in_place(job: Job, f: &mut JobFiles, run: &Run, vault: &Case) -> Result<(), String> {
    let waits_refused = |f: &mut JobFiles, paths: &[PathBuf], reason: &str| {
        f.waiting = paths
            .iter()
            .find(|path| run.refused(path, reason) && !run.holds(&own_block(job, f, path)))
            .cloned();
        f.waiting.is_some()
    };
    let waits = match job {
        Job::LostEdit | Job::HashOfRename => run.has_document(&f.a),
        Job::LostDeletion => run.has_block(&f.id),
        Job::LostNewFile => true,
        Job::HashOfHolonWrite => f.premise,
        Job::RefusedWrite => {
            !run.text(&f.a).await.unwrap().contains(":ID:")
                && run.fs.calls_on(Kind::Write, &f.a) > 0
        }
        Job::StalledNotice => run
            .session
            .disclosures
            .calls()
            .iter()
            .any(|c| c.starts_with(&format!("stalled {}:", f.a.display()))),
        Job::OwedMove => {
            let moved = f.titled(&run.planted.root, &f.moved_title());
            run.fs.calls_on(Kind::Write, &moved) > 0
                && run.text(&moved).await.is_none()
                && run
                    .text(&f.titled(&run.planted.root, &f.id))
                    .await
                    .is_some()
        }
        Job::RefusedFile(Claim::Document) | Job::LostClaimantDeletion => {
            let both = [f.a.clone(), f.b.clone()];
            waits_refused(f, &both, Class::ClaimedDocument.reason(&vault.classes))
        }
        Job::RefusedFile(Claim::BlockSlug) => {
            let b = [f.b.clone()];
            waits_refused(f, &b, Class::ClaimedBlockSlug.reason(&vault.classes))
        }
        Job::RefusedFile(Claim::NamedPage) => {
            let named = [f.named()];
            waits_refused(f, &named, Class::NamedPage.reason(&vault.classes))
        }
        Job::RefusedFile(Claim::UnrecordedHome) => {
            let org = [f.unrecorded(&run.planted.root, "org")];
            waits_refused(f, &org, Class::UnrecordedHome.reason(&vault.classes))
        }
        Job::UnsettledIdentity => {
            let b = [f.b.clone()];
            waits_refused(f, &b, "UNSETTLED DOCUMENT IDENTITY")
        }
        Job::UnsettledByParse(_) => {
            let org = [f.unrecorded(&run.planted.root, "org")];
            waits_refused(f, &org, "UNSETTLED DOCUMENT IDENTITY")
        }
        Job::LostEditOfWaiting(Waiting::Emptied) => {
            f.waiting = Some(f.a.clone());
            let text = run.text(&f.a).await;
            let page = run.has_block(&f.id);
            let headline = run.has_block(&format!("{}-h", f.id));
            let notice = run
                .session
                .disclosures
                .calls()
                .contains(&format!("emptied {}", f.a.display()));
            if !(notice && text.as_deref() == Some("") && page && headline) {
                return Err(format!(
                    "{job:?}: the cause ({}) is not in place at the end of the cause: {} on disk {text:?}; the store has the page {}: {page}, its headline {}-h: {headline}; disclosures: {:?}",
                    job.cause(),
                    f.a.display(),
                    f.id,
                    f.id,
                    run.session.disclosures.calls()
                ));
            }
            true
        }
        Job::LostEditOfWaiting(Waiting::RefusedByParser) => {
            let a = [f.a.clone()];
            waits_refused(f, &a, Class::RefusedByParser.reason(&vault.classes))
        }
        Job::LostEditOfWaiting(Waiting::ClaimedDocument) => {
            let both = [f.a.clone(), f.b.clone()];
            waits_refused(f, &both, Class::ClaimedDocument.reason(&vault.classes))
        }
        Job::DiskReadRetry | Job::LongDiskReadFault => {
            !run.has_block(&format!("{}-edit", f.id)) && run.since_fault(job, f).0 > 0
        }
        Job::UndoneDeletionsSave => {
            run.has_document(&f.b)
                && run.since_fault(job, f).0 > 0
                && !run
                    .text(&run.undone_record())
                    .await
                    .is_some_and(|t| t.contains(&format!("{}-y", f.id)))
        }
    };
    match waits {
        true => Ok(()),
        false => Err(format!(
            "{job:?}: the cause ({}) is not in place at the end of the cause; disclosures: {:?}",
            job.cause(),
            run.session.disclosures.calls()
        )),
    }
}

/// Ends the cause. No other file or store event of the test follows it.
async fn end(job: Job, f: &JobFiles, run: &Run) {
    let mem = &run.planted.mem;
    let claimant = |f: &JobFiles| {
        let waiting = f.waiting.as_ref().expect("the refusal is known");
        [&f.a, &f.b]
            .into_iter()
            .find(|p| *p != waiting)
            .unwrap()
            .clone()
    };
    match job {
        Job::LostEdit => {
            mem.lose_next_change(&f.a);
            mem.write(&f.a, f.edited().as_bytes()).await.unwrap();
        }
        Job::LostDeletion => {
            mem.lose_next_change(&f.a);
            mem.remove(&f.a).await.unwrap();
        }
        Job::LostNewFile => {
            mem.lose_next_change(&f.a);
            let text = page(&f.id, &format!("{}-h", f.id));
            mem.write(&f.a, text.as_bytes()).await.unwrap();
        }
        Job::RefusedWrite | Job::StalledNotice => mem.clear_write_faults(&f.a),
        Job::OwedMove => run
            .fs
            .heal(Kind::Write, &f.titled(&run.planted.root, &f.moved_title())),
        Job::RefusedFile(Claim::Document) => mem.remove(&claimant(f)).await.unwrap(),
        Job::RefusedFile(Claim::BlockSlug) => {
            let freed = page(&format!("{}-a", f.id), &format!("{}-a-h", f.id));
            mem.write(&f.a, freed.as_bytes()).await.unwrap();
        }
        Job::RefusedFile(Claim::NamedPage) => mem.remove(&f.holder()).await.unwrap(),
        Job::RefusedFile(Claim::UnrecordedHome) => mem
            .remove(&f.unrecorded(&run.planted.root, RECIPE))
            .await
            .unwrap(),
        Job::LostClaimantDeletion => {
            let claimant = claimant(f);
            mem.lose_next_change(&claimant);
            mem.remove(&claimant).await.unwrap();
        }
        Job::UnsettledIdentity => run.fs.heal(Kind::Stat, &f.a),
        Job::HashOfHolonWrite => {}
        Job::HashOfRename => mem.rename(&f.a, &f.b).await.unwrap(),
        Job::DiskReadRetry | Job::LongDiskReadFault => run.fs.heal(Kind::Read, &f.a),
        Job::UndoneDeletionsSave => run.fs.heal(Kind::Write, &run.planted.root.join(".loro")),
        Job::LostEditOfWaiting(waiting) => {
            // The claimed file takes an id of its own; the claimant keeps its.
            let id = match waiting {
                Waiting::ClaimedDocument => format!("{}-own", f.id),
                Waiting::RefusedByParser | Waiting::Emptied => f.id.clone(),
            };
            let waiting = f.waiting.as_ref().expect("the waiting file is known");
            mem.lose_next_change(waiting);
            let text = page(&id, &format!("{}-lost", f.id));
            mem.write(waiting, text.as_bytes()).await.unwrap();
        }
        Job::UnsettledByParse(ParseEnd::TakenIn) => {
            let parsed = page(&f.id, &format!("{}-h", f.id));
            mem.write(&f.a, parsed.as_bytes()).await.unwrap();
        }
        Job::UnsettledByParse(ParseEnd::StillRefused) => {
            mem.write(&f.a, f.refused_by_parser().as_bytes())
                .await
                .unwrap();
        }
        Job::UnsettledByParse(ParseEnd::IdRemoved) => {
            let unparsed = f.unparsed();
            let (id_line, rest) = unparsed.split_once('\n').unwrap();
            assert!(id_line.starts_with("#+ID:"), "{unparsed:?}");
            mem.write(&f.a, rest.as_bytes()).await.unwrap();
        }
        Job::UnsettledByParse(ParseEnd::Deleted) => mem.remove(&f.a).await.unwrap(),
    }
}

/// What is still open, if the job is not done.
async fn open(job: Job, f: &JobFiles, run: &Run) -> Option<String> {
    let waiting = || f.waiting.clone().expect("the refusal is known");
    let (done, what) = match job {
        Job::LostEdit | Job::DiskReadRetry | Job::LongDiskReadFault => (
            run.has_block(&format!("{}-edit", f.id)),
            format!("the store has no block {}-edit", f.id),
        ),
        Job::LostDeletion => (
            !run.has_block(&f.id) && !run.has_block(&format!("{}-h", f.id)),
            format!("the store still has the page {} of the deleted file", f.id),
        ),
        Job::LostNewFile => (
            run.has_block(&f.id),
            format!("the store has no page {}", f.id),
        ),
        Job::RefusedWrite => (
            run.text(&f.a).await.unwrap().contains(":ID:"),
            format!("{} has no `:ID:` of the store", f.a.display()),
        ),
        Job::StalledNotice => {
            let calls = run.session.disclosures.calls();
            let stalled = format!("stalled {}:", f.a.display());
            let resumed = format!("resumed {}", f.a.display());
            let last_stall = calls.iter().rposition(|c| c.starts_with(&stalled));
            let last_resume = calls.iter().rposition(|c| *c == resumed);
            (
                last_resume > last_stall,
                format!(
                    "the notice of the stalled write of {} is still up",
                    f.a.display()
                ),
            )
        }
        Job::OwedMove => {
            let moved = f.titled(&run.planted.root, &f.moved_title());
            let old = f.titled(&run.planted.root, &f.id);
            (
                run.text(&moved).await.is_some() && run.text(&old).await.is_none(),
                format!(
                    "the page {} has no file {} without {}",
                    f.id,
                    moved.display(),
                    old.display()
                ),
            )
        }
        Job::LostEditOfWaiting(_) => (
            run.has_block(&format!("{}-lost", f.id)),
            format!("the store has no block {}-lost", f.id),
        ),
        Job::RefusedFile(_)
        | Job::LostClaimantDeletion
        | Job::UnsettledIdentity
        | Job::UnsettledByParse(_) => (
            run.holds(&own_block(job, f, &waiting())),
            format!(
                "the store holds nothing of {} that waited",
                waiting().display()
            ),
        ),
        Job::HashOfHolonWrite => (
            f.stamped_in_bound.unwrap_or_else(|| {
                run.row_of_page(&f.id)
                    .is_some_and(|row| !row.content_hash.is_empty())
            }),
            match f.stamped_in_bound {
                Some(_) => format!(
                    "the row of the file Holon wrote for the page {} has no hash {JOB_BOUND:?} after the boot",
                    f.id
                ),
                None => format!(
                    "the row of the file Holon wrote for the page {} has no hash",
                    f.id
                ),
            },
        ),
        Job::HashOfRename => (
            run.has_hash(&f.b),
            format!("the row of {} has no hash", f.b.display()),
        ),
        Job::UndoneDeletionsSave => (
            run.text(&run.undone_record())
                .await
                .is_some_and(|t| t.contains(&format!("{}-y", f.id))),
            format!(
                "the state file has no record of the undone deletion of {}-y",
                f.id
            ),
        ),
    };
    (!done).then_some(what)
}

/// What one vault of jobs left.
struct Outcome {
    /// One line per job not done in its bound: the job, its cause, what is
    /// open.
    lost: Vec<String>,
    /// One line per job whose failing call was tried more than once per poll.
    over_tried: Vec<String>,
}

async fn jobs_of(case: JobCase) -> Result<Outcome, String> {
    let planted = plant(&case.vault, 1).await;
    let folders = &planted.vault[0].folders;
    let folder = folders[case.place % folders.len()].clone();
    let mut files: Vec<(Job, JobFiles)> = case
        .jobs
        .iter()
        .enumerate()
        .map(|(n, job)| (*job, JobFiles::of(n, &folder)))
        .collect();
    for (job, f) in &files {
        before_boot(*job, f, &planted).await;
    }
    let fs = Arc::new(CountingFs::new(planted.mem.clone()));
    let cause_from = tokio::time::Instant::now();
    let session = boot(&planted.root, &fs, &planted.mem, &planted.store).await;
    let started = session.started;
    apply_change(case.vault.change, &planted.mem, &planted.vault[0], 0).await;
    contest(&planted.vault, &planted.store, &planted.mem).await;
    let mut run = Run {
        planted,
        fs,
        session,
    };
    for (job, f) in &mut files {
        if *job == Job::HashOfHolonWrite {
            f.premise = run
                .row_of_page(&f.id)
                .is_some_and(|row| row.content_hash.is_empty());
        }
    }
    for (job, f) in &mut files {
        start(*job, f, &run).await;
        f.fault = match job {
            // Armed before the boot, when the counting began.
            Job::RefusedWrite | Job::StalledNotice => Some((cause_from, vec![0])),
            _ if !calls_of_a_try(*job, f, &run.planted.root).is_empty() => {
                Some((tokio::time::Instant::now(), run.calls_of_tries(*job, f)))
            }
            _ => None,
        };
    }
    tokio::time::sleep_until(started + JOB_BOUND).await;
    for (job, f) in &mut files {
        if *job == Job::HashOfHolonWrite && case.hash_from_boot {
            f.stamped_in_bound = Some(
                run.row_of_page(&f.id)
                    .is_some_and(|row| !row.content_hash.is_empty()),
            );
        }
    }
    if case.restart {
        tokio::time::sleep_until(started + RESTART_AT).await;
        run.restart().await?;
    }
    tokio::time::sleep_until(started + WINDOW_START - SHORT_FAULT).await;
    for (job, f) in &mut files {
        if *job == Job::DiskReadRetry {
            f.fault = Some((tokio::time::Instant::now(), run.calls_of_tries(*job, f)));
            run.fs.fail(Kind::Read, &f.a);
            run.planted
                .mem
                .write(&f.a, f.edited().as_bytes())
                .await
                .unwrap();
        }
    }
    tokio::time::sleep_until(started + WINDOW_START).await;
    for (job, f) in &mut files {
        if let Err(e) = in_place(*job, f, &run, &case.vault).await {
            // A dead loop is named as such, not as a cause out of place.
            run.session
                .lives(&run.planted.root, &run.planted.mem)
                .await?;
            return Err(e);
        }
    }
    let ended = tokio::time::Instant::now();
    let mut over_tried = Vec::new();
    // The short read fault ends within the three tries of the net.
    for (job, f) in files.iter().filter(|(job, f)| {
        *job != Job::DiskReadRetry && !calls_of_a_try(*job, f, &run.planted.root).is_empty()
    }) {
        let (tries, since) = run.since_fault(*job, f);
        let allowed = since.as_secs() / POLL_PERIOD.as_secs() + 2;
        if tries > allowed {
            over_tried.push(format!(
                "{job:?}: {tries} tries of the failing call in {since:?} while {}; at most one per {POLL_PERIOD:?} plus 2 = {allowed}",
                job.cause()
            ));
        }
    }
    for (job, f) in &files {
        end(*job, f, &run).await;
    }
    let mut open_at: Vec<Option<String>> = vec![Some(String::new()); files.len()];
    let last = files.iter().map(|(job, _)| job.bound()).max().unwrap();
    loop {
        for (i, (job, f)) in files.iter().enumerate() {
            if open_at[i].is_some() && ended.elapsed() <= job.bound() {
                open_at[i] = open(*job, f, &run).await;
            }
        }
        if open_at.iter().all(Option::is_none) || ended.elapsed() > last {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let mut lost: Vec<String> = files
        .iter()
        .zip(&open_at)
        .filter_map(|((job, f), open)| {
            open.as_ref().map(|open| {
                let waiting = match job {
                    Job::OwedMove => f.titled(&run.planted.root, &f.id),
                    _ => f.waiting.clone().unwrap_or_else(|| f.a.clone()),
                };
                let waiting = waiting.display().to_string();
                let named: Vec<String> = run
                    .session
                    .disclosures
                    .calls()
                    .into_iter()
                    .filter(|c| c.contains(&waiting))
                    .collect();
                format!(
                    "{job:?}: not done {:?} after the end of its cause ({}): {open}; disclosures of {waiting}: {named:?}",
                    job.bound(),
                    job.cause()
                )
            })
        })
        .collect();
    lost.extend(hashes_kept_by_the_next_boot(&files, &open_at, &mut run).await?);
    run.session
        .lives(&run.planted.root, &run.planted.mem)
        .await?;
    run.session.stop().await;
    Ok(Outcome { lost, over_tried })
}

/// A stored hash that is not the hash of the file makes the next boot ingest
/// the file again and store a new one. Each boot reads every file, so the
/// reads cannot tell; the hash can. A clean stop stores only the hashes still
/// owed, so it cannot hide a wrong one.
async fn hashes_kept_by_the_next_boot(
    files: &[(Job, JobFiles)],
    open_at: &[Option<String>],
    run: &mut Run,
) -> Result<Vec<String>, String> {
    let hash = |run: &Run, job: Job, f: &JobFiles| {
        let row = match job {
            Job::HashOfHolonWrite => run.row_of_page(&f.id),
            Job::HashOfRename => run.row(&f.b),
            _ => unreachable!("{job:?} stores no hash"),
        };
        row.expect("the file has a row").content_hash
    };
    let hashed: Vec<(Job, &JobFiles)> = files
        .iter()
        .zip(open_at)
        .filter(|((job, _), open)| {
            open.is_none() && matches!(job, Job::HashOfHolonWrite | Job::HashOfRename)
        })
        .map(|((job, f), _)| (*job, f))
        .collect();
    if hashed.is_empty() {
        return Ok(Vec::new());
    }
    let before: Vec<String> = hashed.iter().map(|(job, f)| hash(run, *job, f)).collect();
    run.restart().await?;
    Ok(hashed
        .iter()
        .zip(before)
        .filter_map(|((job, f), before)| {
            let after = hash(run, *job, f);
            (after != before).then(|| {
                format!(
                    "{job:?}: the next boot replaced the stored hash {before:?} of the file of {} with {after:?}: the stored hash was not the hash of the file",
                    f.id
                )
            })
        })
        .collect())
}

fn jobs_paused(case: &JobCase) -> Result<Outcome, String> {
    on_paused_clock(format!("the jobs of {case:?}"), jobs_of(case.clone()))
}

/// A vault of nothing but `job`: one drive of the net finishes many jobs at
/// once, so beside another job a lost one can look done.
fn job_alone(job: Job, restart: bool) -> JobCase {
    JobCase {
        vault: Case {
            files_per_folder: 0,
            classes: Vec::new(),
            ..alone(Class::Healthy)
        },
        jobs: vec![job],
        place: 0,
        restart,
        hash_from_boot: true,
    }
}

/// Each event of another job drives the net, so the three tries of a short
/// read fault pass before the fault heals. A failed save of the undone
/// deletions fails the ingest of the file that changed, which is then skipped
/// until its content changes again. A file whose `#+ID:` does not parse makes
/// each file wait that takes its page by its name alone.
fn drawn_beside_others(job: Job) -> bool {
    !matches!(
        job,
        Job::DiskReadRetry | Job::UndoneDeletionsSave | Job::UnsettledByParse(_)
    )
}

fn mixed_pairs() -> Vec<(Job, bool)> {
    job_pairs()
        .into_iter()
        .filter(|(job, _)| drawn_beside_others(*job))
        .collect()
}

fn job_pairs() -> Vec<(Job, bool)> {
    Job::ALL
        .into_iter()
        .flat_map(|job| [(job, false), (job, true)])
        .filter(|(job, restart)| !restart || job.waits_after_a_restart())
        .collect()
}

fn job_case_strategy((job, restart): (Job, bool)) -> impl Strategy<Value = JobCase> {
    (
        case_strategy((Class::Healthy, false)),
        proptest::sample::subsequence(Job::ALL.to_vec(), 0..=Job::ALL.len()),
        0..3usize,
    )
        .prop_map(move |(mut vault, mut jobs, place)| {
            jobs.retain(|j| {
                *j != job && drawn_beside_others(*j) && (!restart || j.waits_after_a_restart())
            });
            jobs.insert(0, job);
            vault.restart = false;
            vault.classes.retain(|c| {
                !(restart && *c == Class::ClaimedBlockSlug)
                    // A file whose `#+ID:` does not parse can be the file of any
                    // page, so beside it no file takes a page by its name alone.
                    && !(*c == Class::RefusedByParser
                        && jobs.iter().any(|j| j.takes_its_page_by_name(restart)))
            });
            JobCase {
                vault,
                jobs,
                place,
                restart,
                hash_from_boot: false,
            }
        })
}

/// Each job alone, so one drive does not finish a lost job beside another.
#[test]
fn each_job_alone_is_done_after_its_cause_ends() {
    let (mut lost, mut not_in_place) = (Vec::new(), Vec::new());
    for (job, restart) in job_pairs() {
        match jobs_paused(&job_alone(job, restart)) {
            Ok(outcome) => lost.extend(
                outcome
                    .lost
                    .into_iter()
                    .map(|l| format!("restart {restart}: {l}")),
            ),
            Err(e) => not_in_place.push(format!("restart {restart}: {e}")),
        }
    }
    assert_no_lines(vec![
        ("LOST JOBS", lost),
        ("CAUSE NOT IN PLACE (no job to lose)", not_in_place),
    ]);
}

/// A read that fails past the tries of the net is read again once the fault
/// heals: no event says so, so only a drive can do it.
#[test]
fn a_long_read_fault_is_read_again_after_it_heals() {
    let lost: Vec<String> = [false, true]
        .into_iter()
        .flat_map(
            |restart| match jobs_paused(&job_alone(Job::LongDiskReadFault, restart)) {
                Ok(outcome) => outcome.lost,
                Err(e) => vec![e],
            },
        )
        .collect();
    assert_no_lines(vec![("LOST JOBS", lost)]);
}

/// A file whose save fails holds nothing but its own job.
#[test]
fn a_broken_file_does_not_hold_the_hashes_of_the_others() {
    let case = JobCase {
        jobs: vec![Job::HashOfHolonWrite, Job::UndoneDeletionsSave],
        ..job_alone(Job::HashOfHolonWrite, false)
    };
    let lost = match jobs_paused(&case) {
        Ok(outcome) => outcome.lost,
        Err(e) => vec![e],
    };
    assert_no_lines(vec![("LOST JOBS", lost)]);
}

/// A move that the start tries once and the disk refuses is still owed.
#[test]
fn a_page_move_the_start_could_not_make_is_tried_again() {
    let lost = match jobs_paused(&job_alone(Job::OwedMove, true)) {
        Ok(outcome) => outcome.lost,
        Err(e) => vec![e],
    };
    assert_no_lines(vec![("LOST JOBS", lost)]);
}

/// A call that keeps failing is tried at the rate of the poll, not of a
/// backoff.
#[test]
fn a_failing_call_is_tried_at_most_once_per_poll() {
    let faults: Vec<String> = [
        Job::RefusedWrite,
        Job::StalledNotice,
        Job::UnsettledIdentity,
        Job::OwedMove,
        Job::LongDiskReadFault,
        Job::UndoneDeletionsSave,
    ]
    .into_iter()
    .flat_map(|job| match jobs_paused(&job_alone(job, false)) {
        Ok(outcome) => outcome.over_tried,
        Err(e) => vec![e],
    })
    .collect();
    assert_no_lines(vec![("TRIES", faults)]);
}

#[test]
fn no_job_is_lost_in_a_vault_of_many() {
    let drawn = Mutex::new(std::collections::BTreeMap::<(Job, bool), usize>::new());
    let mut result = Ok(());
    for pair in mixed_pairs() {
        let mut runner = TestRunner::new(ProptestConfig {
            cases: 1,
            max_shrink_iters: 16,
            failure_persistence: None,
            ..ProptestConfig::default()
        });
        result = runner.run(&job_case_strategy(pair), |case| {
            for job in &case.jobs {
                *drawn
                    .lock()
                    .unwrap()
                    .entry((*job, case.restart))
                    .or_default() += 1;
            }
            match jobs_paused(&case) {
                Ok(outcome) if outcome.lost.is_empty() => Ok(()),
                Ok(outcome) => Err(TestCaseError::fail(format!(
                    "LOST JOBS in {case:?}:\n{}",
                    outcome.lost.join("\n")
                ))),
                Err(e) => Err(TestCaseError::fail(e)),
            }
        });
        if result.is_err() {
            break;
        }
    }
    let drawn = drawn.into_inner().unwrap();
    eprintln!("drawn (job, restart): {drawn:?}");
    if let Err(e) = result {
        panic!("{e}");
    }
    let never: Vec<(Job, bool)> = mixed_pairs()
        .into_iter()
        .filter(|pair| !drawn.contains_key(pair))
        .collect();
    assert!(never.is_empty(), "(job, restart) never drawn: {never:?}");
}
