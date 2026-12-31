//! Optional Loro validation layer for PBT.
//!
//! @pbt kind sut-arm
//! @pbt covers loro-slice (full/peer-mesh) — owns the multi-peer Loro sync
//!   surface (AddPeer/PeerEdit/Sync/Merge) and reads the live LoroTree back.
//!
//! When Loro is enabled, reads all blocks from the LoroTree and compares them
//! against the reference model. With stable IDs, blocks already have UUID-based
//! IDs in their CRDT metadata, so no ID normalization is needed.

use std::collections::HashSet;
use std::fmt::Write;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use holon::api::CoreOperations;
use holon_api::EntityUri;
use holon_api::block::Block;
use holon_loro::DocScope;
use holon_loro::LoroBackend;
use holon_loro::LoroDocumentStore;
use holon_loro::LoroSyncControllerHandle;
use holon_pbt_core::block_compare::normalize_block;
use holon_pbt_core::capabilities::PeerEditOp;
use holon_pbt_core::capabilities::SutLoro;
use holon_pbt_core::capabilities::TextOp;
use holon_pbt_core::composition::CapMap;
use holon_pbt_core::composition::CapProvider;
use holon_pbt_core::retry::retry_until_ok;
use holon_pbt_core::types::DocUriMap;
use tokio::sync::RwLock;

use crate::quiescence::wait_for_loro_quiescence_on;

