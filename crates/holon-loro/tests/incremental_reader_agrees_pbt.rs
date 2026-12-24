//! The incremental reader against the full reader of one block tree: the rows
//! before a read, changed by its result, equal the rows the full reader gives
//! now, in every field. Two peers write one tree and import each other.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use holon_api::BlockContent;
use holon_api::EntityUri;
use holon_api::PAGE_TAG;
use holon_api::SystemClock;
use holon_api::repository::CoreOperations;
use holon_loro::LoroBackend;
use holon_loro::LoroDocument;
use holon_loro::LoroMapExt;
use holon_loro::PendingChange;
use holon_loro::SnapshotBlock;
use holon_loro::TREE_NAME;
use holon_loro::WriteOrigin;
use holon_loro::block_text_write::write_block_text;
use holon_loro::build_tid_index;
use holon_loro::extract_pending_changes;
use holon_loro::incremental_block_changes;
use holon_loro::loro_backend::CONTENT_RAW;
use holon_loro::snapshot_blocks_from_doc_settled;
use holon_loro::write_stable_id;
use loro::Container;
use loro::ExportMode;
use loro::Frontiers;
use loro::LoroText;
use loro::LoroTree;
use loro::TreeID;
use loro::TreeParentId;
use loro::ValueOrContainer;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use crate::stable_id_index_pbt::scan_tree;
use crate::stable_id_index_pbt::subtree_contains;

/// One reader of one doc, as the projection runs it: the facts queue, the
/// carried index and the rows of the last read.
struct Reader {
    facts: Arc<Mutex<Vec<PendingChange>>>,
    _sub: loro::Subscription,
    tid_index: HashMap<TreeID, String>,
    rows: HashMap<String, SnapshotBlock>,
}

impl Reader {
    fn new(doc: &LoroDocument) -> Self {
        let facts: Arc<Mutex<Vec<PendingChange>>> = Arc::default();
        let sink = facts.clone();
        let sub = doc.doc().subscribe_root(Arc::new(move |event| {
            sink.lock().unwrap().extend(extract_pending_changes(&event));
        }));
        let (rows, tid_index) = doc
            .with_read(|d| Ok((snapshot_blocks_from_doc_settled(d).0, build_tid_index(d))))
            .unwrap();
        Self {
            facts,
            _sub: sub,
            tid_index,
            rows,
        }
    }

    /// Every way the rows and the indexes after one incremental read differ
    /// from what is built from nothing.
    fn read(&mut self, doc: &LoroDocument) -> Vec<String> {
        let facts = std::mem::take(&mut *self.facts.lock().unwrap());
        let ((changed, settled), (full, full_settled)) = doc
            .with_read(|d| {
                Ok((
                    incremental_block_changes(d, &facts, &mut self.tid_index)?,
                    snapshot_blocks_from_doc_settled(d),
                ))
            })
            .unwrap();
        assert!(
            settled && full_settled,
            "a tree of settled nodes reads settled"
        );
        for (id, row) in changed {
            match row {
                Some(row) => self.rows.insert(id, row),
                None => self.rows.remove(&id),
            };
        }
        let (from_nothing, scan) = doc
            .with_read(|d| Ok((build_tid_index(d), scan_tree(&d.get_tree(TREE_NAME)))))
            .unwrap();
        let mut found = differences(&self.rows, &full);
        if self.tid_index != from_nothing {
            found.push("the reader's index is not an index built now".into());
        }
        if doc.stable_id_index_snapshot().unwrap() != scan {
            found.push("the doc's index is not an index built now".into());
        }
        found
    }
}

fn differences(
    incremental: &HashMap<String, SnapshotBlock>,
    full: &HashMap<String, SnapshotBlock>,
) -> Vec<String> {
    let mut ids: Vec<&String> = incremental.keys().chain(full.keys()).collect();
    ids.sort();
    ids.dedup();
    ids.into_iter()
        .filter_map(|id| match (incremental.get(id), full.get(id)) {
            (Some(_), None) => Some(format!("{id}: a row the full reader does not give")),
            (None, Some(_)) => Some(format!("{id}: no row, the full reader gives one")),
            (Some(a), Some(b)) if a != b => Some(format!("{id}: {a:?} instead of {b:?}")),
            _ => None,
        })
        .collect()
}

