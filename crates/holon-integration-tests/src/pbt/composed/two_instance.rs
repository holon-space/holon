//! **`TwoInstanceE2E` — the composed slice with a SECOND real instance.**
//!
//! Two `compose_sut(full_headless)` sessions in ONE process (owner + receiver),
//! a transport between them, and one [`TestClock`] driving every lease
//! decision. Everything else is the keystone's: the same `ComposedSlice`
//! kernel, the same `E2ETransition` enum, the same shared invariant catalog.
//! The slice contributes only the axes that genuinely differ — a second boot,
//! the sharing caps, and a narrowed alphabet.
//!
//! ## Two wires, one property (D71.b)
//! The transport is the ONLY parameter: the same transitions and the same
//! oracles run over the deterministic in-process relay AND over production —
//! `replicate_all` on live iroh endpoints. See
//! [`super::two_instance_transport`]. Test and production cannot drift when
//! both are the same test.
//!
//! @pbt kind slice
//! @pbt covers two-instance-share, two-instance-sync — one-way share +
//!   convergence over a real transport between two real Holon instances.
//!
//! ## Why two instances can coexist in one process
//! Vault isolation was already per-component (`TempDir` per
//! `HeadlessFrontendComponent`). The one genuine collision was the Loro peer
//! id, read from the process-global `HOLON_LORO_PEER_ID`: both sessions would
//! author under the SAME peer id and their CRDT histories would silently fail
//! to converge. The peer-id injection seam (`SessionConfig::loro_peer_id`) is
//! what makes this slice possible at all, which is why Inc0's test asserts the
//! ids are distinct.
//!
//! ## Why the alphabet is narrowed
//! Two full sessions per case cost roughly twice a keystone case, so sequences
//! are short and the alphabet is the smallest one that can exercise the sharing
//! question: create content, type into it, share, sync. It deliberately
//! EXCLUDES navigation and relocating (indent / outdent / move) transitions —
//! once boundary enforcement is wired into op dispatch, those are fail-closed
//! against a shared container, and modeling those refusals is a later
//! increment's job. Widening the alphabet before then would produce
//! refusal-driven REDs that say nothing about sharing.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use holon_api::EntityUri;
use holon_api::TestClock;
use holon_loro::DocScope;
use holon_loro::LoroDocument;
use holon_loro::sync_transport::StablePeerId;
use holon_pbt_core::ComponentSet;
use holon_pbt_core::TransitionImpl;
use holon_pbt_core::capabilities::SutBackend;
use holon_pbt_core::capabilities::SutBlockCreate;
use holon_pbt_core::capabilities::SutOrderKeys;
use holon_pbt_core::capabilities::SutOrgRead;
use holon_pbt_core::capabilities::SutReceiverBackend;
use holon_pbt_core::capabilities::SutTwoInstance;
use holon_pbt_core::capabilities::SyncRoundWitness;
use holon_pbt_core::capabilities::SyncTransportKind;
use holon_pbt_core::composition::CapMap;
use holon_pbt_core::composition::InvariantId;
use holon_sharing::lease::Issuer;
use holon_sharing::lease::Lease;
use holon_sharing::lease::MembershipCert;
use holon_sharing::lease::MembershipChain;
use holon_sharing::policy::Capabilities;
use holon_sharing::policy::Principal;
use holon_sharing::types::BlockId;
use holon_sharing::types::UnverifiedAuthority;
use proptest::prelude::*;
use proptest::strategy::BoxedStrategy;
use proptest_state_machine::ReferenceStateMachine;

use crate::pbt::composed::builder::compose_sut_over_existing;
use crate::pbt::composed::builder::compose_sut_seeded_with_peer_id;
use crate::pbt::composed::harness::ComposedSlice;
use crate::pbt::composed::two_instance_transport::RoundRequest;
use crate::pbt::composed::two_instance_transport::Side;
use crate::pbt::composed::two_instance_transport::TransportChoice;
use crate::pbt::composed::two_instance_transport::TwoInstanceTransport;
use crate::pbt::composed::wide_e2e::CONVERGE_BUDGET;
use crate::pbt::composed::wide_e2e::SETTLE;
use crate::pbt::composed::wide_e2e::WideE2E;
use crate::pbt::composed::wide_e2e::WideHandle;
use crate::pbt::composed::wide_e2e::boot_and_seed_wide_with_peer_id;
use crate::pbt::composed::wide_e2e::converge_handle;
use crate::pbt::composed::wide_e2e::set_for_wiring;
use crate::pbt::composed::wide_e2e::wide_e2e_ref;
use crate::pbt::frontend_slice::components::RebootGap;
use crate::pbt::op_write_cap::IdResolver;
use crate::pbt::reference_state::ReferenceState;
use crate::pbt::transitions::CreateBlockUnderFocus;
use crate::pbt::transitions::CreateFixedIdOffline;
use crate::pbt::transitions::DeletePage;
use crate::pbt::transitions::DeletePlacedRoot;
use crate::pbt::transitions::DeletePlacementParent;
use crate::pbt::transitions::DeletePlacementRecord;
use crate::pbt::transitions::E2ETransition;
use crate::pbt::transitions::ExternalLineEdit;
use crate::pbt::transitions::JoinPlacedRoot;
use crate::pbt::transitions::MovePlacedRoot;
use crate::pbt::transitions::Nothing;
use crate::pbt::transitions::ReceiverCreateBlock;
use crate::pbt::transitions::ShareContainer;
use crate::pbt::transitions::SharePage;
use crate::pbt::transitions::SyncNow;
use crate::pbt::transitions::TypeChars;
use crate::pbt::transitions::UnsharePage;

/// Loro peer ids for the two instances. Fixed and distinct — the reference
/// model's merge prediction assumes low, stable peer ids, and RGA tiebreaks on
/// peer id, so a random pair would make concurrent-insert ordering
/// non-reproducible.
pub const OWNER_PEER_ID: u64 = 1;
pub const RECEIVER_PEER_ID: u64 = 2;

/// The receiver boots its OWN, disjoint vault. Sharing a seed with the owner
/// would make every owner block trivially "present" on the receiver and the
/// convergence oracle vacuous.
pub const RECEIVER_SEED_ORG: &str = "#+ID: receiver-root\n* Receiver local page\n";

/// The receiver's second page — somewhere other than the accept target that a
/// shared page can be moved to (`crate::pbt::sharing_state::RECEIVER_PAGES`).
pub const RECEIVER_SHELF_ORG: &str = "#+ID: receiver-shelf\n* Receiver shelf note\n";

/// Lease window for the receiver's membership cert. Long relative to a case, so
/// Inc1 never trips expiry by accident; a later `RevokeLease` drives the clock
/// past it deliberately.
const LEASE_TTL_MILLIS: i64 = 60 * 60 * 1000;

/// The mutable sharing state the transitions drive.
#[derive(Default)]
struct SharingRuntime {
    /// The owner-issued chain granting the receiver membership. `None` until a
    /// `ShareContainer` runs — which is exactly why an unshared `SyncNow`
    /// transports nothing: there is no proof to attach.
    grant: Option<MembershipChain>,
    witness: SyncRoundWitness,
    /// The owner's block ids as of the last owner→receiver round — the exact
    /// set that round could have carried. See
    /// [`SutReceiverBackend::owner_block_ids_at_last_round`].
    ///
    /// This is a push-TIME snapshot of `block_raw`, which coincides with the
    /// Envelope's contents only while the owner is quiescent at push. Once a
    /// concurrent edit can race a push (the concurrent-edit increment), the
    /// stronger basis is the exported Loro tree ids — what the Envelope
    /// literally carried — at the cost of comparing across two id surfaces.
    owner_ids_at_last_round: BTreeSet<EntityUri>,
}

/// The two booted instances plus everything between them.
pub struct TwoInstanceHandle {
    owner: WideHandle,
    receiver: WideHandle,
    /// Read caps captured from each side's CapMap. Captured (rather than
    /// holding the whole owner `CapMap`) because the handle is itself
    /// inserted INTO the owner's map — holding it would be circular.
    owner_backend: Arc<dyn SutBackend>,
    owner_org: Option<Arc<dyn SutOrgRead>>,
    receiver_backend: Arc<dyn SutBackend>,
    receiver_org: Option<Arc<dyn SutOrgRead>>,
    /// The wire the rounds run on — the model relay or production iroh. The
    /// ONLY thing that differs between the two legs of this slice.
    transport: Box<dyn TwoInstanceTransport>,
    clock: Arc<TestClock>,
    /// Ids the receiver held immediately after boot — its own seed plus the
    /// programmatic default layout both instances mint under the same fixed
    /// ids.
    receiver_boot_ids: BTreeSet<EntityUri>,
    /// The receiver's production create path — the second writer's write
    /// surface. Captured as the cap itself rather than the receiver's whole
    /// `CapMap`, which the caller still owns (and which cannot merge into the
    /// owner's: `CapMap` is keyed by cap TYPE, so one map cannot hold two
    /// realizations of `SutBlockCreate`).
    receiver_create: Arc<dyn SutBlockCreate>,
    /// The receiver's `sort_key` column, which the domain `Block` does not
    /// carry.
    receiver_order: Arc<dyn SutOrderKeys>,
    /// The OWNER-side reconcile map. A peer write names its parent in oracle id
    /// space; the receiver holds that block under the owner's REAL id, so the
    /// parent has to be resolved through the owner's resolver before the
    /// receiver's create can reach it.
    owner_resolver: IdResolver,
    receiver_resolver: IdResolver,
    set: ComponentSet,
    state: Mutex<SharingRuntime>,
}

impl TwoInstanceHandle {
    /// Ends the receiver's session and starts it again over its own folders,
    /// where a join waits. Takes `caps`, because that map holds this handle.
    #[allow(clippy::arc_with_non_send_sync)]
    pub async fn restart_receiver(self: Arc<Self>, caps: CapMap) -> Arc<Self> {
        drop(caps);
        let holders = Arc::strong_count(&self);
        let Ok(mut two) = Arc::try_unwrap(self) else {
            panic!("the restart needs the only handle of the two instances; {holders} are left")
        };
        let frontend = Arc::clone(
            two.receiver
                .frontend()
                .expect("the receiver boots the full_headless frontend"),
        );
        // Each of these holds the session that ends.
        drop(two.receiver);
        drop(two.receiver_backend);
        drop(two.receiver_org);
        drop(two.receiver_create);
        drop(two.receiver_order);
        frontend.reboot_through(RebootGap::JoinReady).await;

        let bundle = compose_sut_over_existing(&two.set, &two.receiver_resolver, frontend).await;
        two.receiver = WideHandle::from_bundle(&bundle);
        two.receiver_backend = bundle.caps.expect::<dyn SutBackend>();
        two.receiver_org = bundle.caps.get::<dyn SutOrgRead>();
        two.receiver_create = bundle.caps.expect::<dyn SutBlockCreate>();
        two.receiver_order = bundle.caps.expect::<dyn SutOrderKeys>();
        converge_handle(&two.receiver, CONVERGE_BUDGET).await;
        Arc::new(two)
    }

    pub fn owner(&self) -> &WideHandle {
        &self.owner
    }
    pub fn receiver(&self) -> &WideHandle {
        &self.receiver
    }
    /// Which wire this handle's rounds run on.
    pub fn transport_kind(&self) -> SyncTransportKind {
        self.transport.kind()
    }
    pub fn clock(&self) -> &Arc<TestClock> {
        &self.clock
    }

