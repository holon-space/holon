//! Whole-store device pairing: a second device this user owns adopts the
//! owner's entire replication set.
//!
//! A pair is not a share. A share hands a THIRD party one subtree and mounts
//! it; a pair hands this user's own second device every registered container
//! and mounts nothing. The two reuse the same iroh wire and nothing else, so
//! they are separate operations — see [`crate::loro_share_backend`] for the
//! share side.
//!
//! Whole-store means iterating [`ContainerRegistry::replication_set`]. There is
//! no filter and no per-document predicate: a document that must stay
//! device-local (the UI layout) is excluded by never being registered, the same
//! by-construction exclusion the registry already gives `NonReplicated<T>`.
//!
//! ## Pairing a device that was already used on its own
//! A pair is an ADOPTION, not a merge. Two devices that each booted alone
//! minted their OWN node for every fixed id the app seeds (`block:journals`,
//! today's day block, the layout), so importing the owner's history over a
//! store that still holds this device's mintings leaves two live nodes under
//! each of those ids. So the receiver archives its documents, wipes its tree,
//! adopts the owner's history, and re-imports its own content as ordinary
//! creates through the shared [`BlockOrdering`] — keeping every uuid, and
//! hanging what it wrote under the OWNER's node wherever the two devices share
//! an id.
//!
//! ## Why there is no read-only pair
//! The iroh leg authorizes in [`crate::share_enrollment::acceptor_enroll`],
//! which proves possession of a `CapabilitySecret` and has no read/write
//! dimension; the read/write rule lives in `holon_sharing::acceptor::admit`,
//! which has no caller on this path. A read grant is therefore unenforceable
//! here, and [`PairCapability::Read`] is refused at the offer (D86) rather than
//! minted as an invite that silently grants write.

use anyhow::Context;
use anyhow::bail;
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use holon_api::EntityName;
use holon_api::OperationDescriptor;
use holon_api::StorageEntity;
use holon_api::Value;
use holon_api::sharing::Capabilities;
use holon_conditions::condition_bus::Condition;
use holon_conditions::condition_bus::ConditionBus;
use holon_conditions::condition_bus::ConditionKind;
use holon_core::MaybeSendSync;
use holon_core::OperationProvider;
use holon_core::OperationResult;
use holon_core::Result;
use holon_core::block_ordering::BlockCreateRequest;
use holon_core::block_ordering::BlockOrdering;
use serde::Deserialize;
use serde::Serialize;

use crate::container_registry::ContainerRegistry;
use crate::iroh_advertiser::ALPN_PREFIX;
use crate::iroh_advertiser::SharedRoster;
use crate::iroh_sync_adapter::create_endpoint;
use crate::iroh_sync_adapter::disclose_sync_refusal;
use crate::iroh_sync_adapter::make_alpn;
use crate::iroh_sync_adapter::sync_doc_initiate_enrolled;
use crate::loro_document_store::DocScope;
use crate::loro_document_store::LoroDocumentStore;
use crate::share_enrollment::CapabilitySecret;
use crate::share_enrollment::ExpiryTime;
use crate::share_enrollment::ShareRoster;
use crate::share_identity::IdentitySlot;
use crate::share_identity::ShareIdentity;
use crate::shared_tree::SharedTreeId;
use crate::ticket::Ticket;
use crate::write_origin::WriteOrigin;

/// The entity the pairing operations dispatch under.
pub const DEVICE_ENTITY: &str = "device";

/// How long a pairing invite admits new devices, in seconds.
const INVITE_TTL_SECS: i64 = 15 * 60;
/// Peers one invite may enroll. An invite is a bearer credential over the whole
/// store: one invite pairs the one device it was minted for, and a second
/// attempt is refused rather than silently adopting another device.
const INVITE_MAX_PEERS: usize = 1;
/// Tickets one invite may carry. A store's replication set is a handful of
/// containers; anything near this is a crafted invite, and every ticket becomes
/// an ALPN on the receiver's endpoint before a single one is validated.
const MAX_INVITE_CONTAINERS: usize = 64;

/// The page the bundled layout hangs under, seeded on every device at boot.
/// D77.b (a device-local layout document) takes the layout out of the
/// replicated store and retires this family.
const LAYOUT_ROOT: &str = holon_api::DEFAULT_DOC_BLOCK_ID;

/// The layout asset `holon-app`'s seed parses into the store.
const BUNDLED_LAYOUT: &str = include_str!("../../../assets/default/index.org");

/// The directory name of a copy of the owner's store, before its stamp.
const STAGING_PREFIX: &str = "staging-";

/// Every id the layout seed writes: `:ID:` on a heading, `:id` on a source
/// block. The asset authors all of them, so a block under [`LAYOUT_ROOT`] that
/// is not here is the user's.
fn bundled_layout_ids() -> impl Iterator<Item = String> {
    BUNDLED_LAYOUT.lines().filter_map(|line| {
        let line = line.trim();
        let bare = if let Some(rest) = line.strip_prefix(":ID:") {
            rest.trim()
        } else if line.starts_with("#+BEGIN_SRC") {
            line.split(":id ").nth(1)?.split_whitespace().next()?
        } else {
            return None;
        };
        Some(format!("block:{bare}"))
    })
}

/// The journals shell's fixed id. Seeded from the bundled `journals.org`, which
/// is where the id is authored — there is no constant to import.
const JOURNALS_BLOCK_ID: &str = "block:journals";

/// The journals shell and the query, render and rule blocks seeded alongside
/// it. A closed list, not a parent-closure: the auto-create rule mints day
/// blocks under `block:journals`, and what a user types into a day block hangs
/// under that.
const JOURNALS_MACHINERY: [&str; 5] = [
    JOURNALS_BLOCK_ID,
    "block:journals::src::0",
    "block:journals::render::0",
    "block:journals::auto-create",
    "block:journals::action::0",
];

/// What the paired device is invited to do. Recorded in the invite; see the
/// module docs for what currently enforces it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairCapability {
    Read,
    Write,
}

impl PairCapability {
    /// Parse the operation parameter. Unknown values are refused rather than
    /// defaulted — a typo must not silently downgrade or upgrade a device.
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw {
            "read" => Ok(Self::Read),
            "write" => Ok(Self::Write),
            other => bail!("capability must be `read` or `write`, got {other:?}"),
        }
    }
}

/// Why a pairing was refused. Every variant names what it found, so the user
/// can act on it without reading a log.
#[derive(Debug, thiserror::Error)]
pub enum PairingRefused {
    /// The receiver holds per-subtree shares. Their shared documents are
    /// outside the owner's replication set, so pairing would adopt the owner's
    /// store and silently drop them. Each share is named by the id the user
    /// knows it by: a shared page by the page, a shared block by its container.
    #[error(
        "this device holds {} share(s) and cannot be paired while it holds them. {} The shares: {}",
        shares.len(),
        holon_conditions::condition_detail::UNSHARING_DELETES,
        shares.join(", ")
    )]
    ReceiverHoldsMounts { shares: Vec<String> },

    /// A block this device wrote hangs under a parent that the owner's store
    /// does not hold and that this device did not write either — so the
    /// re-import has nowhere to put it. Refused rather than re-homed under an
    /// invented parent: guessing would move the user's content silently.
    #[error(
        "the re-import cannot place {} block(s) written on this device: their parent is neither \
         in the owner's store nor among the blocks being re-imported: {}",
        orphans.len(),
        preview(orphans)
    )]
    ReimportHasNoParent { orphans: Vec<String> },

    /// The pair left an id naming more than one live node — the CRDT-merge
    /// outcome the archive-and-re-import exists to prevent. Reported as a
    /// failure of the pair, because a store in that state serves two different
    /// blocks under one id to every reader downstream.
    #[error(
        "after pairing, {} block id(s) name more than one live node: {}",
        duplicates.len(),
        preview(duplicates)
    )]
    PairLeftDuplicateNodes { duplicates: Vec<String> },

    #[error(
        "read-only pairing is not available (D86): the pairing wire authorizes by capability \
         possession and cannot distinguish read from write, so a `read` invite would grant the \
         paired device full write access; pair with `write`"
    )]
    ReadOnlyPairingUnsupported,

    /// One offer at a time. A second one would advertise the same containers
    /// again, and the first offer's capabilities would then be live with no
    /// invite naming them and no way to withdraw them.
    #[error(
        "this device is already offering a pair over {containers} container(s); run \
         `device.pair_cancel` to withdraw that offer before making a new one"
    )]
    OfferAlreadyLive { containers: usize },

    #[error("this device is not offering a pair, so there is nothing to cancel")]
    NoLiveOffer,

    /// The owner trimmed its history, so it refuses the first changes this
    /// device keeps when it adopts the owner's document. Refused before the
    /// live store changes, so the pair never half succeeds.
    #[error(
        "the owner {owner} compacted its history and would refuse this device's edits, so the \
         pair is refused: {error}"
    )]
    OwnerTrimmedHistory { owner: String, error: String },

    /// Nothing is owed: no pairing marker, so no archive is waiting to be
    /// re-imported. Refused rather than reported as a no-op success, because
    /// the only reason to press retry is a banner that says work is owed.
    #[error(
        "this device owes no pairing re-import: there is no `{}` in its store, so no archived \
         content is waiting",
        crate::pairing_swap::MARKER_NAME
    )]
    NoDeferredReimport,

    /// The store is half adopted, so the archive has no whole store to go
    /// into. Only the next boot puts the owner's document in place again.
    #[error(
        "the join with {owner} did not finish; close Holon and start it again, which finishes it"
    )]
    ExchangeUnfinished { owner: String },

    /// This device already belongs to an owner. Adopting a second store would
    /// capture the first owner's content as "this device's own" and re-import
    /// it into the second owner's store, which replicates it there.
    #[error(
        "this device is already paired to {owner} (since {paired_at}) and cannot be paired again; \
         its pre-pair documents are in {archive}"
    )]
    AlreadyPaired {
        owner: String,
        paired_at: String,
        archive: String,
    },

    /// The invite advertises a container this device holds as a document but
    /// cannot fetch into a staging store: only the root container is a file in
    /// the store directory. A receiver reaches this state only by holding a
    /// mount, which [`PairingRefused::ReceiverHoldsMounts`] refuses first.
    #[error(
        "the invite advertises container `{container}`, which is not the store's root container; \
         pairing adopts the root container only"
    )]
    InviteHasNonRootContainer { container: String },

    /// The invite names a container this device has no document for.
    #[error(
        "the invite advertises container `{container}`, which this device has no document for; \
         pairing adopts a store, it cannot mint containers"
    )]
    InviteContainerUnknown { container: String },

    /// The invite was minted by this device. Adopting it would archive this
    /// device's store and re-import it into itself.
    #[error(
        "this invite was made by this device, which cannot pair with itself; paste the invite \
         the other device shows"
    )]
    OwnInvite,
    #[error("no copy of another device's store with the name {copy} waits for its exchange")]
    NoSuchCopy { copy: String },
}