/// One step of a case. `on` is the device (0 or 1). A node is named by its
/// place among the creates of the case; a step whose node the device cannot
/// use that way does nothing.
#[derive(Debug, Clone)]
enum Op {
    /// `id` may be carried already: then the new node is its twin.
    Create {
        on: usize,
        id: usize,
        under: Option<usize>,
        page: bool,
    },
    Delete {
        on: usize,
        node: usize,
    },
    /// Also takes a node under a deleted node, which brings it back.
    Move {
        on: usize,
        node: usize,
        to: Option<usize>,
    },
    Edit {
        on: usize,
        node: usize,
    },
    TogglePage {
        on: usize,
        node: usize,
    },
    WriteId {
        on: usize,
        node: usize,
        id: usize,
    },
    /// The device takes everything the other one has.
    Import {
        on: usize,
    },
    /// Back to the state the device had `steps` own changes ago.
    Revert {
        on: usize,
        steps: usize,
    },
    Restart {
        on: usize,
    },
    Read {
        on: usize,
    },
}

const IDS: usize = 8;
const NODES: usize = 24;

fn op() -> impl Strategy<Value = Op> {
    let on = || 0..2usize;
    let node = || 0..NODES;
    let place = || proptest::option::weighted(0.8, 0..NODES);
    prop_oneof![
        8 => (on(), 0..IDS, place(), any::<bool>())
            .prop_map(|(on, id, under, page)| Op::Create { on, id, under, page }),
        4 => (on(), node()).prop_map(|(on, node)| Op::Delete { on, node }),
        3 => (on(), node(), place()).prop_map(|(on, node, to)| Op::Move { on, node, to }),
        2 => (on(), node()).prop_map(|(on, node)| Op::Edit { on, node }),
        1 => (on(), node()).prop_map(|(on, node)| Op::TogglePage { on, node }),
        2 => (on(), node(), 0..IDS).prop_map(|(on, node, id)| Op::WriteId { on, node, id }),
        5 => on().prop_map(|on| Op::Import { on }),
        1 => (on(), 1..6usize).prop_map(|(on, steps)| Op::Revert { on, steps }),
        1 => on().prop_map(|on| Op::Restart { on }),
        5 => on().prop_map(|on| Op::Read { on }),
    ]
}

fn case() -> impl Strategy<Value = Vec<Op>> {
    let start = prop_oneof![
        Just(Vec::new()),
        Just(shared_page()),
        Just(page_on_its_way_back()),
    ];
    (start, proptest::collection::vec(op(), 10..60)).prop_map(|(start, ops)| [start, ops].concat())
}

/// What the cases drew. A raced create is a block that an import brings under
/// a page the importing device no longer has.
#[derive(Debug, Default, Clone, PartialEq)]
struct Drawn {
    raced_after_delete: usize,
    raced_before_delete: usize,
    raced_beside_known_child: usize,
    twins_that_differ: usize,
    twin_deletes_smallest: usize,
    twin_deletes_larger: usize,
    parents_back: usize,
    reads_after_several_imports: usize,
    reads_after_import_and_local: usize,
}

struct Device {
    doc: Arc<LoroDocument>,
    backend: LoroBackend,
    reader: Reader,
    history: Vec<Frontiers>,
    /// Imports and own steps since the last read.
    unread: (usize, usize),
}

impl Device {
    fn new(doc: LoroDocument) -> Self {
        let doc = Arc::new(doc);
        Self {
            backend: LoroBackend::from_document(doc.clone(), Arc::new(SystemClock)),
            reader: Reader::new(&doc),
            doc,
            history: Vec::new(),
            unread: (0, 0),
        }
    }