    /// Panics when a row of either side's `operation` log holds `secret`, raw
    /// or JSON-escaped, in its `operation` or its `inverse` column. The message
    /// names the rows, never the secret.
    pub async fn assert_no_logged_operation_holds(&self, secret: &str, what: &str) {
        assert!(!secret.is_empty(), "the {what} to look for is empty");
        let quoted = serde_json::to_string(secret).expect("a string serializes to JSON");
        let escaped = &quoted[1..quoted.len() - 1];
        let mut leaks = Vec::new();
        for (side, handle) in [("owner", &self.owner), ("receiver", &self.receiver)] {
            let rows = handle
                .engine()
                .unwrap_or_else(|| panic!("the {side} instance has no backend engine"))
                .db_handle()
                .query(
                    "SELECT id, op_name, operation, inverse FROM operation",
                    std::collections::HashMap::new(),
                )
                .await
                .unwrap_or_else(|e| panic!("reading the {side} operation log failed: {e}"));
            for row in &rows {
                let id = row.get("id").and_then(|v| v.as_i64());
                let op = row.get("op_name").and_then(|v| v.as_string());
                for column in ["operation", "inverse"] {
                    let text = match row.get(column) {
                        Some(holon_api::Value::String(text)) => text.as_str(),
                        None | Some(holon_api::Value::Null) if column == "inverse" => continue,
                        other => panic!(
                            "{side} operation row {id:?} has a non-text {column} column: {other:?}"
                        ),
                    };
                    if text.contains(secret) || text.contains(escaped) {
                        leaks.push(format!("{side} row {id:?} ({op:?}).{column}"));
                    }
                }
            }
        }
        assert!(
            leaks.is_empty(),
            "the {what} ({} chars) is stored verbatim in the operation log: {leaks:?}",
            secret.len()
        );
    }

    /// The directory one side's global Loro snapshot lives in.
    ///
    /// The pre-pair archive (D78.d) is a subdirectory of this, so an oracle
    /// that judges the archive has to read the store's real path rather than
    /// the harness's idea of it.
    pub fn store_dir(&self, owner: bool) -> std::path::PathBuf {
        let side = if owner { "owner" } else { "receiver" };
        let handle = if owner { &self.owner } else { &self.receiver };
        Self::registry(handle, side)
            .store()
            .storage_dir()
            .to_path_buf()
    }

    /// Block ids present in one side's LORO TREE — the layer BETWEEN the
    /// transport and the SQL store. Reading it is how a convergence failure is
    /// localized to the export side (absent here) or the projection side
    /// (present here, absent in `block_raw`).
    pub async fn loro_tree_ids(&self, owner: bool) -> BTreeSet<String> {
        let side = if owner { "owner" } else { "receiver" };
        let handle = if owner { &self.owner } else { &self.receiver };
        let doc = Self::registry(handle, side)
            .store()
            .get_doc(DocScope::Global)
            .await
            .unwrap_or_else(|e| panic!("the {side} instance has no global Loro doc: {e:#}"));
        holon_loro::loro_backend::snapshot_blocks_from_doc(&doc.doc())
            .into_keys()
            .collect()
    }

    /// The full block tree one side's LIVE Loro doc holds — id → block, not
    /// just the id set. The two-writer convergence oracle compares these
    /// directly: two peers that agree on ids but disagree on a block's parent,
    /// order or text have NOT converged, and an id-set oracle would call that
    /// green.
    ///
    /// Reads the live document (no fork), so it answers "have they converged",
    /// not `crdt_converged`'s "would they converge if synced once more".
    /// `exclude` drops the fixed-id boot roots both instances mint
    /// independently (`block:root-layout`, `block:__default__`, the journals
    /// roots). They collide by construction, which is Inc 1's defect, not this
    /// oracle's.
    pub async fn loro_tree_state(
        &self,
        owner: bool,
        exclude: &BTreeSet<EntityUri>,
    ) -> BTreeMap<String, holon_loro::loro_backend::SnapshotBlock> {
        let side = if owner { "owner" } else { "receiver" };
        let handle = if owner { &self.owner } else { &self.receiver };
        let registry = Self::registry(handle, side);
        let store = registry.store();
        let skip: BTreeSet<&str> = exclude.iter().map(EntityUri::as_str).collect();
        let mut state = BTreeMap::new();
        // Both docs — the device's whole block set, not just the replicated
        // half (see `live_node_counts`).
        for scope in [DocScope::Global, DocScope::Layout] {
            let doc = store
                .get_doc(scope)
                .await
                .unwrap_or_else(|e| panic!("the {side} instance has no {scope:?} Loro doc: {e:#}"));
            state.extend(
                doc.with_read(|d| Ok(holon_loro::loro_backend::snapshot_blocks_from_doc(d)))
                    .unwrap_or_else(|e| {
                        panic!("reading the {side} instance's {scope:?} Loro doc failed: {e:#}")
                    })
                    .into_iter()
                    .filter(|(id, _)| !skip.contains(id.as_str())),
            );
        }
        state
    }

    /// Which peers authored each stable id in one side's LIVE Loro tree.
    ///
    /// Authorship is the CREATING peer of the tree node (`loro::TreeID` is
    /// allocated by the peer that created it and travels with the op), so this
    /// is provenance off the CRDT rather than an inference from a block being
    /// present here and absent there. An id can carry MORE than one peer: the
    /// fixed boot ids are minted independently on both instances, and after a
    /// merge the tree holds one node per minting peer under the same
    /// `STABLE_ID`. Reporting the set (not a winner) is what keeps those ids
    /// classified as owner-authored instead of flipping with snapshot order.
    async fn authoring_peers(&self, owner: bool) -> BTreeMap<EntityUri, BTreeSet<u64>> {
        let side = if owner { "owner" } else { "receiver" };
        let handle = if owner { &self.owner } else { &self.receiver };
        let doc = Self::registry(handle, side)
            .store()
            .get_doc(DocScope::Global)
            .await
            .unwrap_or_else(|e| panic!("the {side} instance has no global Loro doc: {e:#}"));
        doc.with_read(|d| {
            let tree = d.get_tree(holon_loro::loro_backend::TREE_NAME);
            let mut authors: BTreeMap<EntityUri, BTreeSet<u64>> = BTreeMap::new();
            for node in tree.get_nodes(false) {
                if matches!(
                    node.parent,
                    loro::TreeParentId::Deleted | loro::TreeParentId::Unexist
                ) {
                    continue;
                }
                // A live node whose meta has not landed yet is transiently
                // incomplete, not absent: skip it. The next tick's read
                // classifies it, and the accumulated foreign set never
                // un-classifies an id.
                let Ok(meta) = tree.get_meta(node.id) else {
                    continue;
                };
                let Some(loro::LoroValue::String(raw)) =
                    meta.get(holon_loro::loro_backend::STABLE_ID).map(|v| {
                        v.into_value()
                            .expect("STABLE_ID is a plain value, never a container")
                    })
                else {
                    continue;
                };
                authors
                    .entry(EntityUri::block(raw.as_str()))
                    .or_default()
                    .insert(node.id.peer);
            }
            Ok(authors)
        })
        .unwrap_or_else(|e| panic!("reading the {side} instance's Loro doc failed: {e:#}"))
    }

    /// Every stable id in one side's tree with the set of peers that authored a
    /// node for it. The triage read for a fixed-id collision: an id listing
    /// BOTH peers is one both instances minted independently, which is a
    /// different defect from one that failed to cross.
    pub async fn authorship_dump(&self, owner: bool) -> Vec<String> {
        self.authoring_peers(owner)
            .await
            .into_iter()
            .map(|(id, peers)| format!("{id} <- peers {peers:?}"))
            .collect()
    }

    /// Ids in the OWNER's store that the owner's own peer never authored — the
    /// second writer's partition. This is what
    /// [`ComposedSlice::foreign_ids`](crate::pbt::composed::harness::ComposedSlice::foreign_ids)
    /// scopes the owner-vs-oracle comparison by.
    pub async fn peer_authored_on_owner(&self) -> BTreeSet<EntityUri> {
        self.authoring_peers(true)
            .await
            .into_iter()
            .filter(|(_, peers)| !peers.contains(&OWNER_PEER_ID))
            .map(|(id, _)| id)
            .collect()
    }

    /// How many LIVE Loro tree NODES carry each block id on one side.
    ///
    /// Every other reader in this file keys by stable id, so two tree nodes
    /// minted under one id collapse into a single entry and a merge that left a
    /// duplicate reads as converged. This one counts nodes, which is the only
    /// layer at which the fixed-id boot collision is observable at all: both
    /// devices seed `block:root-layout`, `block:__default__` and the journals
    /// roots independently, and a round carries both mintings across.
    ///
    /// A count above one is the defect. The layout family is fixed by the
    /// device-local layout container; the replicated families are not.
    pub async fn live_node_counts(&self, owner: bool) -> BTreeMap<String, usize> {
        let side = if owner { "owner" } else { "receiver" };
        let handle = if owner { &self.owner } else { &self.receiver };
        let registry = Self::registry(handle, side);
        let store = registry.store();
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        // BOTH docs: the law is about this DEVICE's live nodes, and the layout
        // doc holds device-local blocks that are just as real as the global
        // tree's. Counting only the global doc would let a duplicate hide by
        // living in the other one.
        for scope in [DocScope::Global, DocScope::Layout] {
            let doc = store
                .get_doc(scope)
                .await
                .unwrap_or_else(|e| panic!("the {side} instance has no {scope:?} Loro doc: {e:#}"));
            let index = doc
                .with_read(|d| Ok(holon_loro::loro_backend::build_tid_index(d)))
                .unwrap_or_else(|e| {
                    panic!("reading the {side} instance's {scope:?} Loro doc failed: {e:#}")
                });
            for id in index.into_values() {
                *counts.entry(id).or_default() += 1;
            }
        }
        counts
    }

    /// Where one side's SQL projection LAGS its Loro tree: blocks Loro holds
    /// that `block_raw` is missing, or holds under a different parent.
    ///
    /// The peer-to-peer oracle compares Loro to Loro, so it goes green the
    /// moment the CRDTs agree — even when a projection pass rolled its batch
    /// back or withheld an op and SQL, which is everything the UI reads, is
    /// still behind. That is precisely the receiver-projection stall, and
    /// nothing in this slice could see it.
    ///
    /// One direction only: SQL is a projection OF Loro, so every Loro block
    /// must appear in `block_raw`. Rows in SQL that Loro does not hold are the
    /// documented bootstrap condition (the projection withholds deletes until
    /// it is armed, so raw-inserted seed rows outlive their absence from Loro)
    /// and are not lag.
    pub async fn sql_projection_lag(
        &self,
        owner: bool,
        exclude: &BTreeSet<EntityUri>,
    ) -> Vec<String> {
        let loro = self.loro_tree_state(owner, exclude).await;
        let backend = if owner {
            &self.owner_backend
        } else {
            &self.receiver_backend
        };
        let sql: BTreeMap<String, EntityUri> = backend
            .block_raw_snapshot()
            .await
            .into_iter()
            .map(|b| (b.id.to_string(), b.parent_id))
            .collect();
        let side = if owner { "owner" } else { "receiver" };
        loro.iter()
            .filter_map(|(id, snap)| match sql.get(id) {
                None => Some(format!(
                    "{side} {id}: held in Loro, ABSENT from block_raw (parent {})",
                    snap.block.parent_id
                )),
                Some(parent) if *parent != snap.block.parent_id => Some(format!(
                    "{side} {id}: parent disagrees — Loro {} vs block_raw {}",
                    snap.block.parent_id, parent
                )),
                Some(_) => None,
            })
            .collect()
    }

    /// One side's Loro oplog version vectors, one per document scope, rendered
    /// for comparison across a sync round and for failure reports. Equal text
    /// means no op was added on that side.
    pub async fn oplog_vvs(&self, owner: bool) -> String {
        let side = if owner { "owner" } else { "receiver" };
        let handle = if owner { &self.owner } else { &self.receiver };
        let registry = Self::registry(handle, side);
        let store = registry.store();
        let mut out = Vec::new();
        for scope in [DocScope::Global, DocScope::Layout] {
            let doc = store
                .get_doc(scope)
                .await
                .unwrap_or_else(|e| panic!("the {side} instance has no {scope:?} Loro doc: {e:#}"));
            let vv = doc
                .with_read(|d| Ok(format!("{:?}", d.oplog_vv())))
                .unwrap_or_else(|e| {
                    panic!("reading the {side} {scope:?} version vector failed: {e:#}")
                });
            out.push(format!("{scope:?}={vv}"));
        }
        out.join(" ")
    }

    /// One side's whole `block_raw` table: the SQL projection the UI reads.
    pub async fn block_raw(&self, owner: bool) -> Vec<holon_api::Block> {
        if owner {
            self.owner_backend.block_raw_snapshot().await
        } else {
            self.receiver_backend.block_raw_snapshot().await
        }
    }