/// The first few ids plus a count, so a refusal message stays readable on a
/// store with thousands of blocks.
fn preview(ids: &[String]) -> String {
    const SHOWN: usize = 10;
    if ids.len() <= SHOWN {
        return ids.join(", ");
    }
    format!(
        "{}, … and {} more",
        ids[..SHOWN].join(", "),
        ids.len() - SHOWN
    )
}

/// Property naming the id whose owner-side node this block's content diverged
/// from. Not `_`-prefixed: keys that are are erased on org write-back.
pub const CONFLICT_OF_PROPERTY: &str = "pairing_conflict_of";

/// The property an org ingest stores a block's `:ID:` under.
const ORG_ID_PROPERTY: &str = "ID";
const ORG_PROPERTIES: &str = "org_properties";

/// The query that lists this store's conflict copies, so a disclosure can hand
/// the user a way to reach the blocks it counted. Selects on the property, not
/// on the derived id, so it keeps finding them if `conflict_copy_id` changes.
pub fn conflict_copies_query() -> String {
    let key = CONFLICT_OF_PROPERTY;
    format!(
        "SELECT id, content FROM block \
         WHERE json_extract(properties, '$.{key}') IS NOT NULL"
    )
}

/// Where the pre-pair content of a diverged id is kept. Derived from the id, so
/// re-running the re-import after an interrupted pair finds its own copy
/// already there instead of minting a second one.
fn conflict_copy_id(id: &str) -> String {
    format!("{id}-before-pairing")
}

/// This device's version of a block the owner also holds, as a child of the
/// owner's node. The content is carried verbatim — a pair never edits what the
/// user wrote — and the id it diverged from is a property.
fn conflict_copy(snap: &holon_api::SnapshotBlock, id: &str) -> BlockCreateRequest {
    let mut block = snap.block.clone();
    block.id = holon_api::EntityUri::parse(&conflict_copy_id(id))
        .unwrap_or_else(|e| panic!("a conflict copy id derived from {id:?} is not a URI: {e}"));
    // The org `:ID:` carriers still name the original; kept, the copy would
    // write the original's id into its file.
    block.properties.remove(ORG_ID_PROPERTY);
    if let Some(drawer) = block.properties.get_mut(ORG_PROPERTIES) {
        let text = drawer.as_string().unwrap_or_else(|| {
            panic!("{id}: the {ORG_PROPERTIES} carrier is not text: {drawer:?}")
        });
        let mut json: serde_json::Map<String, serde_json::Value> = serde_json::from_str(text)
            .unwrap_or_else(|e| {
                panic!("{id}: the {ORG_PROPERTIES} carrier is not a JSON object: {e}")
            });
        json.remove(ORG_ID_PROPERTY);
        *drawer = holon_api::Value::String(serde_json::Value::Object(json).to_string());
    }
    let parent = snap.block.id.clone();
    let mut request = BlockCreateRequest::of(&block, &parent);
    request.properties.insert(
        CONFLICT_OF_PROPERTY.to_string(),
        holon_api::Value::String(id.to_string()),
    );
    request
}

/// What one re-import wrote, and what it could not.
#[derive(Debug, Default)]
struct Reimport {
    blocks: usize,
    /// Ids whose content differed from the owner's, kept as conflict copies.
    divergent: Vec<String>,
    /// Captured blocks left in the archive, each with the parent it wants.
    orphans: Vec<String>,
}

/// The creates one re-import owes the adopted store.
#[derive(Debug, Default)]
struct ReimportPlan {
    requests: Vec<BlockCreateRequest>,
    divergent: Vec<String>,
    /// Captured ids with no parent in the adopted store and none among
    /// `requests`, each rendered as `id (parent parent-id)`.
    orphans: Vec<String>,
}

/// Decide what re-importing `own` into a store that already holds `adopted`
/// writes.
///
/// One rule, applied uniformly: a captured id the adopted store ALREADY holds
/// is not re-created, and everything that hung under it hangs under the owner's
/// node of that id instead. That rule is the whole re-parent table — the
/// journals machinery, and a day block whose date the owner also has, are
/// simply ids the owner already holds; a day block the owner lacks is an id it
/// does not, and is re-created with its own id under `block:journals`. Nothing
/// is date-parsed and nothing is special-cased.
///
/// The root sentinel is a home like any block the adopted store holds: a
/// top-level page carries it as its stored parent, so it is re-imported as a
/// top-level page of the paired store.
///
/// A captured id whose parent is in neither place is reported as an orphan
/// rather than failing the plan, so what does have a home is written now and
/// only the rest waits in the archive (D94.a).
///
/// Nothing here reads a store, so re-running it over its own result plans
/// nothing: every id it wrote is then in `adopted`.
fn plan_reimport(
    own: &[(String, holon_api::SnapshotBlock)],
    adopted: &std::collections::HashMap<String, holon_api::SnapshotBlock>,
) -> ReimportPlan {
    let mut placed: std::collections::HashSet<String> = adopted.keys().cloned().collect();
    let mut plan = ReimportPlan::default();
    // `own` is parent-before-child already, but a parent whose own parent the
    // owner holds can precede a sibling subtree; grow to a fixed point rather
    // than assuming one pass reaches every leaf.
    loop {
        let before = plan.requests.len();
        for (id, snap) in own {
            if let Some(theirs) = adopted.get(id) {
                if theirs.block.content != snap.block.content
                    && !plan.divergent.contains(id)
                    && !adopted.contains_key(&conflict_copy_id(id))
                {
                    plan.divergent.push(id.clone());
                    plan.requests.push(conflict_copy(snap, id));
                }
                continue;
            }
            let parent_placed = snap.block.parent_id.is_no_parent()
                || placed.contains(snap.block.parent_id.as_str());
            if placed.contains(id) || !parent_placed {
                continue;
            }
            placed.insert(id.clone());
            plan.requests
                .push(BlockCreateRequest::of(&snap.block, &snap.block.parent_id));
        }
        if plan.requests.len() == before {
            break;
        }
    }

    plan.orphans = own
        .iter()
        .filter(|(id, _)| !placed.contains(id.as_str()))
        .map(|(id, snap)| format!("{id} (parent {})", snap.block.parent_id))
        .collect();
    plan
}

/// How an invite may be named in a log or a failure message. The invite itself
/// is a bearer credential over every container for its whole TTL, and its
/// tickets carry `CapabilitySecret`s in plaintext.
pub fn invite_fingerprint(invite: &str) -> String {
    let digest = blake3::hash(invite.as_bytes()).to_hex();
    format!("invite {} bytes, blake3 {}", invite.len(), &digest[..16])
}

/// One container's dial coordinates plus the capability the pair is granted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairingInvite {
    pub v: u32,
    pub capability: PairCapability,
    /// One ticket per container in the owner's replication set.
    pub containers: Vec<Ticket>,
}

/// Bumped when the shape changes; a mismatched invite is refused on decode.
pub const INVITE_VERSION: u32 = 1;

impl PairingInvite {
    pub fn encode(&self) -> anyhow::Result<String> {
        let json = serde_json::to_vec(self).context("serialize pairing invite")?;
        Ok(URL_SAFE_NO_PAD.encode(json))
    }

    pub fn decode(s: &str) -> anyhow::Result<Self> {
        let bytes = URL_SAFE_NO_PAD
            .decode(s.trim())
            .context("pairing invite is not valid base64 (url-safe, no padding)")?;
        let invite: Self =
            serde_json::from_slice(&bytes).context("pairing invite JSON did not match schema")?;
        if invite.v != INVITE_VERSION {
            bail!(
                "unsupported pairing invite version {} (this build supports v{})",
                invite.v,
                INVITE_VERSION
            );
        }
        if invite.containers.is_empty() {
            bail!("pairing invite advertises no containers — there is nothing to adopt");
        }
        if invite.containers.len() > MAX_INVITE_CONTAINERS {
            bail!(
                "pairing invite advertises {} containers, more than the {MAX_INVITE_CONTAINERS} a \
                 store can hold",
                invite.containers.len()
            );
        }
        Ok(invite)
    }
}

/// Operations for pairing a second device onto this user's whole store.
#[holon_macros::operations_trait]
#[async_trait]
pub trait DevicePairingOperations<T>: MaybeSendSync
where
    T: MaybeSendSync + 'static,
{
    /// Advertise every container in this device's replication set and return a
    /// base64 pairing invite via `OperationResult::response` under `invite`.
    ///
    /// `capability` is `"read"` or `"write"`; `"read"` is refused (see the
    /// module docs). Refuses while another offer is live.
    #[holon_macros::affects("parent_id")]
    async fn pair_offer(&self, capability: String) -> Result<OperationResult>;

    /// Withdraw the live offer: stop advertising its containers and drop the
    /// rosters, so its invite no longer enrolls anyone. The only revocation an
    /// offer has before its TTL.
    #[holon_macros::affects("parent_id")]
    async fn pair_cancel(&self) -> Result<OperationResult>;

    /// The last step of a join: replace this device's store with the complete
    /// copy named `copy`, and import its own content again. Only the join that
    /// made the copy calls it, as an operation that runs alone, so it reads
    /// what this device holds at that moment.
    #[holon_macros::affects("parent_id")]
    async fn pair_exchange(&self, copy: String) -> Result<OperationResult>;

    /// Re-attempt the re-import a boot deferred, and clear the marker when it
    /// completes. The action behind the deferred-re-import banner: it is worth
    /// pressing once the block the archived content hung under is back in the
    /// store. Refuses when the store owes no re-import, and refuses by name
    /// when the same blocks still have nowhere to go.
    #[holon_macros::affects("parent_id")]
    async fn pair_retry_reimport(&self) -> Result<OperationResult>;
}

/// The join of another device. Its copy runs beside the engine, so these
/// operations only start and stop it.
#[holon_macros::operations_trait]
#[async_trait]
pub trait DeviceJoinOperations<T>: MaybeSendSync
where
    T: MaybeSendSync + 'static,
{
    /// Start to adopt the store that the invite advertises, and return the
    /// number of the join. The join refuses a device that holds mounts or is
    /// paired, and an invite of this device. A store with content is not
    /// refused: it is archived, and its content is imported again.
    #[holon_macros::affects("parent_id")]
    async fn pair_with_owner(&self, invite: holon_api::Secret<String>) -> Result<OperationResult>;

    /// End the copy of the join that runs. Refused from the start of its
    /// exchange on.
    #[holon_macros::affects("parent_id")]
    async fn pair_cancel_join(&self) -> Result<OperationResult>;
}