    fn tree<R>(&self, read: impl FnOnce(&LoroTree) -> R) -> R {
        self.doc
            .with_read(|d| Ok(read(&d.get_tree(TREE_NAME))))
            .unwrap()
    }

    fn write(&self, write: impl FnOnce(&loro::LoroDoc, &LoroTree) -> anyhow::Result<()>) {
        self.doc
            .with_write(WriteOrigin::BlockOps, |d| write(d, &d.get_tree(TREE_NAME)))
            .unwrap();
    }

    fn live(&self, node: TreeID) -> bool {
        self.tree(|tree| is_live(tree, node))
    }

    /// The id `node` carries, when `node` is the one the backend writes to
    /// under that id.
    fn canonical_id(&self, node: TreeID) -> Option<String> {
        self.tree(scan_tree)
            .into_iter()
            .find_map(|(id, carriers)| (carriers[0] == node).then_some(id))
    }
}

fn is_live(tree: &LoroTree, node: TreeID) -> bool {
    tree.contains(node) && !tree.is_node_deleted(&node).unwrap()
}

/// The Lamport time and peer of the last tree op on `node`.
fn last_move(doc: &LoroDocument, node: TreeID) -> (u32, u64) {
    doc.with_read(|d| {
        let op = d.get_tree(TREE_NAME).get_last_move_id(&node).unwrap();
        let change = d.get_change(op).unwrap();
        Ok((
            change.lamport + (op.counter - change.id.counter) as u32,
            op.peer,
        ))
    })
    .unwrap()
}

struct Case {
    rt: tokio::runtime::Runtime,
    devices: [Device; 2],
    nodes: Vec<TreeID>,
    writes: usize,
    restarts: u64,
    drawn: Drawn,
}

impl Case {
    fn new() -> Self {
        let device = |peer| {
            Device::new(LoroDocument::new_with_peer_id("reader".into(), Some(peer)).unwrap())
        };
        Self {
            rt: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap(),
            devices: [device(1), device(2)],
            nodes: Vec::new(),
            writes: 0,
            restarts: 0,
            drawn: Drawn::default(),
        }
    }

    fn text(&mut self) -> String {
        self.writes += 1;
        format!("text {}", self.writes)
    }

    /// The node of a place; a place past the last create starts again at the
    /// first.
    fn node(&self, place: usize) -> Option<TreeID> {
        self.nodes
            .get(place.checked_rem(self.nodes.len())?)
            .copied()
    }

    fn live_node(&self, on: usize, node: usize) -> Option<TreeID> {
        let node = self.node(node)?;
        self.devices[on].live(node).then_some(node)
    }

    fn create(&mut self, on: usize, id: usize, under: Option<usize>, page: bool) {
        let id = format!("s{id}");
        let text = self.text();
        let parent = match under {
            None => None,
            Some(under) => match self.live_node(on, under) {
                None => return,
                parent => parent,
            },
        };
        let device = &self.devices[on];
        let taken = device.tree(scan_tree).contains_key(&id);
        let parent_uri = match parent {
            None => Some(EntityUri::no_parent()),
            Some(parent) => device.canonical_id(parent).map(|id| EntityUri::block(&id)),
        };
        if let (false, false, Some(parent_uri)) = (taken, page, parent_uri) {
            self.rt
                .block_on(device.backend.create_block(
                    parent_uri,
                    BlockContent::text(text),
                    Some(EntityUri::block(&id)),
                ))
                .unwrap();
            self.nodes.push(device.tree(scan_tree)[&id][0]);
            return;
        }
        let mut created = None;
        device.write(|d, tree| {
            let node = tree.create(parent)?;
            write_stable_id(d, node, &id)?;
            let meta = tree.get_meta(node)?;
            meta.insert_container(CONTENT_RAW, LoroText::new())?
                .insert(0, &text)?;
            if page {
                meta.insert("tags", format!("[\"{PAGE_TAG}\"]"))?;
            }
            created = Some(node);
            Ok(())
        });
        self.nodes.push(created.unwrap());
    }

