//! Boot behaviour when the re-import a pair owes can never be satisfied.
//!
//! `LoroModule` calls `complete_interrupted_pairing` on every boot that finds a
//! pairing marker, so anything it returns as an error stops the app before a
//! window exists. A re-import whose blocks have no parent in the adopted store
//! is permanently unsatisfiable — retrying it at the next boot changes nothing
//! — which makes stopping there a store the user can never open again.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use anyhow::Result;
use async_trait::async_trait;
use holon_api::BlockContent;
use holon_api::BlockEdges;
use holon_api::EntityUri;
use holon_conditions::condition_bus::Condition;
use holon_conditions::condition_bus::ConditionBus;
use holon_core::DownstreamProjection;
use holon_core::ProjectionPass;
use holon_core::block_ordering::BlockCreateRequest;
use holon_core::block_ordering::BlockOrdering;
use holon_loro::DocScope;
use holon_loro::LoroDocumentStore;
use holon_loro::device_pairing_op::DevicePairing;
use holon_loro::device_pairing_op::DevicePairingOperations;
use holon_loro::device_pairing_op::PairingCompletion;
use holon_loro::join_at_start::AtStart;
use holon_loro::loro_backend::LoroBackend;
use holon_loro::loro_backend::NewBlockWithProperties;
use holon_loro::pairing_swap::PairingMarker;
use holon_loro::peer_versions::PeerVersions;
use holon_loro::share_identity::IdentitySlot;
use holon_loro::share_identity::ShareIdentity;

/// The archived phone content: a journal day the owner does not have, under the
/// journals block the owner does not have either. `own_content` keeps a day
/// block that has children, so both blocks are owed to the re-import and both
/// are unplaceable until `block:journals` exists in the adopted store.
const PHONE_DAY: &str = "2026-09-05";
const PHONE_NOTE: &str = "phone-note";

/// Archived under `block:owner-root` — an id both stores hold, so this block
/// has a home in the adopted store from the first boot.
const PHONE_TODO: &str = "phone-todo";

/// A page this device wrote before the pair, and a note under it. The page is
/// top-level, so its stored parent is the root sentinel — the commonest thing
/// a solo device writes.
const PHONE_PAGE: &str = "phone-page";
const PHONE_PAGE_NOTE: &str = "phone-page-note";

fn new_block(parent: EntityUri, id: &str, content: &str) -> NewBlockWithProperties {
    NewBlockWithProperties {
        parent_id: parent,
        id: EntityUri::block(id),
        content: BlockContent::text(content),
        properties: HashMap::new(),
        edges: BlockEdges::default(),
    }
}

async fn write_into(store: &LoroDocumentStore, blocks: Vec<NewBlockWithProperties>) -> Result<()> {
    let backend = LoroBackend::from_document(
        store.get_doc(DocScope::Global).await?,
        std::sync::Arc::new(holon_api::SystemClock),
    );
    backend
        .create_blocks_with_properties(blocks)
        .await
        .map_err(|e| anyhow::anyhow!("seeding the global doc: {e:?}"))?;
    Ok(())
}

/// The re-import's write leg, into the same live document the pairing op reads,
/// so the plan's idempotence and the one-node-per-id postcondition are judged
/// against real tree state.
struct LiveOrdering(LoroDocumentStore);

#[async_trait]
impl BlockOrdering for LiveOrdering {
    async fn create_in_tree_batch(
        &self,
        requests: &[BlockCreateRequest],
    ) -> holon_core::Result<Vec<bool>> {
        let blocks: Vec<NewBlockWithProperties> = requests
            .iter()
            .map(|r| NewBlockWithProperties {
                parent_id: r.parent_id.clone(),
                id: r.id.clone(),
                content: r.content.clone(),
                properties: r.properties.clone(),
                edges: BlockEdges::default(),
            })
            .collect();
        let created = blocks.len();
        let doc = self
            .0
            .get_doc(DocScope::Global)
            .await
            .expect("the live global doc");
        LoroBackend::from_document(doc, std::sync::Arc::new(holon_api::SystemClock))
            .create_blocks_with_properties(blocks)
            .await
            .expect("re-importing into the live global doc");
        Ok(vec![true; created])
    }