/// What one `pair_offer` put on the wire, held so `pair_cancel` can take it all
/// back. The rosters are kept alive because `start_share_gated` binds a roster
/// at advertise time: dropping one would leave an advertised container nobody
/// can enroll into.
struct LiveOffer {
    containers: Vec<String>,
    rosters: Vec<SharedRoster>,
}

/// A complete copy of the owner's store, with what the exchange needs of the
/// invite. The invite itself is a credential and stays out.
pub struct OwnerCopy {
    /// Names the copy, its staging directory and the archive of the exchange.
    stamp: String,
    staging: std::path::PathBuf,
    doc: std::sync::Arc<crate::LoroDocument>,
    versions: crate::peer_versions::PeerVersions,
    owner: String,
    containers: Vec<String>,
}

impl OwnerCopy {
    pub fn stamp(&self) -> &str {
        &self.stamp
    }
}

/// The pairing operations' production home.
pub struct DevicePairing {
    store: LoroDocumentStore,
    identity: std::sync::Arc<IdentitySlot>,
    offer: tokio::sync::Mutex<Option<LiveOffer>>,
    /// The session's one block ordering. A second one would be a writer that
    /// does not see the Loro document.
    ordering: std::sync::Arc<dyn BlockOrdering>,
    projection: std::sync::Arc<dyn holon_core::DownstreamProjection>,
    /// `None` where the composition registered none — a session with no vault
    /// root, which therefore holds no read-only-format document either.
    write_tier: Option<std::sync::Arc<dyn holon_core::WriteTierAuthority>>,
    bus: std::sync::Arc<ConditionBus>,
    /// The copy that waits for its exchange, and who hears the answer.
    handed: std::sync::Mutex<Option<(OwnerCopy, tokio::sync::oneshot::Sender<Value>)>>,
    #[cfg(feature = "test-helpers")]
    swap_hold: std::sync::Mutex<Option<SwapHold>>,
}

/// The places of an exchange that a test can stop it at, in their order.
#[cfg(feature = "test-helpers")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwapPlace {
    /// The marker is written, and the store is as it was.
    Marked,
    /// The backup is made, and the live document still holds the old blocks.
    Saved,
    /// The live document is empty.
    Wiped,
    /// The live document holds the owner's blocks only.
    Adopted,
    /// It is known which own blocks are missing, and none is written yet.
    Planned,
    /// The own text is back, and the file of the store does not hold it yet.
    Reimported,
    /// The pairing is recorded, and the marker is still there.
    Recorded,
}

#[cfg(feature = "test-helpers")]
impl SwapPlace {
    pub const ALL: [Self; 7] = [
        Self::Marked,
        Self::Saved,
        Self::Wiped,
        Self::Adopted,
        Self::Planned,
        Self::Reimported,
        Self::Recorded,
    ];
}

