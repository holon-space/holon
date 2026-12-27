//! Two devices edit the same pages, each through its own port, and exchange
//! their documents: a page of the global document, a shared page, and the page
//! of a day that each of them makes for itself under one id. After the last
//! exchange both show the same pages, and each line that nobody deleted. The
//! page that shows a line is the page that the port names for it.
//!
//! What no other test assures: the port on both sides of a sync, and two live
//! nodes with one id, also on two pages. The other tests change one device, or
//! bring one raw change of a peer.
//!
//! Not drawn: a deletion of a line with others below it. A new line below one
//! that the other device deleted since the last exchange can go with it: that
//! is Loro's deletion of a sub-tree, and the card "two devices, not exchanged"
//! (holon-work#2598). So can one below a line with two nodes, when the other
//! device deleted the node that it was put below: the line itself still stands
//! through its other node. The judge excuses both, counts them, and loses the
//! excuse when #2598 lands.
//! Every other line stays.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use holon_api::BlockWriteField;
use holon_api::EntityUri;
use holon_api::SnapshotBlock;
use holon_api::Value;
use holon_api::block::Block;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::Expect;
use holon_file_sync::store_port::LineNow;
use holon_file_sync::store_port::MovedFrom;
use holon_file_sync::store_port::PageView;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoreChange;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StorePort;
use holon_file_sync::store_port::StoreRefusal;
use holon_file_sync::store_port::StoreView;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::store_port::WantedLine;
use holon_file_sync::store_port::Wants;
use holon_file_sync_ports::loro_store::DocNow;
use holon_file_sync_ports::loro_store::LoroStore;
use holon_loro::LoroDocument;
use holon_loro::WriteOrigin;
use holon_loro::live_carriers;
use holon_loro::loro_backend::TREE_NAME;
use holon_loro::loro_backend::build_tid_index;
use holon_loro::loro_backend::snapshot_blocks_from_doc;
use holon_loro::loro_share_backend::rehydrate_shared_trees;
use loro::ExportMode;
use loro::TreeID;
use loro::TreeParentId;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;
use tempfile::TempDir;

use super::setup::Device;
use super::setup::RecordingSql;
use super::setup::Seen;
use super::setup::open;
use super::setup::runtime;
use super::setup::seed;
use super::setup::uri;
use super::setup::word;
use crate::setup::copy_dir;

const HOME: &str = "home";
const PLAIN: &str = "plain";
const SHARED: &str = "shared";
const DAY: &str = "day";
const PAGES: [&str; 3] = [PLAIN, SHARED, DAY];
/// The line that each device can make for itself under one id.
const TWIN: &str = "twin";

