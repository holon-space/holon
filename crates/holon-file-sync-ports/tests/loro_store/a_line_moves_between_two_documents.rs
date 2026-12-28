//! A line moves between the global document and the document of a shared
//! page: first a copy with new ids in the target, saved, then the source is
//! deleted. The SQL projection of the share goes on.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use holon_api::BlockWriteField;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::block::Block;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::EndNotKnown;
use holon_file_sync::store_port::Expect;
use holon_file_sync::store_port::LineNow;
use holon_file_sync::store_port::PageBelow;
use holon_file_sync::store_port::PageView;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoreChange;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StorePort;
use holon_file_sync::store_port::StoreRefusal;
use holon_file_sync::store_port::StoreVersion;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::store_port::WantedLine;
use holon_file_sync::store_port::Wants;
use holon_file_sync_ports::loro_store::LoroStore;
use holon_loro::CONTENT_RAW;
use holon_loro::LoroDocument;
use holon_loro::TREE_NAME;
use holon_loro::WriteOrigin;
use holon_loro::loro_share_backend::rehydrate_shared_trees;
use holon_loro::mergeable_child::ensure_map;
use holon_loro::mergeable_child::ensure_text;
use holon_loro::shared_tree::KindRecord;
use loro::ExportMode;
use loro::LoroDoc;
use loro::LoroValue;
use loro::TreeID;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;
use tempfile::TempDir;

use super::setup::Device;
use super::setup::RecordingSql;
use super::setup::Seen;
use super::setup::count;
use super::setup::counts;
use super::setup::open;
use super::setup::runtime;
use super::setup::seed;
use super::setup::uri;
use super::setup::word;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    SharedToPrivate,
    PrivateToShared,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    First,
    Middle,
    Last,
}

/// What happens between the two halves of the move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Between {
    Nothing,
    Restart,
    /// The second device edits the moved line in the share: the source when it
    /// is shared, else the copy.
    PeerEdit,
    PeerChild,
    PeerDelete,
}

#[derive(Clone, Debug)]
struct Draw {
    direction: Direction,
    /// Line `i + 1` of the moved sub-tree stands below line `parents[i]`.
    parents: Vec<usize>,
    slot: Slot,
    /// The projection of the share runs between the halves, before what
    /// `between` does.
    projected: bool,
    between: Between,
}

const DIRECTIONS: [Direction; 2] = [Direction::SharedToPrivate, Direction::PrivateToShared];
const SLOTS: [Slot; 3] = [Slot::First, Slot::Middle, Slot::Last];
const BETWEENS: [Between; 5] = [
    Between::Nothing,
    Between::Restart,
    Between::PeerEdit,
    Between::PeerChild,
    Between::PeerDelete,
];

/// One class of cases; the shape of the line and the projection are drawn.
fn draws(direction: Direction, slot: Slot, between: Between) -> impl Strategy<Value = Draw> {
    let parents =
        (1usize..=6).prop_flat_map(|size| (1..size).map(|i| (0..i).boxed()).collect::<Vec<_>>());
    (parents, any::<bool>()).prop_map(move |(parents, projected)| Draw {
        direction,
        parents,
        slot,
        projected,
        between,
    })
}

/// A fault that the variable `MOVE_FAULT` plants, to show that the oracle sees
/// it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    SourceDeletedFirst,
    ExpectsNotCompared,
}

fn planted_fault() -> Option<Fault> {
    let name = std::env::var("MOVE_FAULT").ok()?;
    Some(match name.as_str() {
        "source-deleted-first" => Fault::SourceDeletedFirst,
        "expects-not-compared" => Fault::ExpectsNotCompared,
        other => panic!("MOVE_FAULT names no fault: {other}"),
    })
}

/// The port, with the planted fault between it and the test. A change counts
/// once it is saved: after `Done` and before `save` a restart can miss it.
struct Port {
    inner: LoroStore,
    fault: Option<Fault>,
}

impl Port {
    async fn view(&self, pages: &[EntityUri]) -> Result<Vec<PageView>, EndNotKnown> {
        let wants = Wants {
            pages: pages.to_vec(),
            ..Wants::default()
        };
        Ok(self.inner.view(&wants).await?.pages)
    }

    /// Applies `change` and saves its document when it is done.
    async fn apply(&self, mut change: StoreChange) -> Result<Applied, EndNotKnown> {
        if self.fault == Some(Fault::ExpectsNotCompared) {
            change.expects.clear();
        }
        let doc = change.doc.clone();
        let applied = self.inner.apply(change).await?;
        if let Applied::Done(_) = applied {
            self.inner
                .save(&doc)
                .await
                .map_err(|r| EndNotKnown(format!("the save after the change: {r:?}")))?;
        }
        Ok(applied)
    }
}

fn open_device(
    dir: &Path,
    sql: &Arc<RecordingSql>,
    seen: &mut Seen,
    fault: Option<Fault>,
) -> Device<Port> {
    open(dir, sql, seen, |documents, backend, rows| Port {
        inner: LoroStore::new(
            documents.clone(),
            backend.clone(),
            rows,
            Arc::new(holon_api::SystemClock),
        ),
        fault,
    })
}

impl Device<Port> {
    /// Drop everything as a killed process does, and open the store again from
    /// the temp dir only, without its shares.
    async fn reopen(self, dir: &Path, sql: &Arc<RecordingSql>, seen: &mut Seen) -> Self {
        self.close_shares().await;
        self.backend.kill_workers().await.unwrap();
        drop(self);
        open_device(dir, sql, seen, None)
    }

    async fn restart(self, dir: &Path, sql: &Arc<RecordingSql>, seen: &mut Seen) -> Self {
        let device = self.reopen(dir, sql, seen).await;
        let global = device.global().await;
        // ALLOW(loro_doc_escape): rehydrate is async, so it cannot run inside
        // `with_read`; nothing writes the store before it returns.
        let raw = global.doc();
        rehydrate_shared_trees(&device.backend, &raw).await.unwrap();
        device
    }
}

// ---- the second device: a fork of the shared document ----

struct Peer {
    doc: LoroDoc,
}

impl Peer {
    fn fork(share: &LoroDocument) -> Self {
        let doc = share.with_read(|d| Ok(d.fork())).unwrap();
        doc.set_peer_id(0xB0B).unwrap();
        doc.get_tree(TREE_NAME).enable_fractional_index(0);
        Self { doc }
    }

    fn pull(&self, share: &LoroDocument) {
        let vv = self.doc.oplog_vv();
        let bytes = share
            .with_read(|d| Ok(d.export(ExportMode::updates(&vv))?))
            .unwrap();
        self.doc.import(&bytes).unwrap();
    }

    /// Through the import seam of the peer sync, under the same origin.
    fn push(&self, share: &LoroDocument) {
        let vv = share.with_read(|d| Ok(d.oplog_vv())).unwrap();
        let bytes = self.doc.export(ExportMode::updates(&vv)).unwrap();
        share
            .apply_update_with_origin(WriteOrigin::SyncImport, &bytes)
            .unwrap();
    }

    fn node(&self, id: &str) -> TreeID {
        let wanted = uri(id).to_string();
        holon_loro::build_tid_index(&self.doc)
            .into_iter()
            .find_map(|(tid, found)| (found == wanted).then_some(tid))
            .unwrap_or_else(|| panic!("the second device holds {id}"))
    }

    fn append(&self, id: &str, text: &str) {
        let meta = self
            .doc
            .get_tree(TREE_NAME)
            .get_meta(self.node(id))
            .unwrap();
        let content = ensure_text(&meta, CONTENT_RAW).unwrap();
        content.insert(content.len_unicode(), text).unwrap();
        self.doc.commit();
    }

    fn add_child(&self, parent: &str, id: &str) {
        let tree = self.doc.get_tree(TREE_NAME);
        let node = tree.create(Some(self.node(parent))).unwrap();
        holon_loro::write_stable_id(&self.doc, node, id).unwrap();
        ensure_text(&tree.get_meta(node).unwrap(), CONTENT_RAW)
            .unwrap()
            .insert(0, &word(id))
            .unwrap();
        self.doc.commit();
    }

    fn delete(&self, id: &str) {
        self.doc.get_tree(TREE_NAME).delete(self.node(id)).unwrap();
        self.doc.commit();
    }
}

// ---- one case ----

const HOME: &str = "home";
const SHARED: &str = "shared";
const PRIVATE: &str = "private";
const LAST: &str = "last";
const PEER_CHILD: &str = "c0";

struct Case {
    dir: TempDir,
    sql: Arc<RecordingSql>,
    seen: Seen,
    device: Device<Port>,
    shared_tree_id: String,
    peer: Peer,
    direction: Direction,
    /// The moved lines in document order, the root first.
    moved: Vec<String>,
}

impl Case {
    /// `home` holds the pages `private` and `shared`, then the line `last`. The
    /// source page holds `k0`, the moved sub-tree and `k1`; the target page
    /// holds `t0` and `t1`.
    async fn set_up(direction: Direction, parents: &[usize], fault: Option<Fault>) -> Self {
        let dir = TempDir::new().unwrap();
        let sql = Arc::new(RecordingSql::default());
        let mut seen = Seen::default();
        let device = open_device(dir.path(), &sql, &mut seen, fault);
        let (source, target) = match direction {
            Direction::SharedToPrivate => (SHARED, PRIVATE),
            Direction::PrivateToShared => (PRIVATE, SHARED),
        };
        let node = |id: &str, parent: &str, page: bool| {
            (id.to_string(), Some(parent.to_string()), word(id), page)
        };
        let mut nodes = vec![
            (HOME.to_string(), None, word(HOME), true),
            node(PRIVATE, HOME, true),
            node(SHARED, HOME, true),
            node("k0", source, false),
            node("m0", source, false),
            node("k1", source, false),
            node("t0", target, false),
            node("t1", target, false),
        ];
        for (i, parent) in parents.iter().enumerate() {
            nodes.push(node(&format!("m{}", i + 1), &format!("m{parent}"), false));
        }
        seed(&*device.global().await, &nodes);
        let (shared_tree_id, _) = device.share_page(SHARED).await;
        let after_the_mount = StoredBlock {
            block: Block::new_text(uri(LAST), uri(HOME), word(LAST)),
            place: Place {
                parent: uri(HOME),
                after: Some(uri(SHARED)),
            },
        };
        let last = device.store.apply(StoreChange {
            doc: StoreDoc::Global,
            expects: vec![(StoreDoc::Global, Expect::Absent(uri(LAST)))],
            writes: vec![BlockWrite::Create {
                block: Box::new(after_the_mount),
                moved_from: None,
            }],
        });
        let last = last.await.unwrap();
        assert!(matches!(last, Applied::Done(_)), "{last:?}");
        device.settle().await;
        let peer = Peer::fork(&device.share(&shared_tree_id));
        Self {
            moved: pre_order(parents),
            dir,
            sql,
            seen,
            device,
            shared_tree_id,
            peer,
            direction,
        }
    }