thread_local! {
    /// The merges [`waking_after_silent_merges`] woke the projection for;
    /// `None` outside of it.
    static SILENT_MERGES: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Run `case`, and wake the projection after each merge that brings changes
/// but sends no event; the answer is how many such merges there were.
///
/// holon-work #2781: nobody else wakes the projection then, so the sync never
/// comes to rest. A merge that did send an event gets no wake here.
pub fn waking_after_silent_merges(case: impl FnOnce()) -> usize {
    SILENT_MERGES.set(Some(0));
    case();
    SILENT_MERGES.take().expect("set at the start of the case")
}

/// Encapsulates Loro-specific PBT validation **and** ownership of the
/// multi-peer sync surface. With stable IDs, blocks from the LoroTree already
/// carry UUID-based IDs in their metadata — no external_id mapping is needed.
///
/// Self-sufficient: holds the primary `doc_store`, the `LoroSyncController`
/// handle (for reactive quiescence after a peer import), and a shared
/// `doc_uri_map` (for resolving reference stable-ids to real Loro UUIDs).
/// `E2ESut` keeps a one-line-per-method forwarding `impl SutLoro` that simply
/// delegates here.
// BLOCKED on Phase 1a: binds concrete ReferenceState/SutHandle — cannot
// co-locate to holon-loro-testing until those are lifted to a shared crate.
pub struct LoroSut {
    doc_store: Arc<RwLock<LoroDocumentStore>>,
    /// Loro-only peer instances for multi-instance sync testing.
    peers: std::cell::RefCell<Vec<holon_loro::multi_peer::PeerState<()>>>,
    /// `LoroSyncController` handle for waiting on quiescence; `None` only if
    /// Loro was enabled without a controller (not expected in the wide PBT).
    sync_handle: Option<Arc<LoroSyncControllerHandle>>,
    /// Reference-model stable-id → resolved-UUID map, shared live with
    /// `E2ESut` so resolution sees ids minted after `LoroSut` construction.
    doc_uri_map: DocUriMap,
    /// The Loro peer ids forked peers take, in fork order; the harness hands
    /// over the ref's drawn ids so each SUT peer and its shadow share one.
    peer_ids: std::cell::RefCell<Vec<u64>>,
}

impl LoroSut {
    pub fn new(
        doc_store: Arc<RwLock<LoroDocumentStore>>,
        sync_handle: Option<Arc<LoroSyncControllerHandle>>,
        doc_uri_map: DocUriMap,
    ) -> Self {
        Self {
            doc_store,
            peers: std::cell::RefCell::new(Vec::new()),
            sync_handle,
            doc_uri_map,
            peer_ids: std::cell::RefCell::new(crate::ref_ext::DEFAULT_PEER_IDS.to_vec()),
        }
    }

    pub fn set_peer_ids(&self, ids: Vec<u64>) {
        assert!(
            self.peers.borrow().is_empty(),
            "peer ids change only before the first fork"
        );
        *self.peer_ids.borrow_mut() = ids;
    }

    /// The global doc's own peer id, and the peers with at least one op in
    /// its history.
    pub async fn primary_authors(&self) -> (u64, std::collections::BTreeSet<u64>) {
        let store = self.doc_store.read().await;
        let global_doc = store
            .get_doc(DocScope::Global)
            .await
            .expect("Failed to get global doc for its peer set");
        global_doc
            .with_read(|doc| {
                Ok((
                    doc.peer_id(),
                    crate::shadow_mesh::authoring_peers(&doc.oplog_vv()),
                ))
            })
            .expect("Failed to read the global doc's version")
    }

    /// The primary doc's Lamport height and the stable ids of its alive
    /// blocks. Blocks of the separate layout doc are not in it: their writes
    /// never advance this height.
    pub async fn primary_clock(&self) -> (u32, std::collections::BTreeSet<String>) {
        let store = self.doc_store.read().await;
        let global_doc = store
            .get_doc(DocScope::Global)
            .await
            .expect("Failed to get global doc for its clock");
        global_doc
            .with_read(|doc| {
                Ok((
                    holon_loro::multi_peer::lamport_height(doc),
                    alive_stable_ids(doc),
                ))
            })
            .expect("Failed to read the global doc's clock")
    }

    /// The SUT's stable id for a reference-model block; `None` for a split
    /// tail the reconcile has not paired yet, because the SUT has not minted
    /// it.
    pub fn sut_stable_id(&self, stable_id: &str) -> Option<String> {
        let paired = self
            .doc_uri_map
            .lock()
            .unwrap()
            .contains_key(&EntityUri::block(stable_id));
        let unminted = !paired
            && holon_pbt_core::observables::is_synthetic_ref_id(&EntityUri::block(stable_id));
        (!unminted).then(|| self.resolve_stable_id(stable_id))
    }

    /// Resolve a reference-model stable_id to the actual stable_id used in the
    /// Loro tree. The reference model stores a peer block's BARE local id
    /// (`b.id.id()` — "ref-doc-2", or a split tail's ":split-0"); the Loro tree
    /// uses the id the SUT minted. Consults the shared `doc_uri_map`.
    fn resolve_stable_id(&self, stable_id: &str) -> String {
        if let Some(resolved) = self
            .doc_uri_map
            .lock()
            .unwrap()
            .get(&EntityUri::file(stable_id))
        {
            return resolved.id().to_string();
        }
        holon_pbt_core::types::resolve_sut_id(&self.doc_uri_map, &EntityUri::block(stable_id))
            .id()
            .to_string()
    }

    /// Wait for the controller to import + reconcile peer changes into SQL.
    /// Fails loud if the sync never quiesces (F7): a hung peer-sync must not be
    /// mistaken for a settled read.
    async fn wait_for_quiescence(&self, timeout: Duration) {
        let Some(handle) = self.sync_handle.as_ref() else {
            return;
        };
        wait_for_loro_quiescence_on(handle, timeout)
            .await
            .expect("LoroSut::wait_for_quiescence: peer sync did not quiesce before the deadline");
    }

    /// Import `peer`'s changes the primary lacks the way peer sync does:
    /// through the primary's guarded import, under the sync origin.
    fn import_peer_delta(&self, primary: &holon_loro::LoroDocument, peer: &loro::LoroDoc) {
        let events = Arc::new(AtomicUsize::new(0));
        let (primary_vv, _counting) = primary
            .with_read(|doc| {
                let events = Arc::clone(&events);
                let counting = doc.subscribe_root(Arc::new(move |_| {
                    events.fetch_add(1, Ordering::SeqCst);
                }));
                Ok((doc.oplog_vv(), counting))
            })
            .expect("Failed to read the primary's version");
        let delta = peer
            .export(loro::ExportMode::updates(&primary_vv))
            .expect("Failed to export peer delta");
        if delta.is_empty() {
            return;
        }
        primary
            .apply_update_with_origin(holon_loro::WriteOrigin::SyncImport, &delta)
            .expect("Failed to import peer delta");
        let merged_vv = primary
            .with_read(|doc| Ok(doc.oplog_vv()))
            .expect("Failed to read the primary's merged version");
        if let Some(silent) = SILENT_MERGES.get()
            && merged_vv != primary_vv
            && events.load(Ordering::SeqCst) == 0
        {
            eprintln!("[#2781] a merge brought changes and sent no event: waking the projection");
            SILENT_MERGES.set(Some(silent + 1));
            self.sync_handle
                .as_ref()
                .expect("a woken projection has a sync controller")
                .wake();
        }
    }

    /// Read all blocks from the LoroTree.
    /// Blocks already have stable UUID-based IDs from their CRDT metadata.
    pub async fn read_blocks(&self) -> anyhow::Result<Vec<Block>> {
        let store = self.doc_store.read().await;
        let collab_doc = store
            .get_doc(DocScope::Global)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to get global doc: {}", e))?;

        let backend =
            LoroBackend::from_document(collab_doc, std::sync::Arc::new(holon_api::SystemClock));
        backend
            .get_all_blocks(holon::api::types::Traversal::ALL)
            .await
            .map_err(|e| anyhow::anyhow!("get_all_blocks failed: {}", e))
    }

    /// Snapshot blocks paired with their internal Loro fractional index — the
    /// ordering encoding the adapter keeps inside the tree (ADR 0005). Domain
    /// `Block` no longer carries it, so ordering invariants read it here.
    pub async fn read_block_snapshots(&self) -> anyhow::Result<Vec<holon::api::SnapshotBlock>> {
        let store = self.doc_store.read().await;
        let collab_doc = store
            .get_doc(DocScope::Global)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to get global doc: {}", e))?;
        let doc_arc = collab_doc.doc();
        let doc = &*doc_arc;
        Ok(holon_loro::snapshot_blocks_from_doc(doc)
            .into_values()
            .collect())
    }

    /// Assert that the Loro tree matches the reference model.
    ///
    /// Reads all blocks from Loro, then compares against the reference blocks
    /// using the same normalization as SQL checks.
    /// Retries for up to 5s to allow reverse sync to complete.
    pub async fn assert_matches_reference(
        &self,
        ref_blocks: &[Block],
        seed_block_ids: &std::collections::HashSet<EntityUri>,
    ) {
        // Reverse sync may still be running — retry the read+compare until the
        // Loro tree converges to the reference or 5s elapses. `Err` carries the
        // last (loro, ref) snapshots so the final assert can diff them.
        let result = retry_until_ok(
            Duration::from_secs(5),
            Duration::from_millis(100),
            async || {
                let loro_blocks = self
                    .read_blocks()
                    .await
                    .unwrap_or_else(|e| panic!("[LoroSut] Failed to read Loro blocks: {e}"));

                let loro_filtered: Vec<_> = loro_blocks
                    .iter()
                    .filter(|b| !seed_block_ids.contains(&b.id))
                    .filter(|b| !b.is_page())
                    // Exclude page placeholder roots created by reverse sync.
                    .filter(|b| {
                        !(b.parent_id.is_no_parent() && b.content.is_empty() && b.tags.is_empty())
                    })
                    .cloned()
                    .collect();

                // Normalize page parent_ids on both sides. Pages are managed
                // separately (DocumentManager) and their identity mapping is
                // tested by the SQL assertions, not the Loro assertion.
                let ref_filtered: Vec<_> = ref_blocks.iter().filter(|b| !b.is_page()).collect();

                let loro_content_ids: HashSet<&EntityUri> =
                    loro_filtered.iter().map(|b| &b.id).collect();
                let ref_content_ids: HashSet<&EntityUri> =
                    ref_filtered.iter().map(|b| &b.id).collect();

                let normalize_doc_parent = |block: &Block, content_ids: &HashSet<&EntityUri>| {
                    let mut normalized = normalize_block(block);
                    if !normalized.parent_id.is_no_parent()
                        && !normalized.parent_id.is_sentinel()
                        && !content_ids.contains(&block.parent_id)
                    {
                        normalized.parent_id = EntityUri::block("__document_root__");
                    }
                    normalized
                };

                let mut loro_sorted: Vec<_> = loro_filtered
                    .iter()
                    .map(|b| normalize_doc_parent(b, &loro_content_ids))
                    .collect();
                let mut ref_sorted: Vec<_> = ref_filtered
                    .iter()
                    .map(|b| normalize_doc_parent(b, &ref_content_ids))
                    .collect();
                loro_sorted.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
                ref_sorted.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));

                if loro_sorted == ref_sorted {
                    Ok(())
                } else {
                    Err((loro_sorted, ref_sorted))
                }
            },
        )
        .await;

        if let Err((loro_sorted, ref_sorted)) = result {
            let diagnostic = build_diagnostic(&loro_sorted, &ref_sorted);
            assert_eq!(
                loro_sorted, ref_sorted,
                "[LoroSut] Block content mismatch\n{}",
                diagnostic,
            );
        }
    }
}

