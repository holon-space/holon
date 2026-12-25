//! Every `DiskChanged` the controller shell reports carries the next disk
//! generation of its document: the boot read, the watcher and the output of
//! a write share one counter per document, so no report repeats an earlier
//! one and the net reads the file again after every change. A refused file is
//! read once for each render of its document, and neither ingested nor
//! written.
//!
//! @pbt kind harness
//! @pbt covers disk-generation-shell-writers — the generation each shell
//! writer of `DiskChanged` reports, against a per-document counter model
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone never reads a
//! `DiskChanged` token, it sees only the converged store

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use holon_api::EntityUri;
use holon_api::block::Block;
use holon_core::CanonicalPath;
use holon_core::block_ordering::BlockOrdering;
use holon_core::file_format::FormatRegistry;
use holon_core::traits::Result as OrderingResult;
use holon_net::exec::Content;
use holon_net::exec::Subject;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

use crate::BlockReader;
use crate::DocumentManager;
use crate::RealFileSystem;
use crate::file_sync_controller::FileSyncController;
use crate::file_sync_controller::IngestOutcome;
use crate::file_sync_controller::QuarantineCause;
use crate::writeback_net as wn;

const DOCS: [&str; 2] = ["doc:a", "doc:b"];

/// The collaborators a shell step without an ingest or a render never calls.
struct Unused;

#[async_trait]
impl BlockReader for Unused {
    async fn get_blocks(&self, _: &EntityUri) -> anyhow::Result<Vec<Block>> {
        unimplemented!("no shell step here reads the store")
    }
    async fn doc_block_topology(
        &self,
        _: &EntityUri,
    ) -> anyhow::Result<Vec<(EntityUri, EntityUri)>> {
        unimplemented!("no shell step here reads the store")
    }
    async fn get_block_authoritative(&self, _: &EntityUri) -> anyhow::Result<Option<Block>> {
        unimplemented!("no shell step here reads the store")
    }
    async fn iter_documents_with_blocks(&self) -> anyhow::Result<Vec<(EntityUri, Vec<Block>)>> {
        unimplemented!("no shell step here reads the store")
    }
}

#[async_trait]
impl DocumentManager for Unused {
    async fn find_by_parent_and_name(
        &self,
        _: &EntityUri,
        _: &str,
    ) -> anyhow::Result<Option<Block>> {
        unimplemented!("every document here has a recorded home")
    }
    async fn create(&self, _: Block) -> anyhow::Result<Block> {
        unimplemented!("every document here has a recorded home")
    }
    async fn get_by_id(&self, _: &EntityUri) -> anyhow::Result<Option<Block>> {
        unimplemented!("every document here has a recorded home")
    }
    async fn update_metadata(&self, _: &Block) -> anyhow::Result<()> {
        unimplemented!("every document here has a recorded home")
    }
}

#[async_trait]
impl BlockOrdering for Unused {
    async fn place(
        &self,
        _: &EntityUri,
        _: &EntityUri,
        _: Option<&EntityUri>,
    ) -> OrderingResult<()> {
        unimplemented!("no shell step here writes the store")
    }
    async fn prev_sibling(&self, _: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        unimplemented!("no shell step here writes the store")
    }
    async fn next_sibling(&self, _: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        unimplemented!("no shell step here writes the store")
    }
    async fn first_child(&self, _: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        unimplemented!("no shell step here writes the store")
    }
    async fn last_child(&self, _: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        unimplemented!("no shell step here writes the store")
    }
    async fn children(&self, _: &EntityUri) -> OrderingResult<Vec<EntityUri>> {
        unimplemented!("no shell step here writes the store")
    }
    async fn create_in_tree(
        &self,
        _: &EntityUri,
        _: Option<&EntityUri>,
        _: &EntityUri,
        _: holon_api::BlockContent,
        _: &HashMap<String, holon_api::Value>,
        _: &holon_api::BlockEdges,
    ) -> OrderingResult<bool> {
        unimplemented!("no shell step here writes the store")
    }
    async fn update_in_tree(&self, _: holon_api::StorageEntity) -> OrderingResult<()> {
        unimplemented!("no shell step here writes the store")
    }
    async fn delete_in_tree(&self, _: holon_api::StorageEntity) -> OrderingResult<()> {
        unimplemented!("no shell step here writes the store")
    }
}

