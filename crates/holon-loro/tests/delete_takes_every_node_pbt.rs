//! Two devices that made the same ids apart leave several live nodes for one
//! id. A person sees one row per id (its smallest node), under the id that the
//! row's node hangs below. A delete removes what the person sees under the
//! deleted row, on every node of it, and nothing else. The children of a row
//! have one order, in the tree and in the projected sort keys.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::Relaxed;

use holon_api::ApiError;
use holon_api::BlockContent;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::repository::CoreOperations;
use holon_core::BatchRollback;
use holon_core::CrudOperations;
use holon_core::OperationProvider;
use holon_core::UndoAction;
use holon_loro::LoroBlockOperations;
use holon_loro::LoroDocument;
use holon_loro::LoroDocumentStore;
use holon_loro::WriteOrigin;
use holon_loro::loro_backend::LoroBackend;
use holon_loro::loro_document_store::DocScope;
use holon_loro::shared_tree::ExitRoot;
use holon_loro::snapshot_blocks_from_doc;
use proptest::prelude::*;
use proptest::sample::Index;
use proptest::test_runner::TestRunner;
use tokio::sync::RwLock;

const POOL: usize = 5;

/// One device's tree before the first exchange: the ids it makes, in order,
/// each under one it made before or at the top.
type Forest = Vec<(usize, Option<usize>)>;

#[derive(Debug, Clone, Copy)]
enum Delete {
    Subtree,
    KeepChildren,
    Bare,
}

#[derive(Debug, Clone)]
struct Case {
    ours: Forest,
    theirs: Forest,
    ours_is_smaller: bool,
    /// Moves on our device after the exchange; one that would hang a row
    /// below itself is skipped.
    moves: Vec<(usize, Option<usize>)>,
    target: usize,
    delete: Delete,
}

/// Id to the parent id and text of its row.
type Rows = BTreeMap<String, (String, String)>;

fn id(i: usize) -> EntityUri {
    EntityUri::block(&format!("n{i}"))
}

fn parent(at: Option<usize>) -> EntityUri {
    at.map_or_else(EntityUri::no_parent, id)
}

fn rows(doc: &LoroDocument) -> Rows {
    doc.with_read(|d| Ok(snapshot_blocks_from_doc(d)))
        .unwrap()
        .into_iter()
        .map(|(id, row)| (id, (row.block.parent_id.to_string(), row.block.content)))
        .collect()
}

fn is_below(rows: &Rows, id: &str, above: &str) -> bool {
    let mut at = id;
    loop {
        if at == above {
            return true;
        }
        match rows.get(at) {
            Some((parent, _)) => at = parent,
            None => return false,
        }
    }
}

fn children(rows: &Rows, parent: &str) -> Vec<String> {
    rows.iter()
        .filter(|(_, (p, _))| p == parent)
        .map(|(id, _)| id.clone())
        .collect()
}

/// The children of every row, as a reader of the projected rows orders them.
/// A fork, which no `LoroDocument` wraps, projects the same rows.
fn projected_order(doc: &LoroDocument) -> BTreeMap<String, Vec<String>> {
    let (blocks, of_fork) = doc
        .with_read(|d| {
            Ok((
                snapshot_blocks_from_doc(d),
                snapshot_blocks_from_doc(&d.fork()),
            ))
        })
        .unwrap();
    assert_eq!(blocks, of_fork, "the rows of a fork");
    let mut placed: Vec<_> = blocks
        .iter()
        .map(|(id, row)| (&row.sort_key, id, row.block.parent_id.to_string()))
        .collect();
    placed.sort();
    let mut order: BTreeMap<String, Vec<String>> =
        blocks.keys().map(|id| (id.clone(), Vec::new())).collect();
    for (_, id, parent) in placed {
        order.entry(parent).or_default().push(id.clone());
    }
    order
}

/// The tree and the projected rows give the children of each row in one order.
async fn assert_one_order(doc: &Arc<LoroDocument>, at: &str) {
    for (row, projected) in projected_order(doc) {
        let listed = backend(doc).list_children(&row).await.unwrap();
        assert_eq!(listed, projected, "the children of {row} {at}");
    }
}

fn backend(doc: &Arc<LoroDocument>) -> LoroBackend {
    LoroBackend::from_document(doc.clone(), Arc::new(holon_api::SystemClock))
}

async fn plant(doc: &Arc<LoroDocument>, forest: &Forest, device: &str) {
    for &(i, at) in forest {
        backend(doc)
            .create_block(
                parent(at),
                BlockContent::text(format!("n{i} of {device}")),
                Some(id(i)),
            )
            .await
            .unwrap();
    }
}

fn exchange(a: &LoroDocument, b: &LoroDocument) {
    for (from, to) in [(a, b), (b, a)] {
        to.apply_update_with_origin(WriteOrigin::SyncImport, &from.export_snapshot().unwrap())
            .unwrap();
    }
}