    fn source_page(&self) -> EntityUri {
        uri(match self.direction {
            Direction::SharedToPrivate => SHARED,
            Direction::PrivateToShared => PRIVATE,
        })
    }

    fn target_page(&self) -> EntityUri {
        uri(match self.direction {
            Direction::SharedToPrivate => PRIVATE,
            Direction::PrivateToShared => SHARED,
        })
    }

    /// The source and the target page. The mount of the shared page keeps its
    /// place in `home`, and the line after it names the page as its neighbour.
    async fn pages(&self) -> (Vec<StoredBlock>, Vec<StoredBlock>) {
        let views = self
            .device
            .store
            .view(&[uri(SHARED), uri(PRIVATE), uri(LAST)])
            .await
            .unwrap();
        let of_global = wants(&[uri(PRIVATE)], &[uri(LAST)], None);
        let seen = self.device.store.inner.view(&of_global).await.unwrap();
        assert_eq!(
            seen.holds.len(),
            1,
            "it names only the document of its page"
        );
        assert!(seen.has_shares, "and says that there is another one");
        let [shared, private, line] = <[PageView; 3]>::try_from(views).unwrap();
        assert_eq!(line, PageView::Absent, "a line is no page");
        let [shared, private] = [shared, private].map(loaded);
        let LineNow::Elsewhere { block: last, .. } = &seen.lines[&uri(LAST)] else {
            panic!("{:?}", seen.lines);
        };
        let in_home = |after: &str| Place {
            parent: uri(HOME),
            after: Some(uri(after)),
        };
        assert_eq!(
            shared.0,
            Some(in_home(PRIVATE)),
            "the mount keeps its place"
        );
        assert_eq!(private.0, None, "a private page has no mount");
        assert_eq!(last.place, in_home(SHARED), "the line after the mount");
        match self.direction {
            Direction::SharedToPrivate => (shared.1, private.1),
            Direction::PrivateToShared => (private.1, shared.1),
        }
    }

    async fn restart(self) -> Self {
        let Case {
            dir,
            sql,
            mut seen,
            device,
            shared_tree_id,
            peer,
            direction,
            moved,
        } = self;
        let device = device.restart(dir.path(), &sql, &mut seen).await;
        Case {
            dir,
            sql,
            seen,
            device,
            shared_tree_id,
            peer,
            direction,
            moved,
        }
    }

    fn share(&self) -> LoroDocument {
        self.device.share(&self.shared_tree_id)
    }

    /// The line of the shared page that the move does not touch.
    fn other_shared_line(&self) -> &'static str {
        match self.direction {
            Direction::SharedToPrivate => "k0",
            Direction::PrivateToShared => "t0",
        }
    }
}

fn pre_order(parents: &[usize]) -> Vec<String> {
    fn visit(at: usize, parents: &[usize], out: &mut Vec<String>) {
        out.push(format!("m{at}"));
        for (i, p) in parents.iter().enumerate() {
            if *p == at {
                visit(i + 1, parents, out);
            }
        }
    }
    let mut out = Vec::new();
    visit(0, parents, &mut out);
    out
}

/// The mount and the blocks of a page.
fn loaded(view: PageView) -> (Option<Place>, Vec<StoredBlock>) {
    match view {
        PageView::Loaded { mount, blocks, .. } => (mount, blocks),
        other => panic!("the page is not loaded: {other:?}"),
    }
}

/// `root` and every block below it, from a page in document order.
fn subtree_in(blocks: &[StoredBlock], root: &EntityUri) -> Option<Vec<StoredBlock>> {
    let start = blocks.iter().position(|b| b.block.id == *root)?;
    let mut ids: BTreeSet<EntityUri> = BTreeSet::from([root.clone()]);
    let mut out = vec![blocks[start].clone()];
    for b in &blocks[start + 1..] {
        if !ids.contains(&b.place.parent) {
            break;
        }
        ids.insert(b.block.id.clone());
        out.push(b.clone());
    }
    Some(out)
}

// ---- what the core will do ----

struct Move {
    source_doc: StoreDoc,
    target_doc: StoreDoc,
    source_page: EntityUri,
    target_page: EntityUri,
    root: EntityUri,
    anchor: Option<EntityUri>,
    /// The source sub-tree as the last copy saw it.
    copied: Option<Vec<StoredBlock>>,
}

impl Move {
    fn new_id(&self, old: &EntityUri) -> EntityUri {
        uri(&format!("{}-n", old.id()))
    }

    /// Brings the source sub-tree to the target: creates what is not there,
    /// sets the text of what changed.
    fn copy(&self, source: &[StoredBlock], target: &[StoredBlock]) -> StoreChange {
        let in_target: HashMap<&EntityUri, &StoredBlock> =
            target.iter().map(|b| (&b.block.id, b)).collect();
        let mut expects = vec![(
            self.source_doc.clone(),
            Expect::Subtree {
                blocks: source.to_vec(),
                pages: vec![],
            },
        )];
        if let Some(anchor) = &self.anchor {
            expects.push((
                self.target_doc.clone(),
                Expect::Place {
                    block: anchor.clone(),
                    place: in_target[anchor].place.clone(),
                },
            ));
        }
        let mut writes = Vec::new();
        for stored in source {
            let new = self.new_id(&stored.block.id);
            match in_target.get(&new) {
                Some(copy) => {
                    expects.push((
                        self.target_doc.clone(),
                        Expect::Field {
                            block: new.clone(),
                            field: BlockWriteField::Content,
                            value: Some(Value::String(copy.block.content.clone())),
                        },
                    ));
                    if copy.block.content != stored.block.content {
                        writes.push(BlockWrite::SetField {
                            block: new,
                            field: BlockWriteField::Content,
                            value: Some(Value::String(stored.block.content.clone())),
                        });
                    }
                }
                None => {
                    for doc in [&self.source_doc, &self.target_doc] {
                        expects.push((doc.clone(), Expect::Absent(new.clone())));
                    }
                    let place = if stored.block.id == self.root {
                        Place {
                            parent: self.target_page.clone(),
                            after: self.anchor.clone(),
                        }
                    } else {
                        Place {
                            parent: self.new_id(&stored.place.parent),
                            after: stored.place.after.as_ref().map(|a| self.new_id(a)),
                        }
                    };
                    let mut block = stored.block.clone();
                    block.id = new;
                    block.parent_id = place.parent.clone();
                    writes.push(BlockWrite::Create {
                        block: Box::new(StoredBlock { block, place }),
                        moved_from: None,
                    });
                }
            }
        }
        StoreChange {
            doc: self.target_doc.clone(),
            expects,
            writes,
        }
    }

    fn remove(&self, copied: &[StoredBlock]) -> StoreChange {
        StoreChange {
            doc: self.source_doc.clone(),
            expects: vec![(
                self.source_doc.clone(),
                Expect::Subtree {
                    blocks: copied.to_vec(),
                    pages: vec![],
                },
            )],
            writes: vec![BlockWrite::Delete(self.root.clone())],
        }
    }
}

async fn view_pages(store: &Port, mv: &Move) -> (Vec<StoredBlock>, Vec<StoredBlock>) {
    let views = store
        .view(&[mv.source_page.clone(), mv.target_page.clone()])
        .await
        .unwrap();
    let [source, target] = <[PageView; 2]>::try_from(views).unwrap();
    (loaded(source).1, loaded(target).1)
}

/// The first half: copy the source sub-tree to the target. Nobody else writes,
/// so the copy lands at once.
async fn first_half(store: &Port, mv: &mut Move) {
    let (source, target) = view_pages(store, mv).await;
    let sub = subtree_in(&source, &mv.root).expect("the source holds the line");
    let first = if store.fault == Some(Fault::SourceDeletedFirst) {
        mv.remove(&sub)
    } else {
        mv.copy(&sub, &target)
    };
    let first = store.apply(first).await.unwrap();
    assert!(matches!(first, Applied::Done(_)), "{first:?}");
    mv.copied = Some(sub);
}

/// The second half, decided on the view of the first: delete the source if
/// it still holds what was copied. On `Stale`, view again and bring what is
/// new to the target first. Returns every `Stale`.
async fn second_half(case: &Case, mv: &mut Move) -> Vec<Vec<EntityUri>> {
    let store = &case.device.store;
    let mut stales = Vec::new();
    for _ in 0..5 {
        let before = case.device.frontiers(&case.shared_tree_id).await;
        let copied = mv.copied.clone().expect("the first half copied");
        match store.apply(mv.remove(&copied)).await.unwrap() {
            Applied::Done(_) => return stales,
            Applied::Stale(ids) => {
                let after = case.device.frontiers(&case.shared_tree_id).await;
                assert_eq!(before, after, "a Stale change wrote to a document");
                stales.push(ids);
            }
            Applied::Never(r) => panic!("the removal can never land: {r}"),
        }
        let (source, target) = view_pages(store, mv).await;
        let Some(sub) = subtree_in(&source, &mv.root) else {
            return stales;
        };
        if sub != copied {
            let copy = store.apply(mv.copy(&sub, &target)).await.unwrap();
            assert!(
                matches!(copy, Applied::Done(_)),
                "nobody else writes: {copy:?}"
            );
            mv.copied = Some(sub);
        }
    }
    panic!("the move stayed stale five times");
}

