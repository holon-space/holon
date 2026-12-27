//! On-disk persistence for per-share `LoroDoc` snapshots.
//!
//! Parallel to [`crate::loro_document_store::LoroDocumentStore`],
//! but keyed by `shared_tree_id` and holding many files under a
//! `shares/` subdirectory of the storage root.
//!
//! A shared subtree has been pruned from the global `holon_tree.loro`
//! at share time — the per-share snapshot is **the only copy** of its
//! content on this device. Two behaviours follow:
//!
//! - **Atomic save**: write to a private `<id>.loro.<pid>-<seq>.tmp`, `fsync`,
//!   rename to `<id>.loro`. A torn write leaves the previous snapshot intact,
//!   and the per-write nonce keeps concurrent publishers of the same file off
//!   each other's tmp — see [`SharedSnapshotStore::stage_tmp`].
//! - **Quarantine on corrupt**: if `LoroDoc::import` fails we move the file to
//!   `<id>.loro.corrupt-<rfc3339-ts>` and emit
//!   [`Condition::SnapshotLoadFailed`], rather than deleting. The
//!   `LoroDocumentStore` "delete on decode error" pattern would be
//!   unrecoverable data loss here.
//!
//! `sweep_stale_tmps` runs once at startup to clean leftover `.tmp`
//! files from crashed previous writes.

use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use holon_conditions::condition_bus::Condition;
use holon_conditions::condition_bus::ConditionBus;
use holon_conditions::condition_bus::ConditionKind;
use iroh::EndpointAddr;
use loro::ExportMode;
use loro::LoroDoc;
use tracing::debug;
use tracing::warn;

use crate::shared_tree::SharedTreeId;

pub struct SharedSnapshotStore {
    shares_dir: PathBuf,
    bus: Arc<ConditionBus>,
    /// One per share: the saves of a live share export and publish in one
    /// order, so the newest export is the one left on the disk.
    save_order:
        std::sync::Mutex<std::collections::HashMap<SharedTreeId, Arc<std::sync::Mutex<()>>>>,
    /// Test-only counter so `test_save_worker_burst_coalescing` can
    /// observe how many times the file was actually written.
    #[cfg(test)]
    write_counter: std::sync::atomic::AtomicUsize,
    /// Test-only stall inserted between the tmp write and the rename, so
    /// a test can hold the publish window open and observe what an
    /// in-flight save looks like from outside.
    #[cfg(test)]
    publish_stall: std::sync::Mutex<std::time::Duration>,
    /// Test-only one-shot variant of `publish_stall` for the peers
    /// sidecar: the FIRST `save_peers` takes it and stalls, every later
    /// one runs at full speed. That asymmetry is what lets a test pin
    /// the order of two concurrent peer writes.
    #[cfg(test)]
    peers_publish_stall_once: std::sync::Mutex<std::time::Duration>,
    #[cfg(any(test, feature = "test-helpers"))]
    save_hold: crate::loro_document_store::SaveHold,
}

impl SharedSnapshotStore {
    /// `base_storage_dir` is the Loro storage root (same dir that
    /// holds `holon_tree.loro`). Snapshots live under
    /// `<base_storage_dir>/shares/`.
    pub fn new(base_storage_dir: PathBuf, bus: Arc<ConditionBus>) -> Self {
        Self {
            shares_dir: base_storage_dir.join("shares"),
            bus,
            save_order: std::sync::Mutex::default(),
            #[cfg(test)]
            write_counter: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            publish_stall: std::sync::Mutex::new(std::time::Duration::ZERO),
            #[cfg(test)]
            peers_publish_stall_once: std::sync::Mutex::new(std::time::Duration::ZERO),
            #[cfg(any(test, feature = "test-helpers"))]
            save_hold: Default::default(),
        }
    }

    /// `hold` runs in the next [`Self::save_live`], between its export and its
    /// write.
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn hold_next_save(&self, hold: impl FnOnce() + Send + 'static) {
        self.save_hold.set(hold);
    }

    /// Hold every subsequent publish open for `d` between the tmp write
    /// and the rename.
    #[cfg(test)]
    pub(crate) fn set_publish_stall(&self, d: std::time::Duration) {
        *self.publish_stall.lock().unwrap() = d;
    }

    /// Hold the NEXT `save_peers` open for `d` between the tmp write and
    /// the rename; later ones are unaffected.
    #[cfg(test)]
    pub(crate) fn stall_next_peers_publish(&self, d: std::time::Duration) {
        *self.peers_publish_stall_once.lock().unwrap() = d;
    }