    /// One side's `block_raw` rows for the given ids, rendered for a failure
    /// report: the SQL half of a Loro-vs-SQL comparison of a divergent block.
    pub async fn block_raw_rows(&self, owner: bool, ids: &[String]) -> Vec<String> {
        let backend = if owner {
            &self.owner_backend
        } else {
            &self.receiver_backend
        };
        let rows = backend.block_raw_snapshot().await;
        ids.iter()
            .map(|id| match rows.iter().find(|b| b.id.as_str() == id) {
                Some(b) => format!("{id}: block_raw parent {}", b.parent_id),
                None => format!("{id}: ABSENT from block_raw"),
            })
            .collect()
    }

    /// Author one block on the RECEIVER through its own production create
    /// path, under a parent id the receiver already holds. `peer_create_block`
    /// resolves the parent through the OWNER's oracle id map, which a
    /// receiver-only id is not in.
    pub async fn receiver_create_block(&self, parent: &EntityUri, content: &str, id: &EntityUri) {
        self.receiver_create
            .apply_create_under_focus(parent, content, Some(id))
            .await;
    }

    fn with_transport_counters(&self, mut witness: SyncRoundWitness) -> SyncRoundWitness {
        let wire = self.transport.wire();
        witness.transport = if witness.rounds_run == 0 {
            SyncTransportKind::NoRoundYet
        } else {
            self.transport.kind()
        };
        witness.transport_consultations = wire.consultations;
        witness.transport_envelopes = wire.envelopes;
        witness.connections_opened = wire.connections_opened;
        witness.bytes_on_wire = wire.bytes_on_wire;
        witness
    }

    fn registry(handle: &WideHandle, side: &str) -> holon_loro::ContainerRegistry {
        let store = handle
            .frontend()
            .unwrap_or_else(|| {
                panic!(
                    "the {side} instance has no frontend session; the two-instance slice must \
                     boot both sides at the full_headless wiring"
                )
            })
            .loro_doc_store()
            .unwrap_or_else(|| {
                panic!(
                    "the {side} instance has no Loro document store; two-instance sync moves Loro \
                     blobs, so the CRDT layer must be enabled on both sides"
                )
            });
        holon_loro::ContainerRegistry::new(store)
    }
}

#[async_trait::async_trait(?Send)]
impl SutTwoInstance for TwoInstanceHandle {
    async fn instance_peer_ids(&self) -> (u64, u64) {
        (OWNER_PEER_ID, RECEIVER_PEER_ID)
    }

    async fn live_doc_peer_ids(&self) -> (u64, u64) {
        async fn live(handle: &WideHandle, side: &str) -> u64 {
            TwoInstanceHandle::registry(handle, side)
                .store()
                .get_doc(DocScope::Global)
                .await
                .unwrap_or_else(|e| panic!("the {side} instance has no global Loro doc: {e:#}"))
                .peer_id()
        }
        (
            live(&self.owner, "owner").await,
            live(&self.receiver, "receiver").await,
        )
    }

    async fn share_container(&self, selector: &str, principal: &str) {
        let cert = MembershipCert::issue(
            BlockId(selector.to_string()),
            Principal(principal.to_string()),
            Issuer::Owner,
            // Own-device pairing (D68.b) makes the peer a full WRITER, so the
            // cert the slice issues is the one production will issue.
            // D72.a: the acceptor now enforces `Capability::Write` on the
            // reverse leg (previously it gated on `Read` alone), so an
            // own-device pair's cert must carry `Write` too.
            Capabilities::read_write(),
            false,
            Lease::starting_at(holon_api::Clock::now_millis(&*self.clock), LEASE_TTL_MILLIS),
            &UnverifiedAuthority,
        );
        self.state.lock().expect("sharing runtime lock").grant =
            Some(MembershipChain::direct(cert));
    }

    async fn sync_now(&self, owner_to_receiver: bool) -> SyncRoundWitness {
        let (publisher, consumer, sender, publisher_side) = if owner_to_receiver {
            (&self.owner, &self.receiver, OWNER_PEER_ID, Side::Owner)
        } else {
            (
                &self.receiver,
                &self.owner,
                RECEIVER_PEER_ID,
                Side::Receiver,
            )
        };
        let pub_registry = Self::registry(publisher, "publishing");
        let con_registry = Self::registry(consumer, "consuming");

        let grant = self
            .state
            .lock()
            .expect("sharing runtime lock")
            .grant
            .clone();

        // Snapshot what the owner holds BEFORE publishing: that is precisely
        // the state this round can carry, and the convergence oracle judges
        // against it rather than against a live set that may grow afterwards.
        // The owner is settled here (the previous tick's settle ran to a fixed
        // point), so this matches what the export sees.
        let owner_now = if owner_to_receiver {
            Some(backend_ids(&self.owner_backend).await)
        } else {
            None
        };

        // The round RUNS even with nothing shared: it walks the replication set
        // and consults the transport. That is what makes the negative assertion
        // ("nothing crossed") non-vacuous.
        let outcome = self
            .transport
            .round(RoundRequest {
                publisher: &pub_registry,
                consumer: &con_registry,
                publisher_side,
                sender: StablePeerId(sender),
                grant,
                clock: self.clock.as_ref(),
            })
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "the {} transport failed a round; a sync failure must surface, never read as \
                     'nothing converged': {e:#}",
                    self.transport.kind().as_str()
                )
            });

        let mut guard = self.state.lock().expect("sharing runtime lock");
        let witness = &mut guard.witness;
        witness.rounds_run += 1;
        witness.containers_visited = outcome.containers_visited;
        witness.pushed = outcome.pushed;
        witness.imported = outcome.imported;
        witness.refusals = outcome.refusals;
        witness.unmounted = outcome.unmounted;
        witness.unauthorized = outcome.unauthorized;
        let out = witness.clone();
        if let Some(owner_now) = owner_now {
            guard.owner_ids_at_last_round = owner_now;
        }
        drop(guard);
        self.with_transport_counters(out)
    }

    async fn locally_authored_ids(&self, owner: bool) -> BTreeSet<EntityUri> {
        let own_peer = if owner {
            OWNER_PEER_ID
        } else {
            RECEIVER_PEER_ID
        };
        self.authoring_peers(owner)
            .await
            .into_iter()
            .filter(|(_, peers)| peers.contains(&own_peer))
            .map(|(id, _)| id)
            .collect()
    }

    async fn peer_create_block(&self, parent: &EntityUri, content: &str, id: &EntityUri) {
        // Oracle id space → the owner's real id, which is the id the receiver
        // holds too (the block crossed as itself).
        let resolved = self
            .owner_resolver
            .lock()
            .expect("resolver lock")
            .get(parent)
            .cloned()
            .unwrap_or_else(|| parent.clone());
        self.receiver_create
            .apply_create_under_focus(&resolved, content, Some(id))
            .await;
    }

    async fn share_page(&self, page: &EntityUri, receiver_parent: &EntityUri) {
        let page = self.resolve_owner_id(page);
        let mut share = holon_api::StorageEntity::new();
        share.insert("id".into(), holon_api::Value::String(page.to_string()));
        share.insert("retention".into(), holon_api::Value::String("none".into()));
        let shared = dispatch_op(&self.owner, "owner", "tree", "share_subtree", share)
            .await
            .unwrap_or_else(|e| panic!("the owner refused to share page {page}: {e:#}"));
        let ticket = response_field(&shared, "share_subtree", "ticket");

        let mut accept = holon_api::StorageEntity::new();
        accept.insert(
            "parent_id".into(),
            holon_api::Value::String(receiver_parent.to_string()),
        );
        accept.insert("ticket".into(), holon_api::Value::String(ticket.clone()));
        let accepted = dispatch_op(
            &self.receiver,
            "receiver",
            "tree",
            "accept_shared_subtree",
            accept,
        )
        .await;
        self.assert_no_logged_operation_holds(&ticket, "share ticket")
            .await;
        accepted.unwrap_or_else(|e| {
            panic!(
                "the receiver refused to accept the share of {page} under {receiver_parent}: {e:#}"
            )
        });
        self.settle_shares().await;
    }

    async fn move_on_receiver(&self, id: &EntityUri, new_parent: &EntityUri) {
        let id = self.resolve_owner_id(id);
        let mut params = holon_api::StorageEntity::new();
        params.insert("id".into(), holon_api::Value::String(id.to_string()));
        params.insert(
            "parent_id".into(),
            holon_api::Value::String(new_parent.to_string()),
        );
        dispatch_op(&self.receiver, "receiver", "block", "move_block", params)
            .await
            .unwrap_or_else(|e| {
                panic!("the receiver refused to move {id} under {new_parent}: {e:#}")
            });
        self.settle_shares().await;
    }

    async fn delete_on_receiver(&self, id: &EntityUri, subtree: bool) {
        let id = self.resolve_owner_id(id);
        let mut params = holon_api::StorageEntity::new();
        params.insert("id".into(), holon_api::Value::String(id.to_string()));
        let op = if subtree { "delete_subtree" } else { "delete" };
        dispatch_op(&self.receiver, "receiver", "block", op, params)
            .await
            .unwrap_or_else(|e| panic!("the receiver refused to delete {id}: {e:#}"));
        self.settle_shares().await;
    }

    async fn unshare_on_owner(
        &self,
        page: &EntityUri,
        file: &holon_pbt_core::types::FileAtShareEnd,
    ) {
        let real = self.resolve_owner_id(page);
        let mut params = holon_api::StorageEntity::new();
        params.insert("id".into(), holon_api::Value::String(real.to_string()));
        let owner = self
            .owner
            .frontend()
            .expect("the owner boots a frontend session");
        let end = async {
            dispatch_op(&self.owner, "owner", "tree", "unshare", params)
                .await
                .unwrap_or_else(|e| panic!("the owner could not end its share of {real}: {e:#}"));
        };
        owner.end_share_of_file(page, file, end).await;
        self.settle_shares().await;
    }

    async fn join_on_receiver(&self, id: &EntityUri) {
        let id = self.resolve_owner_id(id);
        let mut params = holon_api::StorageEntity::new();
        params.insert("id".into(), holon_api::Value::String(id.to_string()));
        params.insert("position".into(), holon_api::Value::Integer(0));
        match dispatch_op(&self.receiver, "receiver", "block", "join_block", params).await {
            Err(e) => {
                let refusal = holon_core::ShareExitRefused {
                    page: id.clone(),
                    action: holon_core::RemovingAction::JoinIntoBlockAbove,
                }
                .to_string();
                let got = format!("{e:#}");
                assert!(
                    got.contains(&refusal),
                    "join_block of the placed page {id} failed, but not with the share-exit \
                     refusal: {got}"
                );
            }
            Ok(_) => {
                self.receiver
                    .engine()
                    .expect("the receiver instance has a backend engine")
                    .undo()
                    .await
                    .unwrap_or_else(|e| panic!("undo of the receiver's join of {id}: {e:#}"));
            }
        }
        self.settle_shares().await;
    }

    async fn delete_placement_parent_on_receiver(
        &self,
        page: &EntityUri,
        receiver_parent: &EntityUri,
    ) {
        let page = self.resolve_owner_id(page);
        let shelf = EntityUri::block(&format!("placement-of-{}", page.id()));
        let mut create = holon_api::StorageEntity::new();
        create.insert("id".into(), holon_api::Value::String(shelf.to_string()));
        create.insert(
            "content".into(),
            holon_api::Value::String(format!("Placement of {}", page.id())),
        );
        create.insert(
            "parent_id".into(),
            holon_api::Value::String(receiver_parent.to_string()),
        );
        create.insert(
            "tags".into(),
            holon_api::Value::Array(vec![holon_api::Value::String(
                holon_api::PAGE_TAG.to_string(),
            )]),
        );
        dispatch_op(&self.receiver, "receiver", "block", "create", create)
            .await
            .unwrap_or_else(|e| panic!("the receiver refused to create {shelf}: {e:#}"));
        self.move_on_receiver(&page, &shelf).await;
        let mut delete = holon_api::StorageEntity::new();
        delete.insert("id".into(), holon_api::Value::String(shelf.to_string()));
        dispatch_op(
            &self.receiver,
            "receiver",
            "block",
            "delete_subtree",
            delete,
        )
        .await
        .unwrap_or_else(|e| panic!("the receiver refused to delete {shelf}: {e:#}"));
        self.settle_shares().await;
    }

    async fn delete_placement_record_on_receiver(&self, page: &EntityUri) {
        let page = self.resolve_owner_id(page);
        let record = self
            .receiver_placement_record(&page)
            .await
            .unwrap_or_else(|| panic!("the receiver holds no placement record of {page}"));
        let mut delete = holon_api::StorageEntity::new();
        delete.insert("id".into(), holon_api::Value::String(record.to_string()));
        dispatch_op(
            &self.receiver,
            "receiver",
            "block",
            "delete_subtree",
            delete,
        )
        .await
        .unwrap_or_else(|e| {
            panic!("the receiver refused to delete {page}'s placement record {record}: {e:#}")
        });
        self.settle_shares().await;
    }

    async fn sync_witness(&self) -> SyncRoundWitness {
        let witness = self
            .state
            .lock()
            .expect("sharing runtime lock")
            .witness
            .clone();
        self.with_transport_counters(witness)
    }
}