    fn delete(&mut self, on: usize, node: TreeID) {
        let device = &self.devices[on];
        if let Some(carriers) = device
            .tree(scan_tree)
            .into_values()
            .find(|carriers| carriers.len() > 1 && carriers.contains(&node))
        {
            match carriers[0] == node {
                true => self.drawn.twin_deletes_smallest += 1,
                false => self.drawn.twin_deletes_larger += 1,
            }
        }
        match device.canonical_id(node) {
            Some(id) => self
                .rt
                .block_on(device.backend.delete_block(&format!("block:{id}")))
                .unwrap(),
            None => device.write(|_, tree| Ok(tree.delete(node)?)),
        }
    }

    /// The nodes of the case that the device knows and that are not live there.
    fn dead(&self, on: usize) -> Vec<TreeID> {
        self.devices[on].tree(|tree| {
            let dead = |n: &TreeID| tree.contains(*n) && !is_live(tree, *n);
            self.nodes.iter().copied().filter(dead).collect()
        })
    }

    fn parents_among(&self, on: usize, nodes: &[TreeID]) -> usize {
        self.devices[on].tree(|tree| {
            let parent = |n: &&TreeID| {
                is_live(tree, **n) && tree.children(**n).is_some_and(|c| !c.is_empty())
            };
            nodes.iter().filter(parent).count()
        })
    }

    fn import(&mut self, on: usize) {
        let (to, from) = (&self.devices[on], &self.devices[1 - on]);
        let known: Vec<bool> = self
            .nodes
            .iter()
            .map(|n| to.tree(|tree| tree.contains(*n)))
            .collect();
        let dead = self.dead(on);
        let since = to.doc.with_read(|d| Ok(d.oplog_vv())).unwrap();
        let update = from
            .doc
            .with_read(|d| Ok(d.export(ExportMode::updates(&since))?))
            .unwrap();
        to.doc.apply_update(&update).unwrap();

        for (node, was_known) in self.nodes.iter().zip(&known) {
            if *was_known || !to.tree(|tree| tree.contains(*node)) || to.live(*node) {
                continue;
            }
            let Some(TreeParentId::Node(parent)) = to.tree(|tree| tree.parent(*node)) else {
                continue;
            };
            if !dead.contains(&parent)
                || to.tree(|tree| tree.parent(parent)) != Some(TreeParentId::Deleted)
            {
                continue;
            }
            match last_move(&to.doc, parent) > last_move(&to.doc, *node) {
                true => self.drawn.raced_before_delete += 1,
                false => self.drawn.raced_after_delete += 1,
            }
            let siblings = to.tree(|tree| tree.children(parent)).unwrap_or_default();
            self.drawn.raced_beside_known_child += usize::from(
                self.nodes
                    .iter()
                    .zip(&known)
                    .any(|(n, known)| *known && siblings.contains(n)),
            );
        }
        self.drawn.parents_back += self.parents_among(on, &dead);
        self.drawn.twins_that_differ += to.tree(|tree| {
            scan_tree(tree)
                .into_values()
                .filter(|carriers| carriers.len() > 1)
                .filter(|carriers| {
                    let (a, b) = (carriers[0], carriers[1]);
                    tree.parent(a) != tree.parent(b)
                        && tree.fractional_index(a) != tree.fractional_index(b)
                })
                .count()
        });
    }