/// The moves offered to the product, and those it refused.
#[derive(Default)]
struct Moves {
    offered: AtomicUsize,
    refused: AtomicUsize,
}

impl Moves {
    /// Whether the row moved. A move that is no loop in the rows can be one in
    /// the nodes, below the second node of a row; the product refuses it.
    async fn try_move(
        &self,
        backend: &LoroBackend,
        doc: &LoroDocument,
        row: &str,
        to: &str,
    ) -> bool {
        self.offered.fetch_add(1, Relaxed);
        let before = rows(doc);
        match backend.update_block_position(row, to, None).await {
            Ok(()) => {
                let listed = backend.list_children(to).await.unwrap();
                assert_eq!(listed[0], row, "a row placed first under {to} is first");
                true
            }
            Err(ApiError::CyclicMove { .. }) => {
                assert_eq!(rows(doc), before, "a refused move changes nothing");
                self.refused.fetch_add(1, Relaxed);
                false
            }
            Err(other) => panic!("move of {row} under {to}: {other:?}"),
        }
    }
}

async fn check(case: &Case, moves: &Moves) {
    let dir = tempfile::tempdir().unwrap();
    let (our_peer, their_peer) = if case.ours_is_smaller {
        (5, 50)
    } else {
        (50, 5)
    };
    let store = LoroDocumentStore::new(dir.path().to_path_buf()).with_peer_id(Some(our_peer));
    let ours = store.get_doc(DocScope::Global).await.unwrap();
    let theirs =
        Arc::new(LoroDocument::new_with_peer_id("theirs".into(), Some(their_peer)).unwrap());
    let ops = LoroBlockOperations::new(
        Arc::new(RwLock::new(store.clone())),
        Arc::new(holon_api::SystemClock),
    );
    let ours_backend = backend(&ours);

    plant(&ours, &case.ours, "ours").await;
    plant(&theirs, &case.theirs, "theirs").await;
    exchange(&ours, &theirs);
    assert_one_order(&ours, "after the exchange").await;
    assert_eq!(projected_order(&ours), projected_order(&theirs));
    for &(i, to) in &case.moves {
        let (now, moved, to) = (rows(&ours), id(i), parent(to));
        let held = |uri: &EntityUri| now.contains_key(uri.as_str());
        if !held(&moved)
            || !(to.is_no_parent() || held(&to))
            || is_below(&now, to.as_str(), moved.as_str())
        {
            continue;
        }
        moves
            .try_move(&ours_backend, &ours, moved.as_str(), to.as_str())
            .await;
    }
    exchange(&ours, &theirs);
    assert_one_order(&ours, "after the moves").await;

    let before = rows(&ours);

    let target = id(case.target);
    let target_id = target.as_str();
    let Some((above, _)) = before.get(target_id).cloned() else {
        return;
    };
    let kids = children(&before, target_id);
    let mut expected = before.clone();
    let batch = ops.open().await.unwrap();
    let mut inverse = None;
    match case.delete {
        Delete::Subtree => {
            batch
                .id()
                .scope(ours_backend.delete_exiting_shares(target_id, ExitRoot::WithSubtree))
                .await
                .unwrap();
            expected.retain(|row, _| !is_below(&before, row, target_id));
        }
        Delete::KeepChildren => {
            // The steps of `delete_keep_children`, which needs the SQL side.
            let steps = async {
                for kid in ours_backend.list_children(target_id).await.unwrap() {
                    if !moves.try_move(&ours_backend, &ours, &kid, &above).await {
                        return false;
                    }
                }
                ours_backend.delete_block(target_id).await.unwrap();
                true
            };
            if !batch.id().scope(steps).await {
                return;
            }
            expected.remove(target_id);
            for kid in &kids {
                expected.get_mut(kid).unwrap().0 = above.clone();
            }
        }
        Delete::Bare => {
            let deleted = batch.id().scope(ops.delete(target_id)).await;
            assert_eq!(
                deleted.is_ok(),
                kids.is_empty(),
                "a bare delete is refused exactly for a row with children"
            );
            if let Ok(result) = deleted {
                expected.remove(target_id);
                inverse = Some(result.undo);
            }
        }
    }
    assert_eq!(rows(&ours), expected, "our device after the delete");
    exchange(&ours, &theirs);
    assert_eq!(rows(&theirs), expected, "the other device after a round");

    match inverse {
        Some(UndoAction::Undo(op)) => {
            let params = op.params.into_iter().map(|(k, v)| (k.into(), v)).collect();
            ops.execute_operation(&EntityName::new("block"), &op.op_name, params)
                .await
                .unwrap();
        }
        Some(other) => panic!("a bare delete has an undo, got {other:?}"),
        None => {
            batch.roll_back().await.unwrap();
        }
    }
    assert_eq!(rows(&ours), before, "our device after the undo");
    exchange(&ours, &theirs);
    assert_eq!(rows(&theirs), before, "the other device after the undo");
    assert_one_order(&ours, "after the undo").await;
    assert_eq!(projected_order(&ours), projected_order(&theirs));
}

