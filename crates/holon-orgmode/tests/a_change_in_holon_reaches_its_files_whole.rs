//! Holon writes no sibling order that nobody made, at no moment of a change,
//! and a line the user deletes on disk stays deleted whatever Holon changes
//! around it.
//!
//! The block store feeds the production write-back: the feed, its supervised
//! `home_by` stream, the forwarder and the file loop are the ones a session
//! runs, on a runtime with several threads.
//!
//! @pbt kind harness
//! @pbt covers writeback-whole-bursts — every file the write-back writes holds
//! sibling orders the store had

use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::Debug;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use fluxdi::Injector;
use fluxdi::Provider;
use fluxdi::Shared;
use holon_api::EntityUri;
use holon_api::StorageEntity;
use holon_api::Value;
use holon_api::block::Block;
use holon_api::lifecycle::SessionShutdown;
use holon_api::live_data::BlockFeed;
use holon_api::live_data::LiveData;
use holon_api::live_data::supervision::MAX_RESTARTS_IN_WINDOW;
use holon_api::streaming::Batch;
use holon_api::streaming::BatchMetadata;
use holon_api::streaming::BatchWithMetadata;
use holon_api::streaming::Change;
use holon_api::streaming::ChangeOrigin;
use holon_core::block_ordering::BlockOrdering;
use holon_core::traits::Result as OrderingResult;
use holon_filesystem::BlockReader;
use holon_filesystem::DocumentManager;
use holon_filesystem::FileChange;
use holon_filesystem::FileChangeKind;
use holon_filesystem::FileChangeSource;
use holon_filesystem::RealFileSystem;
use holon_filesystem::fs_port::FileMeta;
use holon_filesystem::fs_port::FileStamp;
use holon_filesystem::fs_port::FileSystem;
use holon_filesystem::fs_port::ScannedEntries;
use holon_filesystem::fs_port::SlotBefore;
use holon_filesystem::fs_port::SlotText;
use holon_filesystem::fs_port::StampedRead;
use holon_filesystem::fs_port::WriteBack;
use holon_orgmode::OrgModeConfig;
use holon_orgmode::OrgSyncIdleSignal;
use holon_orgmode::di::FileSyncStarted;
use holon_orgmode::di::FileWatcherReadySignal;
use holon_orgmode::di::register_org_file_sync_core;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;
use tokio::sync::broadcast;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::layer::SubscriberExt as _;

use crate::writeback_compare_and_rename::World;

/// One sibling group: its parent and its lines from first to last. A page
/// below another page is a file of its own, so it is no line.
type Group = (EntityUri, Vec<EntityUri>);

/// What happens at one read that the write-back's stream makes from the store.
#[derive(Debug, Clone)]
enum ReadFault {
    Fails,
    /// The user changes something between this read and the one before it.
    Edit(Edit),
}

/// A row of the store with its commit seq.
type Committed = (u64, Change<StorageEntity>);

/// A block store whose every change goes to the feed as one row, as the store
/// of a session does.
#[derive(Clone)]
struct FedStore {
    world: World,
    rows: Arc<Mutex<Vec<Block>>>,
    batches: futures::channel::mpsc::UnboundedSender<BatchWithMetadata<Change<StorageEntity>>>,
    /// The number of rows the store committed: the commit seq of the next.
    commits: Arc<AtomicU64>,
    /// The rows the store committed and the feed has not got yet, with their
    /// commit seq, in commit order.
    unsent: Arc<Mutex<Vec<Committed>>>,
    /// The commit seqs of the rows the feed got.
    delivered: Arc<Mutex<HashSet<u64>>>,
    /// The commit seq of the newest row the feed got of each block.
    fed: Arc<Mutex<HashMap<String, u64>>>,
    /// Rows the feed got after a newer row of the same block.
    behind: Arc<Mutex<Vec<String>>>,
    sent: Arc<AtomicU64>,
    /// Every order each group had.
    had: Arc<Mutex<HashSet<Group>>>,
    /// The reads left before the fault.
    fault: Arc<Mutex<Option<(usize, ReadFault)>>>,
    /// The blocks Holon changed since the last settle, with everything above
    /// them, each with the number of its last change.
    touched: Arc<Mutex<HashMap<EntityUri, u64>>>,
    changes: Arc<AtomicU64>,
    /// The blocks Holon deleted since the last settle.
    gone: Arc<Mutex<HashSet<EntityUri>>>,
    /// The blocks whose rows the feed may not have delivered.
    under_way: Arc<Mutex<HashSet<EntityUri>>>,
    /// Held while one edit reads the store and changes it.
    turn: Arc<Mutex<()>>,
    /// The moves Holon made since the last settle.
    moves: Arc<AtomicUsize>,
    /// The model: the last move Holon made of each block.
    moved: Arc<Mutex<HashMap<EntityUri, Moved>>>,
    /// A block the store loses at the next place, before it places anything.
    lost_at_place: Arc<Mutex<Option<EntityUri>>>,
}

/// One move of Holon: where the block stood, and where Holon put it.
#[derive(Debug, Clone)]
struct Moved {
    from: EntityUri,
    from_page: Option<EntityUri>,
    to: EntityUri,
}

impl Moved {
    fn of(blocks: &[Block], block: &Block, to: &EntityUri) -> Self {
        Self {
            from: block.parent_id.clone(),
            from_page: page_of(blocks, &block.id),
            to: to.clone(),
        }
    }
}

fn groups(blocks: &[Block]) -> impl Iterator<Item = Group> + '_ {
    blocks.iter().map(|parent| {
        let lines = blocks
            .iter()
            .filter(|b| b.parent_id == parent.id && !b.is_page())
            .map(|b| b.id.clone())
            .collect();
        (parent.id.clone(), lines)
    })
}

impl FedStore {
    fn new(
        world: World,
        batches: futures::channel::mpsc::UnboundedSender<BatchWithMetadata<Change<StorageEntity>>>,
    ) -> Self {
        FedStore {
            world,
            rows: Arc::default(),
            batches,
            commits: Arc::default(),
            unsent: Arc::default(),
            delivered: Arc::default(),
            fed: Arc::default(),
            behind: Arc::default(),
            sent: Arc::default(),
            had: Arc::default(),
            fault: Arc::default(),
            touched: Arc::default(),
            changes: Arc::default(),
            gone: Arc::default(),
            under_way: Arc::default(),
            turn: Arc::default(),
            moves: Arc::default(),
            moved: Arc::default(),
            lost_at_place: Arc::default(),
        }
    }

    /// Change the store and queue the row of the block `id` for the feed, in
    /// the order of the store's commits. A block that is in the store neither
    /// before nor after the change gives no row.
    fn change(&self, id: &EntityUri, change: impl FnOnce(&mut Vec<Block>)) {
        let mut blocks = self.world.store.lock().unwrap();
        let held = blocks.iter().any(|b| b.id == *id);
        change(&mut blocks);
        self.had.lock().unwrap().extend(groups(&blocks));
        self.under_way.lock().unwrap().insert(id.clone());
        let row = match blocks.iter().find(|b| b.id == *id) {
            None if !held => return,
            Some(block) => Change::Updated {
                id: id.to_string(),
                data: self.row(block),
                origin: origin(),
            },
            None => Change::Deleted {
                id: id.to_string(),
                origin: origin(),
            },
        };
        let seq = self.commits.fetch_add(1, Ordering::SeqCst);
        self.unsent.lock().unwrap().push((seq, row));
    }

    /// The commit seq of the next row. Read under the store lock, so every
    /// lower seq is queued.
    fn next_commit(&self) -> u64 {
        let _blocks = self.world.store.lock().unwrap();
        self.commits.load(Ordering::SeqCst)
    }

    /// The rows below the commit seq `upto` that the feed did not get.
    fn unfed(&self, upto: u64) -> Vec<u64> {
        let delivered = self.delivered.lock().unwrap();
        (0..upto).filter(|seq| !delivered.contains(seq)).collect()
    }

    fn row(&self, block: &Block) -> StorageEntity {
        let mut rows = self.rows.lock().unwrap();
        rows.push(block.clone());
        StorageEntity::from([("row".into(), Value::Integer(rows.len() as i64 - 1))])
    }

    /// Where a block stands among the parents of [`Edit::Add`].
    fn index_of(&self, id: &EntityUri) -> usize {
        self.blocks().iter().filter(|b| b.id < *id).count()
    }

    fn lines_of_other(&self) -> usize {
        let blocks = self.blocks();
        blocks
            .iter()
            .filter(|b| b.parent_id == page("Other"))
            .count()
    }

    /// Give the feed every queued row as one batch.
    fn deliver(&self) {
        let mut unsent = self.unsent.lock().unwrap();
        let items = std::mem::take(&mut *unsent);
        if items.is_empty() {
            return;
        }
        let mut fed = self.fed.lock().unwrap();
        let mut delivered = self.delivered.lock().unwrap();
        for (seq, item) in &items {
            let id = match item {
                Change::Updated { id, .. } | Change::Deleted { id, .. } => id,
                other => panic!("the stand-in store makes no {other:?}"),
            };
            let newest = fed.entry(id.clone()).or_insert(*seq);
            if seq < newest {
                self.behind
                    .lock()
                    .unwrap()
                    .push(format!("{id}: row {seq} after row {newest}"));
            }
            *newest = (*seq).max(*newest);
            delivered.insert(*seq);
        }
        let items = items.into_iter().map(|(_, item)| item).collect();
        let seq = self.sent.fetch_add(1, Ordering::SeqCst) + 1;
        self.batches
            .unbounded_send(BatchWithMetadata {
                inner: Batch { items },
                metadata: BatchMetadata {
                    relation_name: "block".to_string(),
                    trace_context: None,
                    linked_contexts: Vec::new(),
                    sync_token: None,
                    seq,
                    degraded: None,
                },
            })
            .expect("the feed is subscribed");
    }

    fn touch(&self, blocks: &[Block], id: &EntityUri) {
        let mut touched = self.touched.lock().unwrap();
        let change = self.changes.fetch_add(1, Ordering::SeqCst) + 1;
        let mut at = Some(id.clone());
        while let Some(id) = at {
            at = blocks
                .iter()
                .find(|b| b.id == id)
                .map(|b| b.parent_id.clone());
            touched.insert(id, change);
        }
    }

    fn blocks(&self) -> Vec<Block> {
        self.world.store.lock().unwrap().clone()
    }