    async fn place(
        &self,
        _: &EntityUri,
        _: &EntityUri,
        _: Option<&EntityUri>,
    ) -> holon_core::Result<()> {
        unreachable!("the re-import places through create_in_tree_batch only")
    }
    async fn prev_sibling(&self, _: &EntityUri) -> holon_core::Result<Option<EntityUri>> {
        unreachable!("the re-import reads no siblings")
    }
    async fn next_sibling(&self, _: &EntityUri) -> holon_core::Result<Option<EntityUri>> {
        unreachable!("the re-import reads no siblings")
    }
    async fn first_child(&self, _: &EntityUri) -> holon_core::Result<Option<EntityUri>> {
        unreachable!("the re-import reads no children")
    }
    async fn last_child(&self, _: &EntityUri) -> holon_core::Result<Option<EntityUri>> {
        unreachable!("the re-import reads no children")
    }
    async fn children(&self, _: &EntityUri) -> holon_core::Result<Vec<EntityUri>> {
        unreachable!("the re-import reads no children")
    }
    async fn update_in_tree(&self, _: holon_api::StorageEntity) -> holon_core::Result<()> {
        unreachable!("the re-import only creates")
    }
    async fn delete_in_tree(&self, _: holon_api::StorageEntity) -> holon_core::Result<()> {
        unreachable!("the re-import only creates")
    }
}

/// Counts its passes, so a test can say the projection was driven rather than
/// only that nothing failed.
struct CountingProjection(Mutex<usize>);

#[async_trait]
impl DownstreamProjection for CountingProjection {
    async fn flush(&self) -> holon_core::Result<ProjectionPass> {
        *self.0.lock().unwrap() += 1;
        Ok(ProjectionPass::Converged)
    }

    async fn flush_against_sink(&self) -> holon_core::Result<ProjectionPass> {
        self.flush().await
    }

    fn disclose_degraded(&self, why: String) {
        panic!("a converged projection has nothing to disclose: {why}");
    }

    async fn consolidator_behind_sink(&self) -> holon_core::Result<bool> {
        Ok(false)
    }
}

struct Fixture {
    pairing: DevicePairing,
    bus: Arc<ConditionBus>,
    store: LoroDocumentStore,
    marker: PairingMarker,
    _dir: tempfile::TempDir,
}

fn device_over(store: &LoroDocumentStore) -> (DevicePairing, Arc<ConditionBus>) {
    let bus = Arc::new(ConditionBus::new());
    let pairing = DevicePairing::new(
        store.clone(),
        IdentitySlot::with_identity(ShareIdentity::new(iroh::SecretKey::generate(), bus.clone())),
        Arc::new(LiveOrdering(store.clone())),
        Arc::new(CountingProjection(Mutex::new(0))),
        // No vault, so no read-only-format document to inherit a home from.
        // The seam itself is pinned by
        // `holon-integration-tests/tests/pairing_reimport_read_only_home.rs`,
        // which boots a real vault holding one.
        None,
        bus.clone(),
    );
    (pairing, bus)
}

/// A device whose start joined the stores and left blocks without a home: the
/// marker is on disk, the archive holds the phone's journals subtree, and the
/// adopted store has no `block:journals` to hang it under.
async fn interrupted_pair_with_no_home_for_the_archive() -> Result<Fixture> {
    interrupted_pair(vec![]).await
}

/// The same device, with `also_archived` added to the archive on top of the
/// unplaceable journals subtree.
async fn interrupted_pair(also_archived: Vec<NewBlockWithProperties>) -> Result<Fixture> {
    let dir = tempfile::tempdir()?;
    let store_dir = dir.path().to_path_buf();

    let store = LoroDocumentStore::new(store_dir.clone());
    write_into(
        &store,
        vec![new_block(
            EntityUri::no_parent(),
            "owner-root",
            "Owner root",
        )],
    )
    .await?;
    store.save_all().await?;
    let staging = store_dir.join("staging-20260905T101500Z");

    let archive = store_dir.join("archive").join("20260905T101500Z");
    std::fs::create_dir_all(&archive)?;
    let archived = LoroDocumentStore::new(archive.clone());
    let mut archived_blocks = vec![
        new_block(EntityUri::no_parent(), "journals", "Journals"),
        new_block(EntityUri::block("journals"), PHONE_DAY, "Saturday"),
        new_block(EntityUri::block(PHONE_DAY), PHONE_NOTE, "bought milk"),
    ];
    archived_blocks.extend(also_archived);
    write_into(&archived, archived_blocks).await?;
    archived.save_all().await?;

    let marker = PairingMarker {
        archive: archive.clone(),
        staging,
        owner: "owner-endpoint".to_string(),
        started_at: "2026-09-05T10:15:00Z".to_string(),
    };
    holon_loro::pairing_swap::write_marker(&store_dir, &marker)?;

    let (pairing, bus) = device_over(&store);

    Ok(Fixture {
        pairing,
        bus,
        store,
        marker,
        _dir: dir,
    })
}