#[derive(Debug, Clone, Copy)]
enum Step {
    /// Holon records the text it holds as the file's base; the first record
    /// of a document is its boot read.
    RecordBase(usize),
    /// The watcher sees the file change; only a document with a base is the
    /// net's.
    FileChanged(usize),
    /// A write or a remedy put new bytes in the file.
    Wrote(usize),
    /// The adapter refused the bytes of the last read.
    Refused(usize),
    /// The store rendered a document whose file is refused.
    Rendered(usize),
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        (0..DOCS.len()).prop_map(Step::RecordBase),
        (0..DOCS.len()).prop_map(Step::FileChanged),
        (0..DOCS.len()).prop_map(Step::Wrote),
        (0..DOCS.len()).prop_map(Step::Refused),
        (0..DOCS.len()).prop_map(Step::Rendered),
    ]
}

struct Vault {
    _dir: tempfile::TempDir,
    controller: FileSyncController,
    docs: Vec<(EntityUri, CanonicalPath, PathBuf)>,
}

/// A controller over `dir` whose collaborators no caller here reaches.
pub(in crate::file_sync_controller) fn controller_over(
    dir: &std::path::Path,
) -> FileSyncController {
    let unused = Arc::new(Unused);
    FileSyncController::with_formats(
        unused.clone(),
        unused.clone(),
        crate::file_sync_controller::SyncFolders::of_org_folder(dir.to_path_buf()),
        Arc::new(FormatRegistry::new(Vec::new()).expect("no adapter claims an extension twice")),
        unused,
        Arc::new(RealFileSystem),
        Arc::new(holon_api::TestClock::new(0)),
    )
}

async fn vault() -> Vault {
    let dir = tempfile::tempdir().expect("a temp vault");
    let mut controller = controller_over(dir.path());
    let mut docs = Vec::new();
    for doc in DOCS {
        let path = controller.root_dir.join(format!("{}.org", &doc[4..]));
        let text = format!("* {doc}\n");
        std::fs::write(&path, &text).expect("write the vault file");
        let canonical = CanonicalPath::new(&path);
        let uri = EntityUri::parse(doc).expect("a document URI");
        controller.last_projection.insert(canonical.clone(), text);
        controller
            .last_projection_doc
            .insert(canonical.clone(), uri.clone());
        controller.doc_home.insert(uri.clone(), canonical.clone());
        docs.push((uri, canonical, path));
    }
    Vault {
        _dir: dir,
        controller,
        docs,
    }
}

fn disk_changed_token(controller: &FileSyncController, doc: &EntityUri) -> Option<Content> {
    controller.net.read(|exec| {
        exec.tokens()
            .token(wn::DISK_CHANGED, doc.as_str())
            .map(|t| t.record().clone())
    })
}

fn generation(n: u64) -> Content {
    wn::content([(wn::GENERATION, &n.to_string())])
}

fn failed(e: impl std::fmt::Display) -> TestCaseError {
    TestCaseError::fail(format!("{e:#}"))
}

/// Drives the net as [`FileSyncController::drive_writeback_net`] does and
/// returns the input of every disk read it ran, by document.
async fn drive_reads(
    controller: &mut FileSyncController,
) -> Result<Vec<(String, Content)>, TestCaseError> {
    let mut reads = Vec::new();
    loop {
        let requests = controller.net.step().map_err(failed)?;
        if requests.is_empty() {
            break;
        }
        for request in requests {
            if &*request.transition == wn::READ_DISK {
                reads.push((request.subject.as_str().to_string(), request.input.clone()));
            }
            let result = controller.run_effect(&request).await;
            controller.net.complete(&request, result).map_err(failed)?;
        }
    }
    controller.drive_writeback_net().await.map_err(failed)?;
    Ok(reads)
}