    /// `edit` in the store, its rows queued for the feed. The number of rows it
    /// made: none when nothing in the store fits it.
    fn edit(&self, edit: &Edit) -> usize {
        let _turn = self.turn.lock().unwrap();
        let blocks = self.blocks();
        let nth = |n: usize, fits: &dyn Fn(&Block) -> bool| nth_fitting(&blocks, n, fits);
        let place = |blocks: &mut Vec<Block>, block: Block, at: usize| {
            let slots: Vec<usize> = (0..blocks.len())
                .filter(|i| blocks[*i].parent_id == block.parent_id)
                .collect();
            let slot = match at % (slots.len() + 1) {
                n if n < slots.len() => slots[n],
                _ => blocks.len(),
            };
            blocks.insert(slot, block);
        };
        match edit {
            Edit::Add { parent, at } => {
                let parent = nth(*parent, &|_| true).expect("the store holds its pages");
                self.touch(&blocks, &parent.id);
                let id = EntityUri::block(&format!("new{}", self.rows.lock().unwrap().len()));
                let block = Block::new_text(id.clone(), parent.id, id.id());
                self.change(&id, |blocks| place(blocks, block, *at));
                1
            }
            Edit::Move { to, at, .. } => {
                let Some(block) = picked(&blocks, edit) else {
                    return 0;
                };
                let below = below(&blocks, &block.id);
                // No page lives below a line.
                let fits = |b: &Block| !below.contains(&b.id) && (b.is_page() || !block.is_page());
                let to = nth(*to, &fits).expect("a seeded page fits every block");
                for moved in &below {
                    self.touch(&blocks, moved);
                }
                let id = block.id.clone();
                self.moves.fetch_add(1, Ordering::SeqCst);
                self.moved
                    .lock()
                    .unwrap()
                    .insert(id.clone(), Moved::of(&blocks, &block, &to.id));
                self.change(&id, |blocks| {
                    blocks.retain(|b| b.id != id);
                    let mut block = block;
                    block.parent_id = to.id;
                    place(blocks, block, *at);
                });
                1
            }
            Edit::BelowItsChild { block } => {
                let Some(block) = nth(*block, &|b| blocks.iter().any(|c| c.parent_id == b.id))
                else {
                    return 0;
                };
                let child = blocks.iter().find(|c| c.parent_id == block.id).unwrap();
                for moved in below(&blocks, &block.id) {
                    self.touch(&blocks, &moved);
                }
                self.moves.fetch_add(1, Ordering::SeqCst);
                self.moved
                    .lock()
                    .unwrap()
                    .insert(block.id.clone(), Moved::of(&blocks, &block, &child.id));
                self.change(&block.id, |blocks| {
                    let held = blocks.iter_mut().find(|b| b.id == block.id).unwrap();
                    held.parent_id = child.id.clone();
                });
                1
            }
            Edit::Delete { line } => {
                let leaf = |b: &Block| !seeded(b) && blocks.iter().all(|c| c.parent_id != b.id);
                let Some(gone) = nth(*line, &leaf) else {
                    return 0;
                };
                // The stream ends on a row of a block the store no longer has,
                // and again at once until the feed delivers the deletion: its
                // supervisor gives up.
                if self.under_way.lock().unwrap().contains(&gone.id) {
                    return 0;
                }
                self.touch(&blocks, &gone.parent_id);
                self.moved.lock().unwrap().remove(&gone.id);
                self.gone.lock().unwrap().insert(gone.id.clone());
                self.change(&gone.id, |blocks| blocks.retain(|b| b.id != gone.id));
                1
            }
            Edit::TogglePage { .. } => {
                let Some(toggled) = picked(&blocks, edit) else {
                    return 0;
                };
                self.touch(&blocks, &toggled.id);
                self.change(&toggled.id, |blocks| {
                    let held = blocks.iter_mut().find(|b| b.id == toggled.id).unwrap();
                    held.set_page(!toggled.is_page());
                });
                1
            }
        }
    }

    /// One read of the write-back's stream, or of the file loop.
    fn read(&self) -> anyhow::Result<()> {
        let due = {
            let mut fault = self.fault.lock().unwrap();
            match fault.take() {
                Some((0, due)) => Some(due),
                Some((left, due)) => {
                    *fault = Some((left - 1, due));
                    None
                }
                None => None,
            }
        };
        match due {
            None => Ok(()),
            Some(ReadFault::Fails) => Err(anyhow::anyhow!(UNREADABLE)),
            Some(ReadFault::Edit(edit)) => {
                self.edit(&edit);
                self.deliver();
                Ok(())
            }
        }
    }
}

fn seeded(block: &Block) -> bool {
    block.id == page("Notes") || block.id == page("Other")
}

/// The `n`th block of `blocks` that `fits`, by id, modulo their number.
fn nth_fitting(blocks: &[Block], n: usize, fits: &dyn Fn(&Block) -> bool) -> Option<Block> {
    let mut fitting: Vec<&Block> = blocks.iter().filter(|b| fits(b)).collect();
    fitting.sort_by_key(|b| b.id.clone());
    (!fitting.is_empty()).then(|| fitting[n % fitting.len()].clone())
}

/// The block that the move or page toggle `edit` takes in `blocks`.
fn picked(blocks: &[Block], edit: &Edit) -> Option<Block> {
    match edit {
        Edit::Move { block, .. } => nth_fitting(blocks, *block, &|b| !seeded(b)),
        Edit::TogglePage { block } => {
            let is_page = |id: &EntityUri| blocks.iter().any(|b| b.id == *id && b.is_page());
            nth_fitting(blocks, *block, &|b| {
                !seeded(b)
                    && is_page(&b.parent_id)
                    && blocks.iter().all(|c| c.parent_id != b.id || !c.is_page())
            })
        }
        other => panic!("RIG: {other:?} picks no block to move or toggle"),
    }
}

fn origin() -> ChangeOrigin {
    ChangeOrigin::Local {
        operation_id: None,
        trace_id: None,
    }
}

/// `root` and everything below it.
fn below(blocks: &[Block], root: &EntityUri) -> HashSet<EntityUri> {
    let mut found = HashSet::from([root.clone()]);
    loop {
        let before = found.len();
        found.extend(
            blocks
                .iter()
                .filter(|b| found.contains(&b.parent_id))
                .map(|b| b.id.clone())
                .collect::<Vec<_>>(),
        );
        if found.len() == before {
            return found;
        }
    }
}

/// The page whose file holds `id` in `blocks`; none in a parent cycle.
fn page_of(blocks: &[Block], id: &EntityUri) -> Option<EntityUri> {
    let mut at = blocks.iter().find(|b| b.id == *id)?;
    for _ in 0..blocks.len() {
        if at.is_page() {
            return Some(at.id.clone());
        }
        at = blocks.iter().find(|b| b.id == at.parent_id)?;
    }
    None
}

fn page(title: &str) -> EntityUri {
    EntityUri::block(&format!("{}-page", title.to_lowercase()))
}

#[async_trait]
impl BlockOrdering for FedStore {
    async fn place(
        &self,
        id: &EntityUri,
        parent: &EntityUri,
        after: Option<&EntityUri>,
    ) -> OrderingResult<()> {
        let lost = self.lost_at_place.lock().unwrap().take();
        if let Some(lost) = lost {
            self.change(&lost, |blocks| blocks.retain(|b| b.id != lost));
            self.deliver();
        }
        let mut found = true;
        self.change(id, |blocks| {
            let Some(slot) = blocks.iter().position(|b| b.id == *id) else {
                found = false;
                return;
            };
            let mut block = blocks.remove(slot);
            block.parent_id = parent.clone();
            let slot = after.map_or(0, |after| {
                blocks
                    .iter()
                    .position(|b| b.id == *after)
                    .expect("the block before")
                    + 1
            });
            blocks.insert(slot, block);
        });
        // The real store gives BlockNotFound (loro_backend.rs
        // resolve_write_target_sync).
        if !found {
            return Err(format!("place: block {id} not found").into());
        }
        self.deliver();
        Ok(())
    }
    async fn prev_sibling(&self, id: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        self.world.prev_sibling(id).await
    }
    async fn next_sibling(&self, id: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        self.world.next_sibling(id).await
    }
    async fn first_child(&self, parent: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        self.world.first_child(parent).await
    }
    async fn last_child(&self, parent: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        self.world.last_child(parent).await
    }
    async fn children(&self, parent: &EntityUri) -> OrderingResult<Vec<EntityUri>> {
        self.read()?;
        self.world.children(parent).await
    }
    async fn create_in_tree(
        &self,
        parent: &EntityUri,
        _: Option<&EntityUri>,
        id: &EntityUri,
        _: holon_api::BlockContent,
        _: &HashMap<String, Value>,
        _: &holon_api::BlockEdges,
    ) -> OrderingResult<bool> {
        assert!(
            self.world.block(id).is_some(),
            "no file states a block the store does not hold: {id} below {parent}"
        );
        Ok(false)
    }
    async fn update_in_tree(&self, params: StorageEntity) -> OrderingResult<()> {
        let id = params_id(&params);
        self.world.update_in_tree(params).await?;
        self.change(&id, |_| {});
        self.deliver();
        Ok(())
    }
    async fn delete_in_tree(&self, params: StorageEntity) -> OrderingResult<()> {
        let id = params_id(&params);
        {
            let _turn = self.turn.lock().unwrap();
            self.change(&id, |blocks| blocks.retain(|b| b.id != id));
        }
        self.deliver();
        Ok(())
    }
}

fn params_id(params: &StorageEntity) -> EntityUri {
    let id = params.get("id").and_then(Value::as_string).expect("an id");
    EntityUri::parse(id).expect("a block uri")
}

#[async_trait]
impl BlockReader for FedStore {
    async fn get_blocks(&self, doc_id: &EntityUri) -> anyhow::Result<Vec<Block>> {
        Ok(lines_of(&self.blocks(), doc_id))
    }
    async fn doc_block_topology(
        &self,
        doc_id: &EntityUri,
    ) -> anyhow::Result<Vec<(EntityUri, EntityUri)>> {
        Ok(lines_of(&self.blocks(), doc_id)
            .into_iter()
            .map(|b| (b.id, b.parent_id))
            .collect())
    }
    async fn get_block_authoritative(&self, id: &EntityUri) -> anyhow::Result<Option<Block>> {
        self.read()?;
        self.world.get_block_authoritative(id).await
    }
    async fn record_file_hash(&self, _: &EntityUri, _: &str, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn iter_documents_with_blocks(&self) -> anyhow::Result<Vec<(EntityUri, Vec<Block>)>> {
        let blocks = self.blocks();
        Ok(blocks
            .iter()
            .filter(|b| b.is_page())
            .map(|b| (b.id.clone(), lines_of(&blocks, &b.id)))
            .collect())
    }
}

/// The lines of one page in document order, without the pages below it.
fn lines_of(blocks: &[Block], parent: &EntityUri) -> Vec<Block> {
    blocks
        .iter()
        .filter(|b| b.parent_id == *parent && !b.is_page())
        .flat_map(|b| std::iter::once(b.clone()).chain(lines_of(blocks, &b.id)))
        .collect()
}

#[async_trait]
impl DocumentManager for FedStore {
    async fn find_by_parent_and_name(
        &self,
        parent_id: &EntityUri,
        title: &str,
    ) -> anyhow::Result<Option<Block>> {
        self.world.find_by_parent_and_name(parent_id, title).await
    }
    async fn create(&self, doc: Block) -> anyhow::Result<Block> {
        panic!("every page is in the store, and the file sync creates {doc:?}");
    }
    async fn get_by_id(&self, id: &EntityUri) -> anyhow::Result<Option<Block>> {
        self.world.get_by_id(id).await
    }
    async fn update_metadata(&self, doc: &Block) -> anyhow::Result<()> {
        self.change(&doc.id, |blocks| {
            let held = blocks
                .iter_mut()
                .find(|b| b.id == doc.id)
                .expect("the page");
            *held = doc.clone();
        });
        self.deliver();
        Ok(())
    }
}

/// The groups a file states: its page and, for the page and each line, the
/// lines directly below it.
fn groups_in(text: &str) -> Vec<Group> {
    let mut open: Vec<(usize, usize)> = Vec::new();
    let mut found: Vec<Group> = Vec::new();
    let mut level = 0;
    for line in text.lines() {
        let stars = line.bytes().take_while(|b| *b == b'*').count();
        if stars > 0 && line[stars..].starts_with(' ') {
            level = stars;
        }
        if let Some(id) = line.strip_prefix(":ID: ").or(line.strip_prefix("#+ID: ")) {
            let id = EntityUri::block(id.trim());
            while open.last().is_some_and(|(l, _)| *l >= level) && level > 0 {
                open.pop();
            }
            if let Some((_, parent)) = open.last() {
                found[*parent].1.push(id.clone());
            }
            open.push((level, found.len()));
            found.push((id, Vec::new()));
        }
    }
    found
}

/// The disk, which names every group of a written file that the store never
/// had.
struct WatchedWrites {
    inner: RealFileSystem,
    had: Arc<Mutex<HashSet<Group>>>,
    invented: Arc<Mutex<Vec<String>>>,
    writes: AtomicU64,
    errors: Errors,
    world: World,
    /// The bytes Holon last wrote to each file, by its canonical path.
    last: Mutex<HashMap<PathBuf, String>>,
    /// The reads, renames and removes of a file.
    reads: AtomicU64,
    /// Holon's writes over a file while it was refused.
    over_refused: Mutex<Vec<String>>,
    /// Set at rest: each call then records its kind, path and calling place.
    idle: std::sync::atomic::AtomicBool,
    idle_calls: Mutex<Vec<String>>,
    /// The next file Holon writes gets its next stat held until rest begins.
    hold_stat: std::sync::atomic::AtomicBool,
    held_path: Mutex<Option<PathBuf>>,
    stat_held: std::sync::atomic::AtomicBool,
    rest_begins: std::sync::atomic::AtomicBool,
    /// The file calls that started and did not return yet.
    in_flight: AtomicU64,
}

/// One file call in flight, until it drops.
struct InFlight<'a>(&'a AtomicU64);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl WatchedWrites {
    fn wrote(&self, path: &Path, contents: &[u8]) {
        let path = canonical(path);
        if self.hold_stat.load(Ordering::SeqCst) && path.extension().is_some_and(|e| e == "org") {
            self.held_path
                .lock()
                .unwrap()
                .get_or_insert_with(|| path.clone());
        }
        if let Some((slug, _)) = self.errors.2.lock().unwrap().refused.get(&path) {
            self.over_refused.lock().unwrap().push(format!(
                "Holon wrote {} while it was refused for {slug}",
                path.display()
            ));
        }
        self.last
            .lock()
            .unwrap()
            .insert(path, String::from_utf8(contents.to_vec()).unwrap());
    }

