//! Differential PBT of the global tree's mount index by document id: the
//! reference is the tree scan `registered_mount` ran before the index (every
//! live node, ascending by `TreeID`, the first mount whose file has the id
//! wins). Lookups run after every change, so the index is built at the first
//! one ("boot") and every later change reaches it through invalidation:
//! mounts added, deleted, moved, re-kinded and re-identified after boot.

use loro::LoroDoc;
use loro::TreeID;
use proptest::prelude::*;
use proptest::sample::Index;

use crate::loro_backend::MountCache;
use crate::loro_backend::STABLE_ID;
use crate::loro_backend::TREE_NAME;
use crate::loro_backend::document_mount_kind;
use crate::loro_backend::live_nodes_by_id;
use crate::loro_backend::registered_mount_of;
use crate::shared_tree::ShareKind;
use crate::shared_tree::SharedTreeId;

const IDS: usize = 5;

#[derive(Debug, Clone)]
enum KindDraw {
    Unrecorded,
    Block,
    Page(usize),
    Corrupt,
}

#[derive(Debug, Clone)]
enum Op {
    Block {
        parent: Option<Index>,
        id: usize,
    },
    Mount {
        parent: Option<Index>,
        id: usize,
        kind: KindDraw,
    },
    Record {
        node: Index,
        kind: KindDraw,
    },
    Rewrite {
        node: Index,
        id: usize,
    },
    Delete {
        node: Index,
    },
    Move {
        node: Index,
        parent: Option<Index>,
    },
}

/// A stored stable id: bare or `block:`-prefixed, as both occur on disk.
fn stored_id(i: usize) -> String {
    if i % 3 == 0 {
        format!("block:d{}", i % IDS)
    } else {
        format!("d{}", i % IDS)
    }
}

fn kind_draw() -> impl Strategy<Value = KindDraw> {
    prop_oneof![
        1 => Just(KindDraw::Unrecorded),
        3 => Just(KindDraw::Block),
        4 => (0..IDS * 3).prop_map(KindDraw::Page),
        1 => Just(KindDraw::Corrupt),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (proptest::option::of(any::<Index>()), 0..IDS * 3)
            .prop_map(|(parent, id)| Op::Block { parent, id }),
        3 => (proptest::option::of(any::<Index>()), 0..IDS * 3, kind_draw())
            .prop_map(|(parent, id, kind)| Op::Mount { parent, id, kind }),
        2 => (any::<Index>(), kind_draw()).prop_map(|(node, kind)| Op::Record { node, kind }),
        1 => (any::<Index>(), 0..IDS * 3).prop_map(|(node, id)| Op::Rewrite { node, id }),
        2 => any::<Index>().prop_map(|node| Op::Delete { node }),
        2 => (any::<Index>(), proptest::option::of(any::<Index>()))
            .prop_map(|(node, parent)| Op::Move { node, parent }),
    ]
}

fn write_kind_draw(tree: &loro::LoroTree, node: TreeID, kind: &KindDraw) {
    let meta = tree.get_meta(node).unwrap();
    match kind {
        KindDraw::Unrecorded => crate::shared_tree::erase_kind(&meta).unwrap(),
        KindDraw::Block => {
            crate::shared_tree::record_share_kind(tree, node, &ShareKind::Block).unwrap()
        }
        KindDraw::Page(root) => crate::shared_tree::record_share_kind(
            tree,
            node,
            &ShareKind::Page {
                root: stored_id(*root),
            },
        )
        .unwrap(),
        KindDraw::Corrupt => {
            meta.insert("kind", "bogus").unwrap();
        }
    }
}

fn is_under(tree: &loro::LoroTree, node: TreeID, ancestor: TreeID) -> bool {
    let mut at = Some(node);
    while let Some(n) = at {
        if n == ancestor {
            return true;
        }
        at = match tree.parent(n) {
            Some(loro::TreeParentId::Node(p)) => Some(p),
            _ => None,
        };
    }
    false
}

fn apply(doc: &LoroDoc, op: &Op) {
    let tree = doc.get_tree(TREE_NAME);
    let live = live_nodes_by_id(&tree);
    let pick = |at: &Index| (!live.is_empty()).then(|| live[at.index(live.len())]);
    let parent_of = |at: &Option<Index>| at.as_ref().and_then(pick);
    match op {
        Op::Block { parent, id } => {
            let node = tree.create(parent_of(parent)).unwrap();
            tree.get_meta(node)
                .unwrap()
                .insert(STABLE_ID, stored_id(*id))
                .unwrap();
        }
        Op::Mount { parent, id, kind } => {
            let node = crate::shared_tree::create_mount_node(
                &tree,
                parent_of(parent),
                &SharedTreeId::new_random(),
                TreeID::new(1, 0),
            )
            .unwrap();
            tree.get_meta(node)
                .unwrap()
                .insert(STABLE_ID, stored_id(*id))
                .unwrap();
            write_kind_draw(&tree, node, kind);
        }
        Op::Record { node, kind } => {
            if let Some(node) = pick(node) {
                write_kind_draw(&tree, node, kind);
            }
        }
        Op::Rewrite { node, id } => {
            if let Some(node) = pick(node) {
                tree.get_meta(node)
                    .unwrap()
                    .insert(STABLE_ID, stored_id(*id))
                    .unwrap();
            }
        }
        Op::Delete { node } => {
            if let Some(node) = pick(node) {
                tree.delete(node).unwrap();
            }
        }
        Op::Move { node, parent } => {
            if let Some(node) = pick(node) {
                let parent = parent_of(parent);
                if parent.is_none_or(|p| !is_under(&tree, p, node)) {
                    tree.mov(node, parent).unwrap();
                }
            }
        }
    }
    doc.commit();
}

fn scan(doc: &LoroDoc, bare: &str) -> anyhow::Result<Option<holon_filesystem::MountKind>> {
    let tree = doc.get_tree(TREE_NAME);
    for node in live_nodes_by_id(&tree) {
        if let Some(kind) = document_mount_kind(&tree, node, bare)? {
            return Ok(Some(kind));
        }
    }
    Ok(None)
}

fn assert_index_is_scan(doc: &LoroDoc, index: &MountCache, step: usize) {
    for i in 0..IDS {
        let bare = format!("d{i}");
        let indexed = registered_mount_of(doc, index, &bare);
        let scanned = scan(doc, &bare);
        match (&indexed, &scanned) {
            (Ok(a), Ok(b)) => assert_eq!(a, b, "document {bare} after step {step}"),
            (Err(_), Err(_)) => {}
            _ => panic!("document {bare} after step {step}: index {indexed:?}, scan {scanned:?}"),
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// Gate: nextest (holon-loro lib).
    #[test]
    fn the_mount_index_answers_as_the_scan(
        boot in prop::collection::vec(op(), 0..12),
        after in prop::collection::vec(op(), 1..24),
    ) {
        let doc = LoroDoc::new();
        doc.set_peer_id(7).unwrap();
        for op in &boot {
            apply(&doc, op);
        }
        let index = MountCache::default();
        assert_index_is_scan(&doc, &index, 0);
        for (step, op) in after.iter().enumerate() {
            apply(&doc, op);
            assert_index_is_scan(&doc, &index, step + 1);
        }
    }
}