#[derive(Clone, Debug)]
enum Do {
    /// A line below the page or below one of its lines, first or last there.
    Add {
        page: usize,
        below: Option<usize>,
        first: bool,
    },
    /// The line [`TWIN`] with a line below it, when the device has none, on a
    /// page of the global document: two documents never hold one line.
    Twin {
        page: usize,
        below: Option<usize>,
        first: bool,
    },
    Text(usize, usize),
    /// A line without others below it.
    Delete(usize, usize),
    /// Cut from one page and pasted at the end of the next one: a new line,
    /// then the deletion of the old one, as two changes.
    Cut(usize, usize),
    /// A line, with what is below it, to the end of the other page of the
    /// global document. Of a line with two nodes it takes one along.
    Move(usize, usize),
    /// The node of [`TWIN`] that stands for it, as a delete in Holon takes it:
    /// with the nodes below this one. The other node stands for the line then.
    DeleteInHolon,
    Exchange,
    /// Never drawn, a planted fault: the exchange drops this line on the first
    /// device, though nobody deleted it or a line above it.
    ExchangeThatLoses(&'static str),
    /// The device saves its documents and starts again from its folder.
    Restart,
}

type Step = (usize, Do);

fn step() -> impl Strategy<Value = Step> {
    let page = 0..PAGES.len();
    let at = 0..1000usize;
    let what = prop_oneof![
        6 => (page.clone(), proptest::option::of(at.clone()), any::<bool>())
            .prop_map(|(page, below, first)| Do::Add { page, below, first }),
        4 => (proptest::sample::select(vec![0, 2]), proptest::option::of(at.clone()), any::<bool>())
            .prop_map(|(page, below, first)| Do::Twin { page, below, first }),
        2 => (page.clone(), at.clone()).prop_map(|(p, i)| Do::Text(p, i)),
        1 => (page.clone(), at.clone()).prop_map(|(p, i)| Do::Delete(p, i)),
        6 => (page, at.clone()).prop_map(|(p, i)| Do::Cut(p, i)),
        3 => (proptest::sample::select(vec![0, 2]), at).prop_map(|(p, i)| Do::Move(p, i)),
        3 => Just(Do::DeleteInHolon),
        2 => Just(Do::Exchange),
        1 => Just(Do::Restart),
    ];
    (0..2usize, what)
}

type Dev = Device<LoroStore>;

/// Every second case begins with [`TWIN`] on another page of each device.
fn steps() -> impl Strategy<Value = Vec<Step>> {
    let drawn = proptest::collection::vec(step(), 4..24);
    (any::<bool>(), drawn).prop_map(|(twins, drawn)| {
        let twins = [(0, twin(0)), (1, twin(2))].into_iter().filter(|_| twins);
        twins.chain(drawn).collect()
    })
}

async fn open_dir(dir: &Path) -> Dev {
    let device = open(
        dir,
        &Arc::new(RecordingSql::default()),
        &mut Seen::default(),
        |documents, shares, rows| {
            LoroStore::new(
                documents.clone(),
                shares.clone(),
                rows,
                Arc::new(holon_api::SystemClock),
            )
        },
    );
    // ALLOW(loro_doc_escape): rehydrate is async, so it cannot run inside
    // `with_read`; nothing writes the store before it returns.
    let raw = device.global().await.doc();
    rehydrate_shared_trees(&device.backend, &raw).await.unwrap();
    device
}

async fn close(device: Dev) {
    device.close_shares().await;
    device.backend.kill_workers().await.unwrap();
}

struct Two {
    dirs: [TempDir; 2],
    devices: Vec<Dev>,
    share: String,
    /// The last answer of `docs_now` of each device.
    now: [Vec<DocNow>; 2],
}

fn give(from: &LoroDocument, to: &LoroDocument) {
    let vv = to.with_read(|d| Ok(d.oplog_vv())).unwrap();
    let news = from
        .with_read(|d| Ok(d.export(ExportMode::updates(&vv))?))
        .unwrap();
    to.apply_update_with_origin(WriteOrigin::SyncImport, &news)
        .unwrap();
}

impl Two {
    async fn new() -> Self {
        let dirs = [TempDir::new().unwrap(), TempDir::new().unwrap()];
        let first = open_dir(dirs[0].path()).await;
        let page = |id: &str, parent: Option<&str>| {
            (id.to_string(), parent.map(String::from), word(id), true)
        };
        seed(
            &*first.global().await,
            &[
                page(HOME, None),
                page(PLAIN, Some(HOME)),
                page(SHARED, Some(HOME)),
            ],
        );
        let (share, _) = first.share_page(SHARED).await;
        first.settle().await;
        for doc in [StoreDoc::Global, StoreDoc::Share(share.clone())] {
            first.store.save(&doc).await.unwrap();
        }
        close(first).await;
        copy_dir(dirs[0].path(), dirs[1].path());
        let mut devices = Vec::new();
        for dir in &dirs {
            devices.push(open_dir(dir.path()).await);
        }
        let now = [
            devices[0].store.docs_now().await.unwrap(),
            devices[1].store.docs_now().await.unwrap(),
        ];
        Self {
            dirs,
            devices,
            share,
            now,
        }
    }

    async fn exchange(&mut self) {
        for (from, to) in [(0, 1), (1, 0)] {
            let (a, b) = (&self.devices[from], &self.devices[to]);
            give(&*a.global().await, &*b.global().await);
            give(&a.share(&self.share), &b.share(&self.share));
        }
        for i in 0..2 {
            let now = self.devices[i].store.docs_now().await.unwrap();
            for (was, is) in self.now[i].iter().zip(&now) {
                assert_eq!(
                    (&was.doc, was.own),
                    (&is.doc, is.own),
                    "an import is not own"
                );
                assert!(was.no <= is.no);
            }
            self.now[i] = now;
        }
    }

    /// The new lines, each with the lines above it, that went in this exchange
    /// because the other device had deleted a node above them: their words.
    async fn exchange_and_excuse(&mut self, loses: Option<&str>) -> BTreeSet<String> {
        let new = self.new_below_a_deleted_node().await;
        self.exchange().await;
        if let Some(line) = loses {
            let global = self.devices[0].global().await;
            let nodes = global
                .with_read(|doc| Ok(live_carriers(doc, line)))
                .unwrap();
            assert_eq!(nodes.len(), 1, "{line} came through the exchange");
            global
                .with_write(WriteOrigin::BlockOps, |txn| {
                    txn.doc().get_tree(TREE_NAME).delete(nodes[0])?;
                    Ok(())
                })
                .unwrap();
            self.now[0] = self.devices[0].store.docs_now().await.unwrap();
        }
        let rows = self.rows(0).await;
        let went = new.iter().filter(|id| !rows.contains_key(id.as_str()));
        went.map(|id| word(id.id())).collect()
    }

    /// The lines that one device alone has, below a node that the other device
    /// has deleted. Both happened since the last exchange: it leaves the two
    /// documents equal.
    async fn new_below_a_deleted_node(&self) -> BTreeSet<EntityUri> {
        let mut found = BTreeSet::new();
        for i in 0..2 {
            let here = self.devices[i].global().await;
            let there = self.devices[1 - i].global().await;
            let lines = here.with_read(|doc| {
                let tree = doc.get_tree(TREE_NAME);
                let above = |n: &TreeID| match tree.parent(*n) {
                    Some(TreeParentId::Node(above)) => Some(above),
                    _ => None,
                };
                Ok(build_tid_index(doc)
                    .into_iter()
                    .map(|(n, id)| (n, id, std::iter::successors(above(&n), above).collect()))
                    .collect::<Vec<(TreeID, String, Vec<TreeID>)>>())
            });
            let lines = lines.unwrap();
            let new = there.with_read(|doc| {
                let tree = doc.get_tree(TREE_NAME);
                let gone = |n: &TreeID| tree.contains(*n) && tree.is_node_deleted(n).unwrap();
                Ok(lines
                    .into_iter()
                    .filter(|(n, _, way)| !tree.contains(*n) && way.iter().any(gone))
                    .map(|(_, id, _)| EntityUri::from_raw(&id))
                    .collect::<Vec<_>>())
            });
            found.extend(new.unwrap());
        }
        found
    }

