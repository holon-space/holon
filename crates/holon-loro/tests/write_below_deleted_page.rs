//! A write that names a node by its raw `TreeID` below a deleted page changes
//! nothing: it is refused, and a delete finds nothing to do.
//!
//! The cases are the full product of the small input space, so there is no
//! random generator.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;

use holon_api::BlockContent;
use holon_api::BlockEdges;
use holon_api::EntityUri;
use holon_api::SystemClock;
use holon_api::repository::CoreOperations;
use holon_api::repository::NewBlock;
use holon_loro::LoroBackend;
use holon_loro::LoroDocument;
use holon_loro::TREE_NAME;
use holon_loro::loro_backend::NewBlockWithProperties;
use loro::ExportMode;
use loro::LoroValue;
use loro::TreeID;
use loro::TreeParentId;

/// Who deletes the page.
#[derive(Debug, Clone, Copy)]
enum Deleter {
    ThisDevice,
    Peer,
}

/// A write that names the node `at` in one of its arguments.
#[derive(Debug, Clone, Copy)]
enum Write {
    Content,
    Tags,
    Delete,
    MoveIt,
    ReparentIt,
    CreateUnder,
    CreateBatchUnder,
    CreateManyUnder,
    CreateAfter,
    MoveUnder,
    ReparentUnder,
    PlaceFirstUnder,
    PlaceUnderAfterLiveSibling,
    MoveAfter,
    PlaceAfter,
}

const WRITES: [Write; 15] = [
    Write::Content,
    Write::Tags,
    Write::Delete,
    Write::MoveIt,
    Write::ReparentIt,
    Write::CreateUnder,
    Write::CreateBatchUnder,
    Write::CreateManyUnder,
    Write::CreateAfter,
    Write::MoveUnder,
    Write::ReparentUnder,
    Write::PlaceFirstUnder,
    Write::PlaceUnderAfterLiveSibling,
    Write::MoveAfter,
    Write::PlaceAfter,
];

fn block(id: &str) -> EntityUri {
    EntityUri::block(id)
}

fn raw(node: TreeID) -> EntityUri {
    EntityUri::block(&format!("{}:{}", node.peer, node.counter))
}

/// `page` > `child` > `grandchild`, and beside it `other` > `first`, `second`.
async fn store() -> (Arc<LoroDocument>, LoroBackend) {
    let doc = Arc::new(LoroDocument::new("write-below-deleted".to_string()).unwrap());
    let backend = LoroBackend::from_document(doc.clone(), Arc::new(SystemClock));
    for (id, parent) in [
        ("page", EntityUri::no_parent()),
        ("child", block("page")),
        ("grandchild", block("child")),
        ("other", EntityUri::no_parent()),
        ("first", block("other")),
        ("second", block("other")),
    ] {
        backend
            .create_block(parent, BlockContent::text(id), Some(block(id)))
            .await
            .unwrap();
    }
    (doc, backend)
}

async fn delete_page(doc: &LoroDocument, backend: &LoroBackend, deleter: Deleter) {
    match deleter {
        Deleter::ThisDevice => backend.delete_block("block:page").await.unwrap(),
        Deleter::Peer => {
            let peer = Arc::new(LoroDocument::new("write-below-deleted-peer".into()).unwrap());
            peer.apply_update(&doc.export_snapshot().unwrap()).unwrap();
            LoroBackend::from_document(peer.clone(), Arc::new(SystemClock))
                .delete_block("block:page")
                .await
                .unwrap();
            let since = doc.with_read(|d| Ok(d.oplog_vv())).unwrap();
            let update = peer
                .with_read(|d| Ok(d.export(ExportMode::updates(&since))?))
                .unwrap();
            doc.apply_update(&update).unwrap();
        }
    }
}

/// Each node of the tree, the deleted ones too, with its place and its fields.
fn all_nodes(doc: &LoroDocument) -> BTreeMap<TreeID, (TreeParentId, Option<String>, LoroValue)> {
    doc.with_read(|d| {
        let tree = d.get_tree(TREE_NAME);
        Ok(tree
            .get_nodes(true)
            .into_iter()
            .map(|node| {
                let fields = tree.get_meta(node.id).unwrap().get_deep_value();
                let key = tree.fractional_index(node.id);
                (node.id, (node.parent, key, fields))
            })
            .collect())
    })
    .unwrap()
}