/// Tells a test that the exchange is at the place, and waits for the test to go
/// on.
#[cfg(feature = "test-helpers")]
type SwapHold = (
    SwapPlace,
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

#[cfg(feature = "test-helpers")]
fn swap_hold(
    place: SwapPlace,
) -> (
    SwapHold,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (arrived, reached) = tokio::sync::oneshot::channel();
    let (go_on, released) = tokio::sync::oneshot::channel();
    ((place, arrived, released), reached, go_on)
}

/// Taken by the next [`DevicePairing::new`]: a boot finishes an interrupted
/// exchange before a test can reach its `DevicePairing`.
#[cfg(feature = "test-helpers")]
static NEXT_BOOT_HOLD: std::sync::Mutex<Option<SwapHold>> = std::sync::Mutex::new(None);

/// [`DevicePairing::hold_next_swap`] for the exchange that the next boot
/// finishes. Its places are `Planned`, `Reimported` and `Recorded`.
#[cfg(feature = "test-helpers")]
pub fn hold_next_boot(
    place: SwapPlace,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (hold, reached, go_on) = swap_hold(place);
    *NEXT_BOOT_HOLD.lock().unwrap() = Some(hold);
    (reached, go_on)
}

impl DevicePairing {
    pub fn new(
        store: LoroDocumentStore,
        identity: std::sync::Arc<IdentitySlot>,
        ordering: std::sync::Arc<dyn BlockOrdering>,
        projection: std::sync::Arc<dyn holon_core::DownstreamProjection>,
        write_tier: Option<std::sync::Arc<dyn holon_core::WriteTierAuthority>>,
        bus: std::sync::Arc<ConditionBus>,
    ) -> Self {
        Self {
            store,
            identity,
            offer: tokio::sync::Mutex::new(None),
            ordering,
            projection,
            write_tier,
            bus,
            handed: Default::default(),
            #[cfg(feature = "test-helpers")]
            swap_hold: std::sync::Mutex::new(NEXT_BOOT_HOLD.lock().unwrap().take()),
        }
    }

    /// Stops the next exchange at `place`: the receiver hears that it is there,
    /// the sender lets it go on.
    #[cfg(feature = "test-helpers")]
    pub fn hold_next_swap(
        &self,
        place: SwapPlace,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (hold, reached, go_on) = swap_hold(place);
        *self.swap_hold.lock().unwrap() = Some(hold);
        (reached, go_on)
    }

    #[cfg(feature = "test-helpers")]
    async fn at_place(&self, place: SwapPlace) {
        let hold = self
            .swap_hold
            .lock()
            .unwrap()
            .take_if(|(at, ..)| *at == place);
        if let Some((_, arrived, released)) = hold {
            arrived.send(()).expect("the test waits for the place");
            released.await.expect("the test lets the exchange go on");
        }
    }

    /// Drive the SQL projection to the tree's current state.
    ///
    /// Called BETWEEN the wipe and the adoption, and again after the re-import,
    /// so each of the three steps reaches SQL as its own batch. Interleaved,
    /// they do not survive the trip: the wipe's delete of `block:journals` and
    /// the adoption's re-create of the same stable id land in one batch as a
    /// bare delete of a row the batch's own creates still parent to, and the
    /// deferred foreign key rejects the whole commit.
    async fn flush_projection(&self, stage: &str) -> anyhow::Result<()> {
        // A pass that withholds FK-ungrounded ops still owes them to SQL, and
        // only another pass can pay. Bounded, so a projection that can never
        // ground its ops reports that instead of spinning.
        const PASSES: usize = 8;
        for _ in 0..PASSES {
            let pass = self.projection.flush().await.map_err(|e| {
                anyhow::anyhow!("projecting the {stage} of this pair into SQL: {e}")
            })?;
            if pass.withheld() == 0 {
                return Ok(());
            }
        }
        bail!(
            "the {stage} of this pair did not reach SQL in {PASSES} projection passes; the block              store the UI reads is behind the store this device adopted"
        )
    }

    /// Stop advertising `containers`, returning the ones that could not be
    /// stopped. A container that stays advertised holds a live capability with
    /// no way left to withdraw it, so the caller must surface the list.
    async fn stop_advertising(
        &self,
        identity: &ShareIdentity,
        containers: &[String],
    ) -> Vec<String> {
        let mut stranded = Vec::new();
        for id in containers {
            if let Err(e) = identity.advertiser().drop_share(id).await {
                stranded.push(format!("{id} ({e:#})"));
            }
        }
        stranded
    }

    /// This device's identity; every pairing op that reaches the network
    /// needs it.
    fn identity(&self) -> anyhow::Result<std::sync::Arc<ShareIdentity>> {
        Ok(self.identity.require()?)
    }

    fn registry(&self) -> ContainerRegistry {
        ContainerRegistry::new(self.store.clone())
    }

    /// Every share's handle, read off the global tree's mount nodes — the same
    /// walk `rehydrate_shared_trees` does, which is the authoritative one. The
    /// handle is what `tree.unshare` takes: a shared page's own id, else the
    /// mount's container row.
    async fn mounted_share_ids(&self) -> anyhow::Result<Vec<String>> {
        let doc = self.store.get_doc(DocScope::Global).await?;
        doc.with_read(|d| {
            let tree = d.get_tree(crate::loro_backend::TREE_NAME);
            let by_tid = crate::loro_backend::build_tid_index(d);
            let mut out: Vec<String> = tree
                .get_nodes(false)
                .into_iter()
                .filter(|node| crate::shared_tree::is_mount_node(&tree, node.id))
                .filter_map(|node| {
                    match crate::shared_tree::scan_mount_info(&tree, node.id)
                        .and_then(|info| info.placed_page())
                    {
                        Some(page) => Some(page.to_string()),
                        None => by_tid.get(&node.id).cloned(),
                    }
                })
                .collect();
            out.sort();
            Ok(out)
        })
    }

    /// Every live block that is NOT app-seeded — this device's own content,
    /// captured whole so the re-import can rebuild it.
    ///
    /// Both devices seed the same fixed-id families at boot, so a device's own
    /// content is what is left after removing them. App-seeded means exactly
    /// one of: [`LAYOUT_ROOT`] or one of the [`bundled_layout_ids`]; one of the
    /// [`JOURNALS_MACHINERY`] ids; or a journal day block with no children. A
    /// note typed into a day block, and a page created under the layout root,
    /// are the user's.
    ///
    /// Returned in PARENT-BEFORE-CHILD order, siblings by their stored sort
    /// key, because that is the order [`BlockOrdering::create_in_tree_batch`]
    /// creates in and the order sibling positions come out in.
    ///
    /// Read from `doc` rather than from the live store: after the swap the live
    /// store is the owner's, and the content to re-import is in the archived
    /// document.
    fn own_content(
        doc: &crate::LoroDocument,
    ) -> anyhow::Result<Vec<(String, holon_api::SnapshotBlock)>> {
        doc.with_read(|d| {
            let blocks = crate::loro_backend::snapshot_blocks_from_doc(d);

            let mut seeded: std::collections::HashSet<String> =
                std::iter::once(LAYOUT_ROOT.to_string())
                    .chain(bundled_layout_ids())
                    .chain(JOURNALS_MACHINERY.iter().map(|id| (*id).to_string()))
                    .collect();

            let parents: std::collections::HashSet<&str> = blocks
                .values()
                .map(|snap| snap.block.parent_id.as_str())
                .collect();
            let empty_days: Vec<String> = blocks
                .iter()
                .filter(|(id, snap)| {
                    snap.block.parent_id.as_str() == JOURNALS_BLOCK_ID
                        && !seeded.contains(id.as_str())
                        && !parents.contains(id.as_str())
                })
                .map(|(id, _)| id.clone())
                .collect();
            seeded.extend(empty_days);

            let mut own: Vec<(String, holon_api::SnapshotBlock)> = blocks
                .into_iter()
                .filter(|(id, _)| !seeded.contains(id))
                .collect();
            own.sort_by(|(a_id, a), (b_id, b)| {
                (&a.block.parent_id, &a.sort_key, a_id).cmp(&(
                    &b.block.parent_id,
                    &b.sort_key,
                    b_id,
                ))
            });
            Ok(own)
        })
    }

    /// Fetch the owner's global document into `<store>/staging-<stamp>/`,
    /// returning that directory.
    ///
    /// Nothing this device holds is touched: the dial imports into a document
    /// the staging store owns, and the staging store is written to its own
    /// directory. A failure here — an unreachable owner, a refused enrollment,
    /// a stale invite — leaves the device exactly as it was.
    async fn stage_owner_documents(&self, invite: &PairingInvite) -> anyhow::Result<OwnerCopy> {
        let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ").to_string();
        let dir = self
            .store
            .storage_dir()
            .join(format!("{STAGING_PREFIX}{stamp}"));
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating the pairing staging directory {}", dir.display()))?;

        // A bare document, not one the store hands out: the owner's history is
        // replayed into the live document afterwards, and a staged document
        // that had initialized its own schema would replay a third peer's
        // `enable_fractional_index` and `_meta` writes alongside it. Its own
        // peer id for the same reason — two documents minting different ops
        // under one peer id put two histories at the same coordinates.
        let staged = std::sync::Arc::new(crate::LoroDocument::new_with_peer_id(
            crate::loro_document_store::GLOBAL_DOC_ID.to_string(),
            Some(rand::random::<u64>()),
        )?);

        // One endpoint for the whole pair: the acceptor's roster pins peers by
        // QUIC fingerprint, so an endpoint per container would enroll a new
        // "device" for each and exhaust the peer cap.
        let alpns = invite
            .containers
            .iter()
            .map(|t| t.alpn.as_bytes().to_vec())
            .collect();
        let endpoint = create_endpoint(alpns)
            .await
            .context("creating this device's iroh endpoint for pairing")?;
        // Under this device's id, so the owner records it as a paired device
        // that holds none of the owner's history yet.
        let versions =
            crate::peer_versions::PeerVersions::in_memory(self.store.peer_versions()?.device());

        for ticket in &invite.containers {
            // ALLOW(loro_doc_escape): the iroh sync adapter owns the document
            // for the length of the dial and imports on its own thread.
            let doc = staged.doc();
            sync_doc_initiate_enrolled(
                &endpoint,
                &doc,
                ticket.alpn.as_bytes(),
                ticket.addr.clone(),
                &ticket.capability,
                ticket.shared_tree_id.as_str(),
                // Whole-store pairing adopts the OWNER's document, so the
                // owner authors into the staging doc we just built for it
                // (D72.a: an own device is a full writer).
                Capabilities::read_write(),
                Some(&versions),
            )
            .await
            .inspect_err(|e| {
                disclose_sync_refusal(&self.bus, DEVICE_ENTITY, e);
            })
            .with_context(|| format!("pairing dial of container `{}`", ticket.shared_tree_id))?;
        }

        staged
            .save_to_file(&crate::pairing_swap::global_snapshot(&dir))
            .context("writing the owner's document to the pairing staging directory")?;
        Ok(OwnerCopy {
            stamp,
            staging: dir,
            doc: staged,
            versions,
            owner: owner_endpoint(invite),
            containers: invite
                .containers
                .iter()
                .map(|t| t.shared_tree_id.to_string())
                .collect(),
        })
    }

    /// Copies the owner's store beside this device's own, which stays as it is.
    /// A drop of the future ends the copy.
    pub async fn copy_from_owner(
        &self,
        invite: holon_api::Secret<String>,
    ) -> anyhow::Result<OwnerCopy> {
        self.identity()?;
        // The outer context names the error kind; the inner serde/base64 error
        // can quote the input.
        let invite =
            PairingInvite::decode(invite.expose()).map_err(|e| anyhow::anyhow!("invite: {e}"))?;
        self.refuse_unpairable(&invite).await?;
        self.stage_owner_documents(&invite).await
    }

    /// Leaves `copy` for [`DevicePairingOperations::pair_exchange`]. The
    /// receiver hears the answer of that exchange.
    pub fn hand_over(&self, copy: OwnerCopy) -> tokio::sync::oneshot::Receiver<Value> {
        let (answer, answered) = tokio::sync::oneshot::channel();
        *self.handed.lock().unwrap() = Some((copy, answer));
        answered
    }

    /// Removes every copy but the one that an exchange has begun to put in
    /// place: the next start finishes that one.
    pub fn discard_copies(&self) -> anyhow::Result<()> {
        self.handed.lock().unwrap().take();
        let store_dir = self.store.storage_dir();
        let begun = crate::pairing_swap::read_marker(store_dir)?.map(|marker| marker.staging);
        for entry in std::fs::read_dir(store_dir)
            .with_context(|| format!("listing {}", store_dir.display()))?
        {
            let path = entry?.path();
            let is_copy = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(STAGING_PREFIX));
            if is_copy && begun.as_ref() != Some(&path) {
                std::fs::remove_dir_all(&path)
                    .with_context(|| format!("removing the copy {}", path.display()))?;
            }
        }
        Ok(())
    }

    /// Refuse the pair when the owner would refuse this device's edits. The
    /// adoption keeps this device's own first changes, and an owner that
    /// trimmed its history refuses them (they share no history with it).
    async fn refuse_trimmed_owner(&self, copy: &OwnerCopy) -> anyhow::Result<()> {
        let own = self.store.get_doc(DocScope::Global).await?.with_read(|d| {
            d.export(loro::ExportMode::all_updates())
                .map_err(|e| anyhow::anyhow!("exporting this device's history: {e}"))
        })?;
        let refusal = copy.doc.with_read(|owner_doc| {
            if !owner_doc.is_shallow() {
                return Ok(None);
            }
            Ok(owner_doc.fork().import(&own).err().map(|e| e.to_string()))
        })?;
        let Some(error) = refusal else {
            return Ok(());
        };
        let owner = copy.owner.clone();
        self.bus.emit(Condition {
            subject: DEVICE_ENTITY.to_string(),
            reason: ConditionKind::PeerUpdateRefused {
                peer: owner.clone(),
                error: error.clone(),
            },
        });
        Err(PairingRefused::OwnerTrimmedHistory { owner, error }.into())
    }

    /// Empty the live global document and replay the owner's history into it.
    ///
    /// The live `LoroDocument` is shared with every writer this process built,
    /// so the adoption changes what it holds instead of handing out a new one.
    /// The owner's history arrives as UPDATES, the form the dial delivers:
    /// importing a snapshot over the wipe's tombstones leaves nodes whose
    /// parent no longer lists them.
    async fn adopt_staged_document(&self, staged: &crate::LoroDocument) -> anyhow::Result<()> {
        let updates = staged.with_read(|d| {
            d.export(loro::ExportMode::all_updates())
                .map_err(|e| anyhow::anyhow!("exporting the owner's history: {e}"))
        })?;
        self.wipe_global_tree().await?;
        self.flush_projection("wipe").await?;
        #[cfg(feature = "test-helpers")]
        self.at_place(SwapPlace::Wiped).await;

        let doc = self.store.get_doc(DocScope::Global).await?;
        doc.with_write(WriteOrigin::DevicePairing, |txn| {
            txn.import(&updates)
                .map_err(|e| anyhow::anyhow!("importing the owner's history: {e}"))?;
            Ok(())
        })?;
        self.flush_projection("adopted store").await
    }

    /// Delete every live node from the global tree, so the owner's history
    /// lands in an empty one.
    ///
    /// This is what makes the pair an ADOPTION rather than a CRDT merge: both
    /// devices minted their own node for `block:journals` and for today's day
    /// block, and importing the owner's history over a tree that still holds
    /// this device's mintings leaves two live nodes under each of those ids.
    /// The nodes deleted here were captured by [`Self::own_content`] first and
    /// are re-created afterwards under the owner's ids.
    async fn wipe_global_tree(&self) -> anyhow::Result<()> {
        let doc = self.store.get_doc(DocScope::Global).await?;
        doc.with_write(WriteOrigin::DevicePairing, |txn| {
            let tree = txn.get_tree(crate::loro_backend::TREE_NAME);
            // Deepest first, and EVERY node explicitly. Deleting a root deletes
            // its subtree in the tree, but the downstream projection retracts
            // by the ids the delete NAMES: an implicit subtree delete leaves
            // the children's SQL rows behind, parented to a row that is gone.
            let mut depth: Vec<(usize, loro::TreeID)> = Vec::new();
            for node in tree.get_nodes(false) {
                if matches!(
                    node.parent,
                    loro::TreeParentId::Deleted | loro::TreeParentId::Unexist
                ) {
                    continue;
                }
                let mut d = 0usize;
                let mut at = node.id;
                while let Some(loro::TreeParentId::Node(parent)) = tree.parent(at) {
                    d += 1;
                    at = parent;
                }
                depth.push((d, node.id));
            }
            if let Some((_, mount)) = depth
                .iter()
                .find(|(_, id)| crate::shared_tree::is_mount_node(&tree, *id))
            {
                anyhow::bail!(
                    "the pre-pair tree holds the share mount {mount:?}, which pairing refuses \
                     before it wipes; wiping it would remove the share without its exit"
                );
            }
            depth.sort_by_key(|a| std::cmp::Reverse(a.0));
            for (_, id) in depth {
                tree.delete(id)
                    .with_context(|| format!("wiping pre-pair tree node {id:?}"))?;
            }
            Ok(())
        })
    }

    /// Every live block in the global tree, by stable id.
    async fn live_blocks(
        &self,
    ) -> anyhow::Result<std::collections::HashMap<String, holon_api::SnapshotBlock>> {
        let doc = self.store.get_doc(DocScope::Global).await?;
        doc.with_read(|d| Ok(crate::loro_backend::snapshot_blocks_from_doc(d)))
    }

    /// Write [`plan_reimport`]'s creates through the shared [`BlockOrdering`] —
    /// the same seam org ingest uses — so the re-imported blocks reach the
    /// projection and the SQL block store like any other create, and keep their
    /// uuids ([`BlockCreateRequest`] carries the id verbatim).
    async fn reimport(
        &self,
        own: &[(String, holon_api::SnapshotBlock)],
    ) -> anyhow::Result<Reimport> {
        let plan = plan_reimport(own, &self.live_blocks().await?);
        #[cfg(feature = "test-helpers")]
        self.at_place(SwapPlace::Planned).await;
        if !plan.requests.is_empty() {
            self.adopt_into_read_only_homes(&plan.requests).await?;
            self.ordering
                .create_in_tree_batch(&plan.requests)
                .await
                .map_err(|e| {
                    anyhow::anyhow!("re-importing this device's content after pairing: {e}")
                })?;
        }
        Ok(Reimport {
            blocks: plan.requests.len(),
            divergent: plan.divergent,
            orphans: plan.orphans,
        })
    }

    /// The write-tier decision for the blocks this re-import is about to
    /// write — the third seam that turns a remote fact into a local row.
    ///
    /// The re-import writes through [`BlockOrdering`], never the operation
    /// dispatcher, so the dispatcher's gate never sees it. A block the archive
    /// hung under a document homed in a read-only format must earn that
    /// document's refusal here, or the pair leaves this device holding text
    /// that is editable and that no writer can ever put into the authoritative
    /// file.
    ///
    /// Asked BEFORE the creates, so no window exists in which the rows are
    /// live and editable. Requests are parent-before-child, so a chain of them
    /// adopts as a chain: [`ReadOnlyDocuments::adopt`] reads the bindings its
    /// earlier calls made.
    async fn adopt_into_read_only_homes(
        &self,
        requests: &[BlockCreateRequest],
    ) -> anyhow::Result<()> {
        let Some(authority) = &self.write_tier else {
            return Ok(());
        };
        if !authority.any_read_only_documents() {
            return Ok(());
        }
        for request in requests {
            let adopted = authority
                .adopt_sync_import(request.id.as_str(), request.parent_id.as_str())
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "write-tier adoption of the re-imported block {}: {e}",
                        request.id
                    )
                })?;
            if adopted {
                tracing::warn!(
                    block = %request.id,
                    parent = %request.parent_id,
                    "[DevicePairing] the pairing re-import placed a block under a \
                     read-only-homed document. It is stored and it is uneditable: no writer can \
                     ever put it into the authoritative file."
                );
            }
        }
        Ok(())
    }

    /// Fail loud when an id names more than one live node.
    ///
    /// The pair's postcondition, checked where a merge could have produced the
    /// state rather than left for a reader downstream to trip over: an id with
    /// two live nodes serves two different blocks to everything that resolves
    /// by id.
    async fn assert_one_node_per_id(&self) -> anyhow::Result<()> {
        let doc = self.store.get_doc(DocScope::Global).await?;
        let duplicates: Vec<String> = doc.with_read(|d| {
            let mut counts: std::collections::BTreeMap<String, usize> = Default::default();
            for id in crate::loro_backend::build_tid_index(d).into_values() {
                *counts.entry(id).or_default() += 1;
            }
            Ok(counts
                .into_iter()
                .filter(|(_, n)| *n > 1)
                .map(|(id, n)| format!("{id} ×{n}"))
                .collect())
        })?;
        if duplicates.is_empty() {
            return Ok(());
        }
        Err(PairingRefused::PairLeftDuplicateNodes { duplicates }.into())
    }

    /// Every reason this device cannot adopt this invite, decided before the
    /// store is touched and before any dial.
    async fn refuse_unpairable(&self, invite: &PairingInvite) -> anyhow::Result<()> {
        self.refuse_present_state().await?;
        let set = self.registry().replication_set().await?;
        for ticket in &invite.containers {
            if !set.iter().any(|c| c.id == ticket.shared_tree_id.as_str()) {
                return Err(PairingRefused::InviteContainerUnknown {
                    container: ticket.shared_tree_id.to_string(),
                }
                .into());
            }
            if ticket.shared_tree_id != SharedTreeId::root() {
                return Err(PairingRefused::InviteHasNonRootContainer {
                    container: ticket.shared_tree_id.to_string(),
                }
                .into());
            }
        }
        let own = self.identity()?.public();
        if invite.containers.iter().any(|t| t.addr.id == own) {
            return Err(PairingRefused::OwnInvite.into());
        }
        Ok(())
    }

    /// Refuse pairing for what this device holds now. It can change while the
    /// copy runs, so the exchange asks again.
    async fn refuse_present_state(&self) -> anyhow::Result<()> {
        self.refuse_holding_mounts().await?;
        if let Some(record) = crate::pairing_swap::read_record(self.store.storage_dir())? {
            return Err(PairingRefused::AlreadyPaired {
                owner: record.owner,
                paired_at: record.paired_at,
                archive: record.archive.display().to_string(),
            }
            .into());
        }
        Ok(())
    }

    /// Refuse pairing while this device holds a share: the wipe of its tree
    /// would remove the share's mount without the share's exit.
    async fn refuse_holding_mounts(&self) -> anyhow::Result<()> {
        let shares = self.mounted_share_ids().await?;
        if !shares.is_empty() {
            return Err(PairingRefused::ReceiverHoldsMounts { shares }.into());
        }
        Ok(())
    }

    /// Replaces this device's store with `copy`. Everything it needs to know of
    /// this device it reads here, after the last edit beside the copy.
    async fn exchange(&self, copy: OwnerCopy) -> anyhow::Result<Value> {
        self.refuse_present_state().await?;
        self.refuse_trimmed_owner(&copy).await?;

        // From here the live store changes. A process killed at any point
        // before the marker goes is finished by `complete_interrupted_swap` and
        // `complete_interrupted_pairing` at the next boot.
        let store_dir = self.store.storage_dir().to_path_buf();
        let marker = crate::pairing_swap::PairingMarker {
            archive: store_dir.join("archive").join(&copy.stamp),
            staging: copy.staging.clone(),
            owner: copy.owner.clone(),
            started_at: copy.stamp.clone(),
        };
        crate::pairing_swap::write_marker(&store_dir, &marker)?;
        self.adopt(copy, marker).await.context(
            "the join began to replace this device's store and did not finish; close Holon and \
             start it again, which finishes the join or undoes it. Text that you type before that \
             can be lost",
        )
    }

    async fn adopt(
        &self,
        copy: OwnerCopy,
        marker: crate::pairing_swap::PairingMarker,
    ) -> anyhow::Result<Value> {
        let store_dir = self.store.storage_dir().to_path_buf();
        #[cfg(feature = "test-helpers")]
        self.at_place(SwapPlace::Marked).await;

        self.store
            .replace_global_files(|dir| {
                crate::pairing_swap::archive_global(dir, &copy.stamp)?;
                crate::pairing_swap::place_staged(dir, &marker.staging)
            })
            .await
            .context("archiving this device's global document for the owner's")?;

        #[cfg(feature = "test-helpers")]
        self.at_place(SwapPlace::Saved).await;

        self.adopt_staged_document(&copy.doc).await?;
        #[cfg(feature = "test-helpers")]
        self.at_place(SwapPlace::Adopted).await;
        self.store.peer_versions()?.merge_from(&copy.versions)?;
        let reimported = self.reimport_from_archive(&marker.archive).await?;
        #[cfg(feature = "test-helpers")]
        self.at_place(SwapPlace::Reimported).await;

        self.store
            .save_all()
            .await
            .context("flushing the adopted store to disk")?;
        crate::pairing_swap::drop_staged(&marker.staging)?;
        crate::pairing_swap::write_record(
            &store_dir,
            &crate::pairing_swap::PairingRecord {
                owner: marker.owner.clone(),
                paired_at: copy.stamp,
                containers: copy.containers.clone(),
                archive: marker.archive.clone(),
            },
        )?;
        #[cfg(feature = "test-helpers")]
        self.at_place(SwapPlace::Recorded).await;
        crate::pairing_swap::remove_marker(&store_dir)?;

        self.disclose(&marker.archive, &reimported);

        Ok(Value::String(
            serde_json::json!({
                "containers": copy.containers.len(),
                "reimported_blocks": reimported.blocks,
                "conflict_copies": reimported.divergent.len(),
                "conflict_query": conflict_copies_query(),
            })
            .to_string(),
        ))
    }

    /// Re-import the content this device wrote before the swap, read from the
    /// archived document the swap moved aside.
    ///
    /// Idempotent by id, so a pair interrupted mid-re-import is finished by
    /// running this again: a block the live store already holds is not
    /// re-created, and a conflict copy's id is derived from the id it diverged
    /// from.
    async fn reimport_from_archive(&self, archive: &std::path::Path) -> anyhow::Result<Reimport> {
        let path = crate::pairing_swap::global_snapshot(archive);
        let archived = crate::LoroDocument::load_from_file(&path, "holon_tree_archive".to_string())
            .with_context(|| {
                format!(
                    "opening the pre-pair document {} to re-import from",
                    path.display()
                )
            })?;
        let own = Self::own_content(&archived)?;
        let reimported = self.reimport(&own).await?;
        self.flush_projection("re-import").await?;
        self.assert_one_node_per_id().await?;
        Ok(reimported)
    }

    /// Tell the user what this device contributed to the store it adopted and
    /// where its pre-pair document is. The archive path is the only handle on
    /// content the re-import could not carry.
    fn disclose(&self, archive: &std::path::Path, reimported: &Reimport) {
        if reimported.blocks == 0 {
            return;
        }
        self.bus.emit(Condition {
            subject: DEVICE_ENTITY.to_string(),
            reason: ConditionKind::PairingReimportedLocalContent {
                blocks: reimported.blocks,
                conflict_copies: reimported.divergent.len(),
                archive: archive.display().to_string(),
            },
        });
    }

    /// The sticky condition a deferred re-import raises, so the site that
    /// lifts it names it through the compiler.
    fn deferred_condition() -> holon_conditions::condition_bus::ConditionKey {
        holon_conditions::condition_bus::ConditionKey {
            subject: DEVICE_ENTITY.to_string(),
            kind: ConditionKind::PAIRING_REIMPORT_DEFERRED,
        }
    }

    /// Disclose the blocks a re-import had nowhere to put, and leave the marker
    /// for the next attempt.
    ///
    /// The archive keeps every one of them, so booting without them loses
    /// nothing; refusing to boot would lose the whole store instead (D94.a).
    /// Nothing re-runs on its own, which is why this is a raised condition
    /// rather than a log line.
    fn defer_reimport(
        &self,
        marker: &crate::pairing_swap::PairingMarker,
        orphans: Vec<String>,
    ) -> PairingCompletion {
        self.bus.emit(Condition {
            subject: DEVICE_ENTITY.to_string(),
            reason: ConditionKind::PairingReimportDeferred {
                orphans: orphans.len(),
                archive: marker.archive.display().to_string(),
            },
        });
        PairingCompletion::Deferred {
            orphans,
            archive: marker.archive.clone(),
        }
    }

    /// Finish a pair whose re-import did not run, or did not finish.
    ///
    /// Called at boot after [`crate::pairing_swap::complete_interrupted_swap`]
    /// has put the owner's document in place: the store is the owner's and the
    /// content this device wrote is still only in the archive.
    ///
    /// A block with no home is deferred rather than fatal, because it is the
    /// one refusal a boot cannot get past: it holds until the owner's store
    /// gains a parent (D94.a). Everything that does have a home is written and
    /// flushed first, and the marker is removed only once nothing is owed —
    /// so a kill anywhere in here leaves work the next boot re-plans and
    /// re-runs, never a store the archive has already been dropped for.
    ///
    /// Every other failure — a corrupt archive, a store that will not write —
    /// still propagates.
    pub async fn complete_interrupted_pairing(
        &self,
        marker: &crate::pairing_swap::PairingMarker,
    ) -> anyhow::Result<PairingCompletion> {
        let store_dir = self.store.storage_dir().to_path_buf();
        let reimported = self.reimport_from_archive(&marker.archive).await?;
        #[cfg(feature = "test-helpers")]
        self.at_place(SwapPlace::Reimported).await;
        self.store
            .save_all()
            .await
            .context("flushing the store an interrupted pair left behind")?;
        // Before the deferral: the person edits this store from here on, and
        // the next boot must not put the staged document over it.
        crate::pairing_swap::drop_staged(&marker.staging)?;
        if !reimported.orphans.is_empty() {
            self.disclose(&marker.archive, &reimported);
            return Ok(self.defer_reimport(marker, reimported.orphans));
        }
        crate::pairing_swap::write_record(
            &store_dir,
            &crate::pairing_swap::PairingRecord {
                owner: marker.owner.clone(),
                paired_at: marker.started_at.clone(),
                containers: vec![crate::container_registry::ROOT_CONTAINER_ID.to_string()],
                archive: marker.archive.clone(),
            },
        )?;
        #[cfg(feature = "test-helpers")]
        self.at_place(SwapPlace::Recorded).await;
        crate::pairing_swap::remove_marker(&store_dir)?;
        self.bus.clear(&Self::deferred_condition());
        self.disclose(&marker.archive, &reimported);
        Ok(PairingCompletion::Completed(Reimported {
            blocks: reimported.blocks,
            conflict_copies: reimported.divergent.len(),
        }))
    }
}