    async fn restart(&mut self, i: usize) {
        let device = self.devices.remove(i);
        for doc in [StoreDoc::Global, StoreDoc::Share(self.share.clone())] {
            device.store.save(&doc).await.unwrap();
        }
        close(device).await;
        let again = open_dir(self.dirs[i].path()).await;
        self.now[i] = again.store.docs_now().await.unwrap();
        self.devices.insert(i, again);
    }

    async fn view(&self, i: usize, lines: &[EntityUri]) -> StoreView {
        self.view_of(i, &PAGES, lines).await
    }

    async fn view_of(&self, i: usize, pages: &[&str], lines: &[EntityUri]) -> StoreView {
        let wants = |lines: &[EntityUri], known| Wants {
            pages: pages.iter().map(|page| uri(page)).collect(),
            lines: lines
                .iter()
                .map(|line| WantedLine {
                    line: line.clone(),
                    in_base: true,
                })
                .collect(),
            known,
        };
        let store = &self.devices[i].store;
        let known = store.view(&wants(&[], None)).await.unwrap().version;
        let seen = store.view(&wants(lines, Some(known))).await.unwrap();
        assert!(!seen.older_than_known);
        for (doc, no) in &seen.holds {
            let now = self.now[i].iter().find(|now| now.doc == *doc).unwrap();
            assert_eq!(*no, now.no, "the view holds each change of {doc:?}");
        }
        seen
    }

    /// The blocks whose nodes are below `node`.
    async fn nodes_below(&self, i: usize, node: TreeID) -> BTreeSet<EntityUri> {
        let global = self.devices[i].global().await;
        let read = global.with_read(|doc| {
            let tree = doc.get_tree(TREE_NAME);
            let ids = build_tid_index(doc);
            let mut stack = tree.children(node).unwrap_or_default();
            let mut below = BTreeSet::new();
            while let Some(n) = stack.pop() {
                below.insert(EntityUri::from_raw(&ids[&n]));
                stack.extend(tree.children(n).unwrap_or_default());
            }
            Ok(below)
        });
        read.unwrap()
    }

    /// The rows that the app shows of the global document.
    async fn rows(&self, i: usize) -> HashMap<String, SnapshotBlock> {
        let global = self.devices[i].global().await;
        global
            .with_read(|doc| Ok(snapshot_blocks_from_doc(doc)))
            .unwrap()
    }

    /// Each live node of [`TWIN`], the page that this node itself stands on,
    /// and how many nodes are below it.
    async fn nodes_of_the_twin(&self, i: usize) -> Vec<(TreeID, &'static str, usize)> {
        let global = self.devices[i].global().await;
        let read = global.with_read(|doc| {
            let tree = doc.get_tree(TREE_NAME);
            let page_of = |node: TreeID| {
                std::iter::successors(Some(node), |n| match tree.parent(*n) {
                    Some(TreeParentId::Node(above)) => Some(above),
                    _ => None,
                })
                .find_map(|n| {
                    [PLAIN, DAY]
                        .into_iter()
                        .find(|page| live_carriers(doc, page).contains(&n))
                })
                .expect("each of them stands on a page")
            };
            Ok(live_carriers(doc, TWIN)
                .into_iter()
                .map(|n| (n, page_of(n), tree.children(n).unwrap_or_default().len()))
                .collect())
        });
        read.unwrap()
    }

    async fn blocks(&self, i: usize, page: usize) -> Option<Vec<StoredBlock>> {
        blocks(&self.view(i, &[]).await.pages[page])
    }

    fn doc(&self, page: usize) -> StoreDoc {
        match PAGES[page] {
            SHARED => StoreDoc::Share(self.share.clone()),
            _ => StoreDoc::Global,
        }
    }

    /// Lands: the change was decided on what this device shows now.
    async fn apply(&mut self, i: usize, page: usize, expects: Vec<Expect>, write: BlockWrite) {
        let doc = self.doc(page);
        let change = StoreChange {
            doc: doc.clone(),
            expects: expects.into_iter().map(|e| (doc.clone(), e)).collect(),
            writes: vec![write],
        };
        let applied = self.devices[i].store.apply(change.clone()).await.unwrap();
        let Applied::Done(no) = applied else {
            panic!("{applied:?} for {change:?}");
        };
        let now = self.devices[i].store.docs_now().await.unwrap();
        for (was, is) in self.now[i].iter().zip(&now) {
            assert_eq!(
                was.own < is.own,
                is.doc == doc,
                "own changes of {:?}",
                is.doc
            );
            assert!(is.doc != doc || is.no == no);
        }
        self.now[i] = now;
    }