// `?Send` because `LoroSut` is single-threaded (`RefCell` peers + `block_on`);
// no `RefCell` borrow is ever held across an `.await` (the one `peers.push` is
// the final synchronous statement of `apply_add_peer`; every indexed read is a
// short scoped borrow).
#[async_trait::async_trait(?Send)]
impl SutLoro for LoroSut {
    async fn apply_add_peer(&self) {
        tracing::trace!("[apply] AddPeer (peer_idx={})", self.peers.borrow().len());
        let store = self.doc_store.read().await;
        let global_doc = store
            .get_doc(DocScope::Global)
            .await
            .expect("Failed to get global doc for AddPeer");
        let snapshot = global_doc
            .export_snapshot()
            .expect("Failed to export snapshot for AddPeer");
        let idx = self.peers.borrow().len();
        let peer_id = *self
            .peer_ids
            .borrow()
            .get(idx)
            .unwrap_or_else(|| panic!("AddPeer #{idx} has no peer id"));
        let peer_doc = holon_loro::multi_peer::init_doc(peer_id);
        peer_doc
            .import(&snapshot)
            .expect("Failed to import snapshot into peer");
        self.peers
            .borrow_mut()
            .push(holon_loro::multi_peer::PeerState {
                doc: peer_doc,
                peer_id,
                online: true,
                data: (),
            });
    }