/// What one attempt at finishing an interrupted pair achieved.
#[derive(Debug)]
pub enum PairingCompletion {
    /// The archive's content is in the store, the marker is gone, and the
    /// device is recorded as its owner's.
    Completed(Reimported),
    /// Everything with a home is in the store; the listed blocks have no parent
    /// in it, so the marker and the archive both stay: the archive is still the
    /// only copy of them, and the marker is what makes the next boot and
    /// `device.pair_retry_reimport` try again.
    Deferred {
        orphans: Vec<String>,
        archive: std::path::PathBuf,
    },
}

/// What finishing an interrupted pair wrote.
#[derive(Debug)]
pub struct Reimported {
    pub blocks: usize,
    pub conflict_copies: usize,
}

#[async_trait]
impl DevicePairingOperations<()> for DevicePairing {
    async fn pair_offer(&self, capability: String) -> Result<OperationResult> {
        let identity = self.identity()?;
        let capability = PairCapability::parse(&capability)?;
        if capability == PairCapability::Read {
            return Err(PairingRefused::ReadOnlyPairingUnsupported.into());
        }
        let mut live = self.offer.lock().await;
        if let Some(offer) = live.as_ref() {
            return Err(PairingRefused::OfferAlreadyLive {
                containers: offer.containers.len(),
            }
            .into());
        }
        let expires_at = ExpiryTime(chrono::Utc::now().timestamp() + INVITE_TTL_SECS);

        // One roster per container: a `ShareRoster` binds ONE `shared_tree_id`
        // and the enrollment proof is bound to it, so a single roster could
        // never gate a second container.
        let set = self.registry().replication_set().await?;
        let mut containers = Vec::with_capacity(set.len());
        let mut minted = LiveOffer {
            containers: Vec::with_capacity(set.len()),
            rosters: Vec::with_capacity(set.len()),
        };
        for container in &set {
            let secret = CapabilitySecret::generate();
            let roster: SharedRoster =
                std::sync::Arc::new(tokio::sync::Mutex::new(ShareRoster::new(
                    container.id.clone(),
                    secret.clone(),
                    expires_at,
                    INVITE_MAX_PEERS,
                )));
            let advertised = identity
                .advertiser()
                .start_share_gated(
                    container.id.clone(),
                    // ALLOW(loro_doc_escape): the advertiser retains the
                    // document for the life of the share and serves dials from
                    // its own task — a long-lived transport site.
                    container.doc.doc(),
                    roster.clone(),
                    // The invite admits the owner's OWN device (D68.b / D72.a).
                    Capabilities::read_write(),
                    None,
                    None,
                    self.registry().peer_versions_of(&container.id)?,
                )
                .await;
            let addr = match advertised {
                Ok(addr) => addr,
                Err(e) => {
                    let stranded = self.stop_advertising(&identity, &minted.containers).await;
                    let mut msg = format!(
                        "advertising container `{}` for pairing: {e:#}",
                        container.id
                    );
                    if !stranded.is_empty() {
                        msg.push_str(&format!(
                            "; and these containers stayed advertised under a capability no \
                             invite names: {}",
                            stranded.join(", ")
                        ));
                    }
                    return Err(anyhow::anyhow!(msg).into());
                }
            };
            minted.containers.push(container.id.clone());
            minted.rosters.push(roster);
            containers.push(Ticket::new(
                SharedTreeId::try_from(container.id.clone()).map_err(anyhow::Error::from)?,
                addr,
                String::from_utf8(make_alpn(ALPN_PREFIX, &container.id))
                    .context("container ALPN is not UTF-8")?,
                secret,
                expires_at,
            ));
        }

        let invite = PairingInvite {
            v: INVITE_VERSION,
            capability,
            containers,
        }
        .encode()?;
        *live = Some(minted);

        Ok(OperationResult::declared_irreversible(
            vec![],
            "device.pair_offer: an invite cannot be un-minted; withdraw it with device.pair_cancel",
        )
        .with_response(Value::String(
            serde_json::json!({ "invite": invite, "containers": set.len() }).to_string(),
        )))
    }