    fn apply(&mut self, op: &Op) {
        let on = match *op {
            Op::Create {
                on,
                id,
                under,
                page,
            } => {
                self.create(on, id, under, page);
                on
            }
            Op::Delete { on, node } => {
                if let Some(node) = self.live_node(on, node) {
                    self.delete(on, node);
                }
                on
            }
            Op::Move { on, node, to } => {
                let to = match to {
                    None => None,
                    Some(to) => match self.live_node(on, to) {
                        None => return,
                        to => to,
                    },
                };
                let Some(node) = self.node(node) else {
                    return;
                };
                let device = &self.devices[on];
                if device.tree(|tree| {
                    matches!(
                        tree.parent(node),
                        Some(TreeParentId::Root | TreeParentId::Node(_))
                    ) && to.is_none_or(|to| !subtree_contains(tree, node, to))
                }) {
                    device.write(|_, tree| Ok(tree.mov(node, to)?));
                }
                on
            }
            Op::Edit { on, node } => {
                let text = self.text();
                if let Some(node) = self.live_node(on, node) {
                    self.devices[on].write(|_, tree| {
                        let meta = tree.get_meta(node)?;
                        let Some(ValueOrContainer::Container(Container::Text(old))) =
                            meta.get(CONTENT_RAW)
                        else {
                            panic!("{node:?} has no text container");
                        };
                        write_block_text(&old, &text)
                    });
                }
                on
            }
            Op::TogglePage { on, node } => {
                if let Some(node) = self.live_node(on, node) {
                    self.devices[on].write(|_, tree| {
                        let meta = tree.get_meta(node)?;
                        let page = format!("[\"{PAGE_TAG}\"]");
                        let is_page = meta
                            .get_typed("tags", |v| v.as_string().map(|s| **s == page))
                            .unwrap_or(false);
                        meta.insert("tags", if is_page { "[]" } else { &page })?;
                        Ok(())
                    });
                }
                on
            }
            Op::WriteId { on, node, id } => {
                if let Some(node) = self.live_node(on, node) {
                    self.devices[on].write(|d, _| write_stable_id(d, node, &format!("s{id}")));
                }
                on
            }
            Op::Import { on } => {
                self.import(on);
                on
            }
            Op::Revert { on, steps } => {
                let dead = self.dead(on);
                let device = &self.devices[on];
                if let Some(at) = device.history.len().checked_sub(steps + 1) {
                    let version = device.history[at].clone();
                    device
                        .doc
                        .with_write(WriteOrigin::BlockOps, |d| Ok(d.revert_to(&version)?))
                        .unwrap();
                }
                self.drawn.parents_back += self.parents_among(on, &dead);
                on
            }
            Op::Restart { on } => {
                self.restarts += 1;
                let doc = LoroDocument::new_with_peer_id(
                    "reader".into(),
                    Some(self.devices[on].doc.peer_id() + 10 * self.restarts),
                )
                .unwrap();
                doc.apply_update(&self.devices[on].doc.export_snapshot().unwrap())
                    .unwrap();
                self.devices[on] = Device::new(doc);
                on
            }
            Op::Read { .. } => return,
        };
        let device = &mut self.devices[on];
        let now = device.doc.with_read(|d| Ok(d.state_frontiers())).unwrap();
        if device.history.last() != Some(&now) {
            match op {
                Op::Import { .. } => device.unread.0 += 1,
                _ => device.unread.1 += 1,
            }
        }
        device.history.push(now);
    }

    fn read(&mut self, on: usize, when: &str) -> Result<(), String> {
        let device = &mut self.devices[on];
        let (imports, own) = std::mem::take(&mut device.unread);
        self.drawn.reads_after_several_imports += usize::from(imports > 1);
        self.drawn.reads_after_import_and_local += usize::from(imports > 0 && own > 0);
        let found = device.reader.read(&device.doc);
        match found.is_empty() {
            true => Ok(()),
            false => Err(format!(
                "incremental result differs from the full reader on device {on} {when}: {found:#?}"
            )),
        }
    }
}

fn run(ops: &[Op]) -> (Drawn, Result<(), String>) {
    let mut case = Case::new();
    for (at, op) in ops.iter().enumerate() {
        case.apply(op);
        if let Op::Read { on } = *op {
            let read = case.read(on, &format!("at step {at}"));
            if read.is_err() {
                return (case.drawn, read);
            }
        }
    }
    let end = case
        .read(0, "at the end")
        .and_then(|()| case.read(1, "at the end"));
    (case.drawn, end)
}