    async fn apply_peer_edit(&self, peer_idx: usize, op: &PeerEditOp) {
        let peers = self.peers.borrow();
        let peer = &peers[peer_idx];
        tracing::trace!("[apply] PeerEdit peer_idx={} op={:?}", peer_idx, op);
        match op {
            PeerEditOp::Create {
                parent_stable_id,
                content,
                stable_id,
            } => {
                // The parent is drawn from the peer's REFERENCE mirror, which
                // keys by bare oracle-local id — so a split tail arrives as
                // `:split-0` and needs the same resolution Update/Delete get.
                // The block's OWN `stable_id` is minted by the generator and
                // agreed by both sides, so it is not resolved. A genuine `None`
                // is a legal root create.
                let resolved_parent = parent_stable_id
                    .as_deref()
                    .map(|pid| self.resolve_stable_id(pid));
                crate::peer_ops::peer_create_block(
                    &peer.doc,
                    resolved_parent.as_deref(),
                    content,
                    stable_id,
                );
            }
            PeerEditOp::Update { stable_id, content } => {
                let resolved = self.resolve_stable_id(stable_id);
                crate::peer_ops::peer_update_block(&peer.doc, &resolved, content);
            }
            PeerEditOp::Delete { stable_id } => {
                let resolved = self.resolve_stable_id(stable_id);
                crate::peer_ops::peer_delete_block(&peer.doc, &resolved);
            }
        }
    }

    async fn apply_peer_create(
        &self,
        peer_idx: usize,
        parent_stable_id: Option<&str>,
        content: &str,
        stable_id: &str,
    ) {
        self.apply_peer_edit(
            peer_idx,
            &PeerEditOp::Create {
                parent_stable_id: parent_stable_id.map(str::to_owned),
                content: content.to_owned(),
                stable_id: stable_id.to_owned(),
            },
        )
        .await;
    }

    async fn apply_peer_update(&self, peer_idx: usize, stable_id: &str, content: &str) {
        self.apply_peer_edit(
            peer_idx,
            &PeerEditOp::Update {
                stable_id: stable_id.to_owned(),
                content: content.to_owned(),
            },
        )
        .await;
    }

