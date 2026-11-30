//! Edits of a page whose file is a registered share mount reach that file,
//! whether the mount was registered before the boot scan (a restart over a
//! store that holds the share) or after it (a live share).
//!
//! The boot scan skips a registered mount file (Model.md invariant 11), so the
//! skip must not also keep the document out of write-back. The registry
//! answers by document id only, as `is_registered_mount` does for a page share
//! on the sharing and on the receiving device alike, so one draw covers both
//! roles.
//!
//! @pbt kind harness
//! @pbt covers registered-mount-boot-writeback — boot scan over a registered
//! page-mount file, then content edits and new headlines: the file equals the
//! render of the store
//! @pbt overlaps boot_suite::share_mount_boot_writeback — kept: that test runs
//! one instance and cannot draw the receiver; this layer does not know the role

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use holon_api::block::Block;
use holon_api::entity_uri::EntityUri;
use holon_core::FileFormatAdapter;
use holon_filesystem::BlockDelta;
use holon_filesystem::FileSyncController;
use holon_filesystem::IngestOutcome;
use holon_filesystem::MountRegistry;
use holon_orgmode::file_format::OrgFormatAdapter;
use org_vault_double::DOC_ID;
use org_vault_double::Vault;
use org_vault_double::vault;
use proptest::prelude::*;

use crate::org_vault_double;

const HEADLINES: [&str; 2] = ["20260908T090001", "20260908T090002"];

/// Registers the page `DOC_ID` once `registered` is set.
#[derive(Default)]
struct PageMount {
    registered: AtomicBool,
}

#[async_trait]
impl MountRegistry for PageMount {
    async fn is_registered_mount(&self, block_id: &EntityUri) -> anyhow::Result<bool> {
        Ok(self.registered.load(Ordering::SeqCst) && *block_id == EntityUri::block(DOC_ID))
    }
}

/// The page file as the write-back renders it after a share: every headline
/// carries the share's tree id.
fn shared_page_file() -> String {
    let mut text = format!(":PROPERTIES:\n:ID: {DOC_ID}\n:END:\n#+TITLE: Notes\n");
    for (i, id) in HEADLINES.iter().enumerate() {
        text.push_str(&format!(
            "* Headline {i}\n:PROPERTIES:\n:ID: {id}\n:shared-tree-id: stid-1625\n:END:\n"
        ));
    }
    text
}

#[derive(Clone, Copy, Debug)]
enum Registered {
    /// Before the boot scan: a restart over a store that holds the share.
    BeforeBoot,
    /// After the scan: the share happens while the process runs.
    Live,
}

#[derive(Clone, Debug)]
enum Edit {
    Content { headline: usize },
    NewHeadline,
}

#[derive(Clone, Debug)]
struct Case {
    registered: Registered,
    edits: Vec<Edit>,
}

fn any_case() -> impl Strategy<Value = Case> {
    (
        prop_oneof![Just(Registered::BeforeBoot), Just(Registered::Live)],
        prop::collection::vec(
            prop_oneof![
                (0..HEADLINES.len()).prop_map(|headline| Edit::Content { headline }),
                Just(Edit::NewHeadline),
            ],
            1..4,
        ),
    )
        .prop_map(|(registered, edits)| Case { registered, edits })
}

fn static_cases() -> Vec<Case> {
    [Registered::BeforeBoot, Registered::Live]
        .into_iter()
        .flat_map(|registered| {
            [
                Case {
                    registered,
                    edits: vec![Edit::Content { headline: 0 }],
                },
                Case {
                    registered,
                    edits: vec![Edit::NewHeadline],
                },
            ]
        })
        .collect()
}

/// The boot's scan of the one vault file, as the file-sync task runs it.
async fn boot_scan(controller: &mut FileSyncController, v: &Vault) -> Result<(), String> {
    controller
        .initialize()
        .await
        .map_err(|e| format!("initialize: {e:#}"))?;
    controller.begin_initial_scan();
    let outcome = controller
        .on_file_changed(&v.path)
        .await
        .map_err(|e| format!("scan {}: {e:#}", v.path.display()))?;
    if outcome != IngestOutcome::Ingested {
        return Err(format!("scan {}: {outcome:?}", v.path.display()));
    }
    controller
        .finish_initial_scan(30_000)
        .await
        .map_err(|e| format!("finish the scan: {e:#}"))
}

fn doc_children(v: &Vault) -> Vec<Block> {
    let doc = EntityUri::block(DOC_ID);
    let ids = v
        .children
        .lock()
        .unwrap()
        .get(&doc)
        .cloned()
        .unwrap_or_default();
    let store = v.store.lock().unwrap();
    ids.iter()
        .map(|id| {
            store
                .get(id)
                .unwrap_or_else(|| panic!("child {id} of {doc} is not stored"))
                .clone()
        })
        .collect()
}