fn create(on: usize, id: usize, under: impl Into<Option<usize>>) -> Op {
    Op::Create {
        on,
        id,
        under: under.into(),
        page: false,
    }
}

fn page(on: usize, id: usize) -> Op {
    Op::Create {
        on,
        id,
        under: None,
        page: true,
    }
}

fn delete(on: usize, node: usize) -> Op {
    Op::Delete { on, node }
}

fn import(on: usize) -> Op {
    Op::Import { on }
}

fn read(on: usize) -> Op {
    Op::Read { on }
}

/// Both devices know a page with one child and have read it.
fn shared_page() -> Vec<Op> {
    vec![page(0, 0), create(0, 1, 0), import(1), read(0), read(1)]
}

/// Device 1 has the page below a node that it deleted. Device 0 has moved the
/// page to the root again, and device 1 does not know.
fn page_on_its_way_back() -> Vec<Op> {
    let to = |to| Op::Move { on: 0, node: 0, to };
    let steps = vec![
        create(0, 0, None),
        import(1),
        delete(1, 2),
        to(Some(2)),
        import(1),
        to(None),
    ];
    [shared_page(), steps].concat()
}

/// Explicit states. Every case runs through the same property as the random
/// ones.
fn examples() -> Vec<(&'static str, Vec<Op>)> {
    let after = |steps: Vec<Op>| [shared_page(), steps].concat();
    let twins = || {
        vec![
            create(0, 0, None),
            create(0, 1, 0),
            create(0, 2, None),
            page(1, 1),
        ]
    };
    let with_twins = |steps: Vec<Op>| [twins(), steps].concat();
    let to = |node, to| Op::Move { on: 0, node, to };
    // Device 1 deletes a node, gets the page below it, then the delete of the
    // page's child, then the page at the root again: one import each.
    let in_three_imports = |between: Vec<Op>| {
        [
            after(vec![create(0, 0, None), import(1), read(1)]),
            vec![delete(1, 2), to(0, Some(2)), import(1)],
            between.clone(),
            vec![delete(0, 1), import(1)],
            between,
            vec![to(0, None), import(1)],
        ]
        .concat()
    };
    vec![
        (
            "a raced create under a page deleted after it, beside a known child",
            after(vec![
                create(1, 2, 0),
                create(0, 3, None),
                create(0, 4, None),
                delete(0, 0),
                import(0),
            ]),
        ),
        (
            "a raced create under a page deleted before it, beside a known child",
            after(vec![
                create(1, 3, None),
                create(1, 4, None),
                create(1, 2, 0),
                delete(0, 0),
                import(0),
            ]),
        ),
        (
            "a raced create imported after the delete was read",
            after(vec![create(1, 2, 0), delete(0, 0), read(0), import(0)]),
        ),
        (
            "a raced grandchild under a page deleted two levels up",
            after(vec![create(1, 2, 1), delete(0, 0), import(0)]),
        ),
        (
            "a child moved out of a deleted page comes back with its own child",
            after(vec![
                create(0, 2, 1),
                delete(0, 0),
                read(0),
                Op::Move {
                    on: 0,
                    node: 1,
                    to: None,
                },
            ]),
        ),
        (
            "a child leaves a deleted page with its own child before the next read",
            after(vec![
                create(0, 2, 1),
                read(0),
                delete(0, 0),
                Op::Move {
                    on: 0,
                    node: 1,
                    to: None,
                },
            ]),
        ),
        (
            "an import puts a page under a deleted node and back, and deletes its child",
            after(vec![
                create(0, 0, None),
                import(1),
                Op::Move {
                    on: 0,
                    node: 0,
                    to: Some(2),
                },
                delete(0, 1),
                delete(1, 2),
                Op::Move {
                    on: 0,
                    node: 0,
                    to: None,
                },
                import(1),
            ]),
        ),
        (
            "a page goes under a deleted node, loses its child and comes back, a read after each import",
            in_three_imports(vec![read(1)]),
        ),
        (
            "a page goes under a deleted node, loses its child and comes back, one read for three imports",
            in_three_imports(Vec::new()),
        ),
        (
            "a page goes under a deleted node, loses its child and comes back, own writes between the imports",
            in_three_imports(vec![create(1, 5, None), read(1), create(1, 6, None)]),
        ),
        (
            "a deleted page comes back with its child",
            after(vec![delete(0, 0), read(0), Op::Revert { on: 0, steps: 1 }]),
        ),
        (
            "an import brings the smaller twin",
            with_twins(vec![read(1), import(1)]),
        ),
        (
            "an import brings the larger twin",
            with_twins(vec![read(0), import(0)]),
        ),
        (
            "a create beside the larger twin",
            with_twins(vec![import(0), read(0), create(0, 5, None)]),
        ),
        (
            "the smaller twin is deleted",
            with_twins(vec![import(0), read(0), delete(0, 1)]),
        ),
        (
            "the larger twin is deleted",
            with_twins(vec![import(0), read(0), delete(0, 3)]),
        ),
        (
            "a node with a child takes another id",
            vec![
                create(0, 0, None),
                create(0, 1, 0),
                read(0),
                Op::WriteId {
                    on: 0,
                    node: 0,
                    id: 2,
                },
            ],
        ),
    ]
}

