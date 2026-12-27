//! Finishes a join at the start of Holon, on files, before a store is open.
//!
//! The copy of the owner's store waits in its staging folder, named by the
//! marker. This device's own files are copied to the archive, and the joined
//! store is built beside them: the owner's document, with this device's own
//! text, types and typed rows as new edits. The rename to [`JOINED`] is the
//! commit point. Before it the live files are as they were; from it on, a start
//! after a stop only puts the joined files in place again.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use holon_filesystem::fs_port::sync_dir_blocking;
use holon_filesystem::fs_port::write_durable_blocking;

use crate::LoroDocument;
use crate::device_pairing_op::PairingRefused;
use crate::device_pairing_op::Reimport;
use crate::device_pairing_op::assert_one_node_per_id;
use crate::device_pairing_op::mounted_share_ids;
use crate::device_pairing_op::own_content;
use crate::device_pairing_op::plan_reimport;
use crate::loro_backend::LoroBackend;
use crate::loro_backend::NewBlockWithProperties;
use crate::loro_backend::snapshot_blocks_from_doc;
use crate::loro_entity_operations::take_over_typed;
use crate::loro_sync_controller::SIDECAR_FILENAME;
use crate::loro_sync_controller::TYPED_ROWS_OWED;
use crate::loro_sync_controller::load_sidecar_blocking;
use crate::loro_sync_controller::write_sidecar;
use crate::pairing_swap;
use crate::pairing_swap::PairingMarker;
use crate::pairing_swap::PairingRecord;
use crate::peer_versions;
use crate::peer_versions::PeerVersions;
use crate::update_log;

const JOINING: &str = "joining";
const JOINED: &str = "joined";
const REIMPORT: &str = "reimport.json";

/// Its presence in the store folder says that a join replaced the store and
/// that the file sync has not read each page file since.
pub const FILES_UNREAD: &str = "join-files-unread";

/// What a start has done so far, in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Archived,
    Built,
    Committed,
    /// This many of the joined files are in place.
    Placed(usize),
}

impl Step {
    pub const ALL: [Self; 10] = [
        Self::Archived,
        Self::Built,
        Self::Committed,
        Self::Placed(1),
        Self::Placed(2),
        Self::Placed(3),
        Self::Placed(4),
        Self::Placed(5),
        Self::Placed(6),
        Self::Placed(7),
    ];
}

/// Called after each step; an error is an error of that step.
pub type AfterStep<'a> = dyn FnMut(Step) -> anyhow::Result<()> + Send + 'a;

#[derive(Debug)]
pub enum AtStart {
    NoJoin,
    /// The store is the joined one.
    Joined {
        marker: PairingMarker,
        reimport: Reimport,
    },
    /// An earlier start joined the stores, and left blocks without a parent in
    /// the archive.
    ReimportOwed(PairingMarker),
    /// The store is as it was. What is on the disk of the join waits for the
    /// next start.
    Failed(anyhow::Error),
}

/// The files that make up one store: the document, its log, what other devices
/// hold of it, the owner it belongs to, how far the index followed it, whether
/// page files are older than it, and whether the index owes its typed rows.
fn store_files(dir: &Path) -> [PathBuf; 7] {
    let snapshot = pairing_swap::global_snapshot(dir);
    [
        update_log::log_path(&snapshot),
        peer_versions::ledger_path(dir),
        pairing_swap::record_path(dir),
        dir.join(SIDECAR_FILENAME),
        dir.join(FILES_UNREAD),
        dir.join(TYPED_ROWS_OWED),
        snapshot,
    ]
}