    pub fn shares_dir(&self) -> &Path {
        &self.shares_dir
    }

    pub fn snapshot_path(&self, shared_tree_id: &SharedTreeId) -> PathBuf {
        self.shares_dir.join(format!("{shared_tree_id}.loro"))
    }

    /// Sidecar path for persisted known-peer addresses. Sits next to
    /// the snapshot so `ls shares/` shows them paired. JSON — peer
    /// addresses are per-device local state, intentionally not
    /// replicated through the shared CRDT.
    pub fn peers_path(&self, shared_tree_id: &SharedTreeId) -> PathBuf {
        self.shares_dir.join(format!("{shared_tree_id}.peers.json"))
    }

    /// Durably write `bytes` to a private tmp sibling of `final_path`,
    /// returning that tmp path for [`Self::publish_tmp`] to rename into
    /// place.
    ///
    /// The tmp name carries a per-write nonce: several tasks publish the
    /// same sidecar concurrently (an admission callback widening the peer
    /// set while a revocation narrows it), and a tmp path derived from the
    /// share id alone makes them share one file — the faster writer renames
    /// the slower writer's tmp away, and the slower one's rename then fails
    /// with ENOENT while both have been writing over each other's bytes.
    fn stage_tmp(&self, final_path: &Path, bytes: &[u8]) -> Result<PathBuf> {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

        std::fs::create_dir_all(&self.shares_dir)
            .with_context(|| format!("create {}", self.shares_dir.display()))?;
        let name = final_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow!("{} has no UTF-8 file name", final_path.display()))?;
        let nonce = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp_path =
            final_path.with_file_name(format!("{name}.{}-{nonce}.tmp", std::process::id()));