    fn note(&self, kind: &str, path: &Path) -> InFlight<'_> {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        let call = InFlight(&self.in_flight);
        if kind != "write" {
            self.reads.fetch_add(1, Ordering::SeqCst);
        }
        if !self.idle.load(Ordering::SeqCst) {
            return call;
        }
        let trace = std::backtrace::Backtrace::force_capture().to_string();
        let places: Vec<&str> = trace
            .lines()
            .map(str::trim)
            .filter(|line| line.contains("holon-filesystem/src") || line.contains("holon-net/src"))
            .take(8)
            .collect();
        self.idle_calls
            .lock()
            .unwrap()
            .push(format!("{kind} {} from {places:#?}", path.display()));
        call
    }

    fn check(&self, path: &Path, contents: &[u8]) -> Option<InFlight<'_>> {
        if path.extension().is_none_or(|ext| ext != "org") {
            return None;
        }
        self.writes.fetch_add(1, Ordering::SeqCst);
        let call = self.note("write", path);
        let text = std::str::from_utf8(contents).unwrap();
        let blocks = self.world.store.lock().unwrap().clone();
        let had = self.had.lock().unwrap();
        for (parent, lines) in self.errors.without_copies(path, text, &blocks) {
            if !had.contains(&(parent.clone(), lines.clone())) {
                let mut orders: Vec<_> = had
                    .iter()
                    .filter(|g| g.0 == parent)
                    .map(|g| names(&g.1))
                    .collect();
                orders.sort();
                self.invented.lock().unwrap().push(format!(
                    "{} held {} below {}, and the store had {orders:?}",
                    path.file_name().unwrap().to_string_lossy(),
                    names(&lines),
                    parent.id()
                ));
            }
        }
        Some(call)
    }
}

/// `path` with its folder resolved, so the paths the write-back logs and the
/// rig's paths compare equal. The folder exists.
fn canonical(path: &Path) -> PathBuf {
    let folder = path.parent().expect("a vault file has a folder");
    std::fs::canonicalize(folder)
        .unwrap_or_else(|e| panic!("RIG: resolve the folder of {}: {e}", path.display()))
        .join(path.file_name().expect("a vault file has a name"))
}

fn names(ids: &[EntityUri]) -> String {
    format!(
        "[{}]",
        ids.iter().map(|id| id.id()).collect::<Vec<_>>().join(" ")
    )
}