fn conditions(bus: &ConditionBus) -> Vec<Condition> {
    bus.subscribe().current
}

async fn live_ids(store: &LoroDocumentStore) -> Result<Vec<String>> {
    Ok(store
        .get_doc(DocScope::Global)
        .await?
        .with_read(|d| Ok(holon_loro::build_tid_index(d)))?
        .into_values()
        .collect())
}

/// D94.a: a block whose parent the adopted store holds is re-imported at the
/// boot that defers the rest. Withholding it would keep content out of a store
/// that can hold it, and would leave the banner counting fewer blocks than are
/// actually missing.
#[tokio::test]
async fn a_mixed_archive_reimports_what_has_a_home_and_defers_only_the_orphans() -> Result<()> {
    let f = interrupted_pair(vec![
        new_block(EntityUri::no_parent(), "owner-root", "Owner root"),
        new_block(EntityUri::block("owner-root"), PHONE_TODO, "call mum"),
    ])
    .await?;

    let PairingCompletion::Deferred { orphans, .. } = f
        .pairing
        .complete_interrupted_pairing(&f.marker)
        .await
        .expect("an unplaceable subtree must not stop the app")
    else {
        panic!("the journals subtree still has no parent, so this is not a completion");
    };

    let ids = live_ids(&f.store).await?;
    assert!(
        ids.iter().any(|id| id == &format!("block:{PHONE_TODO}")),
        "block:{PHONE_TODO} hangs under block:owner-root, which the adopted store holds, so the \
         deferred boot must have re-imported it; the store holds: {ids:?}"
    );

    let absent: Vec<&str> = [PHONE_DAY, PHONE_NOTE, PHONE_TODO]
        .into_iter()
        .filter(|owed| !ids.iter().any(|id| id == &format!("block:{owed}")))
        .collect();
    assert_eq!(
        orphans.len(),
        absent.len(),
        "the deferred set must be exactly what is not in the store; deferred {orphans:?}, absent \
         {absent:?}"
    );

    let raised = conditions(&f.bus);
    assert!(
        raised.iter().any(|c| matches!(
            &c.reason,
            holon_conditions::condition_bus::ConditionKind::PairingReimportDeferred {
                orphans: count,
                archive,
            } if *count == absent.len()
                && archive == &f.marker.archive.display().to_string()
        )),
        "the banner counts the blocks the user is missing ({}) and names the archive; the bus \
         holds: {raised:?}",
        absent.len()
    );

    assert!(
        holon_loro::pairing_swap::read_marker(f.store.storage_dir())?.is_some(),
        "blocks are still owed, so the marker stays"
    );
    Ok(())
}

/// A top-level page's parent is the root sentinel, which every store has. The
/// page and its subtree are therefore re-imported at the deferred boot, and
/// only the blocks whose parent id exists nowhere stay owed.
#[tokio::test]
async fn a_pre_pair_top_level_page_is_reimported_and_only_the_parentless_defer() -> Result<()> {
    let f = interrupted_pair(vec![
        new_block(EntityUri::no_parent(), PHONE_PAGE, "Phone page"),
        new_block(EntityUri::block(PHONE_PAGE), PHONE_PAGE_NOTE, "bought milk"),
    ])
    .await?;

    let PairingCompletion::Deferred { orphans, .. } = f
        .pairing
        .complete_interrupted_pairing(&f.marker)
        .await
        .expect("an unplaceable subtree must not stop the app")
    else {
        panic!("the journals subtree still has no parent, so this is not a completion");
    };

    let ids = live_ids(&f.store).await?;
    for arrived in [PHONE_PAGE, PHONE_PAGE_NOTE] {
        assert!(
            ids.iter().any(|id| id == &format!("block:{arrived}")),
            "block:{arrived} hangs under the root sentinel, which the adopted store has, so the \
             deferred boot must have re-imported it; the store holds: {ids:?}"
        );
    }

    assert_eq!(
        orphans.len(),
        2,
        "only block:{PHONE_DAY} and block:{PHONE_NOTE} have a parent id no store holds; deferred: \
         {orphans:?}"
    );
    for owed in [PHONE_DAY, PHONE_NOTE] {
        assert!(
            orphans.iter().any(|o| o.contains(owed)),
            "the deferred set names block:{owed}: {orphans:?}"
        );
    }

    let raised = conditions(&f.bus);
    assert!(
        raised.iter().any(|c| matches!(
            &c.reason,
            holon_conditions::condition_bus::ConditionKind::PairingReimportDeferred {
                orphans: count,
                ..
            } if *count == 2
        )),
        "the banner counts only the 2 genuinely parentless blocks; the bus holds: {raised:?}"
    );
    Ok(())
}