    async fn pair_cancel(&self) -> Result<OperationResult> {
        let identity = self.identity()?;
        let Some(offer) = self.offer.lock().await.take() else {
            return Err(PairingRefused::NoLiveOffer.into());
        };
        let count = offer.containers.len();
        let stranded = self.stop_advertising(&identity, &offer.containers).await;
        if !stranded.is_empty() {
            return Err(anyhow::anyhow!(
                "the offer's rosters are gone but these containers are still advertised, so this \
                 process keeps serving them until it exits: {}",
                stranded.join(", ")
            )
            .into());
        }

        Ok(OperationResult::declared_irreversible(
            vec![],
            "device.pair_cancel: a withdrawn offer cannot be re-issued, only replaced",
        )
        .with_response(Value::String(
            serde_json::json!({ "cancelled_containers": count }).to_string(),
        )))
    }

    async fn pair_retry_reimport(&self) -> Result<OperationResult> {
        let store_dir = self.store.storage_dir().to_path_buf();
        let Some(marker) = crate::pairing_swap::read_marker(&store_dir)? else {
            return Err(PairingRefused::NoDeferredReimport.into());
        };
        if marker.staging.exists() {
            return Err(PairingRefused::ExchangeUnfinished {
                owner: marker.owner,
            }
            .into());
        }
        match self.complete_interrupted_pairing(&marker).await? {
            PairingCompletion::Completed(done) => Ok(OperationResult::declared_irreversible(
                vec![],
                "device.pair_retry_reimport: re-imported blocks are ordinary blocks now",
            )
            .with_response(Value::String(
                serde_json::json!({
                    "blocks": done.blocks,
                    "conflict_copies": done.conflict_copies,
                })
                .to_string(),
            ))),
            // Still unsatisfiable, so the banner the user pressed stays up
            // (`defer_reimport` re-raised it) and the refusal says which blocks
            // are waiting on which parent.
            PairingCompletion::Deferred { orphans, .. } => {
                Err(PairingRefused::ReimportHasNoParent { orphans }.into())
            }
        }
    }

    async fn pair_exchange(&self, copy: String) -> Result<OperationResult> {
        let (copy, answer) = self
            .handed
            .lock()
            .unwrap()
            .take_if(|(waiting, _)| waiting.stamp == copy)
            .ok_or(PairingRefused::NoSuchCopy { copy })?;
        let exchanged = self.exchange(copy).await?;
        // An error here says that the join's session has ended.
        let _ = answer.send(exchanged);
        Ok(OperationResult::declared_irreversible(
            vec![],
            "device.pair_exchange: an adopted store cannot be un-adopted",
        ))
    }
}

/// The owner's endpoint, as the invite advertises it. Every ticket a validated
/// invite carries names the root container, so any of them names the owner.
fn owner_endpoint(invite: &PairingInvite) -> String {
    invite
        .containers
        .first()
        .expect("a decoded invite carries at least one container")
        .addr
        .id
        .to_string()
}

#[async_trait]
impl OperationProvider for DevicePairing {
    fn operations(&self) -> Vec<OperationDescriptor> {
        __operations_device_pairing_operations::device_pairing_operations(
            DEVICE_ENTITY,
            DEVICE_ENTITY,
            DEVICE_ENTITY,
            "id",
        )
    }

    async fn execute_operation(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        params: StorageEntity,
    ) -> Result<OperationResult> {
        if entity_name != DEVICE_ENTITY {
            return Err(format!(
                "DevicePairing expects entity '{DEVICE_ENTITY}', got '{entity_name}'"
            )
            .into());
        }
        __operations_device_pairing_operations::dispatch_operation::<_, ()>(self, op_name, &params)
            .await
    }
}

/// A wire value the decoder refuses, and the credential inside it: as raw
/// text, or as a JSON string that serde would quote in its error.
#[cfg(test)]
pub(crate) fn malformed_secret() -> impl proptest::strategy::Strategy<Value = (String, String)> {
    use proptest::prelude::*;
    ("cred-[A-Za-z0-9]{12,40}", 0..3usize)
        .prop_map(|(cred, shape)| (malformed_wire(&cred, shape), cred))
}

