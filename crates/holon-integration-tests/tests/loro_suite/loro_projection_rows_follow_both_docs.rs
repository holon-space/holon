//! After each pass that can write, the sink holds a row for each block of the
//! global and of the layout doc, and no other row, whatever peer ids the two
//! docs have.
//!
//! @pbt kind harness
//! @pbt covers projection-node-index — a deleted page whose blocks keep their
//!   rows, and a delete in one doc that retracts a row of the other

use std::sync::Arc;

use anyhow::Result;
use holon_api::repository::CoreOperations;
use holon_core::OriginTaggedWrites;
use holon_integration_tests::pbt::engine_views::engine_caught_up;
use holon_loro::DocScope;
use holon_loro::LoroBackend;
use holon_loro::LoroDocument;
use holon_loro::LoroDocumentStore;
use holon_loro::LoroProjection;
use holon_loro::SinkReader;
use holon_loro::TREE_NAME;
use holon_loro::WriteOrigin;
use holon_loro::snapshot_blocks_from_doc;
use loro::Frontiers;
use loro::TreeID;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;
use tokio::sync::RwLock;

use super::projection_harness::MemorySink;

#[derive(Debug, Clone, Copy)]
enum Doc {
    Global,
    Layout,
}

const NODES: usize = 8;

/// A node number picks among the doc's live nodes, oldest first.
#[derive(Debug, Clone, Copy)]
enum Step {
    Create {
        doc: Doc,
        parent: Option<usize>,
    },
    Delete {
        doc: Doc,
        node: usize,
    },
    Project,
    /// A delete that commits after the pass read both docs and before it ends.
    /// The pass only has that window when it writes a row.
    ProjectDuringDelete {
        doc: Doc,
        node: usize,
    },
    /// A pass whose write of the rows fails.
    ProjectFailing,
}

fn step() -> impl Strategy<Value = Step> {
    let doc = || prop_oneof![Just(Doc::Global), Just(Doc::Layout)];
    prop_oneof![
        4 => (doc(), proptest::option::weighted(0.7, 0..NODES))
            .prop_map(|(doc, parent)| Step::Create { doc, parent }),
        2 => (doc(), 0..NODES).prop_map(|(doc, node)| Step::Delete { doc, node }),
        3 => Just(Step::Project),
        2 => (doc(), 0..NODES)
            .prop_map(|(doc, node)| Step::ProjectDuringDelete { doc, node }),
        2 => Just(Step::ProjectFailing),
    ]
}

/// Each doc first gets the same creates: one peer id then mints each node id
/// in both docs, until the first delete.
fn steps() -> impl Strategy<Value = Vec<Step>> {
    let parent = proptest::option::weighted(0.7, 0..NODES);
    (
        proptest::collection::vec(parent, 0..6),
        proptest::collection::vec(step(), 4..24),
    )
        .prop_map(|(parents, steps)| {
            let create = |doc| {
                parents
                    .iter()
                    .map(move |&parent| Step::Create { doc, parent })
            };
            create(Doc::Global)
                .chain(create(Doc::Layout))
                .chain(steps)
                .collect()
        })
}

fn live_nodes(doc: &LoroDocument) -> Result<Vec<(TreeID, String)>> {
    let mut nodes: Vec<(TreeID, String)> =
        doc.with_read(|d| Ok(holon_loro::build_tid_index(d).into_iter().collect()))?;
    nodes.sort();
    Ok(nodes)
}

fn pick(nodes: &[(TreeID, String)], at: usize) -> Option<(TreeID, String)> {
    (!nodes.is_empty()).then(|| nodes[at % nodes.len()].clone())
}

#[derive(Clone)]
struct Docs {
    global: Arc<LoroDocument>,
    layout: Arc<LoroDocument>,
}

impl Docs {
    fn get(&self, doc: Doc) -> &Arc<LoroDocument> {
        match doc {
            Doc::Global => &self.global,
            Doc::Layout => &self.layout,
        }
    }

    /// Ids of one length, so that docs with one peer id mint equal node ids.
    fn create(&self, doc: Doc, parent: Option<usize>, n: usize) -> Result<()> {
        let parent = match parent {
            Some(at) => pick(&live_nodes(self.get(doc))?, at).map(|(node, _)| node),
            None => None,
        };
        let name = match doc {
            Doc::Global => "g",
            Doc::Layout => "l",
        };
        self.get(doc)
            .with_write(WriteOrigin::Probe("rows_follow_both_docs"), |txn| {
                let node = txn.get_tree(TREE_NAME).create(parent)?;
                holon_loro::write_stable_id(txn, node, &format!("{name}{n:03}"))
            })
    }

    async fn delete(&self, doc: Doc, node: usize) -> Result<()> {
        let Some((_, id)) = pick(&live_nodes(self.get(doc))?, node) else {
            return Ok(());
        };
        LoroBackend::from_document(self.get(doc).clone(), Arc::new(holon_api::SystemClock))
            .delete_block(&id)
            .await?;
        Ok(())
    }

    fn row_ids(&self) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        for doc in [&self.global, &self.layout] {
            ids.extend(
                doc.with_read(|d| Ok(snapshot_blocks_from_doc(d)))?
                    .into_keys(),
            );
        }
        ids.sort();
        Ok(ids)
    }

    fn settled(&self, projection: &LoroProjection) -> Result<bool> {
        let head = |doc: &LoroDocument| doc.with_read(|d| Ok(d.oplog_frontiers()));
        Ok(projection.is_settled_at(&head(&self.global)?, &head(&self.layout)?))
    }
}