/// D94.a: a re-import that can never be satisfied must not be the reason the
/// app has no window. The owed work is disclosed and kept, not abandoned and
/// not fatal.
#[tokio::test]
async fn a_reimport_with_no_home_boots_degraded_and_keeps_what_it_owes() -> Result<()> {
    let f = interrupted_pair_with_no_home_for_the_archive().await?;
    let store_dir = f.store.storage_dir().to_path_buf();

    let outcome = f.pairing.complete_interrupted_pairing(&f.marker).await;
    assert!(
        outcome.is_ok(),
        "a re-import with nowhere to put its blocks must let the app boot; it stopped it: {:?}",
        outcome.as_ref().err()
    );
    let PairingCompletion::Deferred { orphans, .. } = outcome.expect("a boot-safe outcome") else {
        panic!("a re-import with no parent for its blocks cannot report completion");
    };
    assert_eq!(
        orphans.len(),
        2,
        "both archived blocks are owed, and the outcome names them: {orphans:?}"
    );

    let raised = conditions(&f.bus);
    let archive = f.marker.archive.display().to_string();
    assert!(
        raised.iter().any(|c| {
            let detail = format!("{:?}", c.reason);
            detail.contains(&archive) && detail.contains('2')
        }),
        "the banner must name the archive {archive} and the 2 blocks not re-imported; the bus \
         holds: {raised:?}"
    );

    assert!(
        holon_loro::pairing_swap::read_marker(&store_dir)?.is_some(),
        "the marker is the next boot's retry; a degraded boot must keep it"
    );
    Ok(())
}

/// The all-clear the degraded condition names: once the adopted store gains the
/// parent, the SAME call finishes the pair.
#[tokio::test]
async fn the_reimport_completes_once_its_parent_appears_and_lifts_the_banner() -> Result<()> {
    let f = interrupted_pair_with_no_home_for_the_archive().await?;
    let store_dir = f.store.storage_dir().to_path_buf();
    let _ = f.pairing.complete_interrupted_pairing(&f.marker).await;

    write_into(
        &f.store,
        vec![new_block(EntityUri::no_parent(), "journals", "Journals")],
    )
    .await?;

    f.pairing
        .complete_interrupted_pairing(&f.marker)
        .await
        .expect("the re-import completes once its parent is in the store");

    assert!(
        holon_loro::pairing_swap::read_marker(&store_dir)?.is_none(),
        "a completed re-import owes nothing, so the marker is gone"
    );
    assert!(
        holon_loro::pairing_swap::read_record(&store_dir)?.is_some(),
        "a completed pair records the owner it belongs to"
    );

    let ids: Vec<String> = f
        .store
        .get_doc(DocScope::Global)
        .await?
        .with_read(|d| Ok(holon_loro::build_tid_index(d)))?
        .into_values()
        .collect();
    for owed in [PHONE_DAY, PHONE_NOTE] {
        assert!(
            ids.iter().any(|id| id == &format!("block:{owed}")),
            "block:{owed} was owed by the re-import and is not in the store: {ids:?}"
        );
    }

    let still_raised = conditions(&f.bus);
    assert!(
        !still_raised.iter().any(|c| {
            format!("{:?}", c.reason).contains(&f.marker.archive.display().to_string())
                && !matches!(
                    c.reason,
                    holon_conditions::condition_bus::ConditionKind::PairingReimportedLocalContent { .. }
                )
        }),
        "the deferred-re-import banner must be lifted once the re-import ran: {still_raised:?}"
    );
    Ok(())
}