#[cfg(test)]
pub(crate) fn malformed_wire(cred: &str, shape: usize) -> String {
    match shape {
        0 => format!("!{cred}"),
        1 => URL_SAFE_NO_PAD.encode(format!(r#"{{"v":"{cred}"}}"#)),
        _ => URL_SAFE_NO_PAD.encode(format!(
            r#"{{"v":1,"capability":"{cred}","containers":[]}}"#
        )),
    }
}

/// An error and every source under it, as a `{:#}` report would print them.
#[cfg(test)]
pub(crate) fn error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    std::iter::successors(Some(e), |e| e.source())
        .map(|e| format!("{e} / {e:?}"))
        .collect::<Vec<_>>()
        .join(" | ")
}

#[cfg(test)]
#[path = "../tests/unreached_pairing_parts.rs"]
mod unreached_pairing_parts;

#[cfg(test)]
mod tests {
    use super::unreached_pairing_parts::UnreachedParts;
    use super::*;

    fn snap(id: &str, parent: &str, content: &str) -> (String, holon_api::SnapshotBlock) {
        let mut block = holon_api::block::Block {
            id: holon_api::EntityUri::parse(id).expect("a block uri"),
            parent_id: holon_api::EntityUri::parse(parent).expect("a parent uri"),
            ..Default::default()
        };
        block.content = content.to_string();
        (
            id.to_string(),
            holon_api::SnapshotBlock {
                block,
                sort_key: "a0".to_string(),
            },
        )
    }

    fn store_of(
        blocks: &[(String, holon_api::SnapshotBlock)],
    ) -> std::collections::HashMap<String, holon_api::SnapshotBlock> {
        blocks.iter().cloned().collect()
    }

    #[test]
    fn a_block_the_owner_also_holds_with_different_content_is_kept_under_the_owners_node() {
        let mut day = snap("block:day", "block:journals", "Sunday — groceries");
        day.1.block.set_property(ORG_ID_PROPERTY, "day");
        let owner = store_of(&[
            snap("block:journals", "block:root", "Journals"),
            snap("block:day", "block:journals", "Sunday"),
        ]);
        let plan = plan_reimport(std::slice::from_ref(&day), &owner);

        assert_eq!(plan.divergent, vec!["block:day".to_string()]);
        let copy = plan
            .requests
            .iter()
            .find(|r| r.id.as_str() == "block:day-before-pairing")
            .expect("the phone's version is kept as its own block");
        assert_eq!(copy.parent_id.as_str(), "block:day");
        assert_eq!(
            copy.properties.get(CONFLICT_OF_PROPERTY),
            Some(&holon_api::Value::String("block:day".to_string()))
        );
        assert_eq!(
            copy.properties.get(ORG_ID_PROPERTY),
            None,
            "the copy must not carry the original's org id"
        );
    }

    /// Every carrier through which a stored block names its org `:ID:`: the
    /// flat property an org ingest writes, and the drawer JSON a `set_field`
    /// of `org_properties` stores.
    #[derive(Debug, Clone)]
    enum OrgIdCarrier {
        Flat,
        DrawerJson { other_keys: Vec<String> },
    }

    fn org_id_carrier() -> impl proptest::strategy::Strategy<Value = OrgIdCarrier> {
        use proptest::prelude::*;
        prop_oneof![
            Just(OrgIdCarrier::Flat),
            proptest::collection::vec("[a-z]{1,6}", 0..3)
                .prop_map(|other_keys| OrgIdCarrier::DrawerJson { other_keys }),
        ]
    }

    fn org_ids_named(props: &std::collections::HashMap<String, holon_api::Value>) -> Vec<String> {
        let mut ids = Vec::new();
        if let Some(v) = props.get(ORG_ID_PROPERTY) {
            ids.push(v.as_string().expect("an org id is text").to_string());
        }
        if let Some(v) = props.get("org_properties") {
            let json: serde_json::Map<String, serde_json::Value> =
                serde_json::from_str(v.as_string().expect("the drawer carrier is text"))
                    .expect("the drawer carrier is a JSON object");
            if let Some(id) = json.get("ID") {
                ids.push(id.as_str().expect("an org id is text").to_string());
            }
        }
        ids
    }

    proptest::proptest! {
        #[test]
        fn a_conflict_copy_names_the_original_org_id_in_no_carrier(carrier in org_id_carrier()) {
            let mut day = snap("block:day", "block:journals", "Sunday — groceries");
            match &carrier {
                OrgIdCarrier::Flat => day.1.block.set_property(ORG_ID_PROPERTY, "day"),
                OrgIdCarrier::DrawerJson { other_keys } => {
                    let mut json = serde_json::Map::new();
                    json.insert("ID".into(), serde_json::Value::String("day".into()));
                    for k in other_keys {
                        json.insert(k.clone(), serde_json::Value::String("v".into()));
                    }
                    day.1.block.set_property(
                        "org_properties",
                        serde_json::Value::Object(json).to_string(),
                    );
                }
            }
            let owner = store_of(&[
                snap("block:journals", "block:root", "Journals"),
                snap("block:day", "block:journals", "Sunday"),
            ]);
            let plan = plan_reimport(std::slice::from_ref(&day), &owner);
            let copy = plan
                .requests
                .iter()
                .find(|r| r.id.as_str() == "block:day-before-pairing")
                .expect("the phone's version is kept as its own block");
            let named = org_ids_named(&copy.properties);
            proptest::prop_assert!(
                !named.iter().any(|id| id == "day"),
                "the copy still names the original's org id via {carrier:?}: {named:?}"
            );
        }
    }

    fn plan_a_copy_with_drawer(drawer: holon_api::Value) {
        let mut day = snap("block:day", "block:journals", "Sunday — groceries");
        day.1.block.set_property("org_properties", drawer);
        let owner = store_of(&[
            snap("block:journals", "block:root", "Journals"),
            snap("block:day", "block:journals", "Sunday"),
        ]);
        plan_reimport(std::slice::from_ref(&day), &owner);
    }

    // Examples, not a property: a malformed drawer carrier has exactly these
    // two shapes.
    #[test]
    #[should_panic(expected = "the org_properties carrier is not text")]
    fn a_conflict_copy_of_a_drawer_carrier_that_is_not_text_fails_loud() {
        plan_a_copy_with_drawer(7_i64.into());
    }

    #[test]
    #[should_panic(expected = "the org_properties carrier is not a JSON object")]
    fn a_conflict_copy_of_a_drawer_carrier_that_is_no_json_object_fails_loud() {
        plan_a_copy_with_drawer("[\"ID\", \"day\"]".into());
    }

    #[test]
    fn a_block_the_owner_holds_with_the_same_content_is_not_written_again() {
        let day = snap("block:day", "block:journals", "Sunday");
        let owner = store_of(&[
            snap("block:journals", "block:root", "Journals"),
            day.clone(),
        ]);
        let plan = plan_reimport(&[day], &owner);
        assert!(plan.requests.is_empty() && plan.divergent.is_empty());
    }

    #[test]
    fn a_second_re_import_over_its_own_result_writes_nothing() {
        let own = [
            snap("block:day", "block:journals", "Sunday — groceries"),
            snap("block:note", "block:day", "bought milk"),
        ];
        let mut adopted = store_of(&[
            snap("block:journals", "block:root", "Journals"),
            snap("block:day", "block:journals", "Sunday"),
        ]);
        let first = plan_reimport(&own, &adopted);
        assert_eq!(first.requests.len(), 2);

        for request in &first.requests {
            let (id, written) = snap(
                request.id.as_str(),
                request.parent_id.as_str(),
                own.iter()
                    .find(|(candidate, _)| candidate == request.id.as_str())
                    .map(|(_, s)| s.block.content.as_str())
                    .unwrap_or("Sunday — groceries"),
            );
            adopted.insert(id, written);
        }

        let second = plan_reimport(&own, &adopted);
        assert!(
            second.requests.is_empty(),
            "finishing an interrupted re-import wrote {} block(s) a second time: {:?}",
            second.requests.len(),
            second
                .requests
                .iter()
                .map(|r| r.id.to_string())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_block_whose_parent_neither_side_holds_is_named_as_an_orphan() {
        let orphan = snap("block:note", "block:vanished", "bought milk");
        let owner = store_of(&[snap("block:journals", "block:root", "Journals")]);
        let plan = plan_reimport(&[orphan], &owner);
        assert!(plan.requests.is_empty());
        assert_eq!(
            plan.orphans,
            vec!["block:note (parent block:vanished)".to_string()],
            "an orphan names the block and the parent it wanted"
        );
    }

    #[test]
    fn a_placeable_block_is_planned_even_when_a_sibling_subtree_is_orphaned() {
        let own = [
            snap("block:todo", "block:root", "call mum"),
            snap("block:note", "block:vanished", "bought milk"),
        ];
        let owner = store_of(&[snap("block:root", "block:none", "Root")]);
        let plan = plan_reimport(&own, &owner);
        assert_eq!(
            plan.requests
                .iter()
                .map(|r| r.id.to_string())
                .collect::<Vec<_>>(),
            vec!["block:todo".to_string()],
            "the block with a home is written now, not withheld until the orphan has one"
        );
        assert_eq!(
            plan.orphans,
            vec!["block:note (parent block:vanished)".to_string()]
        );
    }

    #[test]
    fn a_top_level_page_hangs_under_the_root_sentinel_of_the_adopted_store() {
        let own = [
            snap("block:page", "sentinel:no_parent", "Phone page"),
            snap("block:note", "block:page", "bought milk"),
        ];
        let plan = plan_reimport(&own, &store_of(&[]));
        assert_eq!(
            plan.requests
                .iter()
                .map(|r| r.id.to_string())
                .collect::<Vec<_>>(),
            vec!["block:page".to_string(), "block:note".to_string()],
            "the root sentinel is a home, so a top-level page and its subtree \
             are re-imported"
        );
        assert!(plan.orphans.is_empty(), "orphans: {:?}", plan.orphans);
    }

    #[test]
    fn a_top_level_page_the_owner_also_holds_is_kept_as_a_conflict_copy() {
        let page = snap("block:page", "sentinel:no_parent", "Phone page");
        let owner = store_of(&[snap("block:page", "sentinel:no_parent", "Owner page")]);
        let plan = plan_reimport(&[page], &owner);

        assert_eq!(plan.divergent, vec!["block:page".to_string()]);
        let copy = plan
            .requests
            .iter()
            .find(|r| r.id.as_str() == "block:page-before-pairing")
            .expect("the phone's version is kept as its own block");
        assert_eq!(copy.parent_id.as_str(), "block:page");
        assert!(plan.orphans.is_empty(), "orphans: {:?}", plan.orphans);
    }

    #[test]
    fn a_re_import_carries_block_type_on_both_legs() {
        let typed = |id: &str, content: &str| {
            let mut snap = snap(id, "sentinel:no_parent", content);
            snap.1.block.block_type = Some(holon_api::EntityName::new("page"));
            snap
        };
        let own = [
            typed("block:mine", "Phone page"),
            typed("block:both", "Phone"),
        ];
        let owner = store_of(&[snap("block:both", "sentinel:no_parent", "Owner")]);
        let plan = plan_reimport(&own, &owner);

        for id in ["block:mine", "block:both-before-pairing"] {
            let request = plan
                .requests
                .iter()
                .find(|r| r.id.as_str() == id)
                .unwrap_or_else(|| panic!("{id} is re-imported: {:?}", plan.requests));
            assert_eq!(
                request.properties.get("block_type"),
                Some(&holon_api::Value::String("page".to_string())),
                "{id} keeps its block_type"
            );
        }
    }

    #[test]
    fn capability_parses_only_the_two_words() {
        assert_eq!(PairCapability::parse("read").unwrap(), PairCapability::Read);
        assert_eq!(
            PairCapability::parse("write").unwrap(),
            PairCapability::Write
        );
        assert!(PairCapability::parse("readwrite").is_err());
        assert!(PairCapability::parse("").is_err());
    }

    #[test]
    fn an_invite_with_no_containers_is_refused() {
        let empty = PairingInvite {
            v: INVITE_VERSION,
            capability: PairCapability::Write,
            containers: Vec::new(),
        }
        .encode()
        .unwrap();
        let err = PairingInvite::decode(&empty).unwrap_err();
        assert!(
            err.to_string().contains("no containers"),
            "an empty invite must say so; got: {err}"
        );
    }

    #[test]
    fn an_invite_with_too_many_containers_is_refused() {
        let ticket = || {
            Ticket::new(
                SharedTreeId::try_from("tree".to_owned()).unwrap(),
                iroh::EndpointAddr::new(iroh::SecretKey::generate().public()),
                "loro-sync/tree".into(),
                CapabilitySecret::generate(),
                ExpiryTime(1_000_000),
            )
        };
        let oversized = PairingInvite {
            v: INVITE_VERSION,
            capability: PairCapability::Write,
            containers: (0..MAX_INVITE_CONTAINERS + 1).map(|_| ticket()).collect(),
        }
        .encode()
        .unwrap();
        let Err(err) = PairingInvite::decode(&oversized) else {
            panic!(
                "an invite with {} containers decoded",
                MAX_INVITE_CONTAINERS + 1
            );
        };
        assert!(
            err.to_string().contains(&MAX_INVITE_CONTAINERS.to_string()),
            "the refusal must name the cap; got: {err}"
        );
    }

    #[test]
    fn an_invite_enrolls_exactly_one_device() {
        use crate::share_enrollment::AuthzReject;
        use crate::share_enrollment::Challenge;
        use crate::share_enrollment::EnrollmentProofMsg;
        use crate::share_enrollment::PeerFingerprint;

        let secret = CapabilitySecret::generate();
        let mut roster = ShareRoster::new(
            "tree-pair",
            secret.clone(),
            ExpiryTime(10_000),
            INVITE_MAX_PEERS,
        );
        let challenge = Challenge::generate();
        let msg = EnrollmentProofMsg::build(&secret, &challenge, "tree-pair");
        roster
            .authorize(
                100,
                &challenge,
                &msg.capability_id,
                &msg.proof,
                PeerFingerprint::from_bytes([1; 32]),
            )
            .expect("the invited device enrolls");
        let err = roster
            .authorize(
                100,
                &challenge,
                &msg.capability_id,
                &msg.proof,
                PeerFingerprint::from_bytes([2; 32]),
            )
            .expect_err("a pairing invite admits ONE device");
        assert!(matches!(err, AuthzReject::RosterFull { max: 1 }), "{err}");
    }

    #[test]
    fn the_invite_fingerprint_never_quotes_the_invite() {
        let invite = "eyJ2IjoxLCJjYXBhYmlsaXR5Ijoid3JpdGUifQ";
        let named = invite_fingerprint(invite);
        assert!(!named.contains(invite), "{named}");
        assert!(named.contains(&invite.len().to_string()), "{named}");
    }

    #[test]
    fn the_mounts_refusal_names_every_mount_and_warns_before_unsharing() {
        let refusal = PairingRefused::ReceiverHoldsMounts {
            shares: vec!["tree-a".into(), "tree-b".into()],
        };
        let msg = refusal.to_string();
        assert!(msg.contains("tree-a") && msg.contains("tree-b"), "{msg}");
        assert!(
            msg.contains("Unsharing deletes") && msg.contains("copy") && !msg.contains("unshare"),
            "{msg}"
        );
        // A toast cuts the end of a long refusal.
        assert!(msg.find("copy") < msg.find("tree-a"), "{msg}");
    }

    fn current_thread() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn device(
        dir: &tempfile::TempDir,
        peer: u64,
    ) -> (
        DevicePairing,
        LoroDocumentStore,
        std::sync::Arc<ConditionBus>,
    ) {
        let bus = std::sync::Arc::new(ConditionBus::new());
        let store = LoroDocumentStore::new(dir.path().to_path_buf()).with_peer_id(Some(peer));
        let pairing = DevicePairing::new(
            store.clone(),
            IdentitySlot::with_identity(ShareIdentity::new(
                iroh::SecretKey::generate(),
                bus.clone(),
            )),
            std::sync::Arc::new(UnreachedParts),
            std::sync::Arc::new(UnreachedParts),
            None,
            bus.clone(),
        );
        (pairing, store, bus)
    }

    /// A long copy is no error of the pairing. One fixed case in real time:
    /// the connection's own timers run too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_pairing_copy_may_last_longer_than_the_connect_limit() {
        let (owner_dir, joiner_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (owner, owner_store, _) = device(&owner_dir, 1);
        let offer = owner.pair_offer("write".into()).await.unwrap();
        let offer = offer.response.unwrap().as_string().unwrap().to_string();
        let offer: serde_json::Value = serde_json::from_str(&offer).unwrap();
        let invite = PairingInvite::decode(offer["invite"].as_str().unwrap()).unwrap();
        let hold = crate::iroh_advertiser::holds::arm_import(
            &owner_store.get_doc(DocScope::Global).await.unwrap().doc(),
        );
        let released = tokio::spawn(async move {
            hold.reached().await;
            tokio::time::sleep(crate::iroh_sync_adapter::CONNECT_TIMEOUT).await;
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            hold.release();
        });
        let (joiner, ..) = device(&joiner_dir, 2);
        let staged = joiner.stage_owner_documents(&invite).await;
        assert!(released.is_finished(), "the pairing did not wait");
        staged.expect("a slow owner is no error of the pairing");
    }

    /// The pairing screen shows the error of the copy: it names the reason, and
    /// the device holds what it held. Fixed cases: the two reasons, and a
    /// person who ends the wait, which drops the copy.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_pairing_that_stops_says_why_and_changes_nothing() {
        use holon_conditions::condition_bus::SyncStop;

        use crate::iroh_sync_adapter::MAX_UPDATE;

        async fn case(bytes: u64, quits: bool) {
            let id = crate::container_registry::ROOT_CONTAINER_ID;
            let capability = CapabilitySecret::generate();
            let peer = crate::iroh_sync_adapter::NamingPeer {
                bytes,
                id: id.to_string(),
                capability: capability.clone(),
            };
            let (addr, dials) = peer.serve().await.unwrap();
            let invite = PairingInvite {
                v: INVITE_VERSION,
                capability: PairCapability::Write,
                containers: vec![Ticket::new(
                    id.to_string().try_into().unwrap(),
                    addr,
                    String::from_utf8(make_alpn(ALPN_PREFIX, id)).unwrap(),
                    capability,
                    ExpiryTime(chrono::Utc::now().timestamp() + 3600),
                )],
            }
            .encode()
            .unwrap();
            let dir = tempfile::tempdir().unwrap();
            let (joiner, store, bus) = device(&dir, 2);
            let doc = store.get_doc(DocScope::Global).await.unwrap();
            let before = doc.with_read(|d| Ok(d.oplog_vv())).unwrap();
            let pair = joiner.copy_from_owner(holon_api::Secret::new(invite));
            if quits {
                let left = tokio::time::timeout(std::time::Duration::from_secs(5), pair).await;
                assert!(left.is_err(), "the pairing did not wait");
                assert_eq!(dials.load(std::sync::atomic::Ordering::SeqCst), 1);
            } else {
                let error = error_chain(pair.await.err().expect("nothing was sent").as_ref());
                let (reason, words) = if bytes > MAX_UPDATE {
                    let limit = MAX_UPDATE;
                    (
                        SyncStop::UpdateTooLarge { bytes, limit },
                        vec!["too large".into(), bytes.to_string(), limit.to_string()],
                    )
                } else {
                    let waited = std::time::Duration::from_secs(30);
                    let words = vec!["the other device did not answer in time".into()];
                    (SyncStop::NoAnswer { waited }, words)
                };
                for word in words {
                    assert!(error.contains(&word), "no {word:?} in: {error}");
                }
                assert!(
                    bus.current().iter().any(|c| c.subject == DEVICE_ENTITY
                        && matches!(&c.reason, ConditionKind::SyncStopped { reason: r, .. }
                            if *r == reason)),
                    "{:?}",
                    bus.current()
                );
            }
            joiner.discard_copies().unwrap();
            let mut left = std::fs::read_dir(dir.path()).unwrap();
            assert!(!left.any(|entry| {
                let name = entry.unwrap().file_name();
                name.to_str().unwrap().starts_with(STAGING_PREFIX)
            }));
            assert!(
                crate::pairing_swap::read_marker(dir.path())
                    .unwrap()
                    .is_none()
            );
            assert!(
                crate::pairing_swap::read_record(dir.path())
                    .unwrap()
                    .is_none()
            );
            assert_eq!(doc.with_read(|d| Ok(d.oplog_vv())).unwrap(), before);
        }
        tokio::join!(
            case(4 * MAX_UPDATE, false),
            case(1024, false),
            case(1024, true)
        );
    }

    async fn refused_invite_text(wire: String) -> String {
        let dir = tempfile::tempdir().unwrap();
        let bus = std::sync::Arc::new(ConditionBus::new());
        let pairing = DevicePairing::new(
            LoroDocumentStore::new(dir.path().to_path_buf()),
            IdentitySlot::with_identity(ShareIdentity::new(
                iroh::SecretKey::generate(),
                bus.clone(),
            )),
            std::sync::Arc::new(UnreachedParts),
            std::sync::Arc::new(UnreachedParts),
            None,
            bus,
        );
        let err = pairing
            .copy_from_owner(holon_api::Secret::new(wire))
            .await
            .err()
            .expect("a malformed invite is refused");
        error_chain(err.as_ref())
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(16))]

        /// A refused invite is named by its param and the kind of fault; no
        /// error in the chain quotes it.
        #[test]
        fn a_malformed_invite_is_refused_without_quoting_it((wire, cred) in malformed_secret()) {
            let text = current_thread().block_on(refused_invite_text(wire.clone()));
            proptest::prop_assert!(text.contains("invite: "), "the param is not named: {}", text.len());
            proptest::prop_assert!(!text.contains(&cred) && !text.contains(&wire), "the refusal quotes the invite");
        }
    }

    #[test]
    fn a_malformed_invite_is_refused_without_quoting_it_fixed_cases() {
        let cred = "cred-fixedmistypedversion";
        let wire = malformed_wire(cred, 1);
        let text = current_thread().block_on(refused_invite_text(wire.clone()));
        assert!(text.contains("invite: "));
        assert!(
            !text.contains(cred) && !text.contains(&wire),
            "the refusal quotes the invite"
        );
    }
}
