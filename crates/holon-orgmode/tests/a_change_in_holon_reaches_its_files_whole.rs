//! Holon writes no sibling order that nobody made, at no moment of a change,
//! and a line the user deletes on disk stays deleted whatever Holon changes
//! around it.
//!
//! The block store feeds the production write-back: the feed, its supervised
//! `home_by` stream, the forwarder and the file loop are the ones a session
//! runs, on a runtime with several threads.
//!
//! Run it with nextest, one process for each test: the counts of the drawn
//! classes and the one held render belong to the process.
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
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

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
use holon_filesystem::WritebackDisclosure;
use holon_filesystem::fs_port::FileMeta;
use holon_filesystem::fs_port::FileStamp;
use holon_filesystem::fs_port::FileSystem;
use holon_filesystem::fs_port::ScannedEntries;
use holon_filesystem::fs_port::SlotBefore;
use holon_filesystem::fs_port::SlotText;
use holon_filesystem::fs_port::StampedRead;
use holon_filesystem::fs_port::WriteBack;
use holon_filesystem::vault_filter::VaultFilter;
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

mod cut_and_pasted;
mod lines_outside_a_copy;
mod pages_between_lines;
mod returned_lines;
mod scans_that_a_rest_asks_for;

/// One sibling group: its parent and its lines from first to last. A page
/// below another page is a file of its own, so it is no line.
type Group = (EntityUri, Vec<EntityUri>);
/// A line whose text or kind Holon changed, with the word Holon typed.
type TypedLine = (EntityUri, Option<String>);

/// What happens at one read that the write-back's stream makes from the store.
#[derive(Debug, Clone)]
enum ReadFault {
    Fails,
    /// The user changes something between this read and the one before it.
    Edit(Edit),
}

/// A row of the store with its commit seq.
type Committed = (u64, Change<StorageEntity>);

/// The blocks of one store state with their parents, in store order.
type Places = Vec<(EntityUri, EntityUri)>;

/// The lines a written user save took out of a file, each with the number of
/// Holon's change of it that the text the user read showed.
type Cuts = HashMap<(PathBuf, EntityUri), Option<u64>>;

fn places(blocks: &[Block]) -> Places {
    blocks
        .iter()
        .map(|b| (b.id.clone(), b.parent_id.clone()))
        .collect()
}

/// A block store whose every change goes to the feed as one row, as the store
/// of a session does.
/// A move by an ingest update: when, the block, its parent before and after.
type IngestMove = (Instant, EntityUri, EntityUri, EntityUri);

/// A Holon change: its time, the block, and the parent when it only gave the
/// block another place there.
type HolonChanged = (Instant, EntityUri, Option<EntityUri>);

/// The file, the user's edit of its text, and where to tell Holon.
type EditInside = (PathBuf, fn(&str) -> String, Arc<NamedSaves>);

type HolonsEdit = fn(&[Block]) -> Edit;

/// The `file` rows and ingest refusals of the store. They live beside the
/// world, so a later session on the same store reads them at its boot.
#[derive(Clone, Default)]
struct FileRows {
    rows: Arc<Mutex<HashMap<EntityUri, holon_filesystem::FileProjection>>>,
    refusals: Arc<Mutex<HashMap<EntityUri, holon_filesystem::sync_ports::IngestRefusal>>>,
    /// The number of rows each boot loaded, in boot order.
    loads: Arc<Mutex<Vec<usize>>>,
    /// The blocks a user file may bring while Holon is stopped. When there are
    /// any, a boot starts with `FedStore::recreate` on.
    arrives: Arc<Mutex<HashSet<EntityUri>>>,
}

/// What a stop of Holon leaves: the vault folder, the blocks and the file rows.
struct StopCopy {
    after: &'static str,
    root: tempfile::TempDir,
    world: World,
    files: FileRows,
}

/// The copies after each step of a rename, until the old Intent is dropped.
struct RenameStops {
    root: PathBuf,
    copies: Vec<StopCopy>,
    ended: bool,
}

fn copy_folder(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_folder(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[derive(Clone)]
struct FedStore {
    world: World,
    files: FileRows,
    rename_stops: Arc<Mutex<Option<RenameStops>>>,
    rows: Arc<Mutex<Vec<Block>>>,
    /// The blocks of every [`Edit::Add`], in order.
    adds: Arc<Mutex<Vec<EntityUri>>>,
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
    elsewhere: Arc<Mutex<Vec<Elsewhere>>>,
    sent: Arc<AtomicU64>,
    /// Every order each group had.
    had: Arc<Mutex<HashSet<Group>>>,
    /// The reads left before the fault.
    fault: Arc<Mutex<Option<(usize, ReadFault)>>>,
    /// The blocks Holon changed since the last settle, with everything above
    /// them, each with the number of its last change.
    touched: Arc<Mutex<HashMap<EntityUri, u64>>>,
    /// The store at the last settle, and after each change since.
    states: Arc<Mutex<Vec<Places>>>,
    /// The blocks that Holon moved a line below since the last settle.
    moved_below: Arc<Mutex<HashSet<EntityUri>>>,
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
    ingest_moves: Arc<Mutex<Vec<IngestMove>>>,
    /// Each block that a Holon move took out of a page, and that did not come
    /// back to it, with the page and the number of the last change of that
    /// move.
    moved_out: Arc<Mutex<HashMap<(EntityUri, EntityUri), u64>>>,
    /// A block the store loses at the next place, before it places anything.
    lost_at_place: Arc<Mutex<Option<EntityUri>>>,
    /// The lines a user save pasted since the last settle: the only blocks a
    /// file may state that the store does not hold.
    pasted: Arc<Mutex<HashSet<EntityUri>>>,
    /// The file each of them was pasted into, and the text of the paste.
    pasted_into: Arc<Mutex<HashMap<EntityUri, (PathBuf, String)>>>,
    /// Holon's last change of each of them when the user began the move.
    pasted_at: Arc<Mutex<HashMap<EntityUri, Option<u64>>>>,
    /// The step the case is at, counted from 0.
    step: Arc<AtomicUsize>,
    /// Per delete: the step, the deleted block, and a block below it that the
    /// store still held. A tree delete would take that block too.
    deleted_over: Arc<Mutex<Vec<(usize, EntityUri, EntityUri)>>>,
    /// A block and a parent: Holon moves the block below the parent right
    /// before the next ingest delete of the block is applied.
    move_before_delete: Arc<Mutex<Option<(EntityUri, EntityUri)>>>,
    /// A block and a line: Holon moves the block below the line right after the
    /// next walk of the page of the line took its answer.
    move_after_read: Arc<Mutex<Option<(EntityUri, EntityUri)>>>,
    /// The times of that walk and of that move.
    moved_after_read: Arc<Mutex<Option<(Instant, Instant)>>>,
    /// Each doc walk of the controller: its time and doc.
    reads: Arc<Mutex<Vec<(Instant, EntityUri)>>>,
    /// Each sibling read of the controller: its time and parent.
    sibling_reads: Arc<Mutex<Vec<(Instant, EntityUri)>>>,
    /// Each `place` and `update` of the controller, in order, with its block.
    order_calls: Arc<Mutex<Vec<(&'static str, EntityUri)>>>,
    /// Each Holon change since the last settle.
    changed_at: Arc<Mutex<Vec<HolonChanged>>>,
    /// Each block an ingest deleted, and the time of its last delete.
    deleted_at: Arc<Mutex<HashMap<EntityUri, Instant>>>,
    /// Each block the store deleted, by its id, and the time of its first
    /// delete.
    gone_at: Arc<Mutex<HashMap<String, Instant>>>,
    /// Each line a user save deleted, and the time of its first such save.
    saved_without: Arc<Mutex<HashMap<EntityUri, Instant>>>,
    /// The last save of the user that deleted each line.
    user_cuts: Arc<Mutex<HashMap<EntityUri, UserCut>>>,
    /// Each line whose text or kind Holon changed, with the word Holon typed.
    edited: Arc<Mutex<Vec<TypedLine>>>,
    /// Each block a written user save took out of a file since rest, with the
    /// number of Holon's change of it that the text the user read showed, none
    /// when Holon had not changed it since rest ([`taken_out`]).
    taken_out: Arc<Mutex<Cuts>>,
    /// Each line a written user save took out of a file, and whether that
    /// save was overruled, as of the last such save.
    cuts: Arc<Mutex<HashMap<(PathBuf, EntityUri), bool>>>,
    /// The rig's own faults inside a product task, which the test reads.
    faults: Arc<Mutex<Vec<String>>>,
    /// A create of a page or a line that the store held earlier
    /// and does not hold now adds it, a page in the product's steps, a line
    /// as a paste. Off: such a create fails.
    recreate: Arc<std::sync::atomic::AtomicBool>,
    /// The words typed so far that no judge missed yet, and their number.
    typed: Arc<Mutex<Vec<Typed>>>,
    words: Arc<AtomicUsize>,
    /// The words of the user that a store text held.
    words_read: Arc<Mutex<HashSet<String>>>,
    /// Every block the store held.
    ever: Arc<Mutex<HashSet<EntityUri>>>,
    /// The pages created again.
    recreated: Arc<Mutex<Vec<EntityUri>>>,
    /// The lines created again.
    lines_back: Arc<Mutex<Vec<EntityUri>>>,
    /// Each create of a line that the store held at the call, and whether the
    /// user had pasted the line since rest.
    creates_of_held: Arc<Mutex<Vec<(EntityUri, bool)>>>,
    /// The last parent of every block the store held.
    last_parent: Arc<Mutex<HashMap<EntityUri, EntityUri>>>,
}

/// A save of the user that deleted a line: its file, and the text of the line
/// that the user read.
#[derive(Debug, Clone)]
struct UserCut {
    file: String,
    read: String,
    at: Instant,
}

/// One move of Holon: where the block stood, and where Holon put it.
#[derive(Debug, Clone)]
struct Moved {
    from: EntityUri,
    from_page: Option<EntityUri>,
    to: EntityUri,
    /// The other parent that a user save put the block below, in a text that
    /// showed this move ([`put_by_the_user`]).
    user_put: Option<EntityUri>,
    /// The number of this Holon change.
    change: u64,
    at: Instant,
}

impl Moved {
    fn of(blocks: &[Block], block: &Block, to: &EntityUri, change: u64) -> Self {
        Self {
            from: block.parent_id.clone(),
            from_page: page_of(blocks, &block.id),
            to: to.clone(),
            user_put: None,
            change,
            at: Instant::now(),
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
    fn stop_copy(&self, root: &Path, after: &'static str) -> StopCopy {
        let copy = tempfile::tempdir().unwrap();
        copy_folder(root, copy.path());
        let world = World::default();
        world
            .store
            .lock()
            .unwrap()
            .clone_from(&self.world.store.lock().unwrap());
        let files = FileRows::default();
        files
            .rows
            .lock()
            .unwrap()
            .clone_from(&self.files.rows.lock().unwrap());
        files
            .refusals
            .lock()
            .unwrap()
            .clone_from(&self.files.refusals.lock().unwrap());
        StopCopy {
            after,
            root: copy,
            world,
            files,
        }
    }

    fn stopped_after(&self, step: &'static str) {
        if let Some(stops) = self.rename_stops.lock().unwrap().as_mut() {
            if !stops.ended {
                let copy = self.stop_copy(&stops.root, step);
                stops.copies.push(copy);
            }
        }
    }

    fn new(
        world: World,
        files: FileRows,
        batches: futures::channel::mpsc::UnboundedSender<BatchWithMetadata<Change<StorageEntity>>>,
    ) -> Self {
        let arrives = files.arrives.lock().unwrap().clone();
        let ever = world
            .store
            .lock()
            .unwrap()
            .iter()
            .map(|b| b.id.clone())
            .chain(arrives.iter().cloned())
            .collect();
        FedStore {
            world,
            files,
            rows: Arc::default(),
            adds: Arc::default(),
            batches,
            commits: Arc::default(),
            unsent: Arc::default(),
            delivered: Arc::default(),
            fed: Arc::default(),
            behind: Arc::default(),
            elsewhere: Arc::default(),
            sent: Arc::default(),
            had: Arc::default(),
            fault: Arc::default(),
            touched: Arc::default(),
            states: Arc::default(),
            moved_below: Arc::default(),
            changes: Arc::default(),
            gone: Arc::default(),
            under_way: Arc::default(),
            turn: Arc::default(),
            moves: Arc::default(),
            moved: Arc::default(),
            ingest_moves: Arc::default(),
            moved_out: Arc::default(),
            lost_at_place: Arc::default(),
            rename_stops: Arc::default(),
            pasted: Arc::default(),
            pasted_into: Arc::default(),
            pasted_at: Arc::default(),
            step: Arc::default(),
            deleted_over: Arc::default(),
            move_before_delete: Arc::default(),
            move_after_read: Arc::default(),
            moved_after_read: Arc::default(),
            reads: Arc::default(),
            sibling_reads: Arc::default(),
            order_calls: Arc::default(),
            changed_at: Arc::default(),
            deleted_at: Arc::default(),
            gone_at: Arc::default(),
            saved_without: Arc::default(),
            user_cuts: Arc::default(),
            edited: Arc::default(),
            taken_out: Arc::default(),
            cuts: Arc::default(),
            faults: Arc::default(),
            recreate: Arc::new(std::sync::atomic::AtomicBool::new(!arrives.is_empty())),
            ever: Arc::new(Mutex::new(ever)),
            recreated: Arc::default(),
            typed: Arc::default(),
            words: Arc::default(),
            words_read: Arc::default(),
            lines_back: Arc::default(),
            creates_of_held: Arc::default(),
            last_parent: Arc::default(),
        }
    }

    /// Record a fault of the rig inside a product task, then panic there.
    fn fault(&self, message: String) -> ! {
        self.faults.lock().unwrap().push(message.clone());
        panic!("{message}");
    }

    /// Fail the case with the rig's faults inside product tasks.
    fn fail_on_faults(&self) {
        let faults = self.faults.lock().unwrap();
        assert!(faults.is_empty(), "{}", faults.join("\n"));
    }

    /// Change the store and queue the row of the block `id` for the feed, in
    /// the order of the store's commits. A block that is in the store neither
    /// before nor after the change gives no row.
    fn change(&self, id: &EntityUri, change: impl FnOnce(&mut Vec<Block>)) {
        let mut blocks = self.world.store.lock().unwrap();
        let held = blocks.iter().any(|b| b.id == *id);
        change(&mut blocks);
        self.ever
            .lock()
            .unwrap()
            .extend(blocks.iter().map(|b| b.id.clone()));
        self.last_parent
            .lock()
            .unwrap()
            .extend(blocks.iter().map(|b| (b.id.clone(), b.parent_id.clone())));
        self.had.lock().unwrap().extend(groups(&blocks));
        let words = blocks.iter().flat_map(|b| b.content.split_whitespace());
        let of_the_user = words.filter(|w| w.starts_with(USER_WORD));
        self.words_read
            .lock()
            .unwrap()
            .extend(of_the_user.map(str::to_string));
        self.states.lock().unwrap().push(places(&blocks));
        self.under_way.lock().unwrap().insert(id.clone());
        let row = match blocks.iter().find(|b| b.id == *id) {
            None if !held => return,
            Some(block) => Change::Updated {
                id: id.to_string(),
                data: self.row(block),
                origin: origin(),
            },
            None => {
                let mut gone_at = self.gone_at.lock().unwrap();
                gone_at.entry(id.to_string()).or_insert_with(Instant::now);
                Change::Deleted {
                    id: id.to_string(),
                    origin: origin(),
                }
            }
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

    /// Whether the feed, which has applied `applied` batches, has every row.
    /// Then none is under way.
    fn rows_ended(&self, applied: u64) -> bool {
        // A change queues its row under this lock.
        let _blocks = self.world.store.lock().unwrap();
        let unsent = self.unsent.lock().unwrap();
        let ended = unsent.is_empty() && applied >= self.sent.load(Ordering::SeqCst);
        if ended {
            self.under_way.lock().unwrap().clear();
        }
        ended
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
        self.touch_in(blocks, id, None);
    }

    /// [`Self::touch`], for a change that only gives the block another place
    /// below its parent `among`.
    fn touch_in(&self, blocks: &[Block], id: &EntityUri, among: Option<&EntityUri>) {
        self.changed_at
            .lock()
            .unwrap()
            .push((Instant::now(), id.clone(), among.cloned()));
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

    /// Forget the states before the present one.
    fn settled(&self) {
        let blocks = self.world.store.lock().unwrap();
        *self.states.lock().unwrap() = vec![places(&blocks)];
        self.moved_below.lock().unwrap().clear();
    }

    /// Whether `line` is net-moved in every store state, and in some, that a
    /// save from a `read` of its siblings can meet: the states from `since` on
    /// that hold it below the same parent.
    fn net_moved(&self, (parent, read): &Group, line: &EntityUri, since: usize) -> [bool; 2] {
        let mut orders: Vec<Vec<EntityUri>> = self.states.lock().unwrap()[since..]
            .iter()
            .filter(|state| state.contains(&(line.clone(), parent.clone())))
            .map(|state| {
                let below = state.iter().filter(|(_, above)| above == parent);
                let known = below.filter(|(id, _)| read.contains(id));
                known.map(|(id, _)| id.clone()).collect()
            })
            .collect();
        orders.dedup();
        let moved: Vec<bool> = orders
            .iter()
            .map(|now| moved_among(read, now).contains(line))
            .collect();
        [
            !moved.is_empty() && moved.iter().all(|m| *m),
            moved.contains(&true),
        ]
    }

    fn blocks(&self) -> Vec<Block> {
        self.world.store.lock().unwrap().clone()
    }

    /// The Holon changes of `below`, the deleted `line` and what is below it,
    /// that came before its delete. Each has the last read before the delete
    /// that answers its kind: the children of the parent for another place
    /// there, else the walk of `page`.
    fn answered(
        &self,
        line: &EntityUri,
        below: &HashSet<EntityUri>,
        page: Option<&EntityUri>,
    ) -> Vec<Answered> {
        let Some(deleted) = self.deleted_at.lock().unwrap().get(line).copied() else {
            return Vec::new();
        };
        let walks = self.reads.lock().unwrap();
        let sibling_reads = self.sibling_reads.lock().unwrap();
        self.changed_at
            .lock()
            .unwrap()
            .iter()
            .filter(|(at, id, _)| *at < deleted && below.contains(id))
            .map(|(changed, _, among)| {
                let (reads, of) = match among {
                    Some(parent) => (&sibling_reads, Some(parent)),
                    None => (&walks, page),
                };
                let answers = reads
                    .iter()
                    .filter(|(at, id)| *at < deleted && Some(id) == of);
                Answered {
                    deleted,
                    changed: *changed,
                    read: answers.map(|(at, _)| *at).max(),
                }
            })
            .collect()
    }

    /// [`unsaved_change`] of `line` in the store of `blocks`, for the text of
    /// the file `path`.
    fn unsaved(&self, text: &str, blocks: &[Block], line: &EntityUri, path: &Path) -> Unsaved {
        let moved = self.moved.lock().unwrap();
        let touched = self.touched.lock().unwrap();
        let taken_out = taken_out_of(&self.taken_out.lock().unwrap(), &canonical(path));
        let unsaved = unsaved_change(text, blocks, &touched, &moved, line, &taken_out, false);
        let without = unsaved_change(text, blocks, &touched, &moved, line, &HashMap::new(), false);
        if unsaved != without {
            drew(FREED_BY_TAKEOUT);
        }
        let own_paste = deletes_own_paste(
            text,
            &canonical(path),
            line,
            self.pasted_into
                .lock()
                .unwrap()
                .get(line)
                .map(|(into, _)| into),
            self.pasted_at.lock().unwrap().get(line).copied(),
            &self.taken_out.lock().unwrap(),
            touched.get(line).copied(),
        );
        let judged = unsaved_change(text, blocks, &touched, &moved, line, &taken_out, own_paste);
        if judged != unsaved {
            drew(DELETED_WHERE_PASTED);
            eprintln!("RIG: {DELETED_WHERE_PASTED}: {}", line.id());
        }
        judged
    }

    /// The user begins to move `line` as `text` into the file `into`.
    fn user_pastes(&self, line: &EntityUri, into: &Path, text: &str) {
        let seen = self.touched.lock().unwrap().get(line).copied();
        self.pasted_at.lock().unwrap().insert(line.clone(), seen);
        let paste = (canonical(into), text.to_string());
        self.pasted_into.lock().unwrap().insert(line.clone(), paste);
    }

    /// The Holon edit that moves `block` below `to`, first among its siblings.
    fn move_as_holon(&self, block: &EntityUri, to: &EntityUri) {
        let blocks = self.blocks();
        let index = |fits: &dyn Fn(&Block) -> bool, id: &EntityUri| {
            let mut fitting: Vec<&EntityUri> =
                blocks.iter().filter(|b| fits(b)).map(|b| &b.id).collect();
            fitting.sort();
            fitting
                .iter()
                .position(|b| *b == id)
                .expect("the block fits")
        };
        let moved = blocks
            .iter()
            .find(|b| b.id == *block)
            .expect("the block is in the store");
        let under = below(&blocks, block);
        let fits = |b: &Block| !under.contains(&b.id) && (b.is_page() || !moved.is_page());
        let edit = Edit::Move {
            block: index(&|b| !seeded(b), block),
            to: index(&fits, to),
            at: 0,
        };
        assert_eq!(
            self.edit(&edit),
            1,
            "RIG: the forced move {edit:?} moved nothing"
        );
        assert_eq!(
            self.world.block(block).map(|b| b.parent_id),
            Some(to.clone()),
            "RIG: the forced move put {block} elsewhere"
        );
        self.deliver();
    }

    /// A new word of `side`.
    fn word(&self, side: &str) -> String {
        format!("{side}{}", self.words.fetch_add(1, Ordering::SeqCst))
    }

    fn typed(&self, word: String, line: EntityUri) {
        let at = Instant::now();
        self.typed.lock().unwrap().push(Typed { word, line, at });
    }

    /// Holon types a word at the end of `line`, its row queued for the feed.
    fn type_in(&self, line: &EntityUri) {
        let blocks = self.blocks();
        self.touch(&blocks, line);
        let word = self.word("holon");
        self.typed(word.clone(), line.clone());
        let typed = (line.clone(), Some(word.clone()));
        self.edited.lock().unwrap().push(typed);
        self.change(line, |blocks| {
            let held = blocks.iter_mut().find(|b| b.id == *line).unwrap();
            held.content = format!("{} {word}", held.content);
        });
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
                self.adds.lock().unwrap().push(id.clone());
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
                let among = (to.id == block.parent_id).then_some(&to.id);
                for moved in &below {
                    self.touch_in(&blocks, moved, among);
                }
                if among.is_none() {
                    // A block that comes below a line changes that line's
                    // subtree.
                    self.changed_at
                        .lock()
                        .unwrap()
                        .push((Instant::now(), to.id.clone(), None));
                }
                let (id, is_page) = (block.id.clone(), block.is_page());
                self.moves.fetch_add(1, Ordering::SeqCst);
                self.moved.lock().unwrap().insert(
                    id.clone(),
                    Moved::of(&blocks, &block, &to.id, self.changes.load(Ordering::SeqCst)),
                );
                self.moved_below.lock().unwrap().insert(to.id.clone());
                self.change(&id, |blocks| {
                    blocks.retain(|b| b.id != id);
                    let mut block = block;
                    block.parent_id = to.id.clone();
                    place(blocks, block, *at);
                });
                let (from, into) = (page_of(&blocks, &id), page_of(&self.blocks(), &id));
                if from != into {
                    let mut out = self.moved_out.lock().unwrap();
                    let change = self.changes.load(Ordering::SeqCst);
                    for moved in below.iter().filter(|_| !is_page) {
                        into.iter().for_each(|page| {
                            out.remove(&(moved.clone(), page.clone()));
                        });
                        from.iter().for_each(|page| {
                            out.insert((moved.clone(), page.clone()), change);
                        });
                    }
                }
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
                self.moved.lock().unwrap().insert(
                    block.id.clone(),
                    Moved::of(
                        &blocks,
                        &block,
                        &child.id,
                        self.changes.load(Ordering::SeqCst),
                    ),
                );
                self.moved_below.lock().unwrap().insert(child.id.clone());
                self.change(&block.id, |blocks| {
                    let held = blocks.iter_mut().find(|b| b.id == block.id).unwrap();
                    held.parent_id = child.id.clone();
                });
                1
            }
            Edit::Type { .. } => {
                let Some(line) = picked(&blocks, edit) else {
                    return 0;
                };
                self.type_in(&line.id);
                1
            }
            Edit::Delete { line } => {
                let Some(gone) = nth(*line, &|b| deletable(b, &blocks)) else {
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
                let changed = (toggled.id.clone(), None);
                self.edited.lock().unwrap().push(changed);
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

fn children_of(blocks: &[Block], parent: &EntityUri) -> Vec<EntityUri> {
    blocks
        .iter()
        .filter(|b| b.parent_id == *parent)
        .map(|b| b.id.clone())
        .collect()
}

/// The blocks of both orders that are net-moved: not every longest common order
/// holds them, so without such a block the longest is as long. Of two that
/// changed places, nobody can say which one moved.
fn moved_among(before: &[EntityUri], now: &[EntityUri]) -> HashSet<EntityUri> {
    let both: Vec<(&EntityUri, usize)> = before
        .iter()
        .filter_map(|id| Some((id, now.iter().position(|n| n == id)?)))
        .collect();
    if both.iter().map(|(_, at)| at).is_sorted() {
        return HashSet::new();
    }
    let longest_without = |left_out: Option<usize>| {
        // The longest common order that ends at each block.
        let mut ending = vec![0; both.len()];
        for i in (0..both.len()).filter(|i| Some(*i) != left_out) {
            let above = (0..i).filter(|j| both[*j].1 < both[i].1);
            ending[i] = 1 + above.map(|j| ending[j]).max().unwrap_or(0);
        }
        ending.into_iter().max()
    };
    let longest = longest_without(None);
    (0..both.len())
        .filter(|i| longest_without(Some(*i)) == longest)
        .map(|i| both[i].0.clone())
        .collect()
}

/// The block that the move, page toggle or typing `edit` takes in `blocks`.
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
        Edit::Type { line } => nth_fitting(blocks, *line, &|b| !b.is_page()),
        other => panic!("RIG: {other:?} picks no block to move, toggle or type in"),
    }
}

/// `edit` with the index that takes `line`; none when it cannot take it.
fn aimed(edit: &Edit, blocks: &[Block], line: &EntityUri) -> Option<Edit> {
    (0..blocks.len()).find_map(|n| {
        let mut edit = edit.clone();
        let (Edit::Add { parent: at, .. }
        | Edit::Move { block: at, .. }
        | Edit::Delete { line: at }
        | Edit::TogglePage { block: at }
        | Edit::Type { line: at }
        | Edit::BelowItsChild { block: at }) = &mut edit;
        *at = n;
        let taken = match &edit {
            Edit::Add { .. } => nth_fitting(blocks, n, &|_| true),
            Edit::Delete { .. } => nth_fitting(blocks, n, &|b| deletable(b, blocks)),
            _ => picked(blocks, &edit),
        };
        (taken?.id == *line).then_some(edit)
    })
}

/// Whether [`Edit::Delete`] can take `block`.
fn deletable(block: &Block, blocks: &[Block]) -> bool {
    !seeded(block) && blocks.iter().all(|c| c.parent_id != block.id)
}

fn origin() -> ChangeOrigin {
    ChangeOrigin::Local {
        operation_id: None,
        trace_id: None,
    }
}

/// The Intent records of open writes in the vault's state dir.
fn intents(root: &Path) -> Vec<String> {
    match std::fs::read_dir(root.join(".holon/bases")) {
        Ok(dir) => dir
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".intent"))
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => panic!("RIG: read .holon/bases: {e}"),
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
        let call = ("place", id.clone());
        self.order_calls.lock().unwrap().push(call);
        let lost = self.lost_at_place.lock().unwrap().take();
        if let Some(lost) = lost {
            self.change(&lost, |blocks| blocks.retain(|b| b.id != lost));
            self.deliver();
        }
        let mut found = true;
        self.change(id, |blocks| {
            found = blocks.iter().any(|b| b.id == *id);
            if found {
                relocate(blocks, id, parent, after);
            }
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
        let children = self.world.children(parent).await;
        self.sibling_reads
            .lock()
            .unwrap()
            .push((Instant::now(), parent.clone()));
        children
    }
    async fn create_in_tree(
        &self,
        parent: &EntityUri,
        _: Option<&EntityUri>,
        id: &EntityUri,
        content: holon_api::BlockContent,
        properties: &HashMap<String, Value>,
        edges: &holon_api::BlockEdges,
    ) -> OrderingResult<bool> {
        let back = self.recreate.load(Ordering::SeqCst)
            && self.world.block(id).is_none()
            && self.ever.lock().unwrap().contains(id);
        if back {
            self.lines_back.lock().unwrap().push(id.clone());
        }
        let pasted = self.pasted.lock().unwrap().contains(id);
        let held = self.world.block(id).is_some();
        if held {
            let create = (id.clone(), pasted);
            self.creates_of_held.lock().unwrap().push(create);
        }
        if back || (pasted && !held) {
            if self.world.block(parent).is_none() {
                self.fault(format!(
                    "a line comes back below a parent the store does not hold: {id} below {parent}"
                ));
            }
            let mut block =
                Block::new_text(id.clone(), parent.clone(), content.as_text().unwrap_or(""));
            block.properties = properties.clone();
            edges.apply_to(&mut block);
            self.change(id, |blocks| blocks.push(block));
            self.deliver();
            return Ok(false);
        }
        if self.world.block(id).is_none() {
            self.fault(format!(
                "no file states a block the store does not hold: {id} below {parent}"
            ));
        }
        Ok(false)
    }
    async fn update_in_tree(&self, params: StorageEntity) -> OrderingResult<()> {
        let id = params_id(&params);
        let uri = |key: &str| {
            let value = params.get(key).and_then(Value::as_string);
            value.map(|uri| EntityUri::parse(uri).expect("a block uri"))
        };
        let parent = uri("parent_id");
        let after = uri(holon_api::POSITION_AFTER_BLOCK_ID_PARAM);
        let call = ("update", id.clone());
        self.order_calls.lock().unwrap().push(call);
        let page_at_root = |p: &EntityUri| {
            *p == EntityUri::no_parent() && self.world.block(&id).is_some_and(|b| b.is_page())
        };
        if let Some(parent) = parent
            .as_ref()
            .filter(|p| self.world.block(p).is_none() && !page_at_root(p))
        {
            self.fault(format!(
                "a line moves below a parent the store does not hold: {id} below {parent}"
            ));
        }
        self.world.update_in_tree(params).await?;
        let mut answer = Ok(());
        {
            let _turn = self.turn.lock().unwrap();
            self.change(&id, |blocks| {
                let at = blocks.iter().find(|b| b.id == id);
                let (Some(named), Some(at)) = (parent, at) else {
                    return;
                };
                let real = after.as_ref().map(|after| {
                    let after = blocks.iter().find(|b| b.id == *after);
                    after.map(|b| b.parent_id.clone())
                });
                // Like the Loro store: a predecessor alone gives the place, and
                // none before the block means the first child.
                let into = real.clone().flatten().unwrap_or_else(|| named.clone());
                let siblings = blocks.iter().filter(|b| b.parent_id == into);
                let before = siblings.map(|b| &b.id).take_while(|b| **b != id).last();
                let moves = at.parent_id != into || before != after.as_ref();
                if real == Some(None) {
                    answer = Err("the predecessor is not in the store");
                } else if moves && below(blocks, &id).contains(&into) {
                    answer = Err("the place is below the block itself");
                }
                if let (Some(after), Some(real)) = (&after, real) {
                    if real.as_ref() != Some(&named) {
                        self.elsewhere.lock().unwrap().push(Elsewhere {
                            id: id.clone(),
                            named,
                            after: after.clone(),
                            real,
                            refused: answer.is_err(),
                        });
                    }
                }
                if moves && answer.is_ok() {
                    let from = at.parent_id.clone();
                    relocate(blocks, &id, &into, after.as_ref());
                    let mv = (Instant::now(), id.clone(), from, into.clone());
                    self.ingest_moves.lock().unwrap().push(mv);
                }
            });
        }
        self.deliver();
        answer.map_err(|why| format!("update of {id}: {why}").into())
    }
    async fn delete_in_tree(&self, params: StorageEntity) -> OrderingResult<()> {
        let id = params_id(&params);
        let forced = self
            .move_before_delete
            .lock()
            .unwrap()
            .take_if(|(block, _)| *block == id);
        if let Some((block, to)) = forced {
            self.move_as_holon(&block, &to);
        }
        {
            let _turn = self.turn.lock().unwrap();
            self.change(&id, |blocks| {
                let step = self.step.load(Ordering::SeqCst);
                let mut over = self.deleted_over.lock().unwrap();
                for left in below(blocks, &id).into_iter().filter(|b| *b != id) {
                    over.push((step, id.clone(), left));
                }
                blocks.retain(|b| b.id != id);
                self.deleted_at
                    .lock()
                    .unwrap()
                    .insert(id.clone(), Instant::now());
            });
        }
        self.deliver();
        Ok(())
    }
}

const PREDECESSOR_ELSEWHERE: &str =
    "Holon named a parent, and the block went below the other parent of the named predecessor";

/// An ingest update that named a predecessor `after` which is not below the
/// `named` parent: it is below `real`, or not in the store.
#[derive(Debug, Clone, PartialEq)]
struct Elsewhere {
    id: EntityUri,
    named: EntityUri,
    after: EntityUri,
    real: Option<EntityUri>,
    /// Holon got an error, and the block did not move.
    refused: bool,
}

/// A Holon change of a line that an ingest deleted later, and the read that
/// answered the ingest for it.
struct Answered {
    deleted: Instant,
    changed: Instant,
    read: Option<Instant>,
}

impl std::fmt::Debug for Answered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "changed {:?} and read {:?} before the delete",
            self.deleted - self.changed,
            self.read.map(|read| self.deleted - read)
        )
    }
}

/// Whether each Holon change came after the read that answers it. One change
/// before its read, or without a read, is a fault of the ingest.
fn all_after_their_reads(changes: &[Answered]) -> bool {
    !changes.is_empty()
        && changes
            .iter()
            .all(|c| c.read.is_some_and(|read| read < c.changed))
}

/// Put the block `id` below `parent`, after `after` or first.
fn relocate(
    blocks: &mut Vec<Block>,
    id: &EntityUri,
    parent: &EntityUri,
    after: Option<&EntityUri>,
) {
    let slot = blocks.iter().position(|b| b.id == *id).expect("the block");
    let mut block = blocks.remove(slot);
    block.parent_id = parent.clone();
    let before = |after: &EntityUri| blocks.iter().position(|b| b.id == *after);
    // `scripts/org-sync-series.py` reads both names.
    let slot = after.map_or(0, |after| {
        before(after).unwrap_or_else(|| panic!("the block before: put {id} after {after}")) + 1
    });
    blocks.insert(slot, block);
}

fn params_id(params: &StorageEntity) -> EntityUri {
    let id = params.get("id").and_then(Value::as_string).expect("an id");
    EntityUri::parse(id).expect("a block uri")
}

#[async_trait]
impl BlockReader for FedStore {
    async fn get_blocks(&self, doc_id: &EntityUri) -> anyhow::Result<Vec<Block>> {
        let blocks = self.blocks();
        let read = Instant::now();
        self.reads.lock().unwrap().push((read, doc_id.clone()));
        let forced = self
            .move_after_read
            .lock()
            .unwrap()
            .take_if(|(_, line)| page_of(&blocks, line).as_ref() == Some(doc_id));
        if let Some((block, line)) = forced {
            self.move_as_holon(&block, &line);
            *self.moved_after_read.lock().unwrap() = Some((read, Instant::now()));
        }
        Ok(lines_of(&blocks, doc_id))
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
    async fn load_file_projections(
        &self,
    ) -> anyhow::Result<Vec<(EntityUri, holon_filesystem::FileProjection)>> {
        let rows: Vec<_> = self
            .files
            .rows
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        self.files.loads.lock().unwrap().push(rows.len());
        Ok(rows)
    }
    async fn persist_file_projection(
        &self,
        file: &EntityUri,
        _: &str,
        _: &str,
        projection: &holon_filesystem::FileProjection,
    ) -> anyhow::Result<()> {
        let mut rows = self.files.rows.lock().unwrap();
        projection.take_page_from(rows.values_mut());
        rows.insert(file.clone(), projection.clone());
        drop(rows);
        self.stopped_after("row");
        Ok(())
    }
    async fn record_file_hash(
        &self,
        file: &EntityUri,
        hash: &str,
        base_hash: &str,
    ) -> anyhow::Result<()> {
        let mut rows = self.files.rows.lock().unwrap();
        let row = rows
            .get_mut(file)
            .ok_or_else(|| anyhow::anyhow!("RIG store: no file row {file}"))?;
        row.content_hash = hash.to_string();
        row.base_hash = base_hash.to_string();
        row.exchange_inode = None;
        Ok(())
    }
    async fn load_ingest_refusals(
        &self,
    ) -> anyhow::Result<Vec<(EntityUri, holon_filesystem::sync_ports::IngestRefusal)>> {
        Ok(self
            .files
            .refusals
            .lock()
            .unwrap()
            .clone()
            .into_iter()
            .collect())
    }
    async fn record_ingest_refusal(
        &self,
        file: &EntityUri,
        _: &str,
        _: &str,
        refusal: &holon_filesystem::sync_ports::IngestRefusal,
    ) -> anyhow::Result<()> {
        self.files
            .refusals
            .lock()
            .unwrap()
            .insert(file.clone(), refusal.clone());
        Ok(())
    }
    async fn clear_ingest_refusal(&self, file: &EntityUri) -> anyhow::Result<()> {
        self.files.refusals.lock().unwrap().remove(file);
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
    /// The steps of `LoroDocumentManager::create`: the block, its tags, its
    /// properties, one store change each.
    async fn create(&self, doc: Block) -> anyhow::Result<Block> {
        let id = doc.id.clone();
        let again = self.recreate.load(Ordering::SeqCst)
            && self.world.block(&id).is_none()
            && self.ever.lock().unwrap().contains(&id);
        if !again {
            self.fault(format!(
                "every page is in the store, and the file sync creates {doc:?}"
            ));
        }
        self.recreated.lock().unwrap().push(id.clone());
        let mut bare = doc.clone();
        bare.tags = Default::default();
        bare.properties = Default::default();
        self.change(&id, |blocks| blocks.push(bare));
        self.deliver();
        self.change(&id, |blocks| {
            let held = blocks.iter_mut().find(|b| b.id == id).expect("the page");
            held.tags = doc.tags.clone();
        });
        self.deliver();
        if !doc.properties.is_empty() {
            self.change(&id, |blocks| {
                let held = blocks.iter_mut().find(|b| b.id == id).expect("the page");
                held.properties = doc.properties.clone();
            });
            self.deliver();
        }
        Ok(self.world.block(&id).expect("the created page"))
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

/// Every file below `root`.
fn all_files_in(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut folders = vec![root.canonicalize().unwrap()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else {
                found.push(path);
            }
        }
    }
    found
}

/// The page files below `root` by the page they state, and apart the conflict
/// copies, which the product's discovery skips too.
fn files_in(root: &Path) -> (HashMap<EntityUri, PathBuf>, Vec<PathBuf>) {
    let mut found = HashMap::new();
    let mut copies = Vec::new();
    for path in all_files_in(root) {
        if holon_core::conflict_copy::is_conflict_copy(&path) {
            copies.push(path);
        } else if path.extension().is_some_and(|ext| ext == "org") {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            if let Some((page, _)) = groups_in(&text).first() {
                found.insert(page.clone(), path);
            }
        }
    }
    (found, copies)
}

/// Where the heading of `line` starts in `text`, and its text up to the next
/// heading.
fn line_text<'t>(text: &'t str, line: &EntityUri) -> (usize, &'t str) {
    let drawer = format!(":ID: {}\n", line.id());
    let at = text
        .find(&drawer)
        .unwrap_or_else(|| panic!("RIG: the file does not hold the line {line}: {text}"));
    let start = text[..at].rfind("\n*").map(|i| i + 1).expect("a heading");
    let end = text[at..].find("\n*").map_or(text.len(), |i| at + i + 1);
    (start, &text[start..end])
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

/// The hold of one read of Holon, by a line of its file.
#[derive(Debug, Clone, Default, PartialEq)]
enum LastCut {
    #[default]
    Off,
    /// Holon's next read of the file without the line waits, or with `shown`
    /// its next stamped read with the line: an ingest reads the file stamped,
    /// the checks before it do not.
    Armed {
        path: PathBuf,
        line: EntityUri,
        shown: bool,
        /// The rig records the cut after that read, not before it.
        read_first: bool,
    },
    /// Holon has done that read, and waits.
    Read,
}

/// Who read a file text or put it on disk.
#[derive(Debug, Clone, Copy, PartialEq)]
enum By {
    HolonRead,
    HolonWrite,
    /// By [`FileSystem::write_if_unchanged`].
    HolonReplace,
    User,
}

/// A text of a file, and the call that read it or put it on disk.
#[derive(Debug, Clone)]
struct FileText {
    by: By,
    text: String,
    /// The number of Holon changes before a read, or after a write.
    change: u64,
    started: Instant,
    ended: Instant,
    /// Whether the file held the text right after the call.
    stayed: bool,
}

impl FileText {
    fn holds(&self, id: &EntityUri) -> bool {
        ids_in(&self.text).contains(id)
    }
}

/// Whether `id` stayed in the file of `texts` over the Holon move with the
/// number `moved` that took it out of the file's page: the last text before
/// the move held it, each text since then too, and Holon read one of them
/// after the move and `reported` the copy.
fn stayed_over_a_move(reported: bool, texts: &[FileText], moved: u64, id: &EntityUri) -> bool {
    let on_disk = |t: &&FileText| t.by != By::HolonRead;
    let (before, after): (Vec<&FileText>, Vec<&FileText>) =
        texts.iter().filter(on_disk).partition(|t| t.change < moved);
    reported
        && before.last().is_some_and(|t| t.holds(id))
        && after.iter().all(|t| t.holds(id))
        && texts
            .iter()
            .any(|t| t.by == By::HolonRead && t.change >= moved && t.holds(id))
}

/// Whether Holon replaced the last user save of `left` without a read of it:
/// a write by [`FileSystem::write_if_unchanged`] began before the save ended
/// and removed the text. Such a write compared the file with the text before
/// the save, so its check came before the save.
fn replaced_unread(texts: &[FileText], left: &str) -> bool {
    let Some(at) = texts
        .iter()
        .rposition(|t| t.by == By::User && t.text == left)
    else {
        return false;
    };
    let save = &texts[at];
    let read = |t: &FileText| t.by == By::HolonRead && t.text == left && t.ended > save.started;
    !texts.iter().any(read)
        && texts.iter().any(|t| {
            t.by == By::HolonReplace
                && t.text != left
                && t.started < save.ended
                && save.started < t.ended
                && if t.ended < save.ended {
                    !save.stayed
                } else {
                    t.stayed
                }
        })
}

/// The disk, which names every group of a written file that the store never
/// had.
struct WatchedWrites {
    inner: RealFileSystem,
    had: Arc<Mutex<HashSet<Group>>>,
    invented: Arc<Mutex<Vec<String>>>,
    /// The orders in `invented` of writes that did not land and left no file,
    /// with the page after the write when the write call changed it.
    not_landed: Mutex<Vec<(String, Option<Vec<u8>>)>>,
    writes: AtomicU64,
    /// The writes of org files that are done.
    written: AtomicU64,
    errors: Errors,
    world: World,
    /// The bytes Holon last wrote to each file, by its canonical path.
    last: Mutex<HashMap<PathBuf, String>>,
    /// The reads, renames and removes of a file.
    reads: AtomicU64,
    /// Holon's writes over a file while it was refused.
    over_refused: Mutex<Vec<String>>,
    /// Holon's writes of each file since the user last saved it.
    since_save: Mutex<HashMap<PathBuf, u64>>,
    /// The hold of a [`Step::DeletedAtItsLastPlace`].
    last_cut: Mutex<LastCut>,
    /// Set at rest: each call then records its kind, path and calling place.
    idle: std::sync::atomic::AtomicBool,
    idle_calls: Mutex<Vec<String>>,
    /// The next file Holon writes gets its next stat held until rest begins.
    hold_stat: std::sync::atomic::AtomicBool,
    /// While set, each file call of a poll pass waits.
    poll_held: std::sync::atomic::AtomicBool,
    /// The poll calls that wait at the gate now.
    poll_parked: AtomicU64,
    held_path: Mutex<Option<PathBuf>>,
    stat_held: std::sync::atomic::AtomicBool,
    /// 1: the next remove of an Intent in a file deletion fails; 2: it failed.
    intent_drop_fault: AtomicU64,
    /// Set: each write of a merge base fails.
    refuses_bases: std::sync::atomic::AtomicBool,
    rest_begins: std::sync::atomic::AtomicBool,
    /// When each discovery pass began its scan.
    discoveries: Mutex<Vec<tokio::time::Instant>>,
    /// From this entry of `discoveries` on, a discovery pass waits at the
    /// begin of its scan.
    hold_scans_from: std::sync::atomic::AtomicUsize,
    /// The file calls that started and did not return yet.
    in_flight: AtomicU64,
    /// A user save that lands right after Holon's next write of its file, and
    /// where to tell Holon.
    save_inside_write: Mutex<Option<(Saved, Arc<NamedSaves>)>>,
    /// A user save that reads the file right after Holon's next
    /// write of it, before Holon reads it back, and saves `edit` of that text.
    edit_inside_write: Mutex<Option<EditInside>>,
    edited_inside: Mutex<Option<(String, String)>>,
    /// Holon's edit right after the armed save, before the watcher
    /// hears of the save.
    holon_after_save: Mutex<Option<HolonsEdit>>,
    after_save_at: Mutex<Option<Instant>>,
    /// The armed save lands right before Holon's write of its file
    /// instead, over the text that Holon's render started from.
    save_before_write: std::sync::atomic::AtomicBool,
    /// When the armed save landed before a write that then wrote nothing.
    save_kept_at: Mutex<Option<Instant>>,
    stopped_writes: Mutex<Option<StoppedWrites>>,
    /// The user renames the file of the armed save right after
    /// Holon reads it back; the watcher reports the rename, not the save.
    rename_after_read_back: Mutex<Option<(PathBuf, PathBuf, Arc<NamedSaves>)>>,
    /// The file whose reads fail after Holon read back the armed save, until
    /// the session stops.
    stop_after_read_back: Mutex<Option<HeldReads>>,
    /// Weak, because the loop ends when the last strong one drops.
    passes: OnceLock<Weak<OrgSyncIdleSignal>>,
    /// The file whose next replace by Holon lands and returns an error; whether
    /// it did. The armed save lands at Holon's next read, over Holon's text.
    write_loses_its_answer: Mutex<Option<(PathBuf, bool)>>,
    /// A second file whose disk read by the write-back net is
    /// still in its retry backoff. Every other look at the file is answered.
    held_too: Mutex<Option<PathBuf>>,
    ingest_gate: Mutex<IngestGate>,
    /// A poll's stat of this path gets this answer, as if no
    /// poll looked at the path since. The loop runs on, unlike at the gate.
    stat_before: Mutex<Option<(PathBuf, FileMeta)>>,
    store: FedStore,
    saved_inside: Mutex<Option<SavedInside>>,
    /// Holon's writes of each file.
    holon_writes: Mutex<HashMap<PathBuf, u64>>,
    /// The number of Holon's writes of each file at Holon's last read of it.
    read_back: Mutex<HashMap<PathBuf, u64>>,
    /// Every text of each org file, in the order the calls ended.
    texts: Mutex<HashMap<PathBuf, Vec<FileText>>>,
}

/// Holon's writes of `file` over the text that is on disk do not land.
struct StoppedWrites {
    file: PathBuf,
    /// Such a write fails, else it waits.
    fails: bool,
    tried: bool,
}

/// The reads of `file` that fail from the read-back of the armed save on.
struct HeldReads {
    file: PathBuf,
    /// The tick of the loop at the armed save, which lands inside the pass that
    /// writes the file.
    saved: Option<u64>,
    read_back: bool,
    /// The tick of the loop at the last failed read.
    failed: Option<u64>,
}

impl HeldReads {
    fn failed_in_a_later_pass(&self) -> bool {
        self.failed > self.saved
    }
}

/// The user's save that landed right after a Holon write, with the store at
/// that moment.
struct SavedInside {
    saved: Saved,
    blocks: Vec<Block>,
    unsaved: Unsaved,
    /// The number of the store state the save landed in.
    since: usize,
}

/// Holds Holon's reads of a file from the user save that takes the line `from`
/// out of it until the user save that deletes the line `until` from it is on
/// disk.
struct IngestHold {
    from: EntityUri,
    until: EntityUri,
    at: HoldAt,
}

#[derive(Debug, PartialEq)]
enum HoldAt {
    Armed,
    Holds(PathBuf),
    Ended,
}

impl IngestHold {
    /// The user is about to save `path` without `line`.
    fn before_save(&mut self, path: &Path, line: &EntityUri) {
        if self.at == HoldAt::Armed && *line == self.from {
            self.at = HoldAt::Holds(path.to_path_buf());
        }
    }

    /// The user's save of `path` without `line` is on disk.
    fn after_save(&mut self, path: &Path, line: &EntityUri) {
        if self.holds(path) && *line == self.until {
            self.at = HoldAt::Ended;
        }
    }

    fn holds(&self, path: &Path) -> bool {
        matches!(&self.at, HoldAt::Holds(held) if held == path)
    }
}

/// The hold of a case, and per file the reads that passed it and did not
/// return yet.
#[derive(Default)]
struct IngestGate {
    hold: Option<IngestHold>,
    passed: HashMap<PathBuf, usize>,
    waited: usize,
}

/// One read that passed the [`IngestGate`], until it drops.
struct Passed<'a>(&'a Mutex<IngestGate>, PathBuf);

impl Drop for Passed<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap().passed.get_mut(&self.1).unwrap() -= 1;
    }
}

/// One file call in flight, until it drops.
struct InFlight<'a>(&'a AtomicU64);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl WatchedWrites {
    /// A call on the org file `path` ended that read or wrote `text`.
    fn seen(&self, path: &Path, by: By, text: &str, change: u64, started: Instant) {
        if path.extension().is_none_or(|e| e != "org") {
            return;
        }
        let ended = Instant::now();
        let stayed = by == By::HolonRead
            || std::fs::read_to_string(path).is_ok_and(|on_disk| on_disk == text);
        let seen = FileText {
            by,
            text: text.to_string(),
            change,
            started,
            ended,
            stayed,
        };
        let mut texts = self.texts.lock().unwrap();
        texts.entry(canonical(path)).or_default().push(seen);
    }

    fn changes(&self) -> u64 {
        self.store.changes.load(Ordering::SeqCst)
    }

    /// Holon read `text` from `path`: wait while a [`LastCut`] holds it.
    async fn hold_after_the_cut(&self, path: &Path, text: &str, stamped: bool) {
        {
            let mut cut = self.last_cut.lock().unwrap();
            let LastCut::Armed {
                path: of,
                line,
                shown,
                ..
            } = &*cut
            else {
                return;
            };
            if *of != canonical(path)
                || ids_in(text).contains(line) != *shown
                || (*shown && !stamped)
            {
                return;
            }
            *cut = LastCut::Read;
        }
        while *self.last_cut.lock().unwrap() == LastCut::Read {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    fn wrote(&self, path: &Path, contents: &[u8], by: By, started: Instant) {
        let text = String::from_utf8(contents.to_vec()).unwrap();
        self.seen(path, by, &text, self.changes(), started);
        let path = canonical(path);
        if path.extension().is_some_and(|e| e == "org") {
            self.written.fetch_add(1, Ordering::SeqCst);
        }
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
        if let Some(writes) = self.since_save.lock().unwrap().get_mut(&path) {
            *writes += 1;
        }
        *self
            .holon_writes
            .lock()
            .unwrap()
            .entry(path.clone())
            .or_default() += 1;
        let mut armed = self.save_inside_write.lock().unwrap();
        if armed
            .as_ref()
            .is_some_and(|(saved, _)| canonical(&saved.path) == path)
        {
            let (mut saved, saves) = armed.take().unwrap();
            let at = saved.path.clone();
            let turn = self.store.turn.lock().unwrap();
            saved.copies =
                self.errors
                    .other_copies(&saved.line, &at, &saved.text, &self.store.blocks());
            let started = Instant::now();
            std::fs::write(&at, &saved.left).unwrap();
            self.seen(&at, By::User, &saved.left, self.changes(), started);
            let blocks = self.store.blocks();
            *self.saved_inside.lock().unwrap() = Some(SavedInside {
                unsaved: self.store.unsaved(&saved.text, &blocks, &saved.line, &at),
                since: self.store.states.lock().unwrap().len() - 1,
                saved,
                blocks,
            });
            drop(turn);
            self.since_save.lock().unwrap().insert(path.clone(), 0);
            let _ = saves.send(at, FileChangeKind::Modify);
        }
        drop(armed);
        let answer_is_lost = self.answer_is_lost(&path);
        let mut armed = self.edit_inside_write.lock().unwrap();
        if armed
            .as_ref()
            .is_some_and(|(at, _, _)| !answer_is_lost && canonical(at) == path)
        {
            let (at, edit, saves) = armed.take().unwrap();
            let read = self.user_edits(&at, edit);
            if read != text {
                self.store.faults.lock().unwrap().push(format!(
                    "RIG: the file holds Holon's text at the hold: {read:?} != {text:?}"
                ));
            }
            self.holon_edits_after_the_save();
            let renamed = self
                .rename_after_read_back
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|(from, _, _)| canonical(from) == path);
            if !renamed {
                let _ = saves.send(at, FileChangeKind::Modify);
            }
        }
        drop(armed);
        self.last.lock().unwrap().insert(path, text);
    }

    /// The user saves `edit` of the text at `at`, which is returned.
    fn user_edits(&self, at: &Path, edit: fn(&str) -> String) -> String {
        let read = std::fs::read_to_string(at).unwrap();
        let saved = edit(&read);
        let started = Instant::now();
        std::fs::write(at, &saved).unwrap();
        self.seen(at, By::User, &saved, self.changes(), started);
        self.since_save.lock().unwrap().insert(canonical(at), 0);
        *self.edited_inside.lock().unwrap() = Some((read.clone(), saved));
        if let Some(held) = self.stop_after_read_back.lock().unwrap().as_mut() {
            held.saved = Some(self.tick_of_the_loop());
        }
        read
    }

    /// Waits or fails while [`StoppedWrites`] names `path`. A write over a text
    /// other than `expected` goes on, because it does not land.
    async fn pass_stopped_writes(&self, path: &Path, expected: &FileStamp) -> std::io::Result<()> {
        let file = canonical(path);
        let stopped = |tries: bool| {
            let mut stopped = self.stopped_writes.lock().unwrap();
            let stopped = stopped.as_mut().filter(|s| s.file == file)?;
            stopped.tried |= tries;
            Some(stopped.fails)
        };
        if stopped(false).is_none() || self.inner.read_stamped(path).await?.stamp != *expected {
            return Ok(());
        }
        while let Some(fails) = stopped(true) {
            if fails {
                return Err(std::io::Error::other("RIG: the disk takes no write"));
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        Ok(())
    }

    fn holon_edits_after_the_save(&self) {
        let Some(after) = self.holon_after_save.lock().unwrap().take() else {
            return;
        };
        let edit = after(&self.store.blocks());
        let changed = self.store.edit(&edit);
        if changed != 1 {
            self.store.faults.lock().unwrap().push(format!(
                "RIG: Holon's edit after the save changed {changed} blocks"
            ));
        }
        self.store.deliver();
        *self.after_save_at.lock().unwrap() = Some(Instant::now());
    }

    /// The armed save when it lands before Holon's write of `path`.
    fn user_saves_before_the_write(&self, path: &Path) -> Option<(PathBuf, Arc<NamedSaves>)> {
        if !self.save_before_write.load(Ordering::SeqCst) {
            return None;
        }
        let mut armed = self.edit_inside_write.lock().unwrap();
        armed
            .as_ref()
            .filter(|(at, _, _)| canonical(at) == canonical(path))?;
        let (at, edit, saves) = armed.take().unwrap();
        self.user_edits(&at, edit);
        Some((at, saves))
    }

    fn holon_writes_of(&self, path: &Path) -> u64 {
        self.holon_writes
            .lock()
            .unwrap()
            .get(&canonical(path))
            .copied()
            .unwrap_or_default()
    }

    fn read_back_of(&self, path: &Path) -> u64 {
        self.read_back
            .lock()
            .unwrap()
            .get(&canonical(path))
            .copied()
            .unwrap_or_default()
    }

    fn user_renames_after_read_back(&self, path: &Path) {
        if self.edited_inside.lock().unwrap().is_none() {
            return;
        }
        let mut armed = self.rename_after_read_back.lock().unwrap();
        if !armed
            .as_ref()
            .is_some_and(|(from, _, _)| canonical(from) == canonical(path))
        {
            return;
        }
        let (from, to, saves) = armed.take().unwrap();
        std::fs::rename(&from, &to).unwrap();
        let _ = saves.send(to, FileChangeKind::Rename { from });
    }

    /// Each call that gives Holon the text of `path` waits here while the
    /// file is held, whoever makes it: the watcher, a poll pass, a discovery
    /// scan or a write that exchanges the file.
    async fn pass_ingest_gate(&self, path: &Path) -> Option<Passed<'_>> {
        if path.extension().is_none_or(|e| e != "org") {
            return None;
        }
        // A file without a folder has no text to give.
        let folder = std::fs::canonicalize(path.parent()?).ok()?;
        let path = folder.join(path.file_name()?);
        let mut waits = false;
        loop {
            {
                let mut gate = self.ingest_gate.lock().unwrap();
                if !gate.hold.as_ref().is_some_and(|hold| hold.holds(&path)) {
                    *gate.passed.entry(path.clone()).or_default() += 1;
                    return Some(Passed(&self.ingest_gate, path));
                }
                gate.waited += usize::from(!waits);
                waits = true;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// The user is about to save `path` without `line`. When that starts the
    /// hold, no read of the file that began before it is still under way.
    async fn hold_before_save(&self, path: &Path, line: &EntityUri) {
        let path = canonical(path);
        {
            let mut gate = self.ingest_gate.lock().unwrap();
            let Some(hold) = gate.hold.as_mut() else {
                return;
            };
            hold.before_save(&path, line);
            if !hold.holds(&path) {
                return;
            }
        }
        let started = Instant::now();
        while self
            .ingest_gate
            .lock()
            .unwrap()
            .passed
            .get(&path)
            .is_some_and(|passed| *passed > 0)
        {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "RIG: a read of {} does not return",
                path.display()
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// The user's save of `path` without `line` is on disk.
    fn hold_after_save(&self, path: &Path, line: &EntityUri) {
        if let Some(hold) = self.ingest_gate.lock().unwrap().hold.as_mut() {
            hold.after_save(&canonical(path), line);
        }
    }

    /// Red when a hold of the case did not start, or its save did not end it.
    fn hold_ended(&self) {
        let gate = self.ingest_gate.lock().unwrap();
        if let Some(hold) = &gate.hold {
            assert_eq!(
                hold.at,
                HoldAt::Ended,
                "RIG: the hold from the save without {} to the save without {}",
                hold.from,
                hold.until
            );
            eprintln!("RIG: the hold ended, {} calls waited", gate.waited);
        }
    }

    async fn poll_gate(&self) {
        if !self.poll_held.load(Ordering::SeqCst)
            || !std::backtrace::Backtrace::force_capture()
                .to_string()
                .contains("poll_tracked_files")
        {
            return;
        }
        self.poll_parked.fetch_add(1, Ordering::SeqCst);
        while self.poll_held.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        self.poll_parked.fetch_sub(1, Ordering::SeqCst);
    }

    /// Whether the write landed, and the answer that Holon gets.
    async fn write_back(
        &self,
        path: &Path,
        expected: &FileStamp,
        contents: &[u8],
    ) -> (bool, std::io::Result<WriteBack>) {
        if let Err(e) = self.pass_stopped_writes(path, expected).await {
            return (false, Err(e));
        }
        let started = Instant::now();
        let saved = self.user_saves_before_the_write(path);
        let written = self
            .inner
            .write_if_unchanged(path, expected, contents)
            .await;
        let landed = matches!(written, Ok(WriteBack::Written));
        let written = match written {
            Ok(written) => written,
            Err(e) => return (false, Err(e)),
        };
        if let Some((at, saves)) = saved {
            if matches!(written, WriteBack::Changed) {
                *self.save_kept_at.lock().unwrap() = Some(started);
            }
            self.holon_edits_after_the_save();
            let _ = saves.send(at, FileChangeKind::Modify);
        }
        if matches!(written, WriteBack::Written) {
            let lost = self.lose_the_answer(path);
            self.wrote(path, contents, By::HolonReplace, started);
            if lost {
                let lost = std::io::Error::other("RIG: the write landed, its answer is lost");
                return (true, Err(lost));
            }
        }
        (landed, Ok(written))
    }

    /// Marks an armed answer of Holon's write of `path` as lost, once per arm.
    fn lose_the_answer(&self, path: &Path) -> bool {
        match self.write_loses_its_answer.lock().unwrap().as_mut() {
            Some((file, lost @ false)) if *file == canonical(path) => {
                *lost = true;
                true
            }
            _ => false,
        }
    }

    fn answer_is_lost(&self, path: &Path) -> bool {
        matches!(
            self.write_loses_its_answer.lock().unwrap().as_ref(),
            Some((file, true)) if *file == canonical(path)
        )
    }

    /// At Holon's first read of `path` after the lost answer, the user saves
    /// over Holon's text, and Holon makes its edit after it.
    fn user_saves_after_the_lost_answer(&self, path: &Path) {
        if !self.answer_is_lost(path) {
            return;
        }
        self.write_loses_its_answer.lock().unwrap().take();
        let save = self.edit_inside_write.lock().unwrap().take();
        let (at, edit, saves) = save.expect("RIG: a lost answer needs an armed save");
        self.user_edits(&at, edit);
        self.holon_edits_after_the_save();
        let _ = saves.send(at, FileChangeKind::Modify);
        self.read_back_done(path);
    }

    /// A read of the file that `stop_after_read_back` arms fails once Holon
    /// read the armed save back.
    fn read_stops(&self, path: &Path) -> std::io::Result<()> {
        self.user_saves_after_the_lost_answer(path);
        let held_too = self.held_too.lock().unwrap().clone();
        if held_too.is_some_and(|armed| armed == canonical(path)) && net_reads_the_disk() {
            return Err(std::io::Error::other(
                "RIG: the disk read waits for its retry",
            ));
        }
        let mut armed = self.stop_after_read_back.lock().unwrap();
        match armed.as_mut() {
            Some(held) if held.read_back && held.file == canonical(path) => {
                held.failed = Some(self.tick_of_the_loop());
                Err(std::io::Error::other("RIG: Holon stops before the ingest"))
            }
            _ => Ok(()),
        }
    }

    fn tick_of_the_loop(&self) -> u64 {
        let passes = self.passes.get().and_then(Weak::upgrade);
        passes.expect("RIG: the session runs").current_tick()
    }

    fn read_back_done(&self, path: &Path) {
        if self.edited_inside.lock().unwrap().is_none() {
            return;
        }
        if let Some(held) = self.stop_after_read_back.lock().unwrap().as_mut() {
            if held.file == canonical(path) {
                held.read_back = true;
            }
        }
    }

    fn holon_read(&self, path: &Path) {
        // A read of no file reads no write back.
        if !path.exists() {
            return;
        }
        let writes = self.holon_writes_of(path);
        self.read_back
            .lock()
            .unwrap()
            .insert(canonical(path), writes);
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

    /// The call, and the orders that nobody made in `contents`. They count as
    /// red unless [`Self::ended`] finds no trace of the write on the disk.
    fn check(&self, path: &Path, contents: &[u8]) -> (Option<InFlight<'_>>, Vec<String>) {
        if path.extension().is_none_or(|ext| ext != "org") {
            return (None, Vec::new());
        }
        self.writes.fetch_add(1, Ordering::SeqCst);
        let call = self.note("write", path);
        let text = std::str::from_utf8(contents).unwrap();
        let blocks = self.world.store.lock().unwrap().clone();
        let had = self.had.lock().unwrap();
        let texts = self.texts.lock().unwrap();
        let mut invented = Vec::new();
        for (parent, lines) in self.errors.without_copies(path, text, &blocks) {
            let group = (parent.clone(), lines.clone());
            if !had.contains(&group)
                && !stood_in_the_file_it_copies(&canonical(path), &group, &texts)
            {
                let mut orders: Vec<_> = had
                    .iter()
                    .filter(|g| g.0 == parent)
                    .map(|g| names(&g.1))
                    .collect();
                orders.sort();
                invented.push(format!(
                    "{} held {} below {}, and the store had {orders:?}",
                    path.file_name().unwrap().to_string_lossy(),
                    names(&lines),
                    parent.id()
                ));
            }
        }
        self.invented.lock().unwrap().extend(invented.clone());
        (Some(call), invented)
    }

    /// The write of `path` with the orders `invented` ended and did not land,
    /// and `before` is what [`holons_files`] gave at its start. The disk says
    /// if it left a trace, whatever Holon answered.
    fn ended(&self, path: &Path, before: &HashMap<PathBuf, Vec<u8>>, invented: Vec<String>) {
        let page = canonical(path);
        let after = holons_files(path);
        let changed = |at: &PathBuf| after.get(at) != before.get(at);
        let staged = after.keys().any(|at| *at != page && changed(at));
        if staged {
            return;
        }
        let left = after.get(&page).filter(|_| changed(&page)).cloned();
        let mut not_landed = self.not_landed.lock().unwrap();
        not_landed.extend(invented.into_iter().map(|order| (order, left.clone())));
    }

    /// The orders that nobody made and that a write brought to the disk. Call
    /// it when each save of the user is recorded: a page that changed during a
    /// write that did not land holds a text of the user, else it is a trace.
    fn invented_on_disk(&self) -> Vec<String> {
        let mut counted = self.invented.lock().unwrap().clone();
        let texts = self.texts.lock().unwrap();
        let of_the_user = |page: &Vec<u8>| {
            let mut all = texts.values().flatten();
            all.any(|t| t.by == By::User && t.text.as_bytes() == page.as_slice())
        };
        for (order, page) in self.not_landed.lock().unwrap().iter() {
            if page.as_ref().is_none_or(of_the_user) {
                let at = counted.iter().position(|o| o == order);
                counted.remove(at.expect("RIG: the check counted the order"));
                drew(NOT_LANDED);
                eprintln!("RIG: {NOT_LANDED}: {order}");
            }
        }
        counted
    }
}

/// The bytes at `path`, and of each file that Holon stages beside it.
fn holons_files(path: &Path) -> HashMap<PathBuf, Vec<u8>> {
    let page = canonical(path);
    let staged = format!(
        ".{}.holon-tmp-",
        page.file_name().unwrap().to_string_lossy()
    );
    let entries = std::fs::read_dir(page.parent().unwrap()).unwrap();
    entries
        .map(|entry| entry.unwrap())
        .filter(|e| e.path() == page || e.file_name().to_string_lossy().starts_with(&staged))
        .filter_map(|entry| match std::fs::read(entry.path()) {
            // The user renames or removes the page meanwhile.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            read => Some((entry.path(), read.unwrap())),
        })
        .collect()
}

/// Whether `copy` is a conflict copy of a file that stated `group` in one of
/// its `texts`.
fn stood_in_the_file_it_copies(
    copy: &Path,
    group: &Group,
    texts: &HashMap<PathBuf, Vec<FileText>>,
) -> bool {
    texts.iter().any(|(path, texts)| {
        holon_core::conflict_copy::is_copy_of(copy, path)
            && texts.iter().any(|t| groups_in(&t.text).contains(group))
    })
}

/// The read runs in the disk read of the write-back net: `read_if_present`,
/// called by an effect of `writeback.rs`, called by the net's effect runner.
/// The names of async functions are not in the backtrace, their files are.
fn net_reads_the_disk() -> bool {
    let trace = std::backtrace::Backtrace::force_capture().to_string();
    let files: Vec<&str> = trace
        .lines()
        .filter(|l| l.contains("holon-filesystem/src"))
        .map(|l| l.rsplit('/').next().unwrap().split(':').next().unwrap())
        .take(3)
        .collect();
    files == ["file_sync_controller.rs", "writeback.rs", "writeback.rs"]
}

/// `path` with its folder resolved, so the paths the write-back logs and the
/// rig's paths compare equal. Holon can remove the folder of its last page at
/// any time, then the folder above it is resolved.
fn canonical(path: &Path) -> PathBuf {
    let folder = path.parent().expect("a vault file has a folder");
    match std::fs::canonicalize(folder) {
        Ok(folder) => folder,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => canonical(folder),
        Err(e) => panic!("RIG: resolve the folder of {}: {e}", path.display()),
    }
    .join(path.file_name().expect("a vault file has a name"))
}

/// The same path before and after its folders go. One input, so not a PBT.
#[test]
fn a_path_is_the_same_when_its_folder_is_gone() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("Notes/Sub/d.org");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let there = canonical(&file);
    std::fs::remove_dir(root.path().join("Notes/Sub")).unwrap();
    assert_eq!(canonical(&file), there);
    std::fs::remove_dir(root.path().join("Notes")).unwrap();
    assert_eq!(canonical(&file), there);
}

/// The blocks the file text states: its page and its lines.
fn ids_in(text: &str) -> Vec<EntityUri> {
    groups_in(text).into_iter().map(|(id, _)| id).collect()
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
        self.poll_gate().await;
        let _passed = self.pass_ingest_gate(path).await;
        let _call = self.note("read", path);
        self.read_stops(path)?;
        self.holon_read(path);
        let (change, started) = (self.changes(), Instant::now());
        let text = self.inner.read_to_string(path).await?;
        self.seen(path, By::HolonRead, &text, change, started);
        self.hold_after_the_cut(path, &text, false).await;
        self.user_renames_after_read_back(path);
        self.read_back_done(path);
        Ok(text)
    }
    async fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        self.poll_gate().await;
        let _passed = self.pass_ingest_gate(path).await;
        let _call = self.note("read", path);
        self.read_stops(path)?;
        self.holon_read(path);
        let (change, started) = (self.changes(), Instant::now());
        let bytes = self.inner.read(path).await?;
        self.seen(
            path,
            By::HolonRead,
            &String::from_utf8_lossy(&bytes),
            change,
            started,
        );
        self.user_renames_after_read_back(path);
        self.read_back_done(path);
        Ok(bytes)
    }
    async fn read_stamped(&self, path: &Path) -> std::io::Result<StampedRead> {
        self.poll_gate().await;
        let _passed = self.pass_ingest_gate(path).await;
        let _call = self.note("read", path);
        self.read_stops(path)?;
        self.holon_read(path);
        let (change, started) = (self.changes(), Instant::now());
        let read = self.inner.read_stamped(path).await?;
        if let Some(text) = &read.content {
            self.seen(path, By::HolonRead, text, change, started);
            self.hold_after_the_cut(path, text, true).await;
        }
        self.user_renames_after_read_back(path);
        self.read_back_done(path);
        Ok(read)
    }
    async fn write(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        let _call = self.check(path, contents);
        let started = Instant::now();
        if self.refuses_bases.load(Ordering::SeqCst)
            && path.extension().is_none()
            && path.parent().and_then(|d| d.file_name()) == Some("bases".as_ref())
        {
            return Err(std::io::Error::other("RIG: the base cannot be stored"));
        }
        self.inner.write(path, contents).await?;
        self.wrote(path, contents, By::HolonWrite, started);
        if path.parent().and_then(|d| d.file_name()) == Some("bases".as_ref()) {
            self.store.stopped_after(match path.extension() {
                Some(_) => "Intent",
                None => "base",
            });
        }
        Ok(())
    }
    async fn write_new(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        let _call = self.check(path, contents);
        let started = Instant::now();
        self.inner.write_new(path, contents).await?;
        self.wrote(path, contents, By::HolonWrite, started);
        Ok(())
    }
    async fn write_swapping(
        &self,
        path: &Path,
        contents: &[u8],
        slot: SlotBefore,
    ) -> std::io::Result<Option<String>> {
        let _passed = self.pass_ingest_gate(path).await;
        let _call = self.check(path, contents);
        let started = Instant::now();
        let before = self.inner.write_swapping(path, contents, slot).await?;
        self.wrote(path, contents, By::HolonWrite, started);
        Ok(before)
    }
    async fn write_if_unchanged(
        &self,
        path: &Path,
        expected: &FileStamp,
        contents: &[u8],
    ) -> std::io::Result<WriteBack> {
        let (_call, invented) = self.check(path, contents);
        let before = (!invented.is_empty()).then(|| holons_files(path));
        let (landed, answer) = self.write_back(path, expected, contents).await;
        // A user save right after a write that landed may be on the disk by
        // now.
        if let Some(before) = before.filter(|_| !landed) {
            self.ended(path, &before, invented);
        }
        answer
    }
    async fn remove(&self, path: &Path) -> std::io::Result<()> {
        let _call = self.note("remove", path);
        if path.extension().is_some_and(|e| e == "intent")
            && self.intent_drop_fault.load(Ordering::SeqCst) == 1
            && std::backtrace::Backtrace::force_capture()
                .to_string()
                .contains("on_file_deleted")
            && self
                .intent_drop_fault
                .compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            return Err(std::io::Error::other(
                "RIG: the remove of the Intent fails once",
            ));
        }
        self.inner.remove(path).await?;
        if path.extension().is_some_and(|e| e == "intent") {
            self.store.stopped_after("drop of an Intent");
            if let Some(stops) = self.store.rename_stops.lock().unwrap().as_mut() {
                stops.ended = true;
            }
        }
        Ok(())
    }
    async fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        let _call = self.note("rename", from);
        let from = canonical(from);
        self.inner.rename(&from, to).await?;
        let mut last = self.last.lock().unwrap();
        if let Some(text) = last.remove(&from) {
            last.insert(canonical(to), text);
        }
        let mut texts = self.texts.lock().unwrap();
        if let Some(moved) = texts.remove(&from) {
            texts.insert(canonical(to), moved);
        }
        Ok(())
    }
    async fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.inner.create_dir_all(path).await
    }
    async fn scan_directory(&self, root: &Path) -> std::io::Result<ScannedEntries> {
        if std::backtrace::Backtrace::force_capture()
            .to_string()
            .contains("poll_new_files")
        {
            let now = tokio::time::Instant::now();
            let scan = {
                let mut discoveries = self.discoveries.lock().unwrap();
                discoveries.push(now);
                discoveries.len() - 1
            };
            while scan >= self.hold_scans_from.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        self.inner.scan_directory(root).await
    }
    async fn metadata(&self, path: &Path) -> std::io::Result<FileMeta> {
        self.poll_gate().await;
        let held = self.held_path.lock().unwrap().as_deref() == Some(&canonical(path));
        if held && !self.stat_held.swap(true, Ordering::SeqCst) {
            while !self.rest_begins.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        if let Some((stale, meta)) = self.stat_before.lock().unwrap().as_ref() {
            if *stale == canonical(path)
                && std::backtrace::Backtrace::force_capture()
                    .to_string()
                    .contains("poll_tracked_files")
            {
                return Ok(*meta);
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
    /// The filter the product's watcher builds on the resolved root.
    filter: VaultFilter,
    /// The store's rig faults.
    faults: Arc<Mutex<Vec<String>>>,
}

impl NamedSaves {
    /// Report a change of the user. A path the watcher would refuse is a rig
    /// fault and is not sent, because then the case does not reach Holon as
    /// it says.
    fn send(&self, path: PathBuf, kind: FileChangeKind) -> Result<usize, String> {
        let from = match &kind {
            FileChangeKind::Rename { from } => Some(from.as_path()),
            _ => None,
        };
        for side in std::iter::once(path.as_path()).chain(from) {
            if let Some(refusal) = self.filter.refusal(side) {
                let fault = format!(
                    "RIG: the watcher refuses the event path {}: {refusal}",
                    side.display()
                );
                self.faults.lock().unwrap().push(fault.clone());
                return Err(fault);
            }
        }
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let shown = path.display().to_string();
        self.tx
            .send(FileChange { path, kind, seq })
            .map_err(|e| format!("RIG: no receiver of the change of {shown}: {e}"))
    }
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
    /// Holon types a word at the end of a line.
    Type {
        line: usize,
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
    /// Edits that the feed gets with the next [`Step::Holon`]: until then no
    /// file shows them. For fixed cases.
    HolonUnfed(Vec<Edit>),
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
    /// [`Vault::delete_at_the_last_place`]. For fixed cases.
    DeletedAtItsLastPlace {
        read_first: bool,
    },
    /// The next render of the file waits until the next [`Step::Settle`], and a
    /// later [`Step::UserMoveOf`] waits for that render. For fixed cases: a
    /// hold that no render reached is red.
    HoldRender(&'static str),
    /// Holon moves the block below the parent, and the case goes on when files
    /// and store agree. The judges still know the move, unlike after
    /// [`Step::Settle`]. For fixed cases.
    HolonMoveAtRest {
        block: &'static str,
        to: &'static str,
    },
    /// An ingest deletes the block, which stands below the line, for no reason.
    /// For rig self-tests.
    IngestDeletes {
        block: &'static str,
        below: &'static str,
    },
    /// The store text of the block becomes its id again, for no reason, and the
    /// feed gets the row only when `fed`. For rig self-tests.
    TextGoes {
        block: &'static str,
        fed: bool,
    },
    /// Holon moves the block below the parent right before the next ingest
    /// delete of the block is applied.
    MoveBeforeIngestDelete {
        block: &'static str,
        to: &'static str,
    },
    /// Holon moves a block or makes it a page, `edit`, and the user deletes the
    /// line `line` of the file that held the block, in `order`.
    Race {
        order: RaceOrder,
        edit: Edit,
        line: usize,
    },
    /// The user types a word at the end of a line of a file, at once or after
    /// Holon wrote a file, and Holon types in the same line as `holon` says.
    Type {
        line: usize,
        waits: bool,
        holon: HolonTypes,
    },
    /// The user types a word in the line `line` of a file when `types`, Holon
    /// changes that line as `edit` says after `wait` ms, and the user renames
    /// the file `renames` ms later.
    Crossing {
        line: usize,
        types: bool,
        edit: Edit,
        wait: u64,
        renames: Option<u64>,
    },
    /// The user saves the file `file` with a new line that Holon cannot read,
    /// and goes on as `then` says after `wait` ms.
    Unreadable {
        file: usize,
        then: Then,
        wait: u64,
    },
    /// The user cuts the line `line` without lines below it from its file and
    /// pastes it as a top line of another file `to`, in two saves: the paste
    /// first when `paste_first`.
    UserMove {
        line: usize,
        to: usize,
        paste_first: bool,
    },
    /// A [`Step::Disk`] of the line `block`, right after `start` came. For
    /// fixed cases: the case fails when no file holds the line as a leaf.
    DiskOf {
        block: &'static str,
        waits: bool,
        start: Start,
    },
    /// A [`Step::UserMove`] of the line `block` into the file of the page `to`,
    /// right after `start` came. For fixed cases: the case fails when no file
    /// holds the line as a leaf or the page has no file.
    UserMoveOf {
        block: &'static str,
        to: &'static str,
        paste_first: bool,
        start: Start,
    },
    /// Holon reads nothing of the file from the user save that takes the line
    /// `from` out of it until the user save that deletes the line `until` from
    /// it is on disk. For fixed cases: a hold that does not end so is red.
    HoldIngest {
        from: &'static str,
        until: &'static str,
    },
    /// The file states the line. For fixed cases, after a [`Step::Settle`].
    InFile {
        block: &'static str,
        file: &'static str,
    },
    /// The save armed by a [`RaceOrder::SaveInsideHolonWrite`] landed. Made
    /// by a race.
    SavedInsideWrite,
    /// A deletion of the line `line` of the file `path` only. Made by a race.
    DiskIn {
        line: usize,
        waits: bool,
        path: PathBuf,
    },
}

/// Whether Holon types in the line of a [`Step::Type`] too.
#[derive(Debug, Clone, Copy, PartialEq)]
enum HolonTypes {
    Not,
    Before,
    After,
}

/// What the user does after a save that Holon cannot read. Each later save of
/// the file is one that Holon can read.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Then {
    Nothing,
    SavesReadable,
    /// The user deletes the `n`th leaf line of the file.
    Cuts(usize),
}

/// A word that Holon or the user typed into a line. No other text holds it.
#[derive(Debug, Clone)]
struct Typed {
    word: String,
    line: EntityUri,
    at: Instant,
}

/// What the files must hold before a user step of a fixed case saves.
#[derive(Debug, Clone, Copy)]
enum Start {
    /// Notes.org holds the line of the step as a leaf.
    Leaf,
    /// Notes.org holds the line of the step as a leaf directly below this
    /// line, and Other.org exists.
    LeafBelow(&'static str),
    /// Other.org holds the line of the step as a leaf. Not waited for: without
    /// it the case is not built.
    NowInOther,
}

/// Whether the texts of Notes.org and Other.org are the state `start` of the
/// line `block`.
fn has_come(start: Start, block: &str, notes: Option<&str>, other: Option<&str>) -> bool {
    let line = EntityUri::block(block);
    let text = match start {
        Start::Leaf | Start::LeafBelow(_) => notes,
        Start::NowInOther => other,
    };
    let groups = groups_in(text.unwrap_or_default());
    let leaf = groups
        .iter()
        .any(|(id, lines)| *id == line && lines.is_empty());
    leaf && match start {
        Start::Leaf | Start::NowInOther => true,
        Start::LeafBelow(above) => {
            let above = EntityUri::block(above);
            other.is_some()
                && groups
                    .iter()
                    .any(|(id, lines)| *id == above && lines.contains(&line))
        }
    }
}

/// Which leaf line, or which file, a user step takes.
#[derive(Clone, Copy)]
enum Pick<'a> {
    /// The `n`th, modulo the count.
    Nth(usize),
    /// The line, or the file of the page, with this id.
    Id(&'a EntityUri),
}

impl Pick<'_> {
    /// The index of the picked line in `lines`.
    fn of(self, lines: &[(PathBuf, EntityUri)]) -> Option<usize> {
        match self {
            Pick::Nth(n) => (!lines.is_empty()).then(|| n % lines.len()),
            Pick::Id(id) => lines.iter().position(|(_, line)| line == id),
        }
    }
}

/// Which of the two changes of a [`Step::Race`] comes first.
#[derive(Debug, Clone)]
enum RaceOrder {
    /// The user's deletion is saved before Holon's edit is in the store.
    DiskEditFirst,
    /// Holon's edit is in the store, and the deletion comes after Holon's
    /// next write.
    HolonEditFirst,
    /// The user reads the file of the leaf line `line` before Holon's edit,
    /// and the save lands right after Holon's next write of that file.
    SaveInsideHolonWrite,
}

struct Vault {
    root: Arc<tempfile::TempDir>,
    store: FedStore,
    fs: Arc<WatchedWrites>,
    saves: Arc<NamedSaves>,
    idle: Arc<OrgSyncIdleSignal>,
    shutdown: Arc<SessionShutdown>,
    errors: Errors,
    conditions: Arc<Conditions>,
    _injector: Injector,
}

/// The two files of a new vault: the title of each page and its lines, each
/// with its stars.
type Seed = [(&'static str, &'static [&'static str]); 2];

const SEED: Seed = [
    ("Notes", &["* a", "* b", "* c", "* d"]),
    ("Other", &["* e", "* f"]),
];

impl Vault {
    async fn boot(errors: &Errors) -> Self {
        Self::boot_on(errors, None).await
    }

    async fn boot_on(
        errors: &Errors,
        again: Option<(Arc<tempfile::TempDir>, World, FileRows)>,
    ) -> Self {
        Self::boot_seeded(errors, &SEED, again).await
    }

    /// A session on the root and the store of an earlier one when `again`
    /// gives them, else on a new vault with the files `seed`.
    async fn boot_seeded(
        errors: &Errors,
        seed: &Seed,
        again: Option<(Arc<tempfile::TempDir>, World, FileRows)>,
    ) -> Self {
        let fresh = again.is_none();
        let (root, world, files) = again.unwrap_or_else(|| {
            (
                Arc::new(tempfile::tempdir().unwrap()),
                World::default(),
                FileRows::default(),
            )
        });
        for &(title, lines) in if fresh { seed.as_slice() } else { &[] } {
            let mut block = Block::new_text(page(title), EntityUri::no_parent(), title);
            block.set_page(true);
            let mut text = format!(
                ":PROPERTIES:\n:ID: {}\n:END:\n#+TITLE: {title}\n",
                block.id.id()
            );
            let mut blocks = world.store.lock().unwrap();
            blocks.push(block);
            let mut above = vec![page(title)];
            for line in lines {
                let (stars, id) = line.split_once(' ').expect("a line with its stars");
                above.truncate(stars.len());
                let parent = above.last().unwrap().clone();
                blocks.push(Block::new_text(EntityUri::block(id), parent, id));
                text += &format!("{line}\n:PROPERTIES:\n:ID: {id}\n:END:\n");
                above.push(EntityUri::block(id));
            }
            std::fs::write(root.path().join(format!("{title}.org")), text).unwrap();
        }

        let (batches, deliveries) = futures::channel::mpsc::unbounded();
        let store = FedStore::new(world, files, batches);
        let blocks = store.blocks();
        store.had.lock().unwrap().extend(groups(&blocks));
        store.settled();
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
            not_landed: Mutex::default(),
            writes: AtomicU64::new(0),
            errors: errors.clone(),
            world: store.world.clone(),
            last: Mutex::new(
                std::fs::read_dir(root.path())
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .filter(|path| path.is_file())
                    .map(|path| (canonical(&path), std::fs::read_to_string(&path).unwrap()))
                    .collect(),
            ),
            reads: AtomicU64::new(0),
            written: AtomicU64::new(0),
            over_refused: Mutex::default(),
            since_save: Mutex::default(),
            last_cut: Mutex::default(),
            idle: Default::default(),
            idle_calls: Mutex::default(),
            hold_stat: Default::default(),
            poll_held: Default::default(),
            poll_parked: Default::default(),
            held_too: Default::default(),
            ingest_gate: Default::default(),
            stat_before: Default::default(),
            held_path: Mutex::default(),
            stat_held: Default::default(),
            intent_drop_fault: AtomicU64::new(0),
            refuses_bases: Default::default(),
            rest_begins: Default::default(),
            discoveries: Mutex::default(),
            hold_scans_from: std::sync::atomic::AtomicUsize::new(usize::MAX),
            in_flight: AtomicU64::new(0),
            save_inside_write: Mutex::default(),
            edit_inside_write: Mutex::default(),
            edited_inside: Mutex::default(),
            holon_after_save: Mutex::default(),
            after_save_at: Mutex::default(),
            save_before_write: std::sync::atomic::AtomicBool::new(false),
            save_kept_at: Mutex::default(),
            stopped_writes: Mutex::default(),
            rename_after_read_back: Mutex::default(),
            stop_after_read_back: Mutex::default(),
            passes: OnceLock::new(),
            write_loses_its_answer: Mutex::default(),
            store: store.clone(),
            saved_inside: Mutex::default(),
            holon_writes: Mutex::default(),
            read_back: Mutex::default(),
            texts: Mutex::default(),
        });
        for path in all_files_in(root.path()) {
            if path.extension().is_none_or(|ext| ext != "org") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            fs.seen(&path, By::User, &text, 0, Instant::now());
        }
        let saves = Arc::new(NamedSaves {
            tx: broadcast::channel(64).0,
            seq: AtomicU64::new(0),
            filter: VaultFilter::for_root(&std::fs::canonicalize(root.path()).unwrap()),
            faults: store.faults.clone(),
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
        let conditions = Arc::new(Conditions {
            world: store.world.clone(),
            ..Conditions::default()
        });
        let bound = conditions.clone();
        injector.provide::<dyn WritebackDisclosure>(Provider::root(move |_| bound.clone() as _));
        register_org_file_sync_core(&injector).expect("the file sync registers");
        injector.resolve_async::<FileSyncStarted>().await;
        let mut ready = (*injector.resolve::<FileWatcherReadySignal>())
            .clone()
            .into_receiver();
        let started = ready.wait_for(Option::is_some).await.unwrap().clone();
        assert_eq!(started, Some(Ok(())), "the boot scan");
        if !fresh {
            let loads = store.files.loads.lock().unwrap().clone();
            assert!(
                loads.last().is_some_and(|n| *n > 0),
                "RIG: the boot of a restart loaded no file rows: {loads:?}"
            );
        }
        let idle = injector.resolve::<OrgSyncIdleSignal>();
        fs.passes.set(Arc::downgrade(&idle)).unwrap();
        let vault = Self {
            root,
            store,
            fs,
            saves,
            idle,
            shutdown: injector.resolve::<SessionShutdown>(),
            errors: errors.clone(),
            conditions,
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
                self.tick().await;
            }
        };
        if tokio::time::timeout(Duration::from_secs(20), settled)
            .await
            .is_err()
        {
            self.store.fail_on_faults();
            let errors = self.errors.0.lock().unwrap().clone();
            panic!(
                "the write-back does not settle: sent {:?}, applied {}, {:?}, {errors:#?}",
                self.store.sent,
                self.idle.writeback_feed().applied(),
                self.idle.writeback_unsettled(),
            );
        }
    }

    /// One wait step of the test: fails at once on a rig fault.
    async fn tick(&self) {
        self.store.fail_on_faults();
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    /// [`Self::rest`] after four whole discovery scans that begin after now.
    /// The rest asks for them, so it does not wait for the product's ticks.
    /// Holon takes in the saves so far before the first of them, else that scan
    /// sees the state before the save and does not count for the rest. A
    /// poll pass comes between them, as the product's own tick makes one in
    /// each four scans. With `HOLON_LONG_REST` set, the scans are 2 s apart as
    /// the product's ticks are, so damage that comes seconds after the last
    /// write is seen too.
    async fn rest_after_scans(&self) {
        const REST_SCANS: usize = 4;
        // Between two scans a refused write has its next try, and a bulk
        // re-render its flush after 50 ms.
        let between = if std::env::var_os("HOLON_LONG_REST").is_some() {
            Duration::from_secs(2)
        } else {
            holon_filesystem::writeback_net::CATCH_UP_BACKOFF + Duration::from_millis(50)
        };
        let saves = self.saves.seq.load(Ordering::SeqCst);
        let scans = async {
            while self.idle.processed_change_seq() < saves {
                self.tick().await;
            }
            for scan in 1..=REST_SCANS {
                let ask = self.idle.request_scan();
                while self.idle.scans_answered() < ask {
                    self.tick().await;
                }
                if scan == REST_SCANS / 2 {
                    let passes = self.idle.polls();
                    self.idle.request_poll();
                    while self.idle.polls() <= passes {
                        self.tick().await;
                    }
                }
                tokio::time::sleep(between).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), scans)
            .await
            .unwrap_or_else(|_| {
                self.store.fail_on_faults();
                panic!("no rest: the {REST_SCANS} scans do not end in 20 s")
            });
        self.rest().await;
    }

    /// Begin rest: drive poll passes until two passes in a row make no file
    /// call, then wait until no file call is in flight. It does not wait for a
    /// scan.
    async fn rest(&self) {
        self.fs.rest_begins.store(true, Ordering::SeqCst);
        let rested = async {
            let mut quiet = 0;
            while quiet < 2 {
                let calls = self.file_calls();
                let passes = self.idle.polls();
                self.idle.request_poll();
                while self.idle.polls() <= passes {
                    self.tick().await;
                }
                quiet = if self.file_calls() == calls {
                    quiet + 1
                } else {
                    0
                };
            }
            while self.fs.in_flight.load(Ordering::SeqCst) > 0 {
                self.tick().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), rested)
            .await
            .unwrap_or_else(|_| {
                self.store.fail_on_faults();
                panic!(
                    "no rest: {} poll passes, {} file calls in flight",
                    self.idle.polls(),
                    self.fs.in_flight.load(Ordering::SeqCst)
                )
            });
    }

    /// Close the poll gate at a moment when no poll pass waits
    /// at it, so the next steps run before any poll pass reads a file.
    async fn close_poll_gate(&self) {
        let closed = async {
            loop {
                self.fs.poll_held.store(true, Ordering::SeqCst);
                if self.fs.poll_parked.load(Ordering::SeqCst) == 0 {
                    return;
                }
                self.fs.poll_held.store(false, Ordering::SeqCst);
                let passes = self.idle.polls();
                self.idle.request_poll();
                while self.idle.polls() <= passes + 1 {
                    self.tick().await;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(20), closed)
            .await
            .expect("RIG: the poll gate does not close");
    }

    /// Wait until the watcher's events are handled with the poll gate closed.
    async fn events_before_a_poll(&self) {
        let handled = async {
            while self.idle.processed_change_seq() < self.saves.seq.load(Ordering::SeqCst) {
                assert_eq!(
                    self.fs.poll_parked.load(Ordering::SeqCst),
                    0,
                    "RIG: a poll pass began before the event was handled; no verdict"
                );
                self.tick().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), handled)
            .await
            .expect("RIG: the event is not handled with the poll gate closed");
    }

    /// Open the poll gate once the watcher's events are
    /// handled. A poll pass that waits at the gate before that ran first, and
    /// the case gives no verdict.
    async fn open_poll_gate_after_events(&self) {
        self.events_before_a_poll().await;
        self.fs.poll_held.store(false, Ordering::SeqCst);
    }

    /// Wait until a stat of the held file waits for rest to begin.
    async fn stat_held(&self) {
        let held = async {
            while !self.fs.stat_held.load(Ordering::SeqCst) {
                self.tick().await;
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

    /// Wait until the files are in the state `start` of the line `block`;
    /// [`Start::NowInOther`] must be there already.
    async fn start_state(&self, start: Start, block: &str) -> Result<(), TestCaseError> {
        let text = |name| match std::fs::read_to_string(self.at(name)) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => panic!("RIG: read {name}: {e}"),
        };
        let waited = Instant::now();
        loop {
            let (notes, other) = (text("Notes.org"), text("Other.org"));
            if has_come(start, block, notes.as_deref(), other.as_deref()) {
                return Ok(());
            }
            let red = match start {
                Start::NowInOther => "case not built",
                _ => "the start state of the case did not come",
            };
            if matches!(start, Start::NowInOther) || waited.elapsed() > Duration::from_secs(20) {
                return Err(TestCaseError::fail(format!(
                    "{red}: {start:?} of the line {block}\nNotes.org: {notes:?}\nOther.org: {other:?}"
                )));
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Wait until Holon has written a file, or has had the time for it.
    async fn next_write(&self) {
        let before = self.fs.written.load(Ordering::SeqCst);
        for _ in 0..10 {
            if self.fs.written.load(Ordering::SeqCst) > before {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// The vault file `name` below the resolved root, as the watcher reports
    /// it.
    fn at(&self, name: &str) -> PathBuf {
        std::fs::canonicalize(self.root.path()).unwrap().join(name)
    }

    fn files(&self) -> HashMap<EntityUri, PathBuf> {
        files_in(self.root.path()).0
    }

    /// The lines without lines below them of the files, of the file `only`
    /// when it is given, by file.
    fn leaves(&self, only: Option<&Path>) -> Option<Vec<(PathBuf, EntityUri)>> {
        let mut lines: Vec<(PathBuf, EntityUri)> = Vec::new();
        for path in self
            .files()
            .values()
            .filter(|p| only.is_none_or(|o| *p == o))
        {
            let text = std::fs::read_to_string(path).ok()?;
            let leaves = groups_in(&text)
                .into_iter()
                .skip(1)
                .filter(|g| g.1.is_empty());
            lines.extend(leaves.map(|(line, _)| (path.clone(), line)));
        }
        lines.sort();
        Some(lines)
    }

    /// Tell Holon that the user saved `text` to `path`.
    fn saved(&self, path: &Path, text: &str, started: Instant) {
        self.fs
            .seen(path, By::User, text, self.fs.changes(), started);
        self.fs
            .since_save
            .lock()
            .unwrap()
            .insert(canonical(path), 0);
        let _ = self.saves.send(path.to_path_buf(), FileChangeKind::Modify);
    }

    /// Replace the text of `path` by `change` of it, again when Holon wrote
    /// the file in between, and tell Holon. The text before the change. The
    /// change takes the line `takes_out` out of the file.
    async fn save_on_disk(
        &self,
        path: &Path,
        change: impl Fn(&str) -> String,
        takes_out: Option<&EntityUri>,
    ) -> String {
        if let Some(line) = takes_out {
            self.fs.hold_before_save(path, line).await;
        }
        loop {
            let seen = takes_out.map(|line| self.store.touched.lock().unwrap().get(line).copied());
            let read = RealFileSystem.read_stamped(path).await.unwrap();
            let text = read
                .content
                .expect("RIG: the file that the user saves exists");
            let left = change(&self.corrected(&text));
            let blocks = self.store.blocks();
            let unsaved = takes_out.map(|line| self.store.unsaved(&text, &blocks, line, path));
            let started = Instant::now();
            let saved = RealFileSystem
                .write_if_unchanged(path, &read.stamp, left.as_bytes())
                .await
                .unwrap();
            let written = matches!(saved, WriteBack::Written);
            if written {
                put_by_the_user(&mut self.store.moved.lock().unwrap(), &text, &left);
            }
            if let (Some(line), Some(unsaved), Some(seen)) = (takes_out, unsaved, seen) {
                self.take_out(path, line, &text, &blocks, unsaved, seen, written);
            }
            let read_first = matches!(
                &*self.fs.last_cut.lock().unwrap(),
                LastCut::Armed { path: of, read_first: true, .. } if *of == canonical(path)
            );
            if written && read_first {
                self.idle.request_poll();
                self.until(|| *self.fs.last_cut.lock().unwrap() == LastCut::Read)
                    .await;
            }
            if written {
                self.saved(path, &left, started);
                return text;
            }
        }
    }

    /// `text` without what Holon cannot read. The user pastes its lines that
    /// the store does not hold.
    fn corrected(&self, text: &str) -> String {
        if text.contains(UNREADABLE_LINE) {
            let new = ids_in(text)
                .into_iter()
                .filter(|line| self.store.world.block(line).is_none());
            self.store.pasted.lock().unwrap().extend(new);
        }
        text.replace(UNREADABLE_LINE, "")
    }

    /// Wait until `came`, or fail the case as not built.
    async fn until(&self, came: impl Fn() -> bool) {
        let began = Instant::now();
        while !came() {
            assert!(
                began.elapsed() < Duration::from_secs(10),
                "RIG: NOTREACHED: {:?}",
                self.fs.last_cut.lock().unwrap()
            );
            self.tick().await;
        }
    }

    /// The user pastes e into Notes.org, cuts it from Other.org when Holon has
    /// reported the paste as a copy, and deletes it from Notes.org, its last
    /// place, when Holon has read Other.org without e and not yet handled it.
    async fn delete_at_the_last_place(&self, read_first: bool) -> (EntityUri, Deletion) {
        let e = EntityUri::block("e");
        let (notes, other) = (self.at("Notes.org"), self.at("Other.org"));
        let text = std::fs::read_to_string(&other).unwrap();
        let pasted = line_text(&text, &e).1.to_string();
        self.store.pasted.lock().unwrap().insert(e.clone());
        self.store.user_pastes(&e, &notes, &pasted);
        let paste = |old: &str| format!("{}\n{pasted}", old.trim_end_matches('\n'));
        self.save_on_disk(&notes, paste, None).await;
        let copy = (e.to_string(), notes.clone());
        self.until(|| self.errors.1.lock().unwrap().contains(&copy))
            .await;
        *self.fs.last_cut.lock().unwrap() = LastCut::Armed {
            path: canonical(&other),
            line: e.clone(),
            shown: false,
            read_first,
        };
        let cut = |old: &str| without_line(old, "e");
        self.save_on_disk(&other, cut, Some(&e)).await;
        self.until(|| *self.fs.last_cut.lock().unwrap() == LastCut::Read)
            .await;
        let stated: Vec<PathBuf> = self
            .files()
            .into_values()
            .filter(|p| ids_in(&std::fs::read_to_string(p).unwrap()).contains(&e))
            .collect();
        assert_eq!(
            stated,
            [canonical(&notes)],
            "RIG: NOTREACHED: the files with e"
        );
        assert!(
            self.errors.1.lock().unwrap().contains(&copy),
            "RIG: NOTREACHED: e is no reported copy"
        );
        let d = self
            .delete_picked(Pick::Id(&e), Some(&canonical(&notes)))
            .await
            .expect("e is a leaf of Notes.org");
        let order: Vec<(By, bool)> = self.fs.texts.lock().unwrap()[&canonical(&other)]
            .iter()
            .map(|t| (t.by, t.holds(&e)))
            .collect();
        eprintln!(
            "LATE73 read_first {read_first}: judged as a copy {}, Other.org {order:?}",
            d.copy
        );
        *self.fs.last_cut.lock().unwrap() = LastCut::Off;
        (e, d)
    }

    /// The user types a word at the end of the `nth` line of the files, if the
    /// file still holds it at the save, and Holon types in it too.
    async fn type_on_disk(&self, nth: usize, waits: bool, holon: HolonTypes) {
        let Some((path, line)) = self.line_on_disk(nth, &|_| true) else {
            return;
        };
        let holon_types = |now: bool| {
            let fits = |b: Block| !b.is_page();
            if now && self.store.world.block(&line).is_some_and(fits) {
                self.store.type_in(&line);
                self.store.deliver();
            }
        };
        holon_types(holon == HolonTypes::Before);
        if waits {
            self.next_write().await;
        }
        self.type_word(&path, &line).await;
        holon_types(holon == HolonTypes::After);
    }

    /// The `nth` line of all files that `fits`, with its file.
    fn line_on_disk(
        &self,
        nth: usize,
        fits: &dyn Fn(&EntityUri) -> bool,
    ) -> Option<(PathBuf, EntityUri)> {
        let mut lines: Vec<(PathBuf, EntityUri)> = Vec::new();
        for path in self.files().into_values() {
            let text = std::fs::read_to_string(&path).unwrap();
            let held = ids_in(&text).into_iter().skip(1).filter(fits);
            lines.extend(held.map(|line| (path.clone(), line)));
        }
        lines.sort();
        Pick::Nth(nth).of(&lines).map(|at| lines.swap_remove(at))
    }

    /// The user types a word at the end of `line` in the file `path`.
    async fn type_word(&self, path: &Path, line: &EntityUri) {
        let word = self.store.word(USER_WORD);
        let type_in = |text: &str| {
            if !ids_in(text).contains(line) {
                return text.to_string();
            }
            let (start, heading) = line_text(text, line);
            let end = start + heading.find('\n').expect("a drawer below the heading");
            format!("{} {word}{}", &text[..end], &text[end..])
        };
        let before = self.save_on_disk(path, type_in, None).await;
        if ids_in(&before).contains(line) {
            self.store.typed(word, line.clone());
        }
    }

    /// [`Step::Crossing`]. The old and the new path of a renamed file.
    async fn cross(
        &self,
        nth: usize,
        types: bool,
        edit: &Edit,
        wait: u64,
        renames: Option<u64>,
    ) -> Option<(PathBuf, PathBuf)> {
        // Few lines have no line below them, and Holon deletes only these.
        let blocks = self.store.blocks();
        let fits = |line: &EntityUri| {
            !matches!(edit, Edit::Delete { .. })
                || blocks
                    .iter()
                    .any(|b| b.id == *line && deletable(b, &blocks))
        };
        let (path, line) = self.line_on_disk(nth, &fits)?;
        if types {
            self.type_word(&path, &line).await;
        }
        tokio::time::sleep(Duration::from_millis(wait)).await;
        if matches!(edit, Edit::Delete { .. }) {
            // Holon deletes no line whose row is under way.
            let ended = async {
                while !self.store.rows_ended(self.idle.writeback_feed().applied()) {
                    self.tick().await;
                }
            };
            // While the feed stands still, Holon deletes nothing.
            let limit = Duration::from_millis(500);
            tokio::time::timeout(limit, ended).await.ok()?;
        }
        let edit = aimed(edit, &self.store.blocks(), &line)?;
        if self.store.edit(&edit) == 0 {
            return None;
        }
        self.store.deliver();
        if types {
            match edit {
                Edit::Move { .. } => drew("step: a typed word, then Holon moves its line"),
                Edit::TogglePage { .. } => drew("step: a typed word, then its line is a page"),
                Edit::Delete { .. } => drew("step: a typed word, then Holon deletes its line"),
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(renames?)).await;
        let to = path.with_file_name(format!("{}.org", self.store.word("Renamed")));
        // Holon can remove the file of a page at any time.
        if let Err(e) = std::fs::rename(&path, &to) {
            assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "RIG: rename: {e}");
            return None;
        }
        drew(match types {
            true => "step: a typed word, a step of Holon, then a rename of the file",
            false => "step: a step of Holon, then a rename of the file",
        });
        let (from, new) = (canonical(&path), canonical(&to));
        {
            let mut texts = self.fs.texts.lock().unwrap();
            if let Some(before) = texts.get(&from).cloned() {
                texts.insert(new.clone(), before);
            }
            let mut last = self.fs.last.lock().unwrap();
            if let Some(text) = last.remove(&from) {
                last.insert(new.clone(), text);
            }
        }
        let from = path.clone();
        let _ = self.saves.send(to, FileChangeKind::Rename { from });
        Some((canonical(&path), new))
    }

    /// The user saves the `nth` file with a new line that Holon cannot read.
    /// The file.
    async fn save_unreadable(&self, nth: usize) -> PathBuf {
        let mut files: Vec<PathBuf> = self.files().into_values().collect();
        files.sort();
        let path = files.swap_remove(nth % files.len());
        let word = self.store.word(USER_WORD);
        let line = EntityUri::block(&format!("by-{word}"));
        let add = |text: &str| {
            format!(
                "{}\n* new {word}\n:PROPERTIES:\n:ID: {}\n{UNREADABLE_LINE}:END:\n",
                text.trim_end_matches('\n'),
                line.id()
            )
        };
        self.save_on_disk(&path, add, None).await;
        self.store.typed(word, line);
        path
    }

    /// The typed words that are lost at rest, and the lines whose text differs
    /// between the store and the file of their page. A word may go with its
    /// line when the store had read it, a user's save deleted the line after
    /// it, or a standing notice names it. When the line stands elsewhere, only
    /// a user's save that took the line out of a text with the word explains
    /// the loss.
    fn wrong_texts(
        &self,
        refused: &HashSet<PathBuf>,
        deleted: &[(EntityUri, Instant)],
        taken_out: &[(EntityUri, Instant)],
    ) -> (Vec<String>, Vec<String>, Vec<String>) {
        let blocks = self.store.blocks();
        let files: Vec<(PathBuf, String)> = all_files_in(self.root.path())
            .into_iter()
            .filter(|path| path.extension().is_some_and(|ext| ext == "org"))
            .map(|path| (path.clone(), std::fs::read_to_string(&path).unwrap()))
            .collect();
        let mut lost = Vec::new();
        let mut gone_with_its_line = Vec::new();
        let words_read = self.store.words_read.lock().unwrap().clone();
        let heard = self.conditions.heard.lock().unwrap().clone();
        self.store.typed.lock().unwrap().retain(|typed| {
            let holds = |text: &str| text.split_whitespace().any(|word| word == typed.word);
            let id = format!(":ID: {}", typed.line.id());
            let stored = blocks.iter().any(|b| b.id == typed.line);
            let stands = stored || files.iter().any(|(_, t)| t.lines().any(|l| l == id));
            let kept =
                blocks.iter().any(|b| holds(&b.content)) || files.iter().any(|(_, t)| holds(t));
            let cut_with_its_line = || {
                taken_out.iter().any(|(line, at)| {
                    *line == typed.line
                        && *at >= typed.at
                        && self.fs.texts.lock().unwrap().values().any(|texts| {
                            texts.windows(2).any(|pair| {
                                pair[1].by == By::User
                                    && pair[1].started == *at
                                    && pair[0].holds(line)
                                    && holds(&pair[0].text)
                                    && !pair[1].holds(line)
                            })
                        })
                })
            };
            if stands && !kept && cut_with_its_line() {
                drew("typed words the user deleted with their line, which stands elsewhere");
            } else if stands && !kept {
                lost.push(format!("{} in {}", typed.word, typed.line.id()));
            } else if !kept {
                let told = !typed.word.starts_with(USER_WORD)
                    || words_read.contains(&typed.word)
                    || deleted
                        .iter()
                        .any(|(line, at)| *line == typed.line && *at >= typed.at)
                    || standing(&heard).any(|h| {
                        let mut words = h.detail.split(|c: char| !c.is_alphanumeric());
                        words.any(|word| word == typed.word)
                    });
                if told {
                    drew("typed words that went with their line");
                } else {
                    gone_with_its_line.push(format!("{} in {}", typed.word, typed.line.id()));
                }
            }
            kept
        });
        let mut differ = Vec::new();
        for (page, path) in self.files() {
            if refused.contains(&canonical(&path)) || self.refused_as_saved(&path) {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            for line in blocks.iter().filter(|b| !b.is_page()) {
                if page_of(&blocks, &line.id).as_ref() != Some(&page)
                    || !ids_in(&text).contains(&line.id)
                {
                    continue;
                }
                let heading = line_text(&text, &line.id).1.lines().next().unwrap();
                let heading = heading.trim_start_matches('*').trim();
                if heading != line.content.trim() {
                    differ.push(format!(
                        "{}: {heading:?} in {}, {:?} in the store",
                        line.id.id(),
                        path.file_name().unwrap().to_string_lossy(),
                        line.content
                    ));
                }
            }
        }
        (lost, gone_with_its_line, differ)
    }

    /// Cut one line without lines below it from its file and paste it as a top
    /// line of another file. The moved line.
    async fn move_on_disk(&self, nth: usize, to: usize, paste_first: bool) -> Option<EntityUri> {
        self.move_picked(Pick::Nth(nth), Pick::Nth(to), paste_first)
            .await
    }

    /// [`Vault::move_on_disk`] of the line `line` into the file `to`, by its
    /// page when it is an id. None when no file holds the line as a leaf.
    async fn move_picked(
        &self,
        line: Pick<'_>,
        to: Pick<'_>,
        paste_first: bool,
    ) -> Option<EntityUri> {
        let lines = self.leaves(None)?;
        let (from, line) = lines.get(line.of(&lines)?)?.clone();
        let target = match to {
            Pick::Nth(to) => {
                let mut targets: Vec<PathBuf> =
                    self.files().into_values().filter(|p| *p != from).collect();
                targets.sort();
                targets.get(to % targets.len().max(1))?.clone()
            }
            Pick::Id(page) => self.files().get(page)?.clone(),
        };
        let text = std::fs::read_to_string(&from).unwrap();
        let heading = line_text(&text, &line).1;
        let stars = heading.bytes().take_while(|b| *b == b'*').count();
        let pasted = format!("*{}", &heading[stars..]);
        self.store.pasted.lock().unwrap().insert(line.clone());
        self.store.user_pastes(&line, &target, &pasted);
        let paste = |text: &str| format!("{}\n{pasted}", text.trim_end_matches('\n'));
        let cut = |text: &str| {
            let (start, heading) = line_text(text, &line);
            format!("{}{}", &text[..start], &text[start + heading.len()..])
        };
        if paste_first {
            self.save_on_disk(&target, paste, None).await;
            self.save_on_disk(&from, cut, Some(&line)).await;
        } else {
            self.save_on_disk(&from, cut, Some(&line)).await;
            self.save_on_disk(&target, paste, None).await;
        }
        Some(line)
    }

    /// Delete one line without lines below it from its file, from the file
    /// `only` when it is given.
    async fn delete_on_disk(&self, nth: usize, only: Option<&Path>) -> Option<Deletion> {
        self.delete_picked(Pick::Nth(nth), only).await
    }

    /// [`Vault::delete_on_disk`] of the line `pick`. None when no file holds
    /// it as a leaf.
    async fn delete_picked(&self, pick: Pick<'_>, only: Option<&Path>) -> Option<Deletion> {
        let files = self.files();
        let mut lines = self.leaves(only)?;
        let (path, line) = lines.swap_remove(pick.of(&lines)?);
        self.fs.hold_before_save(&path, &line).await;
        loop {
            let writes_at_read = self.fs.holon_writes_of(&path);
            let seen = self.store.touched.lock().unwrap().get(&line).copied();
            let read = RealFileSystem.read_stamped(&path).await.ok()?;
            let text = read.content?;
            let (start, heading) = line_text(&text, &line);
            let left = format!("{}{}", &text[..start], &text[start + heading.len()..]);
            let left = self.corrected(&left);
            let since = self.store.states.lock().unwrap().len() - 1;
            let blocks = self.store.blocks();
            let unsaved = self.store.unsaved(&text, &blocks, &line, &path);
            let copies = self.errors.other_copies(&line, &path, &text, &blocks);
            let started = Instant::now();
            let saved = RealFileSystem
                .write_if_unchanged(&path, &read.stamp, left.as_bytes())
                .await
                .unwrap();
            let written = matches!(saved, WriteBack::Written);
            if written {
                put_by_the_user(&mut self.store.moved.lock().unwrap(), &text, &left);
                self.fs.hold_after_save(&path, &line);
            }
            self.take_out(&path, &line, &text, &blocks, unsaved, seen, written);
            if written {
                self.store
                    .saved_without
                    .lock()
                    .unwrap()
                    .entry(line.clone())
                    .or_insert_with(Instant::now);
                let cut = UserCut {
                    file: path.file_name().unwrap().to_string_lossy().into_owned(),
                    read: heading.to_string(),
                    at: Instant::now(),
                };
                let mut cuts = self.store.user_cuts.lock().unwrap();
                cuts.insert(line.clone(), cut);
                drop(cuts);
                let writes_at_save = self.fs.holon_writes_of(&path);
                let holon_text = self.fs.last.lock().unwrap().get(&canonical(&path)).cloned();
                let before_read_back = self.fs.read_back_of(&path) < writes_at_save;
                // Read last: a Holon write after the save shows here, and it
                // does not make the user's read older.
                let save_is_last = std::fs::read_to_string(&path).unwrap() == left;
                let older_read = writes_at_save > writes_at_read
                    && holon_text.as_ref().is_some_and(|holon| *holon != text)
                    && save_is_last;
                let in_read = groups_in(&text)
                    .iter()
                    .any(|(id, lines)| *id == line || lines.contains(&line));
                let stale_save = lost_to_a_stale_save(older_read, before_read_back, in_read)
                    .then_some(match before_read_back {
                        true => StaleSave::BeforeReadBack,
                        false => StaleSave::AfterReadBack,
                    });
                self.saved(&path, &left, started);
                let others = self.other_histories(&path, &line);
                let mut replaced = match stale_save {
                    Some(StaleSave::AfterReadBack) => ids_in(&holon_text.expect("an older read")),
                    _ => Vec::new(),
                };
                replaced.retain(|id| !ids_in(&left).contains(id));
                let saved = Saved {
                    path,
                    line,
                    text,
                    left,
                    copies,
                };
                let mut d = self.deletion(&files, saved, &blocks, unsaved, since, stale_save);
                replaced.retain(|id| d.below.contains(id));
                d.replaced_below = replaced.into_iter().collect();
                if d.copy && took_its_last_place(&others) {
                    drew(LAST_PLACE);
                    d.copy = false;
                }
                return Some(d);
            }
        }
    }

    /// For each file but `path`: whether each text of it seen so far states
    /// `line`, then whether the file on disk states it now; and whether the
    /// user's last cut of the line from it was overruled.
    fn other_histories(&self, path: &Path, line: &EntityUri) -> Vec<FileHistory> {
        let texts = self.fs.texts.lock().unwrap();
        let cuts = self.store.cuts.lock().unwrap();
        let path = canonical(path);
        self.files()
            .into_values()
            .map(|p| canonical(&p))
            .filter(|p| *p != path)
            .map(|p| {
                let states = |text: &str| ids_in(text).contains(line);
                // Holon can read a save before the rig records it, and a read
                // takes no line out.
                let mut writes: Vec<&FileText> = texts.get(&p).into_iter().flatten().collect();
                writes.retain(|t| t.by != By::HolonRead);
                // When a write of Holon overlaps the user's save and ends after
                // it, the text on disk is Holon's: Holon comes first.
                let at = |t: &FileText| {
                    let over = |u: &&&FileText| {
                        u.by == By::User
                            && u.started < t.started
                            && t.started < u.ended
                            && u.ended < t.ended
                    };
                    let saves = writes.iter().filter(over).map(|u| u.started);
                    let first = saves.min().filter(|_| t.by != By::User);
                    (first.unwrap_or(t.started), t.by == By::User)
                };
                let mut writes: Vec<(_, &FileText)> = writes.iter().map(|t| (at(t), *t)).collect();
                writes.sort_by_key(|(at, _)| *at);
                let mut history: Vec<(By, bool)> = writes
                    .iter()
                    .map(|(_, t)| (t.by, states(&t.text)))
                    .collect();
                history.push((
                    By::HolonRead,
                    std::fs::read_to_string(&p).is_ok_and(|t| states(&t)),
                ));
                let cut = cuts.get(&(p, line.clone())).copied();
                (history, cut)
            })
            .collect()
    }

    /// Record [`taken_out`] of the user's save of `path` from its read `text`,
    /// with the store's `blocks` at the read.
    #[allow(clippy::too_many_arguments)]
    fn take_out(
        &self,
        path: &Path,
        line: &EntityUri,
        text: &str,
        blocks: &[Block],
        unsaved: Unsaved,
        seen: Option<u64>,
        written: bool,
    ) {
        let files = self.files();
        let file_page = files
            .iter()
            .find(|(_, p)| **p == path)
            .map(|(page, _)| page);
        let copy = self.errors.is_copy(line, path, file_page, blocks);
        let overruled = held_as(text, blocks, false).is_some();
        if written {
            self.store
                .cuts
                .lock()
                .unwrap()
                .insert((canonical(path), line.clone()), overruled);
        }
        if taken_out(written, copy, overruled, unsaved) {
            self.store
                .taken_out
                .lock()
                .unwrap()
                .insert((canonical(path), line.clone()), seen);
        }
    }

    /// What Holon's order of the siblings of the deleted line makes of
    /// `d.unsaved` at rest: Holon may have read the save in each store state
    /// since then.
    fn unsaved_at_rest(&self, d: &Deletion) -> Unsaved {
        let (Some(read), Unsaved::No | Unsaved::BelowTheLine) = (&d.read, d.unsaved) else {
            return d.unsaved;
        };
        let [always, sometimes] = self.store.net_moved(read, &d.line, d.since);
        let by_holon = d.touched || self.store.moved_below.lock().unwrap().contains(&read.0);
        if always && d.touched {
            Unsaved::OfTheLine
        } else if sometimes && by_holon && d.unsaved == Unsaved::No {
            Unsaved::MayBeOfTheLine
        } else {
            d.unsaved
        }
    }

    /// The deletion of the user's `saved` text, with the store's `blocks` when
    /// the user saved, in the store state `since` or after it.
    fn deletion(
        &self,
        files: &HashMap<EntityUri, PathBuf>,
        saved: Saved,
        blocks: &[Block],
        unsaved: Unsaved,
        since: usize,
        stale_save: Option<StaleSave>,
    ) -> Deletion {
        let Saved {
            path,
            line,
            text,
            left,
            copies,
        } = saved;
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
        let (page, stale) = (held_as(&text, blocks, true), held_as(&text, blocks, false));
        let below = below(blocks, &line);
        let saved_at = self.fs.texts.lock().unwrap()[&canonical(&path)]
            .iter()
            .rfind(|t| t.by == By::User && t.text == left)
            .expect("the save is recorded")
            .started;
        Deletion {
            page,
            stale,
            left,
            saved_at,
            read: groups_in(&text)
                .into_iter()
                .find(|(_, lines)| lines.contains(&line)),
            since,
            touched: self.store.touched.lock().unwrap().contains_key(&line),
            unseen_below: below
                .difference(&shown_below(&text, &line))
                .cloned()
                .collect(),
            replaced_below: HashSet::new(),
            below,
            held_elsewhere: self.held_in_other_files(&line, &path),
            home: page_of(blocks, &line).filter(|page| files.get(page) == Some(&path)),
            line,
            path,
            copy,
            after: self.store.changes.load(Ordering::SeqCst),
            unsaved,
            stale_save,
            copies,
        }
    }

    /// Read the file of the leaf line `nth` now, and save it without that line
    /// right after Holon's next write of the file. The line and its file.
    fn arm_save_inside_write(&self, nth: usize) -> Option<(EntityUri, PathBuf)> {
        let lines = self.leaves(None)?;
        let (path, line) = lines.get(nth % lines.len().max(1))?.clone();
        let text = std::fs::read_to_string(&path).unwrap();
        let (start, heading) = line_text(&text, &line);
        let left = format!("{}{}", &text[..start], &text[start + heading.len()..]);
        let at = (line.clone(), path.clone());
        let saved = Saved {
            path,
            line,
            text,
            left,
            copies: HashSet::new(),
        };
        *self.fs.save_inside_write.lock().unwrap() = Some((saved, self.saves.clone()));
        Some(at)
    }

    fn arm_edit_inside_write(&self, path: &Path, edit: fn(&str) -> String) {
        *self.fs.edit_inside_write.lock().unwrap() =
            Some((path.to_path_buf(), edit, self.saves.clone()));
    }

    /// The text the armed edit read and the text it saved, at rest.
    async fn edited_inside_write(&self) -> (String, String) {
        self.settle().await;
        assert!(
            self.fs.edit_inside_write.lock().unwrap().is_none(),
            "RIG: Holon did not write the armed file"
        );
        self.fs.edited_inside.lock().unwrap().take().unwrap()
    }

    /// The deletion of the armed save once it landed; none when Holon did not
    /// write the file before rest.
    async fn saved_inside_write(&self) -> Option<Deletion> {
        self.settle().await;
        if let Some((armed, _)) = self.fs.save_inside_write.lock().unwrap().take() {
            eprintln!("RIG: Holon did not write {}; no save", armed.path.display());
            return None;
        }
        let landed = self.fs.saved_inside.lock().unwrap().take();
        let SavedInside {
            saved,
            blocks,
            unsaved,
            since,
        } = landed.expect("RIG: a race armed the save");
        eprintln!(
            "RIG: the save of {} landed inside Holon's write",
            saved.path.display()
        );
        let stale_save = Some(StaleSave::InsideWrite);
        Some(self.deletion(&self.files(), saved, &blocks, unsaved, since, stale_save))
    }

    /// Whether [`copy_became_the_block`] for `d`.
    fn adopted(&self, d: &Deletion) -> bool {
        page_of(&self.store.blocks(), &d.line)
            .and_then(|page| self.files().remove(&page))
            .is_some_and(|owner| {
                copy_became_the_block(d, &owner, &std::fs::read_to_string(&owner).unwrap())
            })
    }

    /// Whether the line of `d` stands at rest only where the user pasted it: in
    /// another file than that of `d`, which stated it when `d` was saved.
    fn stands_where_pasted(&self, d: &Deletion) -> bool {
        let pasted_into = self.store.pasted_into.lock().unwrap();
        let Some((into, _)) = pasted_into.get(&d.line) else {
            return false;
        };
        let from = canonical(&d.path);
        let texts = self.fs.texts.lock().unwrap();
        let saved = save_of(&texts[&from], d).ended;
        let at_the_save = texts
            .get(into)
            .and_then(|texts| texts.iter().rfind(|t| t.ended <= saved));
        let owner = page_of(&self.store.blocks(), &d.line)
            .and_then(|page| self.files().remove(&page))
            .map(|path| canonical(&path));
        // The paste stood when the deletion was saved, so it is in another
        // file.
        let stands = at_the_save.is_some_and(|t| t.holds(&d.line))
            && owner.as_ref() == Some(into)
            && any_states([into], &d.line)
            && !any_states([&from], &d.line);
        if stands {
            drew(STANDS_WHERE_PASTED);
            eprintln!("RIG: {STANDS_WHERE_PASTED}: {}", d.line.id());
        }
        stands
    }

    /// Whether the deletion `d` frees its line: it took the line out of the
    /// last file that held it, but for an old text, and it [`ends_the_demand`].
    fn frees(&self, d: &Deletion, blocks: &[Block], touched: &HashMap<EntityUri, u64>) -> bool {
        !d.copy
            && (!d.held_elsewhere || self.only_an_old_text_held(d))
            && ends_the_demand(d, blocks, |d| self.adopted(d), touched)
    }

    /// Whether the other file that stated the line of `d` after the save showed
    /// an old text: the store held the line in the file of `d`, the ingest of
    /// that save took it out of the store, and no file states it at rest.
    fn only_an_old_text_held(&self, d: &Deletion) -> bool {
        let Some(home) = &d.home else {
            return false;
        };
        let Some(deleted) = self.store.deleted_at.lock().unwrap().get(&d.line).copied() else {
            return false;
        };
        let saved = save_of(&self.fs.texts.lock().unwrap()[&canonical(&d.path)], d).started;
        let reads = self.store.reads.lock().unwrap();
        let ingested = reads
            .iter()
            .filter(|(at, _)| *at <= deleted)
            .max_by_key(|(at, _)| *at);
        let old = saved < deleted
            && ingested.is_some_and(|(_, page)| page == home)
            && self.store.world.block(&d.line).is_none()
            && !self.held_in_files().contains(&d.line);
        if old {
            eprintln!("RIG: {ONLY_AN_OLD_TEXT}: {}", d.line.id());
        }
        old
    }

    /// Whether a notice that still stands names the file of `p`, and the paste
    /// stands in that file or in the conflict copy of the notice: Holon refuses
    /// the file, or the store holds the page it names as a line.
    fn kept_beside_a_notice(&self, p: &Pasted) -> bool {
        let text = |path: &Path| std::fs::read_to_string(path).ok();
        let states = |text: &str| format!("\n{text}").contains(&format!("\n{}", p.text.trim_end()));
        let refused = self.conditions.refused.lock().unwrap().contains(&p.to);
        if refused && text(&p.to).is_some_and(|text| states(&text)) {
            return true;
        }
        let overrules = self.conditions.overrules.lock().unwrap().clone();
        let stands_beside = overrules
            .iter()
            .filter(|o| o.as_line && o.file == p.to)
            .filter(|o| self.store.world.block(&o.id).is_some_and(|b| !b.is_page()))
            .filter(|o| holon_core::conflict_copy::is_copy_of(&canonical(&o.copy), &p.to))
            .flat_map(|o| [&p.to, &o.copy].map(|path| (o, path)))
            .filter_map(|(o, path)| Some((o, text(path)?)))
            .any(|(o, text)| ids_in(&text).first() == Some(&o.id) && states(&text));
        stands_beside
    }

    /// Whether the copy of `d.line` in the file of `d` [`stayed_over_a_move`].
    fn copy_moved_out(&self, d: &Deletion) -> bool {
        let path = canonical(&d.path);
        let page = ids_in(&d.left).swap_remove(0);
        let reported = self.errors.copies_of(&d.line).contains(&path);
        let moved = self.store.moved_out.lock().unwrap();
        moved.get(&(d.line.clone(), page)).is_some_and(|moved| {
            let texts = self.fs.texts.lock().unwrap();
            stayed_over_a_move(reported, &texts[&path], *moved, &d.line)
        })
    }

    /// Whether Holon [`replaced_unread`] the user's save of `d`.
    fn save_replaced(&self, d: &Deletion) -> bool {
        let texts = self.fs.texts.lock().unwrap();
        replaced_unread(&texts[&canonical(&d.path)], &d.left)
    }

    /// The save of `d`, and Holon's calls on its file since 5 ms before it, in
    /// microseconds from its start.
    fn calls_around(&self, d: &Deletion) -> String {
        let texts = self.fs.texts.lock().unwrap();
        let texts = &texts[&canonical(&d.path)];
        let save = save_of(texts, d);
        let since = |at: Instant| {
            let before = save.started.saturating_duration_since(at).as_micros() as i128;
            at.saturating_duration_since(save.started).as_micros() as i128 - before
        };
        let calls: Vec<String> = texts
            .iter()
            .filter(|t| since(t.ended) > -5000)
            .map(|t| {
                format!(
                    "{:?} {}..{} stayed {} the saved text {}",
                    t.by,
                    since(t.started),
                    since(t.ended),
                    t.stayed,
                    t.text == d.left
                )
            })
            .collect();
        format!("{calls:#?}")
    }

    /// The file of `d`, what the store holds of the page it names at the save
    /// and now, and the notices and conflict copies so far.
    fn file_and_notices(&self, d: &Deletion) -> String {
        let named = d.page.as_ref().or(d.stale.as_ref());
        let now = named.map(|id| self.store.world.block(id).map(|b| b.is_page()));
        format!(
            "saved {}, its page {:?} a page at the save {}, now {now:?}; the conflict copies {:?}; the notices {:?} and {:?}",
            d.path.display(),
            named.map(|id| id.id()),
            d.page.is_some(),
            files_in(self.root.path()).1,
            self.conditions.named.lock().unwrap(),
            self.conditions.overrules.lock().unwrap(),
        )
    }

    /// The blocks of another page's file that a file the user saved last holds.
    fn kept_copies(&self) -> HashSet<(PathBuf, EntityUri)> {
        let files = self.files();
        let texts = files
            .values()
            .map(|path| (path.clone(), std::fs::read_to_string(path).unwrap()))
            .collect();
        kept_copies(
            &files,
            &texts,
            &self.store.blocks(),
            &self.fs.since_save.lock().unwrap(),
            &self.errors.1.lock().unwrap(),
        )
    }

    /// The pages whose file does not hold the lines of the store, and apart
    /// the groups that the old file of a Holon move keeps of the moved subtree.
    /// A group that is not left behind and differs only by `kept` copies is
    /// in neither. Last the files that differ and are
    /// [`Self::refused_as_saved`], whose groups are in neither too.
    fn wrong_files(
        &self,
        kept: &HashSet<(PathBuf, EntityUri)>,
    ) -> (Vec<String>, Vec<String>, HashSet<PathBuf>) {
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
        let mut refused = HashSet::new();
        for page in blocks.iter().filter(|b| b.is_page()) {
            let Some(path) = files.get(&page.id) else {
                wrong.push(format!("{} has no file", page.id.id()));
                continue;
            };
            let text = std::fs::read_to_string(path).unwrap();
            let gone_copy = |id: &EntityUri| self.errors.is_deleted_copy(id, path, &blocks);
            for (parent, lines) in self.errors.without_copies(path, &text, &blocks) {
                let want = in_store.get(&parent);
                let kept_copy = |id: &EntityUri| kept.contains(&(canonical(path), id.clone()));
                let rest: Vec<EntityUri> =
                    lines.iter().filter(|id| !kept_copy(id)).cloned().collect();
                let only_kept = if kept_copy(&parent) {
                    rest.is_empty()
                } else {
                    want.map_or(rest.is_empty(), |want| *want == rest)
                };
                if want != Some(&lines) {
                    let left_behind = moved_out
                        .iter()
                        .any(|(from, subtree)| *from == page.id && subtree.contains(&parent))
                        || left_by_a_deleted_copy(&parent, &lines, want, gone_copy);
                    if !left_behind && only_kept {
                        continue;
                    }
                    if self.refused_as_saved(path) {
                        refused.insert(canonical(path));
                        continue;
                    }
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
        (wrong, stale, refused)
    }

    /// Whether Holon refuses the file `path`, a notice that stands names it,
    /// and it holds, byte for byte, the user's last save, with no write of
    /// Holon after it.
    fn refused_as_saved(&self, path: &Path) -> bool {
        let path = canonical(path);
        let root = self.root.path().canonicalize().unwrap();
        let file = EntityUri::file(path.strip_prefix(root).unwrap().to_str().unwrap());
        let texts = self.fs.texts.lock().unwrap();
        let last = texts[&path].iter().rfind(|t| t.by != By::HolonRead);
        self.conditions.refused.lock().unwrap().contains(&path)
            && self
                .store
                .files
                .refusals
                .lock()
                .unwrap()
                .contains_key(&file)
            && last.is_some_and(|t| {
                t.by == By::User && t.text.as_bytes() == std::fs::read(&path).unwrap()
            })
    }

    /// The blocks that a line or a page of some file states.
    fn held_in_files(&self) -> HashSet<EntityUri> {
        self.files()
            .values()
            .flat_map(|path| groups_in(&std::fs::read_to_string(path).unwrap()))
            .flat_map(|(parent, lines)| std::iter::once(parent).chain(lines))
            .collect()
    }

    /// Whether a file other than `path` states `line`.
    fn held_in_other_files(&self, line: &EntityUri, path: &Path) -> bool {
        any_states(self.files().values().filter(|p| *p != path), line)
    }
}

/// The user's save of the deletion `d` among the `texts` of its file.
fn save_of<'t>(texts: &'t [FileText], d: &Deletion) -> &'t FileText {
    texts
        .iter()
        .rfind(|t| t.by == By::User && t.text == d.left)
        .expect("RIG: the save of a deletion")
}

/// Whether one of `files` states `line`. Holon removes a page file at any
/// time, so a file gone since the listing states nothing.
fn any_states<'p>(files: impl IntoIterator<Item = &'p PathBuf>, line: &EntityUri) -> bool {
    files.into_iter().any(|p| match std::fs::read_to_string(p) {
        Ok(text) => groups_in(&text)
            .iter()
            .any(|(parent, lines)| parent == line || lines.contains(line)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => panic!("RIG: reading {}: {e}", p.display()),
    })
}

/// The blocks a file holds whose page has another file, when Holon wrote the
/// file 0 times since the user last saved it. A copy with its own report
/// counts only when an unreported copy is under it in that file.
fn kept_copies(
    files: &HashMap<EntityUri, PathBuf>,
    texts: &HashMap<PathBuf, String>,
    blocks: &[Block],
    since_save: &HashMap<PathBuf, u64>,
    reported: &HashSet<(String, PathBuf)>,
) -> HashSet<(PathBuf, EntityUri)> {
    let reported: HashSet<(String, PathBuf)> = reported
        .iter()
        .map(|(id, path)| (id.clone(), canonical(path)))
        .collect();
    let mut kept = HashSet::new();
    for (path, text) in texts {
        let path = canonical(path);
        if since_save.get(&path) != Some(&0) {
            continue;
        }
        let groups = groups_in(text);
        let copy = |id: &EntityUri| {
            page_of(blocks, id)
                .and_then(|page| files.get(&page))
                .is_some_and(|owner| canonical(owner) != path)
        };
        let unreported =
            |id: &EntityUri| copy(id) && !reported.contains(&(id.to_string(), path.clone()));
        let under = |id: &EntityUri| {
            let mut found: Vec<EntityUri> = vec![id.clone()];
            let mut at = 0;
            while at < found.len() {
                let lines = groups
                    .iter()
                    .filter(|(parent, _)| *parent == found[at])
                    .flat_map(|(_, lines)| lines.clone())
                    .filter(|line| !found.contains(line))
                    .collect::<Vec<_>>();
                found.extend(lines);
                at += 1;
            }
            found.split_off(1)
        };
        kept.extend(
            groups
                .iter()
                .flat_map(|(parent, lines)| std::iter::once(parent).chain(lines))
                .filter(|id| unreported(id) || (copy(id) && under(id).iter().any(unreported)))
                .map(|id| (path.clone(), id.clone())),
        );
    }
    kept
}

/// The group `parent`, `lines` differs from the store's `want` only by
/// reported copies of blocks the store deleted.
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
/// user can reach them nowhere. The second list holds those whose missing
/// parent Holon added in a burst with a failed read.
fn orphans(
    blocks: &[Block],
    held: &HashSet<EntityUri>,
    added_in_failed_read: &HashSet<EntityUri>,
) -> (Vec<String>, Vec<String>) {
    let ids: HashSet<&EntityUri> = blocks.iter().map(|b| &b.id).collect();
    let (failed, plain): (Vec<&Block>, Vec<&Block>) = blocks
        .iter()
        .filter(|b| !b.is_page() && !ids.contains(&b.parent_id) && !held.contains(&b.id))
        .partition(|b| added_in_failed_read.contains(&b.parent_id));
    let named = |b: Vec<&Block>| {
        b.iter()
            .map(|b| format!("{} under the missing {}", b.id.id(), b.parent_id.id()))
            .collect()
    };
    (named(plain), named(failed))
}

const ORPHAN: &str = "store blocks under a missing parent that no file holds";
const STALE_SAVE: &str =
    "a put-back line lost to a user save from a read older than Holon's last write";
const STALE_SAVE_INSIDE: &str =
    "a put-back line lost to a user save that landed inside Holon's write";
const LOST_BELOW_STALE_SAVE: &str =
    "a block Holon moved below a line, lost with it to a stale user save";
const COPY_MOVED_OUT: &str =
    "a reported copy of a deleted line that Holon put back and then moved out of the file";
const LOST_AFTER_THE_READ: &str =
    "a line lost to an ingest that read the store before Holon's change of it";
const SAVE_REPLACED: &str = "a deletion lost because Holon's write replaced the user's save between its check and its rename";
const FAILED_READ_ORPHAN: &str =
    "store blocks under a missing parent that Holon added in a burst with a failed read";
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

/// How often the cases of this process drew each named class, and how many
/// deletions they judged.
static DRAWN: Mutex<std::collections::BTreeMap<&str, usize>> =
    Mutex::new(std::collections::BTreeMap::new());

/// The class of [`drew`] for a user save that [`unsaved_change`] judges
/// other than it would without [`taken_out`].
const FREED_BY_TAKEOUT: &str = "freed by a takeout of the user";

/// The class of [`drew`] for the deletion of a reported copy that
/// [`took_its_last_place`] frees.
const LAST_PLACE: &str = "a reported copy the user deleted at its last place";

/// Whether each text of one file states a line, in order; and whether the
/// user's last cut of the line from it was overruled.
type FileHistory = (Vec<(By, bool)>, Option<bool>);

/// The user's deletion of a reported copy deleted the last place of its line:
/// another file held the line, and in each other file the
/// user's own cut, not overruled, took it out last. Each history ends with the
/// file at the save; the flag tells if the cut was overruled.
fn took_its_last_place(others: &[FileHistory]) -> bool {
    let held = |h: &[(By, bool)]| h.iter().any(|(_, has)| *has);
    others.iter().any(|(h, _)| held(h))
        && others.iter().all(|(h, overruled)| {
            let out = h.windows(2).rposition(|w| w[0].1 && !w[1].1);
            !h.last().is_some_and(|(_, has)| *has)
                && (!held(h)
                    || out.is_some_and(|i| h[i + 1].0 == By::User && *overruled == Some(false)))
        })
}

/// Each line that has a second row in `blocks`.
fn two_rows(blocks: &[Block]) -> Vec<EntityUri> {
    let mut seen = HashSet::new();
    let ids = blocks.iter().map(|b| b.id.clone());
    ids.filter(|id| !seen.insert(id.clone())).collect()
}

/// Say, without a red, each line with two rows in the store at rest, and the
/// creates of a line that the store held: there only the question of the store
/// before its write keeps the line from a second row.
fn say_double_rows(vault: &Vault) {
    for id in two_rows(&vault.store.blocks()) {
        drew(TWO_ROWS);
        eprintln!("RIG: {TWO_ROWS} for {}", id.id());
    }
    let creates = std::mem::take(&mut *vault.store.creates_of_held.lock().unwrap());
    for (id, pasted) in creates {
        let class = if pasted {
            CREATE_OF_PASTED
        } else {
            CREATE_OF_HELD
        };
        drew(class);
        eprintln!("RIG: {class}: {}", id.id());
    }
}

fn drawn(class: &str) -> usize {
    DRAWN
        .lock()
        .unwrap()
        .get(class)
        .copied()
        .unwrap_or_default()
}

fn drew(class: &'static str) {
    *DRAWN.lock().unwrap().entry(class).or_default() += 1;
}

async fn run(steps: &[Step], errors: &Errors) -> Result<(), TestCaseError> {
    run_seeded(steps, &SEED, errors).await
}

async fn run_seeded(steps: &[Step], seed: &Seed, errors: &Errors) -> Result<(), TestCaseError> {
    errors.0.lock().unwrap().clear();
    errors.1.lock().unwrap().clear();
    *errors.2.lock().unwrap() = Quarantines::default();
    let vault = Vault::boot_seeded(errors, seed, None).await;
    let result = run_on(&vault, steps, errors).await;
    say_double_rows(&vault);
    if let Err(e) = &result {
        report(&vault, &format!("the end of the red case {steps:?}: {e}"));
    }
    result
}

async fn run_on(vault: &Vault, steps: &[Step], errors: &Errors) -> Result<(), TestCaseError> {
    let mut deleted: Vec<Deletion> = Vec::new();
    let mut user_moved: Vec<(EntityUri, usize)> = Vec::new();
    let mut noticed: Vec<Pasted> = Vec::new();
    let mut refused: HashSet<PathBuf> = HashSet::new();
    let mut rested = Instant::now();
    let mut render_held = false;
    let mut wrong = Vec::new();
    let mut stale = Vec::new();
    let mut copies_left = Vec::new();
    let mut orphaned = Vec::new();
    let mut by_stale_save = Vec::new();
    let mut by_save_inside = Vec::new();
    let mut by_old_read = Vec::new();
    let mut copies_moved_out = Vec::new();
    let mut lost_below = HashSet::new();
    let mut failed_read_orphaned = Vec::new();
    let mut added_in_failed_read = HashSet::new();
    let mut deaths = 0;
    let mut since_rest = 0;
    let mut two_moves_at_once = HashSet::new();
    let mut words_lost = Vec::new();
    let mut words_untold = Vec::new();
    let mut texts_differ = Vec::new();
    let mut renamed: Vec<(EntityUri, Instant)> = Vec::new();
    let mut work: std::collections::VecDeque<Step> =
        steps.iter().cloned().chain([Step::Settle]).collect();
    while let Some(step) = work.pop_front() {
        vault.store.step.fetch_add(1, Ordering::SeqCst);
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
                let adds_before = vault.store.adds.lock().unwrap().len();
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
                    added_in_failed_read
                        .extend(vault.store.adds.lock().unwrap()[adds_before..].to_vec());
                    vault.settle().await;
                    *vault.store.fault.lock().unwrap() = None;
                }
            }
            Step::HolonUnfed(edits) => {
                for edit in edits {
                    assert_eq!(vault.store.edit(edit), 1);
                }
            }
            Step::Race { order, edit, line } => {
                let blocks = vault.store.blocks();
                let at = match edit {
                    Edit::Add { parent, .. } => nth_fitting(&blocks, *parent, &|_| true),
                    _ => picked(&blocks, edit),
                };
                let Some(path) = at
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
                    RaceOrder::SaveInsideHolonWrite => {
                        if vault.arm_save_inside_write(*line).is_none() {
                            continue;
                        }
                        [holon, Step::SavedInsideWrite]
                    }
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
            Step::SavedInsideWrite => {
                let deletion = vault.saved_inside_write().await;
                if let Some(d) = &deletion {
                    after_disk_deletion(&mut vault.store.moved.lock().unwrap(), &d.line);
                }
                deleted.extend(deletion);
            }
            Step::UserMove {
                line,
                to,
                paste_first,
            } => {
                if let Some(line) = vault.move_on_disk(*line, *to, *paste_first).await {
                    after_disk_deletion(&mut vault.store.moved.lock().unwrap(), &line);
                    user_moved.push((line, deleted.len()));
                }
            }
            Step::Type { line, waits, holon } => {
                vault.type_on_disk(*line, *waits, *holon).await;
            }
            // The judge of a deletion reads the file that the user saved, and a
            // refused file keeps the deletion to itself.
            Step::Crossing {
                renames: Some(_), ..
            }
            | Step::Unreadable { .. }
                if !(deleted.is_empty() && user_moved.is_empty()) =>
            {
                work.push_front(step);
                work.push_front(Step::Settle);
            }
            Step::Crossing {
                line,
                types,
                edit,
                wait,
                renames,
            } => {
                if renames.is_some() {
                    vault.store.recreate.store(true, Ordering::SeqCst);
                }
                let paths = vault.cross(*line, *types, edit, *wait, *renames).await;
                if let Some((from, to)) = paths {
                    let text = std::fs::read_to_string(&to).unwrap();
                    renamed.push((ids_in(&text).swap_remove(0), Instant::now()));
                    for p in noticed.iter_mut().filter(|p| p.to == from) {
                        p.to = to.clone();
                    }
                }
            }
            Step::Unreadable { file, then, wait } => {
                let path = vault.save_unreadable(*file).await;
                tokio::time::sleep(Duration::from_millis(*wait)).await;
                match then {
                    Then::Nothing => drew("step: an unreadable save, then nothing"),
                    Then::SavesReadable => {
                        drew("step: an unreadable save, then a readable one");
                        vault.save_on_disk(&path, str::to_string, None).await;
                    }
                    Then::Cuts(line) => {
                        drew("step: an unreadable save, then a cut");
                        work.push_front(Step::DiskIn {
                            line: *line,
                            waits: false,
                            path,
                        });
                    }
                }
            }
            Step::DiskOf {
                block,
                waits,
                start,
            } => {
                if *waits {
                    vault.next_write().await;
                }
                vault.start_state(*start, block).await?;
                let line = EntityUri::block(block);
                let d = vault
                    .delete_picked(Pick::Id(&line), None)
                    .await
                    .ok_or_else(|| {
                        TestCaseError::fail(format!(
                            "delete the line {block}: no file holds it as a leaf"
                        ))
                    })?;
                after_disk_deletion(&mut vault.store.moved.lock().unwrap(), &d.line);
                deleted.push(d);
            }
            Step::UserMoveOf {
                block,
                to,
                paste_first,
                start,
            } => {
                let began = Instant::now();
                while render_held && !holon_filesystem::crash_injection::render_held() {
                    assert!(
                        began.elapsed() < Duration::from_secs(10),
                        "RIG: NOTREACHED: no render came to the hold"
                    );
                    vault.tick().await;
                }
                vault.start_state(*start, block).await?;
                let (line, page) = (EntityUri::block(block), EntityUri::block(to));
                let line = vault
                    .move_picked(Pick::Id(&line), Pick::Id(&page), *paste_first)
                    .await
                    .ok_or_else(|| TestCaseError::fail(format!("move the line {block} to {to}: no file holds it as a leaf, or {to} has no file")))?;
                after_disk_deletion(&mut vault.store.moved.lock().unwrap(), &line);
                user_moved.push((line, deleted.len()));
            }
            Step::HoldRender(file) => {
                holon_filesystem::crash_injection::hold_next_render(vault.at(file));
                render_held = true;
            }
            Step::DeletedAtItsLastPlace { read_first } => {
                let (e, d) = vault.delete_at_the_last_place(*read_first).await;
                user_moved.push((e, deleted.len()));
                deleted.push(d);
            }
            Step::HoldAStatAcrossRest => vault.fs.hold_stat.store(true, Ordering::SeqCst),
            Step::HolonMoveAtRest { block, to } => {
                let (block, to) = (EntityUri::block(block), EntityUri::block(to));
                vault.store.move_as_holon(&block, &to);
                vault.settle().await;
                let wrong = vault.wrong_files(&HashSet::new());
                let at_rest = (vec![], vec![], HashSet::new());
                assert_eq!(wrong, at_rest, "RIG: the start is not at rest");
            }
            Step::MoveBeforeIngestDelete { block, to } => {
                *vault.store.move_before_delete.lock().unwrap() =
                    Some((EntityUri::block(block), EntityUri::block(to)));
            }
            Step::TextGoes { block, fed } => {
                vault.settle().await;
                let line = EntityUri::block(block);
                let without_word = |blocks: &mut Vec<Block>| {
                    let held = blocks.iter_mut().find(|b| b.id == line);
                    held.expect("RIG: the line").content = block.to_string();
                };
                if *fed {
                    vault.store.change(&line, without_word);
                    vault.store.deliver();
                } else {
                    without_word(&mut vault.store.world.store.lock().unwrap());
                }
                vault.settle().await;
            }
            Step::IngestDeletes { block, below } => {
                vault.settle().await;
                let lost = EntityUri::block(block);
                let stands = vault.store.world.block(&lost).map(|b| b.parent_id);
                assert_eq!(stands, Some(EntityUri::block(below)), "RIG: {block}");
                let params = StorageEntity::from([("id".into(), Value::String(lost.to_string()))]);
                vault.store.delete_in_tree(params).await.unwrap();
                vault.settle().await;
            }
            Step::PanicHoldingErrors => {
                let _held = errors.0.lock().unwrap();
                // No panic hook: the text of a wanted red is not in the log.
                std::panic::resume_unwind(Box::new(
                    "RIG self-test: a case panics while it holds the errors guard",
                ));
            }
            Step::HoldIngest { from, until } => {
                vault.fs.ingest_gate.lock().unwrap().hold = Some(IngestHold {
                    from: EntityUri::block(from),
                    until: EntityUri::block(until),
                    at: HoldAt::Armed,
                });
            }
            Step::InFile { block, file } => {
                let text = std::fs::read_to_string(vault.at(file)).unwrap();
                prop_assert!(
                    ids_in(&text).contains(&EntityUri::block(block)),
                    "{block} is not in {file} at rest: {text:?}"
                );
            }
            Step::Settle => {
                vault.fs.hold_ended();
                if std::mem::take(&mut render_held) {
                    holon_filesystem::crash_injection::release_render();
                }
                vault.settle().await;
                *vault.store.fault.lock().unwrap() = None;
                vault.store.under_way.lock().unwrap().clear();
                let touched = std::mem::take(&mut *vault.store.touched.lock().unwrap());
                for d in &mut deleted {
                    d.unsaved = vault.unsaved_at_rest(d);
                }
                let overrules = vault.conditions.overrules.lock().unwrap().clone();
                for d in &mut deleted {
                    if let Some(page) = overruled_at_the_read(d, &overrules) {
                        drew("deletions overruled at the read, their page a line since the save");
                        d.stale = Some(page);
                    }
                }
                vault.store.settled();
                let gone = std::mem::take(&mut *vault.store.gone.lock().unwrap());
                let at_rest = vault.store.blocks();
                for d in deleted.iter().filter(|d| {
                    !d.copy && d.stale.is_none() && !changed_after_the_save(d, &at_rest, &touched)
                }) {
                    match d.unsaved {
                        Unsaved::No if vault.adopted(d) => {
                            drew("deletions whose reported copy became the block")
                        }
                        Unsaved::No => drew("deletions that must hold"),
                        Unsaved::MayBeOfTheLine => drew("deletions exempt only by the net order"),
                        _ => {}
                    }
                }
                for d in came_back(
                    &deleted,
                    &at_rest,
                    |line| vault.store.world.block(line).is_some(),
                    |d| vault.adopted(d) || vault.stands_where_pasted(d),
                    &touched,
                ) {
                    let back = format!("{} came back", d.line.id());
                    eprintln!("RIG: {back} after {}", vault.calls_around(d));
                    wrong.push(format!(
                        "{back}: {}; {SAVE_REPLACED}: {}",
                        vault.file_and_notices(d),
                        vault.save_replaced(d)
                    ));
                }
                for _ in deleted.iter().filter(|d| vault.save_replaced(d)) {
                    drew(SAVE_REPLACED);
                }
                wrong.extend(copies_kept_wrong(
                    vault,
                    &user_moved,
                    &deleted,
                    &gone,
                    &touched,
                ));
                let kept = vault.kept_copies();
                copies_left.extend(kept.iter().map(|(path, id)| {
                    format!(
                        "{} in {}",
                        id.id(),
                        path.file_name().unwrap().to_string_lossy()
                    )
                }));
                let put_back = put_back_wrong(vault, &deleted, &touched, &kept);
                wrong.extend(put_back.wrong);
                wrong.extend(changed_after_a_refused_save_lost(
                    vault, &deleted, &touched, &gone,
                ));
                by_stale_save.extend(put_back.by_stale_save);
                by_save_inside.extend(put_back.by_save_inside);
                by_old_read.extend(put_back.by_old_read);
                copies_moved_out.extend(put_back.copies_moved_out);
                for (block, m) in vault.store.moved.lock().unwrap().iter() {
                    if deleted.iter().any(|d| lost_below_a_stale_save(d, block, m)) {
                        drew(LOST_BELOW_STALE_SAVE);
                        if vault.store.world.block(block).is_none() {
                            lost_below.insert(block.clone());
                        }
                    }
                }
                wrong.extend(copies_wrong(vault));
                // A later act on the line takes the place of its paste.
                noticed.retain(|p: &Pasted| {
                    !gone.contains(&p.line)
                        && user_moved.iter().all(|(line, _)| *line != p.line)
                        && deleted.iter().all(|d| d.line != p.line)
                });
                let (lost, beside_a_notice) =
                    user_moves_lost(vault, &user_moved, &deleted, &gone, &touched);
                wrong.extend(lost);
                noticed.extend(beside_a_notice);
                let by_ingest: HashSet<EntityUri> = {
                    let deleted_at = vault.store.deleted_at.lock().unwrap();
                    let since = deleted_at.iter().filter(|(_, at)| **at >= rested);
                    since.map(|(id, _)| id.clone()).collect()
                };
                let now = vault.store.blocks();
                let by_no_save = deleted_by_no_save(&by_ingest, &now, &deleted, &user_moved, &gone);
                wrong.extend(by_no_save);
                rested = Instant::now();
                let taken_out: Vec<_> = deleted
                    .iter()
                    .map(|d| (d.line.clone(), d.saved_at))
                    .collect();
                let by_the_user: Vec<_> = deleted
                    .iter()
                    .filter(|d| !d.copy)
                    .map(|d| (d.line.clone(), d.saved_at))
                    .collect();
                deleted.clear();
                vault.store.changed_at.lock().unwrap().clear();
                vault.store.taken_out.lock().unwrap().clear();
                user_moved.clear();
                vault.store.pasted.lock().unwrap().clear();
                vault.store.pasted_into.lock().unwrap().clear();
                vault.store.pasted_at.lock().unwrap().clear();
                let (plain, after_failed_read) = orphans(
                    &vault.store.blocks(),
                    &vault.held_in_files(),
                    &added_in_failed_read,
                );
                orphaned.extend(plain);
                failed_read_orphaned.extend(after_failed_read);
                let (files, left_behind, differ) = vault.wrong_files(&kept);
                refused = differ;
                for path in vault.files().into_values() {
                    if !std::fs::read_to_string(&path)
                        .unwrap()
                        .contains(UNREADABLE_LINE)
                    {
                        continue;
                    }
                    let path = canonical(&path);
                    if !vault.conditions.refused.lock().unwrap().contains(&path) {
                        wrong.push(format!("{UNREADABLE_UNTOLD}: {}", path.display()));
                    }
                    refused.insert(path);
                }
                let (lost, with_line, other_texts) =
                    vault.wrong_texts(&refused, &by_the_user, &taken_out);
                words_untold.extend(with_line);
                words_lost.extend(lost);
                texts_differ.extend(other_texts);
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
        let mut elsewhere = std::mem::take(&mut *vault.store.elsewhere.lock().unwrap());
        elsewhere.retain(|e| !e.refused);
        prop_assert!(
            elsewhere.is_empty(),
            "{PREDECESSOR_ELSEWHERE}: {elsewhere:?}"
        );
    }
    let forced = vault.store.move_before_delete.lock().unwrap().take();
    prop_assert!(
        forced.is_none(),
        "RIG: the forced move of {forced:?} did not happen"
    );
    let invented = vault.fs.invented_on_disk();
    let mut refusals = refusals_disagreeing(vault);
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
    let at_rest = vault.store.blocks();
    let still_below: Vec<(usize, EntityUri, EntityUri)> =
        std::mem::take(&mut *vault.store.deleted_over.lock().unwrap())
            .into_iter()
            .filter(|(_, _, left)| at_rest.iter().any(|b| b.id == *left))
            .collect();
    if !still_below.is_empty() {
        eprintln!(
            "{} blocks below a deleted block are still in the store \
             (step, deleted, below): {still_below:?} in the case {steps:?}",
            still_below.len()
        );
    }
    let mut moved = std::mem::take(&mut *vault.store.moved.lock().unwrap());
    lost_below.retain(|block| moved.contains_key(block) && at_rest.iter().all(|b| b.id != *block));
    moved.retain(|block, _| !lost_below.contains(block));
    let (mut back, mut elsewhere, by_overrule) = lost_moves(&moved, &at_rest, &|block, m, now| {
        overrule_of_a_move(vault, block, m, now)
    });
    let mut by_rename = Vec::new();
    let mut told = Vec::new();
    for lost in [&mut back, &mut elsewhere] {
        told.extend(told_of(
            lost,
            &moved,
            &vault.conditions.heard.lock().unwrap(),
        ));
        by_rename.extend(lost.extract_if(.., |entry| {
            let (line, _) = entry.split_once(" moved from ").expect("a lost move");
            let m = &moved[&EntityUri::block(line)];
            let pages = [m.from_page.clone(), page_of(&at_rest, &m.to)];
            !entry.ends_with(", the store has None")
                && renamed
                    .iter()
                    .any(|(page, at)| *at >= m.at && pages.iter().flatten().any(|p| p == page))
        }));
    }
    let in_the_window: Vec<&EntityUri> = {
        let named = vault.conditions.named.lock().unwrap();
        let reads = vault.store.reads.lock().unwrap();
        let deleted_at = vault.store.deleted_at.lock().unwrap();
        let saved_without = vault.store.saved_without.lock().unwrap();
        moved
            .iter()
            .filter(|(block, m)| {
                in_the_2050_window(&Window {
                    saved: saved_without.get(*block).copied(),
                    reads: reads
                        .iter()
                        .filter(|(_, doc)| Some(doc) == m.from_page.as_ref())
                        .map(|(at, _)| *at)
                        .collect(),
                    moved: m.at,
                    deleted: deleted_at.get(*block).copied(),
                    at_rest: at_rest
                        .iter()
                        .find(|b| b.id == **block)
                        .map(|b| b.parent_id.clone()),
                    named: named.iter().any(|(_, b)| b == *block),
                })
            })
            .map(|(block, _)| block)
            .collect()
    };
    let unknown_now = || -> std::collections::BTreeSet<usize> {
        let gone_at = vault.store.gone_at.lock().unwrap().clone();
        let died = errors.2.lock().unwrap().died.clone();
        let reports = errors.0.lock().unwrap().clone();
        let unknown = reports
            .iter()
            .enumerate()
            // The walk of a moved subtree reads its children one parent at a
            // time, so a second move between two reads of one burst shows it a
            // block twice.
            .filter(|(n, e)| !(two_moves_at_once.contains(n) && e.contains(SUBTREE_TWICE)))
            .filter(|(n, _)| !errors.a_lifted_copy_quarantine(*n))
            .filter(|(n, _)| !errors.a_lifted_slug_refusal(*n))
            .filter(|(n, e)| !planted_report(e) && !death_of_1937(e, died.get(n), &gone_at));
        unknown.map(|(n, _)| n).collect()
    };
    let mut unknown_at = std::collections::BTreeSet::new();
    let holon_deleted: HashSet<String> = vault
        .store
        .gone_at
        .lock()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    let left = (!noticed.is_empty() || !refused.is_empty()).then(|| {
        vault
            .store
            .stop_copy(vault.root.path(), "the end of the case")
    });
    if !refused.is_empty() {
        drew(REFUSED_AS_SAVED);
        eprintln!("RIG: {REFUSED_AS_SAVED}: {refused:?}");
        // The correction may lift a quarantine, which must excuse no report
        // from before it.
        unknown_at.extend(unknown_now());
        wrong.extend(wrong_after_a_correction(vault, &refused, &holon_deleted).await);
    }
    vault
        .shutdown
        .shutdown(Duration::from_secs(10))
        .await
        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
    unknown_at.extend(unknown_now());
    let gone_at = vault.store.gone_at.lock().unwrap().clone();
    let died = errors.2.lock().unwrap().died.clone();
    for (n, death) in errors.0.lock().unwrap().iter().enumerate() {
        if death_of_1937(death, died.get(&n), &gone_at) {
            drew(DEATH_OF_1937);
            note_known("stream-death-on-a-deleted-block");
            eprintln!("{DEATH_OF_1937}, number {}: {death}", drawn(DEATH_OF_1937));
        }
    }
    let mut unknown: Vec<String> = unknown_at
        .iter()
        .map(|n| errors.0.lock().unwrap()[*n].clone())
        .collect();
    // The pin does not excuse the errors beside a kept copy.
    let lifted_2009 = copies_left.is_empty() && {
        let quarantines = errors.2.lock().unwrap();
        let c = EntityUri::block("c");
        vault.files().get(&page("Notes")).is_some_and(|notes| {
            let notes = canonical(notes);
            a_lifted_2009_quarantine(&Lifted2009 {
                foundf: format!("{steps:?}")
                    == format!("{:?}", a_line_holon_moved_below_a_deleted_line()),
                reports: unknown_at
                    .iter()
                    .map(|n| quarantines.failed_ingests.get(n))
                    .collect(),
                cleared: quarantines.cleared.contains(&notes),
                quarantined: quarantines.quarantined.contains(&notes),
                notes,
                c_in_store: at_rest.iter().any(|b| b.id == c),
                c_in_its_file: page_of(&at_rest, &c)
                    .and_then(|p| vault.files().remove(&p))
                    .is_some_and(|path| {
                        groups_in(&std::fs::read_to_string(path).unwrap())
                            .iter()
                            .any(|(parent, lines)| *parent == c || lines.contains(&c))
                    }),
            })
        })
    };
    let excused_2009 = if lifted_2009 {
        std::mem::take(&mut unknown)
    } else {
        Vec::new()
    };
    if !noticed.is_empty() {
        drew(KEPT_BESIDE_A_NOTICE);
        eprintln!("RIG: {KEPT_BESIDE_A_NOTICE}: {noticed:?}");
    }
    if let Some(left) = left {
        let root = vault.root.path();
        let again =
            wrong_after_a_restart(left, root, errors, &noticed, &refused, &holon_deleted).await;
        wrong.extend(again);
    }
    prop_assert!(orphaned.is_empty(), "{ORPHAN}: {orphaned:?}");
    prop_assert!(refusals.is_empty(), "{REFUSAL_DISAGREES}: {refusals:?}");
    prop_assert!(
        while_idle == 0,
        "the write-back works at rest: {while_idle} file calls while idle: {idle_calls:#?}"
    );
    let all_in_the_window = !elsewhere.is_empty()
        && elsewhere.iter().all(|e| {
            in_the_window
                .iter()
                .any(|b| e.starts_with(&format!("{} moved from ", b.id())))
        });
    let mut lost_below: Vec<String> = lost_below.iter().map(|b| b.id().to_string()).collect();
    lost_below.sort();
    copies_left.sort();
    copies_left.dedup();
    let each = by_overrule.iter().all(|e| e.contains(AS_2076));
    // One text, so that no class hides another one.
    let classes = [
        (!by_overrule.is_empty()).then(|| {
            let each = if each { EACH_AS_2076 } else { "" };
            format!("{MOVED_LOST}{each}: {}", by_overrule.join("\n"))
        }),
        class_red(LOST_AFTER_THE_READ, &by_old_read),
        lifted_2009.then(|| format!("{LIFTED_2009}: {excused_2009:?}")),
        class_red(STALE_SAVE_INSIDE, &by_save_inside),
        class_red(OLD_FILE_KEEPS, &stale),
        class_red(MOVED_BACK, &back),
        class_red(MOVE_LOST_AT_A_RENAME, &by_rename),
        class_red(MOVE_LOST_AND_TOLD, &told),
        class_red(STALE_SAVE, &by_stale_save),
        class_red(LOST_BELOW_STALE_SAVE, &lost_below),
        class_red(COPY_MOVED_OUT, &copies_moved_out),
        class_red(FAILED_READ_ORPHAN, &failed_read_orphaned),
        class_red(COPY_KEPT, &copies_left),
        class_red(WORD_LOST, &words_lost),
        class_red(WORD_UNTOLD, &words_untold),
        class_red(TEXTS_DIFFER, &texts_differ),
    ]
    .into_iter()
    .flatten();
    let (with_the_line, elsewhere) = if all_in_the_window {
        (Vec::new(), elsewhere)
    } else {
        let cuts = vault.store.user_cuts.lock().unwrap();
        let edited = vault.store.edited.lock().unwrap();
        let heard = vault.conditions.heard.lock().unwrap();
        gone_by_the_user(elsewhere, &cuts, &edited, &heard)
    };
    let losses: Vec<String> = if all_in_the_window {
        Some(format!("{DELETED_IN_THE_2050_WINDOW}: {elsewhere:?}"))
    } else {
        (!elsewhere.is_empty()).then(|| put_elsewhere(&elsewhere))
    }
    .into_iter()
    .chain(class_red(MOVE_OF_A_DELETED_LINE, &with_the_line))
    .chain(classes)
    .collect();
    // The known-red rows match the first line only.
    let beside = if invented.is_empty() && wrong.is_empty() && losses.is_empty() {
        "beside it: nothing at rest, no loss class".to_string()
    } else {
        format!(
            "beside it, at rest: {invented:?} {wrong:?} classes: [{}]",
            losses.join(" | ").replace('\n', " ")
        )
    };
    prop_assert!(
        unknown.is_empty(),
        "the write-back reports {unknown:?}\n{beside}"
    );
    prop_assert!(
        invented.is_empty() && wrong.is_empty(),
        "{} orders that nobody made: {invented:?} at rest: {wrong:?} reported: {:?}\n{beside}",
        invented.len(),
        errors.0.lock().unwrap()
    );
    prop_assert!(losses.is_empty(), "{}", losses.join(ALSO));
    Ok(())
}

/// A file text the user saved without the line `line`.
struct Saved {
    path: PathBuf,
    line: EntityUri,
    /// The file text the user read.
    text: String,
    left: String,
    /// [`Errors::other_copies`] just before the save.
    copies: HashSet<PathBuf>,
}

/// Whether a block a user save deleted is lost because the save is from a read
/// older than Holon's last write of the file. Not when the save landed before
/// Holon read that write back and the user did not read the block.
fn lost_to_a_stale_save(older_read: bool, before_read_back: bool, in_read: bool) -> bool {
    older_read && (in_read || !before_read_back)
}

/// A line the user deleted on disk; `copy` when it was a reported copy of a
/// block whose page has another file. `after` is the number of the last Holon
/// change before the deletion.
#[derive(Debug, Clone)]
struct Deletion {
    line: EntityUri,
    /// As [`Vault::files`] resolved it before the save.
    path: PathBuf,
    copy: bool,
    after: u64,
    /// The Holon change of the line or below it that the replaced file text
    /// did not show yet: the line goes back into the file.
    unsaved: Unsaved,
    /// The line and the blocks below it in the store when the user saved.
    below: HashSet<EntityUri>,
    /// The block the file's `#+ID` names when the store held it as a page at
    /// the save.
    page: Option<EntityUri>,
    /// That block when the store held it as no page at the save, or at the
    /// read of it ([`overruled_at_the_read`]): the save is overruled.
    stale: Option<EntityUri>,
    /// The file text the user saved.
    left: String,
    /// When the save of `left` began.
    saved_at: Instant,
    /// The blocks of `below` that the file text the user read did not show
    /// below the line.
    unseen_below: HashSet<EntityUri>,
    /// The blocks of `below` that the save took out unseen: they stood in the
    /// write of Holon that it replaced, and Holon had read that write back.
    replaced_below: HashSet<EntityUri>,
    /// The line with its siblings and their parent in the text the user read.
    read: Option<Group>,
    /// The save landed in this store state or a later one.
    since: usize,
    /// Whether Holon had changed the line since the last settle at the save.
    touched: bool,
    stale_save: Option<StaleSave>,
    /// The files with a reported copy of the line that the user deleted from
    /// the file of its owner, just before the save.
    copies: HashSet<PathBuf>,
    /// Another file stated the line right after the save.
    held_elsewhere: bool,
    /// The page of the file when the store held the line there at the save.
    home: Option<EntityUri>,
}

/// Whether a copy of the line of `d` that Holon reported before the save is
/// the block now: the file `owner` of its page is that copy's, and its `text`
/// holds the line.
fn copy_became_the_block(d: &Deletion, owner: &Path, text: &str) -> bool {
    d.copies.contains(&canonical(owner)) && ids_in(text).contains(&d.line)
}

/// When a user save from a read older than Holon's last write of the file
/// landed ([`lost_to_a_stale_save`]).
#[derive(Debug, Clone, Copy, PartialEq)]
enum StaleSave {
    /// Between Holon's write and its read-back, by a
    /// [`RaceOrder::SaveInsideHolonWrite`].
    InsideWrite,
    BeforeReadBack,
    AfterReadBack,
}

/// `line` and the blocks that the file `text` shows below it.
fn shown_below(text: &str, line: &EntityUri) -> HashSet<EntityUri> {
    let mut found = HashSet::from([line.clone()]);
    // A parent stands before its lines.
    for (parent, lines) in groups_in(text) {
        if found.contains(&parent) {
            found.extend(lines);
        }
    }
    found
}

/// Whether the store lost `block` with the line of `d`: Holon had moved it
/// below the line before the stale save, and the user had not read that.
fn lost_below_a_stale_save(d: &Deletion, block: &EntityUri, moved: &Moved) -> bool {
    d.stale_save == Some(StaleSave::AfterReadBack)
        && *block != d.line
        && d.unseen_below.contains(block)
        && moved.change <= d.after
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Unsaved {
    No,
    OfTheLine,
    BelowTheLine,
    /// The line is net-moved ([`moved_among`]) by Holon in some store state
    /// the save can meet, but the rig cannot demand it back: it may stay gone.
    MayBeOfTheLine,
    /// Another file owns the line: Holon moved it there, or it is a page.
    Elsewhere,
}

impl Unsaved {
    /// The file did not show Holon's change of the line or below it: the
    /// line goes back into its file.
    fn put_back(self) -> bool {
        matches!(self, Unsaved::OfTheLine | Unsaved::BelowTheLine)
    }
}

/// Which Holon change of `line`, or of a block below it, the file `text` the
/// user replaced does not show: a block absent, below another parent, or
/// net-moved among its siblings. The order of `line` itself comes at rest
/// ([`Vault::unsaved_at_rest`]). A block below the line that is absent counts
/// not when `taken_out` holds Holon's latest change of it. The place of `line`
/// itself counts not when it is the user's `own_paste` ([`deletes_own_paste`]).
fn unsaved_change(
    text: &str,
    blocks: &[Block],
    touched: &HashMap<EntityUri, u64>,
    moved: &HashMap<EntityUri, Moved>,
    line: &EntityUri,
    taken_out: &HashMap<EntityUri, Option<u64>>,
    own_paste: bool,
) -> Unsaved {
    let file_page = groups_in(text).first().map(|(page, _)| page.clone());
    let owner = page_of(blocks, line);
    let holon_moved_out = moved
        .iter()
        .any(|(block, m)| m.from_page == file_page && below(blocks, block).contains(line));
    if owner != file_page && (holon_moved_out || owner.as_ref() == Some(line)) {
        return Unsaved::Elsewhere;
    }
    let below = below(blocks, line);
    if !below.iter().any(|id| touched.contains_key(id)) {
        return Unsaved::No;
    }
    let groups = groups_in(text);
    let in_file = |parent: &EntityUri| -> Vec<EntityUri> {
        let group = groups.iter().find(|(p, _)| p == parent);
        group.map(|(_, lines)| lines.clone()).unwrap_or_default()
    };
    let shown = |id: &EntityUri| {
        if own_paste && id == line {
            return true;
        }
        let block = blocks.iter().find(|b| b.id == *id).expect("a store block");
        let file = in_file(&block.parent_id);
        file.contains(id)
            && (id == line
                || !moved_among(&file, &children_of(blocks, &block.parent_id)).contains(id))
    };
    let seen_out = |id: &EntityUri| {
        taken_out
            .get(id)
            .is_some_and(|c| touched.get(id) == c.as_ref())
    };
    if !shown(line) {
        Unsaved::OfTheLine
    } else if below.iter().any(|id| !shown(id) && !seen_out(id)) {
        Unsaved::BelowTheLine
    } else {
        Unsaved::No
    }
}

/// Whether the user, who reads `text` in the file `path`, deletes `line` where
/// the user pasted it: the file states it, the user cut
/// it from another file that showed Holon's last change of it (`cuts`, as
/// [`taken_out`]), and Holon changed it neither since the move began
/// (`at_paste`) nor since the cut. `now` is Holon's last change of it.
fn deletes_own_paste(
    text: &str,
    path: &Path,
    line: &EntityUri,
    pasted_into: Option<&PathBuf>,
    at_paste: Option<Option<u64>>,
    cuts: &Cuts,
    now: Option<u64>,
) -> bool {
    let stated = pasted_into.is_some_and(|into| into == path) && ids_in(text).contains(line);
    let cut_seen = cuts
        .iter()
        .any(|((from, id), change)| id == line && from != path && *change == now);
    let unchanged = at_paste == Some(now);
    stated && cut_seen && unchanged
}

/// Whether the user's later deletion `again` takes out the line that Holon put
/// back after the deletion `d`: a notice names the
/// put-back (`noticed`), Holon wrote the line between the two saves into the
/// file the user then read, and that text showed Holon's last change of the
/// line (`cuts`, as [`taken_out`]). `now` is that change at rest, so a change
/// after the read counts too.
fn deletes_the_put_back(
    d: &Deletion,
    again: &Deletion,
    texts: &HashMap<PathBuf, Vec<FileText>>,
    noticed: bool,
    cuts: &Cuts,
    now: Option<u64>,
) -> bool {
    let path = canonical(&again.path);
    let saved = save_of(&texts[&path], again);
    // Both saves can leave the same text, so the first is the last one before
    // `again`.
    let first = texts[&canonical(&d.path)]
        .iter()
        .rfind(|t| t.by == By::User && t.text == d.left && t.ended < saved.started);
    let written = first.is_some_and(|first| {
        texts[&path].iter().any(|t| {
            matches!(t.by, By::HolonWrite | By::HolonReplace)
                && t.holds(&d.line)
                && first.ended < t.ended
                && t.ended < saved.started
        })
    });
    let read = again.read.is_some();
    let all_seen = again.unsaved == Unsaved::No && again.stale.is_none();
    let unchanged = cuts.get(&(path, d.line.clone())) == Some(&now);
    noticed && written && read && all_seen && unchanged
}

/// Whether a user save took the line out of its file: the save was written, of
/// no copy, not overruled, and the text the user read showed each change of
/// Holon of the line and below it.
fn taken_out(written: bool, copy: bool, overruled: bool, unsaved: Unsaved) -> bool {
    written && !copy && !overruled && unsaved == Unsaved::No
}

/// The blocks of [`taken_out`] that a user save took out of the file `path`.
fn taken_out_of(all: &Cuts, path: &Path) -> HashMap<EntityUri, Option<u64>> {
    all.iter()
        .filter(|((p, _), _)| p == path)
        .map(|((_, id), change)| (id.clone(), *change))
        .collect()
}

/// The block the `#+ID` of the file `text` names, when `blocks` hold it as a
/// page or as no page, as `page` says.
fn held_as(text: &str, blocks: &[Block], page: bool) -> Option<EntityUri> {
    let named = groups_in(text).first().map(|(page, _)| page.clone())?;
    blocks
        .iter()
        .find(|b| b.id == named && b.is_page() == page)
        .map(|b| b.id.clone())
}

/// The deletions that should have put their line back, because Holon's change
/// of it or below it was not in the file yet: the store and a file hold the
/// line, the condition names the deleted block Holon changed, no other file
/// owns the line, and no file edit of the deleted blocks is overruled into a
/// conflict copy. A line gone from the store is a loss with its own class; a
/// wrong conflict copy never is.
fn put_back_wrong(
    vault: &Vault,
    deleted: &[Deletion],
    touched: &HashMap<EntityUri, u64>,
    kept: &HashSet<(PathBuf, EntityUri)>,
) -> PutBack {
    let held = vault.held_in_files();
    let named = vault.conditions.named.lock().unwrap().clone();
    let overrules = vault.conditions.overrules.lock().unwrap().clone();
    let mut wrong = Vec::new();
    let mut by_stale_save = Vec::new();
    let mut by_save_inside = Vec::new();
    let mut by_old_read = Vec::new();
    let mut copies_moved_out = Vec::new();
    let files = vault.files();
    let blocks = vault.store.blocks();
    let holds = |path: &Path, id: &EntityUri| {
        groups_in(&std::fs::read_to_string(path).unwrap())
            .into_iter()
            .any(|(parent, lines)| parent == *id || lines.contains(id))
    };
    // Holon moved the line, or made an ancestor a page or moved it, after the
    // save: another file owns the line now, as for `Unsaved::Elsewhere`.
    let owned_elsewhere_now = |d: &Deletion| {
        let mut chain = vec![d.line.clone()];
        for _ in 0..blocks.len() {
            let Some(up) = blocks
                .iter()
                .find(|b| b.id == *chain.last().unwrap() && !b.is_page())
            else {
                break;
            };
            chain.push(up.parent_id.clone());
        }
        d.unsaved != Unsaved::Elsewhere
            && page_of(&blocks, &d.line)
                .and_then(|page| files.get(&page))
                .is_some_and(|owner| *owner != d.path)
            && chain
                .iter()
                .any(|id| touched.get(id).is_some_and(|change| *change > d.after))
    };
    for d in deleted
        .iter()
        .filter(|d| !d.copy && (d.unsaved == Unsaved::Elsewhere || owned_elsewhere_now(d)))
    {
        let line = d.line.id();
        if vault.store.world.block(&d.line).is_none() {
            wrong.push(format!("{line} is gone though another file owns it"));
        }
        let owner = page_of(&blocks, &d.line).and_then(|page| files.get(&page));
        if !owner.is_some_and(|path| holds(path, &d.line)) {
            wrong.push(format!(
                "{line} is not in the file of its owning page {owner:?}"
            ));
        }
        if owner != Some(&d.path)
            && d.path.exists()
            && holds(&d.path, &d.line)
            && !kept.contains(&(canonical(&d.path), d.line.clone()))
        {
            let back = format!(
                "{line} is back in {} that does not own it",
                d.path.display()
            );
            if vault.copy_moved_out(d) {
                drew(COPY_MOVED_OUT);
                copies_moved_out.push(back);
            } else {
                wrong.push(back);
            }
        }
        if owned_elsewhere_now(d) {
            let below_now = below(&blocks, &d.line);
            wrong.extend(notices_against(d, &below_now, &overrules, deleted, true));
        }
    }
    let changed_after = |d: &Deletion| {
        d.unsaved == Unsaved::No
            && d.stale.is_none()
            && vault.store.world.block(&d.line).is_some()
            && changed_after_the_save(d, &blocks, touched)
    };
    let may_be_back = |d: &Deletion| {
        d.unsaved == Unsaved::MayBeOfTheLine
            && d.stale.is_none()
            && vault.store.world.block(&d.line).is_some()
    };
    for (i, d) in deleted.iter().enumerate().filter(|(_, d)| {
        !d.copy
            && !owned_elsewhere_now(d)
            && (d.unsaved.put_back() || changed_after(d) || may_be_back(d))
    }) {
        let gone = vault.store.world.block(&d.line).is_none();
        let answered = vault.store.answered(&d.line, &d.below, d.page.as_ref());
        let out = match d.stale_save {
            None if gone && all_after_their_reads(&answered) => {
                drew(LOST_AFTER_THE_READ);
                &mut by_old_read
            }
            None => &mut wrong,
            Some(StaleSave::InsideWrite) => {
                drew(STALE_SAVE_INSIDE);
                if gone {
                    &mut by_save_inside
                } else {
                    &mut wrong
                }
            }
            Some(StaleSave::BeforeReadBack | StaleSave::AfterReadBack) => {
                drew(STALE_SAVE);
                if gone { &mut by_stale_save } else { &mut wrong }
            }
        };
        let line = d.line.id();
        let below_now = below(&blocks, &d.line);
        let names = |id: &EntityUri| named.contains(&(DELETED_CHANGED, id.clone()));
        let deleted_again = gone
            && deleted[i + 1..]
                .iter()
                .rfind(|later| !later.copy && later.line == d.line)
                .is_some_and(|again| {
                    deletes_the_put_back(
                        d,
                        again,
                        &vault.fs.texts.lock().unwrap(),
                        names(&d.line),
                        &vault.store.taken_out.lock().unwrap(),
                        touched.get(&d.line).copied(),
                    )
                });
        if deleted_again {
            drew(DELETED_AGAIN);
            eprintln!(
                "RIG: {DELETED_AGAIN}: {line}, else: {line} is gone though Holon's change was not in the file: {answered:?}"
            );
        } else {
            if gone {
                out.push(format!(
                    "{line} is gone though Holon's change was not in the file: {answered:?}"
                ));
            }
            if !held.contains(&d.line) {
                out.push(format!("{line} is not back in a file"));
            }
        }
        // A later save deleted an ancestor that holds d now; the ancestor's
        // put-back takes d along.
        let ancestor_put_back = deleted[i + 1..].iter().any(|later| {
            !later.copy
                && names(&later.line)
                && vault.store.world.block(&later.line).is_some()
                && held.contains(&later.line)
                && below(&blocks, &later.line).contains(&d.line)
                && !groups_in(&later.left)
                    .iter()
                    .any(|(parent, lines)| *parent == d.line || lines.contains(&d.line))
        });
        let condition = ancestor_put_back
            || match d.unsaved {
                Unsaved::OfTheLine => names(&d.line),
                Unsaved::BelowTheLine => d.below.iter().any(names),
                _ => below_now.iter().any(names),
            };
        if !condition {
            out.push(format!(
                "no condition names the put-back of {line}: {named:?}"
            ));
        }
        wrong.extend(notices_against(d, &below_now, &overrules, deleted, false));
    }
    for (d, block) in deleted
        .iter()
        .filter_map(|d| d.stale.as_ref().map(|stale| (d, stale)))
    {
        if !overrules.iter().any(|o| holds_the_save(o, d, block)) {
            let texts = vault.fs.texts.lock().unwrap();
            let last = texts[&d.path].iter().rfind(|t| t.by == By::User);
            let last = &last.expect("RIG: the save of a deletion").text;
            if overrules
                .iter()
                .any(|o| holds_the_text(o, &d.path, last, block))
            {
                // `scripts/org-sync-series.py` reads this line.
                eprintln!(
                    "RIG: the save deleting {} is not the last, and a notice naming {} gives a copy with the last save word for word",
                    d.line.id(),
                    block.id()
                );
            }
            wrong.push(format!(
                "the save deleting {} names {} that the store holds as no page, and no conflict copy holds the save with a notice naming it: {overrules:?}",
                d.line.id(),
                block.id()
            ));
        }
    }
    PutBack {
        wrong,
        by_stale_save,
        by_save_inside,
        by_old_read,
        copies_moved_out,
    }
}

/// The reds of [`put_back_wrong`].
struct PutBack {
    wrong: Vec<String>,
    by_stale_save: Vec<String>,
    by_save_inside: Vec<String>,
    by_old_read: Vec<String>,
    copies_moved_out: Vec<String>,
}

const DELETED_CHANGED: &str = "deleted_block_changed_in_holon";

/// The write-back conditions the rig observes, by kind and block, and apart
/// the overrules.
#[derive(Default)]
struct Conditions {
    named: Mutex<Vec<(&'static str, EntityUri)>>,
    overrules: Mutex<Vec<Overrule>>,
    /// The files whose refusal stands, as [`canonical`].
    refused: Mutex<HashSet<PathBuf>>,
    /// Every notice of the session, in order, also the ones no judge reads.
    heard: Mutex<Vec<Heard>>,
    world: World,
}

/// One call of [`WritebackDisclosure`], with the names of its files.
#[derive(Debug, Clone)]
struct Heard {
    notice: &'static str,
    files: Vec<String>,
    /// The blocks that it is about, never the page that owns one.
    blocks: Vec<String>,
    detail: String,
    /// The files that hold a copy of the block, as [`canonical`].
    copies: Vec<PathBuf>,
    at: Instant,
}

/// Takes back the notice of a file that its detail names.
const FILE_CLEARED: &str = "file_condition_cleared";

/// Each other notice that takes earlier ones back, with these.
const TAKES_BACK: [(&str, &[&str]); 6] = [
    ("block_in_one_file_again", &["block_in_two_files"]),
    (
        "deleted_block_gone_from_file",
        &["deleted_block_kept_in_file"],
    ),
    ("undone_deletion_resolved", &["deletion_undone"]),
    (
        "ingest_recovered",
        &["ingest_refused", "vault_file_emptied"],
    ),
    ("writeback_resumed", &["writeback_stalled"]),
    ("writeback_faithful", &["writeback_lossy"]),
];

impl Heard {
    fn tells_of(&self, line: &str, since: Instant) -> bool {
        self.at >= since && self.blocks.iter().any(|id| id == line)
    }

    /// Whether this notice takes back `earlier`, of the same block or file.
    fn takes_back(&self, earlier: &Heard) -> bool {
        let of_its_kind = TAKES_BACK
            .iter()
            .any(|(end, of)| *end == self.notice && of.contains(&earlier.notice))
            || self.notice == FILE_CLEARED && self.detail.replace('-', "_") == earlier.notice;
        of_its_kind
            && self.blocks.first() == earlier.blocks.first()
            && (self.files.is_empty() || self.files.first() == earlier.files.first())
    }
}

/// The notices that a person can still read: no later one took them back.
fn standing(heard: &[Heard]) -> impl Iterator<Item = &Heard> {
    heard.iter().enumerate().filter_map(|(at, h)| {
        let ends = h.notice == FILE_CLEARED || TAKES_BACK.iter().any(|(end, _)| *end == h.notice);
        let taken_back = heard[at..].iter().any(|later| later.takes_back(h));
        (!ends && !taken_back).then_some(h)
    })
}

/// A notice of an overruled edit.
#[derive(Debug, Clone)]
struct Overrule {
    id: EntityUri,
    /// The path as [`canonical`] at the notice, comparable to a
    /// [`Deletion::path`].
    file: PathBuf,
    /// The conflict copy, and the text it must hold.
    copy: PathBuf,
    text: String,
    /// The file's edit lost, and the store held the block as no page then.
    as_line: bool,
    /// What Holon did to the block, for a file edit Holon overruled.
    change: Option<holon_conditions::HolonChange>,
}

impl Conditions {
    fn hear(&self, notice: &'static str, files: &[&Path], blocks: &[&EntityUri], detail: &str) {
        self.hear_copies(notice, files, blocks, detail, &[]);
    }

    fn hear_copies(
        &self,
        notice: &'static str,
        files: &[&Path],
        blocks: &[&EntityUri],
        detail: &str,
        copies: &[&Path],
    ) {
        self.heard.lock().unwrap().push(Heard {
            notice,
            files: files
                .iter()
                .map(|f| f.file_name().unwrap().to_string_lossy().into_owned())
                .collect(),
            blocks: blocks.iter().map(|id| id.id().to_string()).collect(),
            detail: detail.to_string(),
            copies: copies.iter().map(|file| canonical(file)).collect(),
            at: Instant::now(),
        });
    }

    /// Whether the session refused `file` and did not take it in since.
    fn refuses(&self, file: &str) -> bool {
        let heard = self.heard.lock().unwrap();
        let mut of_file = heard.iter().filter(|h| h.files.iter().any(|f| f == file));
        of_file
            .rfind(|h| ["ingest_refused", "ingest_recovered"].contains(&h.notice))
            .is_some_and(|h| h.notice == "ingest_refused")
    }

    fn overruled(
        &self,
        id: &EntityUri,
        file: &Path,
        text: &str,
        copy: &Path,
        change: Option<holon_conditions::HolonChange>,
    ) {
        let file_lost = change.is_some();
        let line = self.world.block(id).is_some_and(|b| !b.is_page());
        self.overrules.lock().unwrap().push(Overrule {
            id: id.clone(),
            file: canonical(file),
            copy: copy.to_path_buf(),
            text: text.to_string(),
            as_line: file_lost && line,
            change,
        });
    }
}

/// The page the file of `d` names, when Holon made it a line after the save
/// and then overruled that save.
fn overruled_at_the_read(d: &Deletion, overrules: &[Overrule]) -> Option<EntityUri> {
    let page = d.page.as_ref()?;
    overrules
        .iter()
        .any(|o| o.as_line && o.id == *page && o.file == d.path && o.text == d.left)
        .then(|| page.clone())
}

/// Whether the notice `o` is of the overruled save of `d`, whose file names
/// `block`, and its conflict copy holds the saved text.
fn holds_the_save(o: &Overrule, d: &Deletion, block: &EntityUri) -> bool {
    holds_the_text(o, &d.path, &d.left, block)
}

/// Whether the notice `o` is of the overruled save `text` of the file, which
/// names `block`, and its conflict copy holds `text`.
fn holds_the_text(o: &Overrule, file: &Path, text: &str, block: &EntityUri) -> bool {
    o.id == *block
        && o.file == file
        && o.text == text
        && std::fs::read_to_string(&o.copy).is_ok_and(|held| held == text)
}

/// The red for the overrules of `d.line` or a block below it, when Holon put
/// the line back or its `owned_elsewhere` page holds it. An overrule of
/// another file does not count when an overruled deletion of that file demands
/// it.
fn notices_against(
    d: &Deletion,
    below_now: &HashSet<EntityUri>,
    overrules: &[Overrule],
    deleted: &[Deletion],
    owned_elsewhere: bool,
) -> Option<String> {
    let demanded = |o: &Overrule| {
        deleted
            .iter()
            .any(|other| other.stale.as_ref() == Some(&o.id) && other.path == o.file)
    };
    let against: Vec<&Overrule> = overrules
        .iter()
        .filter(|o| d.below.contains(&o.id) || below_now.contains(&o.id))
        .filter(|o| o.file == d.path || !demanded(o))
        .collect();
    let line = d.line.id();
    let what = match owned_elsewhere {
        true => format!("{line} that another file owns now"),
        false => format!("the put-back of {line}"),
    };
    (!against.is_empty()).then(|| format!("a conflict copy for {what}: {against:?}"))
}

/// The conflict copies that lose the text a condition put there, or that are
/// the only file of their page.
fn copies_wrong(vault: &Vault) -> Vec<String> {
    let (files, on_disk) = files_in(vault.root.path());
    let ids = |text: &str| -> HashSet<EntityUri> {
        groups_in(text).into_iter().map(|(id, _)| id).collect()
    };
    let mut wrong = Vec::new();
    for Overrule { copy, text, .. } in vault.conditions.overrules.lock().unwrap().iter() {
        let held = std::fs::read_to_string(copy).map(|held| ids(&held));
        if !held.as_ref().is_ok_and(|held| ids(text).is_subset(held)) {
            wrong.push(format!(
                "the conflict copy {} does not hold the overruled {text:?}: {held:?}",
                copy.display()
            ));
        }
    }
    for copy in on_disk {
        let text = std::fs::read_to_string(&copy).unwrap();
        let page = groups_in(&text).first().map(|(page, _)| page.clone());
        if !page.as_ref().is_some_and(|page| files.contains_key(page)) {
            wrong.push(format!(
                "the conflict copy {} is the only file of its page {page:?}",
                copy.display()
            ));
        }
    }
    wrong
}

impl WritebackDisclosure for Conditions {
    fn writeback_degraded(&self, detail: &str) {
        self.hear("writeback_degraded", &[], &[], detail);
        tracing::error!("{detail} — org write-back is DOWN for the rest of this process");
    }
    fn writeback_stalled(&self, path: &Path, detail: &str) {
        self.hear("writeback_stalled", &[path], &[], detail);
    }
    fn writeback_resumed(&self, path: &Path) {
        self.hear("writeback_resumed", &[path], &[], "");
    }
    fn ingest_refused(&self, path: &Path, format: &str, reason: &str) {
        self.hear(
            "ingest_refused",
            &[path],
            &[],
            &format!("{format:?} {reason:?}"),
        );
        self.refused.lock().unwrap().insert(canonical(path));
    }
    fn ingest_recovered(&self, path: &Path) {
        self.hear("ingest_recovered", &[path], &[], "");
        self.refused.lock().unwrap().remove(&canonical(path));
    }
    fn vault_file_emptied(&self, path: &Path, seen: &str) {
        self.hear("vault_file_emptied", &[path], &[], seen);
    }
    fn removal_not_accepted(&self, path: &Path, cause: &str) {
        self.hear("removal_not_accepted", &[path], &[], cause);
    }
    fn rewrite_from_store_failed(&self, path: &Path, cause: &str) {
        self.hear("rewrite_from_store_failed", &[path], &[], cause);
    }
    fn mount_swap_refused(&self, path: &Path, cause: &str) {
        self.hear("mount_swap_refused", &[path], &[], cause);
    }
    fn crash_write_ambiguous(&self, path: &Path, blocks: &[EntityUri]) {
        self.hear(
            "crash_write_ambiguous",
            &[path],
            &blocks.iter().collect::<Vec<_>>(),
            "",
        );
    }
    fn share_file_held(&self, path: &Path, reason: &str, of: holon_conditions::HeldFor) {
        self.hear(
            "share_file_held",
            &[path],
            &[],
            &format!("{reason:?} {of:?}"),
        );
    }
    fn container_title_refused(&self, path: &Path, block: &EntityUri) {
        self.hear("container_title_refused", &[path], &[block], "");
    }
    fn file_copy_kept(&self, path: &Path, copies: &[PathBuf], of: holon_conditions::KeptCopy) {
        self.hear(
            "file_copy_kept",
            &[path],
            &[],
            &format!("{copies:?} {of:?}"),
        );
    }
    fn file_condition_cleared(&self, path: &Path, kind: &'static str) {
        self.hear(FILE_CLEARED, &[path], &[], kind);
    }
    fn writeback_lossy(&self, path: &Path, detail: &str) {
        self.hear("writeback_lossy", &[path], &[], detail);
    }
    fn writeback_faithful(&self, path: &Path) {
        self.hear("writeback_faithful", &[path], &[], "");
    }
    fn block_in_two_files(
        &self,
        block_id: &EntityUri,
        _: &EntityUri,
        owner_file: Option<&Path>,
        copy_files: &[&Path],
        conflict: bool,
    ) {
        self.hear_copies(
            "block_in_two_files",
            &[owner_file.as_slice(), copy_files].concat(),
            &[block_id],
            &format!("{conflict:?}"),
            copy_files,
        );
    }
    fn block_in_one_file_again(&self, block_id: &EntityUri) {
        self.hear("block_in_one_file_again", &[], &[block_id], "");
    }
    fn deleted_block_kept_in_file(&self, block_id: &EntityUri, file: &Path) {
        self.hear("deleted_block_kept_in_file", &[file], &[block_id], "");
    }
    fn deleted_block_gone_from_file(&self, block_id: &EntityUri) {
        self.hear("deleted_block_gone_from_file", &[], &[block_id], "");
    }
    fn deletion_undone(&self, block_id: &EntityUri, file: &Path, copy_files: &[&Path]) {
        self.hear(
            "deletion_undone",
            &[&[file], copy_files].concat(),
            &[block_id],
            "",
        );
    }
    fn undone_deletion_resolved(&self, block_id: &EntityUri) {
        self.hear("undone_deletion_resolved", &[], &[block_id], "");
    }
    fn deletion_ended_by_edit(&self, block_id: &EntityUri, file: &Path) {
        self.hear("deletion_ended_by_edit", &[file], &[block_id], "");
    }
    fn companion_page_id_overruled(
        &self,
        folder: &str,
        existing_id: &EntityUri,
        companion_id: &EntityUri,
    ) {
        self.hear(
            "companion_page_id_overruled",
            &[],
            &[existing_id, companion_id],
            folder,
        );
    }
    fn deleted_block_changed_in_holon(&self, block_id: &EntityUri, file: &Path) {
        self.hear("deleted_block_changed_in_holon", &[file], &[block_id], "");
        self.named
            .lock()
            .unwrap()
            .push((DELETED_CHANGED, block_id.clone()));
    }
    fn file_edit_overruled(
        &self,
        block_id: &EntityUri,
        file: &Path,
        file_text: &str,
        change: holon_conditions::HolonChange,
        conflict_copy: &Path,
    ) {
        self.hear(
            "file_edit_overruled",
            &[file, conflict_copy],
            &[block_id],
            &format!("{file_text:?} {change:?}"),
        );
        self.overruled(block_id, file, file_text, conflict_copy, Some(change));
    }
    fn holon_edit_overruled(
        &self,
        block_id: &EntityUri,
        file: &Path,
        holon_text: &str,
        conflicts: &[String],
        conflict_copy: &Path,
    ) {
        self.hear(
            "holon_edit_overruled",
            &[file, conflict_copy],
            &[block_id],
            &format!("{holon_text:?} {conflicts:?}"),
        );
        self.overruled(block_id, file, holon_text, conflict_copy, None);
    }
    fn vault_sync_not_started(&self, vault: &Path, cause: &str) {
        self.hear("vault_sync_not_started", &[vault], &[], cause);
    }
    fn vault_state_unreadable(&self, file: &Path, kept_as: &Path, reason: &str) {
        self.hear("vault_state_unreadable", &[file, kept_as], &[], reason);
    }
    fn vault_start_incomplete(&self, vault: &Path, step: &str, cause: &str) {
        self.hear(
            "vault_start_incomplete",
            &[vault],
            &[],
            &format!("{step:?} {cause:?}"),
        );
    }
    fn vault_backlog_ingesting(&self, vault: &Path, done: usize, total: usize) {
        self.hear(
            "vault_backlog_ingesting",
            &[vault],
            &[],
            &format!("{done:?} {total:?}"),
        );
    }
    fn vault_backlog_ingested(&self, vault: &Path) {
        self.hear("vault_backlog_ingested", &[vault], &[], "");
    }
    fn written_files_unrecorded(&self, vault: &Path, files: &[&Path], cause: &str) {
        self.hear(
            "written_files_unrecorded",
            &[&[vault], files].concat(),
            &[],
            cause,
        );
    }
    fn written_files_recorded(&self, vault: &Path) {
        self.hear("written_files_recorded", &[vault], &[], "");
    }
}

/// The deleted lines the store still holds that Holon did not change, nor
/// any block now below them, after the save, and whose save was not
/// overruled. The deletion of a copy takes no block, and a block `adopted` by
/// another file stays.
fn came_back<'d>(
    deleted: &'d [Deletion],
    blocks: &[Block],
    held: impl Fn(&EntityUri) -> bool,
    adopted: impl Fn(&Deletion) -> bool,
    touched: &HashMap<EntityUri, u64>,
) -> Vec<&'d Deletion> {
    deleted
        .iter()
        .filter(|d| held(&d.line) && must_hold(d, blocks, &adopted, touched))
        .collect()
}

/// Whether the deletion `d` holds at rest: it is of no copy, and Holon does
/// not overrule it.
fn must_hold(
    d: &Deletion,
    blocks: &[Block],
    adopted: impl Fn(&Deletion) -> bool,
    touched: &HashMap<EntityUri, u64>,
) -> bool {
    !d.copy
        && d.unsaved == Unsaved::No
        && d.stale.is_none()
        && !changed_after_the_save(d, blocks, touched)
        && !adopted(d)
}

/// Whether the deletion `d` ends the demand to keep its line: it
/// [`must_hold`], or the line is gone and Holon did not change it after the
/// save.
fn ends_the_demand(
    d: &Deletion,
    blocks: &[Block],
    adopted: impl Fn(&Deletion) -> bool,
    touched: &HashMap<EntityUri, u64>,
) -> bool {
    must_hold(d, blocks, adopted, touched)
        || (!blocks.iter().any(|b| b.id == d.line) && !changed_after_the_save(d, blocks, touched))
}

/// Whether Holon changed the deleted line, or a block the store now holds
/// below it, after the user's save.
fn changed_after_the_save(
    d: &Deletion,
    blocks: &[Block],
    touched: &HashMap<EntityUri, u64>,
) -> bool {
    below(blocks, &d.line)
        .iter()
        .any(|id| touched.get(id).is_some_and(|change| *change > d.after))
}

/// A line the user moved between files stays in the store and in a file,
/// unless Holon deleted it or the user [`released`] it, or the store lost it
/// and it is [`kept_in_a_copy`]. `moved` holds
/// each move with the number of deletions before it. Apart the lines
/// [`Vault::kept_beside_a_notice`], which [`wrong_after_a_restart`] judges.
fn user_moves_lost(
    vault: &Vault,
    moved: &[(EntityUri, usize)],
    deleted: &[Deletion],
    gone: &HashSet<EntityUri>,
    touched: &HashMap<EntityUri, u64>,
) -> (Vec<String>, Vec<Pasted>) {
    let blocks = vault.store.blocks();
    let held = vault.held_in_files();
    let pasted_into = vault.store.pasted_into.lock().unwrap().clone();
    let overrules = vault.conditions.overrules.lock().unwrap().clone();
    let in_a_copy = |line: &EntityUri| {
        let (to, pasted) = &pasted_into[line];
        let read = |copy: &Path| std::fs::read_to_string(copy).ok();
        let kept = kept_in_a_copy(line, to, pasted, &overrules, read, touched);
        if kept {
            drew(KEPT_IN_A_COPY);
        }
        kept
    };
    let (kept, lost): (Vec<Pasted>, Vec<Pasted>) = moved
        .iter()
        .map(|(line, _)| line)
        .filter(|line| !gone.contains(*line))
        .filter(|line| !released(line, moved, deleted, |d| vault.frees(d, &blocks, touched)))
        .filter(|line| vault.store.world.block(line).is_some() || !in_a_copy(line))
        .filter(|line| vault.store.world.block(line).is_none() || !held.contains(*line))
        .map(|line| {
            let (to, text) = pasted_into[line].clone();
            let line = line.clone();
            Pasted { line, to, text }
        })
        .partition(|p| vault.store.world.block(&p.line).is_none() && vault.kept_beside_a_notice(p));
    let lost = lost
        .iter()
        .map(|p| format!("{USER_MOVE_LOST}: {}", p.line.id()))
        .collect();
    (lost, kept)
}

/// A line the user cut from its file and pasted into the file `to` as `text`.
#[derive(Debug, Clone)]
struct Pasted {
    line: EntityUri,
    to: PathBuf,
    text: String,
}

const ONLY_AN_OLD_TEXT: &str = "deleted where it stood, beside an old text of another file";
const KEPT_BESIDE_A_NOTICE: &str = "a user move kept only in a file or a copy that a notice names";

const REFUSED_AS_SAVED: &str = "a refused file differs from the store, as the user saved it";
const TWO_ROWS: &str = "two rows";
const CREATE_OF_HELD: &str = "a create of a line that the store holds";
const CREATE_OF_PASTED: &str = "a create of a pasted line that the store holds";
const NOT_LANDED: &str = "an order that nobody made, in a write that did not land";
const DELETED_AGAIN: &str = "the user deleted a line again that Holon had put back";
const DELETED_WHERE_PASTED: &str = "the user deleted a line where the user pasted it";
const STANDS_WHERE_PASTED: &str = "a deleted line stands where the user pasted it before";
const PUT_BY_THE_USER: &str = "a user save put a block that Holon moved below another parent";
const DELETED_BY_NO_SAVE: &str = "an ingest deleted a line that no user save took out";

/// The lines that an ingest deleted, and that are not in the store at rest,
/// though neither Holon nor a save of the user took them out. The deletion of a
/// line takes out no line below it that the user did not see.
fn deleted_by_no_save(
    by_ingest: &HashSet<EntityUri>,
    at_rest: &[Block],
    deleted: &[Deletion],
    user_moved: &[(EntityUri, usize)],
    gone: &HashSet<EntityUri>,
) -> Vec<String> {
    let mut lost: Vec<&EntityUri> = by_ingest
        .iter()
        .filter(|id| at_rest.iter().all(|b| b.id != **id) && !gone.contains(*id))
        .filter(|id| {
            deleted
                .iter()
                .all(|d| d.line != **id && !d.replaced_below.contains(*id))
        })
        .filter(|id| user_moved.iter().all(|(line, _)| line != *id))
        .collect();
    lost.sort();
    lost.iter()
        .map(|id| format!("{DELETED_BY_NO_SAVE}: {}", id.id()))
        .collect()
}

/// `text` with only the first statement of each line that it states twice.
fn stated_once(text: &str) -> String {
    let start = text.find("\n*").map_or(text.len(), |at| at + 1);
    let (mut once, mut rest) = (text[..start].to_string(), &text[start..]);
    let mut seen = HashSet::new();
    while !rest.is_empty() {
        let end = rest.find("\n*").map_or(rest.len(), |at| at + 1);
        let id = rest[..end].lines().find(|line| line.starts_with(":ID: "));
        if id.is_none_or(|id| seen.insert(id)) {
            once += &rest[..end];
        }
        rest = &rest[end..];
    }
    once
}

/// What is wrong after the user corrected the `refused` files in the running
/// session `vault`: each of them states each line once.
async fn wrong_after_a_correction(
    vault: &Vault,
    refused: &HashSet<PathBuf>,
    gone: &HashSet<String>,
) -> Vec<String> {
    let mut stated = HashSet::new();
    for path in refused {
        let lines = ids_in(&stated_once(&std::fs::read_to_string(path).unwrap()));
        // A correction pastes the lines that the store does not hold.
        let pasted = lines
            .iter()
            .filter(|line| vault.store.world.block(line).is_none());
        vault.store.pasted.lock().unwrap().extend(pasted.cloned());
        vault.save_on_disk(path, stated_once, None).await;
        stated.extend(lines);
    }
    vault.settle().await;
    vault.rest_after_scans().await;
    vault.settle().await;
    corrected_wrong(vault, refused, &stated, gone)
}

/// The `corrected` files whose refusal stands or that differ from the store,
/// and the lines they `stated` that are in no file and not in the store, unless
/// Holon deleted them, which `gone` names.
fn corrected_wrong(
    vault: &Vault,
    corrected: &HashSet<PathBuf>,
    stated: &HashSet<EntityUri>,
    gone: &HashSet<String>,
) -> Vec<String> {
    let standing = vault.conditions.refused.lock().unwrap();
    let mut wrong: Vec<String> = corrected
        .intersection(&standing)
        .map(|path| format!("{} is refused after its correction", path.display()))
        .collect();
    drop(standing);
    wrong.extend(differing(vault, corrected));
    let (files, copies) = files_in(vault.root.path());
    let somewhere = |line: &EntityUri| {
        vault.store.world.block(line).is_some() || any_states(files.values().chain(&copies), line)
    };
    let lost = stated
        .iter()
        .filter(|line| !somewhere(line) && !gone.contains(&line.to_string()));
    wrong.extend(lost.map(|line| {
        let line = line.id();
        format!("{line} of a corrected file is in no file and not in the store")
    }));
    wrong
}

/// How the `files` differ from the store, but for a
/// [`Vault::refused_as_saved`].
fn differing(vault: &Vault, files: &HashSet<PathBuf>) -> Vec<String> {
    let (wrong, stale, _) = vault.wrong_files(&HashSet::new());
    let names: Vec<String> = files
        .iter()
        .map(|path| format!("{} holds ", path.file_name().unwrap().to_string_lossy()))
        .collect();
    let of_files = |red: &String| names.iter().any(|name| red.starts_with(name));
    wrong.into_iter().chain(stale).filter(of_files).collect()
}

/// What a new session on `left`, a copy of the vault at `root`, does wrong: a
/// line of `kept` is neither in the store and a file nor
/// [`Vault::kept_beside_a_notice`], or a file of `refused` differs without a
/// standing refusal, or after the user corrected it.
async fn wrong_after_a_restart(
    left: StopCopy,
    root: &Path,
    errors: &Errors,
    kept: &[Pasted],
    refused: &HashSet<PathBuf>,
    gone: &HashSet<String>,
) -> Vec<String> {
    let again = start_from(errors, left).await;
    let (from, to) = (canonical(root), canonical(again.root.path()));
    let there = |path: &Path| to.join(path.strip_prefix(&from).unwrap());
    again.rest().await;
    let held = again.held_in_files();
    let mut wrong: Vec<String> = kept
        .iter()
        .filter(|p| again.store.world.block(&p.line).is_none() || !held.contains(&p.line))
        .filter(|p| {
            let to = there(&p.to);
            !again.kept_beside_a_notice(&Pasted { to, ..(*p).clone() })
        })
        .map(|p| format!("{USER_MOVE_LOST} after a restart: {}", p.line.id()))
        .collect();
    let refused: HashSet<PathBuf> = refused.iter().map(|path| there(path)).collect();
    let red = |red: String| format!("after a restart: {red}");
    wrong.extend(differing(&again, &refused).into_iter().map(red));
    if !refused.is_empty() {
        let corrected = wrong_after_a_correction(&again, &refused, gone).await;
        wrong.extend(corrected.into_iter().map(red));
    }
    stop(&again).await;
    wrong
}

const KEPT_IN_A_COPY: &str = "a user move kept only in a conflict copy";

/// Whether a conflict copy of the file `to` holds `line` as the user `pasted`
/// it there, a notice names that copy and `to`, and Holon changed the block of
/// the notice.
fn kept_in_a_copy(
    line: &EntityUri,
    to: &Path,
    pasted: &str,
    overrules: &[Overrule],
    read: impl Fn(&Path) -> Option<String>,
    touched: &HashMap<EntityUri, u64>,
) -> bool {
    overrules.iter().any(|o| {
        o.file == to
            && holon_core::conflict_copy::is_copy_of(&canonical(&o.copy), to)
            && touched.contains_key(&o.id)
            && read(&o.copy).is_some_and(|text| {
                ids_in(&text).contains(line)
                    && line_text(&text, line).1.trim_end() == pasted.trim_end()
            })
    })
}

/// Whether the user's last act on `line` is a deletion that `frees` it.
fn released(
    line: &EntityUri,
    moved: &[(EntityUri, usize)],
    deleted: &[Deletion],
    frees: impl Fn(&Deletion) -> bool,
) -> bool {
    let since = moved
        .iter()
        .rev()
        .find(|(m, _)| m == line)
        .map_or(0, |(_, since)| *since);
    deleted[since..]
        .iter()
        .rev()
        .find(|d| d.line == *line)
        .is_some_and(frees)
}

const USER_MOVE_LOST: &str = "a line the user moved between files is lost";
const CHANGED_THEN_LOST: &str = "a block Holon changed after a refused save stands nowhere";

/// The blocks of an overruled deletion that Holon changed after the save and
/// that no store, file or conflict copy holds. Not when Holon deleted them,
/// nor when a later save deleted them after the change.
fn changed_after_a_refused_save_lost(
    vault: &Vault,
    deleted: &[Deletion],
    touched: &HashMap<EntityUri, u64>,
    gone: &HashSet<EntityUri>,
) -> Vec<String> {
    let held = vault.held_in_files();
    let copies: Vec<String> = files_in(vault.root.path())
        .1
        .iter()
        .map(|copy| std::fs::read_to_string(copy).unwrap())
        .collect();
    let mut wrong = Vec::new();
    for (i, d) in deleted.iter().enumerate() {
        if d.stale.is_none() || d.copy || d.unsaved != Unsaved::No {
            continue;
        }
        for block in &d.below {
            let Some(change) = touched.get(block).filter(|change| **change > d.after) else {
                continue;
            };
            let deleted_later = deleted[i + 1..]
                .iter()
                .any(|later| later.after >= *change && later.below.contains(block));
            let kept = vault.store.world.block(block).is_some()
                || held.contains(block)
                || copies.iter().any(|text| ids_in(text).contains(block));
            if !kept && !gone.contains(block) && !deleted_later {
                wrong.push(format!(
                    "{CHANGED_THEN_LOST}: {} of the save of {}",
                    block.id(),
                    d.path.display()
                ));
            }
        }
    }
    wrong
}

/// Whether Holon told the user of the copy that `d` deleted after it had read
/// the file without the line, or its last notice of the line still names the
/// file. `texts` are the texts of that file.
fn copy_reported_again(d: &Deletion, texts: &[FileText], heard: &[Heard]) -> bool {
    let read = texts
        .iter()
        .filter(|t| t.by == By::HolonRead && t.ended > d.saved_at && !t.holds(&d.line))
        .map(|t| t.ended)
        .min();
    let of_line: Vec<&Heard> = heard
        .iter()
        .filter(|h| ["block_in_two_files", "block_in_one_file_again"].contains(&h.notice))
        .filter(|h| h.blocks[0] == d.line.id())
        .collect();
    let names = |h: &&Heard| h.copies.contains(&d.path);
    of_line.last().is_some_and(names)
        || read.is_some_and(|read| of_line.iter().any(|h| h.at > read && names(h)))
}

/// After the user deleted a copy, the block stays below its store parent in
/// the file of its page, unless Holon deleted it or the user [`released`] it,
/// and the copy is no longer reported.
fn copies_kept_wrong(
    vault: &Vault,
    moved: &[(EntityUri, usize)],
    deleted: &[Deletion],
    gone: &HashSet<EntityUri>,
    touched: &HashMap<EntityUri, u64>,
) -> Vec<String> {
    let blocks = vault.store.blocks();
    let files: HashMap<EntityUri, String> = vault
        .files()
        .into_iter()
        .map(|(page, path)| (page, std::fs::read_to_string(path).unwrap()))
        .collect();
    let mut wrong = Vec::new();
    for d in deleted.iter().filter(|d| d.copy) {
        let again = {
            let texts = vault.fs.texts.lock().unwrap();
            let of_file = texts.get(&d.path).map_or(&[][..], Vec::as_slice);
            copy_reported_again(d, of_file, &vault.conditions.heard.lock().unwrap())
        };
        if again {
            wrong.push(format!(
                "the deleted copy of {} is reported again",
                d.line.id()
            ));
        }
        let Some(block) = blocks.iter().find(|b| b.id == d.line) else {
            let frees = |d: &Deletion| vault.frees(d, &blocks, touched);
            if !gone.contains(&d.line) && !released(&d.line, moved, deleted, frees) {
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

/// The user replaced `text` with `left`: record where `left` puts each block
/// that `text` showed where Holon's move of it, or the user after that, had put
/// it. A line taken out above a block gives the block another parent.
fn put_by_the_user(moved: &mut HashMap<EntityUri, Moved>, text: &str, left: &str) {
    for (block, m) in moved {
        let shown = parent_in(text, block);
        if shown.is_none() || (shown.as_ref() != Some(&m.to) && shown != m.user_put) {
            continue;
        }
        if let Some(put) = parent_in(left, block) {
            m.user_put = (put != m.to).then_some(put);
        }
    }
}

/// What an overrule tells of a lost move: the block, its move, and its
/// parent in the store now.
type Overruled<'a> = dyn Fn(&EntityUri, &Moved, Option<&EntityUri>) -> Option<String> + 'a;

/// The Holon moves the store does not hold: undone, put elsewhere, and apart
/// those of a block whose file edit was `overruled` into a conflict copy that
/// does not hold the move, with what `overruled` tells of it.
fn lost_moves(
    moved: &HashMap<EntityUri, Moved>,
    blocks: &[Block],
    overruled: &Overruled<'_>,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut back = Vec::new();
    let mut elsewhere = Vec::new();
    let mut by_overrule = Vec::new();
    for (block, m) in moved {
        let now = blocks.iter().find(|b| b.id == *block).map(|b| &b.parent_id);
        if now == Some(&m.to) {
            continue;
        }
        if now.is_some() && now == m.user_put.as_ref() {
            drew(PUT_BY_THE_USER);
            eprintln!("RIG: {PUT_BY_THE_USER}: {} {m:?}", block.id());
            continue;
        }
        let overrule = overruled(block, m, now);
        let into = if overrule.is_some() {
            &mut by_overrule
        } else if now == Some(&m.from) {
            &mut back
        } else {
            &mut elsewhere
        };
        into.push(format!(
            "{} moved from below {} to below {}, the store has {:?}{}",
            block.id(),
            m.from.id(),
            m.to.id(),
            now.map(|p| p.id()),
            overrule.unwrap_or_default()
        ));
    }
    back.sort();
    elsewhere.sort();
    by_overrule.sort();
    (back, elsewhere, by_overrule)
}

/// Takes out of `lost`, entries of [`lost_moves`], each one whose line is in
/// the store and is named by a standing notice since the move, and adds these
/// notices.
fn told_of(
    lost: &mut Vec<String>,
    moved: &HashMap<EntityUri, Moved>,
    heard: &[Heard],
) -> Vec<String> {
    let mut told = Vec::new();
    lost.retain(|entry| {
        let (line, _) = entry.split_once(" moved from ").expect("a lost move");
        let m = &moved[&EntityUri::block(line)];
        let mut by: Vec<&str> = standing(heard)
            .filter(|h| h.tells_of(line, m.at))
            .map(|h| h.notice)
            .collect();
        by.sort();
        by.dedup();
        let is_told = !entry.ends_with(", the store has None") && !by.is_empty();
        if is_told {
            told.push(format!("{entry}, told by {}", by.join(" ")));
        }
        !is_told
    });
    told
}

/// The line that a notice of two files is about, and the page that owns it.
fn line_and_owner() -> impl Strategy<Value = (&'static str, &'static str)> {
    let block = || prop::sample::select(vec!["a", "b", "c", "d", "notes-page"]);
    (block(), block()).prop_filter("a line does not own itself", |(line, owner)| line != owner)
}

/// A notice tells of the line that it is about, not of the page that owns it.
#[test]
fn a_notice_of_a_line_tells_of_no_lost_move_of_its_page() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        let told = |(line, owner): (&str, &str)| {
            let mut m = a_move(&EntityUri::block("e"), &EntityUri::block("f"));
            m.at = Instant::now();
            let moved = HashMap::from([(EntityUri::block("d"), m)]);
            vault.conditions.heard.lock().unwrap().clear();
            vault.conditions.block_in_two_files(
                &EntityUri::block(line),
                &EntityUri::block(owner),
                None,
                &[&vault.at("Notes.org")],
                false,
            );
            let entry = r#"d moved from below e to below f, the store has Some("e")"#;
            let heard = vault.conditions.heard.lock().unwrap();
            let told = told_of(&mut vec![entry.to_string()], &moved, &heard);
            prop_assert_eq!(
                !told.is_empty(),
                line == "d",
                "line {} owner {}",
                line,
                owner
            );
            Ok(())
        };
        told(("c", "d")).unwrap();
        proptest::test_runner::TestRunner::default()
            .run(&line_and_owner(), told)
            .unwrap();
    });
}

/// Raises the notice that `line`, of the page `owner`, is in a second file.
fn two_files(conditions: &Conditions, line: &str, owner: &str) {
    let (line, owner) = (EntityUri::block(line), EntityUri::block(owner));
    conditions.block_in_two_files(&line, &owner, None, &[Path::new("/Notes.org")], false);
}

/// Whether the notices of `raise` tell of a lost move of d.
fn tells_of_d(raise: impl FnOnce(&Conditions)) -> bool {
    let conditions = Conditions::default();
    let m = a_move(&EntityUri::block("e"), &EntityUri::block("f"));
    let moved = HashMap::from([(EntityUri::block("d"), m)]);
    raise(&conditions);
    let heard = conditions.heard.lock().unwrap();
    let entry = r#"d moved from below e to below f, the store has Some("e")"#;
    !told_of(&mut vec![entry.to_string()], &moved, &heard).is_empty()
}

proptest! {
    /// A write that a crash left open is about each block that it names.
    #[test]
    fn a_notice_of_a_crashed_write_tells_of_each_of_its_blocks(
        blocks in prop::sample::subsequence(vec!["a", "b", "c", "d", "e"], 1..=5).prop_shuffle()
    ) {
        let ids: Vec<_> = blocks.iter().map(|id| EntityUri::block(id)).collect();
        let told = tells_of_d(|c| c.crash_write_ambiguous(Path::new("Notes.org"), &ids));
        prop_assert_eq!(told, blocks.contains(&"d"));
    }

    /// Two pages that claim one folder are both what the notice is about.
    #[test]
    fn a_notice_of_two_pages_of_a_folder_tells_of_both((page, companion) in line_and_owner()) {
        let ids = [page, companion].map(EntityUri::block);
        let told = tells_of_d(|c| c.companion_page_id_overruled("Notes", &ids[0], &ids[1]));
        prop_assert_eq!(told, [page, companion].contains(&"d"));
    }
}

/// Every combination of the inputs, so not a PBT.
#[test]
fn a_lost_move_is_told_only_by_a_standing_notice_since_the_move_that_names_its_line() {
    let start = Instant::now();
    let at = |s: u64| start + Duration::from_secs(s);
    let mut m = a_move(&EntityUri::block("b"), &EntityUri::block("d"));
    m.at = at(2);
    let moved = HashMap::from([(EntityUri::block("a"), m)]);
    for now in ["None", r#"Some("b")"#, r#"Some("c")"#] {
        let (raised, end) = ("block_in_two_files", "block_in_one_file_again");
        type Notices<'a> = &'a [(&'static str, &'a str, u64)];
        let cases: [(Notices, bool); 9] = [
            (&[], false),
            (&[(raised, "a", 1)], false),
            (&[(raised, "a", 3)], true),
            (&[(raised, "b", 3)], false),
            (&[(end, "a", 3)], false),
            (&[(raised, "a", 3), (end, "a", 4)], false),
            (&[(raised, "a", 3), (end, "b", 4)], true),
            (
                &[(raised, "a", 3), ("undone_deletion_resolved", "a", 4)],
                true,
            ),
            (&[(raised, "a", 3), (end, "a", 4), (raised, "a", 5)], true),
        ];
        for (notices, tells) in cases {
            let entry = format!("a moved from below b to below d, the store has {now}");
            let conditions = Conditions::default();
            for (notice, block, _) in notices {
                let id = EntityUri::block(block);
                match *notice {
                    "block_in_two_files" => two_files(&conditions, block, "d"),
                    "block_in_one_file_again" => conditions.block_in_one_file_again(&id),
                    "undone_deletion_resolved" => conditions.undone_deletion_resolved(&id),
                    other => panic!("no recorder for {other}"),
                }
            }
            let mut heard = conditions.heard.into_inner().unwrap();
            for (h, (_, _, s)) in heard.iter_mut().zip(notices) {
                h.at = at(*s);
            }
            let mut lost = vec![entry.clone()];
            let told = told_of(&mut lost, &moved, &heard);
            let is_told = now != "None" && tells;
            let (want_told, want_lost) = match is_told {
                true => (vec![format!("{entry}, told by {raised}")], vec![]),
                false => (vec![], vec![entry]),
            };
            assert_eq!((told, lost), (want_told, want_lost), "{now} {notices:?}");
        }
    }
}

/// Whether a file edit of `block` was overruled into a conflict copy that
/// does not hold `block` below `to`, its Holon parent.
fn overruled_before_the_move(conditions: &Conditions, block: &EntityUri, to: &EntityUri) -> bool {
    conditions
        .overrules
        .lock()
        .unwrap()
        .iter()
        .any(|o| o.id == *block && !copy_holds_the_move(o, to))
}

fn copy_holds_the_move(o: &Overrule, to: &EntityUri) -> bool {
    let text = std::fs::read_to_string(&o.copy).unwrap();
    parent_in(&text, &o.id).as_ref() == Some(to)
}

fn parent_in(text: &str, block: &EntityUri) -> Option<EntityUri> {
    groups_in(text)
        .into_iter()
        .find(|(_, lines)| lines.contains(block))
        .map(|(parent, _)| parent)
}

const AS_2076: &str = "rests where the overruling file puts it: true";
const EACH_AS_2076: &str =
    " (each one a file edit overruled by a Holon move, and at rest where that file puts it)";

/// For a move of `block` lost by an overrule (see
/// [`overruled_before_the_move`]): the notices of the block, the calls on
/// each notice file and the ingest moves of the block, in microseconds from
/// the move. It holds [`AS_2076`] when each overrule that does not hold the
/// move is `file_edit_overruled` with `Moved`, and the block rests where its
/// file puts it.
fn overrule_of_a_move(
    vault: &Vault,
    block: &EntityUri,
    m: &Moved,
    now: Option<&EntityUri>,
) -> Option<String> {
    if !overruled_before_the_move(&vault.conditions, block, &m.to) {
        return None;
    }
    let from_move = |at: Instant| {
        at.saturating_duration_since(m.at).as_micros() as i128
            - m.at.saturating_duration_since(at).as_micros() as i128
    };
    let overrules: Vec<Overrule> = vault.conditions.overrules.lock().unwrap().clone();
    let texts = vault.fs.texts.lock().unwrap();
    let mut shape = true;
    let mut notices = Vec::new();
    for o in overrules.iter().filter(|o| o.id == *block) {
        let file_now = match std::fs::read_to_string(&o.file) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => panic!("RIG: read {}: {e}", o.file.display()),
        };
        let gives = file_now.as_deref().map(|t| parent_in(t, block));
        let holds = copy_holds_the_move(o, &m.to);
        if !holds {
            shape &= o.change == Some(holon_conditions::HolonChange::Moved)
                && gives.as_ref().is_some_and(|g| g.as_ref() == now);
        }
        let calls: Vec<String> = texts[&o.file]
            .iter()
            .map(|t| {
                format!(
                    "{:?} {}..{} change {} stayed {} puts it below {:?}",
                    t.by,
                    from_move(t.started),
                    from_move(t.ended),
                    t.change,
                    t.stayed,
                    parent_in(&t.text, block).map(|p| p.id().to_string())
                )
            })
            .collect();
        let kind = match &o.change {
            Some(change) => format!("file_edit_overruled {change:?}"),
            None => "holon_edit_overruled".to_string(),
        };
        notices.push(format!(
            "{kind} of {}, the copy holds the move {holds}, the file now puts it below {:?}; the calls on the file: {calls:#?}",
            o.file.display(),
            gives.map(|g| g.map(|p| p.id().to_string()))
        ));
    }
    let ingest: Vec<String> = vault
        .store
        .ingest_moves
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, id, _, _)| id == block)
        .map(|(at, _, from, into)| {
            format!(
                "{} from below {} into {}",
                from_move(*at),
                from.id(),
                into.id()
            )
        })
        .collect();
    let shape = if shape {
        AS_2076
    } else {
        "rests where the overruling file puts it: false"
    };
    Some(format!(
        "; {shape}; the move at change {}; the notices {notices:#?}; the ingest moves of the block {ingest:#?}",
        m.change
    ))
}

const UNREADABLE: &str = "the store cannot be read";
const STREAM_DIED: &str = "stream DIED";
const GIVING_UP: &str = "GIVING UP";
const DEATH_OF_1937: &str = "known red: a stream death on a block the store deleted";
const SUBTREE_TWICE: &str = "[subtree_of]";
const COPY: &str = "block is in more than one file";
const QUARANTINING: &str = "ingest FAILED partway — QUARANTINING";
const HOLDS_RELEASED: &str = " holds blocks ";
const FILE_CHANGE_ERROR: &str = "[OrgMode] File change error ";
const CLEARED: &str = "write-back quarantine CLEARED for ";
/// The ERROR and the WARN that quarantine a file from write-back.
const QUARANTINES: [&str; 2] = [QUARANTINING, "it is QUARANTINED from write-back"];
const DUPLICATE_SLUG: &str = "DUPLICATE BLOCK ID: ";
const STILL_REFUSED: &str = "duplicate block `:ID:` still refused";
const REFUSAL_DISAGREES: &str = "a refusal at rest disagrees with the slug check at rest";

/// The report of a planted read fault, and not of a stream that gave up.
fn planted_report(error: &str) -> bool {
    error.contains(UNREADABLE) && !error.contains(GIVING_UP)
}

/// The `error` logged at `died` is a stream death on a deleted block:
/// the feed has a block that the store does not have,
/// the stream restarts, and the store deleted the block before the death.
fn death_of_1937(error: &str, died: Option<&Instant>, gone_at: &HashMap<String, Instant>) -> bool {
    error
        .split_once("stream DIED: home_by: feed has ")
        .and_then(|(_, rest)| {
            rest.split_once(
                " but the authority does not — feed/authority desync — restarting (restart ",
            )
        })
        .and_then(|(block, _)| gone_at.get(block).zip(died))
        .is_some_and(|(gone, died)| gone < died)
}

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
    /// The file and the text of each failed ingest, by index into the errors.
    failed_ingests: HashMap<usize, (PathBuf, String)>,
    /// The files quarantined since their last clear.
    quarantined: HashSet<PathBuf>,
    /// The time of each stream death, by index into the errors.
    died: HashMap<usize, Instant>,
}

impl Errors {
    /// The files the write-back reports a copy of `line` in.
    fn copies_of(&self, line: &EntityUri) -> HashSet<PathBuf> {
        let reported = self.1.lock().unwrap();
        let of_line = reported.iter().filter(|(id, _)| *id == line.to_string());
        of_line.map(|(_, path)| canonical(path)).collect()
    }

    /// The other files with a reported copy of `line`, when the file `path`
    /// with `text` is the one of its owner in `blocks`.
    fn other_copies(
        &self,
        line: &EntityUri,
        path: &Path,
        text: &str,
        blocks: &[Block],
    ) -> HashSet<PathBuf> {
        let mut copies = self.copies_of(line);
        copies.remove(&canonical(path));
        copies.retain(|_| page_of(blocks, line).as_ref() == ids_in(text).first());
        copies
    }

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

    /// The `n`th error is the quarantine of a reported copy: the file it names
    /// as holding released blocks holds that copy, and the quarantine was
    /// lifted. The OrgMode caller's log of the same failure counts with it.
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
    /// whose file is cleared at rest.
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
        if QUARANTINES.iter().any(|q| of("message").contains(q)) {
            let path = canonical(Path::new(&of("path")));
            self.2.lock().unwrap().quarantined.insert(path);
        }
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
                quarantines.quarantined.remove(&canonical(Path::new(path)));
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
            let failed_ingest = if message.contains(QUARANTINING) {
                Some((of("path"), of("error")))
            } else {
                message
                    .strip_prefix(FILE_CHANGE_ERROR)
                    .and_then(|rest| rest.split_once(": "))
                    .map(|(path, walk)| (path.to_string(), walk.to_string()))
            };
            if let Some((path, walk)) = failed_ingest {
                self.2
                    .lock()
                    .unwrap()
                    .failed_ingests
                    .insert(errors.len(), (PathBuf::from(path), walk));
            }
            if message.contains(STREAM_DIED) {
                let mut reports = self.2.lock().unwrap();
                reports.died.insert(errors.len(), Instant::now());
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
        2 => n().prop_map(|line| Edit::Type { line }),
    ]
}

/// Milliseconds between two acts on one line: mostly few, some long enough for
/// the file sync to end the first.
fn soon_or_later() -> impl Strategy<Value = u64> {
    prop_oneof![3 => 0u64..=50, 1 => 51u64..=600]
}

fn step() -> impl Strategy<Value = Step> {
    let takes_out = || {
        prop_oneof![
            (0usize..12, 0usize..12).prop_map(|(to, at)| Edit::Move { block: 0, to, at }),
            Just(Edit::TogglePage { block: 0 }),
            Just(Edit::Delete { line: 0 }),
        ]
    };
    let any_step = prop_oneof![
        4 => takes_out(),
        1 => Just(Edit::Type { line: 0 }),
        1 => Just(Edit::Add { parent: 0, at: 0 }),
    ];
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
        1 => (0usize..12, 0usize..4, any::<bool>())
            .prop_map(|(line, to, paste_first)| Step::UserMove { line, to, paste_first }),
        3 => (
            0usize..12,
            any::<bool>(),
            prop_oneof![
                Just(HolonTypes::Not),
                Just(HolonTypes::Before),
                Just(HolonTypes::After),
            ],
        )
            .prop_map(|(line, waits, holon)| Step::Type { line, waits, holon }),
        2 => (
            prop_oneof![
                Just(RaceOrder::DiskEditFirst),
                Just(RaceOrder::HolonEditFirst),
                Just(RaceOrder::SaveInsideHolonWrite),
            ],
            prop_oneof![
                (0usize..12, 0usize..12, 0usize..12)
                    .prop_map(|(block, to, at)| Edit::Move { block, to, at }),
                (0usize..12).prop_map(|block| Edit::TogglePage { block }),
                (0usize..12).prop_map(|line| Edit::Type { line }),
            ],
            0usize..12,
        )
            .prop_map(|(order, edit, line)| Step::Race { order, edit, line }),
        3 => (0usize..12, takes_out(), soon_or_later()).prop_map(|(line, edit, wait)| {
            Step::Crossing { line, types: true, edit, wait, renames: None }
        }),
        2 => (0usize..12, any::<bool>(), any_step, soon_or_later(), soon_or_later()).prop_map(
            |(line, types, edit, wait, rename)| Step::Crossing {
                line,
                types,
                edit,
                wait,
                renames: Some(rename),
            },
        ),
        2 => (
            0usize..12,
            prop_oneof![
                Just(Then::Nothing),
                Just(Then::SavesReadable),
                (0usize..12).prop_map(Then::Cuts),
            ],
            soon_or_later(),
        )
            .prop_map(|(file, then, wait)| Step::Unreadable { file, then, wait }),
        1 => Just(Step::Settle),
    ]
}

/// The index of the page Notes among the blocks of a new vault.
const NOTES: usize = 6;

/// The Move index of e, a line of Other: no line of Notes and no line below d.
const UNRELATED: usize = 4;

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

/// Holon's lines and a deletion end in a conflict copy of Notes.org beside
/// it: the copy is no file of the page.
fn a_conflict_copy_beside_a_file() -> Vec<Step> {
    vec![
        Step::Holon {
            before: 0,
            edits: vec![Edit::Add { parent: 2, at: 0 }],
            split: false,
            fault: None,
        },
        Step::Disk {
            line: 1,
            waits: false,
        },
        Step::Holon {
            before: 0,
            edits: vec![Edit::TogglePage { block: 1 }],
            split: false,
            fault: None,
        },
        Step::Holon {
            before: 0,
            edits: vec![Edit::Move {
                block: 9,
                to: 1,
                at: 0,
            }],
            split: false,
            fault: None,
        },
        Step::Holon {
            before: 120,
            edits: vec![Edit::Add { parent: 0, at: 0 }],
            split: false,
            fault: None,
        },
        Step::Holon {
            before: 0,
            edits: vec![Edit::Add { parent: 0, at: 0 }],
            split: false,
            fault: Some((
                0,
                ReadFault::Edit(Edit::Move {
                    block: 2,
                    to: 2,
                    at: 0,
                }),
            )),
        },
    ]
}

/// Holon moves d below a, and the user deletes d before the move is in
/// Notes.org: d goes back below a with its condition. `waits`
/// saves the deletion after the move is in the file, where d is the third
/// line without a line below it, and `unrelated` moves another line instead:
/// then the deletion stands.
fn a_deleted_line_holon_moved(waits: bool, unrelated: Option<usize>) -> Vec<Step> {
    vec![
        Step::Holon {
            before: 0,
            edits: vec![Edit::Move {
                block: unrelated.unwrap_or(9),
                to: 0,
                at: 0,
            }],
            split: false,
            fault: None,
        },
        Step::Disk {
            line: if waits { 2 } else { 3 },
            waits,
        },
    ]
}

/// Holon moves f below a, and the user deletes a before the move is in the
/// file: a goes back with f below it.
fn a_deleted_line_holon_moved_a_line_below() -> Vec<Step> {
    vec![
        Step::Holon {
            before: 0,
            edits: vec![Edit::Move {
                block: 5,
                to: 0,
                at: 3,
            }],
            split: false,
            fault: None,
        },
        Step::Disk {
            line: 0,
            waits: false,
        },
    ]
}

/// The user deletes a, then f, and Holon moves a below f before the save of
/// f is ingested: f goes back with a below it.
fn a_line_holon_moved_below_a_deleted_line() -> Vec<Step> {
    let disk = |line| Step::Disk { line, waits: false };
    vec![
        disk(0),
        Step::Race {
            order: RaceOrder::DiskEditFirst,
            edit: Edit::TogglePage { block: 8 },
            line: 0,
        },
        disk(3),
        Step::Holon {
            before: 0,
            edits: vec![Edit::Move {
                block: 0,
                to: 4,
                at: 0,
            }],
            split: false,
            fault: None,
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

/// Holon moves a line of Notes below a line of Other, and the user moves a
/// line of Notes to Other in two saves: the user move is no Holon move, so
/// no deletion of it counts as a line another file owns.
fn a_user_move_after_a_holon_move(paste_first: bool) -> Vec<Step> {
    vec![
        Step::Holon {
            before: 0,
            edits: vec![Edit::Move {
                block: 1,
                to: 9,
                at: 0,
            }],
            split: false,
            fault: None,
        },
        Step::UserMove {
            line: 0,
            to: 0,
            paste_first,
        },
        Step::Disk {
            line: 0,
            waits: true,
        },
    ]
}

/// Holon moves b below d, the user moves a to Other.org and deletes b.
/// `held`: both user saves come before Holon writes the move of b; else the
/// deletion comes after that write.
fn a_deletion_of_a_line_holon_moved(paste_first: bool, held: bool) -> Vec<Step> {
    let hold = held.then_some(Step::HoldRender("Notes.org"));
    hold.into_iter()
        .chain([
            Step::Holon {
                before: 0,
                edits: vec![Edit::Move {
                    block: 1,
                    to: 9,
                    at: 0,
                }],
                split: false,
                fault: None,
            },
            Step::UserMoveOf {
                block: "a",
                to: "other-page",
                paste_first,
                start: Start::Leaf,
            },
            Step::DiskOf {
                block: "b",
                waits: false,
                start: if held {
                    Start::Leaf
                } else {
                    Start::LeafBelow("d")
                },
            },
        ])
        .collect()
}

/// [`a_deletion_of_a_line_holon_moved`] before Holon writes the move, and the
/// user deletes b again where Holon put it back.
fn a_deletion_holon_put_back_then_again(paste_first: bool) -> Vec<Step> {
    let mut steps = a_deletion_of_a_line_holon_moved(paste_first, true);
    steps.extend([
        Step::Settle,
        Step::DiskOf {
            block: "b",
            waits: false,
            start: Start::LeafBelow("d"),
        },
    ]);
    steps
}

/// Holon makes pages lines while their files are still on disk: a re-read of
/// such a file makes no page again.
fn a_stale_file_of_a_page_holon_made_a_line() -> Vec<Step> {
    use Edit::*;
    let holon = |before, edits, split, fault| Step::Holon {
        before,
        edits,
        split,
        fault,
    };
    let disk = |line, waits| Step::Disk { line, waits };
    vec![
        holon(
            0,
            vec![
                Move {
                    block: 11,
                    to: 7,
                    at: 1,
                },
                Move {
                    block: 6,
                    to: 6,
                    at: 11,
                },
            ],
            true,
            None,
        ),
        disk(7, true),
        disk(1, false),
        holon(
            0,
            vec![TogglePage { block: 3 }, TogglePage { block: 5 }],
            false,
            Some((2, ReadFault::Fails)),
        ),
        holon(
            0,
            vec![
                Move {
                    block: 9,
                    to: 3,
                    at: 8,
                },
                Move {
                    block: 11,
                    to: 0,
                    at: 8,
                },
                TogglePage { block: 3 },
            ],
            true,
            None,
        ),
        holon(
            0,
            vec![
                Add { parent: 5, at: 5 },
                Move {
                    block: 11,
                    to: 1,
                    at: 6,
                },
                TogglePage { block: 7 },
            ],
            false,
            Some((6, ReadFault::Edit(TogglePage { block: 3 }))),
        ),
        holon(
            0,
            vec![Add { parent: 5, at: 7 }, Delete { line: 5 }],
            false,
            None,
        ),
        disk(8, true),
        holon(
            128,
            vec![
                Move {
                    block: 11,
                    to: 6,
                    at: 10,
                },
                Move {
                    block: 9,
                    to: 11,
                    at: 6,
                },
                TogglePage { block: 1 },
            ],
            true,
            None,
        ),
        disk(5, false),
    ]
}

/// Holon moves lines between files and makes lines pages, and the user deletes
/// a page's heading in another file: the page stays in its own file.
fn a_page_deleted_in_another_file_after_holon_moves() -> Vec<Step> {
    use Edit::*;
    let holon = |before, edits, split, fault| Step::Holon {
        before,
        edits,
        split,
        fault,
    };
    vec![
        Step::Disk {
            line: 7,
            waits: true,
        },
        holon(
            125,
            vec![
                Move {
                    block: 1,
                    to: 9,
                    at: 8,
                },
                Move {
                    block: 3,
                    to: 11,
                    at: 1,
                },
                Move {
                    block: 9,
                    to: 11,
                    at: 7,
                },
            ],
            false,
            None,
        ),
        holon(
            0,
            vec![
                Add { parent: 7, at: 4 },
                TogglePage { block: 8 },
                TogglePage { block: 0 },
            ],
            true,
            Some((4, ReadFault::Edit(Add { parent: 9, at: 4 }))),
        ),
        holon(
            0,
            vec![
                TogglePage { block: 0 },
                TogglePage { block: 10 },
                Add { parent: 5, at: 2 },
            ],
            false,
            None,
        ),
        holon(
            0,
            vec![Add { parent: 9, at: 7 }],
            true,
            Some((5, ReadFault::Edit(Add { parent: 8, at: 9 }))),
        ),
        Step::Disk {
            line: 10,
            waits: true,
        },
        Step::Race {
            order: RaceOrder::HolonEditFirst,
            edit: Move {
                block: 9,
                to: 2,
                at: 6,
            },
            line: 1,
        },
    ]
}

/// The user deletes lines of Notes while Holon moves a line of Other below a
/// line of Notes, and then that line's parent becomes a page: Notes keeps the
/// moved subtree while its page has another file. The user's next edit of
/// Notes is applied, and no file declares a block whose page has another file.
/// `late` puts the last deletion after the page toggle. Without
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
/// move stays.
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
/// deletes a line of its old file: the old file keeps the moved lines.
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
                // 6: a line below the moved one, with or without a new10 before
                // it.
                Edit::Add { parent: 6, at: 0 },
            ],
        ),
    ]
}

/// [`a_move_out_of_a_file_the_user_edits`]: Holon has read the deletion of a
/// before its lines pick their place, or Holon adds the lines first.
fn a_move_out_in_order(deleted_first: bool) -> Vec<Step> {
    let mut steps = a_move_out_of_a_file_the_user_edits();
    if deleted_first {
        steps.insert(1, Step::Settle);
    } else {
        steps.swap(0, 1);
    }
    steps
}

/// Holon has read the user's deletion of c when it moves b with five lines
/// below it out of Notes.org and adds a line below one of the five.
fn a_move_out_after_a_read_deletion() -> Vec<Step> {
    let holon = |edits| Step::Holon {
        before: 0,
        edits,
        split: false,
        fault: None,
    };
    vec![
        holon(vec![Edit::Add { parent: 1, at: 0 }; 5]),
        Step::Settle,
        Step::DiskOf {
            block: "c",
            waits: false,
            start: Start::Leaf,
        },
        Step::Settle,
        holon(vec![
            Edit::Move {
                block: 1,
                to: 3,
                at: 0,
            },
            Edit::Add { parent: 8, at: 0 },
        ]),
    ]
}

const MOVE_LOST_AT_A_RENAME: &str =
    "Holon moves lost when the user renamed the file, and no notice names the line";
/// A property that no outside edit may give a line: Holon refuses the file.
const UNREADABLE_LINE: &str = ":WIDGET_ONLY: no\n";
const UNREADABLE_UNTOLD: &str = "a file that Holon cannot read stands without a notice";
const MOVED_BACK: &str = "Holon moves that the store undid";
const MOVE_LOST_AND_TOLD: &str =
    "Holon moves that the store does not hold, and a standing notice names the line";
const LIFTED_2009: &str = "the only errors are the failed ingest of Notes.org that misses only c, its quarantine is lifted at rest, and c is in the store and in the file of its page";

/// What [`a_lifted_2009_quarantine`] judges at rest.
struct Lifted2009<'a> {
    /// The steps are the fixed case `foundf`.
    foundf: bool,
    /// The file and the text of the failed ingest of each error the
    /// write-back reports, when the error is one.
    reports: Vec<Option<&'a (PathBuf, String)>>,
    notes: PathBuf,
    /// The quarantine of `notes` was cleared.
    cleared: bool,
    /// A quarantine of `notes` came after its last clear.
    quarantined: bool,
    c_in_store: bool,
    c_in_its_file: bool,
}

/// The known red of the fixed case `foundf`: every error is a walk of
/// Notes.org that misses exactly one expected block, c, the quarantine of
/// Notes.org is lifted, and c is in the store and in the file of its page.
fn a_lifted_2009_quarantine(l: &Lifted2009) -> bool {
    let misses_only_c = |text: &str| {
        let expected = text
            .split(" of ")
            .nth(1)
            .and_then(|rest| rest.split(' ').next())
            .and_then(|n| n.parse::<usize>().ok());
        expected.is_some_and(|n| n >= 1 && text == walk_2009(&l.notes, n - 1, n, "c"))
    };
    l.foundf
        && !l.reports.is_empty()
        && l.reports
            .iter()
            .all(|r| r.is_some_and(|(_, text)| misses_only_c(text)))
        && l.cleared
        && !l.quarantined
        && l.c_in_store
        && l.c_in_its_file
}

/// The error of a doc walk of `notes` that found `got` of `expected` blocks,
/// `missing` the first one missing.
fn walk_2009(notes: &Path, got: usize, expected: usize, missing: &str) -> String {
    format!(
        "[on_file_changed] doc walk (`get_blocks`) returned {got} of {expected} expected blocks \
         after ingest of {} (doc block:notes-page, feed_caught_up=true) — blocks failed to land \
         under this document; first missing: [\"block:{missing}\"]",
        notes.display()
    )
}

/// The pin takes only `foundf` with walks of Notes.org that miss exactly one
/// block, c, the quarantine lifted at rest and c in the store and its file:
/// another case, another or a second missing block, another file, another
/// error beside it, no clear, a quarantine after the clear, c missing at rest,
/// or a page file without c stay red.
#[test]
fn only_a_lifted_walk_without_c_is_the_2009_pin() {
    // A report: None for an error without a failed ingest, else (of Other.org,
    // blocks found, blocks expected, first missing).
    type Report = Option<(bool, usize, usize, &'static str)>;
    // (reports, foundf, cleared, quarantined after it, c in the store, c in the
    // file of its page)
    type Draw = (Vec<Report>, bool, bool, bool, bool, bool);
    let walk = |got: usize, expected: usize| Some((false, got, expected, "c"));
    let fixed: [Draw; 16] = [
        // Another case.
        (vec![walk(2, 3)], false, true, false, true, true),
        // Another first missing block.
        (
            vec![Some((false, 2, 3, "b"))],
            true,
            true,
            false,
            true,
            true,
        ),
        // Two blocks missing.
        (vec![walk(1, 3)], true, true, false, true, true),
        // Two of two missing.
        (vec![walk(0, 2)], true, true, false, true, true),
        // Not cleared.
        (vec![walk(2, 3)], true, false, false, true, true),
        // Cleared, then quarantined again.
        (vec![walk(2, 3)], true, true, true, true, true),
        // c is not in the store at rest.
        (vec![walk(2, 3)], true, true, false, false, true),
        // The file of c's page does not hold c.
        (vec![walk(2, 3)], true, true, false, true, false),
        // Another file.
        (vec![Some((true, 2, 3, "c"))], true, true, false, true, true),
        // Another error beside the walk.
        (vec![walk(2, 3), None], true, true, false, true, true),
        // No error.
        (vec![], true, true, false, true, true),
        // The hits.
        (vec![walk(2, 3)], true, true, false, true, true),
        (vec![walk(1, 2)], true, true, false, true, true),
        (vec![walk(73, 74)], true, true, false, true, true),
        (vec![walk(0, 1)], true, true, false, true, true),
        (vec![walk(2, 3), walk(1, 2)], true, true, false, true, true),
    ];
    let notes = PathBuf::from("/vault/Notes.org");
    let other = PathBuf::from("/vault/Other.org");
    let check = |(reports, foundf, cleared, quarantined, c_in_store, c_in_its_file): Draw| {
        let failed: Vec<Option<(PathBuf, String)>> = reports
            .iter()
            .map(|r| {
                r.map(|(in_other, got, expected, missing)| {
                    let path = if in_other { &other } else { &notes };
                    (path.clone(), walk_2009(path, got, expected, missing))
                })
            })
            .collect();
        let lifted = Lifted2009 {
            foundf,
            reports: failed.iter().map(Option::as_ref).collect(),
            notes: notes.clone(),
            cleared,
            quarantined,
            c_in_store,
            c_in_its_file,
        };
        let expected = foundf
            && !reports.is_empty()
            && reports.iter().all(|r| {
                r.is_some_and(|(in_other, got, expected, missing)| {
                    !in_other && got + 1 == expected && missing == "c"
                })
            })
            && cleared
            && !quarantined
            && c_in_store
            && c_in_its_file;
        prop_assert_eq!(
            a_lifted_2009_quarantine(&lifted),
            expected,
            "reports {:?} foundf {} cleared {} quarantined {} c in store {} c in its file {}",
            reports,
            foundf,
            cleared,
            quarantined,
            c_in_store,
            c_in_its_file
        );
        Ok(())
    };
    for (n, draw) in fixed.into_iter().enumerate() {
        check(draw.clone()).unwrap_or_else(|e| panic!("fixed input {n} {draw:?}: {e}"));
    }
    let report = prop::option::of((
        any::<bool>(),
        1usize..100,
        prop_oneof![Just(-2i64), Just(-1), Just(0)],
        prop_oneof![Just("c"), Just("b")],
    ))
    .prop_map(|r| {
        r.map(|(in_other, expected, off, missing)| {
            let got = (expected as i64 + off).max(0) as usize;
            (in_other, got.min(expected), expected, missing)
        })
    });
    proptest!(|(
        reports in prop::collection::vec(report, 0..4),
        foundf: bool,
        cleared: bool,
        quarantined: bool,
        c_in_store: bool,
        c_in_its_file: bool,
    )| {
        check((reports, foundf, cleared, quarantined, c_in_store, c_in_its_file))?;
    });
}
const DELETED_IN_THE_2050_WINDOW: &str = "Holon moves of blocks a user save deleted before the move, which the ingest deleted after the move from a read before it";

/// A Holon move of a block, with the rig's times around it.
struct Window {
    /// The first user save that deleted the block.
    saved: Option<Instant>,
    /// The doc walks of the page the block left.
    reads: Vec<Instant>,
    moved: Instant,
    /// The last ingest delete of the block.
    deleted: Option<Instant>,
    /// The parent of the block in the store at rest.
    at_rest: Option<EntityUri>,
    /// A notice names the block.
    named: bool,
}

/// The ingest deleted a block after Holon moved it: a user save deleted the
/// block before the move, the last walk of its page before the delete came
/// between the save and the move, and the block is gone without a notice.
fn in_the_2050_window(w: &Window) -> bool {
    let (Some(saved), Some(deleted)) = (w.saved, w.deleted) else {
        return false;
    };
    let read = w.reads.iter().filter(|r| **r < deleted).max();
    read.is_some_and(|r| saved < *r && *r < w.moved)
        && w.moved < deleted
        && w.at_rest.is_none()
        && !w.named
}

/// The window takes only a block a save deleted before the move and an ingest
/// deleted after the move, from a walk between the two: a move before that
/// walk, no save, a later walk, a block still in the store, or a notice stay
/// red.
#[test]
fn only_a_delete_from_a_walk_before_the_move_is_the_2050_window() {
    type Draw = (Option<u8>, Vec<u8>, u8, Option<u8>, u8, bool);
    let fixed: [Draw; 8] = [
        // The move before the walk of the ingest.
        (Some(1), vec![4], 2, Some(6), 0, false),
        // A walk between the move and the delete.
        (Some(1), vec![2, 5], 4, Some(6), 0, false),
        // No user save deleted the block.
        (None, vec![2], 4, Some(6), 0, false),
        // The block is in the store, below another parent.
        (Some(1), vec![2], 4, Some(6), 2, false),
        // A notice names the block.
        (Some(1), vec![2], 4, Some(6), 0, true),
        // The delete before the move.
        (Some(1), vec![2], 4, Some(3), 0, false),
        // The hit, with a walk of a later ingest after the delete.
        (Some(1), vec![2, 8], 4, Some(6), 0, false),
        // The hit.
        (Some(1), vec![2], 4, Some(6), 0, false),
    ];
    let check = |(saved, reads, moved, deleted, at_rest, named): Draw| {
        let base = Instant::now();
        let at = |ms: u8| base + Duration::from_millis(u64::from(ms));
        let parent = [None, Some(EntityUri::block("f")), Some(page("Notes"))]
            [usize::from(at_rest % 3)]
        .clone();
        let window = Window {
            saved: saved.map(at),
            reads: reads.iter().copied().map(at).collect(),
            moved: at(moved),
            deleted: deleted.map(at),
            at_rest: parent.clone(),
            named,
        };
        let expected = match (saved, deleted) {
            (Some(saved), Some(deleted)) => {
                saved < moved
                    && moved < deleted
                    && reads.iter().any(|r| saved < *r && *r < moved)
                    && !reads.iter().any(|r| moved <= *r && *r < deleted)
                    && parent.is_none()
                    && !named
            }
            _ => false,
        };
        prop_assert_eq!(
            in_the_2050_window(&window),
            expected,
            "saved {:?} reads {:?} moved {} deleted {:?} at rest {:?} named {}",
            saved,
            reads,
            moved,
            deleted,
            parent,
            named
        );
        Ok(())
    };
    for (n, draw) in fixed.into_iter().enumerate() {
        check(draw.clone()).unwrap_or_else(|e| panic!("fixed input {n} {draw:?}: {e}"));
    }
    proptest!(|(
        saved in prop::option::of(0u8..12),
        reads in prop::collection::vec(0u8..12, 0..4),
        moved in 0u8..12,
        deleted in prop::option::of(0u8..12),
        at_rest in 0u8..3,
        named: bool,
    )| {
        check((saved, reads, moved, deleted, at_rest, named))?;
    });
}

/// Only the user's last act on a line releases it, and only a deletion of no
/// copy, with no other file stating the line. A line the store still holds
/// needs a deletion that must hold; a line that is gone needs that Holon did
/// not change it after the save.
#[test]
fn only_the_users_last_deletion_releases_a_line() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum HolonsPart {
        Nothing,
        PageIsALine,
        ChangeNotShown,
        ChangedAfterTheSave,
    }
    #[derive(Debug, Clone, Copy)]
    enum Act {
        Paste,
        Delete {
            of_x: bool,
            copy: bool,
            elsewhere: bool,
            part: HolonsPart,
        },
    }
    use HolonsPart::*;
    let delete = |copy, elsewhere, part| Act::Delete {
        of_x: true,
        copy,
        elsewhere,
        part,
    };
    let (copy, last) = (delete(true, true, Nothing), delete(false, false, Nothing));
    let other = Act::Delete {
        of_x: false,
        copy: false,
        elsewhere: false,
        part: Nothing,
    };
    // The acts, and whether they release x: while the store holds it, and gone.
    let fixed = [
        (vec![], [false, false]),
        (vec![other], [false, false]),
        (vec![copy], [false, false]),
        (vec![delete(true, false, Nothing)], [false, false]),
        (vec![last], [true, true]),
        (vec![copy, last], [true, true]),
        (vec![copy, last, other], [true, true]),
        (vec![last, copy], [false, false]),
        (vec![copy, last, Act::Paste], [false, false]),
        (vec![copy, last, Act::Paste, last], [true, true]),
        (vec![copy, delete(false, true, Nothing)], [false, false]),
        (vec![copy, delete(false, false, PageIsALine)], [false, true]),
        (
            vec![copy, delete(false, false, ChangeNotShown)],
            [false, true],
        ),
        (
            vec![copy, delete(false, false, ChangedAfterTheSave)],
            [false, false],
        ),
    ];
    let act = prop_oneof![
        Just(Act::Paste),
        (
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            prop::sample::select(vec![
                Nothing,
                PageIsALine,
                ChangeNotShown,
                ChangedAfterTheSave
            ])
        )
            .prop_map(|(of_x, copy, elsewhere, part)| Act::Delete {
                of_x,
                copy,
                elsewhere,
                part
            }),
    ];
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        let x = EntityUri::block("x");
        let touched = HashMap::from([(x.clone(), 1)]);
        let mut in_store = vault.store.blocks();
        let gone = in_store.clone();
        in_store[0].id = x.clone();
        let check = |acts: &[Act], expected: Option<[bool; 2]>| {
            let (mut moved, mut deleted) = (Vec::new(), Vec::new());
            let (mut by_acts, mut a_copy_deleted) = ([false, false], false);
            for act in acts {
                let Act::Delete {
                    of_x,
                    copy,
                    elsewhere,
                    part,
                } = *act
                else {
                    moved.push((x.clone(), deleted.len()));
                    by_acts = [false, false];
                    continue;
                };
                if of_x {
                    let last_place = !copy && !elsewhere;
                    by_acts = [
                        last_place && part == Nothing,
                        last_place && part != ChangedAfterTheSave,
                    ];
                    a_copy_deleted |= copy;
                }
                deleted.push(Deletion {
                    copy,
                    held_elsewhere: elsewhere,
                    stale: (part == PageIsALine).then(|| page("Notes")),
                    unsaved: if part == ChangeNotShown {
                        Unsaved::OfTheLine
                    } else {
                        Unsaved::No
                    },
                    after: u64::from(part != ChangedAfterTheSave),
                    ..a_plain_deletion(if of_x { "x" } else { "d" }, "Notes.org".into(), "")
                });
            }
            let expected = expected.unwrap_or(by_acts);
            let released = [&in_store, &gone].map(|blocks| {
                let frees = |d: &Deletion| vault.frees(d, blocks, &touched);
                released(&x, &moved, &deleted, frees)
            });
            prop_assert_eq!(released, expected, "acts {:?}", acts);
            let wrong = copies_kept_wrong(&vault, &moved, &deleted, &HashSet::new(), &touched);
            prop_assert_eq!(
                wrong.contains(&"the deletion of a copy took x from the store".to_string()),
                a_copy_deleted && !expected[1],
                "acts {:?}: {:?}",
                acts,
                wrong
            );
            Ok(())
        };
        for (acts, expected) in &fixed {
            check(acts, Some(*expected)).unwrap_or_else(|e| panic!("fixed input {acts:?}: {e}"));
        }
        proptest!(|(acts in prop::collection::vec(act, 0..6))| {
            check(&acts, None)?;
        });
    });
}

/// Holon moves e from Other.org to Notes.org, and the user deletes it in `file`
/// while Holon has written Notes.org and not yet Other.org. The session is
/// stopped at rest.
async fn deleted_beside_an_old_text(errors: &Errors, file: &str) -> (Vault, Deletion) {
    use holon_filesystem::crash_injection;
    let vault = Vault::boot(errors).await;
    let e = EntityUri::block("e");
    let states =
        |name: &str| ids_in(&std::fs::read_to_string(vault.at(name)).unwrap()).contains(&e);
    crash_injection::hold_next_render(vault.at("Other.org"));
    // Holon writes the file of the first change first.
    holon_changes(&vault, &EntityUri::block("a"), "a in holon");
    holon_moves(&vault, "e", &page("Notes"), 0);
    vault.store.deliver();
    let began = Instant::now();
    while !(crash_injection::render_held() && states("Notes.org"))
        && began.elapsed() < Duration::from_secs(5)
    {
        vault.tick().await;
    }
    assert!(
        crash_injection::render_held() && states("Notes.org") && states("Other.org"),
        "RIG: Notes.org was not written before Other.org, no verdict: held {}, e in Notes {}, in Other {}",
        crash_injection::render_held(),
        states("Notes.org"),
        states("Other.org")
    );
    let d = vault
        .delete_picked(Pick::Id(&e), Some(&vault.at(file)))
        .await
        .expect("e is a leaf of the file");
    crash_injection::release_render();
    vault.settle().await;
    vault.rest().await;
    stop(&vault).await;
    (vault, d)
}

/// What [`user_moves_lost`] says of `line`, which the user pasted into `to` as
/// `text` before `deleted`: the red, and whether a notice keeps the line.
fn judged_after_a_paste(
    vault: &Vault,
    line: &EntityUri,
    to: &Path,
    text: &str,
    deleted: &[Deletion],
    touched: &HashMap<EntityUri, u64>,
) -> (bool, Vec<Pasted>) {
    let paste = (canonical(to), text.to_string());
    let mut pasted_into = vault.store.pasted_into.lock().unwrap();
    pasted_into.insert(line.clone(), paste);
    drop(pasted_into);
    let moved = [(line.clone(), 0)];
    let (lost, kept) = user_moves_lost(vault, &moved, deleted, &HashSet::new(), touched);
    (!lost.is_empty(), kept)
}

fn heading_text(line: &str) -> String {
    format!("* {line}\n:PROPERTIES:\n:ID: {line}\n:END:\n")
}

/// A line the user deleted beside another file that still stated it is free
/// only when that file showed an old text. Every subset of the near misses
/// runs on one real order, so there is nothing to draw.
#[test]
fn a_line_deleted_beside_an_old_text_is_free_only_by_the_save_that_took_it_out() {
    const MISSES: [&str; 7] = [
        "the deletion was in the old file",
        "no ingest took the line out",
        "the store lost it before the save",
        "the ingest of another file took it out",
        "the old file shows it at rest",
        "the store holds it again",
        "Holon changed it after the save",
    ];
    on_a_fresh_rig_running(|errors| async move {
        let (vault, mut d) = deleted_beside_an_old_text(&errors, "Notes.org").await;
        assert!(
            d.held_elsewhere && !d.copy,
            "RIG: Other.org is no old text: {d:?}"
        );
        let e = d.line.clone();
        let home = d.home.clone();
        let deleted = vault.store.deleted_at.lock().unwrap()[&e];
        let saved = save_of(&vault.fs.texts.lock().unwrap()[&canonical(&d.path)], &d).started;
        let reads = vault.store.reads.lock().unwrap().clone();
        let blocks = vault.store.blocks();
        let other = vault.at("Other.org");
        let text = std::fs::read_to_string(&other).unwrap();
        for subset in 0..1u32 << MISSES.len() {
            let misses = [0, 1, 2, 3, 4, 5, 6].map(|n| subset & (1 << n) != 0);
            let [in_old, never, before, by_other, shown, in_store, changed] = misses;
            d.home = home.clone().filter(|_| !in_old);
            let at = if before {
                saved - Duration::from_micros(1)
            } else {
                deleted
            };
            let mut deleted_at = vault.store.deleted_at.lock().unwrap();
            deleted_at.remove(&e);
            if !never {
                deleted_at.insert(e.clone(), at);
            }
            drop(deleted_at);
            let mut seen = reads.clone();
            if by_other {
                seen.retain(|(read, _)| *read <= at);
                seen.push((at, page("Other")));
            }
            *vault.store.reads.lock().unwrap() = seen;
            let shows = if shown {
                heading_text("e")
            } else {
                String::new()
            };
            std::fs::write(&other, format!("{text}\n{shows}")).unwrap();
            let mut store = blocks.clone();
            if in_store {
                store.push(Block::new_text(e.clone(), page("Notes"), "e"));
            }
            *vault.store.world.store.lock().unwrap() = store;
            let touched = HashMap::from([(e.clone(), d.after + u64::from(changed))]);
            let deletions = std::slice::from_ref(&d);
            let (lost, kept) =
                judged_after_a_paste(&vault, &e, &other, &heading_text("e"), deletions, &touched);
            let case: Vec<&str> = (0..7).filter(|n| misses[*n]).map(|n| MISSES[n]).collect();
            assert_eq!(lost, subset != 0 && !(shown && in_store), "{case:?}");
            assert!(kept.is_empty(), "{case:?}: {kept:?}");
        }
    });
}

/// Fixed case, not a PBT: the one order of
/// [`a_line_deleted_beside_an_old_text_is_free_only_by_the_save_that_took_it_out`]
/// with the deletion in the old file, whose record must not say that the store
/// held the line there.
#[test]
fn a_deletion_in_the_old_file_frees_nothing() {
    on_a_fresh_rig_running(|errors| async move {
        let (vault, d) = deleted_beside_an_old_text(&errors, "Other.org").await;
        assert_eq!((&d.home, d.held_elsewhere), (&None, true));
        let blocks = vault.store.blocks();
        assert!(!vault.frees(&d, &blocks, &HashMap::new()));
        vault
            .store
            .world
            .store
            .lock()
            .unwrap()
            .retain(|b| b.id != d.line);
        std::fs::write(vault.at("Notes.org"), "#+ID: notes-page\n").unwrap();
        let (lost, _) = judged_after_a_paste(
            &vault,
            &d.line,
            &d.path,
            &heading_text("e"),
            std::slice::from_ref(&d),
            &HashMap::new(),
        );
        assert!(lost);
    });
}

/// A paste that the store did not take in is kept only when it stands in the
/// file or the conflict copy that a standing notice names. Each place runs
/// with each notice, so there is nothing to draw.
#[test]
fn a_paste_outside_the_store_is_kept_only_where_a_standing_notice_names_it() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Stands {
        InTheFile,
        InTheCopy,
        InAnotherFile,
        WithAnotherText,
        BelowMoreStars,
        Nowhere,
    }
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Notice {
        None,
        Refused,
        RefusedThenRecovered,
        AnotherRefused,
        NoPageAnyMore,
        NoPageThenAPage,
        OfALine,
        OfAnotherFile,
        WithACopyOfAnotherFile,
        TheFileWon,
    }
    use Notice::*;
    use Stands::*;
    on_a_fresh_rig_running(|errors| async move {
        let (vault, a_org) = a_stale_page_file(&errors).await;
        stop(&vault).await;
        let (a, b, d) = (
            EntityUri::block("a"),
            EntityUri::block("b"),
            EntityUri::block("d"),
        );
        let (notes, other) = (vault.at("Notes.org"), vault.at("Other.org"));
        let mut world = vault.store.blocks();
        world.retain(|block| block.id != d);
        let mut a_page = world.clone();
        a_page
            .iter_mut()
            .find(|block| block.id == a)
            .unwrap()
            .set_page(true);
        let notes_text = without_line(&std::fs::read_to_string(&notes).unwrap(), "d");
        std::fs::write(&notes, notes_text).unwrap();
        let other_text = std::fs::read_to_string(&other).unwrap();
        let copy = holon_core::conflict_copy::path_for(&a_org, 1_766_000_000_000, 0);
        let other_copy = holon_core::conflict_copy::path_for(&other, 1_766_000_000_000, 0);
        let pasted = heading_text("d");
        for stands in [
            InTheFile,
            InTheCopy,
            InAnotherFile,
            WithAnotherText,
            BelowMoreStars,
            Nowhere,
        ] {
            let with = |text: &str, place| match stands {
                _ if stands == place => format!("{text}\n{pasted}"),
                WithAnotherText if place != InAnotherFile => {
                    format!(
                        "{text}\n{}",
                        heading_text("d").replacen("* d", "* d, changed", 1)
                    )
                }
                BelowMoreStars if place != InAnotherFile => format!("{text}\n*{pasted}"),
                _ => text.to_string(),
            };
            std::fs::write(&a_org, with("#+ID: a\n", InTheFile)).unwrap();
            std::fs::write(&copy, with("#+ID: a\n", InTheCopy)).unwrap();
            std::fs::write(&other_copy, format!("#+ID: a\n{pasted}")).unwrap();
            std::fs::write(&other, with(&other_text, InAnotherFile)).unwrap();
            for notice in [
                None,
                Refused,
                RefusedThenRecovered,
                AnotherRefused,
                NoPageAnyMore,
                NoPageThenAPage,
                OfALine,
                OfAnotherFile,
                WithACopyOfAnotherFile,
                TheFileWon,
            ] {
                let conditions = &vault.conditions;
                conditions.refused.lock().unwrap().clear();
                conditions.overrules.lock().unwrap().clear();
                *vault.store.world.store.lock().unwrap() = world.clone();
                let overruled = |id: &EntityUri, file: &Path, copy: &Path| {
                    let change = holon_conditions::HolonChange::Moved;
                    conditions.file_edit_overruled(id, file, "", change, copy)
                };
                match notice {
                    None => {}
                    Refused => conditions.ingest_refused(&a_org, "org", ""),
                    RefusedThenRecovered => {
                        conditions.ingest_refused(&a_org, "org", "");
                        conditions.ingest_recovered(&a_org);
                    }
                    AnotherRefused => conditions.ingest_refused(&other, "org", ""),
                    NoPageAnyMore => overruled(&a, &a_org, &copy),
                    NoPageThenAPage => {
                        overruled(&a, &a_org, &copy);
                        *vault.store.world.store.lock().unwrap() = a_page.clone();
                    }
                    OfALine => overruled(&b, &a_org, &copy),
                    OfAnotherFile => overruled(&a, &other, &copy),
                    WithACopyOfAnotherFile => overruled(&a, &a_org, &other_copy),
                    TheFileWon => conditions.holon_edit_overruled(&a, &a_org, "", &[], &copy),
                }
                let (lost, kept) =
                    judged_after_a_paste(&vault, &d, &a_org, &pasted, &[], &HashMap::new());
                let expected = matches!(
                    (stands, notice),
                    (InTheFile, Refused | NoPageAnyMore) | (InTheCopy, NoPageAnyMore)
                );
                assert_eq!(
                    (lost, kept.len()),
                    (!expected, usize::from(expected)),
                    "{stands:?}, {notice:?}"
                );
            }
        }
    });
}

/// The paste of d into a file that Holon does not take in: Other.org, which
/// states d twice then, or the file of the page a that Holon made a line. The
/// stopped session, the paste, and the conflict copies.
async fn a_paste_holon_does_not_take_in(errors: &Errors, twice: bool) -> (Vault, Pasted) {
    let (vault, to) = if twice {
        let vault = Vault::boot(errors).await;
        let other = vault.at("Other.org");
        (vault, other)
    } else {
        a_stale_page_file(errors).await
    };
    let d = EntityUri::block("d");
    let text = heading_text("d");
    let times = if twice { 2 } else { 1 };
    let paste = |old: &str| format!("{}\n{}", old.trim_end_matches('\n'), text.repeat(times));
    vault.save_on_disk(&to, paste, Option::None).await;
    let cut = |old: &str| without_line(old, "d");
    vault
        .save_on_disk(&vault.at("Notes.org"), cut, Some(&d))
        .await;
    vault.settle().await;
    vault.rest_after_scans().await;
    vault.settle().await;
    report(
        &vault,
        "the user moved d into a file Holon does not take in",
    );
    let (lost, mut kept) = judged_after_a_paste(&vault, &d, &to, &text, &[], &HashMap::new());
    assert_eq!((lost, kept.len()), (false, 1), "twice {twice}");
    stop(&vault).await;
    (vault, kept.remove(0))
}

/// The judge after a restart, in both files that Holon does not take in: the
/// paste is kept while it stands there with a notice of the new session, and
/// lost without its text. Fixed cases, not a PBT: the list is complete.
#[test]
fn a_paste_beside_a_notice_is_judged_again_after_a_restart() {
    for twice in [true, false] {
        for without_text in [false, true] {
            let (lost, notices) = on_a_fresh_rig_running(|errors| async move {
                let (vault, pasted) = a_paste_holon_does_not_take_in(&errors, twice).await;
                if without_text {
                    let copies = files_in(vault.root.path()).1;
                    for path in copies.iter().chain([&pasted.to]) {
                        let text = std::fs::read_to_string(path).unwrap();
                        std::fs::write(path, text.replace(&pasted.text, "")).unwrap();
                    }
                }
                let notices = format!("{:?}", vault.conditions.heard.lock().unwrap());
                let left = vault.store.stop_copy(vault.root.path(), "the paste");
                let (root, none) = (vault.root.path(), HashSet::new());
                let (kept, gone) = ([pasted], HashSet::new());
                let lost = wrong_after_a_restart(left, root, &errors, &kept, &none, &gone).await;
                (lost, notices)
            });
            let red = format!("{USER_MOVE_LOST} after a restart: d");
            let expected = if without_text { vec![red] } else { vec![] };
            assert_eq!(lost, expected, "twice {twice}: {notices}");
        }
    }
}

/// A line that an ingest deleted is red unless it is in the store at rest, or
/// Holon deleted it, or the user deleted or cut it, or replaced the write that
/// held it below a deleted line. A line or a copy that the user deleted above
/// it is no excuse. Every input of the choice, so not a PBT.
#[test]
fn a_line_an_ingest_deleted_without_a_user_save_is_red() {
    let (line, above) = (EntityUri::block("new18"), EntityUri::block("e"));
    let by_ingest = HashSet::from([line.clone()]);
    for mask in 0..128usize {
        let on = |bit: usize| mask & (1 << bit) != 0;
        let at_rest = Block::new_text(line.clone(), above.clone(), "new18");
        let at_rest: Vec<Block> = on(0).then_some(at_rest).into_iter().collect();
        let gone: HashSet<EntityUri> = on(1).then(|| line.clone()).into_iter().collect();
        let below = |on: bool| HashSet::from_iter(on.then(|| line.clone()));
        let mut deleted = vec![Deletion {
            below: below(on(5)),
            unseen_below: below(on(5)),
            copy: on(6),
            replaced_below: below(on(3)),
            ..a_plain_deletion("e", "Notes.org".into(), "")
        }];
        if on(2) {
            deleted.push(a_plain_deletion("new18", "Notes.org".into(), ""));
        }
        let user_moved = vec![(if on(4) { &line } else { &above }.clone(), 0)];
        let wrong = deleted_by_no_save(&by_ingest, &at_rest, &deleted, &user_moved, &gone);
        let red = vec![format!("{DELETED_BY_NO_SAVE}: new18")];
        let excused = (0..5).any(on);
        assert_eq!(wrong, if excused { vec![] } else { red }, "{mask:07b}");
    }
}

/// Holon adds a line below b, the user deletes b from a file that does not show
/// it, and an ingest takes the new line too: red. Without that loss Holon keeps
/// the line. The rig self-test, fixed cases: the step runs
/// [`deleted_by_no_save`] on a deletion that the rig records.
#[test]
fn a_line_lost_below_a_line_the_user_deletes_is_red() {
    let steps = |lost: Option<Step>| {
        let mut steps = vec![
            Step::HolonUnfed(vec![Edit::Add { parent: 1, at: 0 }]),
            Step::DiskOf {
                block: "b",
                waits: false,
                start: Start::Leaf,
            },
            Step::Holon {
                before: 0,
                edits: vec![],
                split: false,
                fault: None,
            },
        ];
        steps.extend(lost);
        steps
    };
    on_a_fresh_rig(&steps(None)).unwrap();
    let lost = Step::IngestDeletes {
        block: "new10",
        below: "b",
    };
    let red = on_a_fresh_rig(&steps(Some(lost))).unwrap_err().to_string();
    let named = format!("{DELETED_BY_NO_SAVE}: new10");
    assert!(red.contains(&named), "{red}");
}

/// The user types in a line, and Holon does too in each of its orders and
/// beside each order of a race: no word is lost. One fixed case for each
/// member; the drawn cases put them beside other steps.
#[test]
fn a_typed_word_is_kept_whoever_types_first() {
    let mut cases = Vec::new();
    for holon in [HolonTypes::Not, HolonTypes::Before, HolonTypes::After] {
        for waits in [false, true] {
            let line = 0;
            cases.push(vec![Step::Type { line, waits, holon }]);
        }
    }
    for order in [
        RaceOrder::DiskEditFirst,
        RaceOrder::HolonEditFirst,
        RaceOrder::SaveInsideHolonWrite,
    ] {
        let edit = Edit::Type { line: 0 };
        let line = 3;
        cases.push(vec![Step::Race { order, edit, line }]);
    }
    let red: Vec<String> = cases
        .iter()
        .filter_map(|steps| Some((steps, on_a_fresh_rig(steps).err()?)))
        .map(|(steps, e)| format!("{steps:?}: {e}"))
        .collect();
    assert!(red.is_empty(), "{}", red.join("\n"));
}

/// The user types a word, and the store loses it: red with its class, for a
/// loss that reaches the file and for one that does not. The rig self-test.
#[test]
fn a_typed_word_that_the_store_loses_is_red() {
    let steps = |lost: Option<bool>| {
        let types = Step::Type {
            line: 0,
            waits: false,
            holon: HolonTypes::Not,
        };
        let goes = lost.map(|fed| Step::TextGoes { block: "a", fed });
        std::iter::once(types).chain(goes).collect::<Vec<_>>()
    };
    on_a_fresh_rig(&steps(None)).unwrap();
    for (fed, class) in [(true, WORD_LOST), (false, TEXTS_DIFFER)] {
        let red = on_a_fresh_rig(&steps(Some(fed))).unwrap_err().to_string();
        assert!(only_class(&red, class), "fed {fed}: {red}");
    }
}

/// A word that goes with its line is red unless the store had read it, the user
/// deleted the line after it, or a notice names the word. Every combination, so
/// not a PBT.
#[test]
fn a_word_of_the_user_goes_with_its_line_only_when_read_deleted_or_told() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        let (gone, other) = (EntityUri::block("gone"), EntityUri::block("other"));
        let before = Instant::now();
        let word = || Typed {
            word: format!("{USER_WORD}1"),
            line: gone.clone(),
            at: before + Duration::from_secs(1),
        };
        let deletions = [
            None,
            Some((gone.clone(), before)),
            Some((gone.clone(), before + Duration::from_secs(2))),
            Some((other, before + Duration::from_secs(2))),
        ];
        let notices = [None, Some("text: user11"), Some("text: \"gone user1\"")];
        for mask in 0..4 * deletions.len() * notices.len() {
            let (read, taken_back) = (mask & 1 != 0, mask & 2 != 0);
            let n = mask / 4 % deletions.len();
            let notice = notices[mask / 4 / deletions.len()];
            *vault.store.typed.lock().unwrap() = vec![word()];
            *vault.store.words_read.lock().unwrap() = HashSet::from_iter(read.then(|| word().word));
            vault.conditions.heard.lock().unwrap().clear();
            if let Some(detail) = notice {
                let file = vault.at("Notes.org");
                vault
                    .conditions
                    .hear("ingest_refused", &[&file], &[], detail);
                if taken_back {
                    vault.conditions.hear("ingest_recovered", &[&file], &[], "");
                }
            }
            let (lost, with_its_line, differ) =
                vault.wrong_texts(&HashSet::new(), deletions[n].as_slice(), &[]);
            let excused = read || n == 2 || notice == notices[2] && !taken_back;
            let want = Vec::from_iter((!excused).then(|| "user1 in gone".to_string()));
            assert_eq!(
                (lost, with_its_line, differ),
                (vec![], want, vec![]),
                "read {read} deletion {n} notice {notice:?} taken back {taken_back}"
            );
        }
    });
}

/// The user types in f, Holon moves f to the other page, and the user deletes f
/// with the word from its old file.
#[test]
fn a_word_the_user_deletes_with_its_line_is_no_loss() {
    let line = |line| Step::Type {
        line,
        waits: false,
        holon: HolonTypes::Not,
    };
    let moved = Step::Holon {
        before: 0,
        edits: vec![Edit::Move {
            block: 5,
            to: 7,
            at: 7,
        }],
        split: true,
        fault: None,
    };
    let cut = Step::Disk {
        line: 11,
        waits: true,
    };
    on_a_fresh_rig(&[line(5), moved, cut]).unwrap();
}

/// A lost word whose line stands is red unless the user's save took the line
/// out of a text that held the word, after the word was typed. Every
/// combination, so not a PBT.
#[test]
fn a_lost_word_of_a_standing_line_is_explained_only_by_the_deletion_of_the_word() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        let (f, path) = (EntityUri::block("f"), vault.at("Other.org"));
        let without_word = std::fs::read_to_string(&path).unwrap();
        let with_word = without_word.replacen("* f\n", "* f user1\n", 1);
        assert_ne!(with_word, without_word, "RIG: {without_word}");
        let without_line = with_word[..with_word.find("* f").unwrap()].to_string();
        let start = Instant::now();
        let typed_at = start + Duration::from_secs(5);
        for mask in 0..16u64 {
            let [held_word, line_goes, later, by_user] = [0, 1, 2, 3].map(|n| mask & (1 << n) != 0);
            let saved_at = start + Duration::from_secs(if later { 6 } else { 4 });
            vault.fs.texts.lock().unwrap().remove(&canonical(&path));
            let old = if held_word { &with_word } else { &without_word };
            let new = if line_goes {
                &without_line
            } else {
                &without_word
            };
            let by = if by_user { By::User } else { By::HolonReplace };
            vault.fs.seen(&path, By::HolonRead, old, 0, start);
            vault.fs.seen(&path, by, new, 0, saved_at);
            *vault.store.typed.lock().unwrap() = vec![Typed {
                word: format!("{USER_WORD}1"),
                line: f.clone(),
                at: typed_at,
            }];
            let taken_out = [(f.clone(), saved_at)];
            let (lost, _, _) = vault.wrong_texts(&HashSet::new(), &[], &taken_out);
            let want = Vec::from_iter((mask != 15).then(|| "user1 in f".to_string()));
            assert_eq!(
                lost, want,
                "held the word {held_word}, line goes {line_goes}, later {later}, by the user {by_user}"
            );
        }
    });
}

/// A file may differ from the store only while its own refusal stands with a
/// notice that names it, and it holds the user's last save. Every subset of
/// the near misses runs, so there is nothing to draw.
#[test]
fn a_file_differs_from_the_store_only_while_its_refusal_and_its_notice_stand() {
    const MISSES: [&str; 5] = [
        "no notice names it",
        "a notice names another file",
        "its refusal ended",
        "Holon wrote it after the save",
        "it does not hold the save",
    ];
    on_a_fresh_rig_running(|errors| async move {
        let (vault, pasted) = a_paste_holon_does_not_take_in(&errors, true).await;
        let (notes, other) = (canonical(&vault.at("Notes.org")), pasted.to);
        let saved = std::fs::read_to_string(&other).unwrap();
        let recorded = vault.store.files.refusals.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1, "RIG: the refusals {recorded:?}");
        let now = Instant::now();
        for subset in 0..1u32 << MISSES.len() {
            let misses = [0, 1, 2, 3, 4].map(|n| subset & (1 << n) != 0);
            let [silent, of_another, ended, written, cut_short] = misses;
            let mut noticed = HashSet::new();
            if !silent {
                noticed.insert(other.clone());
            }
            if of_another {
                noticed.insert(notes.clone());
            }
            *vault.conditions.refused.lock().unwrap() = noticed;
            let mut refusals = recorded.clone();
            if ended {
                refusals.clear();
            }
            *vault.store.files.refusals.lock().unwrap() = refusals;
            std::fs::write(&other, &saved).unwrap();
            vault.fs.seen(&other, By::User, &saved, 0, now);
            if written {
                vault.fs.seen(&other, By::HolonWrite, &saved, 0, now);
            }
            if cut_short {
                std::fs::write(&other, saved.trim_end()).unwrap();
            }
            let case: Vec<&str> = (0..5).filter(|n| misses[*n]).map(|n| MISSES[n]).collect();
            // A notice about another file beside the own one takes nothing
            // away.
            let red = silent || ended || written || cut_short;
            let (wrong, stale, refused) = vault.wrong_files(&HashSet::new());
            assert!(stale.is_empty(), "{case:?}: {stale:?}");
            assert_eq!(wrong.len(), usize::from(red), "{case:?}: {wrong:?}");
            assert!(wrong.iter().all(|w| w.starts_with("Other.org holds")));
            assert_eq!(refused.contains(&other), !red, "{case:?}");
        }
        // The refusal of Other.org excuses no difference of Notes.org.
        vault.conditions.refused.lock().unwrap().insert(other);
        let text = std::fs::read_to_string(&notes).unwrap();
        std::fs::write(&notes, without_line(&text, "a")).unwrap();
        let (wrong, _, _) = vault.wrong_files(&HashSet::new());
        assert!(
            wrong.iter().any(|w| w.starts_with("Notes.org holds")),
            "{wrong:?}"
        );
    });
}

/// After the user corrected a refused file, a refusal that stands, a file that
/// differs and a line that is nowhere are each red. Every subset runs, so there
/// is nothing to draw.
#[test]
fn a_corrected_file_is_equal_to_the_store_and_keeps_each_line() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        stop(&vault).await;
        let other = canonical(&vault.at("Other.org"));
        let text = std::fs::read_to_string(&other).unwrap();
        let blocks = vault.store.blocks();
        let files = HashSet::from([other.clone()]);
        for subset in 0..16u32 {
            let [stands, differs, lost, by_holon] = [0, 1, 2, 3].map(|n| subset & (1 << n) != 0);
            let mut refused = vault.conditions.refused.lock().unwrap();
            refused.clear();
            if stands {
                refused.insert(other.clone());
            }
            drop(refused);
            let shown = if differs {
                without_line(&text, "e")
            } else {
                text.clone()
            };
            std::fs::write(&other, shown).unwrap();
            let mut stated = HashSet::from([EntityUri::block("e"), EntityUri::block("f")]);
            if lost {
                stated.insert(EntityUri::block("x"));
            }
            let gone: HashSet<String> = by_holon
                .then(|| EntityUri::block("x").to_string())
                .into_iter()
                .collect();
            let wrong = corrected_wrong(&vault, &files, &stated, &gone);
            let expected =
                usize::from(stands) + usize::from(differs) + usize::from(lost && !by_holon);
            assert_eq!(wrong.len(), expected, "{subset:04b}: {wrong:?}");
        }
        *vault.store.world.store.lock().unwrap() = blocks;
    });
}

/// The end of a share asks the watch loop which page has a held file. Without
/// a loop the answer is an error, never "not held". One question to each state
/// of the loop, so not a PBT.
#[test]
fn the_watch_loop_answers_which_page_has_a_held_file() {
    use holon_filesystem::ShareFileHolds;
    on_a_fresh_rig_running(|errors| async move {
        let page = EntityUri::block("notes");
        let no_loop = OrgSyncIdleSignal::new().hold_of(&page).await;
        assert!(no_loop.is_err(), "{no_loop:?}");

        let vault = Vault::boot(&errors).await;
        let holds = vault._injector.resolve::<dyn ShareFileHolds>();
        let files = vault.files();
        let refused = vault.save_unreadable(0).await;
        vault.settle().await;
        for (page, file) in &files {
            let hold = holds.hold_of(page).await.unwrap();
            assert_eq!(hold.is_some(), *file == refused, "{page}: {hold:?}");
            let names_the_cause = |hold: &String| hold.contains("WIDGET_ONLY");
            assert!(hold.iter().all(names_the_cause), "{page}: {hold:?}");
        }
        vault.save_on_disk(&refused, str::to_string, None).await;
        vault.settle().await;
        for page in files.keys() {
            assert_eq!(holds.hold_of(page).await.unwrap(), None, "{page}");
        }
        stop(&vault).await;
        let ended = holds.hold_of(&page).await;
        assert!(ended.is_err(), "{ended:?}");
    });
}

/// A file that Holon refuses, from the refusal to its end: the file differs,
/// the user corrects it, and file and store are equal in the same session, and
/// again in a session that starts on the refused file. The two files that Holon
/// does not take in are the whole list, so not a PBT.
#[test]
fn a_refused_file_ends_equal_to_the_store_when_the_user_corrects_it() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        let other = vault.at("Other.org");
        let twice = heading_text("d").repeat(2);
        let paste = |old: &str| format!("{}\n{twice}", old.trim_end_matches('\n'));
        vault.save_on_disk(&other, paste, None).await;
        let (d, cut) = (EntityUri::block("d"), |old: &str| without_line(old, "d"));
        vault
            .save_on_disk(&vault.at("Notes.org"), cut, Some(&d))
            .await;
        vault.settle().await;
        vault.rest_after_scans().await;
        vault.settle().await;
        let (wrong, stale, refused) = vault.wrong_files(&HashSet::new());
        assert_eq!((wrong, stale), (vec![], vec![]));
        assert_eq!(refused, HashSet::from([canonical(&other)]));
        let left = vault.store.stop_copy(vault.root.path(), "the refusal");
        let gone = HashSet::new();
        let here = wrong_after_a_correction(&vault, &refused, &gone).await;
        assert_eq!(here, Vec::<String>::new());
        assert!(vault.store.world.block(&d).is_some());
        stop(&vault).await;
        let root = vault.root.path();
        let again = wrong_after_a_restart(left, root, &errors, &[], &refused, &gone).await;
        assert_eq!(again, Vec::<String>::new());
    });
}

/// Holon moves f into Notes.org and has not yet written Other.org, which still
/// shows f. The user cuts f from Notes.org and pastes it into Other.org, so
/// that Other.org states f twice and Holon refuses it (case 09, 9 of run 6).
fn a_paste_beside_the_old_text_of_the_line() -> Vec<Step> {
    vec![
        Step::HoldRender("Other.org"),
        Step::Holon {
            before: 0,
            // The first change is in Notes.org, which Holon writes first.
            edits: vec![
                Edit::Add { parent: 6, at: 0 },
                Edit::Move {
                    block: 5,
                    to: 6,
                    at: 0,
                },
            ],
            split: false,
            fault: None,
        },
        Step::UserMoveOf {
            block: "f",
            to: "other-page",
            paste_first: true,
            start: Start::Leaf,
        },
    ]
}

/// The judges of a paste beside a notice and of a refused file run in a whole
/// case, with the user's correction and the restart. One forced order, so not
/// a PBT.
#[test]
fn a_case_with_a_refused_file_is_judged_after_a_restart_and_a_correction() {
    let before = [KEPT_BESIDE_A_NOTICE, REFUSED_AS_SAVED].map(drawn);
    let judged = on_a_fresh_rig(&a_paste_beside_the_old_text_of_the_line());
    assert!(judged.is_ok(), "{judged:?}");
    let after = [KEPT_BESIDE_A_NOTICE, REFUSED_AS_SAVED].map(drawn);
    assert_eq!(after, before.map(|n| n + 1));
}

/// Five lost user moves that a random series found, as the judge sees them,
/// with the times of their traces in milliseconds. Fixed inputs, not a PBT.
#[test]
fn the_judge_of_user_moves_on_the_traces_of_run_6() {
    struct Trace {
        case: &'static str,
        line: &'static str,
        /// The page of the file with the deletion, whether the store held the
        /// line there, whether another file stated it, and the save.
        deletion: Option<(&'static str, bool, bool, f64)>,
        /// Whether Holon changed the line after the save.
        changed: bool,
        reads: &'static [(f64, &'static str)],
        deleted: f64,
        /// The file of the paste refused, or of a page that is a line now.
        refused: Option<bool>,
        lost: bool,
    }
    let traces = [
        Trace {
            case: "10, 20",
            line: "a",
            deletion: Some(("Notes", true, true, 64.0)),
            changed: false,
            reads: &[
                (57.0, "Notes"),
                (67.3, "Notes"),
                (68.6, "Notes"),
                (68.7, "Notes"),
            ],
            deleted: 68.5,
            refused: None,
            lost: false,
        },
        Trace {
            case: "12, 6",
            line: "d",
            deletion: Some(("Notes", true, true, 82.8)),
            changed: false,
            reads: &[
                (81.8, "a"),
                (87.7, "Other"),
                (91.3, "Notes"),
                (95.0, "Notes"),
                (102.1, "f"),
            ],
            deleted: 94.9,
            refused: None,
            lost: false,
        },
        Trace {
            case: "03, 53",
            line: "d",
            deletion: Some(("Other", false, false, 66.6)),
            changed: true,
            reads: &[(67.9, "Notes"), (71.8, "Notes")],
            deleted: 71.2,
            refused: None,
            lost: true,
        },
        Trace {
            case: "09, 9",
            line: "f",
            deletion: None,
            changed: false,
            reads: &[],
            deleted: 56.5,
            refused: Some(true),
            lost: false,
        },
        Trace {
            case: "17, 27",
            line: "new110",
            deletion: None,
            changed: false,
            reads: &[(815.6, "Other")],
            deleted: 955.1,
            refused: Some(false),
            lost: false,
        },
    ];
    for trace in traces {
        let case = trace.case;
        let lost = on_a_fresh_rig_running(|errors| async move {
            let vault = Vault::boot(&errors).await;
            stop(&vault).await;
            let line = EntityUri::block(trace.line);
            let start = Instant::now();
            let at = |ms: f64| start + Duration::from_secs_f64(ms / 1000.0);
            let text = heading_text(trace.line);
            let (notes, other) = (vault.at("Notes.org"), vault.at("Other.org"));
            for file in [&notes, &other] {
                let old = std::fs::read_to_string(file).unwrap();
                if ids_in(&old).contains(&line) {
                    std::fs::write(file, without_line(&old, trace.line)).unwrap();
                }
            }
            vault
                .store
                .world
                .store
                .lock()
                .unwrap()
                .retain(|b| b.id != line);
            let mut deleted_at = vault.store.deleted_at.lock().unwrap();
            deleted_at.insert(line.clone(), at(trace.deleted));
            drop(deleted_at);
            *vault.store.reads.lock().unwrap() = trace
                .reads
                .iter()
                .map(|(ms, of)| (at(*ms), page(of)))
                .collect();
            let mut to = other.clone();
            match trace.refused {
                Some(true) => {
                    let old = std::fs::read_to_string(&other).unwrap();
                    std::fs::write(&other, format!("{old}\n{text}{text}")).unwrap();
                    vault
                        .conditions
                        .ingest_refused(&other, "org", "org id collision");
                }
                Some(false) => {
                    to = vault.at("new105.org");
                    let of = EntityUri::block("new105");
                    let block = Block::new_text(of.clone(), page("Other"), "new105");
                    vault.store.world.store.lock().unwrap().push(block);
                    let copy = holon_core::conflict_copy::path_for(&to, 1_766_000_000_000, 0);
                    let held = format!("#+ID: new105\n{text}");
                    std::fs::write(&to, &held).unwrap();
                    std::fs::write(&copy, &held).unwrap();
                    let change = holon_conditions::HolonChange::Moved;
                    vault
                        .conditions
                        .file_edit_overruled(&of, &to, &held, change, &copy);
                }
                None => {}
            }
            let deleted: Vec<Deletion> = trace
                .deletion
                .map(|(of, home, held_elsewhere, saved)| {
                    let path = vault.at(&format!("{of}.org"));
                    let left = std::fs::read_to_string(&path).unwrap();
                    vault.fs.seen(&path, By::User, &left, 0, at(saved));
                    Deletion {
                        held_elsewhere,
                        home: home.then(|| page(of)),
                        ..a_plain_deletion(trace.line, path, &left)
                    }
                })
                .into_iter()
                .collect();
            let touched = HashMap::from([(line.clone(), u64::from(trace.changed))]);
            judged_after_a_paste(&vault, &line, &to, &text, &deleted, &touched).0
        });
        assert_eq!(lost, trace.lost, "case {case}");
    }
}

/// The ingest applies a delete it decided before a Holon move of the block.
const DELETED_AFTER_THE_MOVE: &str = "b moved from below notes-page to below f, the store has None";
const MOVED_LOST: &str = "Holon moves lost by an overruled file edit that did not hold the move";
const OLD_FILE_KEEPS: &str = "the old file of a Holon move keeps lines of the moved subtree";
/// The line that the old file of `a_move_out_of_a_file_the_user_edits` keeps.
const NEW132_KEPT: &str = r#"Notes.org holds [] below new100, and the store Some("[new132]")"#;
/// The move that the store undoes in `a_move_while_the_user_deletes_lines`.
/// Holon takes the notice that names b back before the rest.
const B_MOVED_BACK: &str =
    r#"b moved from below notes-page to below c, the store has Some("notes-page")"#;
const COPY_KEPT: &str =
    "a file Holon did not write since the user's save keeps blocks of another page's file";

/// How each word begins that the user types.
const USER_WORD: &str = "user";
const WORD_LOST: &str = "a typed word is in no file and in no line of the store";
const WORD_UNTOLD: &str =
    "a word of the user that Holon had not read went with its line, and no notice names it";
const TEXTS_DIFFER: &str = "the store and the file hold other texts of one line";

/// Between two classes of one red. No `{:?}` text holds a line break.
const ALSO: &str = "\nand also ";

fn class_red<T: std::fmt::Debug>(class: &str, lost: &[T]) -> Option<String> {
    (!lost.is_empty()).then(|| format!("{class}: {lost:?}"))
}

/// Whether `red` starts with `assertion` and names no other class.
fn names_only(red: &str, assertion: &str) -> bool {
    red.starts_with(&format!("Case failed: {assertion}")) && !red.contains(ALSO)
}

/// Whether `red` names `class` and no other class.
fn only_class(red: &str, class: &str) -> bool {
    names_only(red, &format!("{class}: "))
}

/// Whether `red` is only of kept copies, each of them in `file`.
fn kept_only_in(red: &str, file: &str) -> bool {
    only_class(red, COPY_KEPT)
        && red
            .strip_prefix(&format!("Case failed: {COPY_KEPT}: [\""))
            .and_then(|rest| rest.split_once("\"] at "))
            .is_some_and(|(copies, _)| {
                copies
                    .split("\", \"")
                    .all(|copy| copy.ends_with(&format!(" in {file}")))
            })
}

/// The card of a red of the fixed case `a_move_out_of_a_file_the_user_edits`:
/// the old file keeps the known line, alone or with kept copies that are all
/// in Notes.org.
fn edited_file_red_card(red: &str) -> Option<&'static str> {
    let known = class_red(OLD_FILE_KEEPS, &[NEW132_KEPT]).unwrap();
    let with_copies = red.split_once(ALSO).is_some_and(|(old, copies)| {
        names_only(old, &known) && kept_only_in(&format!("Case failed: {copies}"), "Notes.org")
    });
    (names_only(red, &known) || with_copies).then_some("old-file-keeps-lines")
}

/// Whether `result` is the red of exactly the kept `copies`.
fn kept_exactly(result: &Result<(), TestCaseError>, copies: &[&str]) -> bool {
    result.as_ref().is_err_and(|e| {
        e.to_string()
            .starts_with(&format!("Case failed: {COPY_KEPT}: {copies:?} at "))
    })
}

const E3RED_COPIES: [&str; 1] = ["e in e.org"];
const R4_COPIES: [&str; 3] = ["b in Notes.org", "d in Notes.org", "e in Notes.org"];

/// A red of one class names no other class. Every combination of the classes
/// that [`run`] can name together, so not a PBT.
#[test]
fn a_red_of_one_class_names_no_other_class() {
    let classes = [
        MOVED_LOST,
        LIFTED_2009,
        STALE_SAVE_INSIDE,
        MOVED_BACK,
        MOVE_LOST_AND_TOLD,
        LOST_AFTER_THE_READ,
        OLD_FILE_KEEPS,
        COPY_KEPT,
        COPY_MOVED_OUT,
        FAILED_READ_ORPHAN,
        STALE_SAVE,
        LOST_BELOW_STALE_SAVE,
        WORD_LOST,
        WORD_UNTOLD,
        TEXTS_DIFFER,
        MOVE_OF_A_DELETED_LINE,
    ];
    for mask in 1..1usize << classes.len() {
        let parts: Vec<String> = (0..classes.len())
            .filter(|n| mask & (1 << n) != 0)
            .map(|n| class_red(classes[n], &["x"]).unwrap())
            .collect();
        let red = TestCaseError::fail(parts.join(ALSO)).to_string();
        for (n, class) in classes.iter().enumerate() {
            let alone = mask == 1 << n;
            assert_eq!(only_class(&red, class), alone, "{class} in {red}");
            assert_eq!(names_only(&red, class), alone, "{class} in {red}");
        }
    }
}

/// The kept copies of a fixed case are exactly the pinned ones: one more, one
/// less, or another file is red. Every combination of these copies, so not a
/// PBT.
#[test]
fn a_fixed_case_keeps_exactly_its_pinned_copies() {
    let others = ["e in c.org", "new100 in Notes.org"];
    let copies = [&R4_COPIES[..], &E3RED_COPIES[..], &others[..]].concat();
    for mask in 0..1usize << copies.len() {
        let kept: Vec<&str> = (0..copies.len())
            .filter(|n| mask & (1 << n) != 0)
            .map(|n| copies[n])
            .collect();
        let red = Err(TestCaseError::fail(format!(
            "{COPY_KEPT}: {kept:?} at x.rs:1"
        )));
        for pinned in [&R4_COPIES[..], &E3RED_COPIES[..]] {
            assert_eq!(
                kept_exactly(&red, pinned),
                kept == pinned,
                "{kept:?} for {pinned:?}"
            );
        }
    }
    assert!(!kept_exactly(&Ok(()), &E3RED_COPIES));
}

/// The moved subtree's old file excuses kept copies in Notes.org, and nothing
/// else does. Every combination of these copies with and without the old file
/// and a third class, so not a PBT.
#[test]
fn an_edited_file_keeps_copies_only_in_notes_org() {
    let copies = [
        "b in Notes.org",
        "new12 in Notes.org",
        "a in b.org",
        "e in MyNotes.org",
    ];
    for mask in 0..1usize << copies.len() {
        let kept: Vec<&str> = (0..copies.len())
            .filter(|n| mask & (1 << n) != 0)
            .map(|n| copies[n])
            .collect();
        let near = NEW132_KEPT.replace("new100", "new101");
        for old in [None, Some(NEW132_KEPT), Some(&near)] {
            for (before, after) in [
                (None, None),
                (Some(LOST_AFTER_THE_READ), None),
                (None, Some(FAILED_READ_ORPHAN)),
            ] {
                let third = |class: Option<&str>| class.and_then(|class| class_red(class, &["x"]));
                let old_keeps = old.and_then(|kept| class_red(OLD_FILE_KEEPS, &[kept]));
                let parts: Vec<String> = [
                    third(before),
                    old_keeps,
                    third(after),
                    class_red(COPY_KEPT, &kept),
                ]
                .into_iter()
                .flatten()
                .collect();
                let red = format!("Case failed: {} at x.rs:1", parts.join(ALSO));
                let alone = before.is_none() && after.is_none();
                let accepted = old == Some(NEW132_KEPT) && alone && mask & 0b1100 == 0;
                assert_eq!(edited_file_red_card(&red).is_some(), accepted, "{red}");
            }
        }
    }
}

/// A line lost to a stale save or to a Holon change after the ingest's read is
/// a known loss only when it is gone from the store, and a wrong conflict copy
/// is always red. Every input of the choice, so not a PBT.
#[test]
fn only_a_line_gone_from_the_store_is_a_known_loss() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        let (line, notes) = (EntityUri::block("d"), page("Notes"));
        let path = vault.files()[&notes].clone();
        let blocks = vault.store.blocks();
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        vault
            .store
            .deleted_at
            .lock()
            .unwrap()
            .insert(line.clone(), at(4));
        *vault.store.changed_at.lock().unwrap() = vec![(at(2), line.clone(), None)];
        let saves = [
            None,
            Some(StaleSave::InsideWrite),
            Some(StaleSave::BeforeReadBack),
            Some(StaleSave::AfterReadBack),
        ];
        for n in 0..saves.len() * 8 {
            let stale_save = saves[n / 8];
            let [raced, gone, copy] = [1, 2, 4].map(|bit| n & bit != 0);
            let read = at(if raced { 1 } else { 3 });
            *vault.store.reads.lock().unwrap() = vec![(read, notes.clone())];
            *vault.store.world.store.lock().unwrap() = blocks
                .iter()
                .filter(|b| !gone || b.id != line)
                .cloned()
                .collect();
            let overrule = Overrule {
                id: line.clone(),
                file: path.clone(),
                copy: path.clone(),
                text: String::new(),
                as_line: false,
                change: None,
            };
            *vault.conditions.overrules.lock().unwrap() =
                copy.then_some(overrule).into_iter().collect();
            let d = Deletion {
                unsaved: Unsaved::OfTheLine,
                below: HashSet::from([line.clone()]),
                page: Some(notes.clone()),
                stale_save,
                ..a_plain_deletion("d", path.clone(), "")
            };
            let judged = put_back_wrong(&vault, &[d], &HashMap::new(), &HashSet::new());
            let (copies, wrong): (Vec<String>, Vec<String>) = judged
                .wrong
                .into_iter()
                .partition(|w| w.starts_with("a conflict copy for "));
            let label = format!("{stale_save:?} raced {raced} gone {gone} copy {copy}");
            assert_eq!(copies.len(), usize::from(copy), "{label}: {copies:?}");
            let class = match stale_save {
                Some(StaleSave::InsideWrite) => Some(STALE_SAVE_INSIDE),
                Some(_) => Some(STALE_SAVE),
                None => raced.then_some(LOST_AFTER_THE_READ),
            }
            .filter(|_| gone);
            let lost: Vec<&str> = [
                (STALE_SAVE, &judged.by_stale_save),
                (STALE_SAVE_INSIDE, &judged.by_save_inside),
                (LOST_AFTER_THE_READ, &judged.by_old_read),
            ]
            .into_iter()
            .filter(|(_, lost)| !lost.is_empty())
            .map(|(class, _)| class)
            .collect();
            assert_eq!(lost, Vec::from_iter(class), "{label}");
            assert_eq!(wrong.is_empty(), class.is_some(), "{label}: {wrong:?}");
        }
    });
}

/// The user deletes d in r4 and r4n while Holon moves it.
fn d_gone_with_its_move() -> String {
    let d = "d moved from below notes-page to below a, the store has None, a save of Notes.org by the user took it out";
    class_red(MOVE_OF_A_DELETED_LINE, &[d]).unwrap()
}

const MOVE_OF_A_DELETED_LINE: &str =
    "Holon moves of lines a user save took out, gone with the line";

/// The entries of [`lost_moves`] whose line is in no store and went by the
/// user's own deletion, and the others. Each entry of a gone line tells who
/// took it out. Holon's move alone needs no notice; a text or a kind that Holon
/// gave the line needs one, unless the user had read it.
fn gone_by_the_user(
    lost: Vec<String>,
    cuts: &HashMap<EntityUri, UserCut>,
    edited: &[(EntityUri, Option<String>)],
    heard: &[Heard],
) -> (Vec<String>, Vec<String>) {
    let mut with_the_line = Vec::new();
    let mut others = Vec::new();
    for entry in lost {
        if !entry.ends_with(", the store has None") {
            others.push(entry);
            continue;
        }
        let (line, _) = entry.split_once(" moved from ").expect("a lost move");
        let line = EntityUri::block(line);
        let Some(cut) = cuts.get(&line) else {
            others.push(format!("{entry}, and no save of the user took it out"));
            continue;
        };
        let unread = edited.iter().any(|(id, word)| {
            let read = |word: &String| cut.read.split_whitespace().any(|w| w == word);
            *id == line && !word.as_ref().is_some_and(read)
        });
        let told = standing(heard).any(|h| h.tells_of(line.id(), cut.at));
        let entry = format!("{entry}, a save of {} by the user took it out", cut.file);
        if unread && !told {
            others.push(format!(
                "{entry}, and no notice names it though Holon had changed the line too"
            ));
        } else {
            with_the_line.push(entry);
        }
    }
    (with_the_line, others)
}

/// A moved line may go without a notice only when the user took it out and
/// Holon did nothing else to it that the user had not read. Every combination
/// of the inputs, so not a PBT.
#[test]
fn a_lost_line_is_the_users_deletion_only_when_the_user_took_it_out() {
    let line = EntityUri::block("a");
    let start = Instant::now();
    let at = |s: u64| start + Duration::from_secs(s);
    let edits = [
        vec![],
        vec![(EntityUri::block("b"), None)],
        vec![(line.clone(), Some("holon1".to_string()))],
        vec![(line.clone(), Some("holon11".to_string()))],
        vec![(line.clone(), None)],
    ];
    let notices = [
        None,
        Some(("a", "c", 1)),
        Some(("a", "c", 3)),
        Some(("b", "c", 3)),
        Some(("b", "a", 3)),
    ];
    for mask in 0..4 * edits.len() * notices.len() {
        let (gone, cut) = (mask & 1 != 0, mask & 2 != 0);
        let n = mask / 4 % edits.len();
        let (edited, notice) = (&edits[n], notices[mask / 4 / edits.len()]);
        let now = if gone { "None" } else { r#"Some("c")"# };
        let entry = format!("a moved from below b to below d, the store has {now}");
        let user_cut = UserCut {
            file: "Notes.org".into(),
            read: "* a holon1\n".into(),
            at: at(2),
        };
        let cuts = HashMap::from_iter(cut.then(|| (line.clone(), user_cut)));
        let conditions = Conditions::default();
        if let Some((block, owner, s)) = notice {
            two_files(&conditions, block, owner);
            conditions.heard.lock().unwrap()[0].at = at(s);
        }
        let heard = conditions.heard.into_inner().unwrap();
        let (with_the_line, others) = gone_by_the_user(vec![entry.clone()], &cuts, edited, &heard);
        let label = format!("gone {gone} cut {cut} edited {edited:?} notice {notice:?}");
        let users = gone && cut && (n < 3 || notice == Some(("a", "c", 3)));
        assert_eq!(
            (with_the_line.len(), others.len()),
            (usize::from(users), usize::from(!users)),
            "{label}"
        );
        let text = with_the_line.iter().chain(&others).next().unwrap();
        assert!(text.starts_with(&entry), "{label}: {text}");
        assert_eq!(
            text.contains("a save of Notes.org by the user"),
            gone && cut,
            "{label}: {text}"
        );
        assert_eq!(
            text.contains("no save of the user"),
            gone && !cut,
            "{label}: {text}"
        );
    }
}

fn put_elsewhere(lost: &[String]) -> String {
    format!("Holon moves whose block the store lost or put elsewhere: {lost:?}")
}

/// The move that the store undoes in `a_conflict_copy_beside_a_file`.
const C_MOVED_BACK: &str = r#"c moved from below b to below d, the store has Some("notes-page")"#;

/// The card of a red of the fixed case `a_conflict_copy_beside_a_file`: c back
/// below the page as the only lost move, after an overruled file edit that did
/// not hold the move, or after the ingest of the older Notes.org.
fn conflict_copy_red_card(red: &str) -> Option<&'static str> {
    let overruled = format!("{MOVED_LOST}{EACH_AS_2076}: {C_MOVED_BACK}; {AS_2076};");
    if names_only(red, &overruled) && red.matches(AS_2076).count() == 1 {
        Some("move-lost-to-an-overruled-edit")
    } else if names_only(red, &put_elsewhere(&[C_MOVED_BACK.to_string()])) {
        Some("change-after-the-read")
    } else {
        None
    }
}

/// If `red` says only that the store holds a again, which the user cut out of
/// Other.org. That save has the bytes from before Holon's write of a, so Holon
/// takes it for a save of an older text and writes a again.
fn only_a_came_back_in_other(red: &str) -> bool {
    let rest = red
        .strip_prefix("Case failed: 0 orders that nobody made: [] at rest: [\"a came back: saved ")
        .and_then(|saved| saved.split_once("/Other.org, "));
    let known = format!(
        r#"its page Some(\"other-page\") a page at the save true, now Some(Some(true)); the conflict copies []; the notices [] and []; {SAVE_REPLACED}: false"] reported: []"#
    );
    rest.is_some_and(|(root, rest)| {
        !root.contains("came back") && rest.starts_with(&known) && rest.contains(" classes: [] at ")
    })
}

/// The move that the ingest undoes in
/// `a_line_holon_moved_below_a_deleted_line`.
const A_GONE: &str = "a moved from below notes-page to below f, the store has None";

/// The cards of a red of the fixed case `foundf`: the ingest deleted a after
/// Holon moved it, the lifted quarantine of Notes.org that misses c, or both.
fn foundf_red_cards(red: &str) -> Option<Vec<&'static str>> {
    let a_gone = class_red(DELETED_IN_THE_2050_WINDOW, &[A_GONE]).unwrap();
    let lifted = format!("{LIFTED_2009}: ");
    red.strip_prefix("Case failed: ")?
        .split(ALSO)
        .map(|class| {
            if class.starts_with(&a_gone) {
                Some("change-after-the-read")
            } else if class.starts_with(&lifted) {
                Some("quarantine-lifted-at-rest")
            } else {
                None
            }
        })
        .collect()
}

const GIVES_UP_ON_A: &str = "stream-gives-up-on-a-deleted-block";

/// The panic of a write-back that gives up because the feed still has a, which
/// the user deleted. No file is written after it.
fn gave_up_on_a() -> String {
    let desync = "feed/authority desync";
    let first = format!("home_by: feed has block:a but the authority does not — {desync}");
    let next = format!("home_by locate_batch omitted snapshot entry block:a — {desync}");
    let died = |why: &str, n: u32| {
        format!(
            "[supervisor:org-writeback] stream DIED: {why} — restarting (restart {n}/3 in the last \
             60s); consumer state is dropped and re-seeded from the source snapshot"
        )
    };
    let errors: Vec<String> = [
        died(&first, 1),
        died(&next, 2),
        died(&next, 3),
        format!(
            "[supervisor:org-writeback] DIED 4 times within 60s — GIVING UP. Last error: {next}. \
             Derived state is now permanently stale for this process; escalating to degraded mode."
        ),
        format!(
            "org-writeback gave up after 4 restarts: {next} — org write-back is DOWN for the rest \
             of this process"
        ),
    ]
    .iter()
    .map(|message| format!("{{\"message\": \"{message}\"}}"))
    .collect();
    format!("the write-back does not settle: sent 7, applied 3, [], {errors:#?}")
}

/// Another line, a second line and a third class are no known red of the two
/// cases. Every combination of the forms, so not a PBT.
#[test]
fn a_known_undone_move_names_its_line_and_its_side() {
    let window = |lost: &[&str]| class_red(DELETED_IN_THE_2050_WINDOW, lost).unwrap();
    let lifted = format!("{LIFTED_2009}: []");
    let near = A_GONE.replace("a moved", "b moved");
    let elsewhere = A_GONE.replace("None", "Some(\"e\")");
    let foundf = |parts: &[&str]| {
        foundf_red_cards(&TestCaseError::fail(parts.join(ALSO)).to_string()).map(|c| c.len())
    };
    let known = window(&[A_GONE]);
    assert_eq!(foundf(&[&known]), Some(1));
    assert_eq!(foundf(&[&lifted]), Some(1));
    assert_eq!(foundf(&[&known, &lifted]), Some(2));
    for other in [
        window(&[&near]),
        window(&[&elsewhere]),
        window(&[A_GONE, &near]),
        class_red(WORD_LOST, &["user1"]).unwrap(),
    ] {
        assert_eq!(foundf(&[&other]), None, "{other}");
        assert_eq!(foundf(&[&known, &lifted, &other]), None, "{other}");
    }

    let rests = format!("; {AS_2076}; the move at change 1");
    let overruled = |lost: &[&str]| {
        let lost: Vec<String> = lost.iter().map(|l| format!("{l}{rests}")).collect();
        let red = format!("{MOVED_LOST}{EACH_AS_2076}: {}", lost.join("\n"));
        conflict_copy_red_card(&TestCaseError::fail(red).to_string()).is_some()
    };
    let near = C_MOVED_BACK.replace("c moved", "b moved");
    let gone = C_MOVED_BACK.replace(r#"Some("notes-page")"#, "None");
    assert!(overruled(&[C_MOVED_BACK]));
    for lost in [&[&near[..]][..], &[&gone], &[C_MOVED_BACK, &near]] {
        assert!(!overruled(lost), "{lost:?}");
    }
}

/// The known text is the one that 5 of 600 runs of the fixed case gave, so not
/// a PBT.
#[test]
fn a_known_undone_deletion_names_its_line_and_its_file() {
    let of = |line: &str, file: &str, copies: &str, replaced: bool, more: &str| {
        let wrong = [format!(
            "{line} came back: saved /tmp/.tmpX/{file}, its page {:?} a page at the save true, \
             now {:?}; the conflict copies {copies}; the notices [] and []; {SAVE_REPLACED}: {replaced}",
            Some("other-page"),
            Some(Some(true)),
        )];
        format!(
            "Case failed: 0 orders that nobody made: [] at rest: {wrong:?} reported: []\n\
             beside it, at rest: [] {wrong:?} classes: [{more}] at a.rs:1"
        )
    };
    assert!(only_a_came_back_in_other(&of(
        "a",
        "Other.org",
        "[]",
        false,
        ""
    )));
    for near in [
        of("d", "Other.org", "[]", false, ""),
        of("a", "Notes.org", "[]", false, ""),
        of("a", "Other.org", "[x]", false, ""),
        of("a", "Other.org", "[]", true, ""),
        of("a", "Other.org", "[]", false, "a move is lost"),
        of("a", "Other.org", "[]", false, "")
            .replace("\"] reported", "\", \"b came back\"] reported"),
    ] {
        assert!(!only_a_came_back_in_other(&near), "{near}");
    }
}

/// A fixed case of a known fault passes green, or red with that fault alone.
fn known_red(card: &str, assertion: &str, result: Result<(), TestCaseError>) {
    if let Err(e) = result {
        let e = e.to_string();
        assert!(
            names_only(&e, assertion),
            "a red other than the known red of {card}: {e}"
        );
        eprintln!("known red of {card}: {e}");
        note_known(card);
    }
}

/// The near miss of a deleted new parent: the user deletes the line a block
/// was moved below, the block stays, and a store without the move is red. An
/// overrule accounts for a lost move only when it explains the move.
#[test]
fn a_deleted_new_parent_overrules_no_move() {
    let line = |n: usize| EntityUri::block(&format!("l{n}"));
    proptest!(|(lines in 2usize..6, block: usize, parent: usize, now in prop::option::of(any::<usize>()), overrule: bool)| {
        let block = line(block % lines);
        let parent = line(parent % lines);
        prop_assume!(block != parent);
        let mut moved = HashMap::from([(
            block.clone(),
            Moved { from: page("Notes"), from_page: Some(page("Notes")), to: parent.clone(), user_put: None, change: 1, at: Instant::now() },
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
        let (back, elsewhere, by_overrule) =
            lost_moves(&moved, &blocks, &|b, m, _| (overrule && *b == block && m.to == parent).then(String::new));
        let unexplained = back.len() + elsewhere.len();
        prop_assert!(unexplained + by_overrule.len() > 0, "the check is green on {blocks:?}");
        prop_assert_eq!(by_overrule.is_empty(), !overrule, "{:?} with an overrule {}", by_overrule, overrule);
        prop_assert_eq!(unexplained == 0, overrule, "{:?} {:?} with an overrule {}", back, elsewhere, overrule);
    });
}

/// The known red of the fixed case takes only c undone below the page as the
/// one lost move: c below another block, c gone, or a second lost block stay
/// red.
#[test]
fn only_c_below_the_page_alone_is_the_2050_pin() {
    proptest!(|(parent in 0usize..5, second: bool)| {
        let [notes, b, d, e, c, x] =
            [page("Notes"), EntityUri::block("b"), EntityUri::block("d"), EntityUri::block("e"), EntityUri::block("c"), EntityUri::block("x")];
        let mut blocks = vec![Block::new_text(notes.clone(), EntityUri::no_parent(), "Notes")];
        blocks[0].set_page(true);
        for line in [&b, &d, &e] {
            blocks.push(Block::new_text(line.clone(), notes.clone(), line.id()));
        }
        if let Some(under) = [Some(&notes), Some(&b), Some(&d), Some(&e), None][parent] {
            blocks.push(Block::new_text(c.clone(), under.clone(), "c"));
        }
        let move_ = |at: &EntityUri| (at.clone(), Moved { from: b.clone(), from_page: Some(notes.clone()), to: d.clone(), user_put: None, change: 1, at: Instant::now() });
        let mut moved = HashMap::from([move_(&c)]);
        if second {
            blocks.push(Block::new_text(x.clone(), notes.clone(), "x"));
            moved.extend([move_(&x)]);
        }
        let (_, elsewhere, _) = lost_moves(&moved, &blocks, &|_, _, _| None);
        let red = TestCaseError::fail(put_elsewhere(&elsewhere)).to_string();
        let pinned = conflict_copy_red_card(&red) == Some("change-after-the-read");
        prop_assert_eq!(pinned, parent == 0 && !second, "{}", red);
    });
}

/// A deleted line needs no condition only when another file owns it: Holon
/// moved it out of the saved file, or it is a page. A line of the saved file
/// and a line below another page without a Holon move from the saved file stay
/// near misses.
#[test]
fn only_a_line_another_file_owns_needs_no_condition() {
    let x = EntityUri::block("x");
    proptest!(|(placement in 0usize..3, from in prop::option::of(any::<bool>()), touched: bool)| {
        let (notes, other) = (page("Notes"), page("Other"));
        let mut blocks: Vec<Block> = [&notes, &other]
            .into_iter()
            .map(|p| {
                let mut b = Block::new_text(p.clone(), EntityUri::no_parent(), p.id());
                b.set_page(true);
                b
            })
            .collect();
        let mut line = Block::new_text(x.clone(), if placement == 0 { notes.clone() } else { other.clone() }, "x");
        line.set_page(placement == 2);
        blocks.push(line);
        let moved: HashMap<EntityUri, Moved> = from
            .map(|notes_page| {
                let from_page = if notes_page { notes.clone() } else { other.clone() };
                (x.clone(), Moved { from: from_page.clone(), from_page: Some(from_page), to: other.clone(), user_put: None, change: 1, at: Instant::now() })
            })
            .into_iter()
            .collect();
        let touched = if touched { HashMap::from([(x.clone(), 1)]) } else { HashMap::new() };
        let text = "#+ID: notes-page\n* x\n:PROPERTIES:\n:ID: x\n:END:\n";
        let elsewhere = unsaved_change(text, &blocks, &touched, &moved, &x, &HashMap::new(), false) == Unsaved::Elsewhere;
        let owned = placement == 2 || (placement == 1 && from == Some(true));
        prop_assert_eq!(elsewhere, owned, "placement {} move from Notes {:?}", placement, from);
    });
}

/// The deletion of a reported copy stays one, unless no other file states the
/// line at the save and the user's own cut, not overruled, took it out of each
/// other file that held it. The fixed inputs are the near misses of that rule,
/// one where no other file held the line, and the hit.
#[test]
fn a_reported_copy_is_freed_only_at_the_last_place_the_user_cut() {
    use By::HolonRead as Read;
    use By::HolonWrite as Write;
    use By::User;
    type Others = Vec<FileHistory>;
    let never = (vec![(Read, false), (Read, false)], None);
    let fixed: [(&str, Others); 6] = [
        (
            "another file states the line at the save",
            vec![(
                vec![(Read, true), (User, false), (User, true), (Read, true)],
                Some(false),
            )],
        ),
        (
            "Holon's write took the line out of the other file",
            vec![(
                vec![
                    (Read, true),
                    (User, false),
                    (Write, true),
                    (Write, false),
                    (Read, false),
                ],
                Some(false),
            )],
        ),
        (
            "Holon wrote the line back into the other file before the save",
            vec![(
                vec![(Read, true), (User, false), (Write, true), (Read, true)],
                Some(false),
            )],
        ),
        (
            "the user's cut was overruled",
            vec![(vec![(Read, true), (User, false), (Read, false)], Some(true))],
        ),
        ("no other file held the line", vec![never.clone()]),
        (
            "the hit",
            vec![
                (
                    vec![(Read, true), (User, false), (Read, false)],
                    Some(false),
                ),
                never,
            ],
        ),
    ];
    // A forward scan of each file: who took the line out last, and whether it
    // is there at the end.
    let expected = |others: &Others| {
        let mut any_held = false;
        let all = others.iter().all(|(h, overruled)| {
            let (mut there, mut remover) = (false, None);
            for (by, has) in h {
                any_held |= *has;
                if there && !has {
                    remover = Some(*by);
                }
                there = *has;
            }
            !there && remover.is_none_or(|by| by == User && *overruled == Some(false))
        });
        any_held && all
    };
    let check = |label: &str, others: &Others| -> Result<(), TestCaseError> {
        prop_assert_eq!(
            took_its_last_place(others),
            expected(others),
            "{}: {:?}",
            label,
            others
        );
        Ok(())
    };
    assert_eq!(
        fixed.iter().map(|(_, o)| expected(o)).collect::<Vec<_>>(),
        [false, false, false, false, false, true],
        "the oracle on the fixed inputs"
    );
    let failed: Vec<String> = fixed
        .iter()
        .filter_map(|(label, others)| check(label, others).err().map(|e| e.to_string()))
        .collect();
    assert!(failed.is_empty(), "fixed inputs failed: {failed:#?}");
    let by = prop_oneof![Just(Read), Just(Write), Just(By::HolonReplace), Just(User)];
    let history = proptest::collection::vec((by, any::<bool>()), 1..6);
    let file = (history, proptest::option::of(any::<bool>()));
    proptest!(|(others in proptest::collection::vec(file, 1..4))| {
        check("random", &others)?;
    });
}

/// A Holon change of a block below the deleted line counts as not in the file,
/// unless Holon had not changed the block since rest, or a written user save of
/// this file, of no copy and not overruled, took the block out from a read that
/// showed Holon's latest change of it. The fixed inputs are the near misses and
/// the hits of both exceptions; a deletion and the cut of a user move go
/// through the same [`taken_out`].
#[test]
fn only_a_seen_takeout_by_the_user_frees_the_line_below() {
    // (in another file, of a copy, overruled, the read showed Holon's change,
    // written)
    type Takeout = (bool, bool, bool, bool, bool);
    // (the takeout of new25, Holon changes new25 after it, new26 below new20
    // has a Holon change the file does not show, Holon changed new25 since rest
    // before the takeout)
    type Draw = (Option<Takeout>, bool, bool, bool);
    let seen: Takeout = (false, false, false, true, true);
    let fixed: [(&str, Draw); 16] = [
        (
            "1 Holon changes new25 again after the save",
            (Some(seen), true, false, true),
        ),
        (
            "2 the deletion of new25 from a read without Holon's change",
            (Some((false, false, false, false, true)), false, false, true),
        ),
        (
            "3 another block below new20 with an unshown Holon change",
            (Some(seen), false, true, true),
        ),
        (
            "4 the deletion of a copy",
            (Some((false, true, false, true, true)), false, false, true),
        ),
        (
            "4 the deletion in another file",
            (Some((true, false, false, true, true)), false, false, true),
        ),
        (
            "5 the save overruled into a conflict copy",
            (Some((false, false, true, true, true)), false, false, true),
        ),
        (
            "6 the user move cut from a read without Holon's change",
            (Some((false, false, false, false, true)), false, false, true),
        ),
        (
            "7 Holon's own write took new25 out",
            (None, false, false, true),
        ),
        (
            "8 the save was not written",
            (Some((false, false, false, true, false)), false, false, true),
        ),
        (
            "the hit: a deletion of new25 from a read with Holon's change",
            (Some(seen), false, false, true),
        ),
        (
            "the hit: a user move cut of new25 from a read with Holon's change",
            (Some(seen), false, false, true),
        ),
        (
            "unchanged since rest: Holon changes new25 after the cut",
            (Some(seen), true, false, false),
        ),
        (
            "unchanged since rest: Holon's own write took new25 out",
            (None, false, false, false),
        ),
        (
            "unchanged since rest: another block below new20",
            (Some(seen), false, true, false),
        ),
        (
            "unchanged since rest: the save was not written",
            (
                Some((false, false, false, true, false)),
                false,
                false,
                false,
            ),
        ),
        (
            "the hit: a cut of new25 that Holon did not change since rest",
            (Some(seen), false, false, false),
        ),
    ];
    let notes_path = PathBuf::from("/vault/Notes.org");
    let other_path = PathBuf::from("/vault/Other.org");
    let notes = page("Notes");
    let [new20, new25, new26] = ["new20", "new25", "new26"].map(EntityUri::block);
    let mut blocks = vec![Block::new_text(
        notes.clone(),
        EntityUri::no_parent(),
        "Notes",
    )];
    blocks[0].set_page(true);
    blocks.push(Block::new_text(new20.clone(), notes.clone(), "new20"));
    blocks.push(Block::new_text(new25.clone(), new20.clone(), "new25"));
    blocks.push(Block::new_text(new26.clone(), new20.clone(), "new26"));
    let heading = |stars: usize, id: &str| {
        format!(
            "{} {id}\n:PROPERTIES:\n:ID: {id}\n:END:\n",
            "*".repeat(stars)
        )
    };
    let file = |lines: &[(usize, &str)]| {
        let body: String = lines
            .iter()
            .map(|(stars, id)| heading(*stars, id))
            .collect();
        format!("#+ID: {}\n{body}", notes.id())
    };
    let check =
        |label: &str, (takeout, after, another, changed): Draw| -> Result<(), TestCaseError> {
            let mut touched = HashMap::from([(new20.clone(), 5)]);
            if changed {
                touched.insert(new25.clone(), 5);
            }
            let mut all = HashMap::new();
            if let Some((other, copy, overruled, read_shows, written)) = takeout {
                let read = match read_shows {
                    true => file(&[(1, "new20"), (2, "new25"), (2, "new26")]),
                    false => file(&[(1, "new20"), (2, "new26"), (1, "new25")]),
                };
                let unsaved = unsaved_change(
                    &read,
                    &blocks,
                    &touched,
                    &HashMap::new(),
                    &new25,
                    &HashMap::new(),
                    false,
                );
                if taken_out(written, copy, overruled, unsaved) {
                    let path = if other { &other_path } else { &notes_path };
                    all.insert((path.clone(), new25.clone()), touched.get(&new25).copied());
                }
            }
            if after {
                touched.insert(new25.clone(), 6);
            }
            let deleted_from = if another {
                touched.extend([(new20.clone(), 7), (new26.clone(), 7)]);
                file(&[(1, "new20")])
            } else {
                file(&[(1, "new20"), (2, "new26")])
            };
            let got = unsaved_change(
                &deleted_from,
                &blocks,
                &touched,
                &HashMap::new(),
                &new20,
                &taken_out_of(&all, &notes_path),
                false,
            );
            let freed = takeout.is_some_and(|(other, copy, overruled, read_shows, written)| {
                // Another place in the file is no change of Holon when it made
                // none.
                !other && !copy && !overruled && (read_shows || !changed) && written
            }) && !after
                && !another;
            let expected = if freed {
                Unsaved::No
            } else {
                Unsaved::BelowTheLine
            };
            prop_assert_eq!(
                got,
                expected,
                "{}: {:?}",
                label,
                (takeout, after, another, changed)
            );
            Ok(())
        };
    let failed: Vec<String> = fixed
        .into_iter()
        .filter_map(|(label, draw)| check(label, draw).err().map(|e| e.to_string()))
        .collect();
    assert!(failed.is_empty(), "fixed inputs failed: {failed:#?}");
    let takeout = (
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
    );
    proptest!(|(takeout in prop::option::of(takeout), after: bool, another: bool, changed: bool)| {
        check("random", (takeout, after, another, changed))?;
    });
}

/// A user move whose line the store lost is not lost only when a conflict
/// copy of the file the user pasted into holds the line as pasted, a notice
/// names that copy and that file, and Holon changed the block of the notice.
/// The fixed inputs are the near misses of each
/// condition and the hit.
#[test]
fn only_a_paste_in_a_noticed_copy_after_a_holon_change_is_kept() {
    // (the copy: 0 holds the line as pasted, 1 without it, 2 with another
    // text; the notice: 0 names the copy and the file, 1 none, 2 names a copy
    // of another file, 3 names the copy and another file; Holon changed the
    // block of the notice)
    type Draw = (usize, usize, bool);
    let fixed: [(&str, Draw); 7] = [
        ("1 the copy without the line", (1, 0, true)),
        ("1 the copy with another text", (2, 0, true)),
        ("2 no notice", (0, 1, true)),
        ("2 a notice that names a copy of another file", (0, 2, true)),
        (
            "2 a notice that names the copy and another file",
            (0, 3, true),
        ),
        ("3 no change by Holon", (0, 0, false)),
        ("the hit", (0, 0, true)),
    ];
    let dir = tempfile::tempdir().unwrap();
    let to = canonical(&dir.path().join("c.org"));
    let other = canonical(&dir.path().join("Other.org"));
    let copy = holon_core::conflict_copy::path_for(&to, 1_766_000_000_000, 0);
    let other_copy = holon_core::conflict_copy::path_for(&other, 1_766_000_000_000, 0);
    let (a, c) = (EntityUri::block("a"), EntityUri::block("c"));
    let heading = |title: &str| format!("* {title}\n:PROPERTIES:\n:ID: a\n:END:\n");
    let pasted = heading("a");
    let page = "#+ID: c\n";
    let check = |label: &str, (held, notice, changed): Draw| -> Result<(), TestCaseError> {
        let in_copy = match held {
            0 => format!("{page}{pasted}"),
            1 => page.to_string(),
            _ => format!("{page}{}", heading("a, changed")),
        };
        std::fs::write(&copy, &in_copy).unwrap();
        std::fs::write(&other_copy, format!("{page}{pasted}")).unwrap();
        let overrule = |file: &Path, copy: &Path| Overrule {
            id: c.clone(),
            file: file.to_path_buf(),
            copy: copy.to_path_buf(),
            text: String::new(),
            as_line: false,
            change: None,
        };
        let overrules = match notice {
            0 => vec![overrule(&to, &copy)],
            1 => vec![],
            2 => vec![overrule(&to, &other_copy)],
            _ => vec![overrule(&other, &copy)],
        };
        let touched = if changed {
            HashMap::from([(c.clone(), 3)])
        } else {
            HashMap::new()
        };
        let read = |path: &Path| std::fs::read_to_string(path).ok();
        let kept = kept_in_a_copy(&a, &to, &pasted, &overrules, read, &touched);
        prop_assert_eq!(
            kept,
            held == 0 && notice == 0 && changed,
            "{}: {:?}",
            label,
            (held, notice, changed)
        );
        Ok(())
    };
    let failed: Vec<String> = fixed
        .into_iter()
        .filter_map(|(label, draw)| check(label, draw).err().map(|e| e.to_string()))
        .collect();
    assert!(failed.is_empty(), "fixed inputs failed: {failed:#?}");
    proptest!(|(held in 0usize..3, notice in 0usize..4, changed: bool)| {
        check("random", (held, notice, changed))?;
    });
}

/// An order that a conflict copy states needs no store order only when a text
/// of the file it copies stated it. Another file's text,
/// no text, and a file that is no copy are near misses.
#[test]
fn an_order_of_a_copy_stood_in_the_file_it_copies() {
    // (where the order stood: 0 the file the copy copies, 1 another file, 2
    // nowhere; the written file is a conflict copy)
    type Draw = (usize, bool);
    let fixed: [(&str, Draw); 4] = [
        ("an order in a copy that stood in another file", (1, true)),
        ("an order in a copy that stood nowhere", (2, true)),
        ("an order in a file that is no copy", (0, false)),
        ("the hit", (0, true)),
    ];
    let c = PathBuf::from("/vault/c.org");
    let notes = PathBuf::from("/vault/Notes.org");
    let copy = holon_core::conflict_copy::path_for(&c, 1_766_000_000_000, 0);
    let group: Group = (EntityUri::block("c"), vec![EntityUri::block("a")]);
    let text = |lines: &str| FileText {
        by: By::User,
        text: format!("#+ID: c\n{lines}"),
        change: 0,
        started: Instant::now(),
        ended: Instant::now(),
        stayed: true,
    };
    let with_a = "* a\n:PROPERTIES:\n:ID: a\n:END:\n";
    let check = |label: &str, (stood, is_copy): Draw| -> Result<(), TestCaseError> {
        let mut texts: HashMap<PathBuf, Vec<FileText>> = HashMap::new();
        texts.insert(c.clone(), vec![text(if stood == 0 { with_a } else { "" })]);
        texts.insert(
            notes.clone(),
            vec![text(if stood == 1 { with_a } else { "" })],
        );
        let written = if is_copy {
            copy.clone()
        } else {
            PathBuf::from("/vault/c2.org")
        };
        let ok = stood_in_the_file_it_copies(&written, &group, &texts);
        prop_assert_eq!(
            ok,
            stood == 0 && is_copy,
            "{}: {:?}",
            label,
            (stood, is_copy)
        );
        Ok(())
    };
    let failed: Vec<String> = fixed
        .into_iter()
        .filter_map(|(label, draw)| check(label, draw).err().map(|e| e.to_string()))
        .collect();
    assert!(failed.is_empty(), "fixed inputs failed: {failed:#?}");
    proptest!(|(stood in 0usize..3, is_copy: bool)| {
        check("random", (stood, is_copy))?;
    });
}

/// A block of another page's file is a kept copy only in a file the user saved
/// last: a copy that Holon's later write removed, a file Holon wrote since the
/// save, a file the user never saved, and the owner's own file are near misses.
/// A reported copy counts only with an unreported copy under it in the file.
#[test]
fn a_kept_copy_is_a_block_of_another_file_the_user_saved_last() {
    let dir = tempfile::tempdir().unwrap();
    let (notes, other) = (dir.path().join("Notes.org"), dir.path().join("Other.org"));
    let (x, y) = (EntityUri::block("x"), EntityUri::block("y"));
    let files = HashMap::from([
        (page("Notes"), notes.clone()),
        (page("Other"), other.clone()),
    ]);
    // All 48 inputs: no draw adds one.
    for n in 0..48 {
        let (owned_by_other, in_text, x_reported, y_under) =
            (n & 1 != 0, n & 2 != 0, n & 4 != 0, n & 8 != 0);
        let writes = [None, Some(0), Some(1)][n / 16];
        let mut blocks: Vec<Block> = [page("Notes"), page("Other")]
            .into_iter()
            .map(|p| {
                let mut b = Block::new_text(p.clone(), EntityUri::no_parent(), p.id());
                b.set_page(true);
                b
            })
            .collect();
        let x_page = if owned_by_other {
            page("Other")
        } else {
            page("Notes")
        };
        blocks.push(Block::new_text(x.clone(), x_page, "x"));
        blocks.push(Block::new_text(y.clone(), page("Other"), "y"));
        let y_line = if y_under {
            "** y\n:PROPERTIES:\n:ID: y\n:END:\n"
        } else {
            ""
        };
        let lines = if in_text {
            format!("* x\n:PROPERTIES:\n:ID: x\n:END:\n{y_line}")
        } else {
            String::new()
        };
        let texts = HashMap::from([
            (notes.clone(), format!("#+ID: notes-page\n{lines}")),
            (other.clone(), "#+ID: other-page\n".to_string()),
        ]);
        let since_save: HashMap<PathBuf, u64> =
            writes.map(|w| (canonical(&notes), w)).into_iter().collect();
        let reported: HashSet<(String, PathBuf)> = x_reported
            .then(|| (x.to_string(), notes.clone()))
            .into_iter()
            .collect();
        let kept = kept_copies(&files, &texts, &blocks, &since_save, &reported);
        let saved_last = in_text && writes == Some(0);
        let y_kept = saved_last && y_under;
        let x_kept = saved_last && owned_by_other && (!x_reported || y_kept);
        let want: HashSet<(PathBuf, EntityUri)> = [(x_kept, &x), (y_kept, &y)]
            .into_iter()
            .filter(|(kept, _)| *kept)
            .map(|(_, id)| (canonical(&notes), id.clone()))
            .collect();
        assert_eq!(
            kept, want,
            "owned by Other {owned_by_other}, in Notes' text {in_text}, reported {x_reported}, \
             an unreported copy under it {y_under}, Holon's writes since the save {writes:?}"
        );
    }
}

/// An overrule explains a lost move only when it names the moved block and its
/// conflict copy does not hold the block below its Holon parent.
#[test]
fn an_overrule_explains_a_move_its_copy_does_not_hold() {
    let dir = tempfile::tempdir().unwrap();
    let (c, b, d) = (
        EntityUri::block("c"),
        EntityUri::block("b"),
        EntityUri::block("d"),
    );
    // All 8 inputs: no draw adds one.
    for (named, under_d, other_named) in (0..8).map(|n| (n & 1 != 0, n & 2 != 0, n & 4 != 0)) {
        let (parent, c_line) = if under_d {
            ("d", "** c")
        } else {
            ("notes-page", "* c")
        };
        let copy = dir.path().join("Notes.conflict-20261221T152406Z-000.org");
        let text = format!("#+ID: notes-page\n* b\n:ID: b\n* d\n:ID: d\n{c_line}\n:ID: c\n");
        std::fs::write(&copy, text).unwrap();
        let conditions = Conditions::default();
        let records = named
            .then(|| c.clone())
            .into_iter()
            .chain(other_named.then(|| b.clone()));
        for id in records {
            let moved = Some(holon_conditions::HolonChange::Moved);
            conditions.overruled(&id, &copy, "", &copy, moved);
        }
        assert_eq!(
            overruled_before_the_move(&conditions, &c, &d),
            named && !under_d,
            "an overrule of c {named}, of b {other_named}, the copy holds c below {parent}"
        );
    }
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
            unsaved: Unsaved::No,
            below: HashSet::new(),
            page: None,
            stale: None,
            left: String::new(),
            saved_at: Instant::now(),
            unseen_below: HashSet::new(),
            replaced_below: HashSet::new(),
            read: None,
            since: 0,
            touched: false,
            stale_save: None,
            copies: HashSet::new(),
            held_elsewhere: false,
            home: None,
        };
        let deleted = [deletion];
        let named = came_back(&deleted, &[], |_| true, |_| false, &HashMap::new());
        let counts = owner || !here;
        prop_assert_eq!(
            named.len() == 1,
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
    if let Err(e) = on_a_fresh_rig(&a_move_into_a_line_the_user_deletes()) {
        let e = e.to_string();
        assert!(
            only_a_came_back_in_other(&e),
            "a red other than deleted-line-came-back: {e}"
        );
        eprintln!("known red of deleted-line-came-back: {e}");
        note_known("deleted-line-came-back");
    }
}

/// The user's save of a leaf line `line` landed right after Holon's write of
/// its file, from a read before Holon's move of a below e.
fn a_save_inside_holon_write(line: usize) -> Vec<Step> {
    let disk = |line| Step::Disk { line, waits: false };
    vec![
        disk(7),
        Step::Race {
            order: RaceOrder::SaveInsideHolonWrite,
            edit: Edit::Move {
                block: 0,
                to: 3,
                at: 0,
            },
            line,
        },
        disk(2),
    ]
}

/// The user deletes e from a read before Holon moved a below e, and the save
/// lands right after Holon's write of Other: e and a stay in the store and a
/// file, or a conflict copy and a notice name them.
#[test]
fn a_save_inside_holon_write_keeps_holon_change() {
    on_a_fresh_rig(&a_save_inside_holon_write(3)).unwrap();
}

/// The case of `edit` and a save, from a read before it, that deletes f and
/// lands inside Holon's write of Other: at rest, with the text of Other.
fn a_save_inside_holon_write_deletes_f(edit: Edit, judge: impl Fn(&Vault, &Deletion, &str)) {
    on_a_fresh_rig(&[Step::Race {
        order: RaceOrder::SaveInsideHolonWrite,
        edit: edit.clone(),
        line: 5,
    }])
    .unwrap();
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        let (line, other) = vault.arm_save_inside_write(5).expect("a leaf line");
        assert_eq!(line, EntityUri::block("f"));
        assert_eq!(vault.store.edit(&edit), 1);
        vault.store.deliver();
        let deletion = vault.saved_inside_write().await;
        let text = std::fs::read_to_string(other).unwrap();
        judge(&vault, &deletion.expect("the save landed"), &text);
    });
}

/// f has no Holon change: Holon adds a line at the top of Other. f leaves the
/// store and the file, and the new line is in both. A fixed-case test, not a
/// PBT: the random runner draws the race, this is its near miss.
#[test]
fn a_save_inside_holon_write_of_an_untouched_line_deletes_it() {
    let add = Edit::Add { parent: 7, at: 0 };
    a_save_inside_holon_write_deletes_f(add, |vault, deletion, text| {
        assert_eq!(vault.unsaved_at_rest(deletion), Unsaved::No);
        let f = EntityUri::block("f");
        assert!(vault.store.world.block(&f).is_none(), "f is in the store");
        assert!(!vault.held_in_files().contains(&f), "f is in a file");
        let new = vault.store.adds.lock().unwrap()[0].clone();
        assert_eq!(
            children_of(&vault.store.blocks(), &page("Other")),
            [new.clone(), EntityUri::block("e")]
        );
        assert_eq!(
            groups_in(text)[0],
            (page("Other"), vec![new, EntityUri::block("e")])
        );
    });
}

/// Holon swaps e and f, so each may be the one that moved: f stays in the
/// store and the file. A fixed-case test, not a PBT: the ruled result of one
/// swap.
#[test]
fn a_save_inside_holon_write_of_a_swapped_line_keeps_it() {
    let e_to_the_end = Edit::Move {
        block: 4,
        to: 6,
        at: 1,
    };
    a_save_inside_holon_write_deletes_f(e_to_the_end, |vault, deletion, text| {
        assert_eq!(vault.unsaved_at_rest(deletion), Unsaved::MayBeOfTheLine);
        let lines = vec![EntityUri::block("f"), EntityUri::block("e")];
        assert_eq!(children_of(&vault.store.blocks(), &page("Other")), lines);
        assert_eq!(groups_in(text)[0], (page("Other"), lines));
    });
}

/// Holon moved the line `block` to the top of Other before the user's read,
/// and the save that deletes it lands inside a later write: the read shows
/// Holon's change, so the line leaves the store and the file.
fn a_save_inside_holon_write_deletes_a_line_read_as_moved(block: usize, line: &str) {
    let line = EntityUri::block(line);
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        let to_the_top = Edit::Move {
            block,
            to: 6,
            at: 0,
        };
        assert_eq!(vault.store.edit(&to_the_top), 1);
        vault.store.deliver();
        vault.settle().await;
        let other = page("Other");
        let mut lines = children_of(&vault.store.blocks(), &other);
        assert_eq!(lines.remove(0), line);
        let (armed, path) = vault.arm_save_inside_write(block).expect("a leaf line");
        assert_eq!(armed, line);
        assert_eq!(vault.store.edit(&Edit::Add { parent: 7, at: 0 }), 1);
        vault.store.deliver();
        let deletion = vault.saved_inside_write().await.expect("the save landed");
        assert_eq!(vault.unsaved_at_rest(&deletion), Unsaved::No);
        lines.insert(0, vault.store.adds.lock().unwrap()[0].clone());
        assert_eq!(children_of(&vault.store.blocks(), &other), lines);
        let text = std::fs::read_to_string(path).unwrap();
        assert_eq!(groups_in(&text)[0], (other, lines));
    });
}

/// f moves inside Other. A fixed-case test, not a PBT: the random runner draws
/// the race, and in this case the store at rest lacks a line Holon moved.
#[test]
fn a_save_inside_holon_write_deletes_a_line_read_as_moved_in_its_file() {
    a_save_inside_holon_write_deletes_a_line_read_as_moved(5, "f");
}

/// d comes from Notes. A fixed-case test, not a PBT, as the case beside it.
#[test]
fn a_save_inside_holon_write_deletes_a_line_read_as_moved_from_another_file() {
    a_save_inside_holon_write_deletes_a_line_read_as_moved(3, "d");
}

/// Holon moves a behind c and then b behind a: the lines a b c d of Notes are
/// c a b d, so only c moved. The user deletes the leaf line `line` from a read
/// before these moves, and saves before or after them. At rest Notes holds one
/// of the `orders`, in the store and in its file.
fn a_deletion_among_moved_siblings(line: usize, saved_after_the_moves: bool, orders: &[&str]) {
    let moves = [0, 1].map(|block| Edit::Move {
        block,
        to: 5,
        at: 2,
    });
    let disk = Step::Disk { line, waits: false };
    let unfed = Step::HolonUnfed(moves.to_vec());
    let feed = Step::Holon {
        before: 0,
        edits: Vec::new(),
        split: false,
        fault: None,
    };
    let steps = if saved_after_the_moves {
        [unfed, disk, feed]
    } else {
        [disk, unfed, feed]
    };
    let judged = on_a_fresh_rig(&steps);
    let (store, file) = on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        let edit = || {
            moves
                .iter()
                .for_each(|m| assert_eq!(vault.store.edit(m), 1))
        };
        if saved_after_the_moves {
            edit();
        }
        vault.delete_on_disk(line, None).await.expect("a leaf line");
        if !saved_after_the_moves {
            edit();
        }
        vault.store.deliver();
        vault.settle().await;
        let text = std::fs::read_to_string(&vault.files()[&page("Notes")]).unwrap();
        let store = children_of(&vault.store.blocks(), &page("Notes"));
        (store, groups_in(&text).swap_remove(0).1)
    });
    let names = |lines: &[EntityUri]| lines.iter().map(|l| l.id()).collect::<String>();
    assert!(
        orders.contains(&names(&store).as_str()),
        "Notes holds {store:?}"
    );
    assert_eq!(store, file);
    judged.unwrap();
}

/// A deletion of `line` from `path`, saved as `left`, for the judge tables.
fn a_plain_deletion(line: &str, path: PathBuf, left: &str) -> Deletion {
    Deletion {
        line: EntityUri::block(line),
        path,
        copy: false,
        after: 0,
        unsaved: Unsaved::No,
        below: HashSet::new(),
        page: None,
        stale: None,
        left: left.to_string(),
        saved_at: Instant::now(),
        unseen_below: HashSet::new(),
        replaced_below: HashSet::new(),
        read: None,
        since: 0,
        touched: false,
        stale_save: None,
        copies: HashSet::new(),
        held_elsewhere: false,
        home: None,
    }
}

/// The near misses of the two overrule rules, each one condition away from the
/// ruled row. An example table: no random draw adds a row.
#[test]
fn an_overrule_excuses_only_the_deletion_that_demands_it() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str| canonical(&dir.path().join(name));
    let e = EntityUri::block("e");
    let overrule = |id: &str, name: &str, text: &str, as_line| Overrule {
        id: EntityUri::block(id),
        file: file(name),
        copy: file("e.conflict-20261221T152406Z-000.org"),
        text: text.to_string(),
        as_line,
        change: as_line.then_some(holon_conditions::HolonChange::Moved),
    };
    let of_page = Deletion {
        page: Some(e.clone()),
        ..a_plain_deletion("f", file("e.org"), "saved")
    };
    let no_page = Deletion {
        page: None,
        ..of_page.clone()
    };
    for (case, d, o, want) in [
        (
            "the ruled order",
            &of_page,
            overrule("e", "e.org", "saved", true),
            true,
        ),
        (
            "no page at the save",
            &no_page,
            overrule("e", "e.org", "saved", true),
            false,
        ),
        (
            "a page at the read",
            &of_page,
            overrule("e", "e.org", "saved", false),
            false,
        ),
        (
            "another block",
            &of_page,
            overrule("b", "e.org", "saved", true),
            false,
        ),
        (
            "another file",
            &of_page,
            overrule("e", "Other.org", "saved", true),
            false,
        ),
        (
            "another save",
            &of_page,
            overrule("e", "e.org", "other", true),
            false,
        ),
    ] {
        let got = overruled_at_the_read(d, &[o]);
        assert_eq!(got, want.then(|| e.clone()), "{case}");
    }

    let put_back = a_plain_deletion("e", file("Other.org"), "");
    let overruled = |name: &str, block: &str| Deletion {
        stale: Some(EntityUri::block(block)),
        ..a_plain_deletion("f", file(name), "saved")
    };
    for (case, at, other, want) in [
        (
            "another file, demanded",
            "e.org",
            Some(("e.org", "e")),
            false,
        ),
        (
            "the same file, demanded",
            "Other.org",
            Some(("Other.org", "e")),
            true,
        ),
        ("another file, no overruled deletion", "e.org", None, true),
        (
            "another file, demanded for another file",
            "e.org",
            Some(("Notes.org", "e")),
            true,
        ),
        (
            "another file, demanded for another block",
            "e.org",
            Some(("e.org", "b")),
            true,
        ),
    ] {
        let mut deleted = vec![put_back.clone()];
        deleted.extend(other.map(|(name, block)| overruled(name, block)));
        let below = HashSet::from([e.clone()]);
        let notices = [overrule("e", at, "saved", true)];
        for (elsewhere, what) in [
            (false, "a conflict copy for the put-back of e: "),
            (true, "a conflict copy for e that another file owns now: "),
        ] {
            let red = notices_against(&put_back, &below, &notices, &deleted, elsewhere);
            assert_eq!(red.is_some(), want, "{case}, {what}");
            assert!(red.is_none_or(|red| red.starts_with(what)), "{case}");
        }
    }

    let copy = file("e.conflict-20261221T152406Z-000.org");
    std::fs::write(&copy, "saved").unwrap();
    for (case, o, want) in [
        ("its notice", overrule("e", "e.org", "saved", true), true),
        (
            "of another file",
            overrule("e", "Other.org", "saved", true),
            false,
        ),
        (
            "of another block",
            overrule("b", "e.org", "saved", true),
            false,
        ),
        (
            "of another text",
            overrule("e", "e.org", "other", true),
            false,
        ),
    ] {
        let d = overruled("e.org", "e");
        assert_eq!(holds_the_save(&o, &d, &e), want, "{case}");
    }
    std::fs::write(&copy, "other").unwrap();
    let o = overrule("e", "e.org", "saved", true);
    assert!(
        !holds_the_save(&o, &overruled("e.org", "e"), &e),
        "a copy of another text"
    );
}

/// The user saves the file of the page e without f, and Holon makes e a line
/// before it reads the save. With `lost`, the conflict copy or the notice is
/// gone at rest. With `change_f`, Holon changes the text of f after it made e
/// a line. What the judge says and whether the store, a file or a conflict
/// copy holds [`F_CHANGED`] at rest, or `None` when Holon read first.
fn a_page_made_a_line_after_the_save(
    lost: Option<&str>,
    change_f: bool,
) -> Option<(usize, Vec<String>, bool)> {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        let e = EntityUri::block("e");
        let f_below_e = Edit::Move {
            block: 5,
            to: 4,
            at: 0,
        };
        let toggle = Edit::TogglePage { block: 4 };
        let is_page = || vault.store.world.block(&e).unwrap().is_page();
        assert_eq!(vault.store.edit(&f_below_e), 1);
        assert_eq!(vault.store.edit(&toggle), 1);
        assert!(is_page());
        vault.store.deliver();
        vault.settle().await;
        let file = vault.files()[&e].clone();
        let mut d = vault.delete_on_disk(0, Some(&file)).await.expect("a leaf");
        assert_eq!((d.line.id(), d.page.as_ref()), ("f", Some(&e)));
        assert_eq!(vault.store.edit(&toggle), 1);
        assert!(!is_page());
        if change_f {
            holon_changes(&vault, &EntityUri::block("f"), F_CHANGED);
            if overruled_at_the_read(&d, &vault.conditions.overrules.lock().unwrap()).is_some() {
                eprintln!("the order save, e a line, f changed, refusing read: false");
                return None;
            }
        }
        vault.store.deliver();
        vault.settle().await;
        let overrules = vault.conditions.overrules.lock().unwrap().clone();
        d.stale = overruled_at_the_read(&d, &overrules);
        if change_f {
            eprintln!(
                "the order save, e a line, f changed, refusing read: {}",
                d.stale.is_some()
            );
        }
        d.stale.as_ref()?;
        match lost {
            Some("copy") => std::fs::remove_file(&overrules[0].copy).unwrap(),
            Some("notice") => vault.conditions.overrules.lock().unwrap().clear(),
            _ => {}
        }
        let touched = vault.store.touched.lock().unwrap().clone();
        let blocks = vault.store.blocks();
        let held = |line: &EntityUri| vault.store.world.block(line).is_some();
        let deleted = [d];
        let back = came_back(&deleted, &blocks, held, |d| vault.adopted(d), &touched).len();
        let mut wrong = put_back_wrong(&vault, &deleted, &touched, &vault.kept_copies()).wrong;
        let gone = vault.store.gone.lock().unwrap().clone();
        wrong.extend(changed_after_a_refused_save_lost(
            &vault, &deleted, &touched, &gone,
        ));
        let f = EntityUri::block("f");
        let in_store = vault
            .store
            .world
            .block(&f)
            .is_some_and(|b| b.content == F_CHANGED);
        let (files, copies) = files_in(vault.root.path());
        let in_a_file = files
            .values()
            .chain(&copies)
            .any(|path| std::fs::read_to_string(path).unwrap().contains(F_CHANGED));
        stop(&vault).await;
        Some((back, wrong, in_store || in_a_file))
    })
}

/// The page e has the lines f and g. The user saves its file without f, and
/// Holon makes e a line, changes f to [`F_CHANGED`] when `f_changed`, refuses
/// the save at the read, and makes e a page again. False when Holon read the
/// save before e was a line.
fn a_page_again_after_its_save_was_refused(f_changed: bool, then: AfterRefusal) -> bool {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        let (e, f) = (EntityUri::block("e"), EntityUri::block("f"));
        let toggle = Edit::TogglePage { block: 4 };
        let blocks = vault.store.blocks();
        let parent = nth_for(&blocks, &e, |n| nth_fitting(&blocks, n, &|_| true));
        assert_eq!(vault.store.edit(&Edit::Add { parent, at: 0 }), 1);
        let g = vault.store.adds.lock().unwrap()[0].clone();
        vault.store.move_as_holon(&f, &e);
        assert_eq!(vault.store.edit(&toggle), 1);
        assert!(vault.store.world.block(&e).unwrap().is_page());
        vault.store.deliver();
        vault.settle().await;
        let file = vault.files()[&e].clone();
        let mut d = vault.delete_on_disk(0, Some(&file)).await.expect("a leaf");
        assert_eq!((d.line.id(), d.page.as_ref()), ("f", Some(&e)));
        assert_eq!(vault.store.edit(&toggle), 1);
        if f_changed {
            holon_changes(&vault, &f, F_CHANGED);
        }
        vault.store.deliver();
        vault.settle().await;
        d.stale = overruled_at_the_read(&d, &vault.conditions.overrules.lock().unwrap());
        if d.stale.is_none() {
            stop(&vault).await;
            return false;
        }
        assert_eq!(vault.store.edit(&toggle), 1);
        vault.store.deliver();
        vault.settle().await;
        vault.rest_after_scans().await;
        f_agrees_over_a_restart(vault, &errors, d, f_changed, &g, then).await;
        true
    })
}

/// What happens between the rest of the page e and the restart.
#[derive(Debug, Clone, Copy, PartialEq)]
enum AfterRefusal {
    Restart,
    /// Holon changes the text of g to [`G_CHANGED`], and the vault settles.
    ChangeAndSettle,
    /// Holon changes the text of g to [`G_CHANGED`], and the session stops at
    /// once.
    ChangeAndStop,
}

/// The text of the line `line` in the file text `text`.
fn heading_of(text: &str, line: &EntityUri) -> Option<String> {
    let held = groups_in(text).iter().any(|(id, _)| id == line);
    held.then(|| {
        let heading = line_text(text, line).1.lines().next().unwrap();
        heading.trim_start_matches('*').trim().to_string()
    })
}

/// Where the text of f stands at rest.
#[derive(Debug, Clone, Default)]
struct LeftOfF {
    /// Holon changed the text to [`F_CHANGED`] after the user's save.
    changed: bool,
    store: Option<String>,
    /// In e.org.
    file: Option<String>,
    in_another_file: bool,
    /// In the conflict copies that a notice of a session names.
    noticed_copies: Vec<String>,
    /// The first session has the notice of the refused save, and its copy
    /// holds that save.
    refused_save_kept: bool,
}

/// What is wrong with f at rest. The user deleted f, so an f that Holon did not
/// change is gone, and the refused save is kept.
fn left_of_f_wrong(left: &LeftOfF) -> Vec<&'static str> {
    let stands = left.file.iter().chain(&left.noticed_copies);
    let changed_stands = stands.into_iter().any(|text| text == F_CHANGED);
    [
        (
            left.store != left.file,
            "the store and e.org do not agree on f",
        ),
        (left.in_another_file, "a file other than e.org holds f"),
        (
            left.changed && !changed_stands,
            "the changed f is neither in e.org nor in a conflict copy a notice names",
        ),
        (
            !left.changed && !left.refused_save_kept,
            "the notice of the refused save or its copy is missing",
        ),
        (
            !left.changed && (left.store.is_some() || left.file.is_some()),
            "the f that the user deleted came back",
        ),
    ]
    .into_iter()
    .filter_map(|(wrong, what)| wrong.then_some(what))
    .collect()
}

/// The rig self-test of [`left_of_f_wrong`]: one row per end.
#[test]
fn the_judge_of_f_permits_only_the_users_deletion() {
    let text = |text: &str| Some(text.to_string());
    let deleted = LeftOfF {
        refused_save_kept: true,
        ..LeftOfF::default()
    };
    let changed = LeftOfF {
        changed: true,
        ..deleted.clone()
    };
    let nowhere = "the changed f is neither in e.org nor in a conflict copy a notice names";
    let apart = "the store and e.org do not agree on f";
    let back = "the f that the user deleted came back";
    for (case, left, want) in [
        ("the user's deletion", deleted.clone(), vec![]),
        (
            "f in the store and in e.org",
            LeftOfF {
                store: text("f"),
                file: text("f"),
                ..deleted.clone()
            },
            vec![back],
        ),
        (
            "f in the store only",
            LeftOfF {
                store: text("f"),
                ..deleted.clone()
            },
            vec![apart, back],
        ),
        (
            "f in the store, and in a copy",
            LeftOfF {
                store: text("f"),
                noticed_copies: vec!["f".into()],
                ..deleted.clone()
            },
            vec![apart, back],
        ),
        (
            "f in another file",
            LeftOfF {
                in_another_file: true,
                ..deleted.clone()
            },
            vec!["a file other than e.org holds f"],
        ),
        (
            "no notice of the refused save, or no copy",
            LeftOfF::default(),
            vec!["the notice of the refused save or its copy is missing"],
        ),
        ("a changed f nowhere", changed.clone(), vec![nowhere]),
        (
            "a changed f with its old text",
            LeftOfF {
                store: text("f"),
                file: text("f"),
                noticed_copies: vec!["f".into()],
                ..changed.clone()
            },
            vec![nowhere],
        ),
        (
            "a changed f in the store only",
            LeftOfF {
                store: text(F_CHANGED),
                ..changed.clone()
            },
            vec![apart, nowhere],
        ),
        (
            "a changed f in a copy",
            LeftOfF {
                noticed_copies: vec![F_CHANGED.into()],
                ..changed.clone()
            },
            vec![],
        ),
        (
            "a changed f in the store and in e.org",
            LeftOfF {
                store: text(F_CHANGED),
                file: text(F_CHANGED),
                ..changed
            },
            vec![],
        ),
    ] {
        assert_eq!(left_of_f_wrong(&left), want, "{case}");
    }
}

/// Where f stands at rest in the last of `sessions` on one vault.
fn left_of_f(sessions: &[&Vault], d: &Deletion, changed: bool) -> LeftOfF {
    let (e, f) = (EntityUri::block("e"), EntityUri::block("f"));
    let vault = sessions.last().unwrap();
    let f_in = |path: &Path| heading_of(&std::fs::read_to_string(path).ok()?, &f);
    let heard = |session: &&Vault| session.conditions.overrules.lock().unwrap().clone();
    let overrules: Vec<Overrule> = sessions.iter().flat_map(heard).collect();
    LeftOfF {
        changed,
        store: vault.store.world.block(&f).map(|b| b.content),
        file: f_in(&d.path),
        in_another_file: vault.held_in_other_files(&f, &d.path),
        noticed_copies: overrules.iter().filter_map(|o| f_in(&o.copy)).collect(),
        refused_save_kept: overrules.iter().any(|o| holds_the_save(o, d, &e)),
    }
}

/// e is a page again after Holon refused the save `d` of its file, and `vault`
/// is at rest: no judge names anything. After `then` and a restart f stands as
/// before, and g has its last text in the store and in the file.
async fn f_agrees_over_a_restart(
    vault: Vault,
    errors: &Errors,
    d: Deletion,
    f_changed: bool,
    g: &EntityUri,
    then: AfterRefusal,
) {
    report(&vault, &format!("{then:?}, e is a page again"));
    let left = left_of_f(&[&vault], &d, f_changed);
    let nothing = Vec::<&str>::new();
    assert_eq!(left_of_f_wrong(&left), nothing, "{then:?}: {left:?}");
    let touched = vault.store.touched.lock().unwrap().clone();
    let kept = vault.kept_copies();
    let deleted = std::slice::from_ref(&d);
    let put_back = put_back_wrong(&vault, deleted, &touched, &kept);
    let gone = vault.store.gone.lock().unwrap().clone();
    let (files, left_behind, _) = vault.wrong_files(&kept);
    let wrong = [
        put_back.wrong,
        put_back.by_stale_save,
        put_back.by_save_inside,
        put_back.by_old_read,
        put_back.copies_moved_out,
        changed_after_a_refused_save_lost(&vault, deleted, &touched, &gone),
        copies_wrong(&vault),
        files,
        left_behind,
    ]
    .concat();
    assert_eq!(wrong, Vec::<String>::new(), "{then:?}: {left:?}");
    if then != AfterRefusal::Restart {
        holon_changes(&vault, g, G_CHANGED);
        vault.store.deliver();
    }
    if then == AfterRefusal::ChangeAndSettle {
        vault.settle().await;
    }
    let g_text = vault.store.world.block(g).unwrap().content;
    stop(&vault).await;
    let again = start_again(errors, &vault).await;
    again.rest().await;
    let left = left_of_f(&[&vault, &again], &d, f_changed);
    let g_in_store = again.store.world.block(g).map(|g| g.content);
    let g_in_file = heading_of(&std::fs::read_to_string(&d.path).unwrap(), g);
    stop(&again).await;
    assert_eq!(
        left_of_f_wrong(&left),
        nothing,
        "{then:?}, after the restart: {left:?}"
    );
    assert_eq!(
        (g_in_store, g_in_file),
        (Some(g_text.clone()), Some(g_text)),
        "{then:?}, after the restart: g in the store and in e.org"
    );
}

/// Fixed case, not a PBT: a refused save does not take the line that Holon
/// changed after the save.
#[test]
fn a_line_holon_changed_after_its_refused_save_stands_somewhere() {
    let (back, wrong, text_kept) = (0..20)
        .find_map(|_| a_page_made_a_line_after_the_save(None, true))
        .expect("the order save, e a line, f changed, refusing read in 20 runs");
    assert_eq!((back, wrong), (0, vec![]));
    assert!(
        text_kept,
        "the text {F_CHANGED:?} of f is in no store, no file and no conflict copy at rest"
    );
}

const F_CHANGED: &str = "f changed in Holon";
const G_CHANGED: &str = "g changed in Holon";

/// Repeats [`a_page_again_after_its_save_was_refused`] until Holon refused the
/// save.
fn a_restart_after_the_refused_save(f_changed: bool, then: AfterRefusal) {
    let reached = (0..20).any(|_| a_page_again_after_its_save_was_refused(f_changed, then));
    assert!(reached, "the refused save in 20 runs");
}

/// Fixed case, not a PBT: the state needs one order of the user's save, its
/// refusal and the page toggles.
#[test]
fn a_page_again_agrees_with_its_file_after_a_refused_save_and_a_restart() {
    a_restart_after_the_refused_save(false, AfterRefusal::Restart);
}

/// Fixed case, not a PBT, as the case before: Holon changes a line of the page
/// that the user kept.
#[test]
fn a_line_holon_changed_after_its_refused_save_survives_a_restart() {
    a_restart_after_the_refused_save(false, AfterRefusal::ChangeAndSettle);
}

/// Fixed case, not a PBT, as the case before: the session stops before Holon
/// settles.
#[test]
fn a_line_holon_changed_after_its_refused_save_survives_a_stop_at_once() {
    a_restart_after_the_refused_save(false, AfterRefusal::ChangeAndStop);
}

/// Fixed case, not a PBT, as the case before: Holon changes the line that the
/// user deleted.
#[test]
fn a_deleted_line_holon_changed_after_the_save_stays_when_the_line_is_a_page_again() {
    a_restart_after_the_refused_save(true, AfterRefusal::Restart);
}

/// Fixed cases, not a PBT: the ruled result of one order; the random runner
/// draws it as a [`Step::Race`].
#[test]
fn a_save_of_a_page_made_a_line_since_is_overruled_with_a_copy_and_a_notice() {
    let judged = |lost| {
        (0..20)
            .find_map(|_| a_page_made_a_line_after_the_save(lost, false))
            .map(|(back, wrong, _)| (back, wrong))
            .expect("Holon read the save before e was a line in 20 runs")
    };
    assert_eq!(judged(None), (0, vec![]));
    for lost in ["copy", "notice"] {
        let (back, wrong) = judged(Some(lost));
        assert_eq!(back, 0);
        assert!(
            matches!(&wrong[..], [one] if one.contains("no conflict copy holds the save")),
            "the {lost} is gone: {wrong:?}"
        );
    }
}

/// Holon moves the line `block` of Notes to the top of Other, and the user
/// saves Notes without b before the move is in the file: Notes keeps the line,
/// and Holon reports the copy.
async fn a_move_leaves_a_reported_copy(vault: &Vault, block: usize, line: &EntityUri) {
    let notes = vault.files()[&page("Notes")].clone();
    let to_other = Edit::Move {
        block,
        to: 6,
        at: 0,
    };
    assert_eq!(vault.store.edit(&to_other), 1);
    assert_eq!(page_of(&vault.store.blocks(), line), Some(page("Other")));
    let b = EntityUri::block("b");
    let leaves = vault.leaves(Some(&notes)).unwrap();
    let nth = leaves.iter().position(|(_, leaf)| *leaf == b).unwrap();
    vault.delete_on_disk(nth, Some(&notes)).await.expect("b");
    vault.store.deliver();
    vault.settle().await;
    assert!(vault.errors.copies_of(line).contains(&canonical(&notes)));
}

/// The user deletes d before Holon's move of it is in Notes, so d goes back;
/// then Holon moves it to Other, and Notes keeps a reported copy: the copy is
/// a loss of its own class. With `pasted`, Holon wrote Notes without d and the
/// user pasted it there: that copy stays a plain red.
fn a_line_put_back_and_then_moved_out(pasted: bool) -> PutBack {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        let d = EntityUri::block("d");
        let below_a = Edit::Move {
            block: 3,
            to: 0,
            at: 0,
        };
        assert_eq!(vault.store.edit(&below_a), 1);
        let deletion = vault.delete_on_disk(3, None).await.expect("a leaf");
        assert_eq!(deletion.line, d);
        vault.store.deliver();
        vault.settle().await;
        let notes = vault.files()[&page("Notes")].clone();
        let text = std::fs::read_to_string(&notes).unwrap();
        assert!(names(&ids_in(&text)).contains('d'), "d is not put back");
        if pasted {
            let to_other = Edit::Move {
                block: 3,
                to: 6,
                at: 0,
            };
            assert_eq!(vault.store.edit(&to_other), 1);
            vault.store.deliver();
            vault.settle().await;
            assert!(!ids_in(&std::fs::read_to_string(&notes).unwrap()).contains(&d));
            let heading = line_text(&text, &d).1.trim_start_matches('*').to_string();
            vault
                .save_on_disk(
                    &notes,
                    |text| format!("{}\n*{heading}", text.trim_end()),
                    None,
                )
                .await;
            vault.settle().await;
            assert!(vault.errors.copies_of(&d).contains(&canonical(&notes)));
        } else {
            a_move_leaves_a_reported_copy(&vault, 3, &d).await;
        }
        let touched = vault.store.touched.lock().unwrap().clone();
        put_back_wrong(&vault, &[deletion], &touched, &vault.kept_copies())
    })
}

/// A fixed-case test, not a PBT, as the two below: the ruled results of one
/// order each; the random runner draws moves and deletions.
#[test]
fn a_reported_copy_of_a_line_holon_moved_out_is_its_own_class() {
    let judged = a_line_put_back_and_then_moved_out(false);
    assert!(judged.wrong.is_empty(), "{:?}", judged.wrong);
    assert_eq!(judged.copies_moved_out.len(), 1);
}

#[test]
fn a_line_the_user_pasted_into_its_old_file_is_no_copy_holon_left() {
    let judged = a_line_put_back_and_then_moved_out(true);
    assert_eq!(judged.wrong.len(), 1, "{:?}", judged.wrong);
    assert!(judged.wrong[0].starts_with("d is back in"));
}

/// A deleted block that another file holds now was adopted only when Holon had
/// reported the copy in that file before the save. An example table of the
/// three times of the report.
#[test]
fn a_block_is_adopted_only_by_a_copy_reported_before_the_save() {
    let adopted = |before: bool, after: bool| {
        on_a_fresh_rig_running(|errors| async move {
            let vault = Vault::boot(&errors).await;
            let files = vault.files();
            let other = canonical(&files[&page("Other")]);
            let report = |now: bool| {
                if now {
                    let copy = (EntityUri::block("c").to_string(), other.clone());
                    errors.1.lock().unwrap().insert(copy);
                }
            };
            report(before);
            let deletion = vault.delete_on_disk(2, Some(&files[&page("Notes")])).await;
            report(after);
            let deletion = deletion.expect("a leaf");
            assert_eq!(deletion.line, EntityUri::block("c"));
            copy_became_the_block(&deletion, &other, "* c\n:ID: c\n")
        })
    };
    assert!(adopted(true, false));
    assert!(!adopted(false, false), "no reported copy");
    assert!(!adopted(false, true), "a report after the save");
}

/// Holon's write replaced a save unread only when it began before the save
/// ended, compared the file with an older text, and removed the save. An
/// example table: every row breaks one condition of the first.
#[test]
fn a_save_is_replaced_unread_only_by_a_write_that_began_before_it_landed() {
    let start = Instant::now();
    let at = |ms: u64| start + Duration::from_millis(ms);
    let call = |by, text: &str, started, ended, stayed| FileText {
        by,
        text: text.to_string(),
        change: 0,
        started: at(started),
        ended: at(ended),
        stayed,
    };
    use By::*;
    let save = |ended, stayed| call(User, "saved", 10, ended, stayed);
    let judged = |texts: [FileText; 3]| replaced_unread(&texts, "saved");
    let early = || call(HolonRead, "old", 1, 2, true);
    let holon = |by, started, ended| call(by, "holon", started, ended, true);
    assert!(judged([
        early(),
        save(20, true),
        holon(HolonReplace, 5, 25)
    ]));
    assert!(judged([
        early(),
        holon(HolonReplace, 12, 18),
        save(20, false)
    ]));
    let red = [
        (
            "began after the save",
            [early(), save(20, true), holon(HolonReplace, 21, 25)],
        ),
        (
            "ended before the save",
            [early(), holon(HolonReplace, 5, 9), save(20, false)],
        ),
        (
            "the save stayed",
            [early(), holon(HolonReplace, 5, 15), save(20, true)],
        ),
        (
            "a write without a check",
            [early(), save(20, true), holon(HolonWrite, 5, 25)],
        ),
        (
            "Holon read the save",
            [
                call(HolonRead, "saved", 16, 17, true),
                save(20, true),
                holon(HolonReplace, 18, 25),
            ],
        ),
    ];
    for (why, texts) in red {
        assert!(!judged(texts), "{why}");
    }
}

/// Each condition of [`stayed_over_a_move`] can alone keep the copy a plain
/// red. An example table: every row breaks one condition of the first.
#[test]
fn a_line_stayed_over_a_move_only_with_all_three_conditions() {
    let texts = |rows: &[(By, u64, bool)]| -> Vec<FileText> {
        let row = |(by, change, holds): &(By, u64, bool)| FileText {
            by: *by,
            text: if *holds { "* d\n:ID: d\n" } else { "" }.to_string(),
            change: *change,
            started: Instant::now(),
            ended: Instant::now(),
            stayed: true,
        };
        rows.iter().map(row).collect()
    };
    use By::*;
    let judged = |rows: &[(By, u64, bool)]| {
        stayed_over_a_move(true, &texts(rows), 5, &EntityUri::block("d"))
    };
    assert!(judged(&[
        (HolonWrite, 4, true),
        (User, 5, true),
        (HolonRead, 5, true)
    ]));
    let not_there_before = [
        (HolonWrite, 4, false),
        (User, 5, true),
        (HolonRead, 5, true),
    ];
    let left_in_between = [
        (HolonWrite, 4, true),
        (HolonReplace, 5, false),
        (User, 5, true),
        (HolonRead, 5, true),
    ];
    let read_before_only = [(HolonWrite, 4, true), (User, 5, true), (HolonRead, 4, true)];
    for rows in [&not_there_before[..], &left_in_between, &read_before_only] {
        assert!(!judged(rows), "{rows:?}");
    }
}

/// Holon moved c to Other, and Notes keeps a reported copy. The user deletes
/// c from Other: the copy that stays becomes the block.
#[test]
fn a_reported_copy_becomes_the_block_when_the_user_deletes_the_owner_line() {
    let named = on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        let c = EntityUri::block("c");
        a_move_leaves_a_reported_copy(&vault, 2, &c).await;
        let other = vault.files()[&page("Other")].clone();
        let deletion = vault.delete_on_disk(0, Some(&other)).await.expect("a leaf");
        assert_eq!(deletion.line, c);
        vault.settle().await;
        assert_eq!(page_of(&vault.store.blocks(), &c), Some(page("Notes")));
        assert!(!ids_in(&std::fs::read_to_string(&other).unwrap()).contains(&c));
        let touched = vault.store.touched.lock().unwrap().clone();
        let blocks = vault.store.blocks();
        let held = |line: &EntityUri| vault.store.world.block(line).is_some();
        came_back(&[deletion], &blocks, held, |d| vault.adopted(d), &touched).len()
    });
    assert_eq!(named, 0);
}

/// Holon called the move of a, but the net order says that a did not move: a
/// stays deleted. A fixed-case test, not a PBT, as the two below: the ruled
/// results of one order; the random runner draws moves and deletions.
#[test]
fn a_deleted_line_that_kept_its_net_place_stays_deleted() {
    a_deletion_among_moved_siblings(0, true, &["cbd"]);
}

/// No Holon call names c, but the net order says that c moved: c comes back.
#[test]
fn a_deleted_line_that_its_siblings_moved_comes_back() {
    a_deletion_among_moved_siblings(2, true, &["cabd"]);
}

/// Holon can read the save before or after the moves that follow it: c comes
/// back or stays deleted.
#[test]
fn a_line_deleted_before_its_siblings_move_may_come_back() {
    a_deletion_among_moved_siblings(2, false, &["cabd", "abd"]);
}

/// Which siblings a new order moved: fixed orders, and all orders of up to six
/// siblings against the definition, which lists the common orders. Not a PBT:
/// these inputs are every shape of a small group.
#[test]
fn siblings_that_may_have_moved_are_those_outside_a_longest_common_order() {
    let by_listing = |now: &[usize]| -> HashSet<EntityUri> {
        let common: Vec<Vec<usize>> = (0u32..1 << now.len())
            .map(|picked| {
                let held = now.iter().copied().filter(|i| picked >> i & 1 == 1);
                held.collect::<Vec<_>>()
            })
            .filter(|order| order.is_sorted())
            .collect();
        let longest = common.iter().map(Vec::len).max().unwrap();
        (0..now.len())
            .filter(|i| {
                common
                    .iter()
                    .any(|order| order.len() == longest && !order.contains(i))
            })
            .map(|i| EntityUri::block(&i.to_string()))
            .collect()
    };
    let mut orders = vec![Vec::new()];
    for n in 0..=6 {
        let before: Vec<EntityUri> = (0..n).map(|i| EntityUri::block(&i.to_string())).collect();
        for order in &orders {
            let now: Vec<EntityUri> = order.iter().map(|i: &usize| before[*i].clone()).collect();
            assert_eq!(moved_among(&before, &now), by_listing(order), "{order:?}");
        }
        orders = orders
            .iter()
            .flat_map(|order| {
                (0..=n).map(move |at| {
                    let mut longer = order.clone();
                    longer.insert(at, n);
                    longer
                })
            })
            .collect();
    }
    let ids = |names: &str| -> Vec<EntityUri> {
        names
            .chars()
            .map(|c| EntityUri::block(&c.to_string()))
            .collect()
    };
    for (before, now, moved) in [
        ("ef", "ef", ""),
        ("ef", "fe", "ef"),
        ("efg", "fge", "e"),
        ("efg", "gfe", "efg"),
        ("efgh", "fegh", "ef"),
        ("ef", "nef", ""),
        ("efg", "gn", ""),
    ] {
        let expected: HashSet<EntityUri> = ids(moved).into_iter().collect();
        assert_eq!(
            moved_among(&ids(before), &ids(now)),
            expected,
            "{before} {now}"
        );
    }
}

/// Which lost blocks a stale save took. A fixed-case test, not a PBT: these
/// inputs are the whole input space of the pure predicate.
#[test]
fn only_a_save_from_an_older_read_is_a_stale_save() {
    for (before_read_back, in_read) in [(true, true), (true, false), (false, true), (false, false)]
    {
        assert!(
            !lost_to_a_stale_save(false, before_read_back, in_read),
            "a save from a read after Holon's last write"
        );
    }
    assert!(
        !lost_to_a_stale_save(true, true, false),
        "a block Holon put in after the read, saved over before the read-back"
    );
    assert!(lost_to_a_stale_save(true, true, true));
    assert!(lost_to_a_stale_save(true, false, true));
    assert!(lost_to_a_stale_save(true, false, false));
}

/// Which block below a deleted line a stale save took. A fixed-case test, not a
/// PBT: one case per condition of the pure predicate, each its sole cause.
#[test]
fn only_a_block_moved_unseen_before_a_stale_save_is_lost_to_it() {
    let (line, block) = (EntityUri::block("e"), EntityUri::block("a"));
    let shown =
        "#+ID: other-page\n* e\n:PROPERTIES:\n:ID: e\n:END:\n** a\n:PROPERTIES:\n:ID: a\n:END:\n";
    let hidden =
        "#+ID: other-page\n* e\n:PROPERTIES:\n:ID: e\n:END:\n* a\n:PROPERTIES:\n:ID: a\n:END:\n";
    let lost = |stale_save, read: &str, was_below: bool, change| {
        let mut below = HashSet::from([line.clone()]);
        if was_below {
            below.insert(block.clone());
        }
        let d = Deletion {
            line: line.clone(),
            path: PathBuf::from("Other.org"),
            copy: false,
            after: 5,
            unsaved: Unsaved::BelowTheLine,
            read: None,
            since: 0,
            touched: true,
            unseen_below: below
                .difference(&shown_below(read, &line))
                .cloned()
                .collect(),
            replaced_below: HashSet::new(),
            below,
            page: None,
            stale: None,
            left: String::new(),
            saved_at: Instant::now(),
            stale_save,
            copies: HashSet::new(),
            held_elsewhere: false,
            home: None,
        };
        let moved = Moved {
            from: page("Notes"),
            from_page: Some(page("Notes")),
            to: line.clone(),
            user_put: None,
            change,
            at: Instant::now(),
        };
        lost_below_a_stale_save(&d, &block, &moved)
    };
    let late = Some(StaleSave::AfterReadBack);
    assert!(lost(late, hidden, true, 5));
    assert!(!lost(late, hidden, true, 6), "the move came after the save");
    assert!(!lost(late, shown, true, 5), "the user had read the move");
    assert!(
        !lost(late, hidden, false, 5),
        "not below the line at the save"
    );
    assert!(!lost(None, hidden, true, 5), "no stale save");
    for early in [StaleSave::InsideWrite, StaleSave::BeforeReadBack] {
        assert!(!lost(Some(early), hidden, true, 5), "{early:?}");
    }
}

/// A DUPLICATE disclosure is known only when it is the one disclosure of a
/// refusal whose file is cleared at rest.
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

/// The near misses of the lifted quarantine of a reported copy: the ERROR
/// counts as known only when its holder file holds a reported copy and the
/// quarantine was lifted. A file group is known only when the deleted copies
/// explain it all.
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

/// A conflict copy is no file of its page, and a file whose name only looks
/// like a copy is one.
#[test]
fn a_conflict_copy_is_no_page_file() {
    let root = tempfile::tempdir().unwrap();
    // All 5 names: the product's name rule decides each, no draw adds one.
    for (name, page, a_copy) in [
        ("Notes.conflict-20261221T152406Z-000.org", "notes", true),
        ("Notes.org", "notes", false),
        ("Other.conflict-2026-000.org", "other", false),
        ("Third.conflict-20261221T152406Z-00x.org", "third", false),
        ("conflict-20261221T152406Z-000.org", "fourth", false),
    ] {
        let text = format!("#+ID: {page}\n* a{page}\n:ID: a{page}\n");
        std::fs::write(root.path().join(name), text).unwrap();
        let (files, copies) = files_in(root.path());
        let path = root.path().canonicalize().unwrap().join(name);
        assert_eq!(
            copies.contains(&path),
            a_copy,
            "{name}: a conflict copy {a_copy}, the copies {copies:?}"
        );
        assert_eq!(
            files.get(&EntityUri::block(page)) == Some(&path),
            !a_copy,
            "{name}: a page file {}, the files {files:?}",
            !a_copy
        );
    }
}

/// The near miss of an orphan: a block under a missing parent counts only
/// when no file holds it, and a block under a parent the store has never. It
/// is the known red only when Holon added the missing parent in a burst with a
/// failed read.
#[test]
fn an_orphan_is_flagged() {
    let notes = || {
        let mut p = Block::new_text(page("Notes"), EntityUri::no_parent(), "Notes");
        p.set_page(true);
        p
    };
    let a = EntityUri::block("a");
    // All 8 inputs: no random draw adds one.
    for (parent_in_store, in_a_file, failed_read) in
        (0..8).map(|n| (n & 1 == 1, n & 2 == 2, n & 4 == 4))
    {
        let mut blocks = vec![
            notes(),
            Block::new_text(a.clone(), EntityUri::block("e"), "a"),
        ];
        if parent_in_store {
            blocks.push(Block::new_text(EntityUri::block("e"), page("Notes"), "e"));
        }
        let held: HashSet<EntityUri> = in_a_file.then(|| a.clone()).into_iter().collect();
        let added: HashSet<EntityUri> = failed_read
            .then(|| EntityUri::block("e"))
            .into_iter()
            .collect();
        let (named, after_failed_read) = orphans(&blocks, &held, &added);
        let orphan = !parent_in_store && !in_a_file;
        let case = format!(
            "the parent in the store {parent_in_store}, a in a file {in_a_file}, the parent added in a failed read {failed_read}"
        );
        assert_eq!(
            named == ["a under the missing e"],
            orphan && !failed_read,
            "{ORPHAN}: {named:?} with {case}"
        );
        assert_eq!(
            after_failed_read == ["a under the missing e"],
            orphan && failed_read,
            "{FAILED_READ_ORPHAN}: {after_failed_read:?} with {case}"
        );
        assert!(
            named.len() + after_failed_read.len() <= 1,
            "{named:?} {after_failed_read:?} name more than a"
        );
    }
}

/// A block that is changed and then deleted, with its rows delivered. No
/// `run()` case reaches this: the Delete edit refuses a block with a row since
/// the last settle.
fn a_changed_then_deleted_block_delivered() -> FedStore {
    let (batches, _deliveries) = futures::channel::mpsc::unbounded();
    let store = FedStore::new(World::default(), FileRows::default(), batches);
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

/// A file removed after the listing states no line, and every other read
/// error panics. Fixed inputs: the gone file is one shape, not a space.
#[test]
fn a_file_removed_after_the_listing_states_no_line() {
    let dir = tempfile::tempdir().unwrap();
    let page_text =
        |lines: &str| format!(":PROPERTIES:\n:ID: other-page\n:END:\n#+TITLE: Other\n{lines}");
    let e = EntityUri::block("e");
    let with = dir.path().join("With.org");
    std::fs::write(&with, page_text("* e\n:PROPERTIES:\n:ID: e\n:END:\n")).unwrap();
    let without = dir.path().join("Without.org");
    std::fs::write(&without, page_text("")).unwrap();
    let gone = dir.path().join("Gone.org");
    std::fs::write(&gone, page_text("* e\n:PROPERTIES:\n:ID: e\n:END:\n")).unwrap();
    std::fs::remove_file(&gone).unwrap();
    assert!(!any_states([&without, &gone], &e));
    assert!(any_states([&gone, &with], &e));
    let folder = dir.path().to_path_buf();
    let other_error = std::panic::catch_unwind(|| any_states([&folder], &e));
    assert!(
        other_error.is_err(),
        "a read error other than NotFound panics"
    );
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

/// The judge by time takes a lost line for a known loss only when each Holon
/// change of it came after the read that answers that kind of change.
#[test]
fn only_a_change_after_the_read_that_answers_it_is_the_2050_race() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Did {
        Walk,
        ReadSiblings,
        AddBelow,
        MoveAmongSiblings,
    }
    use Did::*;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let check = |order: &[Did]| {
        let (batches, _feed) = futures::channel::mpsc::unbounded();
        let store = FedStore::new(World::default(), FileRows::default(), batches);
        let (d, notes) = (EntityUri::block("d"), page("Notes"));
        let mut root = Block::new_text(notes.clone(), EntityUri::no_parent(), "Notes");
        root.set_page(true);
        store.world.store.lock().unwrap().extend([
            root,
            Block::new_text(EntityUri::block("c"), notes.clone(), "c"),
            Block::new_text(d.clone(), notes.clone(), "d"),
        ]);
        for did in order {
            match did {
                Walk => drop(runtime.block_on(store.get_blocks(&notes)).unwrap()),
                ReadSiblings => drop(runtime.block_on(store.children(&notes)).unwrap()),
                AddBelow => {
                    let mut ids: Vec<EntityUri> =
                        store.blocks().into_iter().map(|b| b.id).collect();
                    ids.sort();
                    let parent = ids.iter().position(|id| *id == d).unwrap();
                    assert_eq!(store.edit(&Edit::Add { parent, at: 0 }), 1);
                }
                MoveAmongSiblings => store.move_as_holon(&d, &notes),
            }
        }
        let params = StorageEntity::from([("id".into(), Value::String(d.to_string()))]);
        runtime.block_on(store.delete_in_tree(params)).unwrap();
        let answered = store.answered(&d, &HashSet::from([d.clone()]), Some(&notes));
        // The kind of read that answers a change.
        let answers = |change: Did| match change {
            AddBelow => Walk,
            _ => ReadSiblings,
        };
        let changes: Vec<usize> = (0..order.len())
            .filter(|i| matches!(order[*i], AddBelow | MoveAmongSiblings))
            .collect();
        let race = !changes.is_empty()
            && changes.iter().all(|i| {
                let read = answers(order[*i]);
                order[..*i].contains(&read) && !order[*i..].contains(&read)
            });
        prop_assert_eq!(
            all_after_their_reads(&answered),
            race,
            "{:?}: {:?}",
            order,
            answered
        );
        Ok(())
    };
    let fixed: [&[Did]; 8] = [
        // A change below the line, before and after the walk.
        &[AddBelow, Walk, ReadSiblings],
        &[Walk, AddBelow, ReadSiblings],
        // Another place, between the two reads and after both.
        &[Walk, MoveAmongSiblings, ReadSiblings],
        &[Walk, ReadSiblings, MoveAmongSiblings],
        // One change of two before its read.
        &[AddBelow, Walk, AddBelow],
        // The later of two walks counts.
        &[Walk, AddBelow, Walk],
        // No read answers the change.
        &[Walk, MoveAmongSiblings],
        // Holon changed nothing.
        &[Walk, ReadSiblings],
    ];
    for order in fixed {
        check(order).unwrap_or_else(|e| panic!("fixed input {order:?}: {e}"));
    }
    let did = prop::sample::select(vec![Walk, ReadSiblings, AddBelow, MoveAmongSiblings]);
    proptest!(|(order in prop::collection::vec(did, 0..7))| {
        check(&order)?;
    });
}

/// The user deletes b in Notes.org, and Holon moves b below f after the
/// ingest decided to delete b and before it applies the delete.
fn a_line_holon_moved_between_the_decision_and_the_delete() -> Vec<Step> {
    vec![
        Step::MoveBeforeIngestDelete {
            block: "b",
            to: "f",
        },
        Step::Disk {
            line: 1,
            waits: false,
        },
    ]
}

/// The user moves e into Notes.org, Holon adds a line below a, and the user
/// deletes e there: the deletion releases e (rigdelete-fixed-2.log:130).
fn a_line_the_user_moved_then_deleted() -> Vec<Step> {
    vec![
        Step::UserMove {
            line: 4,
            to: 0,
            paste_first: false,
        },
        Step::Holon {
            before: 0,
            edits: vec![Edit::Add { parent: 0, at: 0 }],
            split: false,
            fault: Some((0, ReadFault::Fails)),
        },
        Step::Race {
            order: RaceOrder::DiskEditFirst,
            edit: Edit::Move {
                block: 0,
                to: 0,
                at: 0,
            },
            line: 3,
        },
    ]
}

/// Holon moves b into the page f, whose file is in a subfolder, and the user
/// moves the b that Notes.org still holds into that file: Holon refuses the
/// file with b twice.
fn a_line_twice_in_a_file_of_a_subfolder() -> Vec<Step> {
    vec![
        Step::Disk {
            line: 2,
            waits: true,
        },
        Step::Holon {
            before: 0,
            edits: vec![
                Edit::Move {
                    block: 1,
                    to: 11,
                    at: 0,
                },
                Edit::TogglePage { block: 4 },
            ],
            split: true,
            fault: None,
        },
        Step::Settle,
        Step::UserMoveOf {
            block: "b",
            to: "f",
            paste_first: false,
            start: Start::Leaf,
        },
    ]
}

/// As [`a_line_twice_in_a_file_of_a_subfolder`], with changes of Holon and of
/// the user around it.
fn a_line_twice_in_a_file_of_a_subfolder_among_other_changes() -> Vec<Step> {
    let holon = |edits, split, fault| Step::Holon {
        before: 0,
        edits,
        split,
        fault,
    };
    vec![
        Step::Disk {
            line: 2,
            waits: true,
        },
        holon(
            vec![
                Edit::Move {
                    block: 1,
                    to: 11,
                    at: 6,
                },
                Edit::Delete { line: 1 },
            ],
            true,
            None,
        ),
        holon(
            vec![
                Edit::TogglePage { block: 3 },
                Edit::Add { parent: 9, at: 7 },
                Edit::TogglePage { block: 10 },
            ],
            true,
            None,
        ),
        holon(
            vec![
                Edit::Add { parent: 4, at: 0 },
                Edit::TogglePage { block: 10 },
            ],
            false,
            None,
        ),
        Step::Settle,
        Step::UserMove {
            line: 8,
            to: 2,
            paste_first: false,
        },
        Step::Disk {
            line: 5,
            waits: false,
        },
        holon(
            vec![Edit::Add { parent: 2, at: 10 }],
            false,
            Some((
                1,
                ReadFault::Edit(Edit::Move {
                    block: 0,
                    to: 0,
                    at: 7,
                }),
            )),
        ),
    ]
}

/// Holon adds and moves lines while the user moves e into Notes.org and deletes
/// it there, its last place.
fn a_moved_in_line_deleted_after_holon_moves() -> Vec<Step> {
    vec![
        Step::Holon {
            before: 0,
            edits: vec![
                Edit::Move {
                    block: 7,
                    to: 0,
                    at: 10,
                },
                Edit::TogglePage { block: 1 },
                Edit::Move {
                    block: 6,
                    to: 7,
                    at: 1,
                },
            ],
            split: false,
            fault: None,
        },
        Step::Holon {
            before: 0,
            edits: vec![
                Edit::Move {
                    block: 9,
                    to: 3,
                    at: 10,
                },
                Edit::Delete { line: 0 },
            ],
            split: true,
            fault: Some((7, ReadFault::Edit(Edit::Add { parent: 9, at: 5 }))),
        },
        Step::Disk {
            line: 6,
            waits: true,
        },
        Step::Holon {
            before: 126,
            edits: vec![
                Edit::Add { parent: 0, at: 8 },
                Edit::Add { parent: 11, at: 11 },
            ],
            split: false,
            fault: Some((
                5,
                ReadFault::Edit(Edit::Move {
                    block: 11,
                    to: 6,
                    at: 9,
                }),
            )),
        },
        Step::Holon {
            before: 0,
            edits: vec![
                Edit::Move {
                    block: 6,
                    to: 2,
                    at: 1,
                },
                Edit::Add { parent: 3, at: 1 },
            ],
            split: false,
            fault: None,
        },
        Step::UserMove {
            line: 0,
            to: 0,
            paste_first: false,
        },
        Step::UserMove {
            line: 2,
            to: 3,
            paste_first: true,
        },
        Step::Holon {
            before: 0,
            edits: vec![Edit::TogglePage { block: 11 }],
            split: false,
            fault: None,
        },
        Step::Disk {
            line: 1,
            waits: true,
        },
        Step::Holon {
            before: 125,
            edits: vec![
                Edit::Add { parent: 2, at: 1 },
                Edit::Add { parent: 8, at: 9 },
            ],
            split: false,
            fault: None,
        },
        Step::Holon {
            before: 0,
            edits: vec![Edit::Add { parent: 2, at: 3 }],
            split: false,
            fault: None,
        },
    ]
}

/// The files at the start of [`a_line_deleted_after_its_new_line_went_out`],
/// before Holon moves new25 below new20.
const PUTBACK_SEED: Seed = [
    ("Notes", &["* d", "** a", "*** b", "**** new20", "* new25"]),
    ("Other", &["* e", "* f"]),
];

/// At rest Notes.org holds d, a, b, new20 and new25, each below the one
/// before, and Holon put new25 there. The user takes new25 out (`take_out`),
/// moves f into Notes.org, and deletes new20. The store still holds new25
/// below new20 at that save.
fn a_line_deleted_after_its_new_line_went_out(take_out: Step) -> Vec<Step> {
    vec![
        Step::HoldIngest {
            from: "new25",
            until: "new20",
        },
        Step::HolonMoveAtRest {
            block: "new25",
            to: "new20",
        },
        take_out,
        Step::UserMoveOf {
            block: "f",
            to: "notes-page",
            paste_first: true,
            start: Start::NowInOther,
        },
        Step::DiskOf {
            block: "new20",
            waits: true,
            start: Start::Leaf,
        },
    ]
}

/// Holon makes c a page and a line again while the user deletes in c.org,
/// then the user cuts a from Notes.org and pastes it into c.org: a stands in
/// the conflict copy of c.org with the notice, and c in Notes.org.
fn a_user_move_into_the_file_of_a_page_holon_made_a_line() -> Vec<Step> {
    vec![
        Step::Race {
            order: RaceOrder::SaveInsideHolonWrite,
            edit: Edit::TogglePage { block: 8 },
            line: 2,
        },
        Step::Race {
            order: RaceOrder::DiskEditFirst,
            edit: Edit::TogglePage { block: 8 },
            line: 0,
        },
        Step::UserMove {
            line: 0,
            to: 2,
            paste_first: false,
        },
        Step::Settle,
        Step::InFile {
            block: "c",
            file: "Notes.org",
        },
    ]
}

/// One case on its own rig: its errors, tracing subscriber and runtime are
/// made for it alone, so a case that panics cannot poison the next.
fn on_a_fresh_rig(steps: &[Step]) -> Result<(), TestCaseError> {
    on_a_fresh_rig_seeded(steps, &SEED)
}

fn on_a_fresh_rig_seeded(steps: &[Step], seed: &Seed) -> Result<(), TestCaseError> {
    on_a_fresh_rig_running(|errors| async move { run_seeded(steps, seed, &errors).await })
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

/// The rig self-test of [`death_of_1937`]: the texts of the supervisor
/// with every state of the block in the store. The input is
/// this table, so not a PBT.
#[test]
fn only_a_death_on_a_deleted_block_is_the_one_of_1937() {
    let at = |ms| Instant::now() + Duration::from_millis(ms);
    let (before, died, after) = (at(0), at(1000), at(2000));
    let desync = "home_by: feed has block:x but the authority does not — feed/authority desync";
    let restarts = "restarting (restart 1/3 in the last 60s)";
    let death = |why: &str| format!("[supervisor:org-writeback] stream DIED: {why} — {restarts}");
    let gives_up = |why: &str| {
        format!("[supervisor:org-writeback] DIED 4 times within 60s — GIVING UP. Last error: {why}")
    };
    let other = "home_by: the authority has block:x but the feed does not";
    let reports = [
        (death(desync), true, false),
        (death(other), false, false),
        (death(UNREADABLE), false, true),
        (gives_up(desync), false, false),
        (gives_up(UNREADABLE), false, false),
        (format!("stream DIED: {desync}"), false, false),
    ];
    for (report, of_1937, planted) in &reports {
        assert_eq!(planted_report(report), *planted, "{report}");
        for (gone, deleted_first) in [
            (None, false),
            (Some(("block:y", before)), false),
            (Some(("block:x", after)), false),
            (Some(("block:x", before)), true),
        ] {
            let gone_at = gone
                .map(|(id, at)| (id.to_string(), at))
                .into_iter()
                .collect();
            assert_eq!(
                death_of_1937(report, Some(&died), &gone_at),
                *of_1937 && deleted_first,
                "{report}, the store deleted {gone:?}"
            );
        }
    }
}

/// The rig self-test of [`has_come`]: each part of a start state alone is
/// missing once.
#[test]
fn a_start_state_has_come_only_with_each_of_its_parts() {
    let file = |lines: &[(usize, &str)]| {
        let mut text = String::from("#+ID: notes-page\n");
        for (level, id) in lines {
            let stars = "*".repeat(*level);
            text += &format!("{stars} {id}\n:PROPERTIES:\n:ID: {id}\n:END:\n");
        }
        text
    };
    let whole = file(&[(1, "new20"), (2, "new25"), (1, "a")]);
    for (notes, other, below, leaf) in [
        (Some(whole.clone()), Some(""), true, true),
        (Some(whole), None, false, true),
        (None, Some(""), false, false),
        (
            Some(file(&[(1, "new20"), (1, "a")])),
            Some(""),
            false,
            false,
        ),
        (
            Some(file(&[(1, "new20"), (1, "new25")])),
            Some(""),
            false,
            true,
        ),
        (
            Some(file(&[(1, "new20"), (2, "a"), (3, "new25")])),
            Some(""),
            false,
            true,
        ),
        (
            Some(file(&[(1, "new20"), (2, "new25"), (3, "a")])),
            Some(""),
            false,
            false,
        ),
    ] {
        let come = |start| has_come(start, "new25", notes.as_deref(), other);
        assert_eq!(
            come(Start::LeafBelow("new20")),
            below,
            "{notes:?} {other:?}"
        );
        assert_eq!(come(Start::Leaf), leaf, "{notes:?} {other:?}");
    }
    let (with, without) = (file(&[(1, "f")]), file(&[(1, "e")]));
    let below = file(&[(1, "f"), (2, "e")]);
    for (notes, other, come) in [
        (&without, Some(&with), true),
        (&with, Some(&without), false),
        (&without, Some(&below), false),
        (&with, None, false),
    ] {
        let other = other.map(String::as_str);
        assert_eq!(has_come(Start::NowInOther, "f", Some(notes), other), come);
    }
}

/// The rig self-test of [`IngestHold`]: only a save without `from` starts it,
/// and only a later save of the same file without `until` ends it. Every
/// order of up to three saves, so not a PBT.
#[test]
fn only_its_two_saves_start_and_end_a_hold() {
    let saves: Vec<(&Path, EntityUri)> = ["/v/Notes.org", "/v/Other.org"]
        .into_iter()
        .flat_map(|path| {
            ["new25", "new20", "e"].map(|line| (Path::new(path), EntityUri::block(line)))
        })
        .collect();
    let (from, until) = (EntityUri::block("new25"), EntityUri::block("new20"));
    for n in 0..=3u32 {
        for code in 0..saves.len().pow(n) {
            let made: Vec<_> = (0..n)
                .map(|k| &saves[code / saves.len().pow(k) % saves.len()])
                .collect();
            let mut hold = IngestHold {
                from: from.clone(),
                until: until.clone(),
                at: HoldAt::Armed,
            };
            for (path, line) in &made {
                hold.before_save(path, line);
                hold.after_save(path, line);
            }
            let start = made.iter().position(|(_, line)| *line == from);
            let want = match start {
                None => HoldAt::Armed,
                Some(at) if made[at + 1..].contains(&&(made[at].0, until.clone())) => HoldAt::Ended,
                Some(at) => HoldAt::Holds(made[at].0.to_path_buf()),
            };
            assert_eq!(hold.at, want, "{made:?}");
        }
    }
}

/// The rig self-test of an ingest update: the store follows the parent and the
/// predecessor it names. An example table: one row per arm of the placement.
#[test]
fn an_update_places_its_block_like_the_loro_store() {
    // `p` holds a, b, c in this order; `q` holds d; `b` holds e.
    let after_update = |id: &str, parent: Option<&str>, after: Option<&str>| {
        let uri = EntityUri::block;
        let (batches, _feed) = futures::channel::mpsc::unbounded();
        let store = FedStore::new(World::default(), FileRows::default(), batches);
        for (id, parent) in [
            ("p", "root"),
            ("q", "root"),
            ("a", "p"),
            ("b", "p"),
            ("c", "p"),
            ("d", "q"),
            ("e", "b"),
        ] {
            let block = Block::new_text(uri(id), uri(parent), id);
            store.world.store.lock().unwrap().push(block);
        }
        let mut params = StorageEntity::new();
        params.insert("id".into(), Value::String(uri(id).to_string()));
        for (key, value) in [
            ("parent_id", parent),
            (holon_api::POSITION_AFTER_BLOCK_ID_PARAM, after),
        ] {
            if let Some(value) = value {
                params.insert(key.into(), Value::String(uri(value).to_string()));
            }
        }
        let got = futures::executor::block_on(store.update_in_tree(params));
        let blocks = store.blocks();
        let lines = ["p", "q"].map(|parent| {
            let below = blocks.iter().filter(|b| b.parent_id == uri(parent));
            below.map(|b| b.id.id()).collect::<String>()
        });
        let elsewhere = store.elsewhere.lock().unwrap().clone();
        (got.map_err(|e| e.to_string()), lines, elsewhere)
    };
    for (id, parent, after, want) in [
        ("b", Some("p"), Some("a"), ["abc", "d"]),
        ("b", Some("q"), Some("d"), ["ac", "db"]),
        ("a", Some("p"), Some("c"), ["bca", "d"]),
        ("c", Some("p"), None, ["cab", "d"]),
        ("c", Some("q"), None, ["ab", "cd"]),
        ("c", None, None, ["abc", "d"]),
    ] {
        let got = after_update(id, parent, after);
        assert_eq!(
            got,
            (Ok(()), want.map(String::from), Vec::new()),
            "{id} below {parent:?} after {after:?}"
        );
    }
    let elsewhere = |after: &str, real: Option<&str>, refused| {
        vec![Elsewhere {
            id: EntityUri::block("b"),
            named: EntityUri::block("p"),
            after: EntityUri::block(after),
            real: real.map(EntityUri::block),
            refused,
        }]
    };
    let (got, lines, recorded) = after_update("b", Some("p"), Some("d"));
    assert_eq!((got, lines), (Ok(()), ["ac", "db"].map(String::from)));
    assert_eq!(recorded, elsewhere("d", Some("q"), false));
    for (after, real, why) in [
        ("gone", None, "not in the store"),
        ("e", Some("b"), "below the block itself"),
    ] {
        let (got, lines, recorded) = after_update("b", Some("p"), Some(after));
        assert!(got.is_err_and(|e| e.contains(why)), "{after}: {why}");
        assert_eq!(lines, ["abc", "d"].map(String::from));
        assert_eq!(recorded, elsewhere(after, real, true));
    }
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
        vault.saves.send(path, FileChangeKind::Modify).unwrap();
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

thread_local!(static KNOWN: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) });

/// The case that runs now on this thread is red with the known fault `card`.
fn note_known(card: &str) {
    let number = card.split(' ').next().unwrap().to_string();
    KNOWN.with_borrow_mut(|known| known.push(number));
}

/// The reds of a list of cases. A red case stops no later one.
#[derive(Default)]
struct Reds {
    unknown: Vec<(String, String)>,
    /// The cases of each card.
    known: std::collections::BTreeMap<String, Vec<String>>,
}

impl Reds {
    fn case(&mut self, name: &str, body: impl FnOnce()) {
        KNOWN.take();
        if let Err(p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
            self.unknown.push((name.to_string(), message_of(p)));
        }
        for card in KNOWN.take() {
            let cases = self.known.entry(card).or_default();
            if cases.last().is_none_or(|last| last != name) {
                cases.push(name.to_string());
            }
        }
    }

    /// Fails with the unknown reds, else prints the known ones.
    fn judge(&self) {
        eprintln!(
            "{DEATH_OF_1937}, in the fixed cases: {}",
            drawn(DEATH_OF_1937)
        );
        if let Some(text) = self.unknown_text() {
            panic!("{text}");
        }
        eprintln!("{}", self.only_known());
    }

    fn only_known(&self) -> String {
        let cards: Vec<String> = self
            .known
            .iter()
            .map(|(card, cases)| format!("{card} ({})", cases.join(", ")))
            .collect();
        format!("only known reds: {}", cards.join(", "))
    }

    /// The text of the unknown reds. The classifier of the known reds reads
    /// its first line, so that line is the first unknown red.
    fn unknown_text(&self) -> Option<String> {
        let (name, text) = self.unknown.first()?;
        let first = text.lines().next().unwrap_or_default();
        let all: Vec<String> = self
            .unknown
            .iter()
            .map(|(name, text)| format!("- case {name}: {text}"))
            .collect();
        Some(format!(
            "{first} [case {name}]
{} unknown red cases, each with its end state above:
{}
beside them, {}",
            all.len(),
            all.join(
                "
"
            ),
            self.only_known()
        ))
    }
}

/// The rig self-test of [`Reds`]: its input is this list, so not a PBT.
#[test]
fn a_red_case_hides_no_later_one() {
    let mut reds = Reds::default();
    let mut ran = 0;
    for (name, card, red) in [
        ("a", Some("move-lost-to-an-overruled-edit"), false),
        ("b", Some("change-after-the-read lost line"), false),
        ("c", None, true),
        ("d", Some("change-after-the-read"), true),
        ("e", None, false),
    ] {
        if name == "c" {
            assert_eq!(reds.unknown_text(), None);
            assert_eq!(
                reds.only_known(),
                "only known reds: change-after-the-read (b), move-lost-to-an-overruled-edit (a)"
            );
        }
        reds.case(name, || {
            ran += 1;
            if let Some(card) = card {
                note_known(card);
            }
            if red {
                std::panic::resume_unwind(Box::new(format!("{name} is red\nand more")));
            }
        });
    }
    assert_eq!(ran, 5);
    let text = reds.unknown_text().unwrap();
    assert!(
        text.starts_with(
            "c is red [case c]
2 unknown red cases"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "
- case d: d is red
and more"
        ),
        "{text}"
    );
    assert!(
        text.ends_with(
            "only known reds: change-after-the-read (b, d), move-lost-to-an-overruled-edit (a)"
        ),
        "{text}"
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
    let mut reds = Reds::default();
    reds.case("a_line_moved_below_its_own_line", || {
        let cycle = on_a_fresh_rig(&a_line_moved_below_its_own_line())
            .expect_err("a parent cycle is reported");
        assert!(
            cycle.to_string().contains("the write-back reports")
                && cycle.to_string().contains(SUBTREE_TWICE),
            "a parent cycle after one move is a failure, not a race: {cycle}"
        );
    });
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
            "a user move, cut first, b deleted before Holon writes, then again",
            a_deletion_holon_put_back_then_again(false),
        ),
        (
            "a user move, paste first, b deleted before Holon writes, then again",
            a_deletion_holon_put_back_then_again(true),
        ),
        (
            "a move out of a file, the deletion read first",
            a_move_out_in_order(true),
        ),
        (
            "a move out of a file after a read deletion",
            a_move_out_after_a_read_deletion(),
        ),
        (
            "a user move, then deleted",
            a_line_the_user_moved_then_deleted(),
        ),
        (
            "a_line_twice_in_a_file_of_a_subfolder",
            a_line_twice_in_a_file_of_a_subfolder(),
        ),
        (
            "a_line_twice_in_a_file_of_a_subfolder_among_other_changes",
            a_line_twice_in_a_file_of_a_subfolder_among_other_changes(),
        ),
        ("foundd", a_deleted_line_holon_moved(false, None)),
        ("refine", a_deleted_line_holon_moved_a_line_below()),
        (
            "foundd unrelated",
            a_deleted_line_holon_moved(false, Some(UNRELATED)),
        ),
    ] {
        reds.case(case, || {
            on_a_fresh_rig(&steps).unwrap_or_else(|e| panic!("{e}"));
        });
    }
    reds.case("USERMOVE-COPY", || {
        let kept = || {
            DRAWN
                .lock()
                .unwrap()
                .get(KEPT_IN_A_COPY)
                .copied()
                .unwrap_or_default()
        };
        let before = kept();
        // The old c.org keeps c in some runs: only
        // this one `COPY_KEPT` red, with no other class, is accepted.
        let umc = on_a_fresh_rig(&a_user_move_into_the_file_of_a_page_holon_made_a_line());
        let c_kept = kept_exactly(&umc, &["c in c.org"]);
        assert!(umc.is_ok() || c_kept, "fixed case USERMOVE-COPY: {umc:?}");
        eprintln!(
            "known reds of fixed case USERMOVE-COPY (c kept in c.org): {}",
            usize::from(c_kept)
        );
        if c_kept {
            note_known("old-page-file-keeps-a-user-move");
        }
        assert!(
            kept() > before,
            "fixed case USERMOVE-COPY: a is not {KEPT_IN_A_COPY}"
        );
    });
    // The user's takeout of new25 frees the deletion of new20, which must
    // hold; the user move keeps new25.
    let start = Start::LeafBelow("new20");
    let cut = |paste_first| Step::UserMoveOf {
        block: "new25",
        to: "other-page",
        paste_first,
        start,
    };
    let delete_new25 = Step::DiskOf {
        block: "new25",
        waits: false,
        start,
    };
    for (label, take_out) in [
        ("deleted", delete_new25),
        ("cut first", cut(false)),
        ("pasted first", cut(true)),
    ] {
        reds.case(&format!("PUTBACK-NEW20 {label}"), || {
            let holding = || DRAWN.lock().unwrap().get(FREED_BY_TAKEOUT).copied();
            let before = holding().unwrap_or_default();
            let steps = a_line_deleted_after_its_new_line_went_out(take_out);
            on_a_fresh_rig_seeded(&steps, &PUTBACK_SEED)
                .unwrap_or_else(|e| panic!("fixed case PUTBACK-NEW20 {label}: {e}"));
            assert!(
                holding().unwrap_or_default() > before,
                "fixed case PUTBACK-NEW20 {label}: no deletion {FREED_BY_TAKEOUT}"
            );
        });
    }
    // The save of the old file races the write-back, so the copy is left behind
    // in some runs only.
    reds.case("e3red", || {
        let e3red = on_a_fresh_rig(&a_stale_file_of_a_page_holon_made_a_line());
        let kept = kept_exactly(&e3red, &E3RED_COPIES);
        assert!(e3red.is_ok() || kept, "fixed case e3red: {e3red:?}");
        eprintln!(
            "known reds of fixed case e3red (copy kept): {}",
            usize::from(kept)
        );
        if kept {
            note_known("user-save-keeps-the-old-page");
        }
    });
    reds.case("a_line_holon_moved_below_a_deleted_line", || {
        let ended =
            std::panic::catch_unwind(|| on_a_fresh_rig(&a_line_holon_moved_below_a_deleted_line()))
                .map_err(message_of);
        if ended.as_ref().is_err_and(|panic| *panic == gave_up_on_a()) {
            eprintln!("known red of {GIVES_UP_ON_A}: {}", gave_up_on_a());
            note_known(GIVES_UP_ON_A);
            return;
        }
        if let Err(e) = ended.unwrap_or_else(|panic| panic!("{panic}")) {
            let e = e.to_string();
            let cards = foundf_red_cards(&e).unwrap_or_else(|| {
                panic!("a red other than change-after-the-read or quarantine-lifted-at-rest: {e}")
            });
            for card in cards {
                eprintln!("known red of {card}: {e}");
                note_known(card);
            }
        }
    });
    reds.case(
        "a_line_holon_moved_between_the_decision_and_the_delete",
        || {
            known_red(
                "change-after-the-read",
                &format!(
                    "{DELETED_IN_THE_2050_WINDOW}: {:?}",
                    [DELETED_AFTER_THE_MOVE]
                ),
                on_a_fresh_rig(&a_line_holon_moved_between_the_decision_and_the_delete()),
            );
        },
    );
    reds.case("a_conflict_copy_beside_a_file", || {
        if let Err(e) = on_a_fresh_rig(&a_conflict_copy_beside_a_file()) {
            let e = e.to_string();
            let card = conflict_copy_red_card(&e).unwrap_or_else(|| {
                panic!(
                    "a red other than move-lost-to-an-overruled-edit or change-after-the-read: {e}"
                )
            });
            eprintln!("known red of {card}: {e}");
            note_known(card);
        }
    });
    reds.case("an_added_line_and_a_deleted_one", || {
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
    });
    reds.judge();
}

/// The cases whose end depends on which of two steps comes first. Each names
/// its two steps, which the rig does not put in order.
#[test]
#[ignore = "its end depends on the load: run it by name after a change of the org sync"]
fn cases_red_under_load_leave_only_orders_the_store_had() {
    let mut reds = Reds::default();
    for (case, which_first, steps) in [
        (
            "a_move_of_a_line_the_feed_does_not_have_yet",
            "Holon's read of the file, and the feed's delivery of the added line",
            a_move_of_a_line_the_feed_does_not_have_yet(),
        ),
        (
            "r4n",
            "the user's save, and Holon's write of the same file",
            an_edit_of_a_file_a_moved_subtree_left(false, false),
        ),
        (
            "w5",
            "the user's save, and Holon's write of the same file",
            an_edit_of_a_file_a_moved_subtree_left(true, true),
        ),
        (
            "foundd waits",
            "the user's save, and Holon's read of its own last write",
            a_deleted_line_holon_moved(true, None),
        ),
        (
            "a user move, cut first",
            "the user's two saves, and Holon's write of the move of b",
            a_user_move_after_a_holon_move(false),
        ),
        (
            "a user move, paste first",
            "the user's two saves, and Holon's write of the move of b",
            a_user_move_after_a_holon_move(true),
        ),
        (
            "a user move, cut first, b deleted after Holon wrote",
            "the save without b, and Holon's read of the file with a",
            a_deletion_of_a_line_holon_moved(false, false),
        ),
        (
            "a user move, paste first, b deleted after Holon wrote",
            "the save without b, and Holon's read of the file with a",
            a_deletion_of_a_line_holon_moved(true, false),
        ),
        (
            "a move out of a file, the lines added first",
            "the user's save, and Holon's write of the added lines",
            a_move_out_in_order(false),
        ),
    ] {
        reds.case(case, || {
            let Err(e) = on_a_fresh_rig(&steps) else {
                return;
            };
            let e = e.to_string();
            assert!(
                case == "r4n" && names_only(&e, &d_gone_with_its_move()),
                "{e}\ndepends on which comes first: {which_first}"
            );
            eprintln!("d went with the user's own deletion, in {case}: {e}");
        });
    }
    // Which comes first: the user's save, or Holon's write of the page's lines.
    reds.case("a_page_deleted_in_another_file_after_holon_moves", || {
        on_a_fresh_rig(&a_page_deleted_in_another_file_after_holon_moves())
            .unwrap_or_else(|e| panic!("{e}"));
    });
    reds.case(
        "a page deleted in another file, the delete before all Holon steps",
        || {
            let mut steps = a_page_deleted_in_another_file_after_holon_moves();
            steps.insert(1, Step::Settle);
            on_a_fresh_rig(&steps).unwrap_or_else(|e| panic!("{e}"));
        },
    );
    // Which comes first: the user's deletion of e in Notes.org, its last place,
    // or Holon's report of e as a copy there.
    reds.case("COPYLAST e", || {
        on_a_fresh_rig(&a_moved_in_line_deleted_after_holon_moves())
            .unwrap_or_else(|e| panic!("fixed case COPYLAST e: {e}"));
    });
    // Which comes first: the user's save, or Holon's write of the same file.
    reds.case("r4", || {
        let (r4, cleared) = on_a_fresh_rig_running(|errors| async move {
            let result = run(
                &an_edit_of_a_file_a_moved_subtree_left(false, true),
                &errors,
            )
            .await;
            let quarantines = errors.2.lock().unwrap();
            let refused: Vec<PathBuf> = quarantines.disclosed.values().cloned().collect();
            (result, (refused, quarantines.cleared.clone()))
        });
        let (refused, cleared) = cleared;
        let kept = kept_exactly(&r4, &R4_COPIES);
        let with_its_move = r4
            .as_ref()
            .is_err_and(|e| names_only(&e.to_string(), &d_gone_with_its_move()));
        assert!(r4.is_ok() || kept || with_its_move, "fixed case r4: {r4:?}");
        eprintln!(
            "known reds of fixed case r4 (copy kept): {}",
            usize::from(kept)
        );
        if kept {
            note_known("old-file-keeps-lines");
        }
        let refusal = refused.iter().any(|path| path.ends_with("Notes.org"));
        // The refusal depends on the order inside the write-back, which the rig
        // cannot force.
        eprintln!("fixed case r4: a slug refusal of Notes.org happened: {refusal}");
        assert!(
            !refusal || cleared.iter().any(|path| path.ends_with("Notes.org")),
            "fixed case r4: the slug refusal of Notes.org is not CLEARED: {cleared:?}"
        );
    });
    reds.judge();
}

/// Two known faults that do not depend on the load.
#[test]
fn a_move_beside_a_deletion_of_the_user_is_undone_in_its_known_form_only() {
    let mut reds = Reds::default();
    reds.case("a_move_while_the_user_deletes_lines", || {
        known_red(
            "change-after-the-read",
            &class_red(MOVED_BACK, &[B_MOVED_BACK]).unwrap(),
            on_a_fresh_rig(&a_move_while_the_user_deletes_lines()),
        );
    });
    reds.case("a_move_out_of_a_file_the_user_edits", || {
        if let Err(e) = on_a_fresh_rig(&a_move_out_of_a_file_the_user_edits()) {
            let e = e.to_string();
            let card = edited_file_red_card(&e)
                .unwrap_or_else(|| panic!("a red other than old-file-keeps-lines: {e}"));
            eprintln!("known red of {card}: {e}");
            note_known(card);
        }
    });
    reds.judge();
}

/// d is a page and becomes a line again. The user saves its old file with a
/// line that Holon cannot read, and then without that fault. Holon keeps its
/// line d and leaves the save in the old file; the one notice names that file
/// and the conflict copy of the save. A fixed case, because few random cases
/// hold these steps in this order.
#[test]
fn a_readable_save_after_an_unreadable_one_in_an_old_page_file_comes_to_rest() {
    const D: usize = 3;
    let toggles_d = || Step::Holon {
        before: 0,
        edits: vec![Edit::TogglePage { block: D }],
        split: false,
        fault: None,
    };
    let steps = [
        toggles_d(),
        Step::Settle,
        toggles_d(),
        // The first file is Notes/d.org.
        Step::Unreadable {
            file: 0,
            then: Then::SavesReadable,
            wait: 100,
        },
    ];
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        let end = run_on(&vault, &steps, &errors).await;
        report(&vault, &format!("the end: {end:?}"));
        assert!(kept_exactly(&end, &["d in d.org"]), "{end:?}");
        let d = EntityUri::block("d");
        let d_org = canonical(&vault.files()[&d]);
        let saved = std::fs::read_to_string(&d_org).unwrap();
        assert!(
            ids_in(&saved).contains(&EntityUri::block("by-user0")),
            "the old file lost the line of the user: {saved:?}"
        );
        let overrules = vault.conditions.overrules.lock().unwrap().clone();
        assert!(
            matches!(&overrules[..], [o] if holds_the_text(o, &d_org, &saved, &d)),
            "not one notice that names d.org and a copy of the save: {overrules:?}"
        );
        stop(&vault).await;
    });
}

/// The user saves a file that Holon cannot read, and does each [`Then`] after
/// it: a refused file stands beside its notice. One case for each member, so
/// not a PBT.
#[test]
fn a_save_that_holon_cannot_read_stands_beside_its_notice() {
    let mut reds = Reds::default();
    for then in [Then::Nothing, Then::SavesReadable, Then::Cuts(0)] {
        reds.case(&format!("{then:?}"), || {
            on_a_fresh_rig(&[Step::Unreadable {
                file: 0,
                then,
                wait: 100,
            }])
            .unwrap();
        });
    }
    reds.judge();
}

/// Prints one line per case, which `scripts/org-sync-series.py` reads.
#[test]
#[ignore = "red in most runs: `just org-sync-series <base>` compares its red cases with the ones of a base"]
fn drawn_steps_leave_only_orders_the_store_had() {
    let (drawn, red) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let mut runner = TestRunner::new(ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    runner
        .run(&prop::collection::vec(step(), 1..12), |steps| {
            let n = drawn.fetch_add(1, Ordering::SeqCst);
            let end = std::panic::catch_unwind(|| on_a_fresh_rig(&steps));
            let text = match end {
                Ok(Ok(())) => {
                    eprintln!("random case {n}: green");
                    return Ok(());
                }
                Ok(Err(e)) => e.to_string(),
                Err(p) => message_of(p),
            };
            red.fetch_add(1, Ordering::SeqCst);
            eprintln!("random case {n}: red: {}", text.replace('\n', " "));
            eprintln!("steps of random case {n}: {steps:?}");
            Ok(())
        })
        .unwrap();
    eprintln!("draws of random cases: {:?}", DRAWN.lock().unwrap());
    assert_eq!(red.into_inner(), 0, "red random cases");
}

/// Every page file and conflict copy below `root`.
fn files_and_copies(root: &Path) -> std::collections::BTreeSet<PathBuf> {
    let (pages, copies) = files_in(root);
    // Two files can state one page, and `files_in` then gives only one of them.
    let at_root = std::fs::read_dir(root).unwrap().map(|e| e.unwrap().path());
    at_root
        .filter(|path| path.is_file())
        .chain(pages.into_values())
        .chain(copies)
        .collect()
}

/// Prints the moment `at` and what the vault holds then: the store, each file
/// and conflict copy, the Intents, and every notice of the session.
fn report(vault: &Vault, at: &str) {
    eprintln!("=== {at}");
    for b in vault.store.blocks() {
        eprintln!(
            "store: {} under {} {:?}",
            b.id.id(),
            b.parent_id.id(),
            b.content
        );
    }
    let root = std::fs::canonicalize(vault.root.path()).unwrap();
    for file in files_and_copies(&root) {
        let text = std::fs::read_to_string(&file).unwrap();
        eprintln!("file {}:\n{text}", file.display());
    }
    eprintln!("Intents: {:?}", intents(&root));
    for heard in vault.conditions.heard.lock().unwrap().iter() {
        let Heard {
            notice,
            files,
            blocks,
            detail,
            ..
        } = heard;
        eprintln!("notice: {notice} files {files:?} blocks {blocks:?} {detail}");
    }
}

/// The known end after Holon moved f below the deleted d: d is gone, f is in
/// the store `below` d, no file states one of them, and no notice names one.
fn is_the_2050_orphan(
    d_in_store: bool,
    below: Option<&EntityUri>,
    in_a_file: bool,
    heard: &[Heard],
) -> bool {
    let named = heard.iter().any(|heard| {
        heard
            .detail
            .split(|c: char| !c.is_alphanumeric())
            .chain(heard.blocks.iter().map(String::as_str))
            .any(|word| ["d", "f"].contains(&word))
    });
    !d_in_store && below == Some(&EntityUri::block("d")) && !in_a_file && !named
}

/// Only the whole known end is accepted. Every combination of its parts and
/// their near misses, so not a PBT.
#[test]
fn only_an_unnamed_orphan_below_d_is_the_2050_end() {
    let heard = |blocks: &[&str], detail: &str| Heard {
        notice: "ingest_recovered",
        files: vec!["Notes.org".to_string()],
        blocks: blocks.iter().map(|id| id.to_string()).collect(),
        detail: detail.to_string(),
        copies: Vec::new(),
        at: Instant::now(),
    };
    let notices = [
        (false, heard(&[], "")),
        (false, heard(&["b"], "the feed holds b")),
        (true, heard(&["d"], "")),
        (true, heard(&["f"], "")),
        (true, heard(&[], "the block \"d\" is gone")),
        (true, heard(&[], "block:f has no parent")),
    ];
    let (d, notes) = (EntityUri::block("d"), page("Notes"));
    for d_in_store in [false, true] {
        for below in [None, Some(&d), Some(&notes)] {
            for in_a_file in [false, true] {
                for (names, notice) in &notices {
                    let known =
                        (d_in_store, below, in_a_file, *names) == (false, Some(&d), false, false);
                    let heard = [notices[0].1.clone(), notice.clone()];
                    assert_eq!(
                        is_the_2050_orphan(d_in_store, below, in_a_file, &heard),
                        known,
                        "d in the store {d_in_store}, f below {below:?}, in a file {in_a_file}, {notice:?}"
                    );
                }
            }
        }
    }
}

/// The user deletes d from Notes.org, and Holon moves f below d after the
/// ingest read the store for that delete and before it deletes d. Known red:
/// d is gone, f stays in the store below it, and nothing tells the user.
#[test]
fn a_block_holon_moved_below_a_line_after_the_ingest_read_the_store() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        let (d, f) = (EntityUri::block("d"), EntityUri::block("f"));
        let notes = vault.at("Notes.org");
        let text = std::fs::read_to_string(&notes).unwrap();
        *vault.store.move_after_read.lock().unwrap() = Some((f.clone(), d.clone()));
        let saved = Instant::now();
        std::fs::write(&notes, without_line(&text, "d")).unwrap();
        vault.rest_after_scans().await;
        report(&vault, "Holon moved f below d, which the user deleted");
        let forced = *vault.store.moved_after_read.lock().unwrap();
        let deleted = vault.store.deleted_at.lock().unwrap().get(&d).copied();
        let walks: Vec<Instant> = vault
            .store
            .reads
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, doc)| *doc == page("Notes"))
            .map(|(at, _)| *at)
            .collect();
        let after_save = |at: Instant| at.checked_duration_since(saved);
        let reached = matches!((forced, deleted), (Some((read, moved)), Some(deleted))
            if saved < read
                && moved < deleted
                && !walks.iter().any(|walk| moved < *walk && *walk < deleted));
        eprintln!(
            "R24 order reached: {reached}; after the save: read and move {:?}, delete of d {:?}, walks of Notes {:?}",
            forced.map(|(read, moved)| (after_save(read), after_save(moved))),
            deleted.and_then(after_save),
            walks.iter().map(|at| after_save(*at)).collect::<Vec<_>>()
        );
        let blocks = vault.store.blocks();
        let in_store = |id: &EntityUri| blocks.iter().any(|b| b.id == *id);
        let parent = blocks.iter().find(|b| b.id == f).map(|b| &b.parent_id);
        let held = vault.held_in_files();
        let heard = vault.conditions.heard.lock().unwrap().clone();
        let noticed: Vec<String> = heard.iter().map(|heard| format!("{heard:?}")).collect();
        eprintln!(
            "R24 d in the store {}, in a file {}; f in the store {}, in a file {}, below {parent:?}, without a parent {}; notices {noticed:?}",
            in_store(&d),
            held.contains(&d),
            in_store(&f),
            held.contains(&f),
            parent.is_some_and(|parent| !in_store(parent)),
        );
        assert!(
            reached,
            "RIG: the ingest did not delete d from a read before the move"
        );
        if [&d, &f].iter().all(|id| in_store(id) && held.contains(*id)) {
            return;
        }
        let on_disk = files_and_copies(&vault.root.path().canonicalize().unwrap());
        let in_a_file = [&d, &f].iter().any(|id| any_states(&on_disk, id));
        assert!(
            is_the_2050_orphan(in_store(&d), parent, in_a_file, &heard),
            "a red other than change-after-the-read after a delete from a read before Holon's move: read {:?}, move {:?} after the save; notices {noticed:?}",
            forced.and_then(|(read, _)| after_save(read)),
            forced.and_then(|(_, moved)| after_save(moved)),
        );
        eprintln!(
            "known red of change-after-the-read: d is gone and f is in the store below it, in no file"
        );
    });
}

/// The move of the line `line` below `to`, at the place `at` there.
fn move_line(blocks: &[Block], line: &str, to: &EntityUri, at: usize) -> Edit {
    let line = EntityUri::block(line);
    let mut lines: Vec<EntityUri> = blocks
        .iter()
        .filter(|b| !seeded(b))
        .map(|b| b.id.clone())
        .collect();
    lines.sort();
    let below_line = below(blocks, &line);
    let mut targets: Vec<EntityUri> = blocks
        .iter()
        .filter(|b| !below_line.contains(&b.id))
        .map(|b| b.id.clone())
        .collect();
    targets.sort();
    Edit::Move {
        block: lines.iter().position(|id| *id == line).unwrap(),
        to: targets.iter().position(|id| id == to).unwrap(),
        at,
    }
}

/// `text` with `suffix` after the content of `line`.
fn with_suffix(text: &str, line: &str, suffix: &str) -> String {
    let (start, heading) = line_text(text, &EntityUri::block(line));
    let first = heading.find('\n').unwrap();
    format!(
        "{}{}{suffix}{}",
        &text[..start],
        &heading[..first],
        &text[start + first..]
    )
}

fn by_the_user(text: &str, line: &str) -> String {
    with_suffix(text, line, " by the user")
}

fn b_changed_by_the_user(text: &str) -> String {
    with_suffix(text, "b", " changed by the user")
}

fn without_line(text: &str, line: &str) -> String {
    let (start, heading) = line_text(text, &EntityUri::block(line));
    format!("{}{}", &text[..start], &text[start + heading.len()..])
}

/// The user moves e into Notes.org and deletes it there, its last place, while
/// Holon still reports it as a copy. The judge gives the same verdict whether
/// the rig records the cut before or after Holon's read of the cut file. The
/// two orders are the whole list, so not a PBT.
#[test]
fn late_record_forced() {
    let judged = on_a_fresh_rig(&[Step::DeletedAtItsLastPlace { read_first: true }]);
    eprintln!("LATE73 forced verdict {judged:?}");
    judged.unwrap();
}

/// The user moves e into Notes.org and deletes it there, its last place, while
/// Holon still reports it as a copy. The judge gives the same verdict whether
/// the rig records the cut before or after Holon's read of the cut file. The
/// two orders are the whole list, so not a PBT.
#[test]
fn late_record_control() {
    let judged = on_a_fresh_rig(&[Step::DeletedAtItsLastPlace { read_first: false }]);
    eprintln!("LATE73 control verdict {judged:?}");
    judged.unwrap();
}

/// Holon has read Notes.org with the copy of e when the user deletes it there,
/// so Holon logs that copy after the deletion. The log line tells the user
/// nothing: only a notice does. A fixed case, not a PBT: the one order that the
/// hold of the read makes.
#[test]
fn a_log_line_of_a_read_before_the_deletion_reports_no_copy() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        let e = EntityUri::block("e");
        let (notes, other) = (vault.at("Notes.org"), vault.at("Other.org"));
        let pasted = line_text(&std::fs::read_to_string(&other).unwrap(), &e)
            .1
            .to_string();
        vault.store.pasted.lock().unwrap().insert(e.clone());
        vault.store.user_pastes(&e, &notes, &pasted);
        let paste = |old: &str| format!("{}\n{pasted}", old.trim_end_matches('\n'));
        vault.save_on_disk(&notes, paste, None).await;
        vault.settle().await;
        *vault.fs.last_cut.lock().unwrap() = LastCut::Armed {
            path: notes.clone(),
            line: e.clone(),
            shown: true,
            read_first: false,
        };
        vault
            .save_on_disk(&notes, b_changed_by_the_user, None)
            .await;
        vault
            .until(|| *vault.fs.last_cut.lock().unwrap() == LastCut::Read)
            .await;
        let deletion = vault
            .delete_picked(Pick::Id(&e), Some(&notes))
            .await
            .expect("e is a leaf of Notes.org");
        assert!(deletion.copy, "RIG: NOTREACHED: e is no reported copy");
        *vault.fs.last_cut.lock().unwrap() = LastCut::Off;
        vault.settle().await;
        assert!(
            vault.errors.copies_of(&e).contains(&notes),
            "RIG: NOTREACHED: no log line of the copy after the deletion"
        );
        let wrong = copies_kept_wrong(&vault, &[], &[deletion], &HashSet::new(), &HashMap::new());
        assert_eq!(wrong, Vec::<String>::new());
        stop(&vault).await;
    });
}

/// A notice reports a deleted copy again when Holon sends it after its read of
/// the deletion, or when no later notice ends it. All 96 inputs, so not a PBT.
#[test]
fn a_deleted_copy_is_reported_again_only_by_a_notice() {
    let (start, notes) = (Instant::now(), PathBuf::from("Notes.org"));
    let at = |ms: u64| start + Duration::from_millis(ms);
    let without = "#+ID: notes-page\n".to_string();
    let with = format!("{without}* x\n:PROPERTIES:\n:ID: x\n:END:\n");
    let text = |by, text: &str, began: u64| FileText {
        by,
        text: text.to_string(),
        change: 0,
        started: at(began),
        ended: at(began + 1),
        stayed: true,
    };
    // The file has no line x before the paste either.
    let up_to_the_save = || {
        vec![
            text(By::HolonRead, &without, 0),
            text(By::HolonRead, &with, 10),
            text(By::User, &without, 20),
        ]
    };
    let deletion = Deletion {
        copy: true,
        saved_at: at(20),
        ..a_plain_deletion("x", notes.clone(), &without)
    };
    let heard = |notice, line: &str, copies: &[&PathBuf], ms| Heard {
        notice,
        files: Vec::new(),
        blocks: vec![line.to_string()],
        detail: String::new(),
        copies: copies.iter().map(|path| path.to_path_buf()).collect(),
        at: at(ms),
    };
    let other = PathBuf::from("Other.org");
    for (sent, after_the_read) in [(12, false), (25, false), (35, true)] {
        for line in ["x", "y"] {
            for copy in [&notes, &other] {
                for ends in [false, true] {
                    for (read, saved_again) in
                        [(false, false), (false, true), (true, false), (true, true)]
                    {
                        let mut texts = up_to_the_save();
                        if read {
                            texts.push(text(By::HolonRead, &without, 30));
                        }
                        // A later save can leave the same text again.
                        if saved_again {
                            texts.push(text(By::User, &without, 50));
                            texts.push(text(By::HolonRead, &without, 60));
                        }
                        let mut all = vec![heard("block_in_two_files", line, &[copy], sent)];
                        if ends {
                            all.push(heard("block_in_one_file_again", line, &[], 40));
                        }
                        let of_the_copy = line == "x" && *copy == notes;
                        assert_eq!(
                            copy_reported_again(&deletion, &texts, &all),
                            of_the_copy && (!ends || (read && after_the_read)),
                            "sent at {sent}, of {line} in {copy:?}, ends {ends}, read {read}, \
                             saved again {saved_again}"
                        );
                    }
                }
            }
        }
    }
}

/// Only the user's own cut makes a deletion the last one: when Holon's write
/// took e out of Other.org, or overlaps the cut and ends after it, the demand
/// stays. Each case runs in every order in which the rig can record its calls,
/// so not a PBT.
#[test]
fn the_order_of_the_records_does_not_say_who_took_a_line_out() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        stop(&vault).await;
        let (notes, other) = (vault.at("Notes.org"), vault.at("Other.org"));
        let e = EntityUri::block("e");
        let text = std::fs::read_to_string(&other).unwrap();
        let without = without_line(&text, "e");
        std::fs::write(&other, &without).unwrap();
        let cut = (canonical(&other), e.clone());
        vault.store.cuts.lock().unwrap().insert(cut, false);
        let start = Instant::now();
        let call = |by, from, to, text: &str| FileText {
            by,
            text: text.to_string(),
            change: 0,
            started: start + Duration::from_millis(from),
            ended: start + Duration::from_millis(to),
            stayed: true,
        };
        use By::HolonRead as Read;
        use By::HolonReplace as Holon;
        use By::User;
        // The calls without e with their start and end, and whether the user
        // took e out.
        let cases = [
            (
                "the user, then Holon",
                [(User, 2, 3), (Read, 4, 5), (Holon, 6, 7)],
                true,
            ),
            (
                "a read inside the record of the cut",
                [(User, 2, 6), (Read, 4, 5), (Holon, 7, 8)],
                true,
            ),
            (
                "a read that begins before the cut and ends after it",
                [(Read, 2, 5), (User, 3, 4), (Holon, 6, 7)],
                true,
            ),
            (
                "Holon, then the user",
                [(Holon, 2, 3), (Read, 4, 5), (User, 6, 7)],
                false,
            ),
            (
                "Holon begins first and ends last",
                [(Holon, 2, 6), (User, 3, 4), (Read, 7, 8)],
                false,
            ),
            (
                "the user begins first, Holon ends last",
                [(User, 2, 5), (Holon, 3, 6), (Read, 7, 8)],
                false,
            ),
        ];
        for (case, calls, by_user) in cases {
            for order in [
                [0, 1, 2],
                [0, 2, 1],
                [1, 0, 2],
                [1, 2, 0],
                [2, 0, 1],
                [2, 1, 0],
            ] {
                let mut texts = vec![call(User, 0, 1, &text)];
                texts.extend(order.map(|n: usize| {
                    let (by, from, to) = calls[n];
                    call(by, from, to, &without)
                }));
                *vault.fs.texts.lock().unwrap() = HashMap::from([(canonical(&other), texts)]);
                let last = took_its_last_place(&vault.other_histories(&notes, &e));
                assert_eq!(last, by_user, "{case}, recorded as {order:?}");
            }
        }
    });
}

/// Holon moves `line` in the store. The feed gets it with the next delivery.
fn holon_moves(vault: &Vault, line: &str, to: &EntityUri, at: usize) {
    let edit = move_line(&vault.store.blocks(), line, to, at);
    assert_eq!(vault.store.edit(&edit), 1);
}

fn holon_moves_c_under_b(vault: &Vault) {
    holon_moves(vault, "c", &EntityUri::block("b"), 0);
}

/// The user writes `text` to `path`, and the watcher reports it as `kind`.
fn user_writes(vault: &Vault, path: &Path, text: &str, kind: FileChangeKind) {
    std::fs::write(path, text).unwrap();
    vault.saves.send(path.to_path_buf(), kind).unwrap();
}

async fn stop(vault: &Vault) {
    vault
        .shutdown
        .shutdown(Duration::from_secs(10))
        .await
        .expect("the session stops");
}

/// A session on what `stopped` left.
async fn start_again(errors: &Errors, stopped: &Vault) -> Vault {
    let left = (
        stopped.root.clone(),
        stopped.store.world.clone(),
        stopped.store.files.clone(),
    );
    Vault::boot_on(errors, Some(left)).await
}

/// [`start_again`], and a file may bring back each block that `stopped` held.
async fn start_again_with_returns(errors: &Errors, stopped: &Vault) -> Vault {
    let again = start_again(errors, stopped).await;
    again.store.recreate.store(true, Ordering::SeqCst);
    let ever = stopped.store.ever.lock().unwrap().clone();
    again.store.ever.lock().unwrap().extend(ever);
    again.rest_after_scans().await;
    again
}

async fn start_from(errors: &Errors, copy: StopCopy) -> Vault {
    Vault::boot_on(errors, Some((Arc::new(copy.root), copy.world, copy.files))).await
}

fn content_of(vault: &Vault, line: &str) -> Option<String> {
    let block = vault.store.world.block(&EntityUri::block(line));
    block.map(|b| b.content)
}

/// The numbers of conflict copies, of notices for a line that Holon changed
/// after the user's deletion, and of overrules.
fn conflicts(vault: &Vault) -> (usize, usize, usize) {
    (
        files_in(vault.root.path()).1.len(),
        vault.conditions.named.lock().unwrap().len(),
        vault.conditions.overrules.lock().unwrap().len(),
    )
}

/// Holds each ingest of `path` from the read-back of the armed save on.
fn hold_the_ingest(vault: &Vault, path: &Path) {
    *vault.fs.stop_after_read_back.lock().unwrap() = Some(HeldReads {
        file: canonical(path),
        saved: None,
        read_back: false,
        failed: None,
    });
}

fn release_the_ingest(vault: &Vault) {
    vault.fs.stop_after_read_back.lock().unwrap().take();
}

/// Waits until Holon tried to read the held file after it read the save back.
async fn ingest_held(vault: &Vault) {
    let waited = Instant::now();
    while vault
        .fs
        .stop_after_read_back
        .lock()
        .unwrap()
        .as_ref()
        .is_none_or(|held| held.failed.is_none())
    {
        assert!(
            waited.elapsed() < Duration::from_secs(20),
            "RIG: no read of the file after the read-back of the save"
        );
        vault.tick().await;
    }
}

/// Waits until Holon handled the event of the save, whose read of the held file
/// failed. The first failed read can be one that Holon makes to end its write,
/// before it takes the event.
async fn save_event_held(vault: &Vault) {
    let handled = vault.saves.seq.load(Ordering::SeqCst);
    let waited = Instant::now();
    while vault.idle.processed_change_seq() < handled {
        assert!(
            waited.elapsed() < Duration::from_secs(20),
            "RIG: Holon does not handle the event of the save"
        );
        vault.tick().await;
    }
    let held = vault.fs.stop_after_read_back.lock().unwrap();
    assert!(
        held.as_ref().is_some_and(HeldReads::failed_in_a_later_pass),
        "RIG: Holon handled the event of the save without a read of the file"
    );
}

/// Holon moves `line` below `to`, the user saves `edit` over Holon's write of
/// `path`, and the ingest of the save is held, so the write stays open. The
/// text that Holon wrote, and the text that the user saved.
async fn open_write_at(
    vault: &Vault,
    path: &Path,
    edit: fn(&str) -> String,
    (line, to, at): (&str, &EntityUri, usize),
) -> (String, String) {
    vault.arm_edit_inside_write(path, edit);
    hold_the_ingest(vault, path);
    holon_moves(vault, line, to, at);
    vault.store.deliver();
    ingest_held(vault).await;
    let landed = vault.fs.edited_inside.lock().unwrap().clone();
    landed.expect("RIG: the save landed inside Holon's write")
}

/// An open write at Notes.org: Holon moved c under b, and the user saved a over
/// it. The text that Holon wrote.
async fn open_write_on_notes(vault: &Vault) -> String {
    let notes = vault.at("Notes.org");
    let c_under_b = ("c", &EntityUri::block("b"), 0);
    let (holons_text, _) =
        open_write_at(vault, &notes, |text| by_the_user(text, "a"), c_under_b).await;
    holons_text
}

fn user_deletes_notes(vault: &Vault) {
    let notes = vault.at("Notes.org");
    std::fs::remove_file(&notes).unwrap();
    vault.saves.send(notes, FileChangeKind::Remove).unwrap();
}

/// The user deletes Notes.org, and the page leaves the store.
async fn notes_leaves_the_store(vault: &Vault) {
    user_deletes_notes(vault);
    let waited = Instant::now();
    while vault.store.world.block(&page("Notes")).is_some() {
        assert!(
            waited.elapsed() < Duration::from_secs(20),
            "RIG: the page stays in the store after its file was deleted"
        );
        vault.tick().await;
    }
}

/// The user renames `from` to `to` while the poll gate is closed. A held ingest
/// goes on only when the watcher knows of the rename.
async fn user_renames_before_a_poll(vault: &Vault, from: &Path, to: &Path) {
    {
        let mut held = vault.fs.stop_after_read_back.lock().unwrap();
        std::fs::rename(from, to).unwrap();
        let from = from.to_path_buf();
        vault
            .saves
            .send(to.to_path_buf(), FileChangeKind::Rename { from })
            .unwrap();
        held.take();
    }
    vault.open_poll_gate_after_events().await;
}

/// What a case left: each line as `c under b "c"`, in the store sorted, in each
/// page file and each conflict copy in the order of the file; and each notice
/// of a conflict with its line.
#[derive(Debug, PartialEq)]
struct End {
    store: Vec<String>,
    files: Vec<(String, Vec<String>)>,
    copies: Vec<Vec<String>>,
    notices: Vec<String>,
}

/// The end with `notes` in the store and in Notes.org, and Other.org as at the
/// boot.
fn end_with(notes: &[&str], copies: &[&[&str]], notices: &[&str]) -> End {
    let owned = |lines: &[&str]| -> Vec<String> { lines.iter().map(|l| l.to_string()).collect() };
    let (notes, other) = (
        owned(notes),
        owned(&["e under other-page \"e\"", "f under other-page \"f\""]),
    );
    let mut store = [notes.clone(), other.clone()].concat();
    store.sort();
    End {
        store,
        files: vec![("Notes.org".into(), notes), ("Other.org".into(), other)],
        copies: copies.iter().map(|copy| owned(copy)).collect(),
        notices: owned(notices),
    }
}

/// The lines `text` states, each with its place and its content.
fn stated_lines(text: &str) -> Vec<String> {
    groups_in(text)
        .iter()
        .flat_map(|(parent, lines)| lines.iter().map(move |line| (parent, line)))
        .map(|(parent, line)| {
            let (_, heading) = line_text(text, line);
            let content = heading.lines().next().unwrap().trim_start_matches('*');
            format!("{} under {} {:?}", line.id(), parent.id(), content.trim())
        })
        .collect()
}

/// Fails unless the case left exactly `want`.
fn assert_left(vault: &Vault, want: &End) {
    let (pages, copies) = files_in(vault.root.path());
    let read = |file: &PathBuf| std::fs::read_to_string(file).unwrap();
    let mut store: Vec<String> = vault
        .store
        .blocks()
        .iter()
        .filter(|b| !b.is_page())
        .map(|b| format!("{} under {} {:?}", b.id.id(), b.parent_id.id(), b.content))
        .collect();
    store.sort();
    let mut files: Vec<(String, Vec<String>)> = pages
        .values()
        .map(|file| {
            let name = file.file_name().unwrap().to_string_lossy().into_owned();
            (name, stated_lines(&read(file)))
        })
        .collect();
    files.sort();
    let named = vault.conditions.named.lock().unwrap().clone();
    let overrules = vault.conditions.overrules.lock().unwrap().clone();
    let of_a_named_line = named.iter().map(|(kind, id)| format!("{} {kind}", id.id()));
    let of_an_overrule = overrules.iter().map(|o| {
        let headings: Vec<&str> = o.text.lines().filter(|l| l.starts_with('*')).collect();
        let copy = copies.iter().any(|c| *c == canonical(&o.copy));
        format!("{} {:?} {headings:?}, copy: {copy}", o.id.id(), o.change)
    });
    let end = End {
        store,
        files,
        copies: copies.iter().map(|c| stated_lines(&read(c))).collect(),
        notices: of_a_named_line.chain(of_an_overrule).collect(),
    };
    assert!(
        end == *want,
        "another end\n  is:   {end:?}\n  want: {want:?}"
    );
}

/// Holon moves c under b, and the user reads Holon's text and saves `edit` of
/// it before Holon reads its write back. `pasted` are the new lines of `edit`.
fn a_save_over_holons_write_leaves(
    pasted: &'static [&'static str],
    edit: fn(&str) -> String,
    want: End,
) {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        let pasted = pasted.iter().map(|id| EntityUri::block(id));
        vault.store.pasted.lock().unwrap().extend(pasted);
        vault.arm_edit_inside_write(&vault.at("Notes.org"), edit);
        holon_moves_c_under_b(&vault);
        vault.store.deliver();
        let (read, saved) = vault.edited_inside_write().await;
        vault.rest_after_scans().await;
        report(
            &vault,
            &format!("the user read {read:?} and saved {saved:?}"),
        );
        assert_left(&vault, &want);
    });
}

/// Notes after Holon moved c under b.
const C_UNDER_B: [&str; 4] = [
    "a under notes-page \"a\"",
    "b under notes-page \"b\"",
    "d under notes-page \"d\"",
    "c under b \"c\"",
];

#[test]
fn a_deletion_of_a_line_holon_moved_is_undone_with_a_notice() {
    let notice = ["c deleted_block_changed_in_holon"];
    let want = end_with(&C_UNDER_B, &[], &notice);
    a_save_over_holons_write_leaves(&[], |text| without_line(text, "c"), want);
}

#[test]
fn a_line_added_over_holons_write_stays() {
    let notes = [
        "a under notes-page \"a\"",
        "b under notes-page \"b\"",
        "d under notes-page \"d\"",
        "x under notes-page \"x\"",
        "c under b \"c\"",
    ];
    let adds_x = |text: &str| format!("{text}* x\n:PROPERTIES:\n:ID: x\n:END:\n");
    a_save_over_holons_write_leaves(&["x"], adds_x, end_with(&notes, &[], &[]));
}

#[test]
fn a_changed_text_of_a_line_holon_moved_stays_at_its_new_place() {
    let notes = [
        "a under notes-page \"a\"",
        "b under notes-page \"b\"",
        "d under notes-page \"d\"",
        "c under b \"c edited\"",
    ];
    let edits_c = |text: &str| with_suffix(text, "c", " edited");
    a_save_over_holons_write_leaves(&[], edits_c, end_with(&notes, &[], &[]));
}

#[test]
fn a_move_against_a_move_of_holon_is_kept_in_a_copy_with_a_notice() {
    let users_save: &[&str] = &[
        "a under notes-page \"a\"",
        "b under notes-page \"b\"",
        "d under notes-page \"d\"",
        "c under d \"c\"",
    ];
    let want = end_with(
        &C_UNDER_B,
        &[users_save],
        &[r#"c Some(Edited { fields: ["place (in the file: under \"d\")"] }) ["* c"], copy: true"#],
    );
    let moves_c = |text: &str| {
        let left = without_line(text, "c");
        let (start, heading) = line_text(&left, &EntityUri::block("d"));
        let (before, after) = left.split_at(start + heading.len());
        let level = heading.chars().take_while(|c| *c == '*').count();
        let newline = if before.ends_with('\n') { "" } else { "\n" };
        let stars = "*".repeat(level + 1);
        format!("{before}{newline}{stars} c\n:PROPERTIES:\n:ID: c\n:END:\n{after}")
    };
    a_save_over_holons_write_leaves(&[], moves_c, want);
}

/// The user deletes c from a text that Holon wrote before it moved c.
#[test]
fn a_deletion_from_a_text_before_holons_move_is_undone_with_a_notice() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        let c = EntityUri::block("c");
        let leaves = vault.leaves(None).unwrap();
        let nth = leaves.iter().position(|(_, l)| *l == c).unwrap();
        let (line, _) = vault.arm_save_inside_write(nth).expect("a leaf line");
        assert_eq!(line, c);
        holon_moves_c_under_b(&vault);
        vault.store.deliver();
        let deletion = vault.saved_inside_write().await.expect("the save landed");
        vault.rest_after_scans().await;
        report(&vault, &format!("the user saved {:?}", deletion.left));
        let notice = ["c deleted_block_changed_in_holon"];
        assert_left(&vault, &end_with(&C_UNDER_B, &[], &notice));
    });
}

/// Right after the armed save, before the watcher hears of it, Holon moves d
/// back to its old place, the end of Notes.
fn holon_moves_d_back_after_the_save(vault: &Vault) {
    *vault.fs.holon_after_save.lock().unwrap() =
        Some(|blocks| move_line(blocks, "d", &page("Notes"), 3));
}

fn assert_d_moved_back(vault: &Vault) {
    assert!(
        vault.fs.holon_after_save.lock().unwrap().is_none(),
        "RIG: Holon did not move d back after the save"
    );
}

#[test]
fn a_deleted_line_that_holon_moved_away_and_back_stays_deleted() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        vault.arm_edit_inside_write(&vault.at("Notes.org"), |text| without_line(text, "d"));
        holon_moves_d_back_after_the_save(&vault);
        holon_moves(&vault, "d", &EntityUri::block("b"), 0);
        vault.store.deliver();
        let (read, saved) = vault.edited_inside_write().await;
        assert_d_moved_back(&vault);
        vault.rest_after_scans().await;
        report(
            &vault,
            &format!("the user read {read:?} and saved {saved:?}"),
        );
        let notes = [
            "a under notes-page \"a\"",
            "b under notes-page \"b\"",
            "c under notes-page \"c\"",
        ];
        assert_left(&vault, &end_with(&notes, &[], &[]));
    });
}

/// Holon changes the content of `line` in the store.
fn holon_changes(vault: &Vault, line: &EntityUri, content: &str) {
    let _turn = vault.store.turn.lock().unwrap();
    vault.store.touch(&vault.store.blocks(), line);
    vault.store.change(line, |blocks| {
        blocks.iter_mut().find(|b| b.id == *line).unwrap().content = content.to_string();
    });
}

/// Taken from the arming of a render hold to its release: the process has one
/// hold for all tests of this binary.
static RENDER_HOLD_TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A file a.org that Holon left stale: a is a page with b below it, Holon
/// changes b while the render of a.org is held, makes a a line, and lets the
/// render go on. The vault at rest of the write-back, and the path of a.org.
async fn a_stale_page_file(errors: &Errors) -> (Vault, PathBuf) {
    use holon_filesystem::crash_injection;
    let vault = Vault::boot(errors).await;
    vault.settle().await;
    let (a, b) = (EntityUri::block("a"), EntityUri::block("b"));
    let b_below_a = move_line(&vault.store.blocks(), "b", &a, 0);
    assert_eq!(vault.store.edit(&b_below_a), 1);
    let toggle = Edit::TogglePage { block: 0 };
    assert_eq!(vault.store.edit(&toggle), 1);
    assert!(vault.store.world.block(&a).unwrap().is_page());
    vault.store.deliver();
    vault.settle().await;
    let a_org = vault.files()[&a].clone();
    let turn = RENDER_HOLD_TURN.lock().await;
    crash_injection::hold_next_render(std::fs::canonicalize(&a_org).unwrap());
    holon_changes(&vault, &b, "b in holon");
    vault.store.deliver();
    let began = Instant::now();
    while !crash_injection::render_held() && began.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let held = crash_injection::render_held();
    assert!(held, "RIG: the render of a.org was not held, no verdict");
    assert_eq!(vault.store.edit(&toggle), 1);
    assert!(!vault.store.world.block(&a).unwrap().is_page());
    vault.store.deliver();
    crash_injection::release_render();
    drop(turn);
    vault.settle().await;
    (vault, a_org)
}

/// The end with b as `holon` in the store and in Notes.org, the user's b in the
/// stale a.org and in one copy, and one notice.
fn end_with_a_stale_page_file(holon: &str) -> End {
    let b = format!("b under a {holon:?}");
    let notes = [
        "a under notes-page \"a\"",
        "c under notes-page \"c\"",
        "d under notes-page \"d\"",
        &b,
    ];
    let users: &[&str] = &["b under a \"b in holon by the user\""];
    let notice = r#"a Some(Moved) ["* b in holon by the user"], copy: true"#;
    let mut end = end_with(&notes, &[users], &[notice]);
    end.files.push(("a.org".into(), vec![users[0].to_string()]));
    end
}

#[test]
fn an_edit_of_a_stale_page_file_against_a_change_of_holon_is_kept_in_a_copy() {
    on_a_fresh_rig_running(|errors| async move {
        let (vault, a_org) = a_stale_page_file(&errors).await;
        holon_changes(&vault, &EntityUri::block("b"), "b in holon again");
        vault.store.deliver();
        vault.settle().await;
        vault
            .save_on_disk(&a_org, |text| by_the_user(text, "b"), None)
            .await;
        vault.settle().await;
        vault.rest_after_scans().await;
        vault.settle().await;
        report(&vault, "the user changed b in the stale a.org");
        assert_left(&vault, &end_with_a_stale_page_file("b in holon again"));
    });
}

#[test]
fn an_edit_of_a_stale_page_file_is_kept_in_a_copy() {
    on_a_fresh_rig_running(|errors| async move {
        let (vault, a_org) = a_stale_page_file(&errors).await;
        vault
            .save_on_disk(&a_org, |text| by_the_user(text, "b"), None)
            .await;
        vault.settle().await;
        vault.rest_after_scans().await;
        vault.settle().await;
        report(&vault, "the user changed b in the stale a.org");
        assert_left(&vault, &end_with_a_stale_page_file("b in holon"));
    });
}

/// What comes after b is a page again.
#[derive(Debug, Clone, Copy)]
enum ThenComes {
    HolonAddsALine,
    SameTextSaved,
    AnotherLineSaved,
    Restart,
}

/// The number at which `pick` gives the block `id`.
fn nth_for(blocks: &[Block], id: &EntityUri, pick: impl Fn(usize) -> Option<Block>) -> usize {
    (0..blocks.len())
        .find(|n| pick(*n).is_some_and(|b| b.id == *id))
        .unwrap_or_else(|| panic!("RIG: no edit picks {}", id.id()))
}

/// b is a page with its file. Holon makes b a line, the user moves e from
/// Other.org into b.org, Holon refuses b.org and takes the cut, and b is a page
/// again. Then e is in the store, in b.org and in the copy, and stays there
/// over `next`.
fn a_line_pasted_into_a_refused_page_file_stays(next: ThenComes) {
    on_a_fresh_rig_running(move |errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        let (b, e) = (EntityUri::block("b"), EntityUri::block("e"));
        let toggle_b = || {
            let blocks = vault.store.blocks();
            let toggle = |block| Edit::TogglePage { block };
            let block = nth_for(&blocks, &b, |n| picked(&blocks, &toggle(n)));
            assert_eq!(vault.store.edit(&toggle(block)), 1);
        };
        let add_below_b = || {
            let blocks = vault.store.blocks();
            let parent = nth_for(&blocks, &b, |n| nth_fitting(&blocks, n, &|_| true));
            assert_eq!(vault.store.edit(&Edit::Add { parent, at: 0 }), 1);
        };
        vault.store.move_as_holon(&b, &page("Other"));
        toggle_b();
        add_below_b();
        vault.store.deliver();
        vault.settle().await;
        vault.rest().await;
        let (b_org, other) = (vault.files()[&b].clone(), vault.at("Other.org"));
        let text = std::fs::read_to_string(&other).unwrap();
        let heading = line_text(&text, &e).1.to_string();

        toggle_b();
        vault.store.pasted.lock().unwrap().insert(e.clone());
        vault.store.user_pastes(&e, &b_org, &heading);
        let paste = |text: &str| format!("{}\n{heading}", text.trim_end_matches('\n'));
        vault.save_on_disk(&b_org, paste, None).await;
        vault
            .until(|| {
                let overrules = vault.conditions.overrules.lock().unwrap();
                overrules.iter().any(|o| o.as_line && o.id == b)
            })
            .await;
        vault
            .save_on_disk(&other, |text| without_line(text, "e"), Some(&e))
            .await;
        vault.until(|| vault.store.world.block(&e).is_none()).await;
        toggle_b();
        vault.store.deliver();
        vault.settle().await;
        vault.rest_after_scans().await;

        let holds = |file: &Path| ids_in(&std::fs::read_to_string(file).unwrap()).contains(&e);
        let copy = vault.conditions.overrules.lock().unwrap()[0].copy.clone();
        let stands = |vault: &Vault, when: &str| {
            assert!(vault.store.world.block(&b).unwrap().is_page());
            let came = vault.store.world.block(&e).map(|e| e.parent_id);
            assert_eq!(came, Some(b.clone()), "{when}: the store holds e below b");
            assert!(
                holds(&b_org) && holds(&copy),
                "{when}: a file lost the pasted line"
            );
            let (wrong, stale, _) = vault.wrong_files(&vault.kept_copies());
            assert!(
                wrong.is_empty() && stale.is_empty(),
                "{when}: {wrong:?} {stale:?}"
            );
        };
        stands(&vault, "b is a page again");

        let vault = match next {
            ThenComes::HolonAddsALine => {
                add_below_b();
                vault.store.deliver();
                vault
            }
            ThenComes::SameTextSaved => {
                vault.save_on_disk(&b_org, str::to_string, None).await;
                vault
            }
            ThenComes::AnotherLineSaved => {
                let change = |text: &str| text.replacen("* new", "* changed new", 1);
                vault.save_on_disk(&b_org, change, None).await;
                vault
            }
            ThenComes::Restart => {
                stop(&vault).await;
                start_again(&errors, &vault).await
            }
        };
        vault.settle().await;
        vault.rest_after_scans().await;
        report(&vault, &format!("after {next:?}"));
        stands(&vault, &format!("after {next:?}"));
    });
}

// Each test forces one order of events, so none is a PBT.
#[test]
fn a_line_pasted_into_a_refused_page_file_stays_over_holons_next_write() {
    a_line_pasted_into_a_refused_page_file_stays(ThenComes::HolonAddsALine);
}

#[test]
fn a_line_pasted_into_a_refused_page_file_stays_over_the_next_save() {
    a_line_pasted_into_a_refused_page_file_stays(ThenComes::SameTextSaved);
}

#[test]
fn a_line_pasted_into_a_refused_page_file_stays_over_a_save_of_another_line() {
    a_line_pasted_into_a_refused_page_file_stays(ThenComes::AnotherLineSaved);
}

#[test]
fn a_line_pasted_into_a_refused_page_file_stays_over_a_restart() {
    a_line_pasted_into_a_refused_page_file_stays(ThenComes::Restart);
}

/// Why the old file of e does not hold a line that Holon has below e.
#[derive(Debug, Clone, Copy)]
enum NotInTheOldFile {
    /// Holon added the line when e was no page any more.
    NeverWasThere,
    /// Holon wrote the line into the file, and wrote the file without it when
    /// it moved the line out. The line came back when e was no page any more.
    WrittenOutByHolon,
}

/// e is a page with its file, and Holon makes e a line. The user saves another
/// line of the old file, Holon refuses the save, and e is a page again. The
/// line that the file misses for the reason `why` is in Holon and in the file.
fn a_line_the_user_did_not_delete_stays(why: NotInTheOldFile, restart: bool) {
    on_a_fresh_rig_running(move |errors| async move {
        let mut vault = Vault::boot(&errors).await;
        vault.settle().await;
        let (e, f) = (EntityUri::block("e"), EntityUri::block("f"));
        let toggle_e = |vault: &Vault| {
            let blocks = vault.store.blocks();
            let toggle = |block| Edit::TogglePage { block };
            let block = nth_for(&blocks, &e, |n| picked(&blocks, &toggle(n)));
            assert_eq!(vault.store.edit(&toggle(block)), 1);
            vault.store.deliver();
        };
        let add_below_e = |vault: &Vault| {
            let blocks = vault.store.blocks();
            let parent = nth_for(&blocks, &e, |n| nth_fitting(&blocks, n, &|_| true));
            assert_eq!(vault.store.edit(&Edit::Add { parent, at: 0 }), 1);
            vault.store.deliver();
            vault.store.adds.lock().unwrap().last().unwrap().clone()
        };
        let holds = |file: &Path, line: &EntityUri| {
            ids_in(&std::fs::read_to_string(file).unwrap()).contains(line)
        };
        let from = vault.store.world.block(&f).unwrap().parent_id;
        toggle_e(&vault);
        let saved = add_below_e(&vault);
        vault.settle().await;
        let e_org = vault.files()[&e].clone();
        if matches!(why, NotInTheOldFile::WrittenOutByHolon) {
            vault.store.move_as_holon(&f, &e);
            vault.settle().await;
            assert!(holds(&e_org, &f), "RIG: Holon did not write f into e.org");
            vault.store.move_as_holon(&f, &from);
            vault.settle().await;
        }
        toggle_e(&vault);
        vault.settle().await;
        let line = match why {
            NotInTheOldFile::NeverWasThere => add_below_e(&vault),
            NotInTheOldFile::WrittenOutByHolon => {
                vault.store.move_as_holon(&f, &e);
                f.clone()
            }
        };
        vault.settle().await;
        assert!(!holds(&e_org, &line), "RIG: the old file holds the line");
        vault
            .save_on_disk(&e_org, |text| by_the_user(text, saved.id()), None)
            .await;
        vault
            .until(|| {
                let overrules = vault.conditions.overrules.lock().unwrap();
                overrules.iter().any(|o| o.as_line && o.id == e)
            })
            .await;
        vault.settle().await;
        if restart {
            stop(&vault).await;
            vault = start_again(&errors, &vault).await;
            vault.settle().await;
        }
        toggle_e(&vault);
        vault.settle().await;
        vault.rest_after_scans().await;
        report(&vault, &format!("{why:?}, restart {restart}"));
        let below = vault.store.world.block(&line).map(|line| line.parent_id);
        assert_eq!(below, Some(e.clone()), "the store holds the line below e");
        assert!(holds(&e_org, &line), "the file of e does not hold the line");
        let (wrong, stale, _) = vault.wrong_files(&vault.kept_copies());
        assert!(wrong.is_empty() && stale.is_empty(), "{wrong:?} {stale:?}");
    });
}

// Fixed cases, not PBTs: each needs one order of moves, page toggles and the
// user's save.
#[test]
fn a_line_the_old_file_never_had_stays_when_the_line_is_a_page_again() {
    a_line_the_user_did_not_delete_stays(NotInTheOldFile::NeverWasThere, false);
    a_line_the_user_did_not_delete_stays(NotInTheOldFile::NeverWasThere, true);
}

#[test]
fn a_line_holon_wrote_out_of_the_old_file_stays_when_the_line_is_a_page_again() {
    a_line_the_user_did_not_delete_stays(NotInTheOldFile::WrittenOutByHolon, false);
    a_line_the_user_did_not_delete_stays(NotInTheOldFile::WrittenOutByHolon, true);
}

/// The user deletes d from a text that still holds it, so Holon's write finds a
/// changed file and writes nothing. No text without d was ever Holon's.
#[test]
fn a_deletion_from_the_old_text_stays_when_holon_wrote_nothing() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        vault.arm_edit_inside_write(&vault.at("Notes.org"), |text| without_line(text, "d"));
        vault.fs.save_before_write.store(true, Ordering::SeqCst);
        holon_moves_d_back_after_the_save(&vault);
        holon_moves(&vault, "d", &page("Other"), 0);
        vault.store.deliver();
        let (read, saved) = vault.edited_inside_write().await;
        let kept = vault.fs.save_kept_at.lock().unwrap().take();
        let kept = kept.expect("RIG: Holon's write found the save and wrote nothing");
        let back = vault.fs.after_save_at.lock().unwrap().take();
        let back = back.expect("RIG: Holon moved d back");
        let reads: Vec<Instant> = vault
            .store
            .reads
            .lock()
            .unwrap()
            .iter()
            .filter(|(at, doc)| *doc == page("Notes") && *at >= kept)
            .map(|(at, _)| *at)
            .collect();
        assert!(
            !reads.is_empty() && reads.iter().all(|at| *at > back),
            "RIG: Holon read the store before d was back"
        );
        vault.rest_after_scans().await;
        report(
            &vault,
            &format!("the user read {read:?} and saved {saved:?}"),
        );
        let notes = [
            "a under notes-page \"a\"",
            "b under notes-page \"b\"",
            "c under notes-page \"c\"",
        ];
        assert_left(&vault, &end_with(&notes, &[], &[]));
    });
}

/// The user's change of a in a text of Holon that does not hold d.
fn a_by_the_user_without_d(text: &str) -> String {
    assert!(
        !groups_in(text)
            .iter()
            .any(|(p, l)| p.id() == "d" || l.iter().any(|l| l.id() == "d")),
        "RIG: Holon's Notes.org at the hold still holds d"
    );
    by_the_user(text, "a")
}

/// Holon moves d to Other.org and back. The user reads Notes.org without d and
/// never deleted d.
#[test]
fn a_line_holon_moved_away_and_back_stays_when_the_user_changes_another() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        vault.arm_edit_inside_write(&vault.at("Notes.org"), a_by_the_user_without_d);
        holon_moves_d_back_after_the_save(&vault);
        holon_moves(&vault, "d", &page("Other"), 0);
        vault.store.deliver();
        let (read, saved) = vault.edited_inside_write().await;
        assert_d_moved_back(&vault);
        vault.rest_after_scans().await;
        report(
            &vault,
            &format!("the user read {read:?} and saved {saved:?}"),
        );
        let notes = [
            "a under notes-page \"a by the user\"",
            "b under notes-page \"b\"",
            "c under notes-page \"c\"",
            "d under notes-page \"d\"",
        ];
        assert_left(&vault, &end_with(&notes, &[], &[]));
    });
}

/// Holon moves d to Other.org and writes Notes.org without d. The write lands
/// and returns an error, as `replace_via_temp` does when the sync of the folder
/// fails. The user saves a over Holon's text, and Holon moves d back. The
/// ingest is held.
async fn a_save_after_an_unclear_write(vault: &Vault) -> (String, String) {
    let notes = vault.at("Notes.org");
    *vault.fs.write_loses_its_answer.lock().unwrap() = Some((canonical(&notes), false));
    holon_moves_d_back_after_the_save(vault);
    let d_away = ("d", &page("Other"), 0);
    let texts = open_write_at(vault, &notes, a_by_the_user_without_d, d_away).await;
    assert!(
        vault.fs.write_loses_its_answer.lock().unwrap().is_none(),
        "RIG: no save landed after a lost answer, no verdict"
    );
    assert_d_moved_back(vault);
    assert_the_write_of_notes_is_open(vault);
    texts
}

fn assert_the_write_of_notes_is_open(vault: &Vault) {
    let of_notes = format!(
        "{}.intent",
        holon_filesystem::base_sidecar::BaseSidecars::hash(
            &EntityUri::file("Notes.org").to_string()
        )
    );
    assert!(
        intents(vault.root.path()).contains(&of_notes),
        "RIG: the write of Notes.org was not open any more, no verdict"
    );
}

/// The end of [`a_save_after_an_unclear_write`]: the user's a and Holon's d.
fn end_after_an_unclear_write() -> End {
    let notes = [
        "a under notes-page \"a by the user\"",
        "b under notes-page \"b\"",
        "c under notes-page \"c\"",
        "d under notes-page \"d\"",
    ];
    end_with(&notes, &[], &[])
}

#[test]
fn a_line_holon_moved_away_and_back_stays_after_an_unclear_write_error() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        let (read, saved) = a_save_after_an_unclear_write(&vault).await;
        release_the_ingest(&vault);
        vault.rest_after_scans().await;
        report(
            &vault,
            &format!("the user read {read:?} and saved {saved:?}"),
        );
        assert_left(&vault, &end_after_an_unclear_write());
    });
}

#[test]
fn a_line_holon_moved_away_and_back_stays_after_an_unclear_write_error_and_a_rename() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        let (notes, moved) = (vault.at("Notes.org"), vault.at("Renamed.org"));
        let (read, saved) = a_save_after_an_unclear_write(&vault).await;
        // The save landed inside a poll pass, so a closed poll gate would stop
        // the loop before the rename event.
        vault.events_before_a_poll().await;
        assert_the_write_of_notes_is_open(&vault);
        renamed_before_the_rename_event(&vault, &notes, &moved).await;
        let from = notes.clone();
        event_before_a_poll(&vault, &moved, FileChangeKind::Rename { from }).await;
        assert!(
            vault.fs.stop_after_read_back.lock().unwrap().is_some(),
            "RIG: the ingest was not held until the rename event was handled"
        );
        release_the_ingest(&vault);
        vault.fs.stat_before.lock().unwrap().take();
        vault.rest_after_scans().await;
        report(
            &vault,
            &format!("the user read {read:?}, saved {saved:?} and renamed the file"),
        );
        let mut want = end_after_an_unclear_write();
        want.files[0].0 = "Renamed.org".into();
        want.files.sort();
        assert_left(&vault, &want);
    });
}

/// Holon stops after it read the save back and before its ingest.
#[test]
fn a_line_holon_moved_away_and_back_stays_after_a_stop_before_the_ingest() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        holon_moves_d_back_after_the_save(&vault);
        let d_away = ("d", &page("Other"), 0);
        let notes = vault.at("Notes.org");
        let (read, saved) = open_write_at(&vault, &notes, a_by_the_user_without_d, d_away).await;
        assert_d_moved_back(&vault);
        stop(&vault).await;
        let again = start_again(&errors, &vault).await;
        again.rest_after_scans().await;
        report(
            &again,
            &format!("the user read {read:?} and saved {saved:?}"),
        );
        let d = again
            .store
            .blocks()
            .into_iter()
            .find(|b| b.id == EntityUri::block("d"))
            .map(|b| format!("{} under {} {:?}", b.id.id(), b.parent_id.id(), b.content));
        stop(&again).await;
        assert_eq!(
            d.as_deref(),
            Some("d under notes-page \"d\""),
            "after a stop between the save over Holon's write and its ingest, the new \
             session lost d, which the user never deleted"
        );
    });
}

/// Known red: the page and its lines left the store and came back from the
/// file, and d is lost. Any other end fails, the good one too.
fn assert_pinned_1947(vault: &Vault) {
    let notes_page = page("Notes");
    let blocks = vault.store.blocks();
    let last_parent = vault.store.last_parent.lock().unwrap().clone();
    let not_back: HashSet<String> = last_parent
        .iter()
        .filter(|(id, parent)| **parent == notes_page && !blocks.iter().any(|b| b.id == **id))
        .map(|(id, parent)| format!("{} last under {}", id.id(), parent.id()))
        .collect();
    let lines_back: HashSet<EntityUri> = vault
        .store
        .lines_back
        .lock()
        .unwrap()
        .iter()
        .cloned()
        .collect();
    assert_eq!(
        *vault.store.recreated.lock().unwrap(),
        vec![notes_page.clone()],
        "pinned loss of a line of a page that came back: the page left the store and came back from the file"
    );
    assert_eq!(
        lines_back,
        ["a", "b", "c"].map(EntityUri::block).into(),
        "pinned loss of a line of a page that came back: the lines of the page left the store and came back from the file"
    );
    assert_eq!(
        not_back,
        HashSet::from(["d last under notes-page".to_string()]),
        "pinned loss of a line of a page that came back: d is lost"
    );
}

/// As [`a_line_holon_moved_away_and_back_stays_when_the_user_changes_another`],
/// but the user renames the file before the ingest of the save.
#[test]
fn known_red_1947_a_rename_before_the_ingest_loses_a_line_holon_moved_back() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.store.recreate.store(true, Ordering::SeqCst);
        vault.settle().await;
        let notes = vault.at("Notes.org");
        vault.arm_edit_inside_write(&notes, a_by_the_user_without_d);
        *vault.fs.rename_after_read_back.lock().unwrap() =
            Some((notes.clone(), vault.at("Renamed.org"), vault.saves.clone()));
        holon_moves_d_back_after_the_save(&vault);
        holon_moves(&vault, "d", &page("Other"), 0);
        vault.store.deliver();
        let (read, saved) = vault.edited_inside_write().await;
        assert_d_moved_back(&vault);
        assert!(
            !notes.exists(),
            "RIG: the user's rename of Notes.org did not happen"
        );
        vault.rest_after_scans().await;
        report(
            &vault,
            &format!("the user read {read:?} and saved {saved:?}"),
        );
        assert_pinned_1947(&vault);
    });
}

/// The lines of `text` that the store does not hold on the page Notes.
fn missing_on_notes(vault: &Vault, text: &str) -> Vec<EntityUri> {
    let held = below(&vault.store.blocks(), &page("Notes"));
    groups_in(text)
        .into_iter()
        .flat_map(|(_, lines)| lines)
        .filter(|line| !held.contains(line))
        .collect()
}

/// The user deletes a file with an open write, so the page leaves the store,
/// and puts Holon's text back at the same path. The old write must not apply.
#[test]
fn a_page_that_leaves_with_an_open_write_comes_back_whole() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.store.recreate.store(true, Ordering::SeqCst);
        vault.settle().await;
        let holons_text = open_write_on_notes(&vault).await;
        notes_leaves_the_store(&vault).await;
        release_the_ingest(&vault);
        let notes = vault.at("Notes.org");
        user_writes(&vault, &notes, &holons_text, FileChangeKind::Create);
        vault.rest_after_scans().await;
        report(&vault, "the user put Notes.org back");
        let missing = missing_on_notes(&vault, &holons_text);
        assert!(
            missing.is_empty(),
            "the store lacks the lines {missing:?} of the file the user put back"
        );
    });
}

/// The user puts Notes.org back with b changed: the page holds the user's
/// text, with no copy and no notice.
async fn notes_comes_back_with_the_users_text(vault: &Vault, holons_text: &str) {
    let users_text = b_changed_by_the_user(holons_text);
    let notes = vault.at("Notes.org");
    user_writes(vault, &notes, &users_text, FileChangeKind::Create);
    vault.rest_after_scans().await;
    report(vault, "the user put Notes.org back with b changed");
    let missing = missing_on_notes(vault, &users_text);
    assert_eq!(
        (missing, content_of(vault, "b").as_deref(), conflicts(vault)),
        (vec![], Some("b changed by the user"), (0, 0, 0)),
        "the page holds the user's text, with no copy and no notice"
    );
}

/// The first remove of the Intent fails when the deletion ends the open write.
#[test]
fn a_page_comes_back_with_the_users_text_after_its_open_write_was_hard_to_drop() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.store.recreate.store(true, Ordering::SeqCst);
        vault.settle().await;
        let holons_text = open_write_on_notes(&vault).await;
        vault.fs.intent_drop_fault.store(1, Ordering::SeqCst);
        user_deletes_notes(&vault);
        let waited = Instant::now();
        while vault.fs.intent_drop_fault.load(Ordering::SeqCst) != 2 {
            assert!(
                waited.elapsed() < Duration::from_secs(20),
                "RIG: the deletion did not end an open write through a remove of its Intent"
            );
            vault.tick().await;
        }
        release_the_ingest(&vault);
        vault.rest_after_scans().await;
        notes_comes_back_with_the_users_text(&vault, &holons_text).await;
    });
}

/// Holon deletes the page Notes and its lines, lines first. The feed gets
/// nothing until the next delivery.
fn holon_deletes_notes(vault: &Vault) {
    loop {
        let blocks = vault.store.blocks();
        let group = below(&blocks, &page("Notes"));
        let Some(leaf) = blocks
            .iter()
            .find(|b| group.contains(&b.id) && blocks.iter().all(|c| c.parent_id != b.id))
        else {
            return;
        };
        let id = leaf.id.clone();
        vault
            .store
            .change(&id, |blocks| blocks.retain(|b| b.id != id));
    }
}

/// Holon deletes a page with an open write, and the user deletes its file
/// before the feed tells the file sync.
#[test]
fn a_file_deleted_after_its_page_comes_back_with_the_users_text() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.store.recreate.store(true, Ordering::SeqCst);
        vault.settle().await;
        let holons_text = open_write_on_notes(&vault).await;
        holon_deletes_notes(&vault);
        user_deletes_notes(&vault);
        vault.rest_after_scans().await;
        release_the_ingest(&vault);
        vault.store.deliver();
        vault.rest_after_scans().await;
        notes_comes_back_with_the_users_text(&vault, &holons_text).await;
    });
}

/// Whether Holon logged that it could not store a merge base.
fn a_base_was_refused(errors: &Errors) -> bool {
    let errors = errors.0.lock().unwrap();
    errors
        .iter()
        .any(|e| e.contains("merge base could not be stored"))
}

/// An open write at Notes.org whose save an ingest took in, while no base can
/// be stored. The refusal lasts. The text that Holon wrote.
async fn an_ingest_with_a_refused_base(errors: &Errors, vault: &Vault) -> String {
    let holons_text = open_write_on_notes(vault).await;
    let at_notes = intents(vault.root.path());
    assert_eq!(at_notes.len(), 1, "RIG: one open write, at Notes.org");
    vault.fs.refuses_bases.store(true, Ordering::SeqCst);
    release_the_ingest(vault);
    vault.rest_after_scans().await;
    assert_eq!(
        (
            content_of(vault, "a").as_deref(),
            a_base_was_refused(errors)
        ),
        (Some("a by the user"), true),
        "RIG: the ingest took a in, and the base was refused; no verdict"
    );
    assert_eq!(
        intents(vault.root.path()),
        at_notes,
        "no base could be stored, so the open write stays recorded for the next start"
    );
    holons_text
}

/// The user changes a back to Holon's text, after a refused base.
async fn a_change_back_is_taken_in(vault: &Vault, holons_text: &str) {
    let notes = vault.at("Notes.org");
    user_writes(vault, &notes, holons_text, FileChangeKind::Modify);
    vault.rest_after_scans().await;
    report(vault, "the user changed a back to Holon's text");
    assert_eq!(
        (content_of(vault, "a").as_deref(), conflicts(vault)),
        (Some("a"), (0, 0, 0)),
        "the store holds Holon's text of a again, with no copy and no notice"
    );
}

#[test]
fn a_change_back_is_taken_in_after_a_base_was_refused() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        let holons_text = an_ingest_with_a_refused_base(&errors, &vault).await;
        vault.fs.refuses_bases.store(false, Ordering::SeqCst);
        a_change_back_is_taken_in(&vault, &holons_text).await;
    });
}

#[test]
fn a_change_back_is_taken_in_while_bases_are_refused() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        let holons_text = an_ingest_with_a_refused_base(&errors, &vault).await;
        a_change_back_is_taken_in(&vault, &holons_text).await;
    });
}

#[test]
fn a_change_back_is_taken_in_after_a_refused_base_and_a_restart() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        let holons_text = an_ingest_with_a_refused_base(&errors, &vault).await;
        vault.fs.refuses_bases.store(false, Ordering::SeqCst);
        stop(&vault).await;
        let again = start_again_with_returns(&errors, &vault).await;
        a_change_back_is_taken_in(&again, &holons_text).await;
        assert_eq!(
            std::fs::read_to_string(again.at("Notes.org")).unwrap(),
            holons_text,
            "the file holds the text that the user wrote back"
        );
        stop(&again).await;
    });
}

/// A state that the rig forces: the `file` row holds the hash of Holon's own
/// text while the Intent is still there. While Holon is stopped, the user
/// changes b in the file and the store changes d.
#[test]
fn a_start_on_a_row_with_the_hash_of_holons_text_keeps_both_changes() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        let holons_text = open_write_on_notes(&vault).await;
        let notes = vault.at("Notes.org");
        user_writes(&vault, &notes, &holons_text, FileChangeKind::Modify);
        vault.fs.refuses_bases.store(true, Ordering::SeqCst);
        release_the_ingest(&vault);
        vault.rest_after_scans().await;
        let row = vault
            .store
            .files
            .rows
            .lock()
            .unwrap()
            .iter()
            .find(|(row, _)| row.to_string() == "file:Notes.org")
            .map(|(_, file)| (file.content_hash.clone(), file.base_hash.clone()))
            .unwrap();
        let own_hash = holon_filesystem::base_sidecar::BaseSidecars::hash(&format!(
            "{}\0Store\0{holons_text}",
            holon_filesystem::RENDERER_VERSION
        ));
        assert_eq!(
            (
                intents(vault.root.path()).len(),
                row.0.as_str(),
                row.1.as_str(),
                std::fs::read_to_string(&notes).unwrap()
            ),
            (1, own_hash.as_str(), "", holons_text.clone()),
            "RIG: the row holds the hash of Holon's own text and no base, and the Intent is there"
        );
        stop(&vault).await;
        std::fs::write(&notes, b_changed_by_the_user(&holons_text)).unwrap();
        let d = EntityUri::block("d");
        vault.store.change(&d, |blocks| {
            blocks.iter_mut().find(|b| b.id == d).unwrap().content = "d changed in Holon".into();
        });
        let again = start_again_with_returns(&errors, &vault).await;
        report(&again, "the start after both changes");
        let file = std::fs::read_to_string(&notes).unwrap();
        for (line, content) in [("d", "d changed in Holon"), ("b", "b changed by the user")] {
            assert_eq!(
                (
                    content_of(&again, line).as_deref(),
                    file.contains(&format!("* {content}\n"))
                ),
                (Some(content), true),
                "the store and the file hold the change of {line}"
            );
        }
        assert_eq!(
            conflicts(&again),
            (0, 0, 0),
            "no copy and no conflict notice"
        );
        stop(&again).await;
    });
}

/// A page left the store and its file came back as `returned`: each line is on
/// the page and in the file, with no copy and no notice.
fn assert_whole_page_is_back(vault: &Vault, returned: &str, b_changed: bool) {
    let lines = |text: &str| -> HashSet<EntityUri> {
        let groups = groups_in(text);
        groups.into_iter().map(|(id, _)| id).collect()
    };
    let on_disk = std::fs::read_to_string(vault.at("Notes.org")).unwrap();
    let held = below(&vault.store.blocks(), &page("Notes"));
    assert_eq!(
        (&held, groups_in(&on_disk)),
        (&lines(returned), groups_in(returned)),
        "the page that came back lost lines in Holon (left) or in its file (right)"
    );
    let b = content_of(vault, "b").expect("b is on the page");
    assert_eq!(b.contains("changed by the user"), b_changed, "b in Holon");
    assert_eq!(
        on_disk.contains("changed by the user"),
        b_changed,
        "b in the file"
    );
    let (_, copies) = files_in(vault.root.path());
    assert!(copies.is_empty(), "a conflict copy: {copies:?}");
    let overruled = vault.conditions.overrules.lock().unwrap().len();
    let named = vault.conditions.named.lock().unwrap().len();
    assert_eq!((overruled, named), (0, 0), "no notice");
}

/// The user puts `text` back as Notes.org, with b changed when `b_changed`.
async fn notes_comes_back(vault: &Vault, text: &str, b_changed: bool) {
    let returned = if b_changed {
        b_changed_by_the_user(text)
    } else {
        text.to_string()
    };
    let notes = vault.at("Notes.org");
    user_writes(vault, &notes, &returned, FileChangeKind::Create);
    vault.rest_after_scans().await;
    report(vault, "the user put Notes.org back");
    assert_whole_page_is_back(vault, &returned, b_changed);
}

/// The page left the store with its open write, and Holon started again.
#[test]
fn a_page_comes_back_changed_after_a_restart() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.store.recreate.store(true, Ordering::SeqCst);
        vault.settle().await;
        let holons_text = open_write_on_notes(&vault).await;
        notes_leaves_the_store(&vault).await;
        release_the_ingest(&vault);
        vault.rest_after_scans().await;
        let left = intents(vault.root.path());
        assert!(
            left.is_empty(),
            "the page left the store and the file side rests, yet an open write of its path is recorded: {left:?}"
        );
        stop(&vault).await;
        let again = start_again_with_returns(&errors, &vault).await;
        notes_comes_back(&again, &holons_text, true).await;
        stop(&again).await;
    });
}

/// Holon stops right after the page left the store.
#[test]
fn a_page_comes_back_unchanged_after_a_restart() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.store.recreate.store(true, Ordering::SeqCst);
        vault.settle().await;
        let holons_text = open_write_on_notes(&vault).await;
        notes_leaves_the_store(&vault).await;
        release_the_ingest(&vault);
        stop(&vault).await;
        let again = start_again_with_returns(&errors, &vault).await;
        notes_comes_back(&again, &holons_text, false).await;
        stop(&again).await;
    });
}

/// An earlier session recorded the files. In this session the user deletes
/// Notes.org, the page leaves the store, and the file comes back.
fn a_recorded_page_leaves_and_comes_back(b_changed: bool) {
    on_a_fresh_rig_running(move |errors| async move {
        let first = Vault::boot(&errors).await;
        first.settle().await;
        first.rest_after_scans().await;
        stop(&first).await;
        let vault = start_again_with_returns(&errors, &first).await;
        let text = std::fs::read_to_string(vault.at("Notes.org")).unwrap();
        notes_leaves_the_store(&vault).await;
        vault.rest_after_scans().await;
        notes_comes_back(&vault, &text, b_changed).await;
        stop(&vault).await;
    });
}

#[test]
fn a_page_of_an_earlier_session_comes_back_unchanged() {
    a_recorded_page_leaves_and_comes_back(false);
}

#[test]
fn a_page_of_an_earlier_session_comes_back_changed() {
    a_recorded_page_leaves_and_comes_back(true);
}

/// The user deletes d from Notes.org and renames it over Other.org, which has
/// an open write. The moved page has none, so the destination has none.
#[test]
fn a_rename_over_a_file_with_an_open_write_ends_that_write() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        let (notes, other) = (vault.at("Notes.org"), vault.at("Other.org"));
        let f_first = ("f", &page("Other"), 0);
        open_write_at(&vault, &other, |text| by_the_user(text, "e"), f_first).await;
        save_event_held(&vault).await;
        let text = std::fs::read_to_string(&notes).unwrap();
        std::fs::write(&notes, without_line(&text, "d")).unwrap();
        vault.close_poll_gate().await;
        user_renames_before_a_poll(&vault, &notes, &other).await;
        vault.rest_after_scans().await;
        report(
            &vault,
            "the user renamed Notes.org without d over Other.org",
        );
        let d = EntityUri::block("d");
        let on_disk =
            std::fs::read_to_string(&other).expect("the user's rename to Other.org is undone");
        let blocks = vault.store.blocks();
        assert!(
            !groups_in(&on_disk)
                .iter()
                .any(|(_, lines)| lines.contains(&d)),
            "the user's deletion of d is undone on disk: {on_disk}"
        );
        assert!(
            !blocks.iter().any(|b| b.id == d),
            "the store keeps d, which the user deleted before the rename"
        );
    });
}

/// The user renames Notes.org over Other.org, and the event of the new path is
/// read before the rename event. A poll's stat of Notes.org gets the old answer
/// until the test ends it: a poll that finds the file gone runs the rename.
async fn renamed_before_the_rename_event(vault: &Vault, notes: &Path, moved: &Path) {
    let before = vault.fs.inner.metadata(notes).await.unwrap();
    *vault.fs.stat_before.lock().unwrap() = Some((canonical(notes), before));
    std::fs::rename(notes, moved).unwrap();
}

/// The watcher reports `kind` for `path`, and Holon handles it before a poll.
async fn event_before_a_poll(vault: &Vault, path: &Path, kind: FileChangeKind) {
    vault.saves.send(path.to_path_buf(), kind).unwrap();
    vault.events_before_a_poll().await;
}

/// The page has c at Holon's last place, below the page and before d, and the
/// user's save of each of `saved`, in the store and in the file `moved`.
fn assert_both_changes_stay(vault: &Vault, moved: &Path, saved: &[&str]) {
    let blocks = vault.store.blocks();
    let on_disk = std::fs::read_to_string(moved).unwrap();
    let in_store = |line: &str| {
        let b = blocks
            .iter()
            .find(|b| b.id == EntityUri::block(line))
            .unwrap_or_else(|| panic!("the store lost {line}"));
        (b.parent_id.clone(), b.content.clone())
    };
    assert_eq!(
        in_store("c").0,
        page("Notes"),
        "the store lost Holon's last move of c"
    );
    for line in saved {
        let text = format!("{line} by the user");
        assert_eq!(
            in_store(line).1,
            text,
            "the store lost the user's save of {line}"
        );
        assert!(
            line_text(&on_disk, &EntityUri::block(line))
                .1
                .contains(&text),
            "the file lost the user's save of {line}: {on_disk}"
        );
    }
    let on_page = ["a", "b", "c", "d"].map(EntityUri::block);
    assert!(
        groups_in(&on_disk)
            .iter()
            .any(|(_, lines)| *lines == on_page),
        "the file lost Holon's last move of c: {on_disk}"
    );
}

/// Holon writes the page at the new path before the rename event comes, and a
/// save comes over that write. The open write there is of the moved page.
#[test]
fn a_rename_keeps_the_open_write_of_the_new_path() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        let (notes, moved) = (vault.at("Notes.org"), vault.at("Other.org"));
        renamed_before_the_rename_event(&vault, &notes, &moved).await;
        event_before_a_poll(&vault, &moved, FileChangeKind::Modify).await;
        let held = below(&vault.store.blocks(), &page("Notes"));
        assert!(
            ["a", "b", "c", "d"]
                .iter()
                .all(|l| held.contains(&EntityUri::block(l))),
            "RIG: the page Notes lost lines before Holon's write: {held:?}"
        );
        let c_under_b = ("c", &EntityUri::block("b"), 0);
        let (_, saved) =
            open_write_at(&vault, &moved, |text| by_the_user(text, "a"), c_under_b).await;
        assert!(
            !notes.exists(),
            "RIG: Notes.org is back before the rename event"
        );
        holon_moves(&vault, "c", &page("Notes"), 2);
        assert_eq!(
            std::fs::read_to_string(&moved).unwrap(),
            saved,
            "RIG: the save is not on Other.org at the rename event"
        );
        let from = notes.clone();
        event_before_a_poll(&vault, &moved, FileChangeKind::Rename { from }).await;
        assert!(
            vault.fs.stop_after_read_back.lock().unwrap().is_some(),
            "RIG: the ingest was not held until the rename event was handled"
        );
        release_the_ingest(&vault);
        vault.fs.stat_before.lock().unwrap().take();
        vault.store.deliver();
        vault.rest_after_scans().await;
        report(&vault, "the rename event came while the ingest was held");
        assert_both_changes_stay(&vault, &moved, &["a"]);
        assert_eq!(
            conflicts(&vault),
            (0, 0, 0),
            "both changes stay without a copy or a notice"
        );
    });
}

/// The page has an open write at both paths when the rename event comes. The
/// write at Other.org is the later one: no older text has c under a, so without
/// it c under a looks like a move of the user.
#[test]
fn a_rename_keeps_the_later_of_two_open_writes() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        let (notes, moved) = (vault.at("Notes.org"), vault.at("Other.org"));
        open_write_on_notes(&vault).await;
        let at_notes = intents(vault.root.path());
        assert_eq!(at_notes.len(), 1, "RIG: one open write, at Notes.org");
        *vault.fs.held_too.lock().unwrap() = Some(canonical(&notes));
        renamed_before_the_rename_event(&vault, &notes, &moved).await;
        release_the_ingest(&vault);
        vault.fs.edited_inside.lock().unwrap().take();
        // The failed read of Notes.org left the page's disk change unread. Only
        // the second event at its new home makes Holon read it.
        for _ in 0..2 {
            event_before_a_poll(&vault, &moved, FileChangeKind::Modify).await;
        }
        let c_under_a = ("c", &EntityUri::block("a"), 0);
        let (_, saved) =
            open_write_at(&vault, &moved, |text| by_the_user(text, "d"), c_under_a).await;
        let both = intents(vault.root.path());
        assert!(
            both.len() == 2 && both.contains(&at_notes[0]) && !notes.exists(),
            "RIG: no open write at both paths before the rename event: {both:?}, no verdict"
        );
        holon_moves(&vault, "c", &page("Notes"), 2);
        assert_eq!(std::fs::read_to_string(&moved).unwrap(), saved);
        let from = notes.clone();
        event_before_a_poll(&vault, &moved, FileChangeKind::Rename { from }).await;
        let after = intents(vault.root.path());
        vault.fs.held_too.lock().unwrap().take();
        vault.fs.stat_before.lock().unwrap().take();
        release_the_ingest(&vault);
        vault.store.deliver();
        vault.rest_after_scans().await;
        report(
            &vault,
            &format!("the Intents right after the rename event: {after:?}"),
        );
        assert_both_changes_stay(&vault, &moved, &["a", "d"]);
        assert!(
            after.len() == 1 && after != at_notes,
            "after the rename event the page has one open write, at Other.org: {after:?}"
        );
        assert!(
            intents(vault.root.path()).is_empty(),
            "an Intent is left over at rest"
        );
    });
}

/// The number of places of `line` in `text`.
fn places_of(text: &str, line: &str) -> usize {
    let id = EntityUri::block(line);
    groups_in(text)
        .iter()
        .flat_map(|(_, lines)| lines)
        .filter(|l| **l == id)
        .count()
}

/// `text` has c directly under a, Holon's last place of it.
fn c_is_under_a(text: &str) -> bool {
    let (a, c) = (EntityUri::block("a"), EntityUri::block("c"));
    groups_in(text)
        .iter()
        .any(|(parent, lines)| *parent == a && lines.contains(&c))
}

/// The conflict copy of the page keeps Holon's last change: c is under a, and
/// the other lines are there.
fn copy_keeps_holons_last_change(copy: &str) -> bool {
    c_is_under_a(copy)
        && ["a", "b", "c", "d"]
            .iter()
            .all(|line| places_of(copy, line) == 1)
}

/// The judge of the copy calls a copy with c under b, or without c, lost.
fn check_the_copy_judge() {
    let line = |stars: &str, id: &str| format!("{stars} {id}\n:PROPERTIES:\n:ID: {id}\n:END:\n");
    let head = ":PROPERTIES:\n:ID: notes-page\n:END:\n#+TITLE: Notes\n";
    let of = |lines: &[(&str, &str)]| {
        let lines: String = lines.iter().map(|(stars, id)| line(stars, id)).collect();
        format!("{head}{lines}")
    };
    let verdicts = [
        of(&[("*", "a"), ("**", "c"), ("*", "b"), ("*", "d")]),
        of(&[("*", "a"), ("*", "b"), ("**", "c"), ("*", "d")]),
        of(&[("*", "a"), ("*", "b"), ("*", "d")]),
    ]
    .map(|copy| copy_keeps_holons_last_change(&copy));
    assert_eq!(verdicts, [true, false, false], "RIG: the judge of the copy");
}

/// A vault with an open write at Notes.org and a last change of Holon, c under
/// a, that the feed has not given. With it a copy of what a stop now leaves, in
/// which the user renamed Notes.org to Renamed.org.
async fn renamed_while_stopped(errors: &Errors) -> (Vault, StopCopy) {
    let vault = Vault::boot(errors).await;
    vault.store.recreate.store(true, Ordering::SeqCst);
    vault.settle().await;
    open_write_on_notes(&vault).await;
    let at_notes = intents(vault.root.path());
    assert!(at_notes.len() == 1, "RIG: one open write, at Notes.org");
    holon_moves(&vault, "c", &EntityUri::block("a"), 0);
    let control = vault
        .store
        .stop_copy(vault.root.path(), "nothing, the control");
    std::fs::rename(
        control.root.path().join("Notes.org"),
        control.root.path().join("Renamed.org"),
    )
    .unwrap();
    (vault, control)
}

/// What is wrong in `copy` and after a boot on it ([`faults_after_a_rename`]).
/// The pages that the boot made anew go to `anew`.
async fn faults_after_a_stop(
    errors: &Errors,
    stop_name: &str,
    copy: StopCopy,
    before_the_row: bool,
    anew: &mut Vec<String>,
) -> Vec<String> {
    let page_may_return = page("Notes");
    copy.files.arrives.lock().unwrap().insert(page_may_return);
    let mut wrong = Vec::new();
    let held = intents(copy.root.path());
    let of_page: Vec<EntityUri> = copy
        .files
        .rows
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, row)| row.document_id == Some(page("Notes")))
        .map(|(file, _)| file.clone())
        .collect();
    let [row] = of_page.as_slice() else {
        panic!("RIG: not one row holds the page: {of_page:?}");
    };
    let intent = format!(
        "{}.intent",
        holon_filesystem::base_sidecar::BaseSidecars::hash(&row.to_string())
    );
    if !held.contains(&intent) {
        wrong.push(format!("the row {row} holds the page without its Intent"));
    }
    let again = start_from(errors, copy).await;
    again.rest_after_scans().await;
    wrong.extend(faults_after_a_rename(&again, stop_name, before_the_row));
    stop(&again).await;
    anew.extend(made_anew(&again, stop_name));
    wrong
}

/// What is wrong at rest: the user's a and Holon's last c must stay.
/// `before_the_row` moved, a page notice with a copy that keeps Holon's last
/// change is enough for c.
fn faults_after_a_rename(again: &Vault, stop_name: &str, before_the_row: bool) -> Vec<String> {
    let mut wrong = Vec::new();
    let moved = again.at("Renamed.org");
    let text = std::fs::read_to_string(&moved).unwrap_or_default();
    report(again, stop_name);
    let blocks = again.store.blocks();
    let stored = |line: &str| -> Vec<&Block> {
        let id = EntityUri::block(line);
        blocks.iter().filter(|b| b.id == id).collect()
    };
    if !(stored("a").iter().any(|a| a.content == "a by the user") && text.contains("a by the user"))
    {
        wrong.push("the user's save of a is not in the store and the file".into());
    }
    let (_, copies) = files_in(again.root.path());
    let overrules = again.conditions.overrules.lock().unwrap().clone();
    let c = stored("c");
    if c.len() != 1 || places_of(&text, "c") != 1 {
        wrong.push("c is not exactly once in the store and in the file".into());
    }
    let kept = c.iter().any(|c| c.parent_id == EntityUri::block("a"))
        && c_is_under_a(&text)
        && copies.is_empty();
    let noticed = overrules.iter().any(|o| {
        o.id == page("Notes")
            && o.file == canonical(&moved)
            && std::fs::read_to_string(&o.copy)
                .is_ok_and(|copy| copy_keeps_holons_last_change(&copy))
    });
    if !(kept || before_the_row && noticed) {
        wrong.push("Holon's last move of c is lost, or in a copy after the row moved".into());
    }
    wrong
}

fn made_anew(vault: &Vault, session: &str) -> Vec<String> {
    let pages = vault.store.recreated.lock().unwrap();
    pages.iter().map(|id| format!("{id}, {session}")).collect()
}

/// The lines first, so that no page made anew hides a lost change.
fn judge_the_stops(red: &[String], anew: &[String]) {
    assert!(red.is_empty(), "a stop in the rename lost: {red:?}");
    assert!(
        anew.is_empty(),
        "no line is lost, and the file sync deletes a page and makes it anew: {anew:?}"
    );
}

/// A lost change is named also when a page was made anew. The four ends of
/// [`judge_the_stops`], so not a PBT.
#[test]
fn a_page_made_anew_hides_no_lost_change() {
    let text = |red: &[String], anew: &[String]| {
        let judged = std::panic::catch_unwind(|| judge_the_stops(red, anew));
        judged.err().map(message_of).unwrap_or_default()
    };
    let (lost, page) = (["c".to_string()], ["block:notes-page".to_string()]);
    assert_eq!(text(&[], &[]), "");
    assert!(text(&[], &page).starts_with("no line is lost, "));
    for anew in [&[][..], &page] {
        assert!(text(&lost, anew).starts_with("a stop in the rename lost: "));
    }
}

/// The user renames Notes.org to Renamed.org while the poll gate is closed.
/// What a stop after each step of the rename leaves, and whether the old Intent
/// was dropped.
async fn stops_of_a_rename(vault: &Vault) -> RenameStops {
    vault.close_poll_gate().await;
    *vault.store.rename_stops.lock().unwrap() = Some(RenameStops {
        root: vault.root.path().to_path_buf(),
        copies: Vec::new(),
        ended: false,
    });
    user_renames_before_a_poll(vault, &vault.at("Notes.org"), &vault.at("Renamed.org")).await;
    vault.store.rename_stops.lock().unwrap().take().unwrap()
}

/// Holon stops after each step of the rename of a page with an open write. No
/// older text has c under a: without the Intent the user's c under b looks like
/// a move of the user, and wins.
#[test]
fn a_stop_after_any_step_of_a_rename_loses_no_change() {
    check_the_copy_judge();
    on_a_fresh_rig_running(|errors| async move {
        let (vault, control) = renamed_while_stopped(&errors).await;
        let stops = stops_of_a_rename(&vault).await;
        let order: Vec<&str> = stops.copies.iter().map(|c| c.after).collect();
        let row = order.iter().position(|step| *step == "row");
        let anew = made_anew(&vault, "before the stops");
        if row.is_none() && !anew.is_empty() {
            // Holon took the rename for a deletion and a new file, so there is
            // no step of a rename to stop at.
            vault.rest_after_scans().await;
            let red = faults_after_a_rename(&vault, "no stop", true);
            stop(&vault).await;
            return judge_the_stops(&red, &anew);
        }
        assert!(
            row.is_some() && stops.ended && order.contains(&"Intent"),
            "RIG: the rename did not store the Intent, move the row and drop the old Intent: {order:?}, no verdict"
        );
        stop(&vault).await;
        let mut anew = made_anew(&vault, "before the stops");
        let mut red = Vec::new();
        for (at, copy) in std::iter::once(control)
            .chain(stops.copies)
            .enumerate()
            .take(5)
        {
            let stop = format!("stop {at} of the steps {order:?}, after {}", copy.after);
            // The control is at 0, so the copy of step n is at n + 1.
            let before_the_row = at <= row.unwrap();
            let wrong = faults_after_a_stop(&errors, &stop, copy, before_the_row, &mut anew).await;
            red.extend(wrong.into_iter().map(|w| format!("{stop}: {w}")));
        }
        judge_the_stops(&red, &anew);
    });
}

/// An ingest took the user's save in, but only the Intent holds Holon's text
/// for the next start, because no base can be stored. Holon stops after the row
/// moved, and after the next step.
#[test]
fn a_rename_carries_an_open_write_that_was_taken_in() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        an_ingest_with_a_refused_base(&errors, &vault).await;
        holon_moves(&vault, "c", &EntityUri::block("a"), 0);
        let stops = stops_of_a_rename(&vault).await;
        let order: Vec<&str> = stops.copies.iter().map(|c| c.after).collect();
        let row = order
            .iter()
            .position(|step| *step == "row")
            .expect("RIG: the rename moved no row, no verdict");
        stop(&vault).await;
        let mut anew = made_anew(&vault, "before the stops");
        let mut red = Vec::new();
        for (at, copy) in stops.copies.into_iter().enumerate().skip(row).take(2) {
            let stop = format!(
                "stop {} of the steps {order:?}, after {}",
                at + 1,
                copy.after
            );
            let wrong = faults_after_a_stop(&errors, &stop, copy, false, &mut anew).await;
            red.extend(wrong.into_iter().map(|w| format!("{stop}: {w}")));
        }
        judge_the_stops(&red, &anew);
    });
}

/// What is wrong in `text`, the new page's Notes.org: x, y and z once each, x
/// with the content `x`, y under `y_under`, and no line of the old page.
fn new_page_text_faults(text: &str, x: &str, y_under: &str) -> Vec<String> {
    let mut wrong = Vec::new();
    for line in ["x", "y", "z"] {
        let places = places_of(text, line);
        if places != 1 {
            wrong.push(format!("the file holds {line} {places} times"));
        }
    }
    if !text.lines().any(|l| l.trim_start_matches('*').trim() == x) {
        wrong.push(format!("the file has no line {x:?}"));
    }
    let (parent, y) = (EntityUri::block(y_under), EntityUri::block("y"));
    if !groups_in(text)
        .iter()
        .any(|(p, lines)| *p == parent && lines.contains(&y))
    {
        wrong.push(format!("y is not under {y_under} in the file"));
    }
    for line in ["a", "b", "c", "d"] {
        let content = |l: &str| l == line || l == format!("{line} by the user");
        if places_of(text, line) > 0
            || text
                .lines()
                .any(|l| l.starts_with('*') && content(l.trim_start_matches('*').trim()))
        {
            wrong.push(format!("the file holds {line} of the old page"));
        }
    }
    wrong
}

/// What is wrong with the new page at Notes.org and the old page at
/// Renamed.org, in the store and in the files.
fn new_page_faults(vault: &Vault, x: &str, y_under: &str) -> Vec<String> {
    let read = |file: &str| std::fs::read_to_string(vault.at(file)).unwrap_or_default();
    let (new, old) = (read("Notes.org"), read("Renamed.org"));
    let blocks = vault.store.blocks();
    let mut wrong = new_page_text_faults(&new, x, y_under);
    for (line, parent, content) in [
        ("x", "new-page", x),
        ("y", y_under, "y"),
        ("z", "new-page", "z"),
    ] {
        let id = EntityUri::block(line);
        let held: Vec<&Block> = blocks.iter().filter(|b| b.id == id).collect();
        if !matches!(held.as_slice(), [b] if b.parent_id == EntityUri::block(parent) && b.content == content)
        {
            wrong.push(format!(
                "the store does not hold {line} under {parent} as {content:?}"
            ));
        }
    }
    let of_old = below(&blocks, &page("Notes"));
    for line in ["a", "b", "c", "d"] {
        if !of_old.contains(&EntityUri::block(line)) || places_of(&old, line) != 1 {
            wrong.push(format!("{line} is not in the store and in Renamed.org"));
        }
    }
    let new_page = EntityUri::block("new-page");
    let ours = |id: &EntityUri| *id == new_page || ["x", "y", "z"].contains(&id.id());
    let (_, copies) = files_in(vault.root.path());
    let named = vault.conditions.named.lock().unwrap();
    let overrules = vault.conditions.overrules.lock().unwrap();
    let noticed: Vec<(&EntityUri, &PathBuf)> = overrules.iter().map(|o| (&o.id, &o.file)).collect();
    let of_the_old_page = |copy: &PathBuf| {
        let name = copy.file_name().unwrap().to_string_lossy();
        name.starts_with("Renamed.")
    };
    if !copies.iter().all(of_the_old_page) {
        wrong.push("a copy that is not of Renamed.org".into());
    }
    if named.iter().any(|(_, id)| ours(id))
        || noticed
            .iter()
            .any(|(id, file)| ours(id) || **file == vault.at("Notes.org"))
    {
        wrong.push("a notice for the new page".into());
    }
    wrong
}

/// The user renames Notes.org, which has an open write, while Holon is stopped.
/// The next start leaves the Intent of Notes.org. A new page at that path, a
/// further start and a save of the user must not meet it.
#[test]
fn a_new_page_at_the_old_path_of_a_renamed_file_keeps_its_lines() {
    let head = ":PROPERTIES:\n:ID: new-page\n:END:\n#+TITLE: Notes\n";
    let line = |stars: &str, id: &str| format!("{stars} {id}\n:PROPERTIES:\n:ID: {id}\n:END:\n");
    let with_y = |stars: &str| {
        let (x, y, z) = (line("*", "x"), line(stars, "y"), line("*", "z"));
        format!("{head}{x}{y}{z}")
    };
    let fresh = with_y("*");
    let judged = [
        fresh.clone(),
        format!("{fresh}{}", line("*", "a")),
        format!("{fresh}* c\n"),
        with_y("**"),
    ]
    .map(|text| new_page_text_faults(&text, "x", "new-page").len());
    assert_eq!(judged, [0, 1, 1, 1], "RIG: the judge of the new page");
    on_a_fresh_rig_running(move |errors| async move {
        let (vault, copy) = renamed_while_stopped(&errors).await;
        stop(&vault).await;
        let first = start_from(&errors, copy).await;
        first.rest_after_scans().await;
        assert!(
            !intents(first.root.path()).is_empty(),
            "RIG: no Intent is left before the new page comes, no verdict"
        );
        first.store.recreate.store(true, Ordering::SeqCst);
        first
            .store
            .ever
            .lock()
            .unwrap()
            .extend(["new-page", "x", "y", "z"].map(EntityUri::block));
        let notes = first.at("Notes.org");
        assert!(
            !notes.exists(),
            "RIG: Notes.org is there before the new page"
        );
        user_writes(&first, &notes, &fresh, FileChangeKind::Create);
        first.rest_after_scans().await;
        report(&first, "after the new page came");
        let wrong = new_page_faults(&first, "x", "new-page");
        assert!(wrong.is_empty(), "after the new page came: {wrong:#?}");
        stop(&first).await;
        let again = start_again(&errors, &first).await;
        let read = std::fs::read_to_string(&notes).unwrap();
        holon_moves(&again, "y", &EntityUri::block("x"), 0);
        assert!(
            std::fs::read_to_string(&notes).unwrap() == read,
            "RIG: Holon wrote y before the save, no verdict"
        );
        user_writes(
            &again,
            &notes,
            &by_the_user(&read, "x"),
            FileChangeKind::Modify,
        );
        again.store.deliver();
        again.rest_after_scans().await;
        report(&again, "after the second start and the save of x");
        let wrong = new_page_faults(&again, "x by the user", "x");
        stop(&again).await;
        assert!(wrong.is_empty(), "after the second start: {wrong:#?}");
    });
}

/// What the vault holds of the texts: each page file, each conflict copy, and
/// each notice as its line and the headings it states.
#[derive(Default, Clone)]
struct Kept {
    files: Vec<(String, String)>,
    copies: Vec<(String, String)>,
    notices: Vec<(String, String)>,
}

/// Reads the vault. A session keeps its own notices, so `before` gives those of
/// the earlier sessions. Two files can state one page, so [`files_in`] gives
/// only the copies.
fn kept_texts(vault: &Vault, before: &[(String, String)]) -> Kept {
    let named = |path: &PathBuf| {
        (
            path.file_name().unwrap().to_string_lossy().into_owned(),
            std::fs::read_to_string(path).unwrap(),
        )
    };
    let (_, copies) = files_in(vault.root.path());
    let mut files: Vec<(String, String)> = std::fs::read_dir(vault.root.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension().is_some_and(|ext| ext == "org")
                && !holon_core::conflict_copy::is_conflict_copy(path)
        })
        .map(|path| named(&path))
        .collect();
    files.sort();
    let mut notices = before.to_vec();
    for (_, id) in vault.conditions.named.lock().unwrap().iter() {
        notices.push((id.id().to_string(), String::new()));
    }
    for o in vault.conditions.overrules.lock().unwrap().iter() {
        notices.push((o.id.id().to_string(), o.text.clone()));
    }
    Kept {
        files,
        copies: copies.iter().map(named).collect(),
        notices,
    }
}

/// The texts, each a line and its content, that are in no file, in no copy and
/// in no notice. The last place of c that Holon wrote, under a, is one more
/// text. A notice names a text when it is of that line or states its heading.
fn lost_texts(texts: &[(&str, &str)], kept: &Kept) -> Vec<String> {
    let states = |text: &str, content: &str| {
        text.lines()
            .any(|l| l.starts_with('*') && l.trim_start_matches('*').trim() == content)
    };
    let homes = |line: &str, holds: &dyn Fn(&str) -> bool| -> Vec<String> {
        let files = kept.files.iter().chain(&kept.copies);
        let files = files
            .filter(|(_, text)| holds(text))
            .map(|(f, _)| f.clone());
        let notices = kept.notices.iter();
        let notices = notices.filter(|(id, text)| id == line || holds(text));
        files
            .chain(notices.map(|(id, _)| format!("notice of {id}")))
            .collect()
    };
    let mut found: Vec<(String, Vec<String>)> = texts
        .iter()
        .map(|(line, content)| (format!("{content:?}"), homes(line, &|t| states(t, content))))
        .collect();
    found.push(("Holon's c under a".into(), homes("c", &c_is_under_a)));
    found
        .into_iter()
        .filter(|(_, homes)| homes.is_empty())
        .map(|(text, _)| text)
        .collect()
}

/// [`lost_texts`] passes when each text has one home of any kind, and names the
/// one text that has none, of the user or of Holon.
fn check_the_judge_of_texts(texts: &[(&str, &str)], fresh: &str) {
    let heading = |stars: &str, id: &str, content: &str| {
        format!("{stars} {content}\n:PROPERTIES:\n:ID: {id}\n:END:\n")
    };
    let renamed = |a: &str, c: &str| {
        format!(
            ":PROPERTIES:\n:ID: notes-page\n:END:\n#+TITLE: Notes\n{}{}{}{}",
            heading("*", "a", a),
            heading(c, "c", "c"),
            heading("*", "b", "b"),
            heading("*", "d", "d")
        )
    };
    let whole = renamed("a by the user", "**");
    let kept = |renamed: &str| Kept {
        files: vec![
            ("Notes.org".into(), fresh.into()),
            ("Renamed.org".into(), renamed.into()),
        ],
        ..Kept::default()
    };
    let with_copy = |renamed: &str| Kept {
        copies: vec![("copy".into(), whole.clone())],
        ..kept(renamed)
    };
    let with_notice = |renamed: &str| Kept {
        notices: vec![("notes-page".into(), whole.clone())],
        ..kept(renamed)
    };
    let (no_user, no_holon) = (renamed("A", "**"), renamed("a by the user", "*"));
    let none: Vec<String> = Vec::new();
    for (state, want) in [
        (kept(&whole), none.clone()),
        (kept(&no_user), vec!["\"a by the user\"".to_string()]),
        (kept(&no_holon), vec!["Holon's c under a".to_string()]),
        (with_copy(&no_user), none.clone()),
        (with_copy(&no_holon), none.clone()),
        (with_notice(&no_user), none.clone()),
        (with_notice(&no_holon), none),
    ] {
        assert_eq!(
            lost_texts(texts, &state),
            want,
            "RIG: the judge of the texts"
        );
    }
}

/// The user saves `line` of `file` with " by the user" after its content.
async fn user_saves(vault: &Vault, file: &str, line: &str) {
    let path = vault.at(file);
    let read = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("no {file} for the save of the user: {e}"));
    user_writes(
        vault,
        &path,
        &by_the_user(&read, line),
        FileChangeKind::Modify,
    );
}

/// In one stop the user renames Notes.org, which has an open write, and puts a
/// file of the page `page_id` with `lines` at the old path. Holon starts, the
/// user saves `line` in Notes.org and c in Renamed.org, and Holon starts again.
fn a_new_file_at_the_old_path_loses_no_text(
    page_id: &'static str,
    lines: &'static [&'static str],
    line: &'static str,
) {
    let mut fresh = format!(":PROPERTIES:\n:ID: {page_id}\n:END:\n#+TITLE: Notes\n");
    for id in lines {
        fresh += &format!("* {id}\n:PROPERTIES:\n:ID: {id}\n:END:\n");
    }
    let mut texts = vec![("a", "a by the user"), ("b", "b"), ("c", "c"), ("d", "d")];
    texts.extend(
        lines
            .iter()
            .filter(|id| !["b", "c", "d"].contains(id))
            .map(|id| (*id, *id)),
    );
    check_the_judge_of_texts(&texts, &fresh);
    // Renamed.org states the page notes-page too.
    let refused_after_a_start = page_id == "notes-page";
    on_a_fresh_rig_running(move |errors| async move {
        let (vault, copy) = renamed_while_stopped(&errors).await;
        stop(&vault).await;
        let (notes, moved) = (
            copy.root.path().join("Notes.org"),
            copy.root.path().join("Renamed.org"),
        );
        assert!(!notes.exists(), "RIG: the rename left Notes.org");
        std::fs::write(&notes, &fresh).unwrap();
        copy.files.arrives.lock().unwrap().extend(
            std::iter::once(&page_id)
                .chain(lines)
                .map(|id| EntityUri::block(id)),
        );
        let (left, at_notes) = (intents(copy.root.path()), intents(vault.root.path()));
        assert!(
            notes.exists() && moved.exists() && left.len() == 1 && left == at_notes,
            "RIG: not both files and the Intent of Notes.org before the first start, no verdict"
        );
        let mut red = Vec::new();
        let mut judge =
            |vault: &Vault, at: &str, texts: &[(&str, &str)], before: &[(String, String)]| {
                report(vault, at);
                let kept = kept_texts(vault, before);
                let lost = lost_texts(texts, &kept);
                red.extend(lost.into_iter().map(|text| format!("{at}: {text}")));
                if refused_after_a_start && at.contains("start") {
                    let refused = vault.conditions.refuses("Renamed.org");
                    if !refused {
                        red.push(format!("{at}: no notice refuses Renamed.org"));
                    }
                }
                kept.notices
            };
        let first = start_from(&errors, copy).await;
        first.rest_after_scans().await;
        judge(&first, "1 at rest after the first start", &texts, &[]);
        user_saves(&first, "Notes.org", line).await;
        user_saves(&first, "Renamed.org", "c").await;
        first.rest_after_scans().await;
        let saved = [line, "c"].map(|line| (line, format!("{line} by the user")));
        let kept = texts.iter().copied();
        let texts: Vec<(&str, &str)> = kept
            .filter(|(_, content)| *content != line && *content != "c")
            .chain(
                saved
                    .iter()
                    .map(|(line, content)| (*line, content.as_str())),
            )
            .collect();
        let notices = judge(&first, "2 at rest after the saves", &texts, &[]);
        stop(&first).await;
        let again = start_again(&errors, &first).await;
        again.rest_after_scans().await;
        judge(&again, "3 at rest after the second start", &texts, &notices);
        if refused_after_a_start {
            let of_renamed = |file: &String| file == "Renamed.org";
            let mut heard = again.conditions.heard.lock().unwrap();
            heard.retain(|h| h.notice != "ingest_refused" || !h.files.iter().any(of_renamed));
            drop(heard);
            assert!(
                !again.conditions.refuses("Renamed.org"),
                "RIG: Renamed.org counts as refused without a notice that names it"
            );
        }
        stop(&again).await;
        assert!(
            red.is_empty(),
            "a text is in no file, no copy and no notice, or a second file of the page is not refused: {red:#?}"
        );
    });
}

#[test]
fn a_new_page_at_the_old_path_in_the_same_stop_loses_no_text() {
    a_new_file_at_the_old_path_loses_no_text("new-page", &["x", "y", "z"], "x");
}

/// Two files then state one page.
#[test]
fn the_old_file_restored_at_the_old_path_in_the_same_stop_loses_no_text() {
    a_new_file_at_the_old_path_loses_no_text("notes-page", &["a", "b", "c", "d"], "b");
}

fn message_of(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
        .expect("a panic message")
}

/// The message of the pin `pin` on a vault that holds each line of Notes.
fn message_of_a_pin_on_a_whole_page(pin: fn(&Vault)) -> String {
    let failed = std::thread::spawn(move || {
        on_a_fresh_rig_running(|errors| async move {
            let vault = Vault::boot(&errors).await;
            vault.settle().await;
            pin(&vault);
        })
    })
    .join();
    message_of(failed.expect_err("the pin passed on a page that lost no line"))
}

#[test]
fn the_pin_of_1947_fails_when_the_line_is_not_lost() {
    let message = message_of_a_pin_on_a_whole_page(|vault| {
        *vault.store.recreated.lock().unwrap() = vec![page("Notes")];
        *vault.store.lines_back.lock().unwrap() = ["a", "b", "c"].map(EntityUri::block).into();
        assert_pinned_1947(vault);
    });
    assert!(
        message.contains("pinned loss of a line of a page that came back: d is lost"),
        "RIG: the pin failed for another reason: {message}"
    );
}

/// The rig self-test of [`FedStore::recreate`]: it brings back only what the
/// store held.
#[test]
fn a_line_never_in_the_store_fails_the_case_also_when_blocks_may_return() {
    let failed = std::thread::spawn(|| {
        on_a_fresh_rig_running(|errors| async move {
            let vault = Vault::boot(&errors).await;
            vault.store.recreate.store(true, Ordering::SeqCst);
            vault.settle().await;
            vault.arm_edit_inside_write(&vault.at("Notes.org"), |text| {
                format!("{text}* y\n:PROPERTIES:\n:ID: y\n:END:\n")
            });
            holon_moves_c_under_b(&vault);
            vault.store.deliver();
            vault.edited_inside_write().await;
            vault.rest_after_scans().await;
        })
    })
    .join();
    let payload = failed.expect_err("RIG: a line the store never held was created");
    let message = message_of(payload);
    assert!(
        message.contains("no file states a block the store does not hold: block:y"),
        "RIG: the case failed for another reason: {message}"
    );
}

/// The rig self-test of [`NamedSaves::send`], for a path that it sends inside
/// Holon's write.
#[test]
fn an_event_path_that_is_not_resolved_fails_the_case_with_its_reason() {
    let failed = std::thread::spawn(|| {
        on_a_fresh_rig_running(|errors| async move {
            let vault = Vault::boot(&errors).await;
            vault.settle().await;
            let links = tempfile::tempdir().unwrap();
            let link = links.path().join("vault");
            std::os::unix::fs::symlink(std::fs::canonicalize(vault.root.path()).unwrap(), &link)
                .unwrap();
            let notes = link.join("Notes.org");
            assert_ne!(
                notes,
                std::fs::canonicalize(&notes).unwrap(),
                "RIG: this proof needs a path that is not resolved"
            );
            vault.arm_edit_inside_write(&notes, |text| without_line(text, "c"));
            holon_moves_c_under_b(&vault);
            vault.store.deliver();
            vault.edited_inside_write().await;
        })
    })
    .join();
    let payload = failed.expect_err("RIG: the case with an unresolved path passed");
    let message = message_of(payload);
    assert!(
        message.contains("RIG: the watcher refuses the event path /")
            && message.contains("Notes.org"),
        "RIG: the case failed for another reason: {message}"
    );
}

/// A line that Holon changed while the user pasted its parent.
const NEW18_SEED: Seed = [
    ("Notes", &["* a", "* b", "* c", "* d"]),
    ("Other", &["* e", "** e1", "* f"]),
];

/// The line `line` and the lines below it, as `text` holds them.
fn tree_text(text: &str, line: &EntityUri) -> String {
    let stars = |part: &str| part.bytes().take_while(|b| *b == b'*').count();
    let (start, heading) = line_text(text, line);
    let below = text[start + heading.len()..]
        .split_inclusive('\n')
        .take_while(|l| !l.starts_with('*') || stars(l) > stars(heading));
    std::iter::once(heading).chain(below).collect()
}

/// The user appends `tree` to Notes.org. The watcher does not report it.
fn pasted_unheard(vault: &Vault, tree: &str) {
    let notes = vault.at("Notes.org");
    let text = std::fs::read_to_string(&notes).unwrap();
    std::fs::write(&notes, format!("{}\n{tree}", text.trim_end_matches('\n'))).unwrap();
}

/// The user takes `line` and the lines below it out of `file`.
fn user_takes_out(vault: &Vault, file: &str, line: &EntityUri) {
    let path = vault.at(file);
    let text = std::fs::read_to_string(&path).unwrap();
    let left = text.replace(&tree_text(&text, line), "");
    user_writes(vault, &path, &left, FileChangeKind::Modify);
}

/// A vault with [`NEW18_SEED`] at rest, and the text of e with e1.
async fn new18_vault(errors: &Errors) -> (Vault, String) {
    let vault = Vault::boot_seeded(errors, &NEW18_SEED, None).await;
    vault.settle().await;
    vault.rest_after_scans().await;
    let other = std::fs::read_to_string(vault.at("Other.org")).unwrap();
    let tree = tree_text(&other, &EntityUri::block("e"));
    (vault, tree)
}

async fn deliver_and_rest(vault: &Vault) {
    vault.store.deliver();
    vault.settle().await;
    vault.rest_after_scans().await;
}

async fn paste_and_rest(vault: &Vault, tree: &str) {
    pasted_unheard(vault, tree);
    vault
        .saves
        .send(vault.at("Notes.org"), FileChangeKind::Modify)
        .unwrap();
    vault.settle().await;
    vault.rest_after_scans().await;
}

/// The user copies e with e1 into Notes.org, and Holon makes `change`. Holon
/// writes `change` to Other.org before it reads the paste. The gate of the
/// polls stays closed, and the watcher has not reported the paste.
async fn pasted_before_the_change<T>(
    vault: &Vault,
    tree: &str,
    change: impl FnOnce(&Vault) -> (T, String),
) -> T {
    vault.close_poll_gate().await;
    pasted_unheard(vault, tree);
    let (changed, text) = change(vault);
    vault.store.deliver();
    let other = vault.at("Other.org");
    let written = async {
        while !std::fs::read_to_string(&other).unwrap().contains(&text)
            || vault.idle.writeback_feed().applied() < vault.store.sent.load(Ordering::SeqCst)
        {
            assert_eq!(
                vault.fs.poll_parked.load(Ordering::SeqCst),
                0,
                "RIG: a poll pass began before Other.org held the change; no verdict"
            );
            vault.tick().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), written)
        .await
        .expect("RIG: Other.org does not get the change");
    let texts = vault.fs.texts.lock().unwrap();
    let read = texts
        .get(&canonical(&vault.at("Notes.org")))
        .is_some_and(|all| {
            all.iter()
                .any(|t| t.by == By::HolonRead && t.text.contains(":ID: e\n"))
        });
    assert!(!read, "RIG: Holon read the paste before the change");
    changed
}

/// Holon reads the paste of [`pasted_before_the_change`] now.
async fn the_paste_is_heard(vault: &Vault) {
    vault
        .saves
        .send(vault.at("Notes.org"), FileChangeKind::Modify)
        .unwrap();
    vault.open_poll_gate_after_events().await;
    vault.settle().await;
    vault.rest_after_scans().await;
}

/// Holon adds a line below `parent`: the line, and its text in a file.
fn added_below(vault: &Vault, parent: &EntityUri) -> (EntityUri, String) {
    let blocks = vault.store.blocks();
    let nth = (0..blocks.len())
        .find(|n| nth_fitting(&blocks, *n, &|_| true).unwrap().id == *parent)
        .expect("RIG: the store holds the parent");
    assert_eq!(vault.store.edit(&Edit::Add { parent: nth, at: 0 }), 1);
    let line = vault.store.adds.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        vault.store.world.block(&line).map(|b| b.parent_id),
        Some(parent.clone()),
        "RIG: Holon's new line does not stand below the line of the copy"
    );
    let text = format!(":ID: {}\n", line.id());
    (line, text)
}

async fn holon_moves_e_below_b(vault: &Vault) {
    holon_moves(vault, "e", &EntityUri::block("b"), 0);
    deliver_and_rest(vault).await;
}

/// The text of each of `lines` in the store, and in the one file that holds it.
fn texts_of(vault: &Vault, lines: &[&EntityUri]) -> Vec<(String, Option<String>, Vec<String>)> {
    let files: Vec<String> = vault
        .files()
        .values()
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect();
    lines
        .iter()
        .map(|line| {
            let drawer = format!(":ID: {}\n", line.id());
            let in_files = files.iter().filter(|text| text.contains(&drawer));
            let heading = |text: &String| {
                let first = line_text(text, line).1.lines().next().unwrap();
                first.trim_start_matches('*').trim().to_string()
            };
            (
                line.id().to_string(),
                vault.store.world.block(line).map(|b| b.content),
                in_files.map(heading).collect(),
            )
        })
        .collect()
}

/// At rest and after a restart, the store and one file hold each line of
/// `there` with its text, and neither holds a line of `gone`.
async fn assert_new18_end(
    errors: &Errors,
    vault: Vault,
    there: &[(&EntityUri, &str)],
    gone: &[&EntityUri],
) {
    let lines: Vec<&EntityUri> = there
        .iter()
        .map(|(line, _)| *line)
        .chain(gone.iter().copied())
        .collect();
    let stands = |(line, text): &(&EntityUri, &str)| {
        let text = text.to_string();
        (line.id().to_string(), Some(text.clone()), vec![text])
    };
    let expected: Vec<_> = there
        .iter()
        .map(stands)
        .chain(
            gone.iter()
                .map(|line| (line.id().to_string(), None, vec![])),
        )
        .collect();
    report(&vault, "rest");
    assert_eq!(texts_of(&vault, &lines), expected, "at rest");
    stop(&vault).await;
    let again = start_again(errors, &vault).await;
    again.rest_after_scans().await;
    report(&again, "restarted");
    assert_eq!(texts_of(&again, &lines), expected, "after a restart");
    stop(&again).await;
}

/// The notices that name `line` with their kinds.
fn notices_naming(vault: &Vault, line: &EntityUri) -> Vec<&'static str> {
    let heard = vault.conditions.heard.lock().unwrap();
    heard
        .iter()
        .filter(|h| h.blocks.iter().any(|b| b == line.id()))
        .map(|h| h.notice)
        .collect()
}

/// The lines of [`NEW18_SEED`] in Other.org.
fn e_e1_f() -> [EntityUri; 3] {
    ["e", "e1", "f"].map(EntityUri::block)
}

/// One forced order per test, with no input to draw, so none of them is a PBT.
#[test]
fn lines_holon_added_on_the_deepest_level_of_a_copy_stay_after_its_move() {
    on_a_fresh_rig_running(|errors| async move {
        let (vault, tree) = new18_vault(&errors).await;
        let [e, e1, f] = e_e1_f();
        let (x, y) = pasted_before_the_change(&vault, &tree, |vault| {
            let (x, _) = added_below(vault, &e1);
            let (y, text) = added_below(vault, &e1);
            ((x, y), text)
        })
        .await;
        the_paste_is_heard(&vault).await;
        holon_moves_e_below_b(&vault).await;
        let there = [
            (&e, "e"),
            (&e1, "e1"),
            (&f, "f"),
            (&x, x.id()),
            (&y, y.id()),
        ];
        assert_new18_end(&errors, vault, &there, &[]).await;
    });
}

/// The user cuts e, Holon puts it back because it added lines below e1, and
/// the user pastes e after that.
#[test]
fn lines_holon_added_below_a_cut_line_stay_after_its_paste_and_holons_move() {
    on_a_fresh_rig_running(|errors| async move {
        let (vault, tree) = new18_vault(&errors).await;
        let [e, e1, f] = e_e1_f();
        user_takes_out(&vault, "Other.org", &e);
        let (x, _) = added_below(&vault, &e1);
        let (y, text) = added_below(&vault, &e1);
        deliver_and_rest(&vault).await;
        let other = std::fs::read_to_string(vault.at("Other.org")).unwrap();
        assert!(
            other.contains(&text),
            "RIG: Holon did not put e back: {other}"
        );
        paste_and_rest(&vault, &tree).await;
        holon_moves_e_below_b(&vault).await;
        let there = [
            (&e, "e"),
            (&e1, "e1"),
            (&f, "f"),
            (&x, x.id()),
            (&y, y.id()),
        ];
        assert_new18_end(&errors, vault, &there, &[]).await;
    });
}

/// The first half: a deletion in a reported copy only is no deletion of the
/// line.
#[test]
fn a_line_the_user_deleted_in_a_reported_copy_only_stays_after_holons_move() {
    on_a_fresh_rig_running(|errors| async move {
        let (vault, tree) = new18_vault(&errors).await;
        let [e, e1, f] = e_e1_f();
        paste_and_rest(&vault, &tree).await;
        user_takes_out(&vault, "Notes.org", &e1);
        vault.settle().await;
        vault.rest_after_scans().await;
        holon_moves_e_below_b(&vault).await;
        let there = [(&e, "e"), (&e1, "e1"), (&f, "f")];
        assert_new18_end(&errors, vault, &there, &[]).await;
    });
}

/// The second half: after Holon's move the file holds the line, and a deletion
/// there holds.
#[test]
fn a_line_the_user_deletes_after_holons_move_of_its_copy_stays_deleted() {
    on_a_fresh_rig_running(|errors| async move {
        let (vault, tree) = new18_vault(&errors).await;
        let [e, e1, f] = e_e1_f();
        let x = pasted_before_the_change(&vault, &tree, |vault| added_below(vault, &e)).await;
        the_paste_is_heard(&vault).await;
        holon_moves_e_below_b(&vault).await;
        user_takes_out(&vault, "Notes.org", &x);
        vault.settle().await;
        vault.rest_after_scans().await;
        let there = [(&e, "e"), (&e1, "e1"), (&f, "f")];
        assert_new18_end(&errors, vault, &there, &[&x]).await;
    });
}

/// A restart between the paste and Holon's move, after Holon read the paste
/// and, with `unread`, before.
fn a_restart_before_holons_move(unread: bool) {
    on_a_fresh_rig_running(|errors| async move {
        let (vault, tree) = new18_vault(&errors).await;
        let [e, e1, f] = e_e1_f();
        let x = pasted_before_the_change(&vault, &tree, |vault| added_below(vault, &e)).await;
        if unread {
            vault.fs.poll_held.store(false, Ordering::SeqCst);
        } else {
            the_paste_is_heard(&vault).await;
        }
        stop(&vault).await;
        let again = start_again(&errors, &vault).await;
        again.rest_after_scans().await;
        holon_moves_e_below_b(&again).await;
        let there = [(&e, "e"), (&e1, "e1"), (&f, "f"), (&x, x.id())];
        assert_new18_end(&errors, again, &there, &[]).await;
    });
}

#[test]
fn a_line_holon_added_below_a_copy_stays_after_a_restart_and_holons_move() {
    a_restart_before_holons_move(false);
}

#[test]
fn a_line_holon_added_below_an_unread_copy_stays_after_a_restart_and_holons_move() {
    a_restart_before_holons_move(true);
}

/// Notes.org holds the copy of e from an earlier save, and the user saves it
/// again after Holon added a line.
#[test]
fn a_line_holon_added_below_an_old_copy_stays_after_holons_move() {
    on_a_fresh_rig_running(|errors| async move {
        let (vault, tree) = new18_vault(&errors).await;
        let [e, e1, f] = e_e1_f();
        paste_and_rest(&vault, &tree).await;
        let (x, _) = added_below(&vault, &e);
        deliver_and_rest(&vault).await;
        let notes = vault.at("Notes.org");
        let text = std::fs::read_to_string(&notes).unwrap();
        user_writes(
            &vault,
            &notes,
            &by_the_user(&text, "d"),
            FileChangeKind::Modify,
        );
        vault.settle().await;
        vault.rest_after_scans().await;
        holon_moves_e_below_b(&vault).await;
        let there = [(&e, "e"), (&e1, "e1"), (&f, "f"), (&x, x.id())];
        assert_new18_end(&errors, vault, &there, &[]).await;
    });
}

/// Known red: the user copies e with e1 into Notes.org, Holon changes the text
/// of `changed`, and Holon moves e below b. The user sees the old text again,
/// and no notice tells that Holon's text is gone.
fn the_old_text_comes_back_pinned_2145(changed: &'static str) {
    on_a_fresh_rig_running(|errors| async move {
        let (vault, tree) = new18_vault(&errors).await;
        let [e, e1, f] = e_e1_f();
        let line = EntityUri::block(changed);
        pasted_before_the_change(&vault, &tree, |vault| {
            let text = format!("{changed} changed in Holon");
            holon_changes(vault, &line, &text);
            ((), text)
        })
        .await;
        the_paste_is_heard(&vault).await;
        holon_moves_e_below_b(&vault).await;
        let copies = files_in(&std::fs::canonicalize(vault.root.path()).unwrap()).1;
        assert!(
            copies.is_empty(),
            "pinned silent loss of Holon's change below a pasted copy: no conflict copy, {copies:?}"
        );
        let notices = notices_naming(&vault, &line);
        assert!(
            notices
                .iter()
                .all(|n| ["block_in_two_files", "block_in_one_file_again"].contains(n)),
            "pinned silent loss of Holon's change below a pasted copy: no notice of the lost text, {notices:?}"
        );
        let there = [(&e, "e"), (&e1, "e1"), (&f, "f")];
        assert_new18_end(&errors, vault, &there, &[]).await;
    });
}

#[test]
fn known_red_2145_the_old_text_of_a_copied_line_comes_back() {
    the_old_text_comes_back_pinned_2145("e");
}

#[test]
fn known_red_2145_the_old_text_of_a_line_below_a_copied_line_comes_back() {
    the_old_text_comes_back_pinned_2145("e1");
}

/// The user copies e into Notes.org, Holon adds a line below e, and the user
/// takes e with its lines out of Other.org.
fn a_later_cut(paste_read_first: bool) {
    on_a_fresh_rig_running(move |errors| async move {
        let (vault, tree) = new18_vault(&errors).await;
        let [e, e1, f] = e_e1_f();
        let x = if paste_read_first {
            paste_and_rest(&vault, &tree).await;
            let (x, _) = added_below(&vault, &e);
            deliver_and_rest(&vault).await;
            x
        } else {
            let x = pasted_before_the_change(&vault, &tree, |vault| added_below(vault, &e)).await;
            the_paste_is_heard(&vault).await;
            x
        };
        user_takes_out(&vault, "Other.org", &e);
        vault.settle().await;
        vault.rest_after_scans().await;
        let seeded = [(&e, "e"), (&e1, "e1"), (&f, "f")];
        if paste_read_first {
            let there = [seeded[0], seeded[1], seeded[2], (&x, x.id())];
            assert_new18_end(&errors, vault, &there, &[]).await;
        } else {
            let notices = notices_naming(&vault, &x);
            assert!(
                notices.is_empty(),
                "pinned silent loss of Holon's change below a pasted copy: no notice, {notices:?}"
            );
            assert_new18_end(&errors, vault, &seeded, &[&x]).await;
        }
    });
}

#[test]
fn a_line_holon_added_after_the_paste_was_read_stays_when_the_user_cuts_the_first_place() {
    a_later_cut(true);
}

/// Known red: the user sees e in Notes.org without the line that Holon added,
/// and no notice names that line.
#[test]
fn known_red_2145_a_later_cut_of_the_first_place_loses_the_line_holon_added() {
    a_later_cut(false);
}

/// Known red: Notes.org holds a copy of e, Holon adds a line below e in
/// Other.org, and the user puts that line beside e in Notes.org. When the user
/// takes e out of Other.org, the line goes back below e, and no notice says so.
#[test]
fn known_red_2199_a_line_put_beside_a_copy_goes_back_below_it() {
    on_a_fresh_rig_running(|errors| async move {
        let (vault, tree) = new18_vault(&errors).await;
        let [e, e1, f] = e_e1_f();
        paste_and_rest(&vault, &tree).await;
        let (x, _) = added_below(&vault, &e);
        deliver_and_rest(&vault).await;
        let other = std::fs::read_to_string(vault.at("Other.org")).unwrap();
        let below = tree_text(&other, &x);
        let beside = below
            .strip_prefix("** ")
            .expect("RIG: Holon's line stands one level below e");
        let notes = vault.at("Notes.org");
        let text = std::fs::read_to_string(&notes).unwrap();
        let (at, _) = line_text(&text, &e);
        let text = format!("{}* {beside}{}", &text[..at], &text[at..]);
        user_writes(&vault, &notes, &text, FileChangeKind::Modify);
        vault.settle().await;
        vault.rest_after_scans().await;
        assert_eq!(
            std::fs::read_to_string(&notes).unwrap(),
            text,
            "RIG: the user's save stands before the cut"
        );
        user_takes_out(&vault, "Other.org", &e);
        vault.settle().await;
        vault.rest_after_scans().await;
        assert_eq!(
            vault.store.world.block(&x).map(|b| b.parent_id),
            Some(e.clone()),
            "pinned: the line goes back below e"
        );
        let text = std::fs::read_to_string(&notes).unwrap();
        assert!(
            tree_text(&text, &e).contains(&below),
            "pinned: the line goes back below e in the file:\n{text}"
        );
        let notices = notices_naming(&vault, &x);
        assert!(
            notices
                .iter()
                .all(|n| ["block_in_two_files", "block_in_one_file_again"].contains(n)),
            "pinned: no notice tells that the line went back, {notices:?}"
        );
        let there = [(&e, "e"), (&e1, "e1"), (&f, "f"), (&x, x.id())];
        assert_new18_end(&errors, vault, &there, &[]).await;
    });
}

/// Known red: the user puts a line that stands below e in Other.org beside a
/// copy of e in Notes.org. When the user takes e out of Other.org, Holon
/// deletes the line, and no notice says so.
#[test]
fn known_red_2200_a_line_pasted_beside_its_parent_is_deleted_by_the_cut() {
    on_a_fresh_rig_running(|errors| async move {
        let (vault, tree) = new18_vault(&errors).await;
        let [e, e1, f] = e_e1_f();
        let below = tree_text(&tree, &e1);
        let beside = below
            .strip_prefix('*')
            .expect("RIG: e1 stands one level below e");
        let apart = tree.replace(&below, beside);
        paste_and_rest(&vault, &apart).await;
        let notes = vault.at("Notes.org");
        let text = std::fs::read_to_string(&notes).unwrap();
        assert!(
            text.ends_with(&apart),
            "RIG: the user's save stands before the cut:\n{text}"
        );
        user_takes_out(&vault, "Other.org", &e);
        vault.settle().await;
        vault.rest_after_scans().await;
        assert_eq!(
            vault.store.world.block(&e1).map(|b| b.parent_id),
            None,
            "pinned: Holon deletes the line"
        );
        let notices = notices_naming(&vault, &e1);
        assert!(
            notices
                .iter()
                .all(|n| ["block_in_two_files", "block_in_one_file_again"].contains(n)),
            "pinned: no notice tells that the line is gone, {notices:?}"
        );
        let ends = |file_holds: &[&str]| {
            let texts = |held: &[&str]| held.iter().map(|t| t.to_string()).collect::<Vec<_>>();
            vec![
                ("e".to_string(), Some("e".to_string()), texts(&["e"])),
                ("f".to_string(), Some("f".to_string()), texts(&["f"])),
                ("e1".to_string(), None, texts(file_holds)),
            ]
        };
        let lines = [&e, &f, &e1];
        assert_eq!(
            texts_of(&vault, &lines),
            ends(&["e1"]),
            "pinned: the file still holds the line that Holon deleted"
        );
        stop(&vault).await;
        let again = start_again(&errors, &vault).await;
        again.rest_after_scans().await;
        report(&again, "restarted");
        assert_eq!(
            texts_of(&again, &lines),
            ends(&[]),
            "pinned: after a restart the file has lost the line too"
        );
        stop(&again).await;
    });
}

/// A create adds the pasted line that the store does not hold, and no second
/// row of a line that it holds, as each product store asks for the id first.
/// Every input of the choice, so not a PBT.
#[test]
fn a_create_of_a_pasted_line_adds_it_only_when_the_store_does_not_hold_it() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        stop(&vault).await;
        let blocks = vault.store.blocks();
        let line = EntityUri::block("e");
        for (held, pasted) in [(true, true), (true, false), (false, true), (false, false)] {
            let mut store = blocks.clone();
            store.retain(|b| held || b.id != line);
            *vault.store.world.store.lock().unwrap() = store;
            vault.store.pasted.lock().unwrap().clear();
            if pasted {
                vault.store.pasted.lock().unwrap().insert(line.clone());
            }
            vault.store.faults.lock().unwrap().clear();
            vault.store.creates_of_held.lock().unwrap().clear();
            let (rig, id) = (vault.store.clone(), line.clone());
            // A rig fault panics in the task that makes it.
            let created = tokio::spawn(async move {
                let content = holon_api::BlockContent::text("e");
                let edges = holon_api::BlockEdges::default();
                rig.create_in_tree(&page("Notes"), None, &id, content, &HashMap::new(), &edges)
                    .await
                    .unwrap()
            })
            .await;
            assert_eq!(created.is_err(), !held && !pasted);
            let rows = vault.store.blocks().iter().filter(|b| b.id == line).count();
            let faults = std::mem::take(&mut *vault.store.faults.lock().unwrap());
            let case = format!("held {held}, pasted {pasted}: {faults:?}");
            assert_eq!(rows, usize::from(held || pasted), "{case}");
            assert_eq!(faults.len(), usize::from(!held && !pasted), "{case}");
            let counted = vault.store.creates_of_held.lock().unwrap().clone();
            let expected = if held {
                vec![(line.clone(), pasted)]
            } else {
                vec![]
            };
            assert_eq!(counted, expected, "{case}");
            assert!(two_rows(&vault.store.blocks()).is_empty(), "{case}");
        }
        let mut twice = blocks.clone();
        twice.extend(blocks.iter().filter(|b| b.id == line).cloned());
        assert_eq!(two_rows(&twice), [line]);
    });
}

/// An order that nobody made is red when Holon's text was on the disk, whatever
/// Holon answered, and when a write that did not land left any trace there. A
/// save of the user in the same moment is none. The ends of a
/// write are the whole list, so not a PBT.
#[test]
fn an_order_nobody_made_is_red_when_the_write_left_a_trace_on_the_disk() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        stop(&vault).await;
        let notes = canonical(&vault.at("Notes.org"));
        let good = std::fs::read_to_string(&notes).unwrap();
        let without_b = without_line(&good, "b");
        let (a, d) = (heading_text("a"), heading_text("d"));
        let swapped = good.replace(&a, "<>").replace(&d, &a).replace("<>", &d);
        assert_ne!(names(&ids_in(&swapped)), names(&ids_in(&good)));
        let half = &swapped[..swapped.len() / 2];
        let fresh = || {
            std::fs::write(&notes, &good).unwrap();
            vault.fs.invented.lock().unwrap().clear();
            vault.fs.not_landed.lock().unwrap().clear();
        };
        for (end, red) in [
            ("landed", 1),
            ("answer lost", 1),
            ("failed", 0),
            ("the user saved first", 0),
        ] {
            fresh();
            let stamp = RealFileSystem.read_stamped(&notes).await.unwrap().stamp;
            match end {
                "answer lost" => {
                    *vault.fs.write_loses_its_answer.lock().unwrap() = Some((notes.clone(), false));
                }
                "failed" => {
                    *vault.fs.stopped_writes.lock().unwrap() = Some(StoppedWrites {
                        file: notes.clone(),
                        fails: true,
                        tried: false,
                    });
                }
                "the user saved first" => std::fs::write(&notes, &without_b).unwrap(),
                _ => {}
            }
            let answer = vault
                .fs
                .write_if_unchanged(&notes, &stamp, swapped.as_bytes())
                .await;
            assert_eq!(
                answer.is_err(),
                ["answer lost", "failed"].contains(&end),
                "{end}: {answer:?}"
            );
            let on_disk = std::fs::read_to_string(&notes).unwrap();
            assert_eq!(on_disk == swapped, red == 1, "{end}");
            let judged = vault.fs.invented_on_disk();
            assert_eq!(judged.len(), red, "{end}: {judged:?}");
            *vault.fs.write_loses_its_answer.lock().unwrap() = None;
            *vault.fs.stopped_writes.lock().unwrap() = None;
        }
        // What a write that did not land leaves on the disk.
        let stage = |page: &str| notes.with_file_name(format!(".{page}.holon-tmp-1-1"));
        let (staged, of_other) = (stage("Notes.org"), stage("Other.org"));
        let user = "* The user saved this meanwhile\n";
        for (trace, at, text, red) in [
            ("nothing", &notes, good.as_str(), 0),
            ("the whole text", &notes, swapped.as_str(), 1),
            ("half of the text", &notes, half, 1),
            ("an empty page", &notes, "", 1),
            ("a staged file", &staged, swapped.as_str(), 1),
            ("half of a staged file", &staged, half, 1),
            (
                "a staged file of another page",
                &of_other,
                swapped.as_str(),
                0,
            ),
            ("a save of the user", &notes, user, 0),
        ] {
            fresh();
            let (_call, invented) = vault.fs.check(&notes, swapped.as_bytes());
            assert_eq!(invented.len(), 1, "{trace}: {invented:?}");
            let before = holons_files(&notes);
            std::fs::write(at, text).unwrap();
            vault.fs.ended(&notes, &before, invented);
            if text == user {
                // The record of a save comes after the save.
                vault.fs.seen(&notes, By::User, user, 0, Instant::now());
            }
            let judged = vault.fs.invented_on_disk();
            assert_eq!(judged.len(), red, "{trace}: {judged:?}");
            for staged in [&staged, &of_other] {
                let _ = std::fs::remove_file(staged);
            }
        }
        // A staged file from before the write is no trace of it.
        fresh();
        std::fs::write(&staged, half).unwrap();
        let (_call, invented) = vault.fs.check(&notes, swapped.as_bytes());
        let before = holons_files(&notes);
        vault.fs.ended(&notes, &before, invented);
        assert!(vault.fs.invented_on_disk().is_empty());
        std::fs::remove_file(&staged).unwrap();
        // The user's save without b, which Holon had changed: the notice of b
        // is demanded, and only b's counts.
        std::fs::write(&notes, &without_b).unwrap();
        let mut deletion = a_plain_deletion("b", notes, &without_b);
        deletion.unsaved = Unsaved::OfTheLine;
        for (named, demanded) in [(None, true), (Some("a"), true), (Some("b"), false)] {
            *vault.conditions.named.lock().unwrap() = named
                .map(|line| (DELETED_CHANGED, EntityUri::block(line)))
                .into_iter()
                .collect();
            let deleted = std::slice::from_ref(&deletion);
            let wrong = put_back_wrong(&vault, deleted, &HashMap::new(), &HashSet::new()).wrong;
            let asks = wrong
                .iter()
                .any(|w| w.starts_with("no condition names the put-back of b"));
            assert_eq!(asks, demanded, "{named:?}: {wrong:?}");
        }
    });
}

/// The user pastes b into Other.org and deletes it from Notes.org. That b
/// stands in Other.org is no "came back", and each near miss is.
/// Every subset of the near misses runs, so there is nothing
/// to draw.
#[test]
fn a_deleted_line_came_back_unless_it_stands_only_where_the_user_pasted_it() {
    const MISSES: [&str; 5] = [
        "the user pasted it nowhere",
        "Holon took the paste out before the deletion, and put it in after it",
        "the store has it in the file of the deletion",
        "the file of the paste does not state it at rest",
        "the file of the deletion states it at rest",
    ];
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        stop(&vault).await;
        let b = EntityUri::block("b");
        let [notes, other] = ["Notes.org", "Other.org"].map(|file| canonical(&vault.at(file)));
        let [notes_text, other_text] =
            [&notes, &other].map(|p| std::fs::read_to_string(p).unwrap());
        let left = without_line(&notes_text, "b");
        let pasted = format!("{other_text}\n{}", heading_text("b"));
        let mut blocks = vault.store.blocks();
        blocks.retain(|block| block.id != b);
        let d = a_plain_deletion("b", notes.clone(), &left);
        let untouched = HashMap::new();
        for subset in 0..1u32 << MISSES.len() {
            let misses = [0, 1, 2, 3, 4].map(|n| subset & (1 << n) != 0);
            let [nowhere, taken_out, in_store, not_there, still_here] = misses;
            vault.store.pasted_into.lock().unwrap().clear();
            if !nowhere {
                let paste = (other.clone(), heading_text("b"));
                vault
                    .store
                    .pasted_into
                    .lock()
                    .unwrap()
                    .insert(b.clone(), paste);
            }
            vault.fs.texts.lock().unwrap().clear();
            let seen = |path: &Path, by, text: &str| {
                std::fs::write(path, text).unwrap();
                vault.fs.seen(path, by, text, 0, Instant::now());
            };
            seen(&other, By::User, &pasted);
            if taken_out {
                seen(&other, By::HolonReplace, &other_text);
            }
            seen(&notes, By::User, &left);
            let at_rest = if not_there { &other_text } else { &pasted };
            seen(&other, By::HolonReplace, at_rest);
            if still_here {
                seen(&notes, By::HolonReplace, &notes_text);
            }
            let mut store = blocks.clone();
            let parent = page(if in_store { "Notes" } else { "Other" });
            store.push(Block::new_text(b.clone(), parent, "b"));
            *vault.store.world.store.lock().unwrap() = store.clone();
            let back = came_back(
                std::slice::from_ref(&d),
                &store,
                |line| vault.store.world.block(line).is_some(),
                |d| vault.adopted(d) || vault.stands_where_pasted(d),
                &untouched,
            );
            let case: Vec<&str> = (0..5).filter(|n| misses[*n]).map(|n| MISSES[n]).collect();
            assert_eq!(back.len(), usize::from(subset != 0), "{case:?}");
        }
        // When Holon loses the pasted line, the paste is lost.
        *vault.store.world.store.lock().unwrap() = blocks;
        std::fs::write(&notes, &left).unwrap();
        std::fs::write(&other, &other_text).unwrap();
        let mut d = d;
        d.held_elsewhere = true;
        let text = heading_text("b");
        let (lost, kept) = judged_after_a_paste(&vault, &b, &other, &text, &[d], &untouched);
        assert!(lost && kept.is_empty(), "lost {lost}, kept {kept:?}");
    });
}

/// Holon moves b below a. The user takes the line a out of a text of the file,
/// which leaves b below d. The move is not lost when the text showed it and the
/// store holds b below d, and it is lost in each near miss.
/// Every input runs, so there is nothing to draw.
#[test]
fn a_holon_move_is_lost_unless_a_later_user_save_put_the_block_there() {
    let [a, b, c, d] = ["a", "b", "c", "d"].map(EntityUri::block);
    let text = |lines: &[(usize, &str)]| {
        let body: String = lines
            .iter()
            .map(|(stars, id)| format!("{}{}", "*".repeat(stars - 1), heading_text(id)))
            .collect();
        format!("#+ID: notes-page\n{body}")
    };
    let shows_the_move = text(&[(1, "d"), (2, "a"), (3, "b"), (1, "c")]);
    let before_the_move = text(&[(1, "d"), (2, "a"), (2, "b"), (1, "c")]);
    let after_the_save = text(&[(1, "d"), (3, "b"), (1, "c")]);
    assert_eq!(parent_in(&shows_the_move, &b), Some(a.clone()));
    assert_eq!(parent_in(&after_the_save, &b), Some(d.clone()));
    for (shown, saved_again, holon_again, now) in [None, Some(&a), Some(&c), Some(&d)]
        .into_iter()
        .flat_map(|now| (0..8).map(move |n| (n & 1 != 0, n & 2 != 0, n & 4 != 0, now)))
    {
        let mut moved = HashMap::from([(b.clone(), a_move(&page("Notes"), &a))]);
        let read = if shown {
            &shows_the_move
        } else {
            &before_the_move
        };
        put_by_the_user(&mut moved, read, &after_the_save);
        if saved_again {
            put_by_the_user(&mut moved, &after_the_save, &after_the_save);
        }
        if holon_again {
            // The user saved before this move of Holon.
            moved.insert(b.clone(), a_move(&d, &a));
        }
        let mut blocks = vec![Block::new_text(
            page("Notes"),
            EntityUri::no_parent(),
            "Notes",
        )];
        blocks.extend(now.map(|parent| Block::new_text(b.clone(), parent.clone(), "b")));
        let (back, elsewhere, _) = lost_moves(&moved, &blocks, &|_, _, _| None);
        let kept = now == Some(&a) || (now == Some(&d) && shown && !holon_again);
        let case = format!(
            "shown {shown}, saved again {saved_again}, Holon again {holon_again}, now {now:?}"
        );
        assert_eq!(back.len() + elsewhere.len(), usize::from(!kept), "{case}");
    }
}

fn a_move(from: &EntityUri, to: &EntityUri) -> Moved {
    Moved {
        from: from.clone(),
        from_page: Some(page("Notes")),
        to: to.clone(),
        user_put: None,
        change: 1,
        at: Instant::now(),
    }
}

/// A line that the user moved into another file and deleted there is the user's
/// deletion only when that file stated it, the user saw Holon's last change of
/// it before the cut, and Holon changed it at no moment of the move. A line
/// that Holon put below it unseen keeps it red. All 256
/// inputs, so not a PBT.
#[test]
fn a_line_deleted_where_the_user_pasted_it_is_free_only_when_the_user_saw_all_of_it() {
    let (from, into) = (
        PathBuf::from("/vault/Notes.org"),
        PathBuf::from("/vault/c.org"),
    );
    let (notes, c) = (page("Notes"), EntityUri::block("c"));
    let [x, old, child] = ["x", "old", "child"].map(EntityUri::block);
    let heading = |stars: usize, id: &str| {
        format!(
            "{} {id}\n:PROPERTIES:\n:ID: {id}\n:END:\n",
            "*".repeat(stars)
        )
    };
    let mut free = 0;
    for n in 0..1u32 << 8 {
        let miss = |bit: u32| n >> bit & 1 == 1;
        let [
            not_stated,
            other_file,
            cut_unseen,
            no_cut,
            changed_before_cut,
            changed_after_cut,
            child_below,
            cut_here,
        ] = std::array::from_fn(|bit| miss(bit as u32));
        // The store: Holon moved x below old, and no ingest saw the paste yet.
        let mut blocks = Vec::new();
        for (page, name) in [(&notes, "Notes"), (&c, "c")] {
            let mut block = Block::new_text(page.clone(), EntityUri::no_parent(), name);
            block.set_page(true);
            blocks.push(block);
        }
        blocks.push(Block::new_text(old.clone(), notes.clone(), "old"));
        blocks.push(Block::new_text(x.clone(), old.clone(), "x"));
        let mut touched = HashMap::from([(x.clone(), 5)]);
        let at_paste = touched.get(&x).copied();
        if changed_before_cut {
            touched.insert(x.clone(), 6);
        }
        let read = match cut_unseen {
            true => format!(
                "#+ID: {}\n{}{}",
                notes.id(),
                heading(1, "x"),
                heading(1, "old")
            ),
            false => format!(
                "#+ID: {}\n{}{}",
                notes.id(),
                heading(1, "old"),
                heading(2, "x")
            ),
        };
        let seen = unsaved_change(
            &read,
            &blocks,
            &touched,
            &HashMap::new(),
            &x,
            &HashMap::new(),
            false,
        );
        let mut cuts = HashMap::new();
        if taken_out(!no_cut, false, false, seen) {
            let cut_from = if cut_here { &into } else { &from };
            cuts.insert((cut_from.clone(), x.clone()), touched.get(&x).copied());
        }
        if changed_after_cut {
            touched.insert(x.clone(), 7);
        }
        if child_below {
            blocks.push(Block::new_text(child.clone(), x.clone(), "child"));
            touched.insert(child.clone(), 8);
        }
        let text = match not_stated {
            true => format!("#+ID: {}\n", c.id()),
            false => format!("#+ID: {}\n{}", c.id(), heading(1, "x")),
        };
        let pasted_into = if other_file {
            PathBuf::from("/vault/Other.org")
        } else {
            into.clone()
        };
        let now = touched.get(&x).copied();
        let own = deletes_own_paste(
            &text,
            &into,
            &x,
            Some(&pasted_into),
            Some(at_paste),
            &cuts,
            now,
        );
        let got = unsaved_change(
            &text,
            &blocks,
            &touched,
            &HashMap::new(),
            &x,
            &HashMap::new(),
            own,
        );
        let expected = match n {
            0 => Unsaved::No,
            _ if child_below && n == 1 << 6 => Unsaved::BelowTheLine,
            _ => Unsaved::OfTheLine,
        };
        assert_eq!(
            got, expected,
            "not stated {not_stated}, other file {other_file}, cut unseen {cut_unseen}, no cut {no_cut}, changed before the cut {changed_before_cut}, after it {changed_after_cut}, child {child_below}, cut in the file of the paste {cut_here}"
        );
        free += usize::from(got == Unsaved::No);
    }
    assert_eq!(free, 1);
}

/// A line that Holon put back with a notice goes with the user's second
/// deletion only when each condition of [`deletes_the_put_back`] holds. All 512
/// inputs, so not a PBT.
#[test]
fn a_put_back_line_goes_only_when_the_user_deletes_it_again_and_saw_all_of_it() {
    let path = std::env::temp_dir().join("Notes.org");
    let x = EntityUri::block("x");
    let start = Instant::now();
    let at = |ms: u64| start + Duration::from_millis(ms);
    let (without, with) = (
        "#+ID: notes-page\n".to_string(),
        "#+ID: notes-page\n* x\n:PROPERTIES:\n:ID: x\n:END:\n".to_string(),
    );
    let text = |by, text: &str, began: u64| FileText {
        by,
        text: text.to_string(),
        change: 0,
        started: at(began),
        ended: at(began + 1),
        stayed: true,
    };
    let misses = [
        "no notice names the put-back",
        "Holon wrote the file without the line",
        "Holon wrote the line before the first deletion only",
        "the user pasted the line, Holon did not write it",
        "the user read no line",
        "the user did not see a change below the line",
        "the save is overruled",
        "the second save took nothing out",
        "Holon changed the line after the user's read",
    ];
    for n in 0..1usize << misses.len() {
        let miss: [bool; 9] = std::array::from_fn(|bit| n >> bit & 1 == 1);
        let [
            silent,
            not_stated,
            too_early,
            pasted,
            not_read,
            below_unseen,
            overruled,
            no_cut,
            changed,
        ] = miss;
        let by = if pasted { By::User } else { By::HolonReplace };
        let put_back = text(
            by,
            if not_stated { &without } else { &with },
            if too_early { 2 } else { 20 },
        );
        // Both saves leave the same text.
        let mut texts = vec![
            text(By::User, &without, 10),
            text(By::User, &without, 30),
            put_back,
        ];
        texts.sort_by_key(|t| t.ended);
        let first = Deletion {
            unsaved: Unsaved::OfTheLine,
            ..a_plain_deletion("x", path.clone(), &without)
        };
        let again = Deletion {
            read: (!not_read).then(|| (page("Notes"), vec![x.clone()])),
            unsaved: match below_unseen {
                true => Unsaved::BelowTheLine,
                false => Unsaved::No,
            },
            stale: overruled.then(|| page("Notes")),
            ..first.clone()
        };
        let mut cuts = HashMap::new();
        if !no_cut {
            cuts.insert((canonical(&path), x.clone()), Some(5));
        }
        let goes = deletes_the_put_back(
            &first,
            &again,
            &HashMap::from([(canonical(&path), texts)]),
            !silent,
            &cuts,
            Some(if changed { 6 } else { 5 }),
        );
        let missing: Vec<&str> = (0..misses.len())
            .filter(|bit| miss[*bit])
            .map(|bit| misses[bit])
            .collect();
        assert_eq!(
            goes,
            missing.is_empty(),
            "a put-back line goes: {missing:?}"
        );
    }
}

/// Holon moves d below a, the user deletes d from a read before that, and
/// Holon puts d back; then the steps `end`.
fn a_put_back_line_and_then(end: [Step; 2]) -> Vec<Step> {
    let below_a = Edit::Move {
        block: 3,
        to: 0,
        at: 0,
    };
    let feed = Step::Holon {
        before: 0,
        edits: Vec::new(),
        split: false,
        fault: None,
    };
    let delete = Step::DiskOf {
        block: "d",
        waits: false,
        start: Start::Leaf,
    };
    let [first, second] = end;
    vec![Step::HolonUnfed(vec![below_a]), delete, feed, first, second]
}

/// Fixed cases, not a PBT: the two ends of one order, with and without a second
/// deletion of the user; the random runner draws the steps.
#[test]
fn a_line_that_holon_put_back_may_go_only_with_a_second_deletion() {
    let delete = |block, start| Step::DiskOf {
        block,
        waits: false,
        start,
    };
    let used = || drawn(DELETED_AGAIN);
    on_a_fresh_rig(&a_put_back_line_and_then([
        delete("d", Start::LeafBelow("a")),
        Step::Settle,
    ]))
    .unwrap();
    assert_eq!(used(), 1, "the second deletion of d is not judged as one");
    on_a_fresh_rig(&a_put_back_line_and_then([
        Step::HolonMoveAtRest {
            block: "f",
            to: "e",
        },
        delete("b", Start::Leaf),
    ]))
    .unwrap();
    assert_eq!(used(), 1, "no second deletion of d");
}

/// A line of the store that no file states is red, also after a second
/// deletion of the user. A fixed case, not a PBT: the one input that
/// [`deletes_the_put_back`] does not take.
#[test]
fn a_put_back_line_that_the_store_keeps_must_stand_in_a_file() {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot(&errors).await;
        vault.settle().await;
        let (d, notes) = (EntityUri::block("d"), vault.at("Notes.org"));
        let with = std::fs::read_to_string(&notes).unwrap();
        let left = without_line(&with, "d");
        std::fs::write(&notes, &left).unwrap();
        for (by, text) in [
            (By::User, &left),
            (By::HolonReplace, &with),
            (By::User, &left),
        ] {
            tokio::time::sleep(Duration::from_millis(2)).await;
            vault.fs.seen(&notes, by, text, 0, Instant::now());
        }
        vault
            .store
            .taken_out
            .lock()
            .unwrap()
            .insert((canonical(&notes), d.clone()), None);
        vault
            .conditions
            .named
            .lock()
            .unwrap()
            .push((DELETED_CHANGED, d.clone()));
        let first = Deletion {
            unsaved: Unsaved::OfTheLine,
            below: HashSet::from([d.clone()]),
            ..a_plain_deletion("d", notes.clone(), &left)
        };
        let again = Deletion {
            read: Some((page("Notes"), vec![d.clone()])),
            ..a_plain_deletion("d", notes.clone(), &left)
        };
        let judged = |deleted: &[Deletion]| {
            put_back_wrong(&vault, deleted, &HashMap::new(), &HashSet::new()).wrong
        };
        let both = [first, again];
        assert_eq!(judged(&both), ["d is not back in a file"]);
        let blocks = vault.store.blocks();
        *vault.store.world.store.lock().unwrap() =
            blocks.iter().filter(|b| b.id != d).cloned().collect();
        assert!(judged(&both).is_empty(), "{:?}", judged(&both));
        assert_eq!(judged(&both[..1]).len(), 2, "{:?}", judged(&both[..1]));
    });
}