#[async_trait]
impl FileSystem for WatchedWrites {
    async fn read_to_string(&self, path: &Path) -> std::io::Result<String> {
        let _call = self.note("read", path);
        self.inner.read_to_string(path).await
    }
    async fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        let _call = self.note("read", path);
        self.inner.read(path).await
    }
    async fn read_stamped(&self, path: &Path) -> std::io::Result<StampedRead> {
        let _call = self.note("read", path);
        self.inner.read_stamped(path).await
    }
    async fn write(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        let _call = self.check(path, contents);
        self.inner.write(path, contents).await?;
        self.wrote(path, contents);
        Ok(())
    }
    async fn write_new(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        let _call = self.check(path, contents);
        self.inner.write_new(path, contents).await?;
        self.wrote(path, contents);
        Ok(())
    }
    async fn write_swapping(
        &self,
        path: &Path,
        contents: &[u8],
        slot: SlotBefore,
    ) -> std::io::Result<Option<String>> {
        let _call = self.check(path, contents);
        let before = self.inner.write_swapping(path, contents, slot).await?;
        self.wrote(path, contents);
        Ok(before)
    }
    async fn write_if_unchanged(
        &self,
        path: &Path,
        expected: &FileStamp,
        contents: &[u8],
    ) -> std::io::Result<WriteBack> {
        let _call = self.check(path, contents);
        let written = self
            .inner
            .write_if_unchanged(path, expected, contents)
            .await?;
        if matches!(written, WriteBack::Written) {
            self.wrote(path, contents);
        }
        Ok(written)
    }
    async fn remove(&self, path: &Path) -> std::io::Result<()> {
        let _call = self.note("remove", path);
        self.inner.remove(path).await
    }
    async fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        let _call = self.note("rename", from);
        let from = canonical(from);
        self.inner.rename(&from, to).await?;
        let mut last = self.last.lock().unwrap();
        if let Some(text) = last.remove(&from) {
            last.insert(canonical(to), text);
        }
        Ok(())
    }
    async fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.inner.create_dir_all(path).await
    }
    async fn scan_directory(&self, root: &Path) -> std::io::Result<ScannedEntries> {
        self.inner.scan_directory(root).await
    }
    async fn metadata(&self, path: &Path) -> std::io::Result<FileMeta> {
        let held = self.held_path.lock().unwrap().as_deref() == Some(&canonical(path));
        if held && !self.stat_held.swap(true, Ordering::SeqCst) {
            while !self.rest_begins.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        self.inner.metadata(path).await
    }
    fn exists(&self, path: &Path) -> bool {
        self.inner.exists(path)
    }
    async fn read_own_file(&self, path: &Path) -> std::io::Result<Option<String>> {
        let _call = self.note("read", path);
        self.inner.read_own_file(path).await
    }
    async fn read_exchange_slot(
        &self,
        page: &Path,
        recorded: Option<u64>,
    ) -> std::io::Result<Option<SlotText>> {
        self.inner.read_exchange_slot(page, recorded).await
    }
    fn list_dir(&self, dir: &Path) -> std::io::Result<Vec<PathBuf>> {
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

/// A watcher that reports the saves the test names.
struct NamedSaves {
    tx: broadcast::Sender<FileChange>,
    seq: AtomicU64,
}

impl FileChangeSource for NamedSaves {
    fn subscribe(&self) -> broadcast::Receiver<FileChange> {
        self.tx.subscribe()
    }
    fn arm(&self, _: &Path) -> std::io::Result<()> {
        Ok(())
    }
}

/// A change in Holon. Each index picks among what fits it, modulo their
/// number.
#[derive(Debug, Clone)]
enum Edit {
    Add {
        parent: usize,
        at: usize,
    },
    Move {
        block: usize,
        to: usize,
        at: usize,
    },
    Delete {
        line: usize,
    },
    TogglePage {
        block: usize,
    },
    /// A parent cycle: a block with a line below it moves below that line. The
    /// store of a session refuses it, so only a fixed case makes it.
    BelowItsChild {
        block: usize,
    },
}

#[derive(Debug, Clone)]
enum Step {
    /// One action of the user. `split` gives each edit a delivery of its own.
    /// `before` lines at the end of the page Other come first: the runtime
    /// parks a task after 128 messages, so they decide at which edit the
    /// forwarder of one large delivery stops.
    Holon {
        before: usize,
        edits: Vec<Edit>,
        split: bool,
        fault: Option<(usize, ReadFault)>,
    },
    /// The user deletes a line of a file, at once or after Holon wrote a file.
    Disk {
        line: usize,
        waits: bool,
    },
    Settle,
    /// The rig self-test: the case panics while it holds the errors guard.
    PanicHoldingErrors,
    /// The next stat of the next file Holon writes lasts until rest begins.
    HoldAStatAcrossRest,
    /// Holon moves a block or makes it a page, `edit`, and the user deletes the
    /// line `line` of the file that held the block, in `order`.
    Race {
        order: RaceOrder,
        edit: Edit,
        line: usize,
    },
    /// A deletion of the line `line` of the file `path` only. Made by a race.
    DiskIn {
        line: usize,
        waits: bool,
        path: PathBuf,
    },
}

/// Which of the two changes of a [`Step::Race`] comes first.
#[derive(Debug, Clone)]
enum RaceOrder {
    /// The user's deletion is saved before Holon's edit is in the store.
    DiskEditFirst,
    /// Holon's edit is in the store, and the deletion comes after Holon's
    /// next write.
    HolonEditFirst,
}

struct Vault {
    root: tempfile::TempDir,
    store: FedStore,
    fs: Arc<WatchedWrites>,
    saves: Arc<NamedSaves>,
    idle: Arc<OrgSyncIdleSignal>,
    shutdown: Arc<SessionShutdown>,
    errors: Errors,
    _injector: Injector,
}

impl Vault {
    async fn boot(errors: &Errors) -> Self {
        let root = tempfile::tempdir().unwrap();
        let world = World::default();
        for (title, lines) in [
            ("Notes", ["a", "b", "c", "d"].as_slice()),
            ("Other", &["e", "f"]),
        ] {
            let mut block = Block::new_text(page(title), EntityUri::no_parent(), title);
            block.set_page(true);
            let mut text = format!(
                ":PROPERTIES:\n:ID: {}\n:END:\n#+TITLE: {title}\n",
                block.id.id()
            );
            let mut blocks = world.store.lock().unwrap();
            blocks.push(block);
            for line in lines {
                blocks.push(Block::new_text(EntityUri::block(line), page(title), *line));
                text += &format!("* {line}\n:PROPERTIES:\n:ID: {line}\n:END:\n");
            }
            std::fs::write(root.path().join(format!("{title}.org")), text).unwrap();
        }

        let (batches, deliveries) = futures::channel::mpsc::unbounded();
        let store = FedStore::new(world, batches);
        let blocks = store.blocks();
        store.had.lock().unwrap().extend(groups(&blocks));
        let rows = store.rows.clone();
        let parse = move |row: &StorageEntity| {
            let n = row
                .get("row")
                .and_then(Value::as_i64)
                .expect("a row number");
            Ok(rows.lock().unwrap()[n as usize].clone())
        };
        let id_of = parse.clone();
        let feed = LiveData::new(
            blocks.iter().map(|b| store.row(b)).collect(),
            move |row| id_of(row).map(|b: Block| b.id.to_string()),
            parse,
        );
        feed.subscribe("block", deliveries);

        let fs = Arc::new(WatchedWrites {
            inner: RealFileSystem,
            had: store.had.clone(),
            invented: Arc::default(),
            writes: AtomicU64::new(0),
            errors: errors.clone(),
            world: store.world.clone(),
            last: Mutex::new(
                std::fs::read_dir(root.path())
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .map(|path| (canonical(&path), std::fs::read_to_string(&path).unwrap()))
                    .collect(),
            ),
            reads: AtomicU64::new(0),
            over_refused: Mutex::default(),
            idle: Default::default(),
            idle_calls: Mutex::default(),
            hold_stat: Default::default(),
            held_path: Mutex::default(),
            stat_held: Default::default(),
            rest_begins: Default::default(),
            in_flight: AtomicU64::new(0),
        });
        let saves = Arc::new(NamedSaves {
            tx: broadcast::channel(64).0,
            seq: AtomicU64::new(0),
        });
        let injector = Injector::root();
        let config = OrgModeConfig::new(root.path().to_path_buf());
        injector.provide::<OrgModeConfig>(Provider::root(move |_| Shared::new(config.clone())));
        let s = store.clone();
        injector.provide::<dyn BlockReader>(Provider::root(move |_| Arc::new(s.clone()) as _));
        let s = store.clone();
        injector.provide::<dyn DocumentManager>(Provider::root(move |_| Arc::new(s.clone()) as _));
        let s = store.clone();
        injector.provide::<dyn BlockOrdering>(Provider::root(move |_| Arc::new(s.clone()) as _));
        let bound = fs.clone();
        injector.provide::<dyn FileSystem>(Provider::root(move |_| bound.clone() as _));
        let bound = saves.clone();
        injector.provide::<dyn FileChangeSource>(Provider::root(move |_| bound.clone() as _));
        injector.provide::<BlockFeed>(Provider::root(move |_| {
            Shared::new(BlockFeed(feed.clone()))
        }));
        injector.provide::<holon_api::InjectedClock>(Provider::root(|_| {
            Shared::new(holon_api::InjectedClock(Arc::new(holon_api::SystemClock)))
        }));
        injector
            .provide::<SessionShutdown>(Provider::root(|_| Shared::new(SessionShutdown::new())));
        register_org_file_sync_core(&injector).expect("the file sync registers");
        injector.resolve_async::<FileSyncStarted>().await;
        let mut ready = (*injector.resolve::<FileWatcherReadySignal>())
            .clone()
            .into_receiver();
        let started = ready.wait_for(Option::is_some).await.unwrap().clone();
        assert_eq!(started, Some(Ok(())), "the boot scan");
        let vault = Self {
            root,
            store,
            fs,
            saves,
            idle: injector.resolve::<OrgSyncIdleSignal>(),
            shutdown: injector.resolve::<SessionShutdown>(),
            errors: errors.clone(),
            _injector: injector,
        };
        vault.settle().await;
        vault
    }

    /// Wait until the write-back has written every change of the store and
    /// read every save of the user.
    async fn settle(&self) {
        let settled = async {
            let mut quiet = 0;
            while quiet < 2 {
                let sent = self.store.sent.load(Ordering::SeqCst);
                let saved = self.saves.seq.load(Ordering::SeqCst);
                let done = self.idle.processed_change_seq() >= saved
                    && self.idle.writeback_feed().applied() >= sent
                    && self.idle.writeback_unsettled().is_empty();
                quiet = if done { quiet + 1 } else { 0 };
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        if tokio::time::timeout(Duration::from_secs(20), settled)
            .await
            .is_err()
        {
            let errors = self.errors.0.lock().unwrap().clone();
            panic!(
                "the write-back does not settle: sent {:?}, applied {}, {:?}, {errors:#?}",
                self.store.sent,
                self.idle.writeback_feed().applied(),
                self.idle.writeback_unsettled(),
            );
        }
    }

    /// Begin rest: drive poll passes until two passes in a row make no file
    /// call, then wait until no file call is in flight.
    async fn rest(&self) {
        self.fs.rest_begins.store(true, Ordering::SeqCst);
        let rested = async {
            let mut quiet = 0;
            while quiet < 2 {
                let calls = self.file_calls();
                let passes = self.idle.polls();
                self.idle.request_poll();
                while self.idle.polls() <= passes {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                quiet = if self.file_calls() == calls {
                    quiet + 1
                } else {
                    0
                };
            }
            while self.fs.in_flight.load(Ordering::SeqCst) > 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), rested)
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "no rest: {} poll passes, {} file calls in flight",
                    self.idle.polls(),
                    self.fs.in_flight.load(Ordering::SeqCst)
                )
            });
    }

    /// Wait until a stat of the held file waits for rest to begin.
    async fn stat_held(&self) {
        let held = async {
            while !self.fs.stat_held.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), held)
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "no stat of the held file {:?}",
                    self.fs.held_path.lock().unwrap()
                )
            });
    }

    /// Holon's reads, writes, renames and removes of files so far.
    fn file_calls(&self) -> u64 {
        self.fs.reads.load(Ordering::SeqCst) + self.fs.writes.load(Ordering::SeqCst)
    }

    /// Wait until Holon writes a file, or has had the time for it.
    async fn next_write(&self) {
        let before = self.fs.writes.load(Ordering::SeqCst);
        for _ in 0..10 {
            if self.fs.writes.load(Ordering::SeqCst) > before {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    fn files(&self) -> HashMap<EntityUri, PathBuf> {
        let mut found = HashMap::new();
        let mut folders = vec![self.root.path().canonicalize().unwrap()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else if path.extension().is_some_and(|ext| ext == "org") {
                    let Ok(text) = std::fs::read_to_string(&path) else {
                        continue;
                    };
                    if let Some((page, _)) = groups_in(&text).first() {
                        found.insert(page.clone(), path);
                    }
                }
            }
        }
        found
    }

    /// Delete one line without lines below it from its file, from the file
    /// `only` when it is given.
    async fn delete_on_disk(&self, nth: usize, only: Option<&Path>) -> Option<Deletion> {
        let mut lines: Vec<(PathBuf, EntityUri)> = Vec::new();
        let files = self.files();
        for path in files.values().filter(|p| only.is_none_or(|o| *p == o)) {
            let text = std::fs::read_to_string(path).ok()?;
            let leaves = groups_in(&text)
                .into_iter()
                .skip(1)
                .filter(|g| g.1.is_empty());
            lines.extend(leaves.map(|(line, _)| (path.clone(), line)));
        }
        lines.sort();
        if lines.is_empty() {
            return None;
        }
        let (path, line) = lines.swap_remove(nth % lines.len());
        loop {
            let read = RealFileSystem.read_stamped(&path).await.ok()?;
            let text = read.content?;
            let drawer = format!(":ID: {}\n", line.id());
            let at = text.find(&drawer).unwrap_or_else(|| {
                panic!(
                    "RIG: {} does not hold the deleted line {line}",
                    path.display()
                )
            });
            let start = text[..at].rfind("\n*").map(|i| i + 1)?;
            let end = text[at..].find("\n*").map_or(text.len(), |i| at + i + 1);
            let left = format!("{}{}", &text[..start], &text[end..]);
            let saved = RealFileSystem
                .write_if_unchanged(&path, &read.stamp, left.as_bytes())
                .await
                .unwrap();
            if matches!(saved, WriteBack::Written) {
                let file_page = files
                    .iter()
                    .find(|(_, p)| **p == path)
                    .map(|(page, _)| page);
                let copy = self
                    .errors
                    .is_copy(&line, &path, file_page, &self.store.blocks());
                if copy {
                    self.errors
                        .1
                        .lock()
                        .unwrap()
                        .remove(&(line.to_string(), path.clone()));
                }
                let seq = self.saves.seq.fetch_add(1, Ordering::SeqCst) + 1;
                let _ = self.saves.tx.send(FileChange {
                    path: path.clone(),
                    kind: FileChangeKind::Modify,
                    seq,
                });
                return Some(Deletion {
                    line,
                    path,
                    copy,
                    after: self.store.changes.load(Ordering::SeqCst),
                });
            }
        }
    }

    /// The pages whose file does not hold the lines of the store, and apart
    /// the groups that the old file of a Holon move keeps of the moved subtree.
    fn wrong_files(&self) -> (Vec<String>, Vec<String>) {
        let blocks = self.store.blocks();
        let files = self.files();
        let in_store: HashMap<EntityUri, Vec<EntityUri>> = groups(&blocks).collect();
        let moved_out: Vec<(EntityUri, HashSet<EntityUri>)> = self
            .store
            .moved
            .lock()
            .unwrap()
            .iter()
            .filter(|(block, m)| m.from_page.is_some() && page_of(&blocks, block) != m.from_page)
            .map(|(block, m)| (m.from_page.clone().unwrap(), below(&blocks, block)))
            .collect();
        let mut wrong = Vec::new();
        let mut stale = Vec::new();
        for page in blocks.iter().filter(|b| b.is_page()) {
            let Some(path) = files.get(&page.id) else {
                wrong.push(format!("{} has no file", page.id.id()));
                continue;
            };
            let text = std::fs::read_to_string(path).unwrap();
            let gone_copy = |id: &EntityUri| self.errors.is_deleted_copy(id, path, &blocks);
            for (parent, lines) in self.errors.without_copies(path, &text, &blocks) {
                let want = in_store.get(&parent);
                if want != Some(&lines) {
                    let left_behind = moved_out
                        .iter()
                        .any(|(from, subtree)| *from == page.id && subtree.contains(&parent))
                        || left_by_a_deleted_copy(&parent, &lines, want, gone_copy);
                    let into = if left_behind { &mut stale } else { &mut wrong };
                    into.push(format!(
                        "{} holds {} below {}, and the store {:?}",
                        path.file_name().unwrap().to_string_lossy(),
                        names(&lines),
                        parent.id(),
                        want.map(|w| names(w))
                    ));
                }
            }
        }
        (wrong, stale)
    }

    /// The blocks that a line or a page of some file states.
    fn held_in_files(&self) -> HashSet<EntityUri> {
        self.files()
            .values()
            .flat_map(|path| groups_in(&std::fs::read_to_string(path).unwrap()))
            .flat_map(|(parent, lines)| std::iter::once(parent).chain(lines))
            .collect()
    }
}

/// The group `parent`, `lines` differs from the store's `want` only by
/// reported copies of blocks the store deleted (#2052).
fn left_by_a_deleted_copy(
    parent: &EntityUri,
    lines: &[EntityUri],
    want: Option<&Vec<EntityUri>>,
    gone_copy: impl Fn(&EntityUri) -> bool,
) -> bool {
    let kept: Vec<EntityUri> = lines.iter().filter(|id| !gone_copy(id)).cloned().collect();
    if gone_copy(parent) {
        kept.is_empty()
    } else {
        want == Some(&kept)
    }
}

/// The store blocks under a parent the store lacks that no file holds: the
/// user can reach them nowhere.
fn orphans(blocks: &[Block], held: &HashSet<EntityUri>) -> Vec<String> {
    let ids: HashSet<&EntityUri> = blocks.iter().map(|b| &b.id).collect();
    blocks
        .iter()
        .filter(|b| !b.is_page() && !ids.contains(&b.parent_id) && !held.contains(&b.id))
        .map(|b| format!("{} under the missing {}", b.id.id(), b.parent_id.id()))
        .collect()
}

const ORPHAN: &str = "store blocks under a missing parent that no file holds";
const FEED_BEHIND: &str = "RIG: the feed got a row of a block after a newer row of it";
const FEED_MISSED: &str = "RIG: the feed did not get rows the store committed";

/// The slug check at rest, from disk, the store and Holon's last writes: why
/// `file` is admitted for `slug`, or `None` when another file contests it.
fn admitted(
    files: &HashMap<EntityUri, PathBuf>,
    blocks: &[Block],
    last: &HashMap<PathBuf, String>,
    file: &Path,
    slug: &EntityUri,
) -> Option<String> {
    let declares = |text: &str| text.contains(&format!(":ID: {}\n", slug.id()));
    let claimants: Vec<&PathBuf> = files
        .values()
        .filter(|other| other.as_path() != file)
        .filter(|other| declares(&std::fs::read_to_string(other).unwrap()))
        .collect();
    if claimants.is_empty() {
        return Some("no other file declares it".into());
    }
    let authority = files.get(&page_of(blocks, slug)?)?;
    if authority == file || claimants.contains(&authority) {
        return Some(format!("the store routes it to {}", authority.display()));
    }
    last.get(file).filter(|text| declares(text)).map(|_| {
        format!(
            "the store routes it to {} and Holon's last write of the file held it",
            authority.display()
        )
    })
}

/// The refusals at rest that disagree with the slug check at rest: a live
/// refusal the check admits, or a slug two files contest with no live refusal.
fn refusals_disagreeing(vault: &Vault) -> Vec<String> {
    let files = vault.files();
    let blocks = vault.store.blocks();
    let last = vault.fs.last.lock().unwrap();
    let refused = vault.errors.2.lock().unwrap().refused.clone();
    let mut disagreeing: Vec<String> = refused
        .iter()
        .filter_map(|(file, (slug, _))| {
            admitted(&files, &blocks, &last, file, slug).map(|why| {
                format!(
                    "{} refused for {slug} but the check at rest admits it: {why}",
                    file.display()
                )
            })
        })
        .collect();
    let mut declaring: HashMap<EntityUri, Vec<&PathBuf>> = HashMap::new();
    for file in files.values() {
        let groups = groups_in(&std::fs::read_to_string(file).unwrap());
        for (slug, _) in groups.iter().skip(1) {
            declaring.entry(slug.clone()).or_default().push(file);
        }
    }
    for (slug, holders) in declaring.iter().filter(|(_, h)| h.len() > 1) {
        let contested = holders
            .iter()
            .all(|file| admitted(&files, &blocks, &last, file, slug).is_none());
        let live = holders
            .iter()
            .any(|file| refused.get(*file).is_some_and(|(s, _)| s == slug));
        if contested && !live {
            disagreeing.push(format!(
                "{slug} is contested by {holders:?} but no refusal is live"
            ));
        }
    }
    disagreeing
}

async fn run(steps: &[Step], errors: &Errors) -> Result<(), TestCaseError> {
    errors.0.lock().unwrap().clear();
    errors.1.lock().unwrap().clear();
    *errors.2.lock().unwrap() = Quarantines::default();
    let vault = Vault::boot(errors).await;
    let mut deleted: Vec<Deletion> = Vec::new();
    let mut wrong = Vec::new();
    let mut stale = Vec::new();
    let mut orphaned = Vec::new();
    let mut deaths = 0;
    let mut since_rest = 0;
    let mut two_moves_at_once = HashSet::new();
    let mut work: std::collections::VecDeque<Step> =
        steps.iter().cloned().chain([Step::Settle]).collect();
    while let Some(step) = work.pop_front() {
        match &step {
            Step::Holon {
                before,
                edits,
                split,
                fault,
            } => {
                // A stream that ends takes with it the deletions and the new
                // pages of its last burst: a file keeps the deleted line, and
                // the page gets no file.
                let fails = matches!(fault, Some((_, ReadFault::Fails)));
                if fails {
                    deaths += 1;
                    if deaths > MAX_RESTARTS_IN_WINDOW {
                        continue;
                    }
                    vault.settle().await;
                }
                *vault.store.fault.lock().unwrap() = fault.clone();
                let other = vault.store.index_of(&page("Other"));
                let mut made = 0;
                for nth in 0..*before {
                    made += vault.store.edit(&Edit::Add {
                        parent: other + nth,
                        at: vault.store.lines_of_other(),
                    });
                }
                for edit in edits {
                    if fails && matches!(edit, Edit::Delete { .. } | Edit::TogglePage { .. }) {
                        continue;
                    }
                    made += vault.store.edit(edit);
                    if *split {
                        vault.store.deliver();
                        tokio::task::yield_now().await;
                    }
                }
                let step_end = vault.store.next_commit();
                vault.store.deliver();
                let left = vault.store.unfed(step_end);
                assert!(
                    left.is_empty(),
                    "{FEED_MISSED}: the step made {made} store rows, missing {left:?}"
                );
                if fails {
                    vault.settle().await;
                    *vault.store.fault.lock().unwrap() = None;
                }
            }
            Step::Race { order, edit, line } => {
                let blocks = vault.store.blocks();
                let Some(path) = picked(&blocks, edit)
                    .and_then(|block| page_of(&blocks, &block.id))
                    .and_then(|page| vault.files().remove(&page))
                else {
                    continue;
                };
                let holon = Step::Holon {
                    before: 0,
                    edits: vec![edit.clone()],
                    split: true,
                    fault: None,
                };
                let disk = |waits| Step::DiskIn {
                    line: *line,
                    waits,
                    path: path.clone(),
                };
                let both = match order {
                    RaceOrder::DiskEditFirst => [disk(false), holon],
                    RaceOrder::HolonEditFirst => [holon, disk(true)],
                };
                for part in both.into_iter().rev() {
                    work.push_front(part);
                }
            }
            Step::Disk { .. } | Step::DiskIn { .. } => {
                let (line, waits, only) = match &step {
                    Step::Disk { line, waits } => (line, waits, None),
                    Step::DiskIn { line, waits, path } => (line, waits, Some(path.as_path())),
                    _ => unreachable!(),
                };
                if *waits {
                    vault.next_write().await;
                }
                let deletion = vault.delete_on_disk(*line, only).await;
                if let Some(d) = &deletion {
                    after_disk_deletion(&mut vault.store.moved.lock().unwrap(), &d.line);
                }
                deleted.extend(deletion);
            }
            Step::HoldAStatAcrossRest => vault.fs.hold_stat.store(true, Ordering::SeqCst),
            Step::PanicHoldingErrors => {
                let _held = errors.0.lock().unwrap();
                panic!("RIG self-test: a case panics while it holds the errors guard");
            }
            Step::Settle => {
                vault.settle().await;
                *vault.store.fault.lock().unwrap() = None;
                vault.store.under_way.lock().unwrap().clear();
                let touched = std::mem::take(&mut *vault.store.touched.lock().unwrap());
                let gone = std::mem::take(&mut *vault.store.gone.lock().unwrap());
                wrong.extend(came_back(
                    &deleted,
                    |line| vault.store.world.block(line).is_some(),
                    &touched,
                ));
                wrong.extend(copies_kept_wrong(&vault, &deleted, &gone));
                deleted.clear();
                orphaned.extend(orphans(&vault.store.blocks(), &vault.held_in_files()));
                let (files, left_behind) = vault.wrong_files();
                wrong.extend(files);
                stale.extend(left_behind);
                let reports = errors.0.lock().unwrap().len();
                if vault.store.moves.swap(0, Ordering::SeqCst) >= 2 {
                    two_moves_at_once.extend(since_rest..reports);
                }
                since_rest = reports;
            }
        }
        let behind = std::mem::take(&mut *vault.store.behind.lock().unwrap());
        prop_assert!(behind.is_empty(), "{FEED_BEHIND}: {behind:?}");
    }
    let invented = vault.fs.invented.lock().unwrap().clone();
    let mut refusals = refusals_disagreeing(&vault);
    refusals.extend(vault.fs.over_refused.lock().unwrap().iter().cloned());
    if vault.fs.hold_stat.load(Ordering::SeqCst) {
        vault.stat_held().await;
    }
    vault.rest().await;
    let at_rest = vault.file_calls();
    vault.fs.idle.store(true, Ordering::SeqCst);
    for _ in 0..3 {
        vault.settle().await;
    }
    let while_idle = vault.file_calls() - at_rest;
    let idle_calls = vault.fs.idle_calls.lock().unwrap().clone();
    let (back, elsewhere) = lost_moves(&vault.store.moved.lock().unwrap(), &vault.store.blocks());
    vault
        .shutdown
        .shutdown(Duration::from_secs(10))
        .await
        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
    // The walk of a moved subtree reads its children one parent at a time, so
    // a second move between two reads of one burst shows it a block twice.
    let unknown: Vec<String> = errors
        .0
        .lock()
        .unwrap()
        .iter()
        .enumerate()
        .filter(|(n, e)| !(two_moves_at_once.contains(n) && e.contains(SUBTREE_TWICE)))
        .filter(|(n, _)| !errors.a_lifted_copy_quarantine(*n))
        .filter(|(n, _)| !errors.a_lifted_slug_refusal(*n))
        .map(|(_, e)| e)
        .filter(|e| {
            [STREAM_DIED, UNREADABLE]
                .iter()
                .all(|known| !e.contains(known))
        })
        .cloned()
        .collect();
    prop_assert!(orphaned.is_empty(), "{ORPHAN}: {orphaned:?}");
    prop_assert!(refusals.is_empty(), "{REFUSAL_DISAGREES}: {refusals:?}");
    prop_assert!(
        while_idle == 0,
        "the write-back works at rest: {while_idle} file calls while idle: {idle_calls:#?}"
    );
    prop_assert!(unknown.is_empty(), "the write-back reports {unknown:?}");
    prop_assert!(
        invented.is_empty() && wrong.is_empty(),
        "{} orders that nobody made: {invented:?} at rest: {wrong:?} reported: {:?}",
        invented.len(),
        errors.0.lock().unwrap()
    );
    prop_assert!(
        elsewhere.is_empty(),
        "Holon moves whose block the store lost or put elsewhere: {elsewhere:?}"
    );
    prop_assert!(stale.is_empty(), "{OLD_FILE_KEEPS}: {stale:?}");
    prop_assert!(back.is_empty(), "{MOVED_BACK}: {back:?}");
    Ok(())
}

/// A line the user deleted on disk; `copy` when it was a reported copy of a
/// block whose page has another file. `after` is the number of the last Holon
/// change before the deletion.
#[derive(Debug, Clone)]
struct Deletion {
    line: EntityUri,
    path: PathBuf,
    copy: bool,
    after: u64,
}

/// The deleted lines the store still holds that Holon did not change after
/// the deletion.
/// The deletion of a copy takes no block.
fn came_back(
    deleted: &[Deletion],
    held: impl Fn(&EntityUri) -> bool,
    touched: &HashMap<EntityUri, u64>,
) -> Vec<String> {
    deleted
        .iter()
        .filter(|d| !d.copy && held(&d.line))
        .filter(|d| touched.get(&d.line).is_none_or(|change| *change <= d.after))
        .map(|d| format!("{} came back", d.line.id()))
        .collect()
}

/// After the user deleted a copy, the block stays below its store parent in
/// the file of its page, unless Holon deleted it, and the copy is no longer
/// reported.
fn copies_kept_wrong(
    vault: &Vault,
    deleted: &[Deletion],
    gone: &HashSet<EntityUri>,
) -> Vec<String> {
    let blocks = vault.store.blocks();
    let files: HashMap<EntityUri, String> = vault
        .files()
        .into_iter()
        .map(|(page, path)| (page, std::fs::read_to_string(path).unwrap()))
        .collect();
    let mut wrong = Vec::new();
    for d in deleted.iter().filter(|d| d.copy) {
        if vault
            .errors
            .1
            .lock()
            .unwrap()
            .contains(&(d.line.to_string(), d.path.clone()))
        {
            wrong.push(format!(
                "the deleted copy of {} is reported again",
                d.line.id()
            ));
        }
        let Some(block) = blocks.iter().find(|b| b.id == d.line) else {
            if !gone.contains(&d.line) {
                wrong.push(format!(
                    "the deletion of a copy took {} from the store",
                    d.line.id()
                ));
            }
            continue;
        };
        if !held_after_copy_deletion(&blocks, &files, &d.line) {
            wrong.push(format!(
                "after the deletion of a copy, the file of its page lacks {} below {}",
                d.line.id(),
                block.parent_id.id()
            ));
        }
    }
    wrong
}

/// Whether the file of its page still holds `line` after the user deleted a
/// copy of it: a page by its own file, a line below its store parent.
/// `files` maps each page to the text of the file that states it.
fn held_after_copy_deletion(
    blocks: &[Block],
    files: &HashMap<EntityUri, String>,
    line: &EntityUri,
) -> bool {
    let block = blocks.iter().find(|b| b.id == *line).unwrap();
    if block.is_page() {
        return files.contains_key(line);
    }
    page_of(blocks, line)
        .and_then(|page| files.get(&page))
        .is_some_and(|text| {
            groups_in(text)
                .iter()
                .any(|(parent, lines)| *parent == block.parent_id && lines.contains(line))
        })
}

/// The user's deletion of a line overrules a move of that line only. A disk
/// deletion takes no line below it, and the user moves no line on disk.
fn after_disk_deletion(moved: &mut HashMap<EntityUri, Moved>, line: &EntityUri) {
    moved.remove(line);
}

/// The moves of Holon whose block the store does not hold below the parent
/// Holon put it under: back below the parent it left, and gone or elsewhere.
fn lost_moves(moved: &HashMap<EntityUri, Moved>, blocks: &[Block]) -> (Vec<String>, Vec<String>) {
    let mut back = Vec::new();
    let mut elsewhere = Vec::new();
    for (block, m) in moved {
        let now = blocks.iter().find(|b| b.id == *block).map(|b| &b.parent_id);
        if now == Some(&m.to) {
            continue;
        }
        let into = if now == Some(&m.from) {
            &mut back
        } else {
            &mut elsewhere
        };
        into.push(format!(
            "{} moved from below {} to below {}, the store has {:?}",
            block.id(),
            m.from.id(),
            m.to.id(),
            now.map(|p| p.id())
        ));
    }
    back.sort();
    elsewhere.sort();
    (back, elsewhere)
}

const UNREADABLE: &str = "the store cannot be read";
const STREAM_DIED: &str = "stream DIED";
const SUBTREE_TWICE: &str = "[subtree_of]";
const COPY: &str = "block is in more than one file";
const QUARANTINING: &str = "ingest FAILED partway — QUARANTINING";
const HOLDS_RELEASED: &str = " holds blocks ";
const FILE_CHANGE_ERROR: &str = "[OrgMode] File change error ";
const CLEARED: &str = "write-back quarantine CLEARED for ";
const DUPLICATE_SLUG: &str = "DUPLICATE BLOCK ID: ";
const STILL_REFUSED: &str = "duplicate block `:ID:` still refused";
const REFUSAL_DISAGREES: &str = "a refusal at rest disagrees with the slug check at rest";

/// Everything the write-back reports as an error, and the copies it reports:
/// the line, and the file that holds it beside the file of its page.
#[derive(Clone, Default)]
struct Errors(
    Arc<Mutex<Vec<String>>>,
    Arc<Mutex<HashSet<(String, PathBuf)>>>,
    Arc<Mutex<Quarantines>>,
);

/// The quarantines a case logged: the ERRORs, by index into the errors, of
/// an ingest that stopped at a file holding blocks the quarantined file
/// released, the same failure as the OrgMode caller logs it again, and the
/// files whose quarantine was lifted.
#[derive(Default)]
struct Quarantines {
    held_by: HashMap<usize, (PathBuf, PathBuf)>,
    logged_again: HashMap<usize, (PathBuf, PathBuf)>,
    cleared: HashSet<PathBuf>,
    /// The files refused for a block slug another file declares and not
    /// cleared since: the slug, and the ERROR that disclosed the refusal.
    refused: HashMap<PathBuf, (EntityUri, Option<usize>)>,
    /// The ERRORs of refusals that were cleared later.
    lifted: HashSet<usize>,
    /// The refused file each DUPLICATE ERROR names.
    disclosed: HashMap<usize, PathBuf>,
    /// The DUPLICATE ERRORs of a refusal that was disclosed more than once.
    repeated: HashSet<usize>,
}

impl Errors {
    /// The line `id` of the file `path` of `file_page` is a reported copy:
    /// `blocks` put the block in the file of another page.
    fn is_copy(
        &self,
        id: &EntityUri,
        path: &Path,
        file_page: Option<&EntityUri>,
        blocks: &[Block],
    ) -> bool {
        self.1
            .lock()
            .unwrap()
            .contains(&(id.to_string(), path.to_path_buf()))
            && page_of(blocks, id).is_some_and(|p| Some(&p) != file_page)
    }

    /// The line `id` of `path` is a reported copy of a block not in `blocks`.
    fn is_deleted_copy(&self, id: &EntityUri, path: &Path, blocks: &[Block]) -> bool {
        !blocks.iter().any(|b| b.id == *id)
            && self
                .1
                .lock()
                .unwrap()
                .contains(&(id.to_string(), path.to_path_buf()))
    }

    /// The `n`th error is the #2052 quarantine: the file it names as holding
    /// released blocks holds a reported copy, and the quarantine was lifted.
    /// The OrgMode caller's log of the same failure counts with it.
    fn a_lifted_copy_quarantine(&self, n: usize) -> bool {
        let quarantines = self.2.lock().unwrap();
        let lifted = |(quarantined, holder): &(PathBuf, PathBuf)| {
            quarantines.cleared.contains(quarantined)
                && self.1.lock().unwrap().iter().any(|(_, at)| at == holder)
        };
        quarantines.held_by.get(&n).is_some_and(lifted)
            || quarantines
                .logged_again
                .get(&n)
                .is_some_and(|pair| quarantines.held_by.values().any(|q| q == pair) && lifted(pair))
    }

    /// The `n`th error is the only DUPLICATE disclosure of a slug refusal
    /// whose file is cleared at rest (ORACLE1796).
    fn a_lifted_slug_refusal(&self, n: usize) -> bool {
        let quarantines = self.2.lock().unwrap();
        quarantines.lifted.contains(&n)
            && !quarantines.repeated.contains(&n)
            && quarantines
                .disclosed
                .get(&n)
                .is_some_and(|path| !quarantines.refused.contains_key(path))
    }

    /// What `text` of `path` states without the copies reported for it that
    /// `blocks` put in another file.
    fn without_copies(&self, path: &Path, text: &str, blocks: &[Block]) -> Vec<Group> {
        let groups = groups_in(text);
        let file_page = groups.first().map(|g| g.0.clone());
        let copy = |id: &EntityUri| self.is_copy(id, path, file_page.as_ref(), blocks);
        groups
            .into_iter()
            .filter(|(parent, _)| !copy(parent))
            .map(|(parent, lines)| (parent, lines.into_iter().filter(|id| !copy(id)).collect()))
            .collect()
    }
}

impl<S: tracing::Subscriber> Layer<S> for Errors {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        #[derive(Default)]
        struct Fields(HashMap<&'static str, String>);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn Debug) {
                self.0.insert(field.name(), format!("{value:?}"));
            }
        }
        let level = *event.metadata().level();
        if level > tracing::Level::DEBUG
            || (level == tracing::Level::DEBUG
                && !event.metadata().target().starts_with("holon_filesystem"))
        {
            return;
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        let of = |name| fields.0.get(name).cloned().unwrap_or_default();
        if level == tracing::Level::DEBUG && of("message").contains(STILL_REFUSED) {
            self.2
                .lock()
                .unwrap()
                .refused
                .entry(canonical(Path::new(&of("refused"))))
                .or_insert((EntityUri::parse(&of("slug")).unwrap(), None));
        }
        if level > tracing::Level::INFO {
            return;
        }
        if level == tracing::Level::INFO {
            if let Some((path, _)) = of("message")
                .split_once(CLEARED)
                .and_then(|(_, rest)| rest.split_once(" ("))
            {
                let mut quarantines = self.2.lock().unwrap();
                if let Some((_, Some(n))) = quarantines.refused.remove(&canonical(Path::new(path)))
                {
                    quarantines.lifted.insert(n);
                }
                quarantines.cleared.insert(PathBuf::from(path));
            }
        } else if level == tracing::Level::ERROR {
            let mut errors = self.0.lock().unwrap();
            let message = of("message");
            if message.contains(DUPLICATE_SLUG) {
                let path = canonical(Path::new(&of("refused")));
                let mut quarantines = self.2.lock().unwrap();
                let n = errors.len();
                quarantines.disclosed.insert(n, path.clone());
                let slug = EntityUri::parse(&of("slug")).unwrap();
                if let Some((_, Some(first))) = quarantines.refused.insert(path, (slug, Some(n))) {
                    quarantines.repeated.extend([first, n]);
                }
            }
            if message.contains(QUARANTINING) {
                if let Some((holder, _)) = of("error").split_once(HOLDS_RELEASED) {
                    self.2.lock().unwrap().held_by.insert(
                        errors.len(),
                        (PathBuf::from(of("path")), PathBuf::from(holder)),
                    );
                }
            } else if let Some((quarantined, holder)) = message
                .strip_prefix(FILE_CHANGE_ERROR)
                .and_then(|rest| rest.split_once(": "))
                .and_then(|(q, rest)| Some((q, rest.split_once(HOLDS_RELEASED)?.0)))
            {
                self.2.lock().unwrap().logged_again.insert(
                    errors.len(),
                    (PathBuf::from(quarantined), PathBuf::from(holder)),
                );
            }
            errors.push(format!("{:?}", fields.0));
        } else if of("message").contains(COPY) {
            let copy = (of("block_id"), PathBuf::from(of("other_file")));
            self.1.lock().unwrap().insert(copy);
        }
    }
}