fn words_of(blocks: &[StoredBlock]) -> BTreeMap<String, usize> {
    let mut out = BTreeMap::new();
    for b in blocks {
        for w in b.block.content.split_whitespace() {
            *out.entry(w.to_string()).or_default() += 1;
        }
    }
    out
}

/// Each block with its parent, in document order; a copy goes by the id of its
/// source.
fn shape(blocks: &[StoredBlock]) -> Vec<(String, String)> {
    let name = |id: &EntityUri| id.id().trim_end_matches("-n").to_string();
    blocks
        .iter()
        .map(|b| (name(&b.block.id), name(&b.place.parent)))
        .collect()
}

fn children_of(blocks: &[StoredBlock], page: &EntityUri) -> Vec<String> {
    blocks
        .iter()
        .filter(|b| b.place.parent == *page)
        .map(|b| b.block.id.id().to_string())
        .collect()
}

fn the_move(case: &Case, slot: Slot) -> Move {
    let share = StoreDoc::Share(case.shared_tree_id.clone());
    let (source_doc, target_doc) = match case.direction {
        Direction::SharedToPrivate => (share, StoreDoc::Global),
        Direction::PrivateToShared => (StoreDoc::Global, share),
    };
    Move {
        source_doc,
        target_doc,
        source_page: case.source_page(),
        target_page: case.target_page(),
        root: uri("m0"),
        anchor: match slot {
            Slot::First => None,
            Slot::Middle => Some(uri("t0")),
            Slot::Last => Some(uri("t1")),
        },
        copied: None,
    }
}

async fn one_move(draw: Draw) {
    let mut case = Case::set_up(draw.direction, &draw.parents, planted_fault()).await;
    let mut mv = the_move(&case, draw.slot);
    let (source_before, _) = case.pages().await;

    first_half(&case.device.store, &mut mv).await;
    let (source, target) = case.pages().await;
    assert_eq!(source, source_before, "the first half changed the source");
    let target_words = words_of(&target);
    for id in &case.moved {
        assert_eq!(
            target_words.get(&word(id)),
            Some(&1),
            "{id} is in the target"
        );
    }

    if draw.projected {
        case.device.settle().await;
        if draw.direction == Direction::PrivateToShared {
            let rows = case.sql.contents();
            for id in &case.moved {
                let copy = uri(&format!("{id}-n")).to_string();
                assert!(rows.contains_key(&copy), "{copy} is in SQL");
            }
        }
    }

    // The line on its way, as the second device sees it.
    let peer_line = match case.direction {
        Direction::SharedToPrivate => "m0".to_string(),
        Direction::PrivateToShared => "m0-n".to_string(),
    };
    let mut expected_stale = Vec::new();
    match draw.between {
        Between::Nothing => {}
        Between::Restart => {
            case = case.restart().await;
            let (_, target) = case.pages().await;
            let target_words = words_of(&target);
            for id in &case.moved {
                assert_eq!(
                    target_words.get(&word(id)),
                    Some(&1),
                    "{id}: what the save promised is on the disk"
                );
            }
        }
        Between::PeerEdit => {
            case.peer.pull(&case.share());
            case.peer.append(&peer_line, " wpeeredit");
            case.peer.push(&case.share());
            expected_stale = vec![vec![uri("m0")]];
        }
        Between::PeerChild => {
            case.peer.pull(&case.share());
            case.peer.add_child(&peer_line, PEER_CHILD);
            case.peer.push(&case.share());
            expected_stale = vec![vec![uri(PEER_CHILD)]];
        }
        Between::PeerDelete => {
            case.peer.pull(&case.share());
            case.peer.delete(&peer_line);
            case.peer.push(&case.share());
            let mut all: Vec<EntityUri> = case.moved.iter().map(|id| uri(id)).collect();
            all.sort_by(|a, b| a.as_str().cmp(b.as_str()));
            expected_stale = vec![all];
        }
    }
    if draw.direction == Direction::PrivateToShared {
        // The second device cannot reach the private source.
        expected_stale.clear();
    }

    let stales = second_half(&case, &mut mv).await;
    assert_eq!(
        stales, expected_stale,
        "Stale names exactly the blocks the second device changed"
    );

    // The end.
    let (source, target) = case.pages().await;
    let copy_deleted =
        draw.between == Between::PeerDelete && draw.direction == Direction::PrivateToShared;
    let mut typed: Vec<String> = [SHARED, PRIVATE, "k0", "k1", "t0", "t1"].map(word).to_vec();
    if !copy_deleted {
        typed.extend(case.moved.iter().map(|id| word(id)));
    }
    match draw.between {
        Between::PeerEdit => typed.push("wpeeredit".into()),
        Between::PeerChild => typed.push(word(PEER_CHILD)),
        Between::Nothing | Between::Restart | Between::PeerDelete => {}
    }
    let all_words = words_of(&[source.clone(), target.clone()].concat());
    let each_once: BTreeMap<String, usize> = typed.into_iter().map(|w| (w, 1)).collect();
    assert_eq!(all_words, each_once, "each word lives once");

    assert_eq!(children_of(&source, &case.source_page()), ["k0", "k1"]);
    let mut target_lines = match draw.slot {
        Slot::First => vec!["m0-n", "t0", "t1"],
        Slot::Middle => vec!["t0", "m0-n", "t1"],
        Slot::Last => vec!["t0", "t1", "m0-n"],
    };
    if copy_deleted {
        target_lines.retain(|id| *id != "m0-n");
    } else {
        let moved = subtree_in(&source_before, &uri("m0")).unwrap();
        let mut expected = shape(&moved);
        expected[0].1 = case.target_page().id().to_string();
        if draw.between == Between::PeerChild {
            expected.push((PEER_CHILD.to_string(), "m0".to_string()));
        }
        let copy = subtree_in(&target, &uri("m0-n")).expect("the copy is in the target");
        assert_eq!(shape(&copy), expected, "the moved lines keep their shape");
    }
    assert_eq!(
        children_of(&target, &case.target_page()),
        target_lines,
        "the drawn place"
    );

    // A later edit of the second device reaches SQL.
    let later = case.other_shared_line();
    case.peer.pull(&case.share());
    case.peer.append(later, " wlater");
    case.peer.push(&case.share());
    case.device.settle().await;
    let (mount, shared) = loaded(
        case.device
            .store
            .view(&[uri(SHARED)])
            .await
            .unwrap()
            .remove(0),
    );
    let mount = mount.expect("the shared page is mounted");
    let in_doc: BTreeMap<String, (String, String)> = shared
        .iter()
        .map(|b| {
            let parent = if b.block.id == uri(SHARED) {
                &mount.parent
            } else {
                &b.place.parent
            };
            (
                b.block.id.to_string(),
                (parent.to_string(), b.block.content.clone()),
            )
        })
        .collect();
    assert_eq!(
        case.sql.contents(),
        in_doc,
        "SQL holds the share as its document"
    );
    assert!(in_doc[&uri(later).to_string()].1.contains("wlater"));
    let faults = case.seen.projection_faults();
    assert!(faults.is_empty(), "no projection fault: {faults:?}");

    case.device.close_shares().await;

    count(format!("{:?}, {:?}", draw.direction, draw.between));
    count(format!("slot {:?}", draw.slot));
    count(format!("projected between the halves: {}", draw.projected));
    let lines = if draw.parents.is_empty() {
        "alone"
    } else {
        "sub-tree"
    };
    count(format!("line {lines}"));
    if !stales.is_empty() {
        count(format!("end: Stale after {:?}", draw.between));
    }
    if copy_deleted {
        count("end: the delete of the copy wins".into());
    }
}

#[test]
fn a_line_moves_between_two_documents_while_the_share_projects() {
    let mut result = Ok(());
    for direction in DIRECTIONS {
        for slot in SLOTS {
            for between in BETWEENS {
                let mut runner = TestRunner::new(Config {
                    cases: 2,
                    failure_persistence: None,
                    ..Config::default()
                });
                result = result.and_then(|()| {
                    runner.run(&draws(direction, slot, between), |draw| {
                        runtime().block_on(one_move(draw));
                        Ok(())
                    })
                });
            }
        }
    }
    let counts = counts().lock().unwrap().clone();
    for (key, n) in &counts {
        println!("COUNT {key}: {n}");
    }
    if let Err(e) = result {
        panic!("{e}");
    }
    let mut keys = vec!["end: the delete of the copy wins".to_string()];
    for d in DIRECTIONS {
        for b in BETWEENS {
            keys.push(format!("{d:?}, {b:?}"));
        }
    }
    for b in [Between::PeerEdit, Between::PeerChild, Between::PeerDelete] {
        keys.push(format!("end: Stale after {b:?}"));
    }
    for s in SLOTS {
        keys.push(format!("slot {s:?}"));
    }
    for p in [true, false] {
        keys.push(format!("projected between the halves: {p}"));
    }
    for l in ["alone", "sub-tree"] {
        keys.push(format!("line {l}"));
    }
    for key in keys {
        assert!(
            counts.get(&key).copied().unwrap_or(0) > 0,
            "{key} never came up"
        );
    }
}