async fn rows_follow_both_docs(peer_id: Option<u64>, steps: &[Step]) -> Result<()> {
    let tempdir = tempfile::tempdir()?;
    let store = LoroDocumentStore::new(tempdir.path().to_path_buf()).with_peer_id(peer_id);
    let docs = Docs {
        global: store.get_doc(DocScope::Global).await?,
        layout: store.get_doc(DocScope::Layout).await?,
    };
    let sink = Arc::new(MemorySink::new());
    let (clock, engine) = holon_integration_tests::pbt::engine_views::start_views_engine();
    let projection = LoroProjection::new(
        Arc::new(RwLock::new(store)),
        Frontiers::default(),
        sink.clone() as Arc<dyn OriginTaggedWrites>,
        sink.clone() as Arc<dyn SinkReader>,
        tempdir.path().join("sidecar").join("sc.sync"),
        holon_api::block_read_model::BlockReadModel::new(),
        Arc::new(holon_conditions::ConditionBus::new()),
        clock,
        engine.clone(),
    );
    projection.install_doc_subscriptions().await?;
    projection.arm();
    for (i, step) in steps.iter().enumerate() {
        match step {
            Step::Create { doc, parent } => docs.create(*doc, *parent, i)?,
            Step::Delete { doc, node } => docs.delete(*doc, *node).await?,
            Step::ProjectDuringDelete { doc, node } => {
                let (docs, doc, node) = (docs.clone(), *doc, *node);
                sink.set_apply_hook(Arc::new(move || {
                    let docs = docs.clone();
                    std::thread::spawn(move || {
                        tokio::runtime::Builder::new_current_thread()
                            .build()?
                            .block_on(docs.delete(doc, node))
                    })
                    .join()
                    .unwrap()
                    .expect("the delete commits while the pass writes its rows");
                }));
                projection.project().await?;
                sink.set_apply_hook(Arc::new(|| {}));
            }
            Step::ProjectFailing => {
                let writes = sink.apply_calls();
                sink.set_fail(true);
                let pass = projection.project().await;
                sink.set_fail(false);
                assert_eq!(
                    pass.is_err(),
                    sink.apply_calls() > writes,
                    "step {i}: the pass did not answer as its write did"
                );
            }
            Step::Project => {
                projection.project().await?;
                engine_caught_up(&engine)?;
                assert!(
                    docs.settled(&projection)?,
                    "step {i}: the pass did not settle"
                );
                assert_eq!(
                    sink.row_ids(),
                    docs.row_ids()?,
                    "step {i}: the sink's rows (left) are not the docs' blocks (right)"
                );
            }
        }
    }
    Ok(())
}

fn run(peer_id: Option<u64>, steps: &[Step]) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(rows_follow_both_docs(peer_id, steps))
}

/// Fixed cases, run before the drawn ones.
fn examples() -> Vec<(Option<u64>, Vec<Step>)> {
    let first = 0;
    let page = |doc| {
        [
            Step::Create { doc, parent: None },
            Step::Create {
                doc,
                parent: Some(first),
            },
        ]
    };
    let delete = |doc| Step::Delete { doc, node: first };
    // One peer id: each node id names a block in both docs.
    let one_peer = |doc| {
        let steps = [
            &page(Doc::Global)[..],
            &page(Doc::Layout),
            &[Step::Project, delete(doc), Step::Project],
        ]
        .concat();
        (Some(1), steps)
    };
    let then_the_other = |first, second| {
        let (peer_id, mut steps) = one_peer(first);
        steps.extend([delete(second), Step::Project]);
        (peer_id, steps)
    };
    // The first pass walks both docs whole; the page goes while it writes.
    let during_first_pass = |doc| {
        let steps = [
            &page(doc)[..],
            &[
                Step::ProjectDuringDelete { doc, node: first },
                Step::Project,
            ],
        ]
        .concat();
        (None, steps)
    };
    // The failed pass has taken the facts of the delete.
    let after_a_failed_pass = |doc| {
        let steps = [
            &page(doc)[..],
            &[
                Step::Project,
                delete(doc),
                Step::ProjectFailing,
                Step::Create { doc, parent: None },
                Step::Project,
            ],
        ]
        .concat();
        (None, steps)
    };
    vec![
        after_a_failed_pass(Doc::Global),
        after_a_failed_pass(Doc::Layout),
        during_first_pass(Doc::Global),
        during_first_pass(Doc::Layout),
        one_peer(Doc::Global),
        one_peer(Doc::Layout),
        then_the_other(Doc::Global, Doc::Layout),
        then_the_other(Doc::Layout, Doc::Global),
    ]
}

#[test]
fn one_peer_id_gives_both_docs_the_same_node_ids() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = LoroDocumentStore::new(dir.path().to_path_buf()).with_peer_id(Some(1));
    let docs = tokio::runtime::Runtime::new()?.block_on(async {
        anyhow::Ok(Docs {
            global: store.get_doc(DocScope::Global).await?,
            layout: store.get_doc(DocScope::Layout).await?,
        })
    })?;
    docs.create(Doc::Global, None, 0)?;
    docs.create(Doc::Layout, None, 0)?;
    assert_eq!(
        live_nodes(&docs.global)?[0].0,
        live_nodes(&docs.layout)?[0].0
    );
    Ok(())
}

#[test]
fn the_sink_holds_exactly_the_rows_of_both_docs() {
    for (peer_id, steps) in examples() {
        run(peer_id, &steps).unwrap_or_else(|e| panic!("{peer_id:?} {steps:?}: {e:#}"));
    }
    let peer_id = prop_oneof![3 => Just(Some(1)), 1 => Just(None)];
    TestRunner::new(Config {
        cases: 64,
        failure_persistence: None,
        ..Config::default()
    })
    .run(&(peer_id, steps()), |(peer_id, steps)| {
        run(peer_id, &steps).map_err(|e| TestCaseError::fail(format!("{e:#}")))
    })
    .unwrap();
}