fn edit() -> impl Strategy<Value = Edit> {
    let n = || 0usize..12;
    prop_oneof![
        3 => (n(), n()).prop_map(|(parent, at)| Edit::Add { parent, at }),
        3 => (n(), n(), n()).prop_map(|(block, to, at)| Edit::Move { block, to, at }),
        1 => n().prop_map(|line| Edit::Delete { line }),
        3 => n().prop_map(|block| Edit::TogglePage { block }),
    ]
}

fn step() -> impl Strategy<Value = Step> {
    let fault = prop_oneof![
        1 => Just(ReadFault::Fails),
        2 => edit().prop_map(ReadFault::Edit),
    ];
    prop_oneof![
        5 => (
            prop_oneof![4 => Just(0usize), 1 => 120usize..=128],
            prop::collection::vec(edit(), 1..=3),
            any::<bool>(),
            prop::option::weighted(0.3, (0usize..12, fault)),
        )
            .prop_map(|(before, edits, split, fault)| Step::Holon { before, edits, split, fault }),
        2 => (0usize..12, any::<bool>()).prop_map(|(line, waits)| Step::Disk { line, waits }),
        2 => (
            prop_oneof![Just(RaceOrder::DiskEditFirst), Just(RaceOrder::HolonEditFirst)],
            prop_oneof![
                (0usize..12, 0usize..12, 0usize..12)
                    .prop_map(|(block, to, at)| Edit::Move { block, to, at }),
                (0usize..12).prop_map(|block| Edit::TogglePage { block }),
            ],
            0usize..12,
        )
            .prop_map(|(order, edit, line)| Step::Race { order, edit, line }),
        1 => Just(Step::Settle),
    ]
}