async fn run(backend: &LoroBackend, write: Write, at: &EntityUri) -> anyhow::Result<()> {
    let text = || BlockContent::text("new");
    let id = at.as_str();
    let new = |parent: EntityUri| NewBlock {
        id: Some(block("new")),
        ..NewBlock::text(parent, "new")
    };
    let answer = match write {
        Write::Content => backend.update_block(id, text()).await,
        Write::Tags => return backend.set_block_tags(id, &["task".to_string()]).await,
        Write::Delete => backend.delete_block(id).await,
        Write::MoveIt => backend.move_block(at, block("other"), None).await,
        Write::ReparentIt => backend.update_parent_id(id, "block:other".into()).await,
        Write::CreateUnder => backend
            .create_block(at.clone(), text(), Some(block("new")))
            .await
            .map(drop),
        Write::CreateBatchUnder => backend
            .create_blocks(vec![
                new(block("other")),
                NewBlock::text(at.clone(), "second"),
            ])
            .await
            .map(drop),
        Write::CreateManyUnder => backend
            .create_blocks_with_properties(
                [(block("other"), "new"), (at.clone(), "new-2")]
                    .map(|(parent_id, id)| NewBlockWithProperties {
                        parent_id,
                        id: block(id),
                        content: text(),
                        properties: HashMap::new(),
                        edges: BlockEdges::default(),
                    })
                    .into(),
            )
            .await
            .map(drop),
        Write::CreateAfter => backend
            .create_blocks(vec![new(block("other")).after(at.clone())])
            .await
            .map(drop),
        Write::MoveUnder => backend.move_block(&block("second"), at.clone(), None).await,
        Write::ReparentUnder => backend.update_parent_id("block:second", id.into()).await,
        Write::PlaceFirstUnder => {
            backend
                .update_block_position("block:second", id, None)
                .await
        }
        Write::PlaceUnderAfterLiveSibling => {
            backend
                .update_block_position("block:first", id, Some("block:second"))
                .await
        }
        Write::MoveAfter => {
            backend
                .move_block(&block("second"), block("other"), Some(at.clone()))
                .await
        }
        Write::PlaceAfter => {
            backend
                .update_block_position("block:second", "block:other", Some(id))
                .await
        }
    };
    Ok(answer?)
}

#[tokio::test]
async fn a_write_by_raw_id_below_a_deleted_page_changes_nothing() {
    let mut wrong = Vec::new();
    for write in WRITES {
        for depth in ["page", "child", "grandchild"] {
            for deleter in [Deleter::ThisDevice, Deleter::Peer] {
                let (doc, backend) = store().await;
                let at = raw(backend.find_tree_id_by_stable_id_sync(depth).unwrap());
                delete_page(&doc, &backend, deleter).await;

                let before = all_nodes(&doc);
                let answer = run(&backend, write, &at).await;
                let after = all_nodes(&doc);

                let refused = match (&answer, write) {
                    (Ok(()), Write::Delete) => true,
                    (Ok(()), _) => false,
                    (Err(e), _) => e.to_string().contains(&format!("Block not found: {at}")),
                };
                println!("{write:?} {depth} {deleter:?}: {answer:?}");
                if !refused || before != after {
                    wrong.push(format!(
                        "{write:?} at {depth}, deleted by {deleter:?}: answer {answer:?}, {} nodes \
                         before and {} after, changed: {}",
                        before.len(),
                        after.len(),
                        before != after
                    ));
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} cases:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// The refusals above come from the deleted page: while the page is live, the
/// same writes do change the tree. `move_block` is not here: it knows blocks by
/// their stable id and refuses each raw id.
#[tokio::test]
async fn a_write_by_raw_id_of_a_live_node_changes_the_tree() {
    for write in WRITES {
        if matches!(write, Write::MoveIt | Write::MoveUnder | Write::MoveAfter) {
            continue;
        }
        let (doc, backend) = store().await;
        let at = raw(backend.find_tree_id_by_stable_id_sync("child").unwrap());
        let before = all_nodes(&doc);
        let answer = run(&backend, write, &at).await;
        println!("{write:?}: {answer:?}");
        assert!(answer.is_ok(), "{write:?} on a live node: {answer:?}");
        assert_ne!(before, all_nodes(&doc), "{write:?} wrote nothing");
    }
}

/// The nodes below a deleted page are still in the tree, and their parent is
/// refused by its raw id as it is by its stable id.
#[tokio::test]
async fn a_node_of_a_deleted_page_lists_no_children() {
    for depth in ["page", "child"] {
        for deleter in [Deleter::ThisDevice, Deleter::Peer] {
            let (doc, backend) = store().await;
            let at = raw(backend.find_tree_id_by_stable_id_sync(depth).unwrap());
            assert_eq!(backend.list_children(at.as_str()).await.unwrap().len(), 1);
            delete_page(&doc, &backend, deleter).await;
            for id in [at, block(depth)] {
                let listed = backend.list_children(id.as_str()).await;
                assert!(listed.is_err(), "{id}, deleted by {deleter:?}: {listed:?}");
            }
        }
    }
}