impl TwoInstanceHandle {
    /// Wait until every per-share write has crossed to the other side and
    /// reached both projections, so a judge sees a share op's whole effect.
    async fn settle_shares(&self) {
        use holon_loro::loro_share_backend::SettleScope;
        for (side, handle) in [
            ("receiver", &self.receiver),
            ("owner", &self.owner),
            ("receiver", &self.receiver),
        ] {
            handle
                .frontend()
                .unwrap_or_else(|| panic!("the {side} boots a frontend session"))
                .share_backend()
                .await
                .unwrap_or_else(|| panic!("the {side} wires the share machinery"))
                .wait_for_workers_idle(SettleScope::IncludingSync)
                .await;
        }
    }

    /// The receiver's Loro authority, following its mounts into every share
    /// it has loaded.
    async fn receiver_authority(&self) -> holon_loro::loro_backend::LoroBackend {
        self.loro_authority(false).await
    }

    /// One side's Loro authority over its global doc, following its mounts
    /// into every share it has loaded: the reader the SQL rows are built from.
    pub async fn loro_authority(&self, owner: bool) -> holon_loro::loro_backend::LoroBackend {
        let side = if owner { "owner" } else { "receiver" };
        let handle = if owner { &self.owner } else { &self.receiver };
        let frontend = handle
            .frontend()
            .unwrap_or_else(|| panic!("the {side} boots a frontend session"));
        let global = frontend
            .loro_doc_store()
            .unwrap_or_else(|| panic!("the {side} runs the Loro store"))
            .get_doc(DocScope::Global)
            .await
            .unwrap_or_else(|e| panic!("the {side}'s global doc: {e:#}"));
        let shared = frontend
            .shared_tree_store()
            .unwrap_or_else(|| panic!("the {side} wires the share machinery"));
        holon_loro::loro_backend::LoroBackend::from_document(
            global,
            std::sync::Arc::new(holon_api::SystemClock),
        )
        .with_shared_trees(shared)
    }

    /// The stable id of the receiver's mount that places `page`.
    async fn receiver_placement_record(&self, page: &EntityUri) -> Option<EntityUri> {
        let doc = Self::registry(&self.receiver, "receiver")
            .store()
            .get_doc(DocScope::Global)
            .await
            .unwrap_or_else(|e| panic!("the receiver instance has no global Loro doc: {e:#}"));
        doc.with_read(|d| {
            let tree = d.get_tree(holon_loro::loro_backend::TREE_NAME);
            Ok(tree
                .get_nodes(false)
                .into_iter()
                .filter(|n| {
                    !matches!(
                        n.parent,
                        loro::TreeParentId::Deleted | loro::TreeParentId::Unexist
                    )
                })
                .find(|n| {
                    holon_loro::shared_tree::read_mount_info(&tree, n.id)
                        .expect("a mount this harness made records a valid shared tree id")
                        .is_some_and(|info| info.placed_page().as_ref() == Some(page))
                })
                .map(|n| {
                    let meta = tree.get_meta(n.id).expect("a live mount has metadata");
                    match meta.get(holon_loro::loro_backend::STABLE_ID) {
                        Some(loro::ValueOrContainer::Value(loro::LoroValue::String(id))) => {
                            EntityUri::block(id.as_str())
                        }
                        other => panic!("the mount placing {page} has no stable id: {other:?}"),
                    }
                }))
        })
        .unwrap_or_else(|e| panic!("reading the receiver's Loro doc failed: {e:#}"))
    }

    /// Oracle id space → the owner's real id, which a shared page keeps on
    /// both peers.
    fn resolve_owner_id(&self, id: &EntityUri) -> EntityUri {
        self.owner_resolver
            .lock()
            .expect("resolver lock")
            .get(id)
            .cloned()
            .unwrap_or_else(|| id.clone())
    }
}

/// Dispatch one production operation on one side's engine.
async fn dispatch_op(
    handle: &WideHandle,
    side: &str,
    entity: &str,
    op: &str,
    params: holon_api::StorageEntity,
) -> anyhow::Result<holon_api::OpOutcome> {
    let engine = handle
        .engine()
        .unwrap_or_else(|| panic!("the {side} instance has no backend engine"));
    let entity: holon_api::EntityName = entity.to_string().into();
    engine
        .execute_operation(&entity, op, params, holon_api::OpOrigin::User)
        .await
}

/// One string field of a share op's JSON response.
fn response_field(outcome: &holon_api::OpOutcome, op: &str, field: &str) -> String {
    let json = outcome
        .response
        .as_ref()
        .and_then(|v| v.as_string())
        .unwrap_or_else(|| panic!("{op} returned no response"));
    serde_json::from_str::<serde_json::Value>(json)
        .unwrap_or_else(|e| panic!("{op}'s response is not JSON ({e}): {json}"))[field]
        .as_str()
        .unwrap_or_else(|| panic!("{op}'s response carries no {field}: {json}"))
        .to_string()
}

async fn backend_ids(backend: &Arc<dyn SutBackend>) -> BTreeSet<EntityUri> {
    backend
        .block_raw_snapshot()
        .await
        .into_iter()
        .map(|b| b.id)
        .collect()
}

async fn org_ids(org: Option<&Arc<dyn SutOrgRead>>) -> BTreeSet<EntityUri> {
    match org {
        Some(org) => org
            .org_block_snapshot(&Default::default(), &Default::default())
            .await
            .into_iter()
            .map(|b| b.id)
            .collect(),
        None => BTreeSet::new(),
    }
}

#[async_trait::async_trait(?Send)]
impl SutReceiverBackend for TwoInstanceHandle {
    async fn receiver_block_ids(&self) -> BTreeSet<EntityUri> {
        backend_ids(&self.receiver_backend).await
    }

    async fn receiver_org_block_ids(&self) -> BTreeSet<EntityUri> {
        org_ids(self.receiver_org.as_ref()).await
    }

    async fn owner_block_ids(&self) -> BTreeSet<EntityUri> {
        backend_ids(&self.owner_backend).await
    }

    async fn owner_block_ids_at_last_round(&self) -> BTreeSet<EntityUri> {
        self.state
            .lock()
            .expect("sharing runtime lock")
            .owner_ids_at_last_round
            .clone()
    }

    async fn receiver_boot_block_ids(&self) -> BTreeSet<EntityUri> {
        self.receiver_boot_ids.clone()
    }

    async fn owner_org_block_ids(&self) -> BTreeSet<EntityUri> {
        org_ids(self.owner_org.as_ref()).await
    }

    async fn receiver_block_raw_snapshot(&self) -> Vec<holon_api::Block> {
        self.receiver_backend.block_raw_snapshot().await
    }

    async fn receiver_row_sort_key(&self, id: &EntityUri) -> Option<String> {
        self.receiver_order
            .live_block_order_keys()
            .await
            .into_iter()
            .find(|(row, _)| row == id)
            .map(|(_, key)| key)
    }

    async fn receiver_placement_sort_key(&self, id: &EntityUri) -> Option<String> {
        self.receiver_authority()
            .await
            .block_sort_key(id.as_str())
            .await
            .unwrap_or_else(|e| panic!("the receiver's authority cannot place {id}: {e}"))
    }

    async fn receiver_authority_parent(&self, id: &EntityUri) -> Option<EntityUri> {
        use holon_api::repository::CoreOperations;
        match self.receiver_authority().await.get_block(id.as_str()).await {
            Ok(block) => Some(block.parent_id),
            Err(holon_api::ApiError::BlockNotFound { .. }) => None,
            Err(e) => panic!("the receiver's authority cannot read {id}: {e}"),
        }
    }

    async fn crdt_converged(&self) -> Option<bool> {
        let owner = self.owner.frontend()?.loro_doc_store()?;
        let receiver = self.receiver.frontend()?.loro_doc_store()?;
        let a = owner.get_doc(DocScope::Global).await.ok()?;
        let b = receiver.get_doc(DocScope::Global).await.ok()?;
        // Pairwise fixed point over THROWAWAY forks: import each side's delta
        // into a fork of the other and compare. Forks, so the live documents
        // the rest of the case reads stay untouched. Under the read guard: a
        // fork and an export commit what an open write has done so far.
        let fork_a = a.with_read(|d| Ok(d.fork())).ok()?;
        let fork_b = b.with_read(|d| Ok(d.fork())).ok()?;
        let since = |doc: &LoroDocument, fork: &loro::LoroDoc| {
            doc.with_read(|d| Ok(d.export(loro::ExportMode::updates(&fork.oplog_vv()))?))
        };
        fork_a.import(&since(&b, &fork_a).ok()?).ok()?;
        fork_b.import(&since(&a, &fork_b).ok()?).ok()?;
        let (a, b) = (a.doc(), b.doc());
        let (value_a, value_b) = (fork_a.get_deep_value(), fork_b.get_deep_value());
        if value_a != value_b {
            eprintln!(
                "[crdt_converged] owner {:?} -> {:?}, its fork {:?}; receiver {:?} -> {:?}, its \
                 fork {:?}",
                a.peer_id(),
                a.oplog_vv(),
                fork_a.oplog_vv(),
                b.peer_id(),
                b.oplog_vv(),
                fork_b.oplog_vv(),
            );
            let mut out = Vec::new();
            differences("", &value_a, &value_b, &mut out);
            for line in out {
                eprintln!("[crdt_converged] owner | receiver {line}");
            }
        }
        Some(value_a == value_b)
    }
}

/// The first places where two documents differ, each with both values.
fn differences(at: &str, a: &loro::LoroValue, b: &loro::LoroValue, out: &mut Vec<String>) {
    use loro::LoroValue;
    if a == b || out.len() == 12 {
        return;
    }
    match (a, b) {
        (LoroValue::Map(x), LoroValue::Map(y)) => {
            let keys: BTreeSet<&String> = x.keys().chain(y.keys()).collect();
            for key in keys {
                match (x.get(key), y.get(key)) {
                    (Some(x), Some(y)) => differences(&format!("{at}.{key}"), x, y, out),
                    (x, y) => out.push(format!("{at}.{key}: {x:.200?} | {y:.200?}")),
                }
            }
        }
        (LoroValue::List(x), LoroValue::List(y)) if x.len() == y.len() => {
            for (i, (x, y)) in x.iter().zip(y.iter()).enumerate() {
                differences(&format!("{at}[{i}]"), x, y, out);
            }
        }
        _ => out.push(format!(
            "{at}: {} | {}",
            format!("{a:?}").chars().take(300).collect::<String>(),
            format!("{b:?}").chars().take(300).collect::<String>()
        )),
    }
}

/// Boot both instances and assemble the two-instance cap map.
///
/// The receiver's own `CapMap` is dropped here: the composed slice's oracle is
/// the OWNER's `ReferenceState`, which models a single writer. Tests that need
/// the receiver to author (own-device pairing, D68.b) call
/// [`boot_two_instances_with_receiver_caps`] and judge by convergence instead.
pub async fn boot_two_instances(
    resolver: &IdResolver,
    ref_state: &ReferenceState,
) -> (CapMap, Arc<TwoInstanceHandle>, BTreeSet<EntityUri>) {
    boot_two_instances_on(resolver, ref_state, TransportChoice::from_env()).await
}