/// The index of the page Notes among the blocks of a new vault.
const NOTES: usize = 6;

/// Holon adds a line before one of four others, and the user may delete one of
/// them while the change is on its way to the file: alone, and as the end of a
/// delivery that the forwarder takes in two parts.
fn an_added_line_and_a_deleted_one() -> Vec<Vec<Step>> {
    let deletes = (0..4).flat_map(|line| [false, true].map(|waits| Some((line, waits))));
    let lines = || std::iter::once(None).chain(deletes.clone());
    let places = (0..4).flat_map(|at| lines().map(move |line| (at, line)));
    places
        .flat_map(|(at, line)| [0, 127].map(|before| (at, line, before)))
        .map(|(at, line, before)| {
            let add = Step::Holon {
                before,
                edits: vec![Edit::Add {
                    parent: NOTES + before,
                    at,
                }],
                split: false,
                fault: None,
            };
            let delete = line.map(|(line, waits)| Step::Disk { line, waits });
            std::iter::once(add).chain(delete).collect()
        })
        .collect()
}

/// One move makes a parent cycle: `a` gets a line, then moves below it.
fn a_line_moved_below_its_own_line() -> Vec<Step> {
    let holon = |edit| Step::Holon {
        before: 0,
        edits: vec![edit],
        split: false,
        fault: None,
    };
    vec![
        holon(Edit::Add { parent: 0, at: 0 }),
        Step::Settle,
        holon(Edit::BelowItsChild { block: 0 }),
    ]
}

/// Holon moves one line below another, and nothing else happens.
fn one_move() -> Vec<Step> {
    vec![Step::Holon {
        before: 0,
        edits: vec![Edit::Move {
            block: 0,
            to: 0,
            at: 0,
        }],
        split: false,
        fault: None,
    }]
}

/// Holon moves a line into Other while the user deletes a line of its old
/// file: that file keeps a copy of the moved line, and the user deletes the
/// copy. The line stays in Other.
fn a_deleted_copy_of_a_moved_line() -> Vec<Step> {
    vec![
        Step::Holon {
            before: 0,
            edits: vec![Edit::Move {
                block: 1,
                to: 11,
                at: 0,
            }],
            split: false,
            fault: Some((0, ReadFault::Edit(Edit::TogglePage { block: 3 }))),
        },
        Step::Disk {
            line: 2,
            waits: false,
        },
        Step::Settle,
        Step::Disk {
            line: 1,
            waits: false,
        },
    ]
}

/// Holon moves a line below a line of the other file while the user deletes
/// that line there: the moved line stays in a file or leaves the store.
fn a_move_into_a_line_the_user_deletes() -> Vec<Step> {
    let disk = |line, waits| Step::Disk { line, waits };
    vec![
        Step::Holon {
            before: 0,
            edits: vec![Edit::Move {
                block: 0,
                to: 3,
                at: 0,
            }],
            split: false,
            fault: None,
        },
        disk(7, false),
        disk(3, true),
        disk(2, false),
    ]
}