        let mut f = std::fs::File::create(&tmp_path)
            .with_context(|| format!("create tmp {}", tmp_path.display()))?;
        f.write_all(bytes)
            .with_context(|| format!("write tmp {}", tmp_path.display()))?;
        f.sync_all()
            .with_context(|| format!("fsync tmp {}", tmp_path.display()))?;
        Ok(tmp_path)
    }

    /// Rename a staged tmp into place and fsync the directory, so the
    /// publish survives a crash. A failure here leaves the tmp behind for
    /// `sweep_stale_tmps`; the previous content stays intact.
    fn publish_tmp(&self, tmp_path: &Path, final_path: &Path) -> Result<()> {
        std::fs::rename(tmp_path, final_path)
            .with_context(|| format!("rename {} → {}", tmp_path.display(), final_path.display()))?;
        if let Ok(dir) = std::fs::File::open(&self.shares_dir) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    /// Atomic write: tmp → fsync → rename. Overwrites any existing
    /// snapshot safely.
    pub fn save(&self, shared_tree_id: &SharedTreeId, doc: &LoroDoc) -> Result<()> {
        let bytes = doc
            .export(ExportMode::Snapshot)
            .context("export shared doc snapshot")?;
        self.write_snapshot(shared_tree_id, &bytes)
    }

    /// [`Self::save`] for a share that others may write: the export runs under
    /// the doc's read lock, so it never commits a write batch in two.
    pub fn save_live(&self, shared_tree_id: &SharedTreeId, doc: &Arc<LoroDoc>) -> Result<()> {
        let order = planted_faults::fault!(
            "holon-loro::share-saves-side-by-side",
            self.save_order
                .lock()
                .expect("save order poisoned")
                .entry(shared_tree_id.clone())
                .or_default()
                .clone(),
            Arc::default()
        );
        let _in_order = order.lock().expect("save order of a share poisoned");
        let bytes = planted_faults::fault!(
            "holon-loro::share-save-without-lock",
            crate::LoroDocument::from_existing(doc.clone(), shared_tree_id.as_str())
                .export_snapshot(),
            doc.export(ExportMode::Snapshot)
                .map_err(anyhow::Error::from)
        )
        .context("export shared doc snapshot")?;
        #[cfg(any(test, feature = "test-helpers"))]
        self.save_hold.run();
        self.write_snapshot(shared_tree_id, &bytes)
    }

    fn write_snapshot(&self, shared_tree_id: &SharedTreeId, bytes: &[u8]) -> Result<()> {
        let final_path = self.snapshot_path(shared_tree_id);
        let tmp_path = self.stage_tmp(&final_path, bytes)?;

        #[cfg(test)]
        {
            let stall = *self.publish_stall.lock().unwrap();
            if !stall.is_zero() {
                std::thread::sleep(stall);
            }
        }
        self.publish_tmp(&tmp_path, &final_path)?;

        #[cfg(test)]
        self.write_counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        Ok(())
    }

    /// Atomically write the known-peer list for `shared_tree_id`. The
    /// sidecar is a JSON array of `EndpointAddr`s — iroh derives
    /// `Serialize`/`Deserialize` on both `EndpointAddr` and the
    /// underlying `TransportAddr` variants, so no manual schema needed.
    /// Overwrites any previous sidecar atomically.
    ///
    /// Every error names the share, because the caller that cares most is
    /// revocation: a sidecar it could not rewrite is a revoked peer whose
    /// dial addr comes back at the next launch.
    pub fn save_peers(&self, shared_tree_id: &SharedTreeId, peers: &[EndpointAddr]) -> Result<()> {
        let bytes = serde_json::to_vec(peers).context("serialize known peers as JSON")?;
        let final_path = self.peers_path(shared_tree_id);

        let publish = || -> Result<()> {
            let tmp_path = self.stage_tmp(&final_path, &bytes)?;
            #[cfg(test)]
            {
                let stall = std::mem::replace(
                    &mut *self.peers_publish_stall_once.lock().unwrap(),
                    std::time::Duration::ZERO,
                );
                if !stall.is_zero() {
                    std::thread::sleep(stall);
                }
            }
            self.publish_tmp(&tmp_path, &final_path)
        };
        publish().with_context(|| format!("write the peers sidecar for share {shared_tree_id}"))
    }

    /// Load the sidecar peer list. Missing file → empty vec (fresh
    /// share, pre-restart, or never persisted — all benign). Malformed
    /// JSON is an error so the caller can decide between surfacing it
    /// and starting over with an empty peer set.
    pub fn load_peers(&self, shared_tree_id: &SharedTreeId) -> Result<Vec<EndpointAddr>> {
        let path = self.peers_path(shared_tree_id);
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let bytes = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        let peers: Vec<EndpointAddr> = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse peer sidecar {}", path.display()))?;
        Ok(peers)
    }

    /// The UDP port of the device endpoint, one per device. Re-binding it
    /// across restarts keeps the addrs that peers persisted for us dialable.
    /// The leading `.` keeps it apart from every share file: no
    /// `SharedTreeId` holds a `.`.
    pub fn device_port_path(&self) -> PathBuf {
        self.shares_dir.join(".device.port")
    }

    pub fn save_device_port(&self, port: u16) -> Result<()> {
        let final_path = self.device_port_path();
        let tmp_path = self.stage_tmp(&final_path, port.to_string().as_bytes())?;
        self.publish_tmp(&tmp_path, &final_path)
    }

    /// Missing file → `None` (no endpoint was bound yet). Malformed content
    /// is an error.
    pub fn load_device_port(&self) -> Result<Option<u16>> {
        let path = self.device_port_path();
        if !path.is_file() {
            return Ok(None);
        }
        let text =
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        let port: u16 = text
            .trim()
            .parse()
            .with_context(|| format!("parse device port file {}", path.display()))?;
        Ok(Some(port))
    }

    /// Sidecar path for the per-share monotonic generation counter.
    pub fn gen_path(&self, shared_tree_id: &SharedTreeId) -> PathBuf {
        self.shares_dir.join(format!("{shared_tree_id}.gen"))
    }

    /// Load the persisted generation. Missing file → `Ok(0)` (fresh
    /// share or pre-generation vault — benign). Malformed content is an
    /// error: a persisted identity counter must never be silently reset.
    pub fn load_generation(&self, shared_tree_id: &SharedTreeId) -> Result<u64> {
        let path = self.gen_path(shared_tree_id);
        if !path.is_file() {
            return Ok(0);
        }
        let text =
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        let generation: u64 = text
            .trim()
            .parse()
            .with_context(|| format!("parse generation sidecar {}", path.display()))?;
        Ok(generation)
    }

    /// Atomically persist the generation for this share (tmp → fsync →
    /// rename), mirroring [`Self::save_device_port`].
    pub fn save_generation(&self, shared_tree_id: &SharedTreeId, generation: u64) -> Result<()> {
        let final_path = self.gen_path(shared_tree_id);
        let tmp_path = self.stage_tmp(&final_path, generation.to_string().as_bytes())?;
        self.publish_tmp(&tmp_path, &final_path)
    }

    /// Monotonic bump: load the current generation (default 0), add 1,
    /// durably persist it, and return the new value.
    pub fn next_generation(&self, shared_tree_id: &SharedTreeId) -> Result<u64> {
        let next = self.load_generation(shared_tree_id)? + 1;
        self.save_generation(shared_tree_id, next)?;
        Ok(next)
    }

    /// Load `<id>.loro`. On decode error, quarantine the file (rename
    /// to `<id>.loro.corrupt-<rfc3339-ts>`) and emit
    /// [`Condition::SnapshotLoadFailed`] on the bus. Returns `Err`
    /// — the caller skips this share.
    pub fn load(&self, shared_tree_id: &SharedTreeId) -> Result<LoroDoc> {
        let path = self.snapshot_path(shared_tree_id);
        let bytes = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        let doc = crate::loro_backend::styled_loro_doc();
        match doc.import(&bytes) {
            Ok(_) => Ok(doc),
            Err(e) => {
                let ts = chrono::DateTime::from_timestamp_millis(holon_api::clock::now_millis())
                    .expect("now within range")
                    .format("%Y%m%dT%H%M%SZ")
                    .to_string();
                let quarantine = self
                    .shares_dir
                    .join(format!("{shared_tree_id}.loro.corrupt-{ts}"));
                match std::fs::rename(&path, &quarantine) {
                    Ok(_) => warn!(
                        "[snapshot_store] corrupt snapshot {} quarantined at {}: {e}",
                        path.display(),
                        quarantine.display()
                    ),
                    Err(rename_err) => warn!(
                        "[snapshot_store] corrupt snapshot {} could not be renamed to {}: \
                         {rename_err}; decode error was: {e}",
                        path.display(),
                        quarantine.display()
                    ),
                }
                self.bus.emit(Condition {
                    subject: shared_tree_id.to_string(),
                    reason: ConditionKind::SnapshotLoadFailed(quarantine.display().to_string()),
                });
                Err(anyhow!(
                    "shared snapshot {shared_tree_id} is corrupt; quarantined at {}: {e}",
                    quarantine.display()
                ))
            }
        }
    }

    /// Does `<id>.loro` exist on disk?
    pub fn exists(&self, shared_tree_id: &SharedTreeId) -> bool {
        self.snapshot_path(shared_tree_id).is_file()
    }

    /// Remove any `*.tmp` files left by a crashed or failed previous
    /// write. Every name this directory holds is written by
    /// [`Self::stage_tmp`], which is the only producer of the suffix.
    /// Returns the count of files removed. Called once at startup.
    pub fn sweep_stale_tmps(&self) -> Result<usize> {
        if !self.shares_dir.exists() {
            return Ok(0);
        }
        let mut removed = 0;
        for entry in std::fs::read_dir(&self.shares_dir)
            .with_context(|| format!("read_dir {}", self.shares_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.ends_with(".tmp"))
                .unwrap_or(false)
            {
                match std::fs::remove_file(&path) {
                    Ok(_) => {
                        removed += 1;
                        debug!("[snapshot_store] removed stale tmp file {}", path.display());
                    }
                    Err(e) => warn!(
                        "[snapshot_store] failed to remove stale tmp {}: {e}",
                        path.display()
                    ),
                }
            }
        }
        Ok(removed)
    }

    /// Delete the snapshot file, its peers/generation sidecars,
    /// and any `<id>.loro.corrupt-*` quarantine siblings for
    /// `shared_tree_id`.
    /// Returns the number of files removed. Missing files are NOT an
    /// error — this op is expected to run on orphaned ids where some
    /// artifacts may already be absent.
    pub fn delete_snapshot(&self, shared_tree_id: &SharedTreeId) -> Result<usize> {
        let mut removed = 0;
        if !self.shares_dir.exists() {
            return Ok(0);
        }
        let prefix_corrupt = format!("{shared_tree_id}.loro.corrupt-");
        for entry in std::fs::read_dir(&self.shares_dir)
            .with_context(|| format!("read_dir {}", self.shares_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            let name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) => n.to_string(),
                None => continue,
            };
            let matches = name == format!("{shared_tree_id}.loro")
                || name == format!("{shared_tree_id}.peers.json")
                || name == format!("{shared_tree_id}.roster.json")
                || name == format!("{shared_tree_id}.gen")
                || name.starts_with(&prefix_corrupt);
            if matches {
                std::fs::remove_file(&path)
                    .with_context(|| format!("remove {}", path.display()))?;
                removed += 1;
            }
        }
        if let Ok(dir) = std::fs::File::open(&self.shares_dir) {
            let _ = dir.sync_all();
        }
        Ok(removed)
    }

    /// List `shared_tree_id`s for every `<id>.loro` currently on disk.
    /// Diagnostic only — rehydration iterates mount nodes in the
    /// global tree, not the filesystem.
    pub fn list_snapshots(&self) -> Result<Vec<String>> {
        if !self.shares_dir.exists() {
            return Ok(Vec::new());
        }
        let mut ids = Vec::new();
        for entry in std::fs::read_dir(&self.shares_dir)
            .with_context(|| format!("read_dir {}", self.shares_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if let Some(name) = path.file_name().and_then(|n| n.to_str())
                && let Some(id) = name.strip_suffix(".loro")
            {
                ids.push(id.to_string());
            }
        }
        Ok(ids)
    }

    #[cfg(test)]
    pub fn write_count(&self) -> usize {
        self.write_counter
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn sid(id: &str) -> SharedTreeId {
        SharedTreeId::try_from(id.to_owned()).unwrap()
    }

    fn store_in(dir: &Path) -> (SharedSnapshotStore, Arc<ConditionBus>) {
        let bus = Arc::new(ConditionBus::new());
        let store = SharedSnapshotStore::new(dir.to_path_buf(), bus.clone());
        (store, bus)
    }

    #[test]
    fn save_and_load_round_trip() {
        let dir = TempDir::new().unwrap();
        let (store, _bus) = store_in(dir.path());

        let doc = LoroDoc::new();
        let tree = doc.get_tree("tree");
        let node = tree.create(None::<loro::TreeID>).unwrap();
        tree.get_meta(node).unwrap().insert("k", "v").unwrap();
        doc.commit();

        store.save(&sid("abc"), &doc).unwrap();
        assert!(store.exists(&sid("abc")));
        assert!(dir.path().join("shares").join("abc.loro").exists());

        let reloaded = store.load(&sid("abc")).unwrap();
        let reloaded_tree = reloaded.get_tree("tree");
        let roots = reloaded_tree.roots();
        assert_eq!(roots.len(), 1);
    }

    #[test]
    fn save_does_not_leave_tmp_file() {
        let dir = TempDir::new().unwrap();
        let (store, _bus) = store_in(dir.path());
        let doc = LoroDoc::new();
        store.save(&sid("x"), &doc).unwrap();
        let tmps: Vec<_> = std::fs::read_dir(dir.path().join("shares"))
            .unwrap()
            .filter_map(|e| e.ok()) // ALLOW(filter_map_ok) ALLOW(ok): test fixture — readdir entry failure isn't part of
            // the property under test
            .filter(|e| {
                e.path()
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.ends_with(".tmp"))
                    .unwrap_or(false)
            })
            .collect();
        assert!(tmps.is_empty(), "unexpected .tmp files: {tmps:?}");
    }

    /// Two `save_peers` for the same share overlap in production: an
    /// inbound admission persists the widened peer set from a spawned
    /// callback while a revocation persists the narrowed one. A tmp path
    /// derived only from the share id makes them share one file, so the
    /// faster writer renames the slower writer's tmp away and the slower
    /// rename hits ENOENT — on the revocation leg that is a revocation
    /// reporting failure while the peer stays dialable.
    #[test]
    fn a_concurrent_peer_save_does_not_steal_this_writers_tmp_file() {
        let dir = TempDir::new().unwrap();
        let (store, _bus) = store_in(dir.path());
        let store = Arc::new(store);

        let addr = EndpointAddr::new(iroh::SecretKey::generate().public());
        store
            .save_peers(&sid("share"), std::slice::from_ref(&addr))
            .unwrap();

        store.stall_next_peers_publish(std::time::Duration::from_millis(500));
        let slow = {
            let store = Arc::clone(&store);
            let addr = addr.clone();
            std::thread::spawn(move || store.save_peers(&sid("share"), std::slice::from_ref(&addr)))
        };
        std::thread::sleep(std::time::Duration::from_millis(150));
        store.save_peers(&sid("share"), &[]).unwrap();

        slow.join()
            .unwrap()
            .expect("a concurrent save for the same share must not destroy this writer's tmp file");
    }

    /// The snapshot path has the same shape of race as the peers sidecar and
    /// four unsynchronised callers (the save worker, `flush_all`,
    /// `sync_with_peers`, `accept_shared_subtree`). With one tmp path per share
    /// the second writer's `O_TRUNC` lands inside the first writer's stream, so
    /// what gets fsynced and renamed is a torn file the next startup
    /// quarantines as corrupt — a share whose only copy on this device is the
    /// pruned subtree.
    #[test]
    fn concurrent_snapshot_saves_publish_a_loadable_file() {
        let dir = TempDir::new().unwrap();
        let (store, _bus) = store_in(dir.path());
        let store = Arc::new(store);

        let doc = LoroDoc::new();
        let tree = doc.get_tree("tree");
        for i in 0..2000 {
            let node = tree.create(None::<loro::TreeID>).unwrap();
            tree.get_meta(node)
                .unwrap()
                .insert("k", format!("value-{i}"))
                .unwrap();
        }
        doc.commit();

        store.set_publish_stall(std::time::Duration::from_millis(500));
        let slow = {
            let store = Arc::clone(&store);
            let doc = doc.fork();
            std::thread::spawn(move || store.save(&sid("x"), &doc))
        };
        std::thread::sleep(std::time::Duration::from_millis(150));
        store.set_publish_stall(std::time::Duration::ZERO);
        store.save(&sid("x"), &doc).unwrap();

        slow.join()
            .unwrap()
            .expect("a concurrent snapshot save must not destroy this writer's tmp file");
        store
            .load(&sid("x"))
            .expect("the published snapshot must be a whole file from one writer, not a torn mix");
    }

    #[test]
    fn load_corrupt_file_quarantines_and_emits() {
        let dir = TempDir::new().unwrap();
        let (store, bus) = store_in(dir.path());
        std::fs::create_dir_all(dir.path().join("shares")).unwrap();
        std::fs::write(
            dir.path().join("shares").join("bad.loro"),
            b"not a loro doc",
        )
        .unwrap();

        let mut rx = bus.subscribe().changes;
        let err = store.load(&sid("bad")).unwrap_err();
        assert!(format!("{err}").contains("corrupt"));
        // Original file gone.
        assert!(!dir.path().join("shares").join("bad.loro").exists());
        // A quarantine file exists.
        let quarantined: Vec<_> = std::fs::read_dir(dir.path().join("shares"))
            .unwrap()
            .filter_map(|e| e.ok()) // ALLOW(filter_map_ok) ALLOW(ok): test fixture — readdir entry failure isn't part of
            // the property under test
            .filter(|e| {
                e.path()
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with("bad.loro.corrupt-"))
                    .unwrap_or(false)
            })
            .collect();
        assert_eq!(quarantined.len(), 1, "expected exactly one quarantine file");
        // Bus got a SnapshotLoadFailed event.
        let ev = rx
            .try_recv()
            .expect("no event on bus")
            .raised()
            .expect("expected Raised");
        assert_eq!(ev.subject, "bad");
        assert!(matches!(
            ev.reason,
            ConditionKind::SnapshotLoadFailed(ref p) if p.contains("corrupt-")
        ));
    }

    #[test]
    fn sweep_stale_tmps_removes_only_tmps() {
        let dir = TempDir::new().unwrap();
        let (store, _bus) = store_in(dir.path());
        std::fs::create_dir_all(dir.path().join("shares")).unwrap();
        std::fs::write(dir.path().join("shares").join("a.loro.tmp"), b"x").unwrap();
        std::fs::write(dir.path().join("shares").join("b.loro.tmp"), b"x").unwrap();
        std::fs::write(dir.path().join("shares").join("c.loro"), b"x").unwrap();

        let n = store.sweep_stale_tmps().unwrap();
        assert_eq!(n, 2);
        assert!(dir.path().join("shares").join("c.loro").exists());
    }

    #[test]
    fn sweep_on_missing_dir_is_noop() {
        let dir = TempDir::new().unwrap();
        let (store, _bus) = store_in(dir.path());
        let n = store.sweep_stale_tmps().unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn list_snapshots_returns_ids_only() {
        let dir = TempDir::new().unwrap();
        let (store, _bus) = store_in(dir.path());
        let doc = LoroDoc::new();
        store.save(&sid("alpha"), &doc).unwrap();
        store.save(&sid("beta"), &doc).unwrap();
        let mut ids = store.list_snapshots().unwrap();
        ids.sort();
        assert_eq!(ids, vec!["alpha", "beta"]);
    }
}