/// Boot both instances on a NAMED wire. `boot_two_instances` reads the wire
/// from the environment; a test that must pin one calls this.
pub async fn boot_two_instances_on(
    resolver: &IdResolver,
    ref_state: &ReferenceState,
    transport: TransportChoice,
) -> (CapMap, Arc<TwoInstanceHandle>, BTreeSet<EntityUri>) {
    let (owner_caps, _receiver_caps, handle, scaffold) =
        boot_two_instances_with_receiver_caps_on(resolver, ref_state, transport).await;
    (owner_caps, handle, scaffold)
}

/// Boot both instances and hand back BOTH cap maps, so a caller can drive
/// production writes on either peer.
///
/// This is the two-writer seam. The receiver's map is the SAME
/// `compose_sut(full_headless)` surface as the owner's — same transitions, same
/// drivers — so a peer-side write goes through production code, not a test
/// shortcut. It is returned separately rather than merged into the owner's map
/// because `CapMap` is keyed by cap TYPE: one map cannot hold two realizations
/// of `SutBlockCreate`.
pub async fn boot_two_instances_with_receiver_caps(
    resolver: &IdResolver,
    ref_state: &ReferenceState,
) -> (CapMap, CapMap, Arc<TwoInstanceHandle>, BTreeSet<EntityUri>) {
    boot_two_instances_with_receiver_caps_on(resolver, ref_state, TransportChoice::from_env()).await
}

/// Boot both instances on a NAMED wire with a receiver that holds NO content of
/// its own — no `receiver-root.org`, only what every device seeds for itself at
/// boot (the bundled layout, the journals machinery, the day block its rule
/// mints).
///
/// This is the state whole-store pairing requires: `device.pair_with_owner`
/// refuses a receiver that holds its own blocks, because adopting the owner's
/// store would drop them. Every other two-instance test wants the disjoint
/// seed, which is why that stays the default.
pub async fn boot_two_instances_with_an_empty_receiver_on(
    resolver: &IdResolver,
    ref_state: &ReferenceState,
    transport: TransportChoice,
) -> (CapMap, Arc<TwoInstanceHandle>, BTreeSet<EntityUri>) {
    let (owner_caps, _receiver_caps, handle, scaffold) =
        boot_two_instances_seeded_on(resolver, ref_state, transport, &[]).await;
    (owner_caps, handle, scaffold)
}

/// Boot both instances on a NAMED wire with a receiver whose OWN vault holds
/// the read-only-format recipe, so the receiving device's `ReadOnlyDocuments`
/// registry — the one the pairing re-import consults — has an entry to inherit
/// from.
///
/// The owner boots the same file from the wide fixture, so the recipe's blocks
/// carry the SAME path-derived ids on both sides: the re-import skips the steps
/// themselves and hangs whatever the receiver put under one beneath the owner's
/// node of that id, which is the shape the write-tier seam has to judge.
pub async fn boot_two_instances_with_a_read_only_homed_receiver_on(
    resolver: &IdResolver,
    ref_state: &ReferenceState,
    transport: TransportChoice,
) -> (CapMap, Arc<TwoInstanceHandle>, BTreeSet<EntityUri>) {
    let (owner_caps, _receiver_caps, handle, scaffold) = boot_two_instances_seeded_on(
        resolver,
        ref_state,
        transport,
        &[(
            crate::pbt::composed::wide_e2e::READ_ONLY_RECIPE_FILE,
            crate::pbt::composed::wide_e2e::KEYSTONE_RECIPE_COOK,
        )],
    )
    .await;
    (owner_caps, handle, scaffold)
}

/// The receiver's vault holds ONE block the owner also holds under the same id
/// with different text — the divergence a device used solo brings to a pair,
/// and the only thing pairing can turn into a conflict copy here. The page
/// around it is the OWNER's page (`structural-page`, same file name, same
/// `#+ID:`), so nothing else differs and the disclosed count is exactly one.
pub const DIVERGING_RECEIVER_SEED_ORG: &str =
    "#+ID: structural-page\n* the words this device wrote\n:PROPERTIES:\n:ID: parent\n:END:\n";

/// Boot both instances on a NAMED wire with a receiver seeded from
/// [`DIVERGING_RECEIVER_SEED_ORG`], so a pair has a conflict copy to write and
/// to disclose.
pub async fn boot_two_instances_with_a_diverging_receiver_on(
    resolver: &IdResolver,
    ref_state: &ReferenceState,
    transport: TransportChoice,
) -> (CapMap, Arc<TwoInstanceHandle>, BTreeSet<EntityUri>) {
    let (owner_caps, _receiver_caps, handle, scaffold) = boot_two_instances_seeded_on(
        resolver,
        ref_state,
        transport,
        &[("structural-page.org", DIVERGING_RECEIVER_SEED_ORG)],
    )
    .await;
    (owner_caps, handle, scaffold)
}

/// Boot both instances, on a NAMED wire, and hand back BOTH cap maps. The
/// core the other three `boot_two_instances*` entry points delegate to.
async fn boot_two_instances_with_receiver_caps_on(
    resolver: &IdResolver,
    ref_state: &ReferenceState,
    transport: TransportChoice,
) -> (CapMap, CapMap, Arc<TwoInstanceHandle>, BTreeSet<EntityUri>) {
    boot_two_instances_seeded_on(
        resolver,
        ref_state,
        transport,
        &[
            ("receiver-root.org", RECEIVER_SEED_ORG),
            ("receiver-shelf.org", RECEIVER_SHELF_ORG),
        ],
    )
    .await
}

/// The boot core. `receiver_seed` is the receiver's own vault content — the
/// disjoint seed for every convergence test, empty for a pairing receiver.
// The harness holds single-threaded SUT parts in `Arc` because the
// production trait signatures it feeds require `Arc`, not `Rc`.
#[allow(clippy::arc_with_non_send_sync)]
pub async fn boot_two_instances_seeded_on(
    resolver: &IdResolver,
    ref_state: &ReferenceState,
    transport: TransportChoice,
    receiver_seed: &[(&str, &str)],
) -> (CapMap, CapMap, Arc<TwoInstanceHandle>, BTreeSet<EntityUri>) {
    let (mut owner_caps, owner, scaffold) =
        boot_and_seed_wide_with_peer_id(resolver, ref_state, Some(OWNER_PEER_ID)).await;

    // The receiver boots the SAME wiring over its OWN vault and its OWN peer
    // id, from a disjoint seed. A second `IdResolver` keeps its mints out of
    // the owner-side reconcile map — the oracle models the OWNER.
    let receiver_resolver = IdResolver::default();
    let set = set_for_wiring(&ref_state.harness.wiring);
    let receiver_bundle = compose_sut_seeded_with_peer_id(
        &set,
        &receiver_resolver,
        receiver_seed,
        &[],
        RECEIVER_PEER_ID,
    )
    .await;
    let receiver = WideHandle::from_bundle(&receiver_bundle);
    let receiver_caps = receiver_bundle.caps;

    let receiver_backend = receiver_caps.expect::<dyn SutBackend>();
    let receiver_boot_ids = backend_ids(&receiver_backend).await;

    let handle = Arc::new(TwoInstanceHandle {
        owner,
        receiver,
        owner_backend: owner_caps.expect::<dyn SutBackend>(),
        owner_org: owner_caps.get::<dyn SutOrgRead>(),
        receiver_backend,
        receiver_org: receiver_caps.get::<dyn SutOrgRead>(),
        transport: transport.build(),
        clock: crate::pbt::frontend_slice::components::keystone_boot_clock(),
        receiver_boot_ids,
        receiver_create: receiver_caps.expect::<dyn SutBlockCreate>(),
        receiver_order: receiver_caps.expect::<dyn SutOrderKeys>(),
        owner_resolver: Arc::clone(resolver),
        receiver_resolver,
        set,
        state: Mutex::new(SharingRuntime::default()),
    });

    owner_caps.insert(handle.clone() as Arc<dyn SutTwoInstance>);
    owner_caps.insert(handle.clone() as Arc<dyn SutReceiverBackend>);
    owner_caps.insert(handle.clone() as Arc<dyn SutPairSides>);
    // The non-vacuity guard reads `two_instance_cap_ids` as this slice's cap
    // evidence; a claim this composition does not back would let a genuinely
    // dead sharing transition read as drawable.
    let provided = owner_caps.cap_set();
    for cap in two_instance_cap_ids() {
        assert!(
            provided.contains(&cap),
            "two_instance_cap_ids claims {} but the composed owner map does not provide it",
            cap.name(),
        );
    }
    (owner_caps, receiver_caps, handle, scaffold)
}

/// The commit message of a drain move; a change with it is a system op.
pub const DRAIN_MARK: &str = "holon.system:drain";
/// The commit message of a re-asserted user op; a system op too.
pub const REASSERT_MARK: &str = "holon.system:reassert";

/// What the newest user op of an entry did; a move names its parent's id.
enum UserOp {
    Move(String),
    Delete,
}

/// One tree op of a node, as the oplog holds it.
enum TreeEdit {
    Create,
    Move(Option<loro::TreeID>),
    Delete,
}

/// The stable id `node` carries in its meta, dead or alive.
fn stable_id_of(tree: &loro::LoroTree, node: loro::TreeID) -> String {
    let id = tree
        .get_meta(node)
        .unwrap_or_else(|e| panic!("meta of {node:?}: {e}"))
        .get(holon_loro::STABLE_ID)
        .unwrap_or_else(|| panic!("{node:?} carries no stable id"))
        .into_value()
        .unwrap_or_else(|c| panic!("the stable id of {node:?} is a container: {c:?}"));
    match id {
        loro::LoroValue::String(s) => EntityUri::block(&s).to_string(),
        other => panic!("the stable id of {node:?} is not a string: {other:?}"),
    }
}

/// Label every commit of `doc` with `mark` until the subscription drops. A
/// commit message set beforehand does not survive the reads a backend op makes
/// first.
fn mark_commits(doc: &holon_loro::LoroDocument, mark: &'static str) -> loro::Subscription {
    doc.with_read(|d| {
        Ok(d.subscribe_pre_commit(Box::new(move |commit| {
            commit.modifier.set_message(mark);
            true
        })))
    })
    .unwrap_or_else(|e| panic!("arming the {mark} commit mark failed: {e:#}"))
}

fn oplog_vv(doc: &holon_loro::LoroDocument, side: &str) -> loro::VersionVector {
    doc.with_read(|d| Ok(d.oplog_vv()))
        .unwrap_or_else(|e| panic!("reading the {side} oplog version failed: {e:#}"))
}

/// The message of the change that last placed `node`.
fn winner_message(doc: &loro::LoroDoc, node: loro::TreeID) -> Option<String> {
    let tree = doc.get_tree(holon_loro::loro_backend::TREE_NAME);
    let winner = tree
        .get_last_move_id(&node)
        .unwrap_or_else(|| panic!("{node:?} has no placing op"));
    doc.get_change(winner)
        .unwrap_or_else(|| panic!("the change of {winner:?} is not in the oplog"))
        .message
        .map(|m| m.to_string())
}

/// Spec rule B (BlockCarriers.tla `Unseen`, `ReAssert` under "reassert"):
/// every entry whose winning op is a system op and whose newest user op, by
/// (lamport, peer), is a move or delete outside the winner's causal past.
/// Per node: (lamport, peer, op id, is_system, edit) of every tree op.
type TreeOps = BTreeMap<loro::TreeID, Vec<(u32, u64, loro::ID, bool, TreeEdit)>>;