/// The user deletes lines of Notes while Holon moves a line of Other below a
/// line of Notes, and then that line's parent becomes a page: Notes keeps the
/// moved subtree while its page has another file. The user's next edit of
/// Notes is applied, and no file declares a block whose page has another file
/// (WAIT1796). `late` puts the last deletion after the page toggle. Without
/// `moves`, Holon does not move the deleted line or a line above it after the
/// last deletion, so a deleted line the store keeps came back.
fn an_edit_of_a_file_a_moved_subtree_left(late: bool, moves: bool) -> Vec<Step> {
    let disk = |line| Step::Disk { line, waits: true };
    let holon = |before, edits, fault| Step::Holon {
        before,
        edits,
        split: true,
        fault,
    };
    let mut steps = vec![
        disk(8),
        disk(2),
        holon(
            0,
            vec![
                Edit::Move {
                    block: 7,
                    to: 1,
                    at: 0,
                },
                Edit::Move {
                    block: 3,
                    to: 7,
                    at: 0,
                },
                Edit::Add { parent: 8, at: 1 },
            ],
            Some((7, ReadFault::Edit(Edit::TogglePage { block: 6 }))),
        ),
    ];
    let edit = disk(if late { 1 } else { 2 });
    if !late {
        steps.push(edit.clone());
    }
    if moves {
        steps.push(holon(
            0,
            vec![
                Edit::Move {
                    block: 7,
                    to: 9,
                    at: 1,
                },
                Edit::Move {
                    block: 7,
                    to: 4,
                    at: 10,
                },
            ],
            None,
        ));
    }
    steps.push(holon(122, vec![Edit::TogglePage { block: 2 }], None));
    if late {
        steps.push(edit);
    }
    steps
}

/// Holon adds lines to Other while a read fails and its only edit, a
/// deletion, is skipped: the added lines still reach Other's file.
fn lines_added_before_a_skipped_deletion() -> Vec<Step> {
    vec![Step::Holon {
        before: 120,
        edits: vec![Edit::Delete { line: 0 }],
        split: true,
        fault: Some((0, ReadFault::Fails)),
    }]
}

/// A read moves a line Holon added in the same step, before the feed has the
/// line: the feed gets the add before the move, and the file holds the line
/// where the move put it.
fn a_move_of_a_line_the_feed_does_not_have_yet() -> Vec<Step> {
    vec![
        Step::Disk {
            line: 0,
            waits: false,
        },
        Step::Holon {
            before: 120,
            edits: vec![Edit::Add { parent: 0, at: 0 }],
            split: false,
            fault: Some((
                0,
                ReadFault::Edit(Edit::Move {
                    block: 6,
                    to: 0,
                    at: 0,
                }),
            )),
        },
    ]
}

/// Holon moves a line while the user deletes lines of the same file: the
/// move stays (#2050).
fn a_move_while_the_user_deletes_lines() -> Vec<Step> {
    vec![
        Step::Disk {
            line: 0,
            waits: false,
        },
        Step::Settle,
        Step::Disk {
            line: 1,
            waits: false,
        },
        Step::Holon {
            before: 0,
            edits: vec![
                Edit::TogglePage { block: 11 },
                Edit::Delete { line: 2 },
                Edit::Delete { line: 2 },
            ],
            split: false,
            fault: Some((
                0,
                ReadFault::Edit(Edit::Move {
                    block: 3,
                    to: 0,
                    at: 0,
                }),
            )),
        },
        Step::Settle,
        Step::Holon {
            before: 0,
            edits: vec![Edit::TogglePage { block: 4 }],
            split: false,
            fault: None,
        },
    ]
}

/// Holon moves a line with lines below it into the other file while the user
/// deletes a line of its old file: the old file keeps the moved lines (#2052).
fn a_move_out_of_a_file_the_user_edits() -> Vec<Step> {
    let holon = |before, edits| Step::Holon {
        before,
        edits,
        split: false,
        fault: None,
    };
    let disk = Step::Disk {
        line: 0,
        waits: false,
    };
    vec![
        disk.clone(),
        holon(120, vec![Edit::Add { parent: 3, at: 0 }]),
        Step::Settle,
        disk,
        holon(
            0,
            vec![
                Edit::Move {
                    block: 0,
                    to: 2,
                    at: 0,
                },
                Edit::Add { parent: 5, at: 0 },
            ],
        ),
    ]
}

const MOVED_BACK: &str = "Holon moves that the store undid (#2050)";
const OLD_FILE_KEEPS: &str =
    "the old file of a Holon move keeps lines of the moved subtree (#2052)";

/// A fixed case of a known fault passes green, or red on the assertion of
/// that fault only.
fn known_red(card: &str, assertion: &str, result: Result<(), TestCaseError>) {
    if let Err(e) = result {
        let e = e.to_string();
        assert!(
            e.contains(assertion),
            "a red other than the known red of {card}: {e}"
        );
        eprintln!("known red of {card}: {e}");
    }
}

/// The near miss of a deleted new parent: the user deletes the line a block
/// was moved below, the block stays, and a store without the move is red.
#[test]
fn a_deleted_new_parent_overrules_no_move() {
    let line = |n: usize| EntityUri::block(&format!("l{n}"));
    proptest!(|(lines in 2usize..6, block: usize, parent: usize, now in prop::option::of(any::<usize>()))| {
        let block = line(block % lines);
        let parent = line(parent % lines);
        prop_assume!(block != parent);
        let mut moved = HashMap::from([(
            block.clone(),
            Moved { from: page("Notes"), from_page: Some(page("Notes")), to: parent.clone() },
        )]);
        after_disk_deletion(&mut moved, &parent);
        let mut blocks = vec![Block::new_text(page("Notes"), EntityUri::no_parent(), "Notes")];
        blocks[0].set_page(true);
        let under = |n: usize| if line(n % lines) == parent { page("Notes") } else { line(n % lines) };
        blocks.extend(
            (0..lines)
                .map(line)
                .filter(|l| *l != parent && (*l != block || now.is_some()))
                .map(|l| {
                    let up = if l == block { under(now.unwrap()) } else { page("Notes") };
                    Block::new_text(l.clone(), up, l.id())
                }),
        );
        let (back, elsewhere) = lost_moves(&moved, &blocks);
        prop_assert!(!(back.is_empty() && elsewhere.is_empty()), "the check is green on {blocks:?}");
    });
}

/// The near miss of a deleted copy: a deleted line of the file of its own
/// page comes back named, even when a copy of it was reported for that file.
/// Only a reported copy in the file of another page takes no block.
#[test]
fn a_deleted_owner_line_is_no_copy() {
    fn check(owner: bool, here: bool, elsewhere: bool) -> Result<(), TestCaseError> {
        let line = EntityUri::block("b");
        let mut blocks: Vec<Block> = [page("Notes"), page("Other")]
            .into_iter()
            .map(|p| {
                let mut b = Block::new_text(p.clone(), EntityUri::no_parent(), p.id());
                b.set_page(true);
                b
            })
            .collect();
        blocks.push(Block::new_text(line.clone(), page("Other"), "b"));
        let (path, file_page, other) = if owner {
            ("Other.org", page("Other"), "Notes.org")
        } else {
            ("Notes.org", page("Notes"), "Other.org")
        };
        let errors = Errors::default();
        for (reported, at) in [(here, path), (elsewhere, other)] {
            if reported {
                errors
                    .1
                    .lock()
                    .unwrap()
                    .insert((line.to_string(), PathBuf::from(at)));
            }
        }
        let path = PathBuf::from(path);
        let copy = errors.is_copy(&line, &path, Some(&file_page), &blocks);
        let deletion = Deletion {
            line,
            path,
            copy,
            after: 0,
        };
        let named = came_back(&[deletion], |_| true, &HashMap::new());
        let counts = owner || !here;
        prop_assert_eq!(
            named == ["b came back"],
            counts,
            "came back: {:?} for a deletion in the {} file, copy reported here {}, elsewhere {}",
            named,
            if owner { "owner" } else { "other" },
            here,
            elsewhere
        );
        Ok(())
    }
    // All 8 inputs, the near miss (owner, here) first: no random draw adds one.
    for (owner, here, elsewhere) in [true, false]
        .into_iter()
        .flat_map(|o| [true, false].map(|h| (o, h)))
        .flat_map(|(o, h)| [false, true].map(|e| (o, h, e)))
    {
        check(owner, here, elsewhere).unwrap_or_else(|e| panic!("{e}"));
    }
}

/// A deleted copy is held by the file of its page: a line below its store
/// parent there, a page by the file that states it. A fixed-case test, not a
/// PBT: the predicate is pure and these 4 shapes are its whole input space;
/// the orders PBT drives it with random vaults.
#[test]
fn a_deleted_copy_stays_in_the_file_of_its_page() {
    let notes = page("Notes");
    let (b, c) = (EntityUri::block("b"), EntityUri::block("c"));
    let mut notes_block = Block::new_text(notes.clone(), EntityUri::no_parent(), notes.id());
    notes_block.set_page(true);
    let b_block = Block::new_text(b.clone(), notes.clone(), "b");
    let notes_with_b = "#+ID: notes-page\n* b\n:ID: b\n";
    let notes_with_c = format!("{notes_with_b}** c\n:ID: c\n");
    let mut wrong = Vec::new();
    for (case, c_is_page, texts, held) in [
        (
            "line held",
            false,
            vec![(&notes, notes_with_c.clone())],
            true,
        ),
        (
            "line lacking",
            false,
            vec![(&notes, notes_with_b.to_string())],
            false,
        ),
        (
            "page with its file",
            true,
            vec![
                (&notes, notes_with_b.to_string()),
                (&c, "#+ID: c\n".to_string()),
            ],
            true,
        ),
        (
            "page without its file",
            true,
            vec![(&notes, notes_with_b.to_string())],
            false,
        ),
    ] {
        let mut c_block = Block::new_text(c.clone(), b.clone(), "c");
        c_block.set_page(c_is_page);
        let blocks = [notes_block.clone(), b_block.clone(), c_block];
        let files = texts.into_iter().map(|(p, t)| (p.clone(), t)).collect();
        if held_after_copy_deletion(&blocks, &files, &c) != held {
            wrong.push(case);
        }
    }
    assert!(
        wrong.is_empty(),
        "a deleted copy of c is held, or lacks, against its case: {wrong:?}"
    );
}

/// Holon moves a line below a line the user deletes in the other file: the
/// moved line ends in a file or leaves the store, never in neither.
#[test]
fn a_move_into_a_deleted_line_leaves_no_orphan() {
    known_red(
        "#2052",
        OLD_FILE_KEEPS,
        on_a_fresh_rig(&a_move_into_a_line_the_user_deletes()),
    );
}

/// A DUPLICATE disclosure is known only when it is the one disclosure of a
/// refusal whose file is cleared at rest (ORACLE1796).
#[test]
fn a_lifted_slug_refusal_is_its_only_disclosure_of_a_cleared_file() {
    let notes = std::env::temp_dir().join("Notes.org");
    let duplicate = || {
        tracing::error!(
            refused = %notes.display(),
            slug = %"block:e",
            "{DUPLICATE_SLUG}'e' is declared by BOTH Other.org and Notes.org"
        )
    };
    let cleared = || tracing::info!("{CLEARED}{} (the claimant dropped it)", notes.display());
    type Case<'a> = (&'a str, &'a dyn Fn(), &'a [bool]);
    let cases: [Case; 4] = [
        (
            "cleared",
            &|| {
                duplicate();
                cleared();
            },
            &[true],
        ),
        ("not cleared", &duplicate, &[false]),
        (
            "disclosed twice, then cleared",
            &|| {
                duplicate();
                duplicate();
                cleared();
            },
            &[false, false],
        ),
        (
            "cleared, then refused again",
            &|| {
                duplicate();
                cleared();
                duplicate();
            },
            &[false, false],
        ),
    ];
    for (case, events, known) in cases {
        let errors = Errors::default();
        tracing::subscriber::with_default(
            tracing_subscriber::registry().with(errors.clone()),
            events,
        );
        let got: Vec<bool> = (0..errors.0.lock().unwrap().len())
            .map(|n| errors.a_lifted_slug_refusal(n))
            .collect();
        assert_eq!(got, known, "{case}");
    }
}