#[test]
fn every_explicit_state_reads_like_the_full_reader() {
    // The order of a hash set is new in each run.
    const RUNS: usize = 16;
    let mut wrong = BTreeMap::new();
    for (name, ops) in examples() {
        for _ in 0..RUNS {
            if let (_, Err(found)) = run(&ops) {
                let (runs, _) = wrong.entry(name).or_insert((0, found));
                *runs += 1;
            }
        }
    }
    for (name, (runs, first)) in &wrong {
        println!("{name}: {runs} of {RUNS} runs, first: {first}");
    }
    assert!(
        wrong.is_empty(),
        "incremental result differs from the full reader in {:?}",
        wrong.keys()
    );
}

#[test]
fn every_incremental_read_agrees_with_the_full_reader() {
    let total = RefCell::new(Drawn::default());
    let outcome = TestRunner::new(ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::with_cases(400)
    })
    .run(&case(), |ops| {
        let (drawn, outcome) = run(&ops);
        total.borrow_mut().add(&drawn);
        outcome.map_err(TestCaseError::fail)
    });
    let drawn = total.into_inner();
    println!("{drawn:?}");
    outcome.unwrap_or_else(|e| panic!("{e}"));
    let Drawn {
        raced_after_delete,
        raced_before_delete,
        raced_beside_known_child,
        twins_that_differ,
        twin_deletes_smallest,
        twin_deletes_larger,
        parents_back,
        reads_after_several_imports,
        reads_after_import_and_local,
    } = drawn;
    assert!(
        [
            raced_after_delete,
            raced_before_delete,
            raced_beside_known_child,
            twins_that_differ,
            twin_deletes_smallest,
            twin_deletes_larger,
            parents_back,
            reads_after_several_imports,
            reads_after_import_and_local,
        ]
        .iter()
        .all(|&n| n > 0),
        "a shape was never drawn"
    );
}

impl Drawn {
    fn add(&mut self, other: &Drawn) {
        self.raced_after_delete += other.raced_after_delete;
        self.raced_before_delete += other.raced_before_delete;
        self.raced_beside_known_child += other.raced_beside_known_child;
        self.twins_that_differ += other.twins_that_differ;
        self.twin_deletes_smallest += other.twin_deletes_smallest;
        self.twin_deletes_larger += other.twin_deletes_larger;
        self.parents_back += other.parents_back;
        self.reads_after_several_imports += other.reads_after_several_imports;
        self.reads_after_import_and_local += other.reads_after_import_and_local;
    }
}