/// Blocks stay owed for as long as the owner's store lacks their parent, and
/// the person edits it all that time.
// One order of steps, no input to draw.
#[tokio::test]
async fn an_edit_after_a_deferred_boot_outlives_the_next_boot() -> Result<()> {
    let f = interrupted_pair_with_no_home_for_the_archive().await?;
    let store_dir = f.store.storage_dir().to_path_buf();
    let done = f.pairing.complete_interrupted_pairing(&f.marker).await?;
    assert!(matches!(done, PairingCompletion::Deferred { .. }));
    write_into(
        &f.store,
        vec![new_block(EntityUri::no_parent(), "typed", "typed")],
    )
    .await?;
    f.store.save_all().await?;

    let clock = Arc::new(holon_api::SystemClock);
    let start = holon_loro::join_at_start::finish_ready_join(&store_dir, clock, &mut |_| Ok(()))?;
    assert!(matches!(start, AtStart::ReimportOwed(_)), "{start:?}");
    let next = LoroDocumentStore::new(store_dir);
    let blocks = next
        .get_doc(DocScope::Global)
        .await?
        .with_read(|d| Ok(holon_loro::loro_backend::snapshot_blocks_from_doc(d)))?;
    for id in ["block:owner-root", "block:typed"] {
        assert!(blocks.contains_key(id), "{id} is lost: {blocks:?}");
    }
    Ok(())
}

/// A copy that waits for the next start owes no re-import yet, and its archive
/// does not exist.
// One state, no input to draw.
#[tokio::test]
async fn the_retry_action_refuses_while_a_copy_waits() -> Result<()> {
    let f = interrupted_pair_with_no_home_for_the_archive().await?;
    std::fs::create_dir(&f.marker.staging)?;
    let refused = f
        .pairing
        .pair_retry_reimport()
        .await
        .expect_err("the staged document is still there");
    assert!(
        format!("{refused:#}").contains("start it again"),
        "the refusal says what to do: {refused:#}"
    );
    assert!(f.marker.staging.exists(), "the next boot needs the copy");
    Ok(())
}

/// The banner's action: the same work the next boot would do, on demand, and
/// refusing by name while it still cannot be done.
#[tokio::test]
async fn the_retry_action_refuses_by_name_until_the_parent_is_back() -> Result<()> {
    let f = interrupted_pair_with_no_home_for_the_archive().await?;
    let _ = f.pairing.complete_interrupted_pairing(&f.marker).await;

    let refused = f
        .pairing
        .pair_retry_reimport()
        .await
        .expect_err("a retry that still has nowhere to put the blocks is not a success");
    let message = format!("{refused:#}");
    for named in [PHONE_DAY, PHONE_NOTE] {
        assert!(
            message.contains(named),
            "the refusal must name block:{named}; got: {message}"
        );
    }

    write_into(
        &f.store,
        vec![new_block(EntityUri::no_parent(), "journals", "Journals")],
    )
    .await?;
    f.pairing
        .pair_retry_reimport()
        .await
        .expect("the retry completes once the parent is in the store");

    assert!(
        holon_loro::pairing_swap::read_marker(f.store.storage_dir())?.is_none(),
        "a completed retry clears the marker"
    );
    let again = f
        .pairing
        .pair_retry_reimport()
        .await
        .expect_err("nothing is owed once the marker is gone");
    assert!(
        format!("{again:#}").contains("owes no pairing re-import"),
        "pressing retry twice must say there is nothing owed; got: {again:#}"
    );
    Ok(())
}

/// Where a program that joined in the running session could stop, by what it
/// left on the disk.
#[derive(Debug, Clone, Copy)]
enum OldStop {
    /// The own document is in the archive, and no document is in its place.
    Archived,
    /// The owner's document is in place; the folder of the copy is still there.
    Promoted,
    /// The own document is in place with each block deleted.
    Wiped,
}

/// Leaves `dir` as `stop` did and gives the archive.
async fn old_half_join(dir: &std::path::Path, stop: OldStop) -> std::path::PathBuf {
    use holon_loro::pairing_swap::global_snapshot;
    let own = LoroDocumentStore::new(dir.to_path_buf());
    let note = new_block(EntityUri::no_parent(), PHONE_NOTE, "bought milk");
    write_into(&own, vec![note]).await.expect("the own block");
    own.checkpoint().await.expect("the own store");
    let archive = dir.join("archive").join("20260905T101500Z");
    std::fs::create_dir_all(&archive).expect("the archive");
    std::fs::rename(global_snapshot(dir), global_snapshot(&archive)).expect("the archiving");

    let staging = dir.join("staging-20260905T101500Z");
    let owner = LoroDocumentStore::new(staging.clone());
    let root = new_block(EntityUri::no_parent(), "owner-root", "Owner root");
    write_into(&owner, vec![root])
        .await
        .expect("the owner's block");
    owner.checkpoint().await.expect("the copy");
    let marker = PairingMarker {
        archive: archive.clone(),
        staging: staging.clone(),
        owner: "owner-endpoint".to_string(),
        started_at: "2026-09-05T10:15:00Z".to_string(),
    };
    holon_loro::pairing_swap::write_marker(dir, &marker).expect("the marker");

    match stop {
        OldStop::Archived => {}
        OldStop::Promoted => {
            std::fs::rename(global_snapshot(&staging), global_snapshot(dir)).expect("the move");
        }
        OldStop::Wiped => {
            std::fs::remove_dir_all(&staging).expect("the end of the copy");
            let doc = own.get_doc(DocScope::Global).await.expect("the document");
            doc.with_write(holon_loro::WriteOrigin::DevicePairing, |txn| {
                let tree = txn.get_tree(holon_loro::loro_backend::TREE_NAME);
                for root in tree.roots() {
                    tree.delete(root)?;
                }
                Ok(())
            })
            .expect("the wipe");
            let updates = doc.with_read(|d| Ok(d.export(loro::ExportMode::Snapshot)?));
            std::fs::write(global_snapshot(dir), updates.expect("the wiped document"))
                .expect("the save of the wiped document");
        }
    }
    archive
}