async fn run(steps: &[Step]) -> Result<(), TestCaseError> {
    let mut v = vault().await;
    let mut model = [0u64; DOCS.len()];
    let mut based = [false; DOCS.len()];
    let mut refused = [false; DOCS.len()];
    for &step in steps {
        let mut expected_reads = Vec::new();
        match step {
            Step::RecordBase(d) => {
                let (doc, canonical, _) = &v.docs[d];
                v.controller.record_base(doc, canonical);
                if !based[d] {
                    based[d] = true;
                    model[d] += 1;
                    expected_reads.push((DOCS[d].to_string(), generation(model[d])));
                }
            }
            Step::FileChanged(d) => {
                if !based[d] {
                    continue;
                }
                let path = v.docs[d].2.clone();
                let outcome = v.controller.on_file_changed(&path).await.map_err(failed)?;
                prop_assert!(
                    matches!(outcome, IngestOutcome::Ingested),
                    "the read of unchanged bytes ingests nothing: {:?}",
                    outcome
                );
                model[d] += 1;
            }
            Step::Wrote(d) => {
                if !based[d] {
                    continue;
                }
                let doc = Subject::new(DOCS[d]);
                let reported = v.controller.disk_changed(&doc);
                model[d] += 1;
                prop_assert_eq!(
                    &reported.content,
                    &generation(model[d]),
                    "a write of {} reports its next generation",
                    DOCS[d]
                );
                v.controller
                    .net
                    .write(wn::DISK_CHANGED, DOCS[d], reported.content);
                expected_reads.push((DOCS[d].to_string(), generation(model[d])));
            }
            Step::Refused(d) => {
                if !based[d] {
                    continue;
                }
                let canonical = v.docs[d].1.clone();
                let text = v.controller.last_projection[&canonical].clone();
                v.controller
                    .quarantined
                    .insert(canonical, QuarantineCause::Refused);
                v.controller.net.write(
                    wn::BASE,
                    DOCS[d],
                    wn::content([
                        ("hash", &crate::base_sidecar::BaseSidecars::hash(&text)),
                        ("authority", wn::REFUSED_READ),
                    ]),
                );
                refused[d] = true;
            }
            Step::Rendered(d) => {
                if !refused[d] {
                    continue;
                }
                let (doc, canonical, _) = v.docs[d].clone();
                model[d] += 1;
                let rendered = format!("* render {}\n", model[d]);
                v.controller.owe_render(&doc, &canonical, rendered, false);
                expected_reads.push((DOCS[d].to_string(), generation(model[d])));
            }
        }
        let reads = drive_reads(&mut v.controller).await?;
        prop_assert_eq!(
            reads,
            expected_reads,
            "each new report is read once, on its own generation, after {:?}",
            step
        );
        for (doc, _, path) in &v.docs {
            prop_assert_eq!(
                std::fs::read_to_string(path).expect("read the vault file"),
                format!("* {doc}\n"),
                "no step writes the file"
            );
            prop_assert_eq!(
                disk_changed_token(&v.controller, doc),
                None,
                "the net read every reported change of {}",
                doc
            );
        }
    }
    Ok(())
}

#[test]
fn every_disk_change_report_carries_the_next_generation_of_its_document() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a test runtime");
    let fixed: &[&[Step]] = &[
        // Holon renders a refused file twice, and records its base between.
        &[
            Step::RecordBase(0),
            Step::Refused(0),
            Step::Rendered(0),
            Step::RecordBase(0),
            Step::Rendered(0),
        ],
        &[
            Step::RecordBase(0),
            Step::FileChanged(0),
            Step::Wrote(0),
            Step::FileChanged(1),
            Step::Wrote(1),
            Step::RecordBase(1),
            Step::RecordBase(0),
            Step::FileChanged(1),
            Step::Wrote(0),
        ],
    ];
    for steps in fixed {
        if let Err(e) = runtime.block_on(run(steps)) {
            panic!("{steps:?}: {e}");
        }
    }
    proptest::test_runner::TestRunner::new(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&prop::collection::vec(step(), 1..16), |steps| {
        runtime.block_on(run(&steps))
    })
    .unwrap_or_else(|e| panic!("{e}"));
}