/// Exhaustive over the two directions and the two forms of a paste, not a
/// property: the input is the line `m0` with `m1` below it. A change whose
/// lines stand in two documents is refused whole, and its answer is final when
/// every document is locked.
#[test]
fn a_change_with_lines_of_two_documents_does_nothing() {
    runtime().block_on(async {
        for direction in DIRECTIONS {
            let case = Case::set_up(direction, &[0], None).await;
            let store = &case.device.store;
            let mv = the_move(&case, Slot::Last);
            let (source, target) = view_pages(store, &mv).await;
            let sub = subtree_in(&source, &mv.root).unwrap();
            let at_the_end = Place {
                parent: mv.target_page.clone(),
                after: mv.anchor.clone(),
            };
            let old_place = Expect::Place {
                block: mv.root.clone(),
                place: sub[0].place.clone(),
            };
            let whole = Expect::Subtree {
                blocks: sub.clone(),
                pages: vec![],
            };
            let moves = BlockWrite::Move {
                block: mv.root.clone(),
                place: at_the_end.clone(),
            };
            let copy = new_line("n0", &mv.target_page, mv.anchor.as_ref());
            for (name, expects, writes) in [
                ("the line moves", vec![old_place], vec![moves]),
                (
                    "a copy, then the deletion",
                    vec![Expect::Absent(uri("n0")), whole.clone()],
                    vec![copy, BlockWrite::Delete(mv.root.clone())],
                ),
            ] {
                let change = StoreChange {
                    doc: mv.target_doc.clone(),
                    expects: expects
                        .into_iter()
                        .map(|e| (mv.target_doc.clone(), e))
                        .collect(),
                    writes,
                };
                let alone = store.apply(change.clone()).await.unwrap();
                let locked = store
                    .inner
                    .apply_decided(&Wants::default(), Box::new(move |_| Some(change)))
                    .await
                    .unwrap();
                println!("TWODOCS {direction:?}, {name}: {alone:?}, all locked {locked:?}");
                assert!(!matches!(alone, Applied::Done(_)), "{name}: {alone:?}");
                let across = StoreRefusal::AcrossDocuments {
                    block: mv.root.clone(),
                };
                assert_eq!(
                    locked,
                    Some(Applied::Never(across)),
                    "{direction:?}, {name}"
                );
                let now = view_pages(store, &mv).await;
                assert_eq!(now, (source.clone(), target.clone()), "{name}: no half");
            }

            // The rows of the global document are not projected here.
            if direction == Direction::SharedToPrivate {
                let same_id = StoreChange {
                    doc: mv.target_doc.clone(),
                    expects: vec![(mv.target_doc.clone(), Expect::Absent(mv.root.clone()))],
                    writes: vec![new_line("m0", &mv.target_page, mv.anchor.as_ref())],
                };
                let applied = store.apply(same_id).await.unwrap();
                assert_eq!(applied, Applied::Stale(vec![mv.root.clone()]));
                assert_eq!(view_pages(store, &mv).await, (source, target));
            }
            case.device.close_shares().await;
        }
    });
}

/// The documents that a line is cut from and pasted into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    SharedToPrivate,
    PrivateToShared,
    SharedToShared,
}

/// Exhaustive over the three ways and the two calls of the port, not a
/// property: the input is the line `m0` with `m1` below it. A line is cut, and
/// pasted at once with the id that its file kept. The first call lands it, so
/// nobody is told of a delay, and no projection stops.
#[test]
fn a_cut_line_that_keeps_its_id_arrives_in_the_projection_too() {
    runtime().block_on(async {
        let mut wrong = Vec::new();
        for way in [
            Way::SharedToPrivate,
            Way::PrivateToShared,
            Way::SharedToShared,
        ] {
            for decided in [false, true] {
                let name = format!("{way:?}, decided under the lock: {decided}");
                wrong.extend(
                    cut_and_paste(way, decided, false)
                        .await
                        .map(|w| format!("{name}: {w}")),
                );
            }
        }
        assert_eq!(wrong, Vec::<String>::new());
    });
}

/// Exhaustive as above. The projection takes no row away, so the paste answers
/// `Stale` and lands once the projection runs again.
#[test]
fn a_cut_line_waits_for_a_projection_that_does_not_run() {
    runtime().block_on(async {
        for way in [Way::SharedToPrivate, Way::SharedToShared] {
            for decided in [false, true] {
                assert_eq!(cut_and_paste(way, decided, true).await, None);
            }
        }
    });
}

async fn cut_and_paste(way: Way, decided: bool, broken: bool) -> Option<String> {
    let direction = match way {
        Way::SharedToPrivate | Way::SharedToShared => Direction::SharedToPrivate,
        Way::PrivateToShared => Direction::PrivateToShared,
    };
    let mut case = Case::set_up(direction, &[0], None).await;
    let mut mv = the_move(&case, Slot::Last);
    if way == Way::SharedToShared {
        let (id, _) = case.device.share_page(PRIVATE).await;
        case.device.settle().await;
        mv.target_doc = StoreDoc::Share(id);
    }
    let store = &case.device.store;
    let (source, _) = view_pages(store, &mv).await;
    let sub = subtree_in(&source, &mv.root).unwrap();
    let ids: Vec<EntityUri> = sub.iter().map(|b| b.block.id.clone()).collect();
    let mut places = vec![Place {
        parent: mv.target_page.clone(),
        after: mv.anchor.clone(),
    }];
    places.extend(sub[1..].iter().map(|b| b.place.clone()));
    let paste = StoreChange {
        doc: mv.target_doc.clone(),
        expects: ids
            .iter()
            .map(|id| (mv.target_doc.clone(), Expect::Absent(id.clone())))
            .collect(),
        writes: sub
            .iter()
            .zip(places)
            .map(|(line, place)| {
                let mut block = line.block.clone();
                block.parent_id = place.parent.clone();
                BlockWrite::Create {
                    block: Box::new(StoredBlock { block, place }),
                    moved_from: None,
                }
            })
            .collect(),
    };
    let wants = Wants {
        lines: ids
            .iter()
            .map(|id| WantedLine {
                line: id.clone(),
                in_base: false,
            })
            .collect(),
        ..Wants::default()
    };
    let try_paste = || async {
        let change = paste.clone();
        if !decided {
            return store.inner.apply(change).await.unwrap();
        }
        let applied = store
            .inner
            .apply_decided(&wants, Box::new(move |_| Some(change)));
        applied.await.unwrap().expect("the change was decided")
    };
    let has_rows = || {
        let rows = case.sql.contents();
        ids.iter()
            .filter(|id| rows.contains_key(id.as_str()))
            .count()
    };

    case.sql.broken.store(broken, Ordering::SeqCst);
    let cut = store.apply(mv.remove(&sub)).await.unwrap();
    assert!(matches!(cut, Applied::Done(_)), "{cut:?}");
    println!(
        "CUTPASTE {way:?} {decided}: after the cut {} rows",
        has_rows()
    );
    let first = try_paste().await;
    println!(
        "CUTPASTE {way:?} {decided}: {first:?}, then {} rows",
        has_rows()
    );
    if broken {
        assert_eq!(first, Applied::Stale(ids.clone()));
        assert_eq!(subtree_in(&view_pages(store, &mv).await.1, &mv.root), None);
        case.sql.broken.store(false, Ordering::SeqCst);
        // A failed projection runs again with the next commit.
        case.peer.append(case.other_shared_line(), " wnext");
        case.peer.push(&case.share());
        case.device.settle().await;
        let second = try_paste().await;
        assert!(matches!(second, Applied::Done(_)), "{second:?}");
        assert!(!case.seen.projection_faults().is_empty(), "it was broken");
        case.device.close_shares().await;
        return None;
    }
    assert!(matches!(first, Applied::Done(_)), "{first:?}");
    case.device.settle().await;

    let (source, target) = view_pages(store, &mv).await;
    assert_eq!(subtree_in(&source, &mv.root), None);
    let there = subtree_in(&target, &mv.root).expect("the line is on its new page");
    assert_eq!(shape(&there).len(), 2);
    let rows = case.sql.contents();
    let page = rows
        .get(uri("t1").as_str())
        .map(|(parent, _)| parent.clone());
    let row = rows.get(mv.root.as_str()).map(|(parent, _)| parent.clone());
    // A line of the global document has no row here.
    let wanted = (mv.target_doc != StoreDoc::Global)
        .then_some(page)
        .flatten();
    let faults = case.seen.projection_faults();
    println!("CUTPASTE {way:?} {decided}: the row of m0 below {row:?}, {faults:?}");
    case.device.close_shares().await;
    (!faults.is_empty() || row != wanted)
        .then(|| format!("the row is below {row:?}, not {wanted:?}; {faults:?}"))
}

/// The record of the mount of the shared page, as a mount written before
/// kinds were recorded, or with a kind that does not parse, carries it.
#[derive(Clone, Copy, Debug)]
enum MountRecord {
    Readable,
    Unrecorded,
    Unreadable,
    /// The mount is deleted: the share is still loaded, but holds no line.
    Gone,
    /// A second live mount places the same share.
    Twice,
}

fn set_mount_record(global: &LoroDocument, record: MountRecord) {
    global
        .with_write(WriteOrigin::BlockOps, |txn| {
            let doc = txn.doc();
            let tree = doc.get_tree(TREE_NAME);
            let mounts = holon_loro::shared_tree::live_mounts(doc);
            let [mount] =
                <[TreeID; 1]>::try_from(mounts.into_iter().collect::<Vec<_>>()).expect("one mount");
            let meta = tree.get_meta(mount)?;
            match record {
                MountRecord::Gone => {
                    tree.delete(mount)?;
                    return Ok(());
                }
                MountRecord::Twice => {
                    let twin = tree.create(None)?;
                    let twin_meta = tree.get_meta(twin)?;
                    for (key, value) in meta.get_deep_value().into_map().unwrap().iter() {
                        twin_meta.insert(key, value.clone())?;
                    }
                    return Ok(());
                }
                MountRecord::Readable => {}
                MountRecord::Unrecorded => {
                    meta.delete("kind")?;
                    meta.delete("root")?;
                }
                MountRecord::Unreadable => meta.insert("kind", "neither page nor block")?,
            }
            let info = holon_loro::shared_tree::read_mount_info(&tree, mount)?
                .expect("the node is still a mount");
            assert_eq!(
                matches!(info.kind, KindRecord::Recorded(_)),
                matches!(record, MountRecord::Readable),
                "the planted record: {:?}",
                info.kind
            );
            Ok(())
        })
        .unwrap();
}