/// The near misses of the #2052 quarantine: the ERROR counts as known only
/// when its holder file holds a reported copy and the quarantine was lifted,
/// and a file group goes to #2052 only when the deleted copies explain it all.
#[test]
fn a_lifted_copy_quarantine_is_2052_only() {
    let (other, notes) = (PathBuf::from("Other.org"), PathBuf::from("Notes.org"));
    for (copy_at, cleared, known) in [
        (None, true, false),
        (Some(&notes), false, false),
        (Some(&other), true, false),
        (Some(&notes), true, true),
    ] {
        let errors = Errors::default();
        errors.0.lock().unwrap().push("the quarantine".into());
        errors
            .2
            .lock()
            .unwrap()
            .held_by
            .insert(0, (other.clone(), notes.clone()));
        if cleared {
            errors.2.lock().unwrap().cleared.insert(other.clone());
        }
        if let Some(at) = copy_at {
            errors
                .1
                .lock()
                .unwrap()
                .insert(("block:a".into(), at.clone()));
        }
        assert_eq!(
            errors.a_lifted_copy_quarantine(0),
            known,
            "the quarantine with a copy reported at {copy_at:?}, lifted {cleared}"
        );
    }
    let elsewhere = PathBuf::from("Elsewhere.org");
    for (quarantine, holder, known, case) in [
        (false, &notes, false, "the log again with no quarantine"),
        (true, &elsewhere, false, "the log again of another holder"),
        (true, &notes, true, "the log again of the lifted quarantine"),
    ] {
        let errors = Errors::default();
        let mut quarantines = errors.2.lock().unwrap();
        if quarantine {
            quarantines
                .held_by
                .insert(0, (other.clone(), notes.clone()));
        }
        quarantines
            .logged_again
            .insert(1, (other.clone(), holder.clone()));
        quarantines.cleared.insert(other.clone());
        quarantines.cleared.insert(elsewhere.clone());
        drop(quarantines);
        for at in [&notes, &elsewhere] {
            errors
                .1
                .lock()
                .unwrap()
                .insert(("block:a".into(), at.clone()));
        }
        assert_eq!(errors.a_lifted_copy_quarantine(1), known, "{case}");
    }
    let [a, c, d] = ["a", "c", "d"].map(EntityUri::block);
    let errors = Errors::default();
    errors
        .1
        .lock()
        .unwrap()
        .insert((a.to_string(), notes.clone()));
    let store = [Block::new_text(c.clone(), page("Notes"), "c")];
    let gone_copy = |id: &EntityUri| errors.is_deleted_copy(id, &notes, &store);
    assert!(
        !errors.is_deleted_copy(&a, &other, &store),
        "a copy reported for another file: {OLD_FILE_KEEPS}"
    );
    let notes_page = vec![c.clone()];
    let cases = [
        (
            &page("Notes"),
            vec![a.clone(), c.clone()],
            Some(&notes_page),
            true,
            "the copy beside c",
        ),
        (&a, vec![], None, true, "the group below the copy"),
        (
            &page("Notes"),
            vec![d.clone(), c.clone()],
            Some(&notes_page),
            false,
            "(c) a deleted line that is no reported copy",
        ),
        (
            &page("Notes"),
            vec![a.clone(), d.clone(), c.clone()],
            Some(&notes_page),
            false,
            "(d) one more mismatch beside the copy",
        ),
        (
            &a,
            vec![d.clone()],
            None,
            false,
            "(d) a line below the copy that is no copy",
        ),
    ];
    for (parent, lines, want, stale, case) in cases {
        assert_eq!(
            left_by_a_deleted_copy(parent, &lines, want, gone_copy),
            stale,
            "{case}: {OLD_FILE_KEEPS}"
        );
    }
}

/// The near miss of an orphan: a block under a missing parent counts only
/// when no file holds it, and a block under a parent the store has never.
#[test]
fn an_orphan_is_flagged() {
    let notes = || {
        let mut p = Block::new_text(page("Notes"), EntityUri::no_parent(), "Notes");
        p.set_page(true);
        p
    };
    let a = EntityUri::block("a");
    // All 4 inputs: no random draw adds one.
    for (parent_in_store, in_a_file) in [(false, true), (true, false), (true, true), (false, false)]
    {
        let mut blocks = vec![
            notes(),
            Block::new_text(a.clone(), EntityUri::block("e"), "a"),
        ];
        if parent_in_store {
            blocks.push(Block::new_text(EntityUri::block("e"), page("Notes"), "e"));
        }
        let held: HashSet<EntityUri> = in_a_file.then(|| a.clone()).into_iter().collect();
        let named = orphans(&blocks, &held);
        assert_eq!(
            named == ["a under the missing e"],
            !parent_in_store && !in_a_file,
            "{ORPHAN}: {named:?} with the parent in the store {parent_in_store}, a in a file {in_a_file}"
        );
        assert!(named.len() <= 1, "{ORPHAN}: {named:?} names more than a");
    }
}

/// A block that is changed and then deleted, with its rows delivered. No
/// `run()` case reaches this: the Delete edit refuses a block with a row since
/// the last settle.
fn a_changed_then_deleted_block_delivered() -> FedStore {
    let (batches, _deliveries) = futures::channel::mpsc::unbounded();
    let store = FedStore::new(World::default(), batches);
    let x = EntityUri::block("x");
    store
        .world
        .store
        .lock()
        .unwrap()
        .push(Block::new_text(x.clone(), page("Notes"), "x"));
    store.change(&x, |_| {});
    store.change(&x, |blocks| blocks.retain(|b| b.id != x));
    store.deliver();
    store
}

/// The rig self-test of the unsent check: the feed gets the Deleted row too.
#[test]
fn the_feed_misses_no_deleted_row() {
    let store = a_changed_then_deleted_block_delivered();
    let missed = store.unfed(store.next_commit());
    assert!(missed.is_empty(), "{FEED_MISSED}: {missed:?}");
}

/// The rig self-test of the order check: the Deleted row comes after the
/// older row of its block.
#[test]
fn the_feed_gets_a_deleted_row_in_order() {
    let store = a_changed_then_deleted_block_delivered();
    let behind = store.behind.lock().unwrap().clone();
    assert!(behind.is_empty(), "{FEED_BEHIND}: {behind:?}");
}

/// One case on its own rig: its errors, tracing subscriber and runtime are
/// made for it alone, so a case that panics cannot poison the next.
fn on_a_fresh_rig(steps: &[Step]) -> Result<(), TestCaseError> {
    on_a_fresh_rig_running(|errors| async move { run(steps, &errors).await })
}

fn on_a_fresh_rig_running<F: std::future::Future>(body: impl FnOnce(Errors) -> F) -> F::Output {
    let errors = Errors::default();
    let subscriber: tracing::Dispatch = tracing_subscriber::registry().with(errors.clone()).into();
    let _here = tracing::dispatcher::set_default(&subscriber);
    thread_local!(static GUARD: RefCell<Option<tracing::dispatcher::DefaultGuard>> = const { RefCell::new(None) });
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .on_thread_start(move || {
            GUARD.set(Some(tracing::dispatcher::set_default(&subscriber)));
        })
        .build()
        .unwrap();
    runtime.block_on(body(errors))
}

const PLACE_GONE: &str = "RIG: the place of a block the store lost is not reported";

/// The rig self-test of the place of a block that the store loses between the
/// read of its siblings and its place. No `run()` case reaches it: no rig
/// ingest creates a block, so no siblings are read before the place loop.
#[test]
fn the_place_of_a_lost_block_is_reported() {
    let reports = on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        let x = EntityUri::block("x");
        vault
            .store
            .world
            .store
            .lock()
            .unwrap()
            .push(Block::new_text(x.clone(), page("Notes"), "x"));
        *vault.store.lost_at_place.lock().unwrap() = Some(EntityUri::block("d"));
        let path = vault.root.path().canonicalize().unwrap().join("Notes.org");
        let mut text = std::fs::read_to_string(&path).unwrap();
        let first = text.find("\n* ").unwrap() + 1;
        text.insert_str(first, "* x\n:PROPERTIES:\n:ID: x\n:END:\n");
        std::fs::write(&path, text).unwrap();
        let seq = vault.saves.seq.fetch_add(1, Ordering::SeqCst) + 1;
        vault
            .saves
            .tx
            .send(FileChange {
                path,
                kind: FileChangeKind::Modify,
                seq,
            })
            .unwrap();
        vault.settle().await;
        vault
            .shutdown
            .shutdown(Duration::from_secs(10))
            .await
            .unwrap();
        errors.0.lock().unwrap().clone()
    });
    assert!(
        reports
            .iter()
            .any(|r| r.contains("place: block block:d not found")),
        "{PLACE_GONE}: {reports:?}"
    );
}

#[test]
fn a_written_file_holds_only_orders_the_store_had() {
    let panicked = std::thread::spawn(|| on_a_fresh_rig(&[Step::PanicHoldingErrors])).join();
    assert!(panicked.is_err(), "RIG: the self-test case did not panic");
    let clean = std::thread::spawn(|| on_a_fresh_rig(&one_move())).join();
    assert!(
        matches!(clean, Ok(Ok(()))),
        "RIG: a clean case after a case that panicked holding the errors guard fails"
    );
    let cycle =
        on_a_fresh_rig(&a_line_moved_below_its_own_line()).expect_err("a parent cycle is reported");
    assert!(
        cycle.to_string().contains("the write-back reports")
            && cycle.to_string().contains(SUBTREE_TWICE),
        "a parent cycle after one move is a failure, not a race: {cycle}"
    );
    for (case, steps) in [
        ("one_move", one_move()),
        (
            "a_write_as_the_last_step",
            [vec![Step::HoldAStatAcrossRest], one_move()].concat(),
        ),
        (
            "lines_added_before_a_skipped_deletion",
            lines_added_before_a_skipped_deletion(),
        ),
        (
            "a_deleted_copy_of_a_moved_line",
            a_deleted_copy_of_a_moved_line(),
        ),
        (
            "a_move_of_a_line_the_feed_does_not_have_yet",
            a_move_of_a_line_the_feed_does_not_have_yet(),
        ),
        ("r4n", an_edit_of_a_file_a_moved_subtree_left(false, false)),
        ("w5", an_edit_of_a_file_a_moved_subtree_left(true, true)),
    ] {
        on_a_fresh_rig(&steps).unwrap_or_else(|e| panic!("fixed case {case}: {e}"));
    }
    let (r4, cleared) = on_a_fresh_rig_running(|errors| async move {
        let result = run(
            &an_edit_of_a_file_a_moved_subtree_left(false, true),
            &errors,
        )
        .await;
        (result, errors.2.lock().unwrap().cleared.clone())
    });
    r4.unwrap_or_else(|e| panic!("fixed case r4: {e}"));
    assert!(
        cleared.iter().any(|path| path.ends_with("Notes.org")),
        "fixed case r4: the slug refusal of Notes.org is not CLEARED: {cleared:?}"
    );
    known_red(
        "#2050",
        MOVED_BACK,
        on_a_fresh_rig(&a_move_while_the_user_deletes_lines()),
    );
    known_red(
        "#2052",
        OLD_FILE_KEEPS,
        on_a_fresh_rig(&a_move_out_of_a_file_the_user_edits()),
    );
    let failed: Vec<String> = an_added_line_and_a_deleted_one()
        .iter()
        .filter_map(|steps| Some((steps, on_a_fresh_rig(steps).err()?)))
        .map(|(steps, e)| format!("{steps:?}: {e}"))
        .collect();
    assert!(
        failed.is_empty(),
        "{} fixed cases: {}",
        failed.len(),
        failed.join("\n")
    );
    let mut runner = TestRunner::new(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    let known: Mutex<HashMap<&str, usize>> = Mutex::default();
    // After the first other red, the runner only shrinks it.
    let shrinking = std::sync::atomic::AtomicBool::new(false);
    let result = runner.run(
        &prop::collection::vec(step(), 1..12),
        |steps| match on_a_fresh_rig(&steps) {
            Err(e) => match [("#2050", MOVED_BACK), ("#2052", OLD_FILE_KEEPS)]
                .into_iter()
                .find(|(_, k)| e.to_string().contains(k))
            {
                Some((card, _)) => {
                    eprintln!("known red of {card} in a random case: {e}\nits steps: {steps:?}");
                    if !shrinking.load(Ordering::SeqCst) {
                        *known.lock().unwrap().entry(card).or_default() += 1;
                    }
                    Ok(())
                }
                None => {
                    shrinking.store(true, Ordering::SeqCst);
                    Err(e)
                }
            },
            Ok(()) => Ok(()),
        },
    );
    eprintln!(
        "known reds of random cases per card: {:?}",
        known.lock().unwrap()
    );
    result.unwrap_or_else(|e| panic!("{e}"));
}