fn tree_ops(doc: &loro::LoroDoc) -> TreeOps {
    let tree = doc.get_tree(holon_loro::loro_backend::TREE_NAME);
    let tree_cid = loro::ContainerTrait::id(&tree);
    let json =
        doc.export_json_updates_without_peer_compression(&Default::default(), &doc.oplog_vv());
    let mut ops = TreeOps::new();
    for change in &json.changes {
        let system = matches!(change.msg.as_deref(), Some(DRAIN_MARK | REASSERT_MARK));
        for op in &change.ops {
            if op.container != tree_cid {
                continue;
            }
            let loro::JsonOpContent::Tree(tree_op) = &op.content else {
                panic!("a non-tree op in the tree container: {:?}", op.content)
            };
            let id = loro::ID::new(change.id.peer, op.counter);
            let lamport = change.lamport + (op.counter - change.id.counter) as u32;
            let (target, what) = match tree_op {
                loro::JsonTreeOp::Create { target, .. } => (*target, TreeEdit::Create),
                loro::JsonTreeOp::Move { target, parent, .. } => (*target, TreeEdit::Move(*parent)),
                loro::JsonTreeOp::Delete { target } => (*target, TreeEdit::Delete),
            };
            ops.entry(target)
                .or_default()
                .push((lamport, change.id.peer, id, system, what));
        }
    }
    ops
}

/// The winning change of `node` when it is a system op.
fn system_winner(doc: &loro::LoroDoc, node: loro::TreeID) -> Option<loro::ChangeMeta> {
    let tree = doc.get_tree(holon_loro::loro_backend::TREE_NAME);
    let winner = tree.get_last_move_id(&node)?;
    let change = doc
        .get_change(winner)
        .unwrap_or_else(|| panic!("the change of {winner:?} is not in the oplog"));
    matches!(change.message.as_deref(), Some(DRAIN_MARK | REASSERT_MARK)).then_some(change)
}

fn owed_reasserts(doc: &loro::LoroDoc) -> Vec<(String, loro::TreeID, UserOp)> {
    let tree = doc.get_tree(holon_loro::loro_backend::TREE_NAME);
    let mut owed = Vec::new();
    for (node, mut node_ops) in tree_ops(doc) {
        let Some(winner) = system_winner(doc, node) else {
            continue;
        };
        node_ops.retain(|o| !o.3);
        let Some((_, _, newest, _, what)) = node_ops.into_iter().max_by_key(|o| (o.0, o.1)) else {
            continue;
        };
        let past = doc
            .frontiers_to_vv(&winner.deps)
            .unwrap_or_else(|| panic!("the causal past of {:?} is trimmed", winner.id));
        if past.includes_id(newest) {
            continue;
        }
        let what = match what {
            TreeEdit::Create => continue,
            TreeEdit::Move(parent) => UserOp::Move(stable_id_of(
                &tree,
                parent.unwrap_or_else(|| panic!("an owed move of {node:?} to the root")),
            )),
            TreeEdit::Delete => UserOp::Delete,
        };
        owed.push((stable_id_of(&tree, node), node, what));
    }
    owed
}

/// The orphans of `doc` without an owed re-assert: re-assert first, then
/// drain.
fn rescuable(doc: &loro::LoroDoc) -> Vec<(loro::TreeID, loro::TreeID)> {
    let tree = doc.get_tree(holon_loro::loro_backend::TREE_NAME);
    let owed: BTreeSet<String> = owed_reasserts(doc).into_iter().map(|(e, _, _)| e).collect();
    orphans(doc)
        .into_iter()
        .filter(|(entry, _)| !owed.contains(&stable_id_of(&tree, *entry)))
        .collect()
}

/// The backend addresses live nodes only, so an entry under a deleted carrier
/// moves through the tree directly, with [`DRAIN_MARK`].
fn write_rescues(
    doc: &holon_loro::LoroDocument,
    side: &str,
    rescues: &[(loro::TreeID, loro::TreeID)],
) {
    for (entry, canonical) in rescues {
        let _armed = mark_commits(doc, DRAIN_MARK);
        doc.with_write(holon_loro::WriteOrigin::BlockOps, |txn| {
            Ok(txn
                .doc()
                .get_tree(holon_loro::loro_backend::TREE_NAME)
                .mov(*entry, *canonical)?)
        })
        .unwrap_or_else(|e| panic!("the {side} rescue of {entry:?} to {canonical:?}: {e:#}"));
        let (stable, winner) = doc
            .with_read(|raw| {
                let tree = raw.get_tree(holon_loro::loro_backend::TREE_NAME);
                Ok((stable_id_of(&tree, *entry), winner_message(raw, *entry)))
            })
            .unwrap_or_else(|e| panic!("reading the {side} rescue of {entry:?} failed: {e:#}"));
        assert_eq!(
            winner.as_deref(),
            Some(DRAIN_MARK),
            "the {side} rescue of {stable} does not carry the drain mark"
        );
    }
}

/// Spec `Orphaned` (BlockCarriers.tla): entries a system op placed last under
/// a carrier that is now deleted, where no delete of that carrier or of a
/// deleted ancestor saw that system op, and whose key still has a live carrier.
/// Returns (entry node, canonical carrier of the key).
fn orphans(doc: &loro::LoroDoc) -> Vec<(loro::TreeID, loro::TreeID)> {
    let tree = doc.get_tree(holon_loro::loro_backend::TREE_NAME);
    let index = holon_loro::loro_backend::build_tid_index(doc);
    let ops = tree_ops(doc);
    let mut out = Vec::new();
    for node in ops.keys() {
        let Some(winner) = system_winner(doc, *node) else {
            continue;
        };
        let Some(loro::TreeParentId::Node(carrier)) = tree.parent(*node) else {
            continue;
        };
        if !tree
            .is_node_deleted(&carrier)
            .unwrap_or_else(|e| panic!("is {carrier:?} deleted: {e}"))
        {
            continue;
        }
        let key = stable_id_of(&tree, carrier);
        let Some(canonical) = index
            .iter()
            .filter(|(_, id)| **id == key)
            .map(|(tid, _)| *tid)
            .min()
        else {
            continue;
        };
        let mut deletes: Vec<loro::ID> = Vec::new();
        let mut gone = Some(carrier);
        while let Some(at) = gone {
            deletes.extend(
                ops.get(&at)
                    .into_iter()
                    .flatten()
                    .filter(|o| matches!(o.4, TreeEdit::Delete))
                    .map(|o| o.2),
            );
            gone = match tree.parent(at) {
                Some(loro::TreeParentId::Node(up))
                    if tree
                        .is_node_deleted(&up)
                        .unwrap_or_else(|e| panic!("is {up:?} deleted: {e}")) =>
                {
                    Some(up)
                }
                _ => None,
            };
        }
        assert!(
            !deletes.is_empty(),
            "{carrier:?} is deleted, but neither it nor a deleted ancestor has a delete op"
        );
        let unseen = deletes.iter().all(|d| {
            let deps = doc
                .get_change(*d)
                .unwrap_or_else(|| panic!("the change of {d:?} is not in the oplog"))
                .deps;
            !doc.frontiers_to_vv(&deps)
                .unwrap_or_else(|| panic!("the causal past of {d:?} is trimmed"))
                .includes_id(winner.id)
        });
        if unseen {
            out.push((*node, canonical));
        }
    }
    out
}

/// Per-side reads of the two instances, for invariants that judge each side
/// against itself: the carriers of a fixed id, and the org projection.
#[holon_macros::capmap_adapter]
pub trait SutPairSides {
    /// One child set per live carrier of `key` in the side's global tree.
    async fn carrier_children(&self, owner: bool, key: &EntityUri) -> Vec<BTreeSet<String>>;

    /// The children of `key` through the Loro-direct child read, which
    /// resolves a stable id to ONE tree node.
    async fn loro_direct_children(&self, owner: bool, key: &EntityUri) -> BTreeSet<String>;

    /// `key` as its row, read Loro-direct.
    async fn loro_direct_block(&self, owner: bool, key: &EntityUri) -> holon_api::Block;

    /// The side's `block_raw` rows.
    async fn side_block_raw(&self, owner: bool) -> Vec<holon_api::Block>;

    /// Every org file path the side was asked to write so far, in call order.
    async fn org_write_targets(&self, owner: bool) -> Vec<std::path::PathBuf>;

    /// The bytes of `path` on the side's disk; `None` when no file is there.
    async fn org_file_bytes(&self, owner: bool, path: &std::path::Path) -> Option<Vec<u8>>;

    /// Every org file on the side's disk with its bytes.
    async fn org_disk_files(&self, owner: bool) -> BTreeMap<std::path::PathBuf, Vec<u8>>;

    /// The side's oplog version vectors, rendered.
    async fn oplog_vv(&self, owner: bool) -> String;

    /// Settle both sides once more.
    async fn settle_both(&self);

    /// Delete `id` with its subtree through the side's production op.
    async fn delete_subtree_on(&self, owner: bool, id: &EntityUri);

    /// Move `id` under `parent` through the side's production op.
    async fn move_on(&self, owner: bool, id: &EntityUri, parent: &EntityUri);

    /// The side's global doc Lamport height.
    async fn lamport_height(&self, owner: bool) -> u32;

    /// The reference drain, with [`DRAIN_MARK`]: every child of a carrier that
    /// is not the canonical one of its id moves under the id through the
    /// backend's move op, and an entry a system op put under a carrier deleted
    /// without seeing that op moves under the live carrier. An entry with an
    /// owed re-assert stays. It deletes nothing; returns the moves.
    async fn drain_twins(&self, owner: bool) -> usize;

    /// Saves the side's global document as a production save does, loads the
    /// file with the side's peer id, rescues on the loaded copy, and imports
    /// that rescue into both live sides. Returns the rescues.
    async fn rescue_on_a_reloaded_doc(&self, owner: bool) -> usize;

    /// The re-assert rule: an entry whose winning system op did not see its
    /// newest user move gets that move again, with [`REASSERT_MARK`]. Returns
    /// the ops issued.
    async fn reassert_unseen(&self, owner: bool) -> usize;

    /// The stable ids of the live nodes of the side's global tree.
    async fn live_stable_ids(&self, owner: bool) -> BTreeSet<String>;

    /// Whether the side's stable-id index resolves `id` to a node.
    async fn stable_id_indexed(&self, owner: bool, id: &EntityUri) -> bool;

    /// The side's current conditions, rendered.
    async fn conditions(&self, owner: bool) -> Vec<String>;

    /// The reasons of the side's raised view-engine stops.
    async fn view_engine_stops(&self, owner: bool) -> Vec<String>;

    /// The side's org files as `(path, disk, rendered)`.
    async fn org_render_pairs(
        &self,
        owner: bool,
        copies: &holon_pbt_core::capabilities::CopiesByFile,
    ) -> Vec<(String, String, String)>;
}

#[async_trait::async_trait(?Send)]
impl SutPairSides for TwoInstanceHandle {
    async fn carrier_children(&self, owner: bool, key: &EntityUri) -> Vec<BTreeSet<String>> {
        let side = if owner { "owner" } else { "receiver" };
        let handle = if owner { &self.owner } else { &self.receiver };
        let doc = Self::registry(handle, side)
            .store()
            .get_doc(DocScope::Global)
            .await
            .unwrap_or_else(|e| panic!("the {side} instance has no global Loro doc: {e:#}"));
        doc.with_read(|d| {
            let index = holon_loro::loro_backend::build_tid_index(d);
            let mut carriers: BTreeMap<loro::TreeID, BTreeSet<String>> = index
                .iter()
                .filter(|(_, id)| id.as_str() == key.as_str())
                .map(|(tid, _)| (*tid, BTreeSet::new()))
                .collect();
            for node in d
                .get_tree(holon_loro::loro_backend::TREE_NAME)
                .get_nodes(false)
            {
                if let loro::TreeParentId::Node(parent) = node.parent
                    && let Some(children) = carriers.get_mut(&parent)
                {
                    // A child whose stable id has not landed is still a child.
                    children.insert(
                        index
                            .get(&node.id)
                            .cloned()
                            .unwrap_or_else(|| format!("half-born {:?}", node.id)),
                    );
                }
            }
            Ok(carriers.into_values().collect())
        })
        .unwrap_or_else(|e| panic!("reading the {side} instance's Loro doc failed: {e:#}"))
    }