/// Exhaustive over the three records, not a property: the input is the record
/// alone. `Absent` is the word on which a file is deleted, so a mount that
/// does not say which page it places turns it into `OrderNotKnown`.
#[test]
fn a_mount_without_a_readable_kind_makes_no_page_absent() {
    runtime().block_on(async {
        for record in [
            MountRecord::Readable,
            MountRecord::Unrecorded,
            MountRecord::Unreadable,
            MountRecord::Gone,
            MountRecord::Twice,
        ] {
            let case = Case::set_up(Direction::SharedToPrivate, &[], None).await;
            let before = Wants {
                pages: vec![uri(SHARED)],
                ..Wants::default()
            };
            let known = case.device.store.inner.view(&before).await.unwrap().version;
            set_mount_record(&*case.device.global().await, record);
            let views = case
                .device
                .store
                .view(&[uri("nowhere"), uri(PRIVATE)])
                .await
                .unwrap();
            let [nowhere, private] = <[PageView; 2]>::try_from(views).unwrap();
            let expected = match record {
                MountRecord::Readable | MountRecord::Gone | MountRecord::Twice => PageView::Absent,
                MountRecord::Unrecorded | MountRecord::Unreadable => PageView::OrderNotKnown,
            };
            assert_eq!(
                nowhere, expected,
                "{record:?}: a page that no document holds"
            );
            assert!(
                matches!(private, PageView::Loaded { .. }),
                "{record:?}: a page that the global document holds stays loaded"
            );
            let shared = case
                .device
                .store
                .inner
                .view(&Wants {
                    pages: vec![uri(SHARED)],
                    lines: vec![WantedLine {
                        line: uri(SHARED),
                        in_base: true,
                    }],
                    known: Some(known),
                })
                .await
                .unwrap();
            let line = &shared.lines[&uri(SHARED)];
            match record {
                MountRecord::Gone => {
                    assert_eq!(shared.pages[0], PageView::Absent, "a share without a mount");
                    assert_eq!(*line, LineNow::Deleted, "a share without a mount");
                }
                MountRecord::Twice => {
                    assert_eq!(
                        shared.pages[0],
                        PageView::OrderNotKnown,
                        "a share with two mounts"
                    );
                    assert!(
                        matches!(line, LineNow::Here(_)),
                        "a share with two mounts: {line:?}"
                    );
                }
                MountRecord::Readable | MountRecord::Unrecorded | MountRecord::Unreadable => {}
            }
            case.device.close_shares().await;
        }
    });
}

/// One fixed case, not a property: the input is the one tree of `Case`.
/// `home` holds the page `private`, the mount of `shared` and the line
/// `last`. A delete of `home` keeps both pages: it is refused while one is
/// below, and the mount moves without a write into the share.
#[test]
fn a_page_below_a_deleted_line_stays() {
    runtime().block_on(async {
        let case = Case::set_up(Direction::SharedToPrivate, &[], None).await;
        let store = &case.device.store;
        let [home] = <[PageView; 1]>::try_from(store.view(&[uri(HOME)]).await.unwrap()).unwrap();
        let PageView::Loaded { blocks, below, .. } = home else {
            panic!("home is not loaded: {home:?}");
        };
        let in_home = |page: &str, after: Option<&str>| PageBelow {
            page: uri(page),
            place: Place {
                parent: uri(HOME),
                after: after.map(uri),
            },
        };
        let pages = vec![in_home(PRIVATE, None), in_home(SHARED, Some(PRIVATE))];
        assert_eq!(below, pages, "a page and a mount below home");
        let at_root = |after: Option<&str>| Place {
            parent: EntityUri::no_parent(),
            after: after.map(uri),
        };
        let delete = |moves: Vec<BlockWrite>| {
            let mut writes = moves;
            writes.push(BlockWrite::Delete(uri(HOME)));
            StoreChange {
                doc: StoreDoc::Global,
                expects: vec![(
                    StoreDoc::Global,
                    Expect::Subtree {
                        blocks: blocks.clone(),
                        pages: pages.clone(),
                    },
                )],
                writes,
            }
        };
        let private_away = BlockWrite::Move {
            block: uri(PRIVATE),
            place: at_root(None),
        };
        let applied = store
            .apply(delete(vec![private_away.clone()]))
            .await
            .unwrap();
        assert_eq!(
            applied,
            Applied::Never(StoreRefusal::PageBelow {
                deleted: uri(HOME),
                page: uri(SHARED),
            }),
            "the mount is still below"
        );
        let share_ops = case.share().with_read(|d| Ok(d.len_ops())).unwrap();
        let shared_away = BlockWrite::Move {
            block: uri(SHARED),
            place: at_root(Some(PRIVATE)),
        };
        let applied = store
            .apply(delete(vec![private_away, shared_away]))
            .await
            .unwrap();
        assert!(matches!(applied, Applied::Done(_)), "{applied:?}");
        let views = store
            .view(&[uri(HOME), uri(PRIVATE), uri(SHARED)])
            .await
            .unwrap();
        let [home, private, shared] = <[PageView; 3]>::try_from(views).unwrap();
        assert_eq!(home, PageView::Absent);
        let (mount, _) = loaded(private);
        assert_eq!(mount, None);
        let (mount, _) = loaded(shared);
        assert_eq!(mount, Some(at_root(Some(PRIVATE))), "the mount moved");
        assert_eq!(
            case.share().with_read(|d| Ok(d.len_ops())).unwrap(),
            share_ops,
            "no write into the shared document"
        );
        count("page below a deleted line: refused, then moved away".into());
        case.device.close_shares().await;
    });
}

// ---- the page of a shared block ----

fn text_of(value: &str) -> Option<Value> {
    Some(Value::String(value.into()))
}

fn new_line(id: &str, parent: &EntityUri, after: Option<&EntityUri>) -> BlockWrite {
    BlockWrite::Create {
        block: Box::new(StoredBlock {
            block: Block::new_text(uri(id), parent.clone(), word(id)),
            place: Place {
                parent: parent.clone(),
                after: after.cloned(),
            },
        }),
        moved_from: None,
    }
}

/// A page as it stands in its file.
#[derive(Clone, Debug, PartialEq)]
struct Page {
    doc: StoreDoc,
    mount: Option<Place>,
    above: Vec<EntityUri>,
    blocks: Vec<StoredBlock>,
    below: Vec<PageBelow>,
}

async fn page(store: &Port, id: &EntityUri) -> Page {
    match store
        .view(std::slice::from_ref(id))
        .await
        .unwrap()
        .remove(0)
    {
        PageView::Loaded {
            doc,
            mount,
            above,
            blocks,
            below,
        } => Page {
            doc,
            mount,
            above: above.into_iter().map(|b| b.id).collect(),
            blocks,
            below,
        },
        other => panic!("{id} is not loaded: {other:?}"),
    }
}