    async fn apply_peer_delete(&self, peer_idx: usize, stable_id: &str) {
        self.apply_peer_edit(
            peer_idx,
            &PeerEditOp::Delete {
                stable_id: stable_id.to_owned(),
            },
        )
        .await;
    }

    async fn apply_peer_char_insert(
        &self,
        peer_idx: usize,
        stable_id: &str,
        pos_codepoint: usize,
        text: &str,
    ) {
        self.apply_peer_char_edit(
            peer_idx,
            stable_id,
            &TextOp::Insert {
                pos_codepoint,
                text: text.to_owned(),
            },
        )
        .await;
    }

    async fn apply_peer_char_delete(
        &self,
        peer_idx: usize,
        stable_id: &str,
        pos_codepoint: usize,
        len_codepoint: usize,
    ) {
        self.apply_peer_char_edit(
            peer_idx,
            stable_id,
            &TextOp::Delete {
                pos_codepoint,
                len_codepoint,
            },
        )
        .await;
    }

    async fn apply_peer_char_edit(
        &self,
        peer_idx: usize,
        block_id: &str,
        op: &holon_pbt_core::capabilities::TextOp,
    ) {
        use holon_pbt_core::capabilities::TextOp;
        let peers = self.peers.borrow();
        let peer = &peers[peer_idx];
        let resolved_id = self.resolve_stable_id(block_id);
        match op {
            TextOp::Insert {
                pos_codepoint,
                text,
            } => {
                crate::peer_ops::peer_insert_text(&peer.doc, &resolved_id, *pos_codepoint, text);
            }
            TextOp::Delete {
                pos_codepoint,
                len_codepoint,
            } => {
                crate::peer_ops::peer_delete_text(
                    &peer.doc,
                    &resolved_id,
                    *pos_codepoint,
                    *len_codepoint,
                );
            }
        }
    }

    async fn apply_sync_with_peer(&self, peer_idx: usize) {
        tracing::trace!("[apply] SyncWithPeer peer_idx={}", peer_idx);
        {
            let store = self.doc_store.read().await;
            let global_doc = store
                .get_doc(DocScope::Global)
                .await
                .expect("Failed to get global doc for SyncWithPeer");
            let peers = self.peers.borrow();
            let peer = &peers[peer_idx];
            let to_peer = global_doc
                .with_read(|primary| {
                    Ok(primary.export(loro::ExportMode::updates(&peer.doc.oplog_vv()))?)
                })
                .expect("Failed to export primary delta");
            if !to_peer.is_empty() {
                peer.doc
                    .import(&to_peer)
                    .expect("Failed to import primary delta");
            }
            self.import_peer_delta(&global_doc, &peer.doc);
        }
        // Give the controller's spawned task time to process the
        // peer import via subscribe_root → on_loro_changed → SQL.
        self.wait_for_quiescence(Duration::from_secs(10)).await;
    }

    async fn apply_merge_from_peer(&self, peer_idx: usize) {
        tracing::trace!("[apply] MergeFromPeer peer_idx={}", peer_idx);
        {
            let store = self.doc_store.read().await;
            let global_doc = store
                .get_doc(DocScope::Global)
                .await
                .expect("Failed to get global doc for MergeFromPeer");
            let peers = self.peers.borrow();
            self.import_peer_delta(&global_doc, &peers[peer_idx].doc);
        }
        self.wait_for_quiescence(Duration::from_secs(10)).await;
    }

    /// TODO: Not wired: the capability trait models lag-based stale peers
    /// (`lag_steps: usize`) but `SutHandle::apply_create_stale_loro` takes
    /// `(org_filename, LoroCorruptionType)` — a pre-startup file-corruption
    /// concept. Phase 7 will decide whether to reconcile the two models or
    /// keep them separate. Until then this panics loudly if called.
    async fn apply_create_stale_peer(&self, _: usize) {
        unimplemented!(
            "SutLoro::apply_create_stale_peer: lag_steps-based peer snapshots are not wired yet. \
             The file-corruption variant lives on SutHandle::apply_create_stale_loro \
             (org_filename, LoroCorruptionType) — a different model. Wire in Phase 7 once the \
             semantics are reconciled."
        )
    }
}