    async fn loro_direct_children(&self, owner: bool, key: &EntityUri) -> BTreeSet<String> {
        self.loro_authority(owner)
            .await
            .list_row_children(key.as_str())
            .await
            .unwrap_or_else(|e| panic!("Loro-direct children of {key}: {e}"))
            .into_iter()
            .collect()
    }

    async fn loro_direct_block(&self, owner: bool, key: &EntityUri) -> holon_api::Block {
        self.loro_authority(owner)
            .await
            .get_row_block(key.as_str())
            .await
            .unwrap_or_else(|e| panic!("Loro-direct read of {key}: {e}"))
    }

    async fn side_block_raw(&self, owner: bool) -> Vec<holon_api::Block> {
        self.block_raw(owner).await
    }

    async fn org_write_targets(&self, owner: bool) -> Vec<std::path::PathBuf> {
        let handle = if owner { &self.owner } else { &self.receiver };
        handle
            .frontend()
            .expect("both instances boot a frontend session")
            .org_fs()
            .write_targets()
    }

    async fn org_file_bytes(&self, owner: bool, path: &std::path::Path) -> Option<Vec<u8>> {
        use holon_filesystem::FileSystem;
        let handle = if owner { &self.owner } else { &self.receiver };
        let fs = handle
            .frontend()
            .expect("both instances boot a frontend session")
            .org_fs();
        match FileSystem::read(fs.as_ref(), path).await {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => panic!("read {}: {e}", path.display()),
        }
    }

    async fn org_disk_files(&self, owner: bool) -> BTreeMap<std::path::PathBuf, Vec<u8>> {
        let handle = if owner { &self.owner } else { &self.receiver };
        handle
            .frontend()
            .expect("both instances boot a frontend session")
            .disk_org_contents()
            .await
            .into_iter()
            .map(|(path, text)| (path, text.into_bytes()))
            .collect()
    }

    async fn oplog_vv(&self, owner: bool) -> String {
        self.oplog_vvs(owner).await
    }

    async fn delete_subtree_on(&self, owner: bool, id: &EntityUri) {
        let side = if owner { "owner" } else { "receiver" };
        let handle = if owner { &self.owner } else { &self.receiver };
        let id = self.resolve_owner_id(id);
        let mut params = holon_api::StorageEntity::new();
        params.insert("id".into(), holon_api::Value::String(id.to_string()));
        dispatch_op(handle, side, "block", "delete_subtree", params)
            .await
            .unwrap_or_else(|e| panic!("the {side} refused to delete {id}: {e:#}"));
    }

    async fn move_on(&self, owner: bool, id: &EntityUri, parent: &EntityUri) {
        let side = if owner { "owner" } else { "receiver" };
        let handle = if owner { &self.owner } else { &self.receiver };
        let id = self.resolve_owner_id(id);
        let mut params = holon_api::StorageEntity::new();
        params.insert("id".into(), holon_api::Value::String(id.to_string()));
        params.insert(
            "parent_id".into(),
            holon_api::Value::String(parent.to_string()),
        );
        dispatch_op(handle, side, "block", "move_block", params)
            .await
            .unwrap_or_else(|e| panic!("the {side} refused to move {id} under {parent}: {e:#}"));
    }

    async fn lamport_height(&self, owner: bool) -> u32 {
        let side = if owner { "owner" } else { "receiver" };
        let handle = if owner { &self.owner } else { &self.receiver };
        Self::registry(handle, side)
            .store()
            .get_doc(DocScope::Global)
            .await
            .unwrap_or_else(|e| panic!("the {side} instance has no global Loro doc: {e:#}"))
            .with_read(|d| Ok(holon_loro::loro_backend::doc_lamport_height(d)))
            .unwrap_or_else(|e| panic!("reading the {side} instance's Loro doc failed: {e:#}"))
    }

    async fn drain_twins(&self, owner: bool) -> usize {
        let side = if owner { "owner" } else { "receiver" };
        let handle = if owner { &self.owner } else { &self.receiver };
        let doc = Self::registry(handle, side)
            .store()
            .get_doc(DocScope::Global)
            .await
            .unwrap_or_else(|e| panic!("the {side} instance has no global Loro doc: {e:#}"));
        let (moves, rescues) = doc
            .with_read(|d| {
                let tree = d.get_tree(holon_loro::loro_backend::TREE_NAME);
                let index = holon_loro::loro_backend::build_tid_index(d);
                // Re-assert first, then drain: an entry with an owed user op
                // waits for its re-assert.
                let owed: BTreeSet<String> =
                    owed_reasserts(d).into_iter().map(|(e, _, _)| e).collect();
                let mut carriers: BTreeMap<&str, Vec<loro::TreeID>> = BTreeMap::new();
                for (tid, id) in &index {
                    carriers.entry(id.as_str()).or_default().push(*tid);
                }
                for tids in carriers.values_mut() {
                    tids.sort();
                }
                let mut moves = Vec::new();
                for (key, tids) in carriers.iter().filter(|(_, t)| t.len() > 1) {
                    for extra in &tids[1..] {
                        for node in tree.get_nodes(false) {
                            if node.parent == loro::TreeParentId::Node(*extra) {
                                let entry = index.get(&node.id).unwrap_or_else(|| {
                                    panic!("a half-born child {:?} under {key}", node.id)
                                });
                                // A move by id moves the canonical carrier of
                                // that id; this child is an extra carrier of
                                // its own id, drained by that id's pass.
                                if carriers[entry.as_str()][0] != node.id || owed.contains(entry) {
                                    continue;
                                }
                                moves.push((
                                    EntityUri::parse(entry).expect("an indexed id parses"),
                                    EntityUri::parse(key).expect("an indexed id parses"),
                                    node.id,
                                ));
                            }
                        }
                    }
                }
                Ok((moves, rescuable(d)))
            })
            .unwrap_or_else(|e| panic!("reading the {side} instance's Loro doc failed: {e:#}"));
        let backend = self.loro_authority(owner).await;
        for (entry, key, node) in &moves {
            let _armed = mark_commits(&doc, DRAIN_MARK);
            holon_api::repository::CoreOperations::move_block(&backend, entry, key.clone(), None)
                .await
                .unwrap_or_else(|e| panic!("the {side} drain of {entry} under {key}: {e}"));
            let (winner, parent, last_move, peer) = doc
                .with_read(|raw| {
                    let tree = raw.get_tree(holon_loro::loro_backend::TREE_NAME);
                    Ok((
                        winner_message(raw, *node),
                        tree.parent(*node),
                        tree.get_last_move_id(node),
                        raw.peer_id(),
                    ))
                })
                .unwrap_or_else(|e| panic!("reading the {side} drain of {entry} failed: {e:#}"));
            assert_eq!(
                winner.as_deref(),
                Some(DRAIN_MARK),
                "the {side} drain move of {entry} does not carry the drain mark; node {node:?} \
                 now under {parent:?}, winner {last_move:?}, local peer {peer}"
            );
        }
        write_rescues(&doc, side, &rescues);
        moves.len() + rescues.len()
    }

    async fn rescue_on_a_reloaded_doc(&self, owner: bool) -> usize {
        let side = if owner { "owner" } else { "receiver" };
        let handle = if owner { &self.owner } else { &self.receiver };
        let live = Self::registry(handle, side)
            .store()
            .get_doc(DocScope::Global)
            .await
            .unwrap_or_else(|e| panic!("the {side} instance has no global Loro doc: {e:#}"));
        let saved = live
            .export_for_save(holon_loro::SaveExport::Snapshot)
            .unwrap_or_else(|e| panic!("the {side} save export: {e:#}"));
        let dir = tempfile::tempdir().expect("create the reload tempdir");
        let path = dir.path().join("global.loro");
        std::fs::write(&path, &saved.bytes)
            .unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
        let loaded = holon_loro::LoroDocument::load_snapshot_with_peer_id(
            &path,
            live.doc_id().to_string(),
            Some(live.peer_id()),
        )
        .unwrap_or_else(|e| panic!("load the {side} snapshot: {e:#}"));
        let rescues = loaded
            .with_read(|d| Ok(rescuable(d)))
            .unwrap_or_else(|e| panic!("reading the reloaded {side} doc failed: {e:#}"));
        write_rescues(&loaded, side, &rescues);
        // Two writers with one peer id would mint one op id twice.
        assert_eq!(
            oplog_vv(&live, side),
            saved.vv,
            "the live {side} wrote ops between the save and the import of the rescue"
        );
        let update = loaded
            .with_read(|d| Ok(d.export(loro::ExportMode::updates(&saved.vv))))
            .unwrap_or_else(|e| panic!("reading the reloaded {side} doc failed: {e:#}"))
            .unwrap_or_else(|e| panic!("export the reloaded {side} rescue: {e}"));
        for (name, h) in [("owner", &self.owner), ("receiver", &self.receiver)] {
            let doc = Self::registry(h, name)
                .store()
                .get_doc(DocScope::Global)
                .await
                .unwrap_or_else(|e| panic!("the {name} instance has no global Loro doc: {e:#}"));
            let before = oplog_vv(&doc, name);
            doc.apply_update_with_origin(holon_loro::WriteOrigin::SyncImport, &update)
                .unwrap_or_else(|e| panic!("the {name} import of the reloaded rescue: {e:#}"));
            assert!(
                rescues.is_empty() || oplog_vv(&doc, name) != before,
                "the {name} import of the reloaded {side} rescue added no op"
            );
        }
        rescues.len()
    }

    async fn reassert_unseen(&self, owner: bool) -> usize {
        let side = if owner { "owner" } else { "receiver" };
        let handle = if owner { &self.owner } else { &self.receiver };
        let doc = Self::registry(handle, side)
            .store()
            .get_doc(DocScope::Global)
            .await
            .unwrap_or_else(|e| panic!("the {side} instance has no global Loro doc: {e:#}"));
        let owed = doc
            .with_read(|d| Ok(owed_reasserts(d)))
            .unwrap_or_else(|e| panic!("reading the {side} instance's Loro doc failed: {e:#}"));
        let backend = self.loro_authority(owner).await;
        for (entry, node, what) in &owed {
            let uri = EntityUri::parse(entry).expect("a stable id parses");
            let armed = mark_commits(&doc, REASSERT_MARK);
            let stranded = doc
                .with_read(|d| {
                    Ok(d.get_tree(holon_loro::loro_backend::TREE_NAME)
                        .is_node_deleted(node))
                })
                .unwrap_or_else(|e| panic!("reading the {side} instance's Loro doc failed: {e:#}"))
                .unwrap_or_else(|e| panic!("is {node:?} deleted: {e}"));
            match what {
                // The backend addresses live nodes only; an entry under a
                // deleted carrier is deleted through the tree directly.
                UserOp::Delete if stranded => doc
                    .with_write(holon_loro::WriteOrigin::BlockOps, |txn| {
                        Ok(txn
                            .doc()
                            .get_tree(holon_loro::loro_backend::TREE_NAME)
                            .delete(*node)?)
                    })
                    .map(|()| {
                        assert_eq!(
                            doc.with_read(|d| Ok(winner_message(d, *node)))
                                .unwrap_or_else(|e| panic!(
                                    "reading the {side} instance's Loro doc failed: {e:#}"
                                ))
                                .as_deref(),
                            Some(REASSERT_MARK),
                            "the {side} re-assert of the delete of stranded {entry} does not \
                             carry the re-assert mark"
                        )
                    })
                    .unwrap_or_else(|e| {
                        panic!("the {side} re-assert of the delete of stranded {entry}: {e:#}")
                    }),
                UserOp::Move(parent) => holon_api::repository::CoreOperations::move_block(
                    &backend,
                    &uri,
                    EntityUri::parse(parent).expect("a stable id parses"),
                    None,
                )
                .await
                .unwrap_or_else(|e| panic!("the {side} re-assert of {entry} under {parent}: {e}")),
                UserOp::Delete => {
                    holon_api::repository::CoreOperations::delete_block(&backend, entry)
                        .await
                        .unwrap_or_else(|e| {
                            panic!("the {side} re-assert of the delete of {entry}: {e}")
                        })
                }
            }
            drop(armed);
            let again = doc
                .with_read(|d| Ok(owed_reasserts(d)))
                .expect("re-reading the doc");
            assert!(
                !again.iter().any(|(e, _, _)| e == entry),
                "the {side} re-assert of {entry} did not land as a system op that saw the user op"
            );
        }
        owed.len()
    }