/// `private` holds `k0`, the shared block `m0` with its lines, and `k1`. Each
/// line stands on exactly one page before and after the share, and the page of
/// the block is the one that the projection writes into SQL.
async fn one_shared_block(parents: Vec<usize>, pick: usize) {
    let mut case = Case::set_up(Direction::PrivateToShared, &parents, None).await;
    let before = page(&case.device.store, &uri(PRIVATE)).await;
    let shared_lines = subtree_in(&before.blocks, &uri("m0")).unwrap();
    let (id, _) = case.device.share_page("m0").await;
    let share = StoreDoc::Share(id.clone());
    case.device.settle().await;
    case.device.store.inner.save(&share).await.unwrap();

    let outer = page(&case.device.store, &uri(PRIVATE)).await;
    let ids = |blocks: &[StoredBlock]| -> Vec<EntityUri> {
        blocks.iter().map(|b| b.block.id.clone()).collect()
    };
    assert_eq!(ids(&outer.blocks), [PRIVATE, "k0", "k1"].map(uri));
    let [mount] = &outer.below[..] else {
        panic!("one page below: {:?}", outer.below);
    };
    let container = mount.page.clone();

    // The page of the block: its own row, then the block with its lines.
    let mut now = page(&case.device.store, &container).await;
    assert_eq!(now.doc, share);
    assert_eq!(now.mount, Some(mount.place.clone()));
    assert_eq!(now.above, [HOME, PRIVATE].map(uri));
    assert_eq!(now.below, []);
    let row = &now.blocks[0];
    assert!(row.block.is_page(), "{row:?}");
    assert_eq!(row.block.content, format!("Shared tree ({id})"));
    assert_eq!(
        (&row.block.id, &row.block.parent_id, &row.place),
        (&container, &mount.place.parent, &mount.place)
    );
    let mut expected = shared_lines;
    expected[0].place = Place {
        parent: container.clone(),
        after: None,
    };
    expected[0].block.parent_id = container.clone();
    let rows = |blocks: &[StoredBlock]| -> Vec<(EntityUri, EntityUri, Place, String)> {
        blocks
            .iter()
            .map(|b| {
                (
                    b.block.id.clone(),
                    b.block.parent_id.clone(),
                    b.place.clone(),
                    b.block.content.clone(),
                )
            })
            .collect()
    };
    assert_eq!(rows(&now.blocks[1..]), rows(&expected));
    let sql = case.sql.contents();
    for b in &now.blocks {
        assert_eq!(
            sql[&b.block.id.to_string()],
            (b.block.parent_id.to_string(), b.block.content.clone()),
            "the row of {} in SQL",
            b.block.id
        );
    }

    // The same lines, asked for one by one.
    for wanted in [&container, &uri(PRIVATE)] {
        let seen = case
            .device
            .store
            .inner
            .view(&Wants {
                pages: vec![wanted.clone()],
                lines: ids(&now.blocks)
                    .into_iter()
                    .map(|line| WantedLine {
                        line,
                        in_base: true,
                    })
                    .collect(),
                known: None,
            })
            .await
            .unwrap();
        for b in &now.blocks {
            let block = Box::new(b.clone());
            let expected = if *wanted == container {
                LineNow::Here(block)
            } else {
                LineNow::Elsewhere {
                    page: container.clone(),
                    block,
                }
            };
            assert_eq!(seen.lines[&b.block.id], expected);
        }
    }

    // What the file of the page can bring back.
    let picked = 1 + pick % (now.blocks.len() - 1);
    let line = now.blocks[picked].block.clone();
    let applied = case
        .device
        .store
        .apply(StoreChange {
            doc: share.clone(),
            expects: vec![
                (
                    share.clone(),
                    Expect::Subtree {
                        blocks: now.blocks[1..].to_vec(),
                        pages: vec![],
                    },
                ),
                (
                    share.clone(),
                    Expect::Place {
                        block: uri("m0"),
                        place: now.blocks[1].place.clone(),
                    },
                ),
            ],
            writes: vec![
                BlockWrite::SetField {
                    block: line.id.clone(),
                    field: BlockWriteField::Content,
                    value: text_of("wchanged"),
                },
                new_line("n0", &uri("m0"), None),
            ],
        })
        .await
        .unwrap();
    assert!(matches!(applied, Applied::Done(_)), "{applied:?}");
    now.blocks[picked].block.content = "wchanged".into();
    let new = StoredBlock {
        block: Block::new_text(uri("n0"), uri("m0"), word("n0")),
        place: Place {
            parent: uri("m0"),
            after: None,
        },
    };
    if let Some(first) = now.blocks[2..]
        .iter_mut()
        .find(|b| b.place.parent == uri("m0") && b.place.after.is_none())
    {
        first.place.after = Some(uri("n0"));
    }
    now.blocks.insert(2, new);
    let seen = page(&case.device.store, &container).await;
    assert_eq!(rows(&seen.blocks), rows(&now.blocks));

    // What it cannot.
    let ops = |doc: &LoroDocument| doc.with_read(|d| Ok(d.len_ops())).unwrap();
    let ops_before = ops(&case.device.share(&id));
    let beside = |after: Option<&EntityUri>| Place {
        parent: container.clone(),
        after: after.cloned(),
    };
    let m0 = uri("m0");
    let field = BlockWrite::SetField {
        block: container.clone(),
        field: BlockWriteField::Content,
        value: text_of("wtitle"),
    };
    for (write, refusal) in [
        (
            new_line("n1", &container, Some(&m0)),
            StoreRefusal::BesideSharedBlock(uri("n1")),
        ),
        (
            new_line("n1", &container, None),
            StoreRefusal::BesideSharedBlock(uri("n1")),
        ),
        (
            new_line("n1", &EntityUri::no_parent(), None),
            StoreRefusal::BesideSharedBlock(uri("n1")),
        ),
        (
            BlockWrite::Move {
                block: uri("n0"),
                place: beside(Some(&m0)),
            },
            StoreRefusal::BesideSharedBlock(uri("n0")),
        ),
        (field.clone(), StoreRefusal::ContainerRow(container.clone())),
    ] {
        let applied = case
            .device
            .store
            .apply(StoreChange {
                doc: share.clone(),
                expects: vec![],
                writes: vec![write.clone()],
            })
            .await
            .unwrap();
        assert_eq!(applied, Applied::Never(refusal), "{write:?}");
    }
    assert_eq!(ops(&case.device.share(&id)), ops_before, "nothing written");

    // The page moves by its mount, and a line can stand after it.
    let last = Place {
        parent: uri(PRIVATE),
        after: Some(uri("k1")),
    };
    let applied = case
        .device
        .store
        .apply(StoreChange {
            doc: StoreDoc::Global,
            expects: vec![(
                StoreDoc::Global,
                Expect::Place {
                    block: container.clone(),
                    place: now.mount.clone().unwrap(),
                },
            )],
            writes: vec![
                BlockWrite::Move {
                    block: container.clone(),
                    place: last.clone(),
                },
                new_line("n2", &uri(PRIVATE), Some(&container)),
            ],
        })
        .await
        .unwrap();
    assert!(matches!(applied, Applied::Done(_)), "{applied:?}");
    let outer = page(&case.device.store, &uri(PRIVATE)).await;
    assert_eq!(ids(&outer.blocks), [PRIVATE, "k0", "k1", "n2"].map(uri));
    now.mount = Some(last.clone());
    now.blocks[0].place = last;

    case = case.restart().await;
    let seen = page(&case.device.store, &container).await;
    assert_eq!(seen.mount, now.mount);
    assert_eq!(rows(&seen.blocks), rows(&now.blocks), "after a restart");

    // A share that does not load. `known` had it mounted, and it still holds
    // its own page.
    let known = case
        .device
        .store
        .inner
        .view(&Wants {
            pages: vec![uri(PRIVATE)],
            ..Wants::default()
        })
        .await
        .unwrap()
        .version;
    let Case {
        dir,
        sql,
        mut seen,
        device,
        ..
    } = case;
    let device = device.reopen(dir.path(), &sql, &mut seen).await;
    let unloaded = device
        .store
        .inner
        .view(&Wants {
            pages: vec![container],
            lines: vec![],
            known: Some(known),
        })
        .await
        .unwrap();
    assert!(!unloaded.older_than_known);
    assert_eq!(unloaded.pages, [PageView::NotLoaded]);
    device.close_shares().await;
    count(format!("shared block with {} lines below", parents.len()));
}

#[test]
fn a_shared_block_has_a_page_of_its_own() {
    for size in 0usize..=3 {
        let mut runner = TestRunner::new(Config {
            cases: 2,
            failure_persistence: None,
            ..Config::default()
        });
        let parents = (0..size).map(|i| (0..=i).boxed()).collect::<Vec<_>>();
        runner
            .run(&(parents, any::<usize>()), |(parents, pick)| {
                runtime().block_on(one_shared_block(parents, pick));
                Ok(())
            })
            .unwrap();
    }
}

// ---- a page that was shared between the look and the write ----

/// `shared` is the page that the core still takes for a page of the main
/// document. The answer is that of a block that is not there, with one lock
/// and with all.
async fn refused_at_a_mount(name: &str, write: impl Fn(&EntityUri) -> BlockWrite) {
    let case = Case::set_up(Direction::PrivateToShared, &[], None).await;
    case.device.share_page("m0").await;
    let outer = page(&case.device.store, &uri(PRIVATE)).await;
    let container = outer.below[0].page.clone();
    let global = case.device.global().await;
    let ops = || global.with_read(|d| Ok(d.len_ops())).unwrap();
    let before = ops();
    for mount in [uri(SHARED), container] {
        let change = StoreChange {
            doc: StoreDoc::Global,
            expects: vec![],
            writes: vec![write(&mount)],
        };
        let stale = Applied::Stale(vec![mount.clone()]);
        let applied = case.device.store.apply(change.clone()).await.unwrap();
        assert_eq!(applied, stale, "{name}");
        let applied = case
            .device
            .store
            .inner
            .apply_decided(&Wants::default(), Box::new(move |_| Some(change)))
            .await
            .unwrap();
        let across = if mount == uri(SHARED) {
            Applied::Never(StoreRefusal::AcrossDocuments {
                block: mount.clone(),
            })
        } else {
            stale
        };
        assert_eq!(applied, Some(across), "{name}, every document locked");
    }
    assert_eq!(ops(), before, "{name}: nothing written");
    count(format!("a mount in a write: {name}"));
    case.device.close_shares().await;
}

/// Exhaustive over the writes that name a parent, not a property.
#[test]
fn a_mount_is_no_parent_for_a_write() {
    runtime().block_on(async {
        refused_at_a_mount("parent of a create", |mount| new_line("n0", mount, None)).await;
        refused_at_a_mount("parent of a move", |mount| BlockWrite::Move {
            block: uri("k0"),
            place: Place {
                parent: mount.clone(),
                after: None,
            },
        })
        .await;
    });
}

/// Two fixed blocks, not a property: a block without a page above it, and the
/// one below it, have no other file.
#[test]
fn a_block_with_no_page_above_it_is_shown_as_a_page() {
    runtime().block_on(async {
        let dir = TempDir::new().unwrap();
        let sql = Arc::new(RecordingSql::default());
        let device = open_device(dir.path(), &sql, &mut Seen::default(), None);
        let node = |id: &str, parent: Option<&str>| {
            (id.to_string(), parent.map(str::to_string), word(id), false)
        };
        seed(
            &*device.global().await,
            &[node("free", None), node("below", Some("free"))],
        );
        let ids = ["free", "below"].map(uri);
        let views = device.store.view(&ids).await.unwrap();
        for (id, view) in ids.iter().zip(views) {
            assert_eq!(loaded(view).1[0].block.id, *id);
        }
    });
}

/// Exhaustive over the writes that change a block in place, not a property.
#[test]
fn a_mount_is_no_target_of_a_write() {
    runtime().block_on(async {
        refused_at_a_mount("delete", |mount| BlockWrite::Delete(mount.clone())).await;
        refused_at_a_mount("field", |mount| BlockWrite::SetField {
            block: mount.clone(),
            field: BlockWriteField::Content,
            value: text_of("wtitle"),
        })
        .await;
    });
}

/// One fixed case, not a property: the input is the one place of the mount.
/// Another device can put the mount of `private` into the document of
/// `shared`. Holon cannot place such a page, but its lines are not deleted;
/// what is in no document at all still is.
#[test]
fn a_page_mounted_inside_a_share_is_not_absent() {
    runtime().block_on(async {
        let case = Case::set_up(Direction::PrivateToShared, &[], None).await;
        let store = &case.device.store;
        let (inner, _) = case.device.share_page(PRIVATE).await;
        case.device.settle().await;
        let wants = |known| Wants {
            pages: vec![uri(PRIVATE), uri("nowhere")],
            lines: ["m0", "gone"]
                .map(|line| WantedLine {
                    line: uri(line),
                    in_base: true,
                })
                .to_vec(),
            known,
        };
        let known = store.inner.view(&wants(None)).await.unwrap().version;
        let mount = case
            .device
            .global()
            .await
            .with_write(WriteOrigin::BlockOps, |txn| {
                let tree = txn.doc().get_tree(TREE_NAME);
                let node = holon_loro::shared_tree::live_mounts(txn.doc())
                    .into_iter()
                    .find(|n| {
                        holon_loro::shared_tree::read_mount_info(&tree, *n)
                            .unwrap()
                            .is_some_and(|i| i.shared_tree_id.as_str() == inner)
                    })
                    .expect("the mount of the private page");
                let meta = tree.get_meta(node)?.get_deep_value();
                tree.delete(node)?;
                Ok(meta.into_map().unwrap())
            })
            .unwrap();
        case.share()
            .with_write(WriteOrigin::BlockOps, |txn| {
                let tree = txn.doc().get_tree(TREE_NAME);
                let meta = tree.get_meta(tree.create(None)?)?;
                for (key, value) in mount.iter() {
                    meta.insert(key, value.clone())?;
                }
                Ok(())
            })
            .unwrap();
        let seen = store.inner.view(&wants(Some(known))).await.unwrap();
        assert!(!seen.older_than_known);
        assert_eq!(
            seen.pages,
            [PageView::OrderNotKnown, PageView::Absent],
            "the page of the inner share, and no page"
        );
        assert_eq!(seen.lines[&uri("m0")], LineNow::NotHeld);
        assert_eq!(seen.lines[&uri("gone")], LineNow::Deleted);
        case.device.close_shares().await;
    });
}