/// An `Err` says that the files of the store are mixed: do not open them. The
/// next start puts the joined ones in place again.
pub fn finish_ready_join(
    store_dir: &Path,
    clock: Arc<dyn holon_api::Clock>,
    after: &mut AfterStep<'_>,
) -> anyhow::Result<AtStart> {
    // The caller can be on a tokio thread, which may not block on a runtime.
    std::thread::scope(|threads| {
        let start = threads.spawn(|| {
            // ALLOW(admit-in-spawn): tokio's `build` admits nothing.
            tokio::runtime::Builder::new_current_thread()
                .build()
                .context("a runtime for the join of the stores")?
                .block_on(finish(store_dir, clock, after))
        });
        start
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

async fn finish(
    store_dir: &Path,
    clock: Arc<dyn holon_api::Clock>,
    after: &mut AfterStep<'_>,
) -> anyhow::Result<AtStart> {
    let marker = match pairing_swap::read_marker(store_dir) {
        Ok(Some(marker)) => marker,
        Ok(None) => {
            remove_leftovers(store_dir);
            return Ok(AtStart::NoJoin);
        }
        Err(why) => return Ok(AtStart::Failed(why)),
    };
    // The older program moved the copy out of its folder and could stop there.
    let copy_waits = marker.staging.join(JOINED).exists()
        || pairing_swap::global_snapshot(&marker.staging).exists();
    if !copy_waits {
        remove_leftovers(store_dir);
        return Ok(match pairing_swap::read_record(store_dir) {
            Ok(None) => AtStart::ReimportOwed(marker),
            Ok(Some(_)) => {
                remove_done_marker(store_dir);
                AtStart::NoJoin
            }
            Err(why) => AtStart::Failed(why),
        });
    }
    let reimport = match join(store_dir, &marker, clock, after).await {
        Ok(reimport) => reimport,
        Err(why) => {
            put_own_back(store_dir, &marker)
                .with_context(|| format!("undoing the join that failed: {why:#}"))?;
            return Ok(AtStart::Failed(why));
        }
    };
    // The staging folder is gone, so the join is done; the next start removes
    // what is left here.
    remove_leftovers(store_dir);
    if reimport.orphans.is_empty() {
        remove_done_marker(store_dir);
    }
    Ok(AtStart::Joined { marker, reimport })
}

fn remove_done_marker(store_dir: &Path) {
    if let Err(kept) = pairing_swap::remove_marker(store_dir) {
        tracing::warn!("the join is done and its marker stays until the next start: {kept:#}");
    }
}

fn remove_leftovers(store_dir: &Path) {
    if let Err(kept) = pairing_swap::remove_copies(store_dir) {
        tracing::warn!("a copy that no join needs is still on the disk: {kept:#}");
    }
}

async fn join(
    store_dir: &Path,
    marker: &PairingMarker,
    clock: Arc<dyn holon_api::Clock>,
    after: &mut AfterStep<'_>,
) -> anyhow::Result<Reimport> {
    let joined = marker.staging.join(JOINED);
    if !joined.exists() {
        archive_own(store_dir, &marker.archive)?;
        after(Step::Archived)?;
        let joining = marker.staging.join(JOINING);
        build(marker, &joining, clock).await?;
        after(Step::Built)?;
        std::fs::rename(&joining, &joined)
            .with_context(|| format!("naming the joined store {}", joined.display()))?;
        sync_dir_blocking(&marker.staging)?;
        after(Step::Committed)?;
    }
    let path = joined.join(REIMPORT);
    let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    let reimport = serde_json::from_slice(&bytes)
        .with_context(|| format!("{} is not a report of a re-import", path.display()))?;

    for (n, (from, to)) in store_files(&joined)
        .iter()
        .zip(store_files(store_dir))
        .enumerate()
    {
        copy_or_remove(from, &to)?;
        after(Step::Placed(n + 1))?;
    }
    // One rename, so that no start finds half of the joined files.
    let mut done = marker.staging.clone().into_os_string();
    done.push("-done");
    std::fs::rename(&marker.staging, &done)
        .with_context(|| format!("closing the copy {}", marker.staging.display()))?;
    if let Err(late) = sync_dir_blocking(store_dir) {
        tracing::warn!("the end of the join may not outlive a power loss: {late}");
    }
    Ok(reimport)
}

fn archive_own(store_dir: &Path, archive: &Path) -> anyhow::Result<()> {
    let live = pairing_swap::global_snapshot(store_dir);
    let archived = pairing_swap::global_snapshot(archive);
    // The older program moved the document here, so this is the only copy.
    if !live.exists() && archived.exists() {
        copy_or_remove(&archived, &live)?;
    }
    if archive.exists() {
        std::fs::remove_dir_all(archive)
            .with_context(|| format!("removing the older archive {}", archive.display()))?;
    }
    std::fs::create_dir_all(archive)
        .with_context(|| format!("creating the archive {}", archive.display()))?;
    for (from, to) in store_files(store_dir).iter().zip(store_files(archive)) {
        copy_or_remove(from, &to)?;
    }
    Ok(())
}

/// Makes `to` what `from` is, absent included.
fn copy_or_remove(from: &Path, to: &Path) -> anyhow::Result<()> {
    match std::fs::read(from) {
        Ok(bytes) => write_durable_blocking(to, &bytes)
            .with_context(|| format!("copying {} to {}", from.display(), to.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if to.exists() {
                std::fs::remove_file(to).with_context(|| format!("removing {}", to.display()))?;
            }
            Ok(())
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", from.display())),
    }
}

fn put_own_back(store_dir: &Path, marker: &PairingMarker) -> anyhow::Result<()> {
    let joined = marker.staging.join(JOINED);
    if !joined.exists() {
        return Ok(());
    }
    for (from, to) in store_files(&marker.archive)
        .iter()
        .zip(store_files(store_dir))
    {
        copy_or_remove(from, &to)?;
    }
    // Under its first name again, which the next start builds anew.
    let joining = marker.staging.join(JOINING);
    std::fs::rename(&joined, &joining)
        .with_context(|| format!("taking back the joined store {}", joined.display()))?;
    sync_dir_blocking(&marker.staging)?;
    Ok(())
}

/// This device's own document from before the join.
pub(crate) fn open_archive(archive: &Path) -> anyhow::Result<LoroDocument> {
    let path = pairing_swap::global_snapshot(archive);
    LoroDocument::load_from_file(&path, "holon_tree_archive".to_string())
        .with_context(|| format!("opening the pre-pair document {}", path.display()))
}

async fn build(
    marker: &PairingMarker,
    joining: &Path,
    clock: Arc<dyn holon_api::Clock>,
) -> anyhow::Result<()> {
    let own = open_archive(&marker.archive)?;
    let shares = mounted_share_ids(&own)?;
    if !shares.is_empty() {
        return Err(PairingRefused::ReceiverHoldsMounts { shares }.into());
    }

    // A peer id of its own: no other session edits under it.
    let copy = pairing_swap::global_snapshot(&marker.staging);
    let doc = Arc::new(
        LoroDocument::load_snapshot_with_peer_id(
            &copy,
            crate::loro_document_store::GLOBAL_DOC_ID.to_string(),
            Some(rand::random()),
        )
        .with_context(|| format!("opening the owner's document {}", copy.display()))?,
    );
    let adopted = doc.with_read(|d| Ok(snapshot_blocks_from_doc(d)))?;
    let plan = plan_reimport(&own_content(&own)?, &adopted);
    let reimport = Reimport {
        blocks: plan.requests.len(),
        divergent: plan.divergent,
        orphans: plan.orphans,
        typed: take_over_typed(&own, &doc)
            .context("adding this device's types and typed rows to the owner's store")?,
    };
    let blocks = plan
        .requests
        .into_iter()
        .map(|request| NewBlockWithProperties {
            parent_id: request.parent_id,
            id: request.id,
            content: request.content,
            properties: request.properties,
            edges: request.edges,
        })
        .collect();
    LoroBackend::from_document(doc.clone(), clock)
        .create_blocks_with_properties(blocks)
        .await
        .map_err(|e| anyhow::anyhow!("adding this device's text to the owner's store: {e:?}"))?;
    assert_one_node_per_id(&doc)?;

    if joining.exists() {
        std::fs::remove_dir_all(joining)
            .with_context(|| format!("removing the unfinished {}", joining.display()))?;
    }
    std::fs::create_dir(joining).with_context(|| format!("creating {}", joining.display()))?;
    let snapshot = pairing_swap::global_snapshot(joining);
    doc.save_to_file(&snapshot)
        .context("writing the joined document")?;
    update_log::reset(&update_log::log_path(&snapshot))?;
    copy_or_remove(
        &peer_versions::ledger_path(&marker.archive),
        &peer_versions::ledger_path(joining),
    )?;
    // Without a watermark the start reads each page file again, to bring back
    // what the own document had lost and the index still has.
    if let Some(synced) = load_sidecar_blocking(&marker.archive.join(SIDECAR_FILENAME))? {
        let held = own.with_read(|d| Ok(d.oplog_vv()))?;
        if synced.iter().all(|id| held.includes_id(id)) {
            write_sidecar(
                &joining.join(SIDECAR_FILENAME),
                &loro::Frontiers::default().encode(),
            )?;
        }
    }
    PeerVersions::open(joining)?.merge_from(&PeerVersions::open_existing(&marker.staging)?)?;
    if reimport.orphans.is_empty() {
        pairing_swap::write_record(
            joining,
            &PairingRecord {
                owner: marker.owner.clone(),
                paired_at: marker.started_at.clone(),
                containers: vec![crate::container_registry::ROOT_CONTAINER_ID.to_string()],
                archive: marker.archive.clone(),
            },
        )?;
    }
    write_durable_blocking(&joining.join(FILES_UNREAD), b"")
        .context("noting that the page files are older than the joined store")?;
    write_durable_blocking(
        &joining.join(TYPED_ROWS_OWED),
        &serde_json::to_vec(&reimport.typed.replaced_types)?,
    )
    .context("noting that the database owes the typed rows")?;
    write_durable_blocking(&joining.join(REIMPORT), &serde_json::to_vec(&reimport)?)
        .context("writing the report of the re-import")
}