/// A Holon edit: the store takes it, then write-back gets its block change.
/// Gives the edited text.
async fn apply(
    controller: &mut FileSyncController,
    v: &Vault,
    i: usize,
    edit: &Edit,
) -> Result<String, String> {
    let doc = EntityUri::block(DOC_ID);
    let siblings = doc_children(v);
    let (block, prev) = match edit {
        Edit::Content { headline } => {
            let id = EntityUri::block(HEADLINES[*headline]);
            let at = siblings
                .iter()
                .position(|b| b.id == id)
                .ok_or_else(|| format!("headline {id} is not stored"))?;
            let mut block = siblings[at].clone();
            block.content = format!("edit {i}");
            v.store.lock().unwrap().insert(id, block.clone());
            (block, at.checked_sub(1).map(|p| siblings[p].id.clone()))
        }
        Edit::NewHeadline => {
            let mut block = Block::new_text(
                EntityUri::block(&format!("20260908T0901{i:02}")),
                doc.clone(),
                format!("new {i}"),
            );
            block.set_property("shared-tree-id", "stid-1625");
            v.put(block.clone());
            (block, siblings.last().map(|b| b.id.clone()))
        }
    };
    let text = block.content.clone();
    controller
        .seed_holder_from_authority(&doc)
        .await
        .map_err(|e| format!("seed the holder: {e:#}"))?;
    controller
        .on_block_changed(&doc, &BlockDelta::Upsert { block, prev })
        .await
        .map_err(|e| format!("edit {i} {edit:?}: {e:#}"))?;
    Ok(text)
}

/// The render can drop a block as the disk does, so the file must also hold
/// the edited text itself.
fn text_is_a_headline_on_disk(v: &Vault, text: &str) -> Result<(), String> {
    let disk = std::fs::read_to_string(&v.path).map_err(|e| format!("read: {e}"))?;
    match disk
        .lines()
        .any(|l| l.trim_start_matches('*').trim() == text)
    {
        true => Ok(()),
        false => Err(format!(
            "the edited text {text:?} is no line of the mount file:\n{disk}"
        )),
    }
}

fn file_matches_store(v: &Vault) -> Result<(), String> {
    let doc = EntityUri::block(DOC_ID);
    let page = v
        .docs
        .by_id
        .lock()
        .unwrap()
        .get(&doc)
        .cloned()
        .ok_or("the page is not registered")?;
    let rendered = OrgFormatAdapter::new()
        .render_document(&page, &doc_children(v), &v.path, &doc)
        .map_err(|e| format!("render {doc}: {e:#}"))?
        .text;
    let disk = std::fs::read_to_string(&v.path).map_err(|e| format!("read: {e}"))?;
    if disk != rendered {
        return Err(format!(
            "the mount file differs from the store's render.\n--- disk\n{disk}\n--- store\n{rendered}"
        ));
    }
    Ok(())
}

async fn run(case: &Case) -> Result<(), String> {
    let v = vault();
    std::fs::write(&v.path, shared_page_file()).map_err(|e| format!("write: {e}"))?;
    let mount = Arc::new(PageMount::default());

    // The life before the share: the file is an ordinary file.
    let mut controller = v.restart().with_mount_registry(mount.clone());
    boot_scan(&mut controller, &v).await?;
    match case.registered {
        Registered::Live => mount.registered.store(true, Ordering::SeqCst),
        Registered::BeforeBoot => {
            mount.registered.store(true, Ordering::SeqCst);
            controller = v.restart().with_mount_registry(mount.clone());
            boot_scan(&mut controller, &v).await?;
        }
    }
    for (i, edit) in case.edits.iter().enumerate() {
        let text = apply(&mut controller, &v, i, edit).await?;
        let stalls: Vec<String> = v
            .disclosures
            .calls()
            .into_iter()
            .filter(|c| c.starts_with("stalled "))
            .collect();
        if !stalls.is_empty() {
            return Err(format!(
                "after edit {i} {edit:?}: the write-back stalled: {stalls:?}"
            ));
        }
        file_matches_store(&v).map_err(|e| format!("after edit {i} {edit:?}: {e}"))?;
        text_is_a_headline_on_disk(&v, &text)
            .map_err(|e| format!("after edit {i} {edit:?}: {e}"))?;
    }
    Ok(())
}

fn check(case: &Case) -> Result<(), String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(run(case))
        .map_err(|e| format!("{case:?}: {e}"))
}

#[test]
fn a_registered_mount_file_takes_edits_after_boot() {
    let failed: Vec<String> = static_cases()
        .iter()
        .filter_map(|c| check(c).err())
        .collect();
    assert!(
        failed.is_empty(),
        "static cases failed:\n{}",
        failed.join("\n")
    );
    proptest!(ProptestConfig::with_cases(16), |(case in any_case())| {
        check(&case).map_err(TestCaseError::fail)?;
    });
}