fn wants(pages: &[EntityUri], lines: &[EntityUri], known: Option<StoreVersion>) -> Wants {
    Wants {
        pages: pages.to_vec(),
        lines: lines
            .iter()
            .map(|line| WantedLine {
                line: line.clone(),
                in_base: true,
            })
            .collect(),
        known,
    }
}

fn ops(doc: &LoroDocument) -> usize {
    doc.with_read(|d| Ok(d.len_ops())).unwrap()
}

// ---- a share that loses its mount ----

/// When the share stops being a page of this store, seen from a write into it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Loss {
    /// The control: the write lands.
    Never,
    MountBefore,
    MountDuring,
    /// The write found the document and waits for its lock.
    DocumentBeforeTheLock,
    DocumentDuring,
}

async fn send(
    store: &LoroStore,
    change: StoreChange,
    decided: bool,
) -> Result<Applied, EndNotKnown> {
    if !decided {
        return store.apply(change).await;
    }
    store
        .apply_decided(&Wants::default(), Box::new(move |_| Some(change)))
        .await
        .map(|a| a.expect("the change was decided"))
}

async fn a_write_beside_a_loss(loss: Loss, decided: bool, writes: usize, at: usize) {
    let case = Case::set_up(Direction::SharedToPrivate, &[], None).await;
    let share_id = case.shared_tree_id.clone();
    let global = case.device.global().await;
    let manager = case.device.backend.manager_for_test();
    let at = 1 + at % (writes - 1);
    let store = {
        let (global, manager, share_id) = (global.clone(), manager.clone(), share_id.clone());
        LoroStore::new(
            case.device.documents.clone(),
            case.device.backend.clone(),
            case.sql.clone(),
            Arc::new(holon_api::SystemClock),
        )
        .with_hold(Arc::new(move |n| match loss {
            Loss::MountDuring if n == at => set_mount_record(&global, MountRecord::Gone),
            Loss::DocumentDuring if n == at => drop(manager.remove(&share_id)),
            _ => {}
        }))
    };
    if loss == Loss::MountBefore {
        set_mount_record(&global, MountRecord::Gone);
    }
    let change = StoreChange {
        doc: StoreDoc::Share(share_id.clone()),
        expects: vec![],
        writes: (0..writes)
            .map(|i| new_line(&format!("n{i}"), &uri(SHARED), None))
            .collect(),
    };
    let share = case.share();
    let before = ops(&share);
    let applied = if loss == Loss::DocumentBeforeTheLock {
        let doc = case.device.backend.shared_doc(&share_id).unwrap();
        share
            .with_write(WriteOrigin::BlockOps, |_| {
                let held = Arc::strong_count(&doc);
                let waiting = tokio::spawn(async move { send(&store, change, decided).await });
                let start = std::time::Instant::now();
                while Arc::strong_count(&doc) <= held {
                    assert!(start.elapsed().as_secs() < 60, "hang guard: no apply");
                    std::thread::yield_now();
                }
                manager.remove(&share_id).expect("the share was loaded");
                Ok(waiting)
            })
            .unwrap()
            .await
            .unwrap()
    } else {
        send(&store, change, decided).await
    };
    match loss {
        Loss::Never => {
            assert!(matches!(applied, Ok(Applied::Done(_))), "{applied:?}");
            let seen = page(&case.device.store, &uri(SHARED)).await;
            for i in 0..writes {
                let id = uri(&format!("n{i}"));
                assert!(seen.blocks.iter().any(|b| b.block.id == id), "{id}");
            }
        }
        Loss::MountBefore | Loss::DocumentBeforeTheLock => {
            assert!(
                matches!(applied, Ok(Applied::Stale(_))),
                "{loss:?}: {applied:?}"
            );
            assert_eq!(ops(&share), before, "{loss:?}: nothing written");
        }
        Loss::MountDuring | Loss::DocumentDuring => {
            assert!(applied.is_err(), "{loss:?}: {applied:?}");
        }
    }
    count(format!(
        "a write beside a loss: {loss:?}, decided {decided}"
    ));
    case.device.close_shares().await;
}

/// `Done` says that a text is safe. The global document is held while a
/// decided change runs, so no mount goes during one.
#[test]
fn a_write_into_a_share_that_goes_is_never_done() {
    for (loss, decided) in [
        (Loss::Never, false),
        (Loss::Never, true),
        (Loss::MountBefore, false),
        (Loss::MountBefore, true),
        (Loss::MountDuring, false),
        (Loss::DocumentBeforeTheLock, false),
        (Loss::DocumentBeforeTheLock, true),
        (Loss::DocumentDuring, false),
        (Loss::DocumentDuring, true),
    ] {
        let mut runner = TestRunner::new(Config {
            cases: 2,
            failure_persistence: None,
            ..Config::default()
        });
        runner
            .run(&(2usize..5, any::<usize>()), |(writes, at)| {
                runtime().block_on(a_write_beside_a_loss(loss, decided, writes, at));
                Ok(())
            })
            .unwrap();
    }
}

// ---- a live mount is a proof against Absent and Deleted ----

/// Exhaustive over the two mounts, not a property. Two paired devices accept
/// one ticket before they sync: each makes a mount with an id of its own.
#[test]
fn a_shared_block_with_two_mounts_is_not_absent() {
    runtime().block_on(async {
        let case = Case::set_up(Direction::PrivateToShared, &[], None).await;
        let (share, _) = case.device.share_page("m0").await;
        let store = &case.device.store;
        let first = page(store, &uri(PRIVATE)).await.below[0].page.clone();
        let known = store
            .inner
            .view(&wants(std::slice::from_ref(&first), &[], None))
            .await
            .unwrap()
            .version;
        case.device
            .global()
            .await
            .with_write(WriteOrigin::BlockOps, |txn| {
                let tree = txn.doc().get_tree(TREE_NAME);
                let mount = holon_loro::shared_tree::live_mounts(txn.doc())
                    .into_iter()
                    .find(|n| {
                        holon_loro::shared_tree::read_mount_info(&tree, *n)
                            .unwrap()
                            .is_some_and(|i| i.shared_tree_id.as_str() == share)
                    })
                    .expect("the mount of the shared block");
                let meta = tree.get_meta(mount)?.get_deep_value().into_map().unwrap();
                let twin = tree.create(None)?;
                for (key, value) in meta.iter() {
                    tree.get_meta(twin)?.insert(key, value.clone())?;
                }
                holon_loro::write_stable_id(txn.doc(), twin, "twin")
            })
            .unwrap();
        for mount in [first, uri("twin")] {
            let seen = store
                .inner
                .view(&wants(
                    &[mount.clone(), uri("nowhere")],
                    &[mount.clone(), uri("m0"), uri("gone")],
                    Some(known.clone()),
                ))
                .await
                .unwrap();
            assert!(!seen.older_than_known);
            assert_eq!(
                seen.pages,
                [PageView::OrderNotKnown, PageView::Absent],
                "{mount}, and no page"
            );
            for line in [&mount, &uri("m0")] {
                assert_ne!(seen.lines[line], LineNow::Deleted, "{line} with {mount}");
            }
        }
        // No wanted page is in doubt, so a deleted line is still seen.
        let seen = store
            .inner
            .view(&wants(&[uri(PRIVATE)], &[uri("gone")], Some(known)))
            .await
            .unwrap();
        assert_eq!(seen.lines[&uri("gone")], LineNow::Deleted);
        case.device.close_shares().await;
    });
}

/// One fixed case, not a property: the input is the one tree of `Case`.
/// Another device deletes the page inside the share; its mount lives.
#[test]
fn a_page_deleted_inside_its_share_is_not_absent() {
    runtime().block_on(async {
        let mut case = Case::set_up(Direction::SharedToPrivate, &[], None).await;
        let look = |page: &str, known| wants(&[uri(page)], &[uri("k0")], known);
        let store = &case.device.store.inner;
        let known = store.view(&look(SHARED, None)).await.unwrap().version;
        case.peer.delete(SHARED);
        case.peer.push(&case.share());
        let seen = store.view(&look(SHARED, Some(known))).await.unwrap();
        assert!(!seen.older_than_known);
        assert_eq!(seen.pages, [PageView::OrderNotKnown]);
        assert_eq!(seen.lines[&uri("k0")], LineNow::NotHeld);
        case.seen.projection_faults();
        case.device.close_shares().await;
    });
}

// ---- the one line at the top of a shared block ----