    async fn create(
        &mut self,
        i: usize,
        page: usize,
        block: Block,
        first: bool,
        from: Option<MovedFrom>,
    ) {
        let blocks = self.blocks(i, page).await.expect("the page is there");
        let last = blocks
            .iter()
            .rfind(|b| b.block.parent_id == block.parent_id);
        let after = last.filter(|_| !first).map(|b| b.block.id.clone());
        let place = Place {
            parent: block.parent_id.clone(),
            after,
        };
        let write = BlockWrite::Create {
            block: Box::new(StoredBlock { block, place }),
            moved_from: from,
        };
        self.apply(i, page, vec![], write).await;
    }

    async fn delete(&mut self, i: usize, page: usize, line: &EntityUri) {
        let blocks = self.blocks(i, page).await.unwrap();
        let line = blocks.into_iter().find(|b| b.block.id == *line).unwrap();
        let write = BlockWrite::Delete(line.block.id.clone());
        let expect = Expect::Subtree {
            blocks: vec![line],
            pages: vec![],
        };
        self.apply(i, page, vec![expect], write).await;
    }

    async fn make_day(&mut self, i: usize, parent: &str, after: Option<&str>) {
        self.make_page(i, DAY, parent, after).await;
    }

    async fn make_page(&mut self, i: usize, id: &str, parent: &str, after: Option<&str>) {
        let mut block = Block::new_text(uri(id), uri(parent), word(id));
        block.tags = vec![holon_api::block::PAGE_TAG.to_string()].into();
        let place = Place {
            parent: uri(parent),
            after: after.map(uri),
        };
        let write = BlockWrite::Create {
            block: Box::new(StoredBlock { block, place }),
            moved_from: None,
        };
        self.apply(i, 2, vec![Expect::Absent(uri(id))], write).await;
    }
}

fn blocks(page: &PageView) -> Option<Vec<StoredBlock>> {
    match page {
        PageView::Loaded { blocks, .. } => Some(blocks.clone()),
        PageView::Absent => None,
        other => panic!("a page of this store is {other:?}"),
    }
}

/// The lines of a page without others below them.
fn ends(blocks: &[StoredBlock]) -> Vec<StoredBlock> {
    blocks[1..]
        .iter()
        .filter(|b| !blocks.iter().any(|c| c.block.parent_id == b.block.id))
        .cloned()
        .collect()
}

fn pick<T>(from: &[T], at: usize) -> Option<&T> {
    (!from.is_empty()).then(|| &from[at % from.len()])
}

#[derive(Default, Debug)]
struct Counts {
    day_twice: usize,
    line_below_the_second_day: usize,
    cut_into_the_share: usize,
    cut_out_of_the_share: usize,
    below_a_deleted_line: usize,
    went_with_the_deleted_line: usize,
    went_with_one_of_two_nodes: usize,
    twin_on_two_pages: usize,
    each_with_a_line_below: usize,
    other_node_took_over_on_another_page: usize,
}

async fn run(steps: &[Step], counts: &mut Counts) {
    let mut two = Two::new().await;
    // The words that nobody deleted, and the device that made each line.
    let mut words: BTreeSet<String> = BTreeSet::new();
    let mut gone: BTreeSet<EntityUri> = BTreeSet::new();
    // The lines that one device put below a line that the other one had deleted
    // before they exchanged, each with its word.
    let mut below_a_deleted_line: BTreeMap<EntityUri, String> = BTreeMap::new();
    let mut went_with_a_node: BTreeSet<String> = BTreeSet::new();
    let mut days = [false; 2];
    for (n, (i, what)) in steps.iter().enumerate() {
        let i = *i;
        let page = match what {
            Do::Add { page, .. } | Do::Twin { page, .. } => Some(*page),
            Do::Cut(page, _) => Some((page + 1) % PAGES.len()),
            Do::Move(page, _) => Some(2 - page),
            _ => None,
        };
        if page.is_some_and(|p| PAGES[p] == DAY) && two.blocks(i, 2).await.is_none() {
            // The two devices can put it below different pages.
            let (parent, after) = [(HOME, Some(SHARED)), (PLAIN, None)][n % 2];
            two.make_day(i, parent, after).await;
            days[i] = true;
        }
        match what {
            Do::Add { page, below, first } | Do::Twin { page, below, first } => {
                let id = match what {
                    Do::Twin { .. } => TWIN.to_string(),
                    _ => format!("n{n}"),
                };
                let pages = two.view(i, &[]).await.pages;
                if (pages.iter().filter_map(blocks).flatten()).any(|b| b.block.id == uri(&id)) {
                    continue;
                }
                let blocks = two.blocks(i, *page).await.unwrap();
                let parent = below.map_or(&blocks[0], |at| &blocks[at % blocks.len()]);
                let mut new = vec![(id, parent.block.id.clone())];
                if let Do::Twin { .. } = what {
                    new.push((format!("n{n}"), uri(TWIN)));
                }
                for (id, above) in new {
                    if gone.contains(&above) || below_a_deleted_line.contains_key(&above) {
                        counts.below_a_deleted_line += 1;
                        below_a_deleted_line.insert(uri(&id), word(&id));
                    }
                    let block = Block::new_text(uri(&id), above, word(&id));
                    words.insert(word(&id));
                    two.create(i, *page, block, *first, None).await;
                }
            }
            Do::Text(page, at) => {
                let blocks = two.blocks(i, *page).await.unwrap_or_default();
                let Some(line) = pick(blocks.get(1..).unwrap_or_default(), *at) else {
                    continue;
                };
                // The word stays the first one: Loro joins two edits of a line.
                let text = format!("{} t{n}", line.block.content);
                let write = BlockWrite::SetField {
                    block: line.block.id.clone(),
                    field: BlockWriteField::Content,
                    value: Some(Value::String(text)),
                };
                two.apply(i, *page, vec![], write).await;
            }
            Do::Delete(page, at) | Do::Cut(page, at) => {
                let held = two.blocks(i, *page).await.unwrap_or_default();
                let lines = if held.is_empty() { vec![] } else { ends(&held) };
                let Some(line) = pick(&lines, *at) else {
                    continue;
                };
                let old = line.block.id.clone();
                // The other device can have put a line below it.
                let other = two.view(1 - i, &[]).await.pages;
                let mut other = other.iter().filter_map(blocks).flatten();
                if other.any(|b| b.block.parent_id == old) {
                    continue;
                }
                if let Do::Cut(..) = what {
                    let to = (page + 1) % PAGES.len();
                    counts.cut_into_the_share += usize::from(PAGES[to] == SHARED);
                    counts.cut_out_of_the_share += usize::from(PAGES[*page] == SHARED);
                    let mut block = line.block.clone();
                    block.id = uri(&format!("n{n}"));
                    block.parent_id = uri(PAGES[to]);
                    let from = MovedFrom {
                        old: old.clone(),
                        doc: two.doc(*page),
                        copied: BTreeMap::new(),
                    };
                    two.create(i, to, block, false, Some(from)).await;
                    // Its copy stands on a page, so the word stays.
                    below_a_deleted_line.remove(&old);
                } else {
                    let word = line.block.content.split(' ').next().unwrap();
                    words.remove(word);
                }
                two.delete(i, *page, &old).await;
                gone.insert(old);
            }
            Do::Move(page, at) => {
                let from = two.blocks(i, *page).await.unwrap_or_default();
                let Some(line) = pick(from.get(1..).unwrap_or_default(), *at) else {
                    continue;
                };
                let to = two.blocks(i, 2 - page).await.unwrap();
                let top = &to[0].block.id;
                let last = to.iter().rfind(|b| b.block.parent_id == *top);
                let write = BlockWrite::Move {
                    block: line.block.id.clone(),
                    place: Place {
                        parent: top.clone(),
                        after: last.map(|b| b.block.id.clone()),
                    },
                };
                two.apply(i, *page, vec![], write).await;
            }
            Do::DeleteInHolon => {
                let nodes = two.nodes_of_the_twin(i).await;
                let [(first, page, _), (_, next, _), ..] = nodes[..] else {
                    continue;
                };
                let going = two.nodes_below(i, first).await;
                let shown = |pages: &[PageView]| -> Vec<Block> {
                    let lines = pages.iter().filter_map(blocks).flatten();
                    lines.map(|b| b.block).collect()
                };
                let here = shown(&two.view(i, &[]).await.pages);
                let there = shown(&two.view(1 - i, &[]).await.pages);
                // The other device can have put a line below one of them.
                let not_met = |b: &Block| {
                    (going.contains(&b.parent_id) || b.parent_id == uri(TWIN))
                        && !here.iter().any(|h| h.id == b.id)
                };
                if there.iter().any(not_met) {
                    continue;
                }
                for b in here.iter().filter(|b| going.contains(&b.id)) {
                    words.remove(b.content.split(' ').next().unwrap());
                    gone.insert(b.id.clone());
                }
                let global = two.devices[i].global().await;
                global
                    .with_write(WriteOrigin::BlockOps, |txn| {
                        txn.doc().get_tree(TREE_NAME).delete(first)?;
                        Ok(())
                    })
                    .unwrap();
                two.now[i] = two.devices[i].store.docs_now().await.unwrap();
                counts.other_node_took_over_on_another_page += usize::from(page != next);
            }
            Do::Exchange => went_with_a_node.extend(two.exchange_and_excuse(None).await),
            Do::ExchangeThatLoses(line) => {
                went_with_a_node.extend(two.exchange_and_excuse(Some(*line)).await);
            }
            Do::Restart => two.restart(i).await,
        }
    }
    let before = [two.blocks(0, 2).await, two.blocks(1, 2).await];
    went_with_a_node.extend(two.exchange_and_excuse(None).await);
    if days == [true; 2] {
        counts.day_twice += 1;
        let lines = |i: usize| before[i].as_ref().is_some_and(|b| b.len() > 1);
        counts.line_below_the_second_day += usize::from(lines(0) && lines(1));
    }
    let nodes = two.nodes_of_the_twin(0).await;
    let pages_of: BTreeSet<&str> = nodes.iter().map(|(_, page, _)| *page).collect();
    let lines_below = nodes.iter().all(|(_, _, below)| *below > 0);
    counts.twin_on_two_pages += usize::from(pages_of.len() == 2);
    counts.each_with_a_line_below += usize::from(pages_of.len() == 2 && lines_below);
    let mut ids: Vec<EntityUri> = Vec::new();
    let pages = two.view(0, &[]).await.pages;
    let mut seen = Vec::new();
    for page in pages.iter().filter_map(blocks) {
        ids.extend(page.iter().map(|b| b.block.id.clone()));
        for b in &page[1..] {
            let first = b.block.content.split(' ').next().unwrap();
            seen.push(first.to_string());
        }
    }
    // A line that both cut has two copies, so a word can stand twice, and a
    // word that one cut and the other deleted stays.
    let may_go: BTreeSet<&String> = below_a_deleted_line.values().collect();
    for word in words.iter().filter(|word| !seen.contains(word)) {
        if may_go.contains(word) {
            counts.went_with_the_deleted_line += 1;
            continue;
        }
        assert!(
            went_with_a_node.contains(word),
            "{word} is lost: {pages:#?}"
        );
        counts.went_with_one_of_two_nodes += 1;
    }
    assert_eq!(
        ids.iter().collect::<BTreeSet<_>>().len(),
        ids.len(),
        "{ids:?}"
    );
    let gone: Vec<EntityUri> = gone.into_iter().collect();
    let asked: Vec<EntityUri> = ids.iter().chain(&gone).cloned().collect();
    for i in 0..2 {
        let view = two.view(i, &asked).await;
        assert_eq!(view.pages, pages, "both devices show the same");
        for id in &ids {
            assert!(
                matches!(view.lines[id], LineNow::Here(_)),
                "{id}: {:?}",
                view.lines[id]
            );
        }
        for id in gone.iter().filter(|id| !ids.contains(id)) {
            assert_eq!(view.lines[id], LineNow::Deleted, "{id}");
        }
        let rows = two.rows(i).await;
        for page in [0, 2] {
            for b in blocks(&pages[page]).iter().flat_map(|page| &page[1..]) {
                let row = &rows[b.block.id.as_str()];
                assert_eq!(row.block.parent_id, b.place.parent, "as on the screen");
            }
        }
        for wanted in PAGES {
            let view = two.view_of(i, &[wanted], &ids).await;
            for (page, shown) in PAGES.iter().zip(&pages) {
                for b in blocks(shown).into_iter().flatten() {
                    let id = &b.block.id;
                    let told = match &view.lines[id] {
                        LineNow::Here(_) => uri(wanted),
                        LineNow::Elsewhere { page, .. } => page.clone(),
                        other => panic!("{id}: {other:?}"),
                    };
                    assert_eq!(
                        told,
                        uri(page),
                        "device {i}, asked with {wanted}: the page named for {id} does not show it; the nodes of {TWIN}: {nodes:?}; {pages:#?}"
                    );
                }
            }
        }
    }
    for device in two.devices {
        close(device).await;
    }
}

fn add(page: usize) -> Do {
    Do::Add {
        page,
        below: None,
        first: false,
    }
}

fn twin(page: usize) -> Do {
    Do::Twin {
        page,
        below: None,
        first: false,
    }
}

/// One line on the day page of each device before they meet; a line cut from a
/// normal page into the shared one, and one from there onto the day page; a new
/// line below one that the other device deleted; one line that both make, each
/// on another page and with a line below it; the same line of a rule on the day
/// page of both, moved by one device after and before they meet; the first of
/// the two nodes goes, so the line stands on the other page; a new line below
/// the node that the other device deleted.
fn fixed_cases() -> Vec<Vec<Step>> {
    vec![
        vec![(0, add(2)), (1, add(2))],
        vec![
            (0, add(2)),
            (1, add(2)),
            (0, Do::Exchange),
            (0, add(2)),
            (1, add(2)),
        ],
        vec![(0, add(0)), (0, Do::Exchange), (1, Do::Cut(0, 0))],
        vec![(1, add(1)), (1, Do::Exchange), (0, Do::Cut(1, 0))],
        vec![
            (0, add(1)),
            (0, Do::Exchange),
            (0, Do::Delete(1, 0)),
            (
                1,
                Do::Add {
                    page: 1,
                    below: Some(1),
                    first: false,
                },
            ),
        ],
        vec![(0, twin(0)), (1, twin(2))],
        vec![
            (0, twin(2)),
            (1, Do::Restart),
            (1, twin(2)),
            (0, Do::Exchange),
            (0, Do::Restart),
            (0, Do::Move(2, 0)),
        ],
        vec![
            (0, twin(2)),
            (1, Do::Restart),
            (1, twin(2)),
            (1, Do::Move(2, 0)),
        ],
        vec![
            (0, twin(0)),
            (1, twin(2)),
            (0, Do::Exchange),
            (0, Do::DeleteInHolon),
        ],
        vec![
            (0, twin(2)),
            (1, twin(2)),
            (0, Do::Exchange),
            (1, Do::DeleteInHolon),
            (0, first(2, Some(1))),
        ],
    ]
}

fn first(page: usize, below: Option<usize>) -> Do {
    Do::Add {
        page,
        below,
        first: true,
    }
}

/// Found by a draw. The device numbers decide which node goes, so the last new
/// line goes with it in some runs only.
fn a_word_that_went_with_a_node() -> Vec<Step> {
    vec![
        (0, twin(0)),
        (1, twin(2)),
        (0, Do::Cut(1, 608)),
        (1, Do::Cut(1, 663)),
        (1, add(0)),
        (1, first(0, None)),
        (1, Do::Cut(2, 226)),
        (0, Do::Text(0, 284)),
        (0, Do::Exchange),
        (1, Do::DeleteInHolon),
        (1, Do::Move(2, 961)),
        (1, first(0, None)),
        (0, first(2, Some(850))),
    ]
}

/// The new line n5 is lost, and no deletion took it. It stood below another
/// line than the one that lost a node; it was put below the line with two nodes
/// after the exchange that brought the deletion.
fn planted_losses() -> [Vec<Step>; 2] {
    [
        vec![
            (0, twin(2)),
            (1, twin(2)),
            (0, add(0)),
            (0, Do::Exchange),
            (1, Do::DeleteInHolon),
            (0, first(0, Some(1))),
            (0, Do::ExchangeThatLoses("n5")),
        ],
        vec![
            (0, twin(2)),
            (1, twin(2)),
            (0, Do::Exchange),
            (1, Do::DeleteInHolon),
            (0, Do::Exchange),
            (0, first(2, Some(1))),
            (0, Do::ExchangeThatLoses("n5")),
        ],
    ]
}

#[test]
fn both_devices_show_each_line_that_nobody_deleted() {
    let mut fixed = Counts::default();
    for steps in fixed_cases() {
        runtime().block_on(run(&steps, &mut fixed));
    }
    assert_eq!(fixed.went_with_the_deleted_line, 1, "{fixed:?}");
    assert_eq!(fixed.went_with_one_of_two_nodes, 1, "{fixed:?}");
    assert_eq!(fixed.each_with_a_line_below, 3, "{fixed:?}");
    assert_eq!(fixed.other_node_took_over_on_another_page, 1, "{fixed:?}");
    let mut found = Counts::default();
    runtime().block_on(run(&a_word_that_went_with_a_node(), &mut found));
    for (n, steps) in planted_losses().iter().enumerate() {
        let judged = std::panic::catch_unwind(|| {
            runtime().block_on(run(steps, &mut Counts::default()));
        });
        let red = judged.expect_err("the judge excused a planted loss");
        let said = red.downcast_ref::<String>().expect("an assert with a text");
        assert!(said.starts_with("wn5 is lost"), "planted {n}: {said}");
        println!("PLANTED {n} is red: wn5 is lost");
    }
    let counts = std::cell::RefCell::new(Counts::default());
    let config = Config {
        cases: 48,
        failure_persistence: None,
        ..Config::default()
    };
    TestRunner::new(config)
        .run(&steps(), |steps| {
            runtime().block_on(run(&steps, &mut counts.borrow_mut()));
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
    let counts = counts.into_inner();
    println!("COUNT fixed {fixed:?}, drawn {counts:?}");
    for (cases, c) in [("fixed", &fixed), ("found", &found), ("drawn", &counts)] {
        println!(
            "EXCUSED until #2598, {cases}: {} below a deleted line, {} below a deleted node of a double line",
            c.went_with_the_deleted_line, c.went_with_one_of_two_nodes
        );
    }
    for n in [
        counts.day_twice,
        counts.line_below_the_second_day,
        counts.cut_into_the_share,
        counts.cut_out_of_the_share,
    ] {
        assert!(n > 2, "too few: {counts:?}");
    }
    assert!(counts.each_with_a_line_below > 0, "too few: {counts:?}");
}

/// Example, not a property: the draws above take only single lines away. The
/// page of a day that both devices made goes with both of its nodes, and what
/// it held can still be asked.
#[test]
fn a_day_page_that_both_made_goes_whole() {
    runtime().block_on(async {
        let mut two = Two::new().await;
        for i in 0..2 {
            two.make_day(i, HOME, Some(SHARED)).await;
            let id = format!("l{i}");
            let line = Block::new_text(uri(&id), uri(DAY), word(&id));
            two.create(i, 2, line, false, None).await;
        }
        two.exchange().await;
        let moved = [MovedFrom {
            old: uri(DAY),
            doc: StoreDoc::Global,
            copied: BTreeMap::new(),
        }];
        let held = |lines: Vec<StoredBlock>| -> BTreeSet<EntityUri> {
            lines.into_iter().map(|b| b.block.id).collect()
        };
        let both = BTreeSet::from([uri("l0"), uri("l1")]);
        let old = two.devices[0]
            .store
            .old_lines(&moved)
            .await
            .unwrap()
            .remove(0);
        assert!(old.alive);
        assert!(held(old.below).is_superset(&both));
        let blocks = two.blocks(0, 2).await.unwrap();
        assert_eq!(blocks.len(), 3);
        let whole = Expect::Subtree {
            blocks,
            pages: vec![],
        };
        two.apply(0, 2, vec![whole], BlockWrite::Delete(uri(DAY)))
            .await;
        two.exchange().await;
        for i in 0..2 {
            assert_eq!(two.view(i, &[]).await.pages[2], PageView::Absent);
            let old = two.devices[i]
                .store
                .old_lines(&moved)
                .await
                .unwrap()
                .remove(0);
            assert!(!old.alive);
            assert!(held(old.below).is_superset(&both));
        }
        for device in two.devices {
            close(device).await;
        }
    });
}

/// Example, not a property: the two orders of the node ids are all there is.
/// Each device has the same line on another page, and one of them has a page
/// below it. The file of that page stands below the page that shows it.
#[test]
fn a_page_below_a_line_that_both_made_stands_where_the_screen_shows_it() {
    for peers in [[1, 2], [2, 1]] {
        runtime().block_on(async {
            let mut two = Two::new().await;
            for i in 0..2 {
                let global = two.devices[i].global().await;
                global.with_read(|d| Ok(d.set_peer_id(peers[i])?)).unwrap();
                two.now[i] = two.devices[i].store.docs_now().await.unwrap();
            }
            two.make_day(1, HOME, Some(SHARED)).await;
            for (i, page) in [(0, 0), (1, 2)] {
                let line = Block::new_text(uri(TWIN), uri(PAGES[page]), word(TWIN));
                two.create(i, page, line, false, None).await;
            }
            two.make_page(1, "child", TWIN, None).await;
            two.exchange().await;
            for i in 0..2 {
                let rows = two.rows(i).await;
                let mut screen = Vec::new();
                let mut at = rows[uri("child").as_str()].block.parent_id.clone();
                while !at.is_no_parent() {
                    screen.insert(0, at.clone());
                    at = rows[at.as_str()].block.parent_id.clone();
                }
                let view = two.view_of(i, &[PLAIN, DAY, "child"], &[]).await;
                let PageView::Loaded { above, .. } = &view.pages[2] else {
                    panic!("{:?}", view.pages[2]);
                };
                let above: Vec<EntityUri> = above.iter().map(|b| b.id.clone()).collect();
                let nodes = two.nodes_of_the_twin(i).await;
                assert_eq!(above, screen, "device {i}, {peers:?}, the line: {nodes:?}");
                for (page, seen) in [PLAIN, DAY].into_iter().zip(&view.pages) {
                    let PageView::Loaded { below, .. } = seen else {
                        panic!("{seen:?}");
                    };
                    assert_eq!(
                        below.iter().any(|b| b.page == uri("child")),
                        above.contains(&uri(page)),
                        "device {i}, {peers:?}, {page}: {below:?}"
                    );
                }
            }
            for device in two.devices {
                close(device).await;
            }
        });
    }
}

/// Example, not a property: the two orders of the node ids are all there is.
/// One device put its day page below another page, and that page is deleted.
/// Either the day page stands there and stops the deletion, or it stands
/// elsewhere and keeps the lines of both devices.
#[test]
fn a_deleted_page_takes_no_line_of_a_day_page_elsewhere() {
    let refused = [[1, 2], [2, 1]].map(|peers| {
        runtime().block_on(async {
            let mut two = Two::new().await;
            for (i, place) in [(HOME, Some(SHARED)), (PLAIN, None)]
                .into_iter()
                .enumerate()
            {
                let global = two.devices[i].global().await;
                global.with_read(|d| Ok(d.set_peer_id(peers[i])?)).unwrap();
                two.now[i] = two.devices[i].store.docs_now().await.unwrap();
                two.make_day(i, place.0, place.1).await;
                let id = format!("l{i}");
                let line = Block::new_text(uri(&id), uri(DAY), word(&id));
                two.create(i, 2, line, false, None).await;
            }
            two.exchange().await;
            let day = two.blocks(0, 2).await.unwrap();
            assert_eq!(day.len(), 3);
            let change = StoreChange {
                doc: StoreDoc::Global,
                expects: vec![],
                writes: vec![BlockWrite::Delete(uri(PLAIN))],
            };
            let applied = two.devices[0].store.apply(change).await.unwrap();
            let refused = matches!(applied, Applied::Never(StoreRefusal::PageBelow { .. }));
            assert!(
                refused || matches!(applied, Applied::Done(_)),
                "{applied:?}"
            );
            two.now[0] = two.devices[0].store.docs_now().await.unwrap();
            two.exchange().await;
            for i in 0..2 {
                let ids = |blocks: &[StoredBlock]| -> BTreeSet<EntityUri> {
                    blocks.iter().map(|b| b.block.id.clone()).collect()
                };
                assert_eq!(ids(&two.blocks(i, 2).await.unwrap()), ids(&day));
                assert_eq!(two.blocks(i, 0).await.is_some(), refused);
            }
            for device in two.devices {
                close(device).await;
            }
            refused
        })
    });
    assert_eq!(refused, [false, true]);
}