/// Every state that such a stop leaves, so nothing is drawn. The second start
/// meets the store that the first one opened.
#[tokio::test]
async fn a_join_that_an_older_program_left_half_done_keeps_its_archive_and_names_it() {
    use holon_loro::pairing_swap::global_snapshot;
    for stop in [OldStop::Archived, OldStop::Promoted, OldStop::Wiped] {
        let dir = tempfile::tempdir().expect("the device's folder");
        let archive = old_half_join(dir.path(), stop).await;
        let kept = std::fs::read(global_snapshot(&archive)).expect("the archived document");
        let device = PeerVersions::open(dir.path()).expect("the ledger").device();
        for start in 1..=2 {
            let end = holon_loro::join_at_start::finish_ready_join(
                dir.path(),
                Arc::new(holon_api::SystemClock),
                &mut |_| Ok(()),
            )
            .unwrap_or_else(|e| panic!("{stop:?}, start {start}: {e:#}"));
            let store = LoroDocumentStore::new(dir.path().to_path_buf());
            store.get_doc(DocScope::Global).await.expect("the store");
            let (pairing, bus) = device_over(&store);
            pairing.after_start(end).await;
            store.save_all().await.expect("the save");

            let now = std::fs::read(global_snapshot(&archive)).ok(); // ALLOW(ok): the red case
            assert_eq!(
                now.as_ref(),
                Some(&kept),
                "{stop:?}, start {start}: the archive is not what the old program left"
            );
            let ledger = store.peer_versions().expect("the ledger");
            assert_eq!(
                ledger.device(),
                device,
                "{stop:?}, start {start}: the owner knows this device under another number"
            );
            let told = format!("{:?}", bus.current());
            let back = live_ids(&store).await.expect("the blocks");
            assert!(
                back.contains(&EntityUri::block(PHONE_NOTE).to_string()),
                "{stop:?}, start {start}: this device's own text is not in the store: {back:?}"
            );
            assert!(
                start == 2 || told.contains(&archive.display().to_string()),
                "{stop:?}: no notice names the archive: {told}"
            );
        }
    }
}

/// The start puts the own document back, or the save of an empty store makes
/// the next start replace the only copy.
#[tokio::test]
async fn an_older_half_join_whose_copy_cannot_be_read_keeps_this_devices_text() {
    let dir = tempfile::tempdir().expect("the device's folder");
    old_half_join(dir.path(), OldStop::Archived).await;
    let marker = holon_loro::pairing_swap::read_marker(dir.path())
        .expect("the marker")
        .expect("a join is open");
    let copy = holon_loro::pairing_swap::global_snapshot(&marker.staging);
    std::fs::write(copy, b"not a document").expect("the broken copy");
    for start in 1..=3 {
        let end = holon_loro::join_at_start::finish_ready_join(
            dir.path(),
            Arc::new(holon_api::SystemClock),
            &mut |_| Ok(()),
        )
        .unwrap_or_else(|e| panic!("start {start}: {e:#}"));
        assert!(
            matches!(end, holon_loro::join_at_start::AtStart::Failed(_)),
            "start {start}: {end:?}"
        );
        let store = LoroDocumentStore::new(dir.path().to_path_buf());
        store.get_doc(DocScope::Global).await.expect("the store");
        store.save_all().await.expect("the save");
        let back = live_ids(&store).await.expect("the blocks");
        assert!(
            back.contains(&EntityUri::block(PHONE_NOTE).to_string()),
            "start {start}: this device's own text is not in the store: {back:?}"
        );
    }
}