/// `LoroSut` IS the composed peer-mesh surface: registering it on a `CapMap`
/// hosts the `SutLoro` cap, so a Loro-only composed SUT can drive the peer
/// transitions (`AddPeer`/`PeerEdit`/`SyncWithPeer`/`MergeFromPeer`) — the
/// loro-only fast-config payoff. The `&self` peer methods (PCG-4) make
/// `SutLoro` dyn-compatible, so the one `Arc` backs the cap through the
/// adapter.
impl CapProvider for LoroSut {
    fn register(self: Arc<Self>, caps: &mut CapMap) {
        caps.insert(Arc::clone(&self));
        caps.insert(self as Arc<dyn SutLoro>);
    }
}

/// The concrete handle is a cap too: the harness reaches the SUT's peer ids
/// and peer set through it, which the `SutLoro` transition surface lacks.
impl holon_pbt_core::composition::CapName for LoroSut {
    const NAME: &'static str = "LoroSut";
}

/// The stable ids of the doc's alive tree nodes, read for membership only.
fn alive_stable_ids(doc: &loro::LoroDoc) -> std::collections::BTreeSet<String> {
    use holon_loro::multi_peer::STABLE_ID;
    use holon_loro::multi_peer::TREE_NAME;
    let tree = doc.get_tree(TREE_NAME);
    tree.get_nodes(false)
        .into_iter()
        .filter(|node| {
            !matches!(
                node.parent,
                loro::TreeParentId::Deleted | loro::TreeParentId::Unexist
            )
        })
        .filter_map(|node| {
            let meta = tree.get_meta(node.id).unwrap_or_else(|e| {
                panic!("Failed to read the meta of tree node {:?}: {e}", node.id)
            });
            match meta.get(STABLE_ID)? {
                loro::ValueOrContainer::Value(val) => val.as_string().map(|s| s.to_string()),
                _ => None,
            }
        })
        .collect()
}

/// Build a diagnostic string showing exactly what differs between Loro and
/// reference.
fn build_diagnostic(loro: &[Block], reference: &[Block]) -> String {
    let mut out = String::new();

    let loro_ids: Vec<_> = loro.iter().map(|b| b.id.as_str()).collect();
    let ref_ids: Vec<_> = reference.iter().map(|b| b.id.as_str()).collect();

    let _ = writeln!(out, "Loro ({} blocks): {:?}", loro.len(), loro_ids);
    let _ = writeln!(out, "Ref  ({} blocks): {:?}", reference.len(), ref_ids);

    // IDs only in one side
    let only_loro: Vec<_> = loro_ids.iter().filter(|id| !ref_ids.contains(id)).collect();
    let only_ref: Vec<_> = ref_ids.iter().filter(|id| !loro_ids.contains(id)).collect();
    if !only_loro.is_empty() {
        let _ = writeln!(out, "Only in Loro: {:?}", only_loro);
    }
    if !only_ref.is_empty() {
        let _ = writeln!(out, "Only in Ref:  {:?}", only_ref);
    }

    // Per-block diffs for shared IDs
    for ref_block in reference {
        if let Some(loro_block) = loro.iter().find(|b| b.id == ref_block.id)
            && loro_block != ref_block
        {
            let _ = writeln!(out, "DIFF {}:", ref_block.id);
            if loro_block.content != ref_block.content {
                let _ = writeln!(
                    out,
                    "  content: {:?} vs {:?}",
                    loro_block.content, ref_block.content
                );
            }
            if loro_block.parent_id != ref_block.parent_id {
                let _ = writeln!(
                    out,
                    "  parent_id: {} vs {}",
                    loro_block.parent_id, ref_block.parent_id
                );
            }
            if loro_block.content_type != ref_block.content_type {
                let _ = writeln!(
                    out,
                    "  content_type: {:?} vs {:?}",
                    loro_block.content_type, ref_block.content_type
                );
            }
            if loro_block.properties != ref_block.properties {
                let _ = writeln!(
                    out,
                    "  properties: {:?} vs {:?}",
                    loro_block.properties, ref_block.properties
                );
            }
        }
    }

    out
}