fn run(case: &Case, moves: &Moves) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(check(case, moves));
}

fn forest() -> impl Strategy<Value = Forest> {
    let ids: Vec<usize> = (0..POOL).collect();
    (
        proptest::sample::subsequence(ids, 1..=POOL).prop_shuffle(),
        proptest::collection::vec(proptest::option::weighted(0.8, any::<Index>()), POOL),
    )
        .prop_map(|(ids, parents)| {
            ids.iter()
                .enumerate()
                .map(|(n, &i)| {
                    let at = parents[n].filter(|_| n > 0).map(|at| ids[at.index(n)]);
                    (i, at)
                })
                .collect()
        })
}

fn case() -> impl Strategy<Value = Case> {
    (
        forest(),
        forest(),
        any::<bool>(),
        proptest::collection::vec((0..POOL, proptest::option::of(0..POOL)), 0..4),
        0..POOL,
        prop_oneof![
            3 => Just(Delete::Subtree),
            1 => Just(Delete::KeepChildren),
            2 => Just(Delete::Bare),
        ],
    )
        .prop_map(
            |(ours, theirs, ours_is_smaller, moves, target, delete)| Case {
                ours,
                theirs,
                ours_is_smaller,
                moves,
                target,
                delete,
            },
        )
}

/// Page 0 on both devices, entry 1 of ours and entry 2 of theirs below it.
fn doubled_page(target: usize, delete: Delete) -> Case {
    Case {
        ours: vec![(0, None), (1, Some(0))],
        theirs: vec![(0, None), (2, Some(0))],
        ours_is_smaller: true,
        moves: vec![],
        target,
        delete,
    }
}

fn fixed_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for delete in [Delete::Subtree, Delete::KeepChildren, Delete::Bare] {
        for target in 0..3 {
            cases.push(doubled_page(target, delete));
        }
        // Pages 0 and 3 on both devices, 3 below 0, an entry of each device in
        // page 3; page 3 stays, or moves out before page 0 goes.
        for moves in [vec![], vec![(3, None)]] {
            cases.push(Case {
                ours: vec![(0, None), (3, Some(0)), (1, Some(3))],
                theirs: vec![(0, None), (3, Some(0)), (2, Some(3))],
                moves,
                ..doubled_page(0, delete)
            });
        }
        // Page 0 moves under our page 3, which then goes.
        cases.push(Case {
            ours: vec![(0, None), (1, Some(0)), (3, None)],
            moves: vec![(0, Some(3))],
            ..doubled_page(3, delete)
        });
    }
    // Row 3 under row 2, whose node hangs below row 3's own through the second
    // node of row 4: the product refuses this move.
    cases.push(Case {
        ours: vec![(3, None), (4, Some(3)), (2, Some(4))],
        theirs: vec![(4, None)],
        moves: vec![(3, Some(2))],
        ..doubled_page(4, Delete::Subtree)
    });
    // The row of entry 3 goes with entry 4, its second node hangs below the
    // deleted page itself.
    cases.push(Case {
        ours: vec![(2, None), (3, Some(2)), (4, Some(2))],
        theirs: vec![(3, None)],
        moves: vec![(3, Some(4))],
        ..doubled_page(2, Delete::Subtree)
    });
    let theirs_smaller = cases.clone().into_iter().map(|case| Case {
        ours_is_smaller: false,
        ..case
    });
    cases.extend(theirs_smaller.collect::<Vec<_>>());
    cases
}

#[test]
fn a_delete_takes_every_node_of_what_it_removes_fixed() {
    let red: Vec<String> = fixed_cases()
        .iter()
        .filter(|case| std::panic::catch_unwind(|| run(case, &Moves::default())).is_err())
        .map(|case| format!("{case:?}"))
        .collect();
    assert!(red.is_empty(), "{} red:\n{}", red.len(), red.join("\n"));
}

#[test]
fn a_delete_takes_every_node_of_what_it_removes() {
    let moves = Moves::default();
    let mut runner = TestRunner::new(ProptestConfig {
        source_file: Some(file!()),
        cases: ProptestConfig::default().cases.max(256),
        ..ProptestConfig::default()
    });
    runner
        .run(&case(), |case| {
            run(&case, &moves);
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
    let (offered, refused) = (moves.offered.into_inner(), moves.refused.into_inner());
    println!("moves offered {offered}, refused as a loop in the nodes {refused}");
    assert!(
        refused * 2 <= offered,
        "{refused} of {offered} moves refused: the cases test too few moves"
    );
}