/// Exhaustive over the share with and without its top line and over the ways to
/// put another one there, not a property. The mount names the top line, and the
/// app deletes the share when nothing is below that one.
#[test]
fn nothing_stands_beside_the_top_of_a_shared_block() {
    runtime().block_on(async {
        for emptied in [false, true] {
            let case = Case::set_up(Direction::PrivateToShared, &[0], None).await;
            let (id, _) = case.device.share_page("m0").await;
            let store = &case.device.store;
            let share = case.device.share(&id);
            let container = page(store, &uri(PRIVATE)).await.below[0].page.clone();
            let apply = async |writes: Vec<BlockWrite>| {
                store
                    .apply(StoreChange {
                        doc: StoreDoc::Share(id.clone()),
                        expects: vec![],
                        writes,
                    })
                    .await
                    .unwrap()
            };
            let lines = async || -> Vec<EntityUri> {
                let seen = page(store, &container).await;
                seen.blocks.into_iter().map(|b| b.block.id).collect()
            };
            let done =
                |applied: Applied| assert!(matches!(applied, Applied::Done(_)), "{applied:?}");
            let create = || new_line("n0", &container, None);
            let delete = || BlockWrite::Delete(uri("m0"));
            let top = Place {
                parent: container.clone(),
                after: Some(uri("m0")),
            };
            let mut refused = vec![(vec![create()], "n0")];
            let mut left = vec![container.clone()];
            if emptied {
                done(apply(vec![delete()]).await);
            } else {
                left.extend(["m0", "m1"].map(uri));
                let up = BlockWrite::Move {
                    block: uri("m1"),
                    place: top.clone(),
                };
                refused.extend([
                    (vec![new_line("n0", &container, Some(&uri("m0")))], "n0"),
                    (vec![create(), delete()], "n0"),
                    (vec![delete(), create()], "n0"),
                    (vec![up], "m1"),
                ]);
            }
            assert_eq!(lines().await, left);
            let before = ops(&share);
            for (writes, named) in &refused {
                assert_eq!(
                    apply(writes.clone()).await,
                    Applied::Never(StoreRefusal::BesideSharedBlock(uri(named))),
                    "{writes:?}"
                );
            }
            assert_eq!(ops(&share), before, "nothing written");

            // Another program put a second line there. The mount names only the
            // first one, so neither goes alone.
            let second = share
                .with_write(WriteOrigin::BlockOps, |txn| {
                    let node = txn.doc().get_tree(TREE_NAME).create(None)?;
                    holon_loro::write_stable_id(txn.doc(), node, "x0")?;
                    Ok(node)
                })
                .unwrap();
            if !emptied {
                let before = ops(&share);
                for id in ["m0", "x0"] {
                    assert_eq!(
                        apply(vec![BlockWrite::Delete(uri(id))]).await,
                        Applied::Never(StoreRefusal::BesideSharedBlock(uri(id))),
                    );
                }
                assert_eq!(ops(&share), before, "nothing written");
                // Now the delete itself is the write that cannot go.
                for (writes, named) in &mut refused {
                    if writes[0] == delete() {
                        *named = "m0";
                    }
                }
                refused.push((vec![delete()], "m0"));
                done(apply(vec![new_line("n1", &uri("m0"), None)]).await);
                done(apply(vec![BlockWrite::Delete(uri("n1"))]).await);
            }
            share
                .with_write(WriteOrigin::BlockOps, |txn| {
                    Ok(txn.doc().get_tree(TREE_NAME).delete(second)?)
                })
                .unwrap();

            // A create of another device that did not arrive as a whole.
            share
                .with_write(WriteOrigin::BlockOps, |txn| {
                    Ok(txn.doc().get_tree(TREE_NAME).create(None).map(drop)?)
                })
                .unwrap();
            let before = ops(&share);
            for (writes, named) in refused {
                assert_eq!(
                    apply(writes.clone()).await,
                    Applied::Stale(vec![uri(named)]),
                    "beside a block without its id: {writes:?}"
                );
            }
            assert_eq!(ops(&share), before, "nothing written");
            case.device.close_shares().await;
        }
    });
}

// ---- the folder of a page inside a share ----

/// Exhaustive over the kind of the share and three depths, not a property.
#[test]
fn a_page_below_a_line_of_a_share_has_every_block_above_it() {
    runtime().block_on(async {
        for block_share in [false, true] {
            for depth in 0..3usize {
                // `m0`, `m1`, `m2` stand one below the other.
                let direction = if block_share {
                    Direction::PrivateToShared
                } else {
                    Direction::SharedToPrivate
                };
                let case = Case::set_up(direction, &[0, 1], None).await;
                let store = &case.device.store;
                let (id, mut above) = if block_share {
                    let (id, _) = case.device.share_page("m0").await;
                    let container = page(store, &uri(PRIVATE)).await.below[0].page.clone();
                    (id, vec![uri(HOME), uri(PRIVATE), container])
                } else {
                    (case.shared_tree_id.clone(), vec![uri(HOME), uri(SHARED)])
                };
                let share_place = page(store, above.last().unwrap()).await.mount;
                above.extend((0..=depth).map(|i| uri(&format!("m{i}"))));
                let parent = above.last().unwrap().clone();
                let mut inner = new_line("inner", &parent, None);
                let BlockWrite::Create { block, .. } = &mut inner else {
                    unreachable!("a new line is a create")
                };
                block.block.tags = vec!["Page".to_string()].into();
                let applied = store
                    .apply(StoreChange {
                        doc: StoreDoc::Share(id),
                        expects: vec![],
                        writes: vec![inner],
                    })
                    .await
                    .unwrap();
                assert!(matches!(applied, Applied::Done(_)), "{applied:?}");
                let seen = store.view(&[uri("inner")]).await.unwrap().remove(0);
                let PageView::Loaded {
                    above: now, mount, ..
                } = seen
                else {
                    panic!("the inner page is not loaded: {seen:?}");
                };
                let ids: Vec<EntityUri> = now.iter().map(|b| b.id.clone()).collect();
                assert_eq!(ids, above, "block share {block_share}, depth {depth}");
                let parents: Vec<EntityUri> = now.iter().map(|b| b.parent_id.clone()).collect();
                let mut chain = vec![EntityUri::no_parent()];
                chain.extend(above[..above.len() - 1].iter().cloned());
                assert_eq!(parents, chain, "each stands below the one before");
                assert_eq!(mount, share_place);
                case.device.close_shares().await;
            }
        }
    });
}

// ---- a stored value that nobody can read ----

/// Puts `value` under `key` of the block `id`; the value before.
pub fn plant(
    doc: &LoroDocument,
    id: &str,
    key: &str,
    value: Option<LoroValue>,
) -> Option<LoroValue> {
    let node = doc.find_by_stable_id(id).unwrap().expect("the block lives");
    doc.with_write(WriteOrigin::BlockOps, |txn| {
        let meta = txn.doc().get_tree(TREE_NAME).get_meta(node)?;
        let map = match key.strip_prefix("properties_map/") {
            Some(_) => ensure_map(&meta, "properties_map")?,
            None => meta,
        };
        let key = key.strip_prefix("properties_map/").unwrap_or(key);
        let before = map.get(key).map(|v| v.get_deep_value());
        match value {
            Some(value) => map.insert(key, value)?,
            None => map.delete(key)?,
        }
        Ok(before)
    })
    .unwrap()
}

/// Exhaustive over the stored forms that do not parse and the blocks that can
/// hold one, not a property.
#[test]
fn a_value_that_nobody_can_read_stops_its_own_page_only() {
    let forms: [(&str, LoroValue); 10] = [
        ("properties_map/block_type", "\"my thing\"".into()),
        ("properties_map/collapsed", "\"maybe\"".into()),
        ("properties_map/colour", "no json".into()),
        ("properties_map/colour", 7i64.into()),
        ("properties", "no json".into()),
        ("tags", "a,b".into()),
        ("requires", "no json".into()),
        ("requires", "[\"no uri\"]".into()),
        ("contributes_to", "no json".into()),
        ("content_type", "drawing".into()),
    ];
    runtime().block_on(async {
        let case = Case::set_up(Direction::PrivateToShared, &[], None).await;
        let store = &case.device.store.inner;
        let global = case.device.global().await;
        let pages = [HOME, PRIVATE, SHARED];
        for (key, value) in forms {
            for (id, own_page) in [
                (HOME, HOME),
                (PRIVATE, PRIVATE),
                ("k0", PRIVATE),
                ("t0", SHARED),
            ] {
                let what = format!("{key} = {value:?} on {id}");
                let share = case.share();
                let doc: &LoroDocument = if id == "t0" { &share } else { &global };
                // The old form of the bag counts only without the new one.
                let bag = (key == "properties").then(|| plant(doc, id, "properties_map", None));
                let before = plant(doc, id, key, Some(value.clone()));
                let seen = store
                    .view(&wants(&pages.map(uri), &[id, LAST].map(uri), None))
                    .await
                    .unwrap_or_else(|e| panic!("{what}: {e}"));
                for (page, now) in pages.iter().zip(&seen.pages) {
                    // Whether `private` is a page, its tags tell.
                    let hit = *page == own_page || (id, key, *page) == (PRIVATE, "tags", HOME);
                    match now {
                        PageView::Damaged { block, why } if hit => {
                            assert_eq!(*block, uri(id), "{what}");
                            assert!(!why.is_empty(), "{what}");
                        }
                        PageView::Loaded { above, .. } if !hit => {
                            let titles: Vec<&str> =
                                above.iter().map(|b| b.content.as_str()).collect();
                            let expected = if *page == HOME { vec![] } else { vec!["whome"] };
                            assert_eq!(titles, expected, "{what}: the folder of {page}");
                        }
                        other => panic!("{what}: {page} is {other:?}"),
                    }
                }
                assert_eq!(seen.lines[&uri(id)], LineNow::NotLoaded, "{what}");
                let last = &seen.lines[&uri(LAST)];
                if (id, key) == (HOME, "tags") {
                    assert_eq!(*last, LineNow::NotLoaded, "{what}: its page");
                } else {
                    assert!(matches!(last, LineNow::Here(_)), "{what}: {last:?}");
                }

                let ops_before = ops(doc);
                let applied = store
                    .apply(StoreChange {
                        doc: if id == "t0" {
                            StoreDoc::Share(case.shared_tree_id.clone())
                        } else {
                            StoreDoc::Global
                        },
                        expects: vec![],
                        writes: vec![BlockWrite::SetField {
                            block: uri(id),
                            field: BlockWriteField::Content,
                            value: text_of("wnew"),
                        }],
                    })
                    .await;
                assert_eq!(applied, Ok(Applied::Stale(vec![uri(id)])), "{what}");
                assert_eq!(ops(doc), ops_before, "{what}: nothing written");
                plant(doc, id, key, before);
                let empty = LoroValue::Map(Default::default());
                assert!(
                    bag.flatten().is_none_or(|bag| bag == empty),
                    "{what}: `Case` sets no property"
                );
                count(format!("a value that nobody can read: {key}"));
            }
        }
        case.device.close_shares().await;
    });
}