    async fn live_stable_ids(&self, owner: bool) -> BTreeSet<String> {
        let side = if owner { "owner" } else { "receiver" };
        let handle = if owner { &self.owner } else { &self.receiver };
        Self::registry(handle, side)
            .store()
            .get_doc(DocScope::Global)
            .await
            .unwrap_or_else(|e| panic!("the {side} instance has no global Loro doc: {e:#}"))
            .with_read(|d| {
                Ok(holon_loro::loro_backend::build_tid_index(d)
                    .into_values()
                    .collect())
            })
            .unwrap_or_else(|e| panic!("reading the {side} instance's Loro doc failed: {e:#}"))
    }

    async fn stable_id_indexed(&self, owner: bool, id: &EntityUri) -> bool {
        let side = if owner { "owner" } else { "receiver" };
        let handle = if owner { &self.owner } else { &self.receiver };
        Self::registry(handle, side)
            .store()
            .get_doc(DocScope::Global)
            .await
            .unwrap_or_else(|e| panic!("the {side} instance has no global Loro doc: {e:#}"))
            .find_by_stable_id(id.id())
            .unwrap_or_else(|e| panic!("the {side} index lookup of {id}: {e:#}"))
            .is_some()
    }

    async fn conditions(&self, owner: bool) -> Vec<String> {
        let handle = if owner { &self.owner } else { &self.receiver };
        handle
            .frontend()
            .expect("both instances boot a frontend session")
            .degraded_bus()
            .expect("a Loro-backed session registers its condition bus")
            .current()
            .iter()
            .map(|c| format!("{c:?}"))
            .collect()
    }

    async fn view_engine_stops(&self, owner: bool) -> Vec<String> {
        let handle = if owner { &self.owner } else { &self.receiver };
        handle
            .frontend()
            .expect("both instances boot a frontend session")
            .degraded_bus()
            .expect("a Loro-backed session registers its condition bus")
            .current()
            .into_iter()
            .filter_map(|c| match c.reason {
                holon_conditions::ConditionKind::ViewEngineStopped(reason)
                    if c.subject == holon_conditions::condition_bus::VIEW_ENGINE_SUBJECT =>
                {
                    Some(reason)
                }
                _ => None,
            })
            .collect()
    }

    async fn settle_both(&self) {
        converge_handle(&self.owner, CONVERGE_BUDGET).await;
        converge_handle(&self.receiver, CONVERGE_BUDGET).await;
    }

    async fn org_render_pairs(
        &self,
        owner: bool,
        copies: &holon_pbt_core::capabilities::CopiesByFile,
    ) -> Vec<(String, String, String)> {
        use holon_pbt_core::capabilities::SutOrgRender;
        let handle = if owner { &self.owner } else { &self.receiver };
        handle
            .frontend()
            .expect("both instances boot a frontend session")
            .snapshot_org_render_pairs(copies)
            .await
    }
}

/// The caps this slice adds ON TOP of the wide owner map it boots through the
/// same production builder. Read by the non-vacuity guard as cap evidence that
/// the sharing transitions have a shipped home — the two-instance analog of
/// [`live_mcp_cap_ids`](super::live_mcp::live_mcp_cap_ids). Checked against the
/// real inserts by [`compose_two_instance`] itself, so it cannot over-claim.
pub fn two_instance_cap_ids() -> Vec<holon_pbt_core::composition::CapId> {
    use holon_pbt_core::composition::CapId;
    vec![
        CapId::of::<dyn SutTwoInstance>(),
        CapId::of::<dyn SutReceiverBackend>(),
        CapId::of::<dyn SutPairSides>(),
    ]
}

/// Reference machine over the SAME `E2ETransition` enum, restricted to the
/// alphabet this slice can drive (see the module docs for why it is narrow).
pub struct TwoInstanceMachine;

impl ReferenceStateMachine for TwoInstanceMachine {
    type State = ReferenceState;
    type Transition = E2ETransition;

    fn init_state() -> BoxedStrategy<Self::State> {
        // Always the widest headless wiring: a two-instance share over a
        // Loro-only draw would have no org/SQL projections to converge, i.e. no
        // receiver-side writeback to check.
        Just(wide_e2e_ref()).boxed()
    }

    fn transitions(state: &Self::State) -> BoxedStrategy<Self::Transition> {
        let mut arms: Vec<(u32, BoxedStrategy<E2ETransition>)> = Vec::new();
        macro_rules! offer {
            ($ty:ty) => {
                if let ::validated::Validated::Good(Some(arm)) =
                    ::holon_pbt_core::weighted_arm::<_, $ty, E2ETransition>(state, 1, |v| {
                        E2ETransition::from(v)
                    })
                {
                    arms.push(arm);
                }
            };
        }
        offer!(ShareContainer);
        offer!(SyncNow);
        offer!(CreateBlockUnderFocus);
        offer!(TypeChars);
        // The SECOND writer. Gated in its own generator on a delivered parent,
        // so it can only draw once the receiver provably holds something.
        offer!(ReceiverCreateBlock);
        // Fixed-id twins: gated with the second writer, because a reverse round
        // reds the open fixed-id boot collision
        // (`two_writer_alphabet_enabled`).
        if crate::pbt::sharing_state::two_writer_alphabet_enabled() {
            offer!(CreateFixedIdOffline);
            offer!(DeletePage);
        }
        // The per-page share and the receiver's move of its placement (the
        // Overlay proposal's increment 1). Exclusive with `ShareContainer`.
        offer!(SharePage);
        offer!(MovePlacedRoot);
        offer!(DeletePlacedRoot);
        offer!(UnsharePage);
        offer!(JoinPlacedRoot);
        offer!(DeletePlacementParent);
        offer!(DeletePlacementRecord);
        // An outside save of an org file, the shared page's included: the
        // owner ingests it and the next round carries it to the receiver.
        // Drawn only under `HOLON_PBT_WRITEBACK_FAULTS=1`.
        offer!(ExternalLineEdit);
        // `Nothing` has no preconditions, so `arms` is never empty and the
        // Union below cannot panic on a state where everything else is gated.
        offer!(Nothing);
        proptest::strategy::Union::new_weighted(arms).boxed()
    }

    fn preconditions(state: &Self::State, transition: &Self::Transition) -> bool {
        use holon_pbt_core::TransitionRef;
        transition.preconditions(state).is_good()
    }

    fn apply(mut state: Self::State, transition: &Self::Transition) -> Self::State {
        use holon_pbt_core::TransitionRef;
        transition.apply_to_ref(&mut state);
        state.end_transition(transition.variant_name());
        state
    }
}

/// The two-instance slice.
pub struct TwoInstanceE2E;

impl ComposedSlice for TwoInstanceE2E {
    type Transition = E2ETransition;
    type Machine = TwoInstanceMachine;
    type Handle = Arc<TwoInstanceHandle>;

    /// The two invariants this slice EXISTS to run. Unlike the keystone's
    /// derive-from-cap_set floor, this list is explicit: if either deselects,
    /// the slice proves nothing and must RED rather than pass.
    const REQUIRED_INVARIANTS: &'static [&'static str] = &[
        "inv-two-instance-convergence",
        "inv-boundary-respected",
        "inv-two-writer-peer-writes-land",
        "inv-share-mount-carries-page-identity",
        "inv-overlay-placement-local",
        // Engagement only. Capability-free, so it can never deselect, and
        // listing it proves nothing more than that the credential-isolation
        // invariant RUNS in this slice: no drawn transition reaches a keychain
        // operation, so this entry cannot catch a leak. What catches one is
        // `assert_no_machine_keychain_access` at the `share_subtree` seam in
        // `tests/two_instance_composed_pbt.rs`.
        "inv-no-machine-keychain-access",
    ];
    const SETTLE: Duration = SETTLE;
    const MULTI_THREAD: bool = true;

    fn disarm_write_churn(doc: EntityUri) -> E2ETransition {
        crate::pbt::transitions::DisarmWriteChurn { doc }.into()
    }

    /// Only the two sharing invariants are required. The rest of the catalog
    /// still RUNS (the owner arm is a full `compose_sut`), but a keystone
    /// invariant that legitimately deselects here must not fail this floor.
    fn required_invariants(_: &ReferenceState) -> Vec<InvariantId> {
        Self::REQUIRED_INVARIANTS
            .iter()
            .copied()
            .map(InvariantId)
            .collect()
    }

    async fn build(
        resolver: &IdResolver,
        ref_state: &ReferenceState,
    ) -> (CapMap, Arc<TwoInstanceHandle>, BTreeSet<EntityUri>) {
        boot_two_instances(resolver, ref_state).await
    }

    /// The owner's store partitioned by AUTHORSHIP: everything the owner's own
    /// peer never wrote. Two sources feed it — the receiver's disjoint seed,
    /// which a bidirectional round carries into the owner whether or not the
    /// receiver ever writes, and every `ReceiverCreateBlock`.
    ///
    /// The `inv-two-writer-peer-writes-land` oracle judges these blocks, so
    /// scoping them out of the owner-vs-oracle comparison narrows that
    /// comparison rather than putting a hole in it.
    /// The shared floor PLUS this slice's own two-writer oracle, once the
    /// two-writer alphabet is drawable. `REQUIRED_INVARIANTS` only proves the
    /// oracle is WIRED; with a second writer in the alphabet, a whole run that
    /// selects it on every tick and `Skipped`s it on every tick has checked
    /// nothing and must not read green.
    fn engagement_floor() -> Vec<&'static str> {
        let mut floor = crate::pbt::composed::harness::default_engagement_floor();
        if crate::pbt::sharing_state::two_writer_alphabet_enabled() {
            floor.push("inv-two-writer-peer-writes-land");
        }
        floor
    }

    async fn foreign_ids(handle: &Arc<TwoInstanceHandle>) -> BTreeSet<EntityUri> {
        handle.peer_authored_on_owner().await
    }

    /// Settle BOTH instances: a receiver whose CDC / org has not drained looks
    /// like a convergence failure that is really a read race.
    async fn settle_after_apply(handle: &Arc<TwoInstanceHandle>, _: &CapMap) {
        // `CONVERGE_BUDGET`, not the keystone's 150ms flat-sleep replacement: a
        // received blob has to clear the receiver's Loro import AND its whole
        // Loro→SQL→org projection chain, which is far slower than any
        // single-instance write. The loop still returns at the first quiet
        // floor, so a settled pair costs one poll.
        converge_handle(handle.owner(), CONVERGE_BUDGET).await;
        converge_handle(handle.receiver(), CONVERGE_BUDGET).await;
        // A page share syncs live, not by `SyncNow`: an owner edit of a
        // shared page reaches the receiver only once the share workers idle.
        handle.settle_shares().await;
        // What the share workers brought is still to be written to the files.
        converge_handle(handle.owner(), CONVERGE_BUDGET).await;
        converge_handle(handle.receiver(), CONVERGE_BUDGET).await;
        for (side, owner) in [("owner", true), ("receiver", false)] {
            let stops = handle.view_engine_stops(owner).await;
            assert!(
                stops.is_empty(),
                "{side}: the view engine stopped: {}",
                stops.join("; ")
            );
        }
    }

    fn invalidate_render_caches(handle: &Arc<TwoInstanceHandle>) {
        WideE2E::invalidate_render_caches(handle.owner());
        WideE2E::invalidate_render_caches(handle.receiver());
    }

    fn owed_probe(
        handle: &Arc<TwoInstanceHandle>,
    ) -> crate::pbt::invariants::fixed_point::OwedProbe {
        crate::pbt::invariants::fixed_point::owed_by_any(vec![
            crate::pbt::composed::wide_e2e::owed_probe_of(handle.owner()),
            crate::pbt::composed::wide_e2e::owed_probe_of(handle.receiver()),
        ])
    }

    async fn apply_transition(
        transition: &E2ETransition,
        ref_state: &ReferenceState,
        caps: &mut CapMap,
    ) {
        TransitionImpl::apply_to_sut(transition, ref_state, caps).await;
    }
}
