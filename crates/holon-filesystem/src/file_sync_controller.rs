//! Unified bidirectional sync controller for Org files ↔ block store.
//!
//! Unified bidirectional sync: a single component
//! that uses the **projection + diff-ingestion** pattern:
//!
//! - The write-back net ([`crate::writeback_net`], ADR 0032 §9.5) owns each
//!   document's write-back state: `Base`, `OnDisk`, `Authority`, `Refused`. The
//!   controller runs its effects (`writeback` module): `ReadDisk` and
//!   `CatchUpIngest` and `CatchUpWrite`, a compare-and-set write.
//! - `last_projection`: the text of each file's `Base`, the merge base of the
//!   next ingest. No ingest is skipped because the bytes equal it: Holon's own
//!   write leaves `OnDisk` at `Base`, so it enables nothing. A registered mount
//!   file is ingested like any org file, but never against a missing `Base`:
//!   see [`FileSyncController::mount_base_gate`].
//!
//! The controller runs on a single task via `tokio::select!`, so
//! `on_file_changed`, `on_block_changed` and the net's effects are
//! serialized.
//!
//! **Decoupled from Loro/Turso**: uses `BlockReader` and `DocumentManager`
//! traits.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use holon_api::EntityUri;
use holon_api::MarkedText;
use holon_api::POSITION_AFTER_BLOCK_ID_PARAM;
use holon_api::ROUTING_DOC_URI_KEY;
use holon_api::Rendered;
use holon_api::SnapshotBlock;
use holon_api::Value;
use holon_api::block::Block;
use holon_api::capability::Consolidator;
use holon_api::content_canonical::compared_text;
use holon_conditions::HolonChange;
use holon_core::CanonicalPath;
use holon_core::DownstreamProjection;
use holon_core::ReadOnlyDocuments;
use holon_core::ReadOnlyMembers;
use holon_core::Seen;
use holon_core::block_ordering::BlockOrdering;
use holon_core::file_format::FileFormatAdapter;
use holon_core::file_format::FormatRegistry;
use holon_core::file_format::TypedRowSink;
use holon_core::file_format::WriteTier;
use holon_core::file_format::WritebackDropVerdict;
use holon_core::fractional_index::default_sort_key;
use tracing::debug;
use tracing::info;
use tracing::warn;

use crate::BaseKey;
use crate::BaseStore;
use crate::FileSystem;
use crate::SyncBaseStore;
use crate::doc_homes::DocHomes;
use crate::fs_port::SlotBefore;
use crate::fs_port::SlotText;
use crate::fs_port::StampedRead;
use crate::fs_port::WriteBack;
use crate::ingest_progress;
use crate::post_write_command::PostWriteCommand;
use crate::sync_ports::AliasRegistrar;
use crate::sync_ports::BlockMatchStrategy;
use crate::sync_ports::BlockReader;
use crate::sync_ports::DocumentManager;
use crate::sync_ports::ExistingChild;
use crate::sync_ports::ImageDataProvider;
use crate::sync_ports::IncomingIdentity;
use crate::sync_ports::MatchBasis;
use crate::sync_ports::MatchContext;
use crate::sync_ports::MatchSituation;
use crate::sync_ports::MatchVerdict;
use crate::sync_ports::MountRegistry;
use crate::sync_ports::ShareWritebackDisclosure;
use crate::sync_ports::TextMergeOutcome;
use crate::sync_ports::ThreeWayTextMerge;
use crate::sync_ports::WritebackDisclosure;
use crate::vault_path::PathCollisionKey;
use crate::vault_path::VaultPath;
use crate::vault_path::why_two_files_name_one_page;

#[cfg(all(test, unix))]
mod post_write_command_tests;
mod writeback;

/// Bump when the org renderer changes in a way that alters the canonical
/// projection bytes (formatting, property ordering, directive layout, …), OR
/// when a parse-boundary fix must re-derive stored fields from the files.
/// Mismatch on next boot forces a one-shot re-ingest per file so the stored
/// `file.content_hash` snaps to the new canonical form.
///
/// `2` re-derives every org priority (ruling D101.a). The stored value became a
/// rank that ascends with importance, and the legacy inverted ints are NOT
/// distinguishable from canonical ones by value — both occupy 1..3 — so the
/// migration re-parses rather than inspects. Idempotent by construction: the
/// re-ingest re-stamps each hash under the new version, so only the first boot
/// after the bump pays for it, and paired devices converge because each
/// re-derives from the same authored letters.
///
/// `3` reads each page's file-level drawer into the store: a row without it
/// makes the next write-back delete those lines from the file.
pub const RENDERER_VERSION: &str = "3";

/// One block's membership change in a document, as the `home_by` combinator
/// derived it from the CDC block feed.
///
/// This is the ONLY input that maintains the controller's per-document holder.
/// The controller no longer decides when to re-read a document — the combinator
/// owns that, and every change arrives here already attributed to a document
/// and a position.
// The size difference IS the payload: `Upsert` carries the block the re-render
// needs and `Remove` only its id. The delta is built once per feed event and
// then passed by reference, so boxing would buy an allocation per event
// without removing a single copy.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum BlockDelta {
    /// A block was inserted, updated, or repositioned within this document.
    ///
    /// `prev` is the **document-relative** previous sibling — the nearest
    /// preceding sibling that belongs to the SAME document, skipping siblings
    /// de-inlined into their own files. `None` means first in its sibling
    /// group. It is the holder's only order carrier: `Block` has no `sort_key`
    /// (ADR 0005), so position is what the authority homed it after, nothing
    /// re-derived.
    Upsert {
        block: Block,
        prev: Option<EntityUri>,
    },
    /// A block left this document — deleted outright, or re-homed to another
    /// document (in which case a matching `Upsert` at the new document follows
    /// immediately; the retraction always lands first).
    Remove(EntityUri),
}

impl BlockDelta {
    pub fn block_id(&self) -> &EntityUri {
        match self {
            Self::Upsert { block, .. } => &block.id,
            Self::Remove(id) => id,
        }
    }
}

/// One block as the holder knows it: the value, plus the document-relative
/// previous sibling that fixes its position in its sibling group.
#[derive(Debug, Clone)]
struct HeldBlock {
    block: Block,
    prev: Option<EntityUri>,
}

/// One document's derived membership, folded from the `home_by` stream.
///
/// Children-only, matching `get_blocks`: the document root is NOT a member of
/// its own document. The combinator DOES home a page to itself (that is what
/// makes a page-ness toggle observable as a document change on the toggled
/// block), so the root is filtered at the render seam, not on the way in.
#[derive(Debug, Default)]
struct DocOrder {
    blocks: HashMap<EntityUri, HeldBlock>,
    /// The feed removed the document's own root, so the page registry, fed
    /// apart from the holder, may still list a page that is gone.
    root_removed: bool,
}

impl DocOrder {
    /// The document's members in document order: depth-first from `root`, each
    /// sibling group linearised by its `prev` chain.
    ///
    /// Order is reconstructed here, never stored — `prev` is the only order
    /// the authority states, and a linked list has no meaningful storage order.
    /// `root` is skipped: `home_by` homes a page to its own document (that is
    /// what makes a page-ness toggle observable as a document change on the
    /// toggled block), while a document's file renders only its children,
    /// exactly as `get_blocks` returns them.
    ///
    /// Members unreachable from the root are EXCLUDED. An orphan — a block
    /// whose parent has left this document but whose own retraction has not
    /// landed yet — is not part of the document's tree, and the renderer
    /// refuses a slice that is not one (its dangling-parent invariant). This
    /// hides no loss: the removal guard compares the render against DISK, so an
    /// excluded block still on disk reads as an ungrounded removal and vetoes
    /// the write. A `prev` chain that forked or cycled is a different case —
    /// those members ARE reachable, and `order_group` keeps every one.
    fn document_order(&self, root: &EntityUri) -> Vec<Block> {
        let mut by_parent: HashMap<&EntityUri, Vec<&EntityUri>> = HashMap::new();
        for (id, held) in &self.blocks {
            if id == root {
                continue;
            }
            by_parent.entry(&held.block.parent_id).or_default().push(id);
        }
        for group in by_parent.values_mut() {
            let ordered = self.order_group(group);
            *group = ordered;
        }

        let mut out = Vec::with_capacity(self.blocks.len());
        let mut emitted: HashSet<&EntityUri> = HashSet::new();
        let mut stack: Vec<&EntityUri> = by_parent.get(root).cloned().unwrap_or_default();
        stack.reverse();
        while let Some(id) = stack.pop() {
            if !emitted.insert(id) {
                continue;
            }
            out.push(self.blocks[id].block.clone());
            if let Some(children) = by_parent.get(id) {
                for child in children.iter().rev() {
                    stack.push(child);
                }
            }
        }

        // Derived from the orphan set itself, never from a count: the root is a
        // holder member only once its own `Upsert` has landed, so any
        // arithmetic that budgets for it goes silent on exactly the documents
        // whose root is still in flight — a silent exclusion, which is the one
        // outcome this WARN exists to prevent.
        let mut orphans: Vec<&str> = self
            .blocks
            .keys()
            .filter(|id| *id != root && !emitted.contains(id))
            .map(|id| id.as_str())
            .collect();
        if !orphans.is_empty() {
            orphans.sort_unstable();
            tracing::warn!(
                doc = %root,
                ?orphans,
                "[FileSyncController] holder members are unreachable from the document root — \
                 their parent left this document but their own retraction has not arrived. They \
                 are excluded from this render; if they are still on disk the removal guard \
                 vetoes the write rather than deleting them."
            );
        }
        out
    }

    /// Linearise one sibling group by following its previous-sibling chain from
    /// the `None`-rooted head.
    ///
    /// A chain that forks or cycles stops there and the unreachable rest is
    /// appended in id order: a defect must surface as a visible order change,
    /// never as a hang or a vanished block.
    fn order_group<'a>(&'a self, group: &[&'a EntityUri]) -> Vec<&'a EntityUri> {
        let members: HashSet<&EntityUri> = group.iter().copied().collect();
        let mut successors: HashMap<Option<&EntityUri>, Vec<&EntityUri>> = HashMap::new();
        for id in group {
            let prev = self.blocks[*id]
                .prev
                .as_ref()
                .filter(|p| members.contains(p));
            successors.entry(prev).or_default().push(id);
        }
        for successor in successors.values_mut() {
            successor.sort();
        }

        let mut out = Vec::with_capacity(group.len());
        let mut seen: HashSet<&EntityUri> = HashSet::new();
        let mut cursor: Option<&EntityUri> = None;
        while let Some(next) = successors.get(&cursor).and_then(|s| s.first()).copied() {
            if !seen.insert(next) {
                break;
            }
            out.push(next);
            cursor = Some(next);
        }
        let mut leftovers: Vec<&EntityUri> = group
            .iter()
            .copied()
            .filter(|id| !seen.contains(id))
            .collect();
        leftovers.sort();
        out.extend(leftovers);
        out
    }
}

/// How many creates the ingest hands the authority per batch. Matches the
/// progress-line granularity so every chunk boundary is also a liveness tick.
const CREATE_CHUNK_BLOCKS: usize = ingest_progress::PROGRESS_EVERY_BLOCKS;

/// How many times an org-path flush re-drives a projection pass that did not
/// converge before it gives up. A withhold forces the next pass onto the full
/// walk against sink truth, so the second attempt is the one that normally
/// pays the owed op; the third is headroom.
const DOWNSTREAM_FLUSH_ATTEMPTS: usize = 3;

/// [`FileSyncController::flush_downstream`]'s policy, as a free function so it
/// is testable without booting a controller.
async fn flush_downstream_with_redrive(
    downstream: Option<&Arc<dyn DownstreamProjection>>,
    context: &str,
) -> Result<()> {
    let Some(downstream) = downstream else {
        return Ok(());
    };
    let mut last = None;
    for _ in 0..DOWNSTREAM_FLUSH_ATTEMPTS {
        match downstream
            .flush()
            .await
            .map_err(|e| anyhow::anyhow!("downstream flush {context}: {e}"))?
        {
            holon_core::ProjectionPass::Converged => return Ok(()),
            pass => last = Some(pass),
        }
    }
    match last.expect("DOWNSTREAM_FLUSH_ATTEMPTS is non-zero") {
        holon_core::ProjectionPass::Incomplete { withheld } => anyhow::bail!(
            "downstream flush {context}: the projection still withheld {withheld} op(s) after \
             {DOWNSTREAM_FLUSH_ATTEMPTS} attempts, so their SQL rows were never written — the \
             org path's callers would otherwise treat this as a completed write"
        ),
        // Every op reached the sink, so the rows are written; failing here
        // would keep a vault with one half-born node from opening.
        holon_core::ProjectionPass::Unsettled => {
            let why = format!(
                "downstream flush {context}: the projection was still unsettled after \
                 {DOWNSTREAM_FLUSH_ATTEMPTS} attempts: {}",
                holon_core::ProjectionPass::UNSETTLED_REASON
            );
            tracing::warn!("[FileSyncController] {why}");
            downstream.disclose_degraded(why);
            Ok(())
        }
        holon_core::ProjectionPass::Converged => unreachable!("a converged pass returned above"),
    }
}

/// Disclosure sites for `failure_disclosed`. Two DISTINCT diagnoses of the same
/// underlying condition, each worth one loud line: the identity-file pre-flight
/// reports it via `authoritative_name_chain`, the write path via
/// `doc_id_to_path`. Keying by site stops whichever fires first from muting the
/// other.
const IDENTITY_PREFLIGHT_SITE: &str = "identity-file-preflight";
const PATH_DERIVATION_SITE: &str = "page-file-path-derivation";
const IMAGE_PATH_SITE: &str = "image-file-path-derivation";
const BATCH_RENDER_SITE: &str = "batch-pass-render";
const BATCH_READ_SITE: &str = "batch-pass-read";
/// Identity-refusal disclosure conditions, kept apart so one does not mute
/// the other for the same file.
const DUPLICATE_ID_SITE: &str = "duplicate-doc-id";
const DUPLICATE_ID_COPY_SITE: &str = "duplicate-doc-id-copy";
const UNSETTLED_IDENTITY_SITE: &str = "unsettled-doc-identity";
const DUPLICATE_BLOCK_SLUG_SITE: &str = "duplicate-block-slug";
const SHARED_NAME_CHAIN_SITE: &str = "shared-name-chain";
const UNRECORDED_HOME_SITE: &str = "unrecorded-page-home";

/// The identity another file already claims, and therefore the reason a file
/// is refused.
///
/// The two claims end differently, so the poller cannot re-check them with one
/// rule: a document id is released when its home leaves disk, a block slug when
/// the claiming file stops declaring it (which it can do while staying put).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimedId {
    /// The file's `#+ID:` names a document another file on disk homes.
    Document(EntityUri),
    /// A headline `:ID:` in the file is declared by another file on disk.
    BlockSlug(EntityUri),
    /// The file's name chain names a page that holds blocks the file does not
    /// declare, a same-stem file is on disk, and no file this session recorded
    /// which of the two homes the page.
    UnrecordedHome(EntityUri),
    /// The file carries no id and its name chain names a page that another
    /// file on disk claims.
    NamedPage(EntityUri),
}

impl ClaimedId {
    pub fn id(&self) -> &EntityUri {
        match self {
            Self::Document(id)
            | Self::BlockSlug(id)
            | Self::UnrecordedHome(id)
            | Self::NamedPage(id) => id,
        }
    }
}

/// What the text of a file, as last read, says about the page it is the file
/// of. Kept for a refused file too, whose page has no recorded home.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PageClaim {
    /// Its `#+ID:`.
    Declares(EntityUri),
    /// It carries no id and is not read in: the page of its name.
    ByName,
    /// It could not be read, or its id was refused.
    Unknown,
}

/// Whether a file still holds the bytes its own `file` row recorded. Judged by
/// the first read of the session: an edit made while two files wait for the
/// user's choice does not make the choice.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RivalRow {
    /// The file is not read yet. Holds the row's content hash.
    Unread(String),
    Unchanged,
    Changed,
}

/// What keeps a file without an id from the page that its name names.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PageRival {
    /// The page's file.
    Home(PathBuf),
    /// Other files that can be the page's file, at least one, by path.
    Undecided(Vec<PathBuf>),
}

impl PageRival {
    fn files(&self) -> &[PathBuf] {
        match self {
            Self::Home(home) => std::slice::from_ref(home),
            Self::Undecided(files) => files,
        }
    }
}

/// The store's file-side write access: whoever holds it may import a file
/// into the store. One per controller; a shutdown drops it to seal the import.
pub struct IngestWriter(());

impl IngestWriter {
    /// Access for the one document a file import writes.
    pub fn doc<'w>(&'w mut self, path: &'w Path) -> DocIngest<'w> {
        DocIngest {
            path,
            _writer: std::marker::PhantomData,
        }
    }
}

/// [`IngestWriter`] access for one document, borrowed for one import.
pub struct DocIngest<'w> {
    path: &'w Path,
    _writer: std::marker::PhantomData<&'w mut IngestWriter>,
}

/// What an ingest attempt leaves behind for the NEXT attempt at the same file.
///
/// The discovery pump re-walks the whole vault on every tick, so it needs to
/// know what would have to change before re-reading a file could produce a
/// different answer. Only a refusal names such a condition, and it is the
/// poller's cue to stop reading the file until that condition moves (bugfunnel
/// `2026-08-31-refused-duplicate-id-file-re-ingests-every-poll-forever`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum IngestOutcome {
    /// The attempt is complete: the file ingested, or it was skipped for a
    /// reason outside its own content that a later attempt may resolve.
    Ingested,
    /// The file was refused because the carried `#+ID:` — the payload — is
    /// claimed by ANOTHER file that is still on disk. The poller re-checks the
    /// two endings it can observe: this file is edited, or the claimant leaves
    /// disk, which hands the id over (see
    /// [`live_claimant_of`](FileSyncController::live_claimant_of)).
    ///
    /// A third ending is NOT observed today — the claimant keeps its path but
    /// takes a fresh `#+ID:`, releasing this one — because the recorded home is
    /// only stat'ed, never re-read for the id it still carries. Such a file
    /// stays refused for the rest of the session. See bugfunnel
    /// `2026-09-01-duplicate-id-refusal-outlives-the-claimant-releasing-the-id`.
    RefusedWhileClaimed(ClaimedId),
    /// The file is 0 bytes. Every atomic save (write a temp file, rename it
    /// over the target) makes the target observable at zero length first, so
    /// this is the normal first half of a save and NOT a document that lost its
    /// content. The poller re-attempts as soon as the file's size or mtime
    /// changes, which is what the arriving bytes do.
    RefusedEmptyFile,
    /// Nothing of the file was read into the store: whether another file still
    /// claims its document could not be determined (the claimant's stat
    /// failed). Disclosed at the refusal site; the poller re-attempts on its
    /// next tick.
    UnsettledIdentity,
    /// Nothing of the file was read into the store yet: it carries no id and
    /// its name names a stored page, and a file the initial scan has not read
    /// may claim that page. [`take_waiting_files`] hands it out again.
    ///
    /// [`take_waiting_files`]: FileSyncController::take_waiting_files
    WaitsForScan,
}

/// A format adapter refused a file's bytes, so nothing of the file was
/// ingested. Unlike a partial ingest, the store holds no truncated state: the
/// refusal is disclosed as a per-format condition and logged at WARN. Travels
/// inside the `anyhow::Error` that `on_file_changed` returns; callers tell it
/// apart with `downcast_ref::<AdapterRefusal>()`.
#[derive(Debug)]
pub struct AdapterRefusal {
    pub path: PathBuf,
    pub format: &'static str,
    pub reason: anyhow::Error,
}

/// The stored text that a file overrules could not be saved as a conflict copy,
/// so the file is not read in.
#[derive(Debug)]
struct CopyNotWritten(String);

impl std::fmt::Display for CopyNotWritten {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::fmt::Display for AdapterRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} was REFUSED by the {} adapter — nothing of it is ingested",
            self.path.display(),
            self.format,
        )
    }
}

impl std::error::Error for AdapterRefusal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.reason.as_ref())
    }
}

/// The store's render of a file and the copies that the file holds do not go
/// into one text. Nothing is written until the file or the store changes.
#[derive(Debug)]
struct CopiesNotKept {
    path: PathBuf,
    reason: anyhow::Error,
}

impl std::fmt::Display for CopiesNotKept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} is not written: {:#}",
            self.path.display(),
            self.reason
        )
    }
}

impl std::error::Error for CopiesNotKept {}

/// Context on an error the controller has already disclosed (WARN plus a
/// condition). Its `Display` is the context message.
#[derive(Debug)]
pub struct AlreadyDisclosed(pub String);

impl std::fmt::Display for AlreadyDisclosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// True when the controller has already disclosed `e`, so a caller that
/// reports it again only duplicates the disclosure.
pub fn already_disclosed(e: &anyhow::Error) -> bool {
    e.downcast_ref::<AlreadyDisclosed>().is_some() || e.downcast_ref::<AdapterRefusal>().is_some()
}

/// Why `poll_new_files` is skipping a file it rediscovered, and what ends the
/// skip. Recorded per path in
/// [`ingest_quarantine`](FileSyncController::ingest_quarantine).
#[derive(Debug, Clone, PartialEq, Eq)]
struct IngestSkip {
    /// The `(mtime, size)` the file carried when the skip was recorded. Any
    /// change re-attempts it — the poller stats every candidate anyway.
    sig: (std::time::SystemTime, u64),
    /// Set when the skip is a duplicate-`#+ID:` REFUSAL: the id another file
    /// claims. The refusal outlives the bytes but not the claimant, so the
    /// poller re-checks that the claimant is still on disk before honoring the
    /// skip — deleting or moving the winner is how a user hands the id to this
    /// file, and it changes nothing about this file for a signature to catch.
    claimed_id: Option<ClaimedId>,
}

/// Why a caller is resolving an id to a page-file path.
///
/// Only a document about to render ITSELF over a file can lose a contest
/// for that file. A residence lookup asks where bytes already live — it
/// passes block ids, and must stay answerable for every block whose own
/// document homes the file it resolves to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PathIntent {
    WriteOwnFile,
    LookupResidence,
}

/// What the creates pass must do with one buffered create once the authority
/// reports whether it persisted it.
enum PendingCreateKind {
    /// A block new to this document. On `persisted == false` the SQL store is
    /// itself the consolidator, so the create goes out as a command-bus op.
    Fresh(holon_api::StorageEntity),
    /// A pre-Loro row the tree never adopted (upgrade path).
    Reseed,
}

struct PendingCreate {
    request: holon_core::block_ordering::BlockCreateRequest,
    kind: PendingCreateKind,
}

/// The typed create intent for `block` under `parent_uri`. `to_block_content`
/// preserves source-vs-text, so a `#+BEGIN_SRC` block is not degraded to text
/// by the downstream projection.
fn block_create_request(
    block: &Block,
    parent_uri: &EntityUri,
) -> holon_core::block_ordering::BlockCreateRequest {
    holon_core::block_ordering::BlockCreateRequest::of(block, parent_uri)
}

/// Hand one buffered chunk of creates to the ordering authority and apply the
/// per-block bookkeeping its `persisted` flags dictate — the same bookkeeping
/// the per-block call sites did, in the same (document) order.
async fn flush_pending_creates(
    ordering: &dyn BlockOrdering,
    pending: &mut Vec<PendingCreate>,
    operations: &mut Vec<(String, holon_api::StorageEntity)>,
    created_ids: &mut Vec<String>,
    consolidator_creates: &mut usize,
    consolidator_create_ids: &mut Vec<String>,
    has_structural_changes: &mut bool,
) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let requests: Vec<holon_core::block_ordering::BlockCreateRequest> =
        pending.iter().map(|p| p.request.clone()).collect();
    ingest_progress::record_create_commit();
    let persisted = ordering
        .create_in_tree_batch(&requests)
        .await
        .map_err(|e| anyhow::anyhow!("create_in_tree_batch({} block(s)): {e:#}", requests.len()))?;
    anyhow::ensure!(
        persisted.len() == requests.len(),
        "create_in_tree_batch returned {} flag(s) for {} request(s)",
        persisted.len(),
        requests.len()
    );
    for (entry, persisted) in pending.drain(..).zip(persisted) {
        let id = entry.request.id;
        match entry.kind {
            PendingCreateKind::Fresh(params) => {
                if persisted {
                    *consolidator_creates += 1;
                    consolidator_create_ids.push(id.to_string());
                } else {
                    operations.push(("create".to_string(), params));
                }
            }
            PendingCreateKind::Reseed => {
                if persisted {
                    *has_structural_changes = true;
                    created_ids.push(id.to_string());
                    *consolidator_creates += 1;
                    consolidator_create_ids.push(id.to_string());
                    tracing::info!(
                        block_id = %id,
                        parent = %entry.request.parent_id,
                        "re-seeded pre-Loro vault block into the Loro tree"
                    );
                } else {
                    anyhow::bail!(
                        "re-seed of {id} under {}: the tree backing declined it, but a re-seed \
                         runs only under an Upstream consolidator, whose authority takes every \
                         create or refuses it",
                        entry.request.parent_id
                    );
                }
            }
        }
    }
    Ok(())
}

/// Where an absent (drop-candidate) block lives now, as far as the AUTHORITY
/// can say.
///
/// The three answers were once one `Option<PathBuf>`, and collapsing them is
/// what turned a benign condition into a data-loss veto: "the authority has no
/// record of this block" and "the authority knows exactly where it is, but that
/// owner names no file" are opposite findings that both used to read as `None`.
enum AbsentOwner {
    /// The authority holds the block and this file owns it now.
    File(PathBuf),
    /// The authority does not hold this block AT ALL. Nothing proves it
    /// survived anywhere — the row-28 truncation shape, and the one case that
    /// must veto.
    AuthorityLost,
    /// The authority holds the block, but the page owning it names no file — a
    /// virtual seed/layout doc, or an ancestor chain containing no page. The
    /// block is accounted for; there is simply no sibling file whose bytes
    /// could ground it, so this is not evidence of loss.
    OwnerHasNoFile,
}

/// Why a file is quarantined from write-back.
///
/// The causes are disproven by different evidence, which is the whole reason
/// the tag exists: an ingest failure is a claim about the DB holding a
/// truncated PREFIX, and only a clean re-ingest can retire it. A write-back
/// veto is a claim about ONE render being lossy, and the removal guard — the
/// very check that raised it — retires it directly the next time it passes
/// fully grounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuarantineCause {
    /// `ingest_file` returned `Err` partway. Clears only on a fully-successful
    /// ingest.
    Ingest,
    /// The format adapter refused the file's bytes ([`AdapterRefusal`]), so the
    /// DB still holds what the bytes before them gave. Clears on the next
    /// successful read, which includes bytes equal to the last projection.
    Refused,
    /// The ADR 0025 removal guard vetoed a render. Clears when a later render
    /// of the same file passes the guard with every absence grounded.
    WritebackVeto,
}

/// Consecutive gate skips showing the SAME holder-vs-authority difference
/// before write-back for that document is disclosed as degraded.
///
/// Counted on an unchanged difference, never on skips alone: a legitimate fold
/// moves one member per diff, so its difference shrinks on every skip and the
/// run never reaches 1. A difference that repeats is a holder that has stopped
/// converging — the dropped-CDC-row case — which no amount of waiting fixes.
/// That makes the threshold independent of burst size and machine load, so it
/// cannot become a load-dependent flake.
const GATE_SKIPS_BEFORE_DEGRADED: u32 = 8;

/// Consecutive gate skips showing the same difference before the document is
/// re-synced from the AUTHORITY instead of waited on any longer.
///
/// Separate from [`GATE_SKIPS_BEFORE_DEGRADED`] and counted differently — this
/// one does NOT require the trigger to carry new content, because the failure
/// it exists for is precisely the one where no further content arrives: a
/// dropped feed delta (a panicked fold worker) leaves the holder permanently
/// short, and a gate that only ever waits then turns a transient upstream
/// glitch into a file that is silently stale forever.
const GATE_SKIPS_BEFORE_AUTHORITY_RESYNC: u32 = 8;

/// What the fold-completeness gate decided about one render attempt.
enum FoldVerdict {
    /// Holder and authority agree; render.
    Complete,
    /// Mid-fold. Skip — the diff that resolves it is in flight.
    Incomplete,
    /// The SAME difference has survived long enough that nothing is in flight
    /// any more. Waiting is no longer safe, so hand the document to the
    /// authority-sourced recovery pass rather than leave disk stale.
    Stalled,
}

/// One document's fold-completeness gate history.
#[derive(Debug)]
struct GateSkipState {
    /// The symmetric difference between holder and authority, rendered as a
    /// stable string so "the same difference again" is a cheap comparison.
    difference: String,
    consecutive: u32,
    /// Same-difference skips counted UNCONDITIONALLY (see
    /// [`GATE_SKIPS_BEFORE_AUTHORITY_RESYNC`]).
    consecutive_any: u32,
    /// The authority re-sync has already been asked for this episode; asking
    /// again on every subsequent event would re-arm the debounced bulk pass
    /// forever.
    resync_requested: bool,
    /// One WARN per skip EPISODE, not per skip: a 100-block homing burst
    /// gate-skips ~99 times for one document and each skip is normal.
    warned: bool,
    escalated: bool,
}

/// Outcome of grounding a write-back's absent (drop-candidate) blocks against
/// the sibling files they may have de-inlined into.
///
/// `siblings` is the surviving-projection union (each distinct sibling file's
/// on-disk content). `moved` is the id of every absent block the AUTHORITY now
/// places in a different file — grounded by that verdict alone, because the
/// destination's write-back may not have run yet and waiting on its bytes would
/// make the guard's answer depend on which file converges first.
/// `unresolvable` is the id of every absent block whose
/// own-file path could NOT be resolved because `name_chain` failed loud (a
/// prohibited page-under-non-page topology; BugFunnel row 23 / row 29). A
/// non-empty `unresolvable` set means write-back genuinely CANNOT prove where
/// those blocks went. Every ungrounded drop vetoes, so this set does not change
/// the VERDICT; it is kept separate because a grounding failure and a plain
/// removal need different diagnoses — this one names a prohibited topology
/// (the first-boot 6,245-line Projects.org destruction was a storm of them).
/// `authority_lost` is the id of every absent block the authority no longer
/// holds at all: nothing places it anywhere, so nothing can prove it survived.
/// It is tracked rather than skipped because the `siblings` byte union would
/// otherwise re-ground it from a stale destination file — grounding a block the
/// authority has LOST against bytes written before it was lost is exactly the
/// row-28 truncation shape the resolution check exists to refuse.
#[derive(Debug, Default)]
struct SiblingGrounding {
    siblings: Vec<(PathBuf, String)>,
    moved: HashSet<String>,
    unresolvable: Vec<String>,
    authority_lost: Vec<String>,
}

/// The proof that let a page's stale home be deleted — or the reason there was
/// none. Only the two proven variants reach an `fs.remove`; `Refused` carries
/// the disclosure text, so a refusal can never be silent.
enum StaleHomeOwner {
    /// The file's bytes are exactly what we last projected to that path.
    OurLastProjection,
    /// The file's `#+ID:` header still names this page as its document root.
    StillRootsThisPage,
    Refused(String),
}

impl std::fmt::Display for StaleHomeOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OurLastProjection => f.write_str("bytes match our last projection"),
            Self::StillRootsThisPage => f.write_str("header still roots this page"),
            Self::Refused(reason) => write!(f, "REFUSED: {reason}"),
        }
    }
}

/// The proof that let a VANISHED file's document be cascade-deleted — or the
/// reason there was none. The disk twin of [`StaleHomeOwner`]: that one gates a
/// delete of bytes, this one gates a delete of the blocks those bytes held.
/// Only the two proven variants reach a `delete_in_tree`; `Refused` carries the
/// disclosure text, so a refusal can never be silent.
enum CascadeAuthority {
    /// The vanished file's own last projection named this document as its root.
    ItsOwnLastProjection,
    /// Our home record puts this document's file at exactly the vanished path.
    OurHomeRecord,
    Refused(String),
}

impl std::fmt::Display for CascadeAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ItsOwnLastProjection => {
                f.write_str("its own last projection rooted this document")
            }
            Self::OurHomeRecord => f.write_str("our home record puts this document's file here"),
            Self::Refused(reason) => write!(f, "REFUSED: {reason}"),
        }
    }
}

/// What a home-recording site knows about a read-only document's blocks.
///
/// [`ReadOnlyMembers`] is the only currency, and it can be built only from the
/// file's own account of itself, so a site that has no such account cannot
/// declare one.
enum HomeMembership {
    /// The file's blocks, from the parse that read it or from the `file` row a
    /// previous parse stamped.
    Declared(ReadOnlyMembers),
    /// This site only moved the home, or the path's format is writable and
    /// holds no read-only membership at all.
    Untouched,
}

/// A file whose ingest bound blocks to ids the file does not carry yet.
struct UnstampedFile {
    bytes: String,
    /// The stalled render of `bytes`: the same blocks, named by the ids the
    /// store holds them under. The ingest's removal guard proved it drops none.
    stamped: String,
}

pub struct FileSyncController {
    /// What we last wrote to (or confirmed on) disk, per file.
    /// Uses CanonicalPath to resolve macOS /var → /private/var symlinks,
    /// so scan_org_files and file watcher events match the same key.
    /// Session-only, populated lazily on first miss.
    last_projection: HashMap<CanonicalPath, String>,

    /// Phase 1 fast-path: `sha256(RENDERER_VERSION || render(parsed_blocks))`
    /// per file, persisted via `file.content_hash`. Populated at startup
    /// from `block_reader.load_file_projections()` so a cold boot of an
    /// unchanged vault skips block-table batches entirely (parses + renders +
    /// hashes, then compares — no SQL writes when the hash matches).
    last_projection_hash: HashMap<CanonicalPath, String>,

    /// The hash of the base the previous run left in `.holon/bases/`, from
    /// its `file` row. Read ONLY to seed a cold boot's diff base, and only for
    /// a file whose bytes changed: without that base the base comes from the
    /// store, and a file left behind its store then reads as an external
    /// removal of the store's own unwritten edit. Each entry is superseded by
    /// `last_projection` as soon as this session writes or reads that file.
    booted_base_hash: HashMap<CanonicalPath, String>,
    /// The name chain each page had when its file last followed it. A page's
    /// file only takes another spelling when this chain changes.
    followed_chains: HashMap<EntityUri, Vec<String>>,
    /// The writes that did not end, by file. The Intent, the `file` row and the
    /// exchange temp path hold the same facts across a restart.
    open_exchanges: HashMap<CanonicalPath, OpenExchange>,
    /// The page and base of a file that moved onto a page whose exchange was
    /// open: its row keeps the exchange until the exchange ends.
    moved_homes_owed: HashMap<CanonicalPath, (EntityUri, String)>,

    /// The bytes Holon last wrote to each file, device-local beside the
    /// projection. Loaded lazily — a base is read only when a file's bytes no
    /// longer hash to what its row recorded.
    base_sidecars: crate::base_sidecar::BaseSidecars,

    /// The files whose `file` row this session wrote with the empty hash and
    /// no read-only members. A write-back records the empty hash before it
    /// writes, so a crash before the real hash is recorded leaves a row that
    /// arms no boot skip; [`stamp_written_hashes`](Self::stamp_written_hashes)
    /// records the real one when the loop is idle and at a clean stop.
    empty_hash_rows: HashMap<CanonicalPath, EmptyHashRow>,

    /// The document each file projected to, as the last ingest recorded it.
    /// Loaded from the same `file` rows as the hashes above. For a format whose
    /// content embeds no id ([`holon_core::DocumentIdentity::ByRecordedHome`])
    /// it is the only name the cold-boot skip has for the document; for a
    /// refused file or a file without an id it is a claim on the page.
    last_projection_doc: HashMap<CanonicalPath, EntityUri>,

    /// The read-only block membership persisted beside each
    /// `file.content_hash`, loaded at startup by the same read. A boot that
    /// takes the fast path above never parses the file, so this is the ONLY
    /// place its membership can come from — rebuilding it from the store would
    /// be the parent walk this registry exists to delete.
    persisted_read_only_blocks: HashMap<CanonicalPath, Vec<EntityUri>>,

    /// The refusal each `file` row holds, loaded at startup and kept equal to
    /// the rows by every refusal write.
    persisted_refusals: HashMap<CanonicalPath, crate::sync_ports::IngestRefusal>,
    /// Pages whose refused file reads again: a rename that waited for it is
    /// due.
    readable_again: Vec<EntityUri>,

    /// The `file` rows could not be read at startup, so no file this session
    /// has not ingested itself is known to hold a page.
    recorded_homes_unknown: bool,

    /// Cheap dirty-check signature `(mtime, size)` per tracked path. Used by
    /// `poll_external_changes` to skip the expensive `read_to_string` when
    /// `stat()` shows the file hasn't changed since we last looked. Updated
    /// after every read so subsequent polls compare against the post-read
    /// state. A missing entry forces a full read (treats the path as dirty).
    disk_signatures: HashMap<CanonicalPath, (std::time::SystemTime, u64)>,

    /// Phase 3: the org reconciler's per-file diff **base** — the parsed block
    /// snapshot of `last_projection[file]` (or the consolidated store on cold
    /// boot). The `on_file_changed` diff reads its "old" side from here through
    /// the [`BaseStore`] seam instead of re-parsing `last_projection` or
    /// special-casing the first-run cache read. In-memory (re-seeded per file
    /// each session from the consolidated store), keyed `BaseKey{org, file}`.
    base_store: SyncBaseStore,

    /// The exact `last_projection` string each `base_store` entry was parsed
    /// from. The base for a file is fresh iff this matches the current
    /// `last_projection[file]`; otherwise it is re-parsed. This keys freshness
    /// on content, so the base can never desync from `last_projection` no
    /// matter which render path last updated it.
    base_source: HashMap<CanonicalPath, String>,

    /// The write-back render itself, shared with inspection callers (the
    /// `render_org` MCP tool) so "what write-back would produce" is
    /// answered by the code that produces it.
    renderer: Arc<crate::writeback_render::WritebackRenderer>,

    /// Reads blocks by document ID.
    block_reader: Arc<dyn BlockReader>,

    /// Document entity CRUD (decoupled from Turso).
    doc_manager: Arc<dyn DocumentManager>,

    /// Root directory for org files.
    root_dir: PathBuf,

    /// The folder of `undone-deletions.json`, as the caller gave it.
    undone_deletions_dir: PathBuf,

    /// Callback to register doc_id → path aliases in the storage layer.
    /// Set by the DI wiring when Loro is available.
    alias_registrar: Option<Arc<dyn AliasRegistrar>>,

    /// The file this controller currently believes homes each document — the
    /// doc-keyed twin of `last_projection` (which is path-keyed and so cannot
    /// answer "where did this page live BEFORE its title changed?").
    ///
    /// A page rename derives a NEW path from the new title, so retiring the old
    /// file needs the previous one. `alias_registrar` also holds that mapping,
    /// but it is a Loro-backed seam the composition root wires only when CRDT
    /// storage is enabled — in SqlOnly it is `None`, and
    /// sourcing the previous home from it alone left every renamed page
    /// DOUBLE-HOMED (`inv-every-page-has-its-own-file`). This map is
    /// mode-independent: the controller is the sole writer of page files, so it
    /// can always record where it put one.
    doc_home: DocHomes,

    /// The read-only slice of `doc_home`, published upward. The controller is
    /// the only component that knows both a document and the file homing it,
    /// so it is the only one that can tell the operation dispatcher which
    /// documents may not be written.
    read_only_docs: Option<Arc<ReadOnlyDocuments>>,

    /// The user's command after each file write (from holon.toml).
    post_write_command: Option<PostWriteCommand>,

    /// Binary image data provider (Loro-backed). Used to materialize image
    /// files to disk on render and ingest them from disk on parse.
    image_data: Option<Arc<dyn ImageDataProvider>>,

    /// The vault's registered file formats. Every parse / render / identity
    /// question is routed to the adapter claiming THAT file's extension, so
    /// one vault can hold `.org` pages and `.cook` recipes at once.
    formats: Arc<FormatRegistry>,

    /// Positional-intent writer. Used during disk-order replay to move
    /// misaligned blocks into the position recorded in the org file.
    ordering: Arc<dyn BlockOrdering>,

    /// Writer for the declared-type rows an adapter derives from a file
    /// (`recipe`, `ingredient_use`). Absent in wirings below the operation
    /// dispatcher; a parse that emits rows with no sink is then a loud refusal,
    /// never a silent drop.
    typed_row_sink: Option<Arc<dyn TypedRowSink>>,

    /// Downstream convergent feed (consolidator → SQL sink). Present when a
    /// separate consolidator owns block storage; `None` when the SQL store
    /// itself is the consolidator (degraded mode). After sending create /
    /// relocate intents during a scan, the controller `flush()`es this so the
    /// sink rows are written by the projection — the single sink-writer — never
    /// by org directly.
    downstream: Option<Arc<dyn DownstreamProjection>>,

    /// Disk access port (ADR 0011). Real fs in production; in-memory in tests.
    fs: Arc<dyn FileSystem>,

    /// Per-document membership, folded from the `home_by` combinator's
    /// [`BlockDelta`] stream. Declared derived data: the controller applies the
    /// diffs and reads the result, and maintains nothing itself.
    ///
    /// Seeded in production by a fresh combinator subscription (`MapDiff::
    /// Replace` fans out one `Upsert` per block), at boot and at every
    /// supervisor restart alike. Drivers with no block feed seed it through
    /// [`seed_holder_from_authority`](Self::seed_holder_from_authority).
    holder: HashMap<EntityUri, DocOrder>,

    /// Per-document ids the holder has retracted since that document's last
    /// successful write-back — the grounding
    /// [`veto_ungrounded_removals`](Self::veto_ungrounded_removals) needs to
    /// tell a sanctioned departure from data loss. Drained when the write
    /// lands.
    ///
    /// Accumulated rather than read from the triggering delta because one
    /// write-back can follow several retractions (a subtree re-home emits one
    /// `Remove` per descendant, and only the last of them renders).
    pending_removals: HashMap<EntityUri, HashSet<String>>,

    /// Files whose ingest normalization the write-back net has not written
    /// yet, while they still hold the bytes that ingest parsed.
    unstamped: HashMap<CanonicalPath, UnstampedFile>,

    /// Merges a block's text that both the file and Holon changed since the
    /// base. Without it such an ingest fails.
    text_merge: Option<Arc<dyn ThreeWayTextMerge>>,

    /// Inc 3: authoritative "is this a registered shared-subtree mount?" seam.
    /// Consulted before skipping ingest of a file whose parsed content LOOKS
    /// like a mount, so a hand-authored `:share-role: mount:` file is not
    /// silently skipped (data loss). `None` (SqlOnly / tests) ⇒ never skip.
    mount_registry: Option<Arc<dyn MountRegistry>>,

    /// Discloses a shared subtree that reached a write attempt without a file
    /// of its own. Lives HERE, on the write-back path, because only a real
    /// write proves an edit needed to reach disk — the block feed cannot tell
    /// an edit from a re-projection of content it just ingested.
    share_disclosure: Option<Arc<dyn ShareWritebackDisclosure>>,

    /// Shares already disclosed this session, so one wiring gap is one banner
    /// however many times its file is written.
    share_disclosed: HashSet<String>,
    /// C2b history port (R3b): records ONE `block_history` op_group for a
    /// genuinely-new doc/day PAGE created by RUNTIME org-ingest. `None` when no
    /// Turso history store is wired. Never records during the initial cold-boot
    /// scan (see `in_initial_scan`), so a vault load does not flood history.
    history: Option<Arc<dyn holon_api::HistoryStore>>,
    /// Clock for the ingest history event's `at_millis`, the undone-deletion
    /// sidecar and conflict-copy names.
    clock: Arc<dyn holon_api::Clock>,

    /// Strategy deciding, per minted id-less headline, remap-onto-twin
    /// vs mint (the matching spectrum). Defaults to [`TieredMatcher`]
    /// (T1 exact position, guarded against wrong-twin re-home + T3
    /// content-unique-in-document + T2 descendant-subtree-signature /
    /// relative-position pairing, per RULING A2); `with_block_matcher` swaps
    /// in a different tier (e.g. the narrower [`PositionalExactMatcher`] for
    /// tests).
    block_matcher: Arc<dyn BlockMatchStrategy>,

    /// Initial-scan feed-barrier batching (boot ingest latency, Options 0+1).
    /// `None` in steady state — each runtime `on_file_changed` pays its own
    /// per-file `wait_for_blocks_in_feed` barrier (unchanged). `Some(buf)` only
    /// between [`begin_initial_scan`](Self::begin_initial_scan) and
    /// [`finish_initial_scan`](Self::finish_initial_scan): the per-file feed
    /// waits (sites A and C) instead push their expected ids into `buf` and
    /// skip the wait, so the whole cold-boot vault ingests without N×(≤2s)
    /// round-trips; `finish_initial_scan` then does ONE convergence wait
    /// over the union before `signal_ready`. `block_raw` is written
    /// synchronously per file, so the per-file `get_blocks` count-check
    /// (the intra-file write-success gate) and wait B (`ordering.children`,
    /// the ordering-authority propagation gate) stay in place and cover
    /// correctness; only the sidebar-facing `block`-matview `LiveData` feed
    /// is deferred to end-of-scan. Scoped to the initial scan —
    /// runtime edits keep the per-edit barrier and its fail-loud stall
    /// detection.
    scan_feed_ids: Option<Vec<String>>,

    /// Read-only files the boot left to the watch loop that it has not
    /// ingested yet ([`defer_to_backlog`](Self::defer_to_backlog)).
    backlog_pending: HashSet<CanonicalPath>,
    /// The feed ids the backlog's ingests buffered for the one convergence
    /// wait in [`finish_backlog`](Self::finish_backlog).
    backlog_feed_ids: Vec<String>,
    /// Set only while [`ingest_backlog_file`](Self::ingest_backlog_file) runs,
    /// so a runtime ingest between two backlog files keeps its own barrier.
    in_backlog_ingest: bool,
    /// Minted once and taken by the watch loop
    /// ([`take_ingest_writer`](Self::take_ingest_writer)).
    ingest_writer: Option<IngestWriter>,

    /// Write-back quarantine (dogfood 2026-07-10 region data-loss guard). A
    /// file whose ingest FAILED partway (`ingest_file` returned `Err` — a
    /// rejected block op, a parsed-vs-landed count mismatch, a stalled
    /// feed) is recorded here so no write-back path re-renders it from the
    /// DB. The DB holds only a PREFIX of the file's blocks after a partial
    /// ingest, so rendering it would overwrite the on-disk file with a
    /// truncated view — silent data loss. A quarantined file is skipped by
    /// every write-back until its cause is disproven (see [`QuarantineCause`]).
    /// Keyed by the same `CanonicalPath` as `last_projection`.
    quarantined: HashMap<CanonicalPath, QuarantineCause>,
    /// Refused files back at their Base that keep their refusal, with the
    /// `OnDisk`, `Base` and `Authority` hashes of the look that said so.
    refused_at_rest: HashMap<CanonicalPath, [Option<String>; 3]>,

    /// Files whose hold ended and whose page may still owe the move to the
    /// name of its title, which a held file does not make.
    holds_ended: Vec<CanonicalPath>,

    /// Read-only-tier files already reported as non-candidates for the
    /// debounced re-render. The skip is a healthy steady state, not an event,
    /// so it is disclosed once per file instead of on every burst.
    readonly_rerender_skipped: HashSet<CanonicalPath>,

    /// Per-document fold-completeness gate history. Present only while a
    /// document is mid-skip; the entry is dropped the moment its holder matches
    /// the authority, and the whole map is dropped on a supervisor `Reset`
    /// (the holder it describes is gone, so its skip run means nothing).
    gate_skips: HashMap<EntityUri, GateSkipState>,
    /// The documents whose fold stall is disclosed; their next write lifts it.
    fold_stalls: HashSet<EntityUri>,

    /// Disclosure seam for write-back being degraded. The gate uses it to
    /// escalate a document whose holder has permanently stopped converging;
    /// absent in test/no-Turso containers, where the escalation is audible in
    /// the log only.
    writeback_disclosure: Option<Arc<dyn WritebackDisclosure>>,
    /// Quarantined files whose write-back skip has already been logged at
    /// ERROR once. Repeat skips log at `debug` — one loud disclosure per
    /// quarantine episode, not an ERROR flood on every subsequent write-back
    /// attempt (real-vault boot 2026-07-12: hundreds of identical lines).
    /// Cleared alongside `quarantined` when a clean re-ingest lifts the
    /// quarantine. Interior mutability because `note_quarantine_skip` is a
    /// `&self` read used from immutable contexts.
    quarantine_skip_logged: std::sync::Mutex<HashSet<CanonicalPath>>,

    /// `(entity, site)` pairs already disclosed loudly, so a condition that is
    /// permanent for the session is not re-logged on every CDC event (the EROFS
    /// `writeback_readonly` precedent). Keyed by site because one site's
    /// success must not mute another site's still-failing diagnosis.
    failure_disclosed: std::sync::Mutex<HashSet<(EntityUri, &'static str)>>,

    /// The pages that a notice says have no file, each with the path that is
    /// another page's file.
    without_file: std::sync::Mutex<HashMap<EntityUri, PathBuf>>,

    /// Copy-on-write seed docs (`holon_api::is_seed_layout_doc`, e.g.
    /// `block:__default__`) stay VIRTUAL through boot: the boot seed/re-seed
    /// writes them into Loro from the current asset, and those writes must NOT
    /// auto-materialize a vault `.org` file (that file-pin is the F4
    /// stale-seed bug). `true` from construction until
    /// [`finish_boot_seeding`](Self::finish_boot_seeding) is called at the end
    /// of the boot ingest (after `materialize_missing_page_files`). Once
    /// `false`, a genuine runtime user edit to a seed doc DOES materialize its
    /// file — the copy-on-write moment, after which the file wins and
    /// re-seeding is suppressed.
    boot_seeding: bool,

    /// Pristine (shipped-asset) render of each VIRTUAL seed doc
    /// (`holon_api::is_seed_layout_doc`), keyed by its file path. Recorded
    /// during boot (when the store still equals the freshly (re-)seeded asset)
    /// and used AFTER boot as the copy-on-write baseline: a seed doc whose
    /// render still equals its pristine value stays virtual (no file written);
    /// a diverged render — a real user edit — materializes the file. This
    /// content baseline (not a boot/after time flag alone) is what makes the
    /// gate RACE-FREE: a late boot-seed delta arriving after `boot_seeding`
    /// flips still renders == pristine, so it is not mistaken for a user edit.
    seed_pristine: HashMap<CanonicalPath, String>,

    /// Paths whose write-back hit a persistent read-only-filesystem error
    /// (EROFS, os error 30) — e.g. a relay/synthetic doc whose resolved path
    /// has no writable backing file, or a vault on a read-only mount. The
    /// FIRST failure logs a loud, information-rich ERROR (doc_id, path, cause)
    /// and records the path here; every subsequent CDC event for that path
    /// SKIPS the write instead of re-issuing the doomed syscall (real-vault
    /// boot 2026-07-22: `Read-only file system (os error 30)` on EVERY CDC
    /// event). Disclosed degraded mode (Fail Loud, Never Fake): one loud
    /// disclosure, then a quiet skip. The SOLE resume trigger is a successful
    /// `ingest_file` of the path (runtime re-ingest via `on_file_changed`, or
    /// a boot re-scan): that path re-resolves the doc identity and
    /// re-registers its alias before clearing the mark, proving the file is
    /// writable-backed again. A pure relay/synthetic doc that is never
    /// ingested (no on-disk `.org`) intentionally never clears — there is no
    /// writable file to resume write-back to.
    writeback_readonly: HashSet<CanonicalPath>,

    /// The per-file write-back net: it owns each file's write-back state and
    /// decides when to read the disk and when to write it.
    net: holon_net_shell::Shell,
    /// Renders the next `CatchUpWrite` of a document writes.
    owed: HashMap<EntityUri, writeback::Owed>,
    /// Documents whose ingest owes a normalization write: their next `Base`
    /// records the `INGESTED` authority.
    write_owed: HashSet<EntityUri>,
    /// The outcome of the last net ingest of each document, for the
    /// [`on_file_changed`](Self::on_file_changed) that asked for it.
    ingest_results: HashMap<EntityUri, Result<IngestOutcome>>,
    disk_generations: crate::writeback_net::DiskGenerations,
    /// The write-back stall shown for each document: its path and cause.
    stall_disclosed: HashMap<EntityUri, (PathBuf, String)>,
    /// Documents cascade-deleted because their file vanished, until they gain
    /// a home or a block again. Their departures have no file left to reach.
    vanished: HashSet<EntityUri>,
    /// The `vault-file-emptied` condition shown for each document: its path
    /// and the hash of the empty text.
    refused_disclosed: HashMap<EntityUri, (PathBuf, String)>,
    /// The file an `AcceptRemoval` is ingesting: its emptiness is read.
    accepting_removal: Option<CanonicalPath>,

    /// Ingest quarantine for NEW-file discovery (`poll_new_files`, Inc 3b). A
    /// freshly-discovered file whose ingest FAILED — or that was REFUSED for a
    /// duplicate `#+ID:` — is recorded here as an [`IngestSkip`], so a single
    /// poisoned or refused org file is NOT re-attempted (and NOT re-logged) on
    /// every discovery tick -- before this, one poison aborted the whole walk
    /// with `?`, so every later healthy file was never ingested and each
    /// tick re-hit the same poison first. The entry is dropped the moment the
    /// file CHANGES, re-ingests cleanly, or — for a refusal — its claimant
    /// leaves disk. This is the disk->DB (ingest-side) counterpart
    /// of the DB->disk write-back [`quarantined`](Self::quarantined) set.
    ingest_quarantine: HashMap<CanonicalPath, IngestSkip>,
    /// Files already reported once for an identity problem, keyed by
    /// `(path, condition)`. By path, not by id: two strays can collide with the
    /// same owner, and each is its own thing for the user to fix. By condition
    /// too: a duplicate-claim report must not mute a later unreadable-claimant
    /// report for the same file, which is a different fault with a different
    /// remedy.
    duplicate_id_disclosed: HashSet<(CanonicalPath, &'static str)>,

    /// Which file declares each block `:ID:` slug, for the block-level twin of
    /// the duplicate-`#+ID:` refusal (D102.a).
    ///
    /// A slug is a document-scoped name that two files can both author — a
    /// stale copy, a hand-pasted subtree — and the id-keyed diff then merges
    /// the two files' headlines into ONE document. Refusing the second file
    /// needs to know which file claimed each slug first, which is exactly this
    /// map. Replaced wholesale per file on every ingest, so a block that moved
    /// out of a file stops being claimed by it.
    block_home: HashMap<EntityUri, CanonicalPath>,

    /// Blocks on disk in more than one file (D229.b), keyed by block id. Every
    /// copy stays on disk and a `block_in_two_files` condition stands until an
    /// ingest leaves the block in one file.
    copies: HashMap<EntityUri, BlockCopies>,

    /// The blocks the owner's own ingest saw leave its file (or its file
    /// deleted), while the files holding their copies are ingested to adopt
    /// them. The only evidence of a release: a block Holon never wrote to a
    /// file cannot leave it.
    released: HashMap<EntityUri, Release>,

    /// Set while a file that released blocks runs the ingests of the files
    /// that adopt them. Such an ingest queues the adopters of its own
    /// releases in `adopt_queue` instead of starting them.
    adopting: bool,
    adopt_queue: Vec<(Vec<CanonicalPath>, HashMap<EntityUri, Release>)>,

    /// Blocks deleted in Holon that a file with a copy of them brought back,
    /// by that file. Disclosed until the block leaves the file.
    kept_after_delete: HashMap<EntityUri, CanonicalPath>,

    /// Blocks whose deletion from their own file Holon undid because another
    /// file holds a copy of them. Disclosed until the block is in no copy file
    /// any more, whatever the reason; then the deletion stands.
    undone_deletions: HashMap<EntityUri, UndoneDeletion>,
    /// Undone deletions that ended while one of their files, as Holon last
    /// wrote or read it, still holds the block: the change that ends them has
    /// not reached that file yet. The vault record keeps them until it has,
    /// so the boot after a crash settles them again.
    ending_undone: HashMap<EntityUri, EndingUndone>,
    /// The undone deletions as last written beside the Loro snapshot.
    persisted_undone: Vec<crate::undone_deletions_file::UndoneDeletionRecord>,
    /// The pages Holon ships, as file name and text.
    seed_assets: Vec<(PathBuf, String)>,
    /// The conflict copies this controller saved, by the file they copy.
    conflict_copies: HashMap<CanonicalPath, Vec<PathBuf>>,

    /// During the initial scan: the vault files by each block id their text
    /// carries, read once when an ingest first releases blocks.
    scan_id_index: Option<HashMap<String, Vec<CanonicalPath>>>,

    /// What each file says about its page. A file that carries no id and was
    /// not refused has no entry.
    page_claims: HashMap<CanonicalPath, PageClaim>,
    /// The files refused because another file claims the page of their name,
    /// with that page.
    refused_pages: HashMap<CanonicalPath, EntityUri>,
    /// The files whose rows recorded one page at startup, when more than one
    /// row did.
    rival_rows: HashMap<CanonicalPath, RivalRow>,
    /// The files that returned [`IngestOutcome::WaitsForScan`].
    name_waits: HashMap<CanonicalPath, StampedRead>,
    /// The initial scan read every file, so `page_claims` is complete.
    scan_read_out: bool,
}

/// The files other than its owner's that hold a block on disk.
struct BlockCopies {
    owner_doc: EntityUri,
    /// `None` when the owner's page resolves to no file.
    owner_file: Option<PathBuf>,
    copy_files: Vec<CanonicalPath>,
    /// Every block that the copy in each of `copy_files` had at a read in this
    /// session, so that the merge can name one the user took out.
    ever_held: HashMap<CanonicalPath, HashSet<EntityUri>>,
    /// The subtree as the owner's file held it when the copy was pasted, in
    /// document order, in this session: the common ancestor of every copy and
    /// the store. `None` when the paste predates what Holon read of both files.
    base: Option<Vec<Block>>,
    /// A copy and the store were both edited apart; the user's next deletion
    /// of one of them decides.
    conflict: bool,
    /// The block was deleted in Holon; the first file holding a copy brings
    /// it back.
    owner_deleted: bool,
}

/// A block's owner let it go, and what a copy's adoption does when the copy
/// and the store were edited apart.
#[derive(Clone)]
struct Release {
    /// The document whose file let the block go.
    by: EntityUri,
    on_conflict: OnConflict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OnConflict {
    /// Keep both, the owner keeps the block, and disclose.
    Refuse,
    /// The user deleted the owner's copy: the file's copy wins.
    TakeDisk,
    /// The user moved the store's version into the file's page in Holon.
    TakeStore,
}

/// The folders a controller works in, given by the caller.
#[derive(Clone, Debug)]
pub struct SyncFolders {
    pub org: PathBuf,
    /// The folder of `undone-deletions.json`.
    pub undone_deletions: PathBuf,
}

impl SyncFolders {
    /// Every config of today: the undone deletions in the org folder's `.loro`.
    pub fn of_org_folder(org: PathBuf) -> Self {
        Self {
            undone_deletions: crate::undone_deletions_file::in_org_folder(&org),
            org,
        }
    }
}

impl FileSyncController {
    /// Construct a controller over an explicit [`FormatRegistry`]. The
    /// format-default convenience ctors live with their format crates (e.g.
    /// `holon_orgmode::new_org_sync_controller`); the engine itself is
    /// format-agnostic.
    pub fn with_formats(
        block_reader: Arc<dyn BlockReader>,
        doc_manager: Arc<dyn DocumentManager>,
        folders: SyncFolders,
        formats: Arc<FormatRegistry>,
        ordering: Arc<dyn BlockOrdering>,
        fs: Arc<dyn FileSystem>,
        clock: Arc<dyn holon_api::Clock>,
    ) -> Self {
        let SyncFolders {
            org: root_dir,
            undone_deletions: undone_deletions_dir,
        } = folders;
        // Canonicalize root_dir so strip_prefix works with canonical file paths
        // (macOS: /var → /private/var symlink resolution).
        let root_dir = CanonicalPath::new(&root_dir).into_path_buf();
        let renderer = Arc::new(crate::writeback_render::WritebackRenderer::new(
            block_reader.clone(),
            doc_manager.clone(),
            formats.clone(),
        ));
        Self {
            last_projection: HashMap::new(),
            last_projection_hash: HashMap::new(),
            booted_base_hash: HashMap::new(),
            followed_chains: HashMap::new(),
            open_exchanges: HashMap::new(),
            moved_homes_owed: HashMap::new(),
            base_sidecars: crate::base_sidecar::BaseSidecars::new(&root_dir, fs.clone()),
            empty_hash_rows: HashMap::new(),
            last_projection_doc: HashMap::new(),
            persisted_read_only_blocks: HashMap::new(),
            persisted_refusals: HashMap::new(),
            readable_again: Vec::new(),
            recorded_homes_unknown: false,
            disk_signatures: HashMap::new(),
            base_store: SyncBaseStore::in_memory(),
            base_source: HashMap::new(),
            renderer,
            block_reader,
            doc_manager,
            root_dir,
            undone_deletions_dir,
            alias_registrar: None,
            doc_home: DocHomes::default(),
            read_only_docs: None,
            post_write_command: None,
            image_data: None,
            formats,
            ordering,
            typed_row_sink: None,
            downstream: None,
            fs,
            holder: HashMap::new(),
            pending_removals: HashMap::new(),
            unstamped: HashMap::new(),
            text_merge: None,
            block_matcher: Arc::new(TieredMatcher),
            mount_registry: None,
            share_disclosure: None,
            share_disclosed: HashSet::new(),
            history: None,
            clock,
            scan_feed_ids: None,
            backlog_pending: HashSet::new(),
            backlog_feed_ids: Vec::new(),
            in_backlog_ingest: false,
            ingest_writer: Some(IngestWriter(())),
            quarantined: HashMap::new(),
            refused_at_rest: HashMap::new(),
            holds_ended: Vec::new(),
            readonly_rerender_skipped: HashSet::new(),
            gate_skips: HashMap::new(),
            fold_stalls: HashSet::new(),
            writeback_disclosure: None,
            quarantine_skip_logged: std::sync::Mutex::new(HashSet::new()),
            failure_disclosed: std::sync::Mutex::new(HashSet::new()),
            without_file: std::sync::Mutex::new(HashMap::new()),
            boot_seeding: true,
            seed_pristine: HashMap::new(),
            writeback_readonly: HashSet::new(),
            net: holon_net_shell::Shell::new(crate::writeback_net::net())
                .expect("the write-back net loads"),
            owed: HashMap::new(),
            write_owed: HashSet::new(),
            ingest_results: HashMap::new(),
            disk_generations: Default::default(),
            stall_disclosed: HashMap::new(),
            vanished: HashSet::new(),
            refused_disclosed: HashMap::new(),
            accepting_removal: None,
            ingest_quarantine: HashMap::new(),
            duplicate_id_disclosed: HashSet::new(),
            block_home: HashMap::new(),
            copies: HashMap::new(),
            released: HashMap::new(),
            adopting: false,
            adopt_queue: Vec::new(),
            kept_after_delete: HashMap::new(),
            undone_deletions: HashMap::new(),
            ending_undone: HashMap::new(),
            persisted_undone: Vec::new(),
            seed_assets: Vec::new(),
            conflict_copies: HashMap::new(),
            scan_id_index: None,
            page_claims: HashMap::new(),
            refused_pages: HashMap::new(),
            rival_rows: HashMap::new(),
            name_waits: HashMap::new(),
            scan_read_out: false,
        }
    }

    /// Enter initial-scan mode: the per-file feed barriers (sites A and C in
    /// `on_file_changed`) buffer their expected ids instead of waiting, so the
    /// cold-boot vault ingests without N×(≤2s) feed round-trips. Must be paired
    /// with [`finish_initial_scan`](Self::finish_initial_scan), which drains
    /// the buffer with one convergence wait. Boot ingest latency, Option 1.
    pub fn begin_initial_scan(&mut self) {
        self.scan_feed_ids = Some(Vec::new());
    }

    /// The files that wait for the rest of the initial scan, for the caller to
    /// pass to [`on_file_changed`](Self::on_file_changed) again. Call it when
    /// the scan has read every file, before
    /// [`finish_initial_scan`](Self::finish_initial_scan).
    pub fn take_waiting_files(&mut self) -> Vec<PathBuf> {
        self.scan_read_out = true;
        self.name_waits
            .keys()
            .map(|file| file.as_path_buf().clone())
            .collect()
    }

    /// End the boot seed/re-seed phase. Called once by the boot ingest after
    /// `materialize_missing_page_files`, so that from here on a runtime user
    /// edit to a copy-on-write seed doc (`holon_api::is_seed_layout_doc`)
    /// materializes its vault file (copy-on-write), while every boot-time
    /// re-seed write stayed virtual.
    pub fn finish_boot_seeding(&mut self) {
        self.boot_seeding = false;
    }

    /// Copy-on-write gate for a VIRTUAL seed doc (`is_seed_layout_doc`, e.g.
    /// `block:__default__`). Returns `true` when THIS render must NOT be
    /// written to disk (the doc stays virtual). Non-seed docs and seed docs
    /// that already own a file on disk are never gated (`false` — write
    /// normally; a present file WINS). During boot it records the pristine
    /// shipped-asset render and always skips. After boot it skips only
    /// while the render still equals that pristine baseline; a diverged
    /// render (a real user edit) falls through (`false`) to materialize the
    /// file — copy-on-write — after which the on-disk file wins.
    /// Content-based, so a late boot-seed delta (render == pristine) is
    /// never mistaken for a user edit.
    fn gate_virtual_seed_write(
        &mut self,
        doc_id: &EntityUri,
        canonical: &CanonicalPath,
        rendered: &str,
        disk_nonempty: bool,
    ) -> bool {
        if !holon_api::is_seed_layout_doc(doc_id) {
            return false;
        }
        if disk_nonempty || self.last_projection.contains_key(canonical) {
            return false;
        }
        if self.boot_seeding {
            self.seed_pristine
                .insert(canonical.clone(), rendered.to_string());
            return true;
        }
        // After boot: virtual only while still byte-identical to the pristine
        // asset render. No baseline recorded ⇒ default to virtual (never
        // auto-create a seed file we have no evidence the user changed).
        self.seed_pristine
            .get(canonical)
            .is_none_or(|pristine| pristine == rendered)
    }

    /// The vault files Holon has not read in this session, other than
    /// `except`, whose text carries the `:ID:` of a block in `released`.
    async fn unread_files_holding(
        &mut self,
        released: &HashMap<EntityUri, Release>,
        except: &CanonicalPath,
    ) -> Result<Vec<CanonicalPath>> {
        if self.scan_id_index.is_none() {
            let index = self.vault_id_index().await?;
            self.scan_id_index = Some(index);
        }
        let index = self.scan_id_index.as_ref().expect("built above");
        let mut holders: Vec<CanonicalPath> = released
            .keys()
            .filter_map(|id| index.get(id.id()))
            .flatten()
            .filter(|file| *file != except && !self.last_projection.contains_key(*file))
            .cloned()
            .collect();
        holders.sort_by(|a, b| a.as_path_buf().cmp(b.as_path_buf()));
        holders.dedup();
        Ok(holders)
    }

    /// Every vault file a format reads, by each `:ID:` value its text carries.
    async fn vault_id_index(&self) -> Result<HashMap<String, Vec<CanonicalPath>>> {
        let scanned = self
            .fs
            .scan_directory(&self.root_dir)
            .await
            .with_context(|| format!("list the vault {}", self.root_dir.display()))?;
        let mut index: HashMap<String, Vec<CanonicalPath>> = HashMap::new();
        for file in scanned.files {
            if self.formats.adapter_for(&file).is_none() {
                continue;
            }
            let text = self
                .fs
                .read_to_string(&file)
                .await
                .with_context(|| format!("read {}", file.display()))?;
            let canonical = CanonicalPath::new(&file);
            for line in text.lines() {
                let Some((key, value)) = line.trim().split_at_checked(4) else {
                    continue;
                };
                if key.eq_ignore_ascii_case(":ID:") && !value.trim().is_empty() {
                    index
                        .entry(value.trim().to_string())
                        .or_default()
                        .push(canonical.clone());
                }
            }
        }
        Ok(index)
    }

    /// Whether the controller is currently in initial-scan (feed-barrier
    /// batching) mode. `false` in steady state — used by tests to prove the
    /// scan flag does not leak past `finish_initial_scan`.
    pub fn in_initial_scan(&self) -> bool {
        self.scan_feed_ids.is_some()
    }

    /// Whether `path` waits for the user's exit choice of a hold.
    pub fn is_held(&self, path: &Path) -> bool {
        self.quarantined.get(&CanonicalPath::new(path)) == Some(&QuarantineCause::Refused)
    }

    /// Emits `action` of ShareFileBase.tla when `path` is a registered mount.
    async fn trace_mount_step(&self, action: &'static str, path: &Path) -> Result<()> {
        if !tracing::enabled!(target: SHARE_FILE_BASE, tracing::Level::TRACE) {
            return Ok(());
        }
        if let Some(disk) = self.read_if_present(path).await? {
            if let ShareProbe::RegisteredMount(..) = self.probe_share_file(path, &disk).await? {
                spec_step(action, path);
            }
        }
        Ok(())
    }

    /// Leave initial-scan mode: do exactly ONE feed-convergence wait over the
    /// union of every id the scan's deferred barriers buffered, then reset to
    /// steady state. Fail loud (never silently continue) if the `block`-matview
    /// feed goes QUIESCENT while ids are still missing — a stalled
    /// projection/CDC is a real bug. `stall_ms` is a no-progress window, not a
    /// wall-clock ceiling: as long as the feed keeps landing expected ids the
    /// wait continues (a real-vault cold boot legitimately takes minutes; the
    /// old fixed budget expired early under load, BugFunnel 2026-07-12).
    /// Called before `signal_ready` so a genuine stall becomes a scan failure.
    pub async fn finish_initial_scan(&mut self, stall_ms: u64) -> Result<()> {
        self.scan_id_index = None;
        self.scan_read_out = false;
        let mut ids = self.scan_feed_ids.take().unwrap_or_default();
        let unasked: Vec<CanonicalPath> = self.name_waits.drain().map(|(file, _)| file).collect();
        anyhow::ensure!(
            unasked.is_empty(),
            "[finish_initial_scan] {unasked:?} wait for the rest of the scan and were not read \
             in: pass the files of take_waiting_files to on_file_changed first"
        );
        ids.sort();
        ids.dedup();
        let t = std::time::Instant::now();
        let caught_up = if ids.is_empty() {
            true
        } else {
            self.wait_for_feed_progress(&ids, stall_ms).await
        };
        tracing::info!(
            target: "holon_latency",
            stage = "boot_feed_converge",
            ms = t.elapsed().as_millis() as u64,
            blocks = ids.len() as u64,
            caught_up = caught_up,
            "holon_latency",
        );
        // The once-per-boot INFO replacement for the demoted per-batch chatter:
        // matview/CDC delivery is what the readiness gate actually waits on.
        tracing::info!(
            "[InitialScan] feed convergence: {} block(s) in {}ms (caught_up={})",
            ids.len(),
            t.elapsed().as_millis(),
            caught_up,
        );
        // Steady-state guard: the scan flag must not leak past finish.
        debug_assert!(
            self.scan_feed_ids.is_none(),
            "scan_feed_ids must be None after finish_initial_scan"
        );
        if !caught_up {
            let present = self.block_reader.blocks_in_feed_count(&ids).await;
            anyhow::bail!(
                "[finish_initial_scan] block feed did not converge — no progress for {stall_ms}ms \
                 with {} of {} expected id(s) still missing — projection/CDC stalled during the \
                 initial scan",
                ids.len() - present,
                ids.len()
            );
        }
        Ok(())
    }

    /// Leave `paths`, read-only files the boot scan did not ingest, to the
    /// watch loop's backlog. Until each is ingested, discovery skips it and no
    /// page file is minted beside it
    /// ([`backlog_holds_a_twin_of`](Self::backlog_holds_a_twin_of)).
    pub fn defer_to_backlog(&mut self, paths: &[PathBuf]) {
        for path in paths {
            assert!(
                self.is_read_only_path(path),
                "{} is written back, so it cannot wait in the read-only backlog",
                path.display()
            );
            self.backlog_pending.insert(CanonicalPath::new(path));
        }
    }

    /// Ingest one backlog file. Its feed ids wait for
    /// [`finish_backlog`](Self::finish_backlog) and its creates stay out of
    /// history, as in the initial scan; everything else is a runtime
    /// ingest.
    #[tracing::instrument(skip_all, name = "FileSyncController.ingest_backlog_file")]
    pub async fn ingest_backlog_file(&mut self, doc: DocIngest<'_>) -> Result<IngestOutcome> {
        let path = doc.path;
        assert!(
            self.backlog_pending.remove(&CanonicalPath::new(path)),
            "{} is not pending in the backlog",
            path.display()
        );
        self.in_backlog_ingest = true;
        let outcome = self.on_file_changed(path).await;
        self.in_backlog_ingest = false;
        outcome
    }

    /// The store's file-side write access for the backlog import. Its owner
    /// seals the import by dropping it, which can only happen between files.
    pub fn take_ingest_writer(&mut self) -> IngestWriter {
        self.ingest_writer
            .take()
            .expect("the ingest writer is taken once per controller")
    }

    /// The backlog is ingested: one feed-convergence wait over the ids its
    /// ingests buffered, failing loud on a stall like
    /// [`finish_initial_scan`](Self::finish_initial_scan).
    pub async fn finish_backlog(&mut self, stall_ms: u64) -> Result<()> {
        assert!(
            self.backlog_pending.is_empty(),
            "the backlog ended with {} file(s) not ingested",
            self.backlog_pending.len()
        );
        let mut ids = std::mem::take(&mut self.backlog_feed_ids);
        ids.sort();
        ids.dedup();
        if ids.is_empty() || self.wait_for_feed_progress(&ids, stall_ms).await {
            return Ok(());
        }
        let present = self.block_reader.blocks_in_feed_count(&ids).await;
        anyhow::bail!(
            "[finish_backlog] block feed did not converge — no progress for {stall_ms}ms with {} \
             of {} expected id(s) still missing — projection/CDC stalled during the read-only \
             backlog",
            ids.len() - present,
            ids.len()
        );
    }

    /// Whether `doc`, which no file holds yet, must wait for the backlog
    /// before a page file is minted for it at `path`: a pending read-only file
    /// with the stem of `path` resolves its document by that name chain when it
    /// is ingested, so the minted file would be a second home for it.
    fn backlog_holds_a_twin_of(&self, doc: &EntityUri, path: &Path) -> bool {
        !self.backlog_pending.is_empty()
            && !self.doc_home.contains_key(doc)
            && self.formats.extensions().any(|ext| {
                self.backlog_pending
                    .contains(&CanonicalPath::new(path.with_extension(ext)))
            })
    }

    /// Tell the user how far the read-only backlog has come.
    pub fn disclose_backlog_progress(&self, done: usize, total: usize) {
        if let Some(disclosure) = &self.writeback_disclosure {
            disclosure.vault_backlog_ingesting(&self.root_dir, done, total);
        }
    }

    /// The read-only backlog has ended.
    pub fn disclose_backlog_ended(&self) {
        if let Some(disclosure) = &self.writeback_disclosure {
            disclosure.vault_backlog_ingested(&self.root_dir);
        }
    }

    /// Progress-grounded feed wait (replaces the fixed wall-clock ceiling).
    ///
    /// Waits in `stall_ms` slices via `wait_for_blocks_in_feed`; after each
    /// unsuccessful slice it re-counts how many expected ids are present. As
    /// long as that count is rising the feed is alive and the wait continues —
    /// there is deliberately NO total-elapsed cap, because total ingest time is
    /// a function of vault size, not of health. Returns `false` only when a
    /// full `stall_ms` window passes with zero new expected ids (feed quiescent
    /// AND incomplete) — that is a real projection/CDC defect, never a "vault
    /// too big" artifact. Never fakes progress: `true` requires every id
    /// present.
    async fn wait_for_feed_progress(&self, ids: &[String], stall_ms: u64) -> bool {
        let mut present = self.block_reader.blocks_in_feed_count(ids).await;
        loop {
            if self
                .block_reader
                .wait_for_blocks_in_feed(ids, stall_ms)
                .await
            {
                return true;
            }
            let now = self.block_reader.blocks_in_feed_count(ids).await;
            if now <= present {
                return false;
            }
            tracing::info!(
                target: "holon_latency",
                stage = "boot_feed_progress",
                present = now as u64,
                expected = ids.len() as u64,
                "holon_latency",
            );
            present = now;
        }
    }

    /// The initial-scan feed barrier (sites A and C). During the scan
    /// (`scan_feed_ids.is_some()`) the expected ids are buffered for the single
    /// end-of-scan convergence wait and this returns immediately. In steady
    /// state it performs the per-file `wait_for_blocks_in_feed` exactly as
    /// before (byte-identical runtime behavior). Emits `boot_feed_wait` on the
    /// `holon_latency` target so the cost — and how much of the 2s ceiling
    /// binds — is measurable per file. `site` is `"updates"` (A) or
    /// `"creates"` (C).
    async fn feed_barrier(&mut self, ids: &[String], site: &'static str) -> bool {
        let buffer = if self.in_backlog_ingest {
            Some(&mut self.backlog_feed_ids)
        } else {
            self.scan_feed_ids.as_mut()
        };
        if let Some(buf) = buffer {
            buf.extend(ids.iter().cloned());
            tracing::info!(
                target: "holon_latency",
                stage = "boot_feed_wait",
                ms = 0u64,
                caught_up = true,
                skipped = true,
                site = site,
                "holon_latency",
            );
            return true;
        }
        // Steady-state path: progress-grounded wait with a 2s STALL window
        // (not a 2s total ceiling — a busy projection that is still landing
        // rows keeps the wait alive).
        debug_assert!(self.scan_feed_ids.is_none());
        let t = std::time::Instant::now();
        let caught_up = self.wait_for_feed_progress(ids, 2000).await;
        tracing::info!(
            target: "holon_latency",
            stage = "boot_feed_wait",
            ms = t.elapsed().as_millis() as u64,
            caught_up = caught_up,
            skipped = false,
            site = site,
            "holon_latency",
        );
        caught_up
    }

    pub fn with_alias_registrar(mut self, registrar: Arc<dyn AliasRegistrar>) -> Self {
        self.alias_registrar = Some(registrar);
        self
    }

    /// Publish which documents are homed in a read-only format, so the
    /// operation dispatcher can refuse a write before it reaches the store.
    pub fn with_read_only_documents(mut self, docs: Arc<ReadOnlyDocuments>) -> Self {
        self.read_only_docs = Some(docs);
        self
    }

    /// Wire the 3-way text merger (Model.md merge-fidelity ladder).
    pub fn with_text_merge(mut self, merger: Arc<dyn ThreeWayTextMerge>) -> Self {
        self.text_merge = Some(merger);
        self
    }

    /// Inject a block-matching strategy for the ID-less external-rewrite
    /// reconcile. Without it the controller uses [`PositionalExactMatcher`]
    /// (PR #81 exact-content-at-position). Mirrors `with_text_merge` /
    /// `with_mount_registry`.
    pub fn with_block_matcher(mut self, matcher: Arc<dyn BlockMatchStrategy>) -> Self {
        self.block_matcher = matcher;
        self
    }

    /// Wire the shared-subtree write-back disclosure (see `share_disclosure`).
    pub fn with_share_disclosure(mut self, disclosure: Arc<dyn ShareWritebackDisclosure>) -> Self {
        self.share_disclosure = Some(disclosure);
        self
    }

    /// Wire the authoritative mount registry (Inc 3). Without it, a file whose
    /// parsed content looks like a shared-subtree projection is NOT treated as
    /// one (ingested normally) — the guard only skips ids the registry
    /// confirms.
    pub fn with_mount_registry(mut self, registry: Arc<dyn MountRegistry>) -> Self {
        self.mount_registry = Some(registry);
        self
    }

    /// Wire the downstream consolidator→sink projection. Without it the
    /// controller assumes the SQL store is itself the consolidator (degraded
    /// mode) and `create_in_tree` returning `false` routes creates through the
    /// command bus.
    pub fn with_downstream_projection(mut self, projection: Arc<dyn DownstreamProjection>) -> Self {
        self.downstream = Some(projection);
        self
    }

    /// Flush the downstream projection, re-driving a pass that WITHHELD ops.
    ///
    /// Every org path that calls this treats a returned `Ok` as "the sink rows
    /// are written" — that is the single-sink-writer contract the org
    /// reconciler relies on, because it deliberately does not write rows
    /// itself. A pass that withheld FK-ungrounded ops has not written them, so
    /// mapping that to `Ok(())` would break the contract with nothing to show
    /// for it.
    ///
    /// The re-drive carries no delay: a withhold sets the projection's
    /// `seeded` flag false, and the next pass therefore reseeds from sink truth
    /// synchronously. Waiting would add boot latency without changing anything.
    async fn flush_downstream(&self, context: &str) -> Result<()> {
        flush_downstream_with_redrive(self.downstream.as_ref(), context).await
    }

    /// Wire the C2b history store (R3b): the org-ingest doc-page create then
    /// records one op_group through it. Absent in org-standalone wirings.
    pub fn with_history_store(mut self, history: Arc<dyn holon_api::HistoryStore>) -> Self {
        self.history = Some(history);
        self
    }

    /// Wire the write-back degraded-disclosure seam. Without it, a document
    /// whose holder permanently stops converging escalates to ERROR in the log
    /// but raises no user-visible banner.
    pub fn with_writeback_disclosure(mut self, disclosure: Arc<dyn WritebackDisclosure>) -> Self {
        self.writeback_disclosure = Some(disclosure);
        self
    }

    /// Share the write-back net with whoever must read its marking (idle
    /// probe, shutdown).
    pub fn with_writeback_net(mut self, net: holon_net_shell::Shell) -> Self {
        self.net = net;
        self
    }

    /// Wire the declared-type row writer. Without it a format that emits
    /// typed rows cannot ingest at all — see `apply_typed_rows`.
    pub fn with_typed_row_sink(mut self, sink: Arc<dyn TypedRowSink>) -> Self {
        self.typed_row_sink = Some(sink);
        self
    }

    /// The pages Holon ships, as file name and text. Their text in the store is
    /// not the user's.
    pub fn with_seed_assets(mut self, assets: &[(String, String)]) -> Self {
        self.seed_assets = assets
            .iter()
            .map(|(name, text)| (PathBuf::from(name), text.clone()))
            .collect();
        self
    }

    pub fn with_post_write_command(mut self, command: PostWriteCommand) -> Self {
        self.post_write_command = Some(command);
        self
    }

    pub fn with_image_data(mut self, provider: Arc<dyn ImageDataProvider>) -> Self {
        self.image_data = Some(provider);
        self
    }

    /// Initialize last_projection from the block reader's current state.
    ///
    /// Must be called at startup BEFORE scanning files, so that we have a
    /// diff base for detecting external edits.
    pub async fn initialize(&mut self) -> Result<()> {
        // Model.md invariant 11: the vault must not be under a byte-level file
        // syncer. Scan for conflict artifacts (Syncthing/iCloud/Dropbox) and
        // fail loud if any exist — they get re-ingested as duplicate-ID docs.
        let scanned = self
            .fs
            .scan_directory(&self.root_dir)
            .await
            .with_context(|| {
                format!(
                    "[FileSyncController] scan vault {} for sync-conflict artifacts",
                    self.root_dir.display()
                )
            })?;
        let conflicts = crate::sync_conflict::find_sync_conflict_artifacts(&scanned.files);
        if !conflicts.is_empty() {
            return Err(crate::sync_conflict::conflict_artifacts_error(
                &self.root_dir,
                &conflicts,
            ));
        }

        // Phase 1 fast-path: load persisted `(file_id, content_hash)` pairs
        // from the `file` table BEFORE the in-process cache has replayed file
        // events. If an on-disk file's `hash(RENDERER_VERSION || disk_bytes)`
        // matches its stored hash, `on_file_changed` skips block ingest
        // entirely — the dominant cold-boot cost. See plan §Phase 1.
        let loaded = self.block_reader.load_file_projections().await;
        #[cfg(feature = "crash-injection")]
        let loaded = if crate::crash_injection::fires("load_file_projections") {
            Err(anyhow::anyhow!(
                "[crash-injection] loading the recorded file state fails"
            ))
        } else {
            loaded
        };
        match loaded {
            Ok(rows) => {
                let live_rows: Vec<EntityUri> = rows.iter().map(|(uri, _)| uri.clone()).collect();
                let mut recorded_pages: HashSet<EntityUri> = HashSet::new();
                let contested_pages: HashSet<EntityUri> = rows
                    .iter()
                    .filter_map(|(_, projection)| projection.document_id.clone())
                    .filter(|page| !recorded_pages.insert(page.clone()))
                    .collect();
                let exchange_inodes: HashMap<EntityUri, u64> = rows
                    .iter()
                    .filter_map(|(uri, row)| Some((uri.clone(), row.exchange_inode?)))
                    .collect();
                let documents: HashMap<EntityUri, EntityUri> = rows
                    .iter()
                    .filter_map(|(uri, row)| Some((uri.clone(), row.document_id.clone()?)))
                    .collect();
                for (uri, projection) in rows {
                    // One unusable persisted row must not stop the boot: skip
                    // it (its file re-ingests) and disclose why.
                    match self.file_uri_to_canonical_path(&uri) {
                        Ok(Some(canonical)) => {
                            if !projection.base_hash.is_empty() {
                                self.booted_base_hash
                                    .insert(canonical.clone(), projection.base_hash);
                            }
                            let behind_store = projection.content_hash.is_empty();
                            // A read-only row without its hash is damaged and
                            // claims no page.
                            let damaged =
                                behind_store && self.is_read_only_path(canonical.as_path_buf());
                            if let (Some(document), false) = (projection.document_id, damaged) {
                                if contested_pages.contains(&document) {
                                    let row = if behind_store {
                                        RivalRow::Changed
                                    } else {
                                        RivalRow::Unread(projection.content_hash.clone())
                                    };
                                    self.rival_rows.insert(canonical.clone(), row);
                                }
                                self.last_projection_doc.insert(canonical.clone(), document);
                            }
                            // A file behind its store holds the empty hash:
                            // nothing a boot may skip on.
                            if behind_store {
                                continue;
                            }
                            if !projection.read_only_blocks.is_empty() {
                                self.persisted_read_only_blocks
                                    .insert(canonical.clone(), projection.read_only_blocks);
                            }
                            self.last_projection_hash
                                .insert(canonical, projection.content_hash);
                        }
                        Ok(None) => {}
                        Err(e) => tracing::error!(
                            file_uri = %uri,
                            error = %format!("{e:#}"),
                            "[FileSyncController] skipping a persisted file hash whose path \
                             leaves the vault root — that file will be re-ingested.",
                        ),
                    }
                }
                info!(
                    "[FileSyncController] Loaded last_projection_hash for {} files (will skip \
                     ingest when disk_bytes hash matches)",
                    self.last_projection_hash.len()
                );
                let intents = self
                    .base_sidecars
                    .intents(&live_rows)
                    .await
                    .context("read the open Intents in .holon/bases")?;
                self.end_exchanges_of_the_last_run(intents, exchange_inodes, &documents)
                    .await?;
                self.end_bases_without_a_page(&live_rows, &documents)
                    .await?;
                // A base no row claims can never be read, so one pass here is
                // the whole lifecycle. A failed sweep leaves the bases alone
                // and must not stop the boot, unless the folder is not Holon's
                // own: then the file sync does not start.
                match self.base_sidecars.sweep(&live_rows).await {
                    Ok(0) => {}
                    Ok(swept) => {
                        info!("[FileSyncController] swept {swept} merge base(s) no file row claims")
                    }
                    Err(e) if crate::state_dir::is_not_real(&e) => {
                        return Err(e).context("sweep the merge bases in .holon/bases");
                    }
                    Err(e) => tracing::warn!(
                        error = %e,
                        "[FileSyncController] could not sweep the merge bases in .holon/bases",
                    ),
                }
            }
            Err(e) => {
                let e = e.context(
                    "load the recorded state of the vault's files: every file is re-read, and a \
                     file named like a page that holds blocks it does not declare is refused",
                );
                tracing::error!("[FileSyncController] {e:#}");
                self.disclose_start_incomplete("reading the recorded state of the files", &e);
                self.recorded_homes_unknown = true;
            }
        }
        self.claim_persisted_read_only_homes()?;
        self.retire_vanished_read_only_homes().await?;
        if let Err(e) = self.raise_recorded_refusals().await {
            self.disclose_start_incomplete("reading the recorded refusals of the files", &e);
        }

        // A matching hash proves the consolidator holds the file's blocks only
        // while the consolidator is not behind the sink that stamped the hash.
        let consolidator_behind_sink = match &self.downstream {
            Some(downstream) => downstream.consolidator_behind_sink().await.map_err(|e| {
                anyhow::anyhow!("[FileSyncController] consolidator_behind_sink: {e}")
            })?,
            None => false,
        };
        if consolidator_behind_sink {
            warn!(
                "[FileSyncController] the Loro snapshot loaded at boot is older than the SQL \
                 index (it lost writes SQL already holds), so no file hash proves what Loro \
                 holds: re-ingesting all {} files this boot to restore the lost blocks",
                self.last_projection_hash.len()
            );
            self.last_projection_hash.clear();
        }

        let records =
            match crate::undone_deletions_file::load(self.fs.as_ref(), &self.undone_deletions_dir)
                .await
            {
                Ok(records) => records,
                Err(e) => {
                    self.set_aside_unreadable_undone_deletions(&format!("{e:#}"))
                        .await?;
                    Vec::new()
                }
            };
        let mut refused = Vec::new();
        for record in &records {
            match self.undone_from_record(record) {
                Ok((block, undone)) => {
                    self.undone_deletions.insert(block, undone);
                }
                Err(e) => refused.push(format!("{e:#}")),
            }
        }
        if !refused.is_empty() {
            self.keep_refused_undone_deletions(&refused.join("; "))
                .await?;
        }
        self.persisted_undone = records;

        // last_projection (full rendered string) is intentionally NOT eagerly
        // populated by walking every block — it is the session's merge base,
        // populated lazily by `on_file_changed`. Walking
        // iter_documents_with_blocks here would pay parse+render cost for every
        // doc on every boot.
        info!("[FileSyncController] Initialize complete");
        Ok(())
    }

    /// End the base of each recorded path that has no file and no page: the
    /// page left the store in a run that stopped before the base ended, or the
    /// file went while Holon was closed.
    async fn end_bases_without_a_page(
        &mut self,
        rows: &[EntityUri],
        documents: &HashMap<EntityUri, EntityUri>,
    ) -> Result<()> {
        for row in rows {
            // The load of the rows disclosed a path outside the vault.
            let Ok(Some(canonical)) = self.file_uri_to_canonical_path(row) else {
                continue;
            };
            let page = documents.get(row);
            if page.is_none() && !self.booted_base_hash.contains_key(&canonical) {
                continue;
            }
            match self.fs.metadata(canonical.as_path_buf()).await {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                _ => continue,
            }
            if let Some(page) = page {
                if self
                    .block_reader
                    .get_block_authoritative(page)
                    .await?
                    .is_some()
                {
                    continue;
                }
            }
            if let Err(e) = self.end_base(&canonical).await {
                // The row stays for the next start; this run has no base of it.
                self.booted_base_hash.remove(&canonical);
                self.disclose_start_incomplete("ending the record of a file that is gone", &e);
            }
            self.last_projection_doc.remove(&canonical);
            self.last_projection_hash.remove(&canonical);
            self.rival_rows.remove(&canonical);
        }
        Ok(())
    }

    /// Convert a `file:<encoded-path>` EntityUri back to a CanonicalPath
    /// relative to this controller's `root_dir`. `Ok(None)` when the URI scheme
    /// isn't `file:`; `Err` when the id names a path outside the vault.
    fn file_uri_to_canonical_path(&self, uri: &EntityUri) -> Result<Option<CanonicalPath>> {
        if uri.scheme() != "file" {
            return Ok(None);
        }
        let encoded = uri.id();
        // `EntityUri::file` percent-encodes path segments; reverse it before
        // joining with root_dir so spaces etc. match the on-disk file name.
        // `decode_utf8_lossy` substitutes U+FFFD for invalid sequences rather
        // than swallowing them — keeps the fast-path correct for ASCII paths
        // and visibly broken for the rare non-UTF-8 case.
        let decoded = percent_encoding::percent_decode_str(encoded).decode_utf8_lossy();
        // The `file:` id is persisted (and peer-syncable) data, so the path it
        // names is derived, not given. Prove containment here rather than at
        // whichever caller first opens it.
        let abs = VaultPath::inside(&self.root_dir, self.root_dir.join(decoded.as_ref()))
            .with_context(|| {
                format!(
                    "file URI '{uri}' names a path outside the vault root '{}'",
                    self.root_dir.display()
                )
            })?;
        Ok(Some(CanonicalPath::new(abs.as_path())))
    }

    /// Phase 1: `sha256(RENDERER_VERSION || consolidator_tag || disk_bytes)`.
    /// Same hash function is used both to gate ingest on read and to stamp
    /// `file.content_hash` after write so the next boot's gate compares
    /// like-for-like.
    ///
    /// The consolidator tag makes flipping `[loro] enabled` invalidate every
    /// stored hash: a vault written under SqlOnly must NOT take the cold-boot
    /// fast path on its first Loro-enabled boot — that skip is exactly what
    /// left pre-Loro vaults with a populated SQL DB and an empty Loro tree
    /// (the 2026-06-10 live bug). The forced re-ingest runs the diff loop's
    /// re-seed pass; the hash is then re-stamped under the new tag, so only
    /// the first boot after a flip pays the full parse.
    pub fn projection_hash(&self, disk_bytes: &str) -> String {
        self.projection_hash_of(RENDERER_VERSION, disk_bytes)
    }

    fn projection_hash_of(&self, version: &str, disk_bytes: &str) -> String {
        use sha2::Digest;
        use sha2::Sha256;
        let mut hasher = Sha256::new();
        hasher.update(version.as_bytes());
        hasher.update(b"\0");
        hasher.update(format!("{:?}", self.ordering.consolidator()).as_bytes());
        hasher.update(b"\0");
        hasher.update(disk_bytes.as_bytes());
        hex::encode(hasher.finalize())
    }

    /// Whether `text` is what the `file` row of `canonical` recorded, under
    /// this renderer version or an older one.
    fn is_recorded_text(&self, canonical: &CanonicalPath, text: &str) -> bool {
        let current: u32 = RENDERER_VERSION
            .parse()
            .expect("the renderer version is a number");
        self.last_projection_hash
            .get(canonical)
            .is_some_and(|recorded| {
                (1..=current)
                    .any(|version| *recorded == self.projection_hash_of(&version.to_string(), text))
            })
    }

    /// Cold-boot fast-path guard: is this file's content present in EVERY
    /// active store? The caller has already proven the SQL side (its stored
    /// `content_hash` matched the disk bytes); this proves the Loro side.
    ///
    /// - SqlOnly mode (Loro not an active store): the tree answers `NoHistory`,
    ///   so the check degrades to SQL-only — `true`.
    /// - Loro mode: the doc's root block (`block:<#+ID>`) must be LIVE. `Never`
    ///   and `Deleted` are both the reset hole — SQL kept the row but the Loro
    ///   tree was reset to empty, or the document was deleted and the delete
    ///   never projected — so refuse the skip and re-ingest.
    ///
    /// Takes the doc-root the CALLER parsed out of the file: a fast path that
    /// cannot name the document can neither prove this nor record where the
    /// document lives, so the id is resolved once, before the gate, and its
    /// absence makes the whole fast path unreachable.
    async fn content_present_in_all_stores(&self, root: &EntityUri) -> Result<bool> {
        let seen = self
            .ordering
            .ever_seen(root)
            .await
            .map_err(|e| anyhow::anyhow!("[FileSyncController] ever_seen({root}): {e:#}"))?;
        debug!(root = %root, ?seen, "[FileSyncController] ever_seen probe");
        // A store with no history to ask (SqlOnly) is the only active store.
        Ok(!seen.is_absent_from_history())
    }

    /// Boot store-health sweep (dogfood 2026-07-21, BugFunnel row 295): repair
    /// every title-less (empty-content) `Page` doc-root a broken
    /// `convert_block_to_page`/delete left behind, UNCONDITIONALLY after the
    /// initial scan and INDEPENDENT of the ingest byte-identity fast-path.
    ///
    /// Why a dedicated sweep and not a fast-path predicate: the skip certifies
    /// byte-identity only; a degraded empty-content `Page` is byte-identical to
    /// a healthy `#+ID:`-only sibling (the discriminator is STORE state, not
    /// disk bytes), so an unchanged degraded file is skipped by ingest on
    /// every boot. Its repair therefore cannot live inside ingest — it
    /// belongs to this store-health seam, which reaches the same
    /// [`heal_title_less_doc_root`] implementation the file-watch path
    /// uses.
    ///
    /// Iterates the vault's org files because the file PATH is the
    /// authoritative title source that an orphaned empty root cannot supply
    /// from the store. Idempotent: a healthy vault writes nothing.
    pub async fn heal_title_less_doc_roots(&mut self) -> Result<()> {
        let scanned = self
            .fs
            .scan_directory(&self.root_dir)
            .await
            .with_context(|| {
                format!(
                    "[FileSyncController] store-health sweep: scan {}",
                    self.root_dir.display()
                )
            })?;
        let mut healed = 0usize;
        let mut mounts_skipped = 0usize;
        for file in scanned.files {
            if !self.formats.handles(&file) {
                continue;
            }
            // The heal starts from an id the file declares, which a format
            // identified by its recorded home never does.
            if matches!(
                self.adapter(&file)?.document_identity(),
                holon_core::DocumentIdentity::ByRecordedHome
            ) {
                continue;
            }
            let Some(disk_content) = self.read_if_present(&file).await? else {
                continue; // vanished between scan and heal
            };
            // A registered mount's doc-root title is the shared document's:
            // re-deriving it from this file's NAME is no edit of the file's
            // text, which the scan already ingested. Counted, then disclosed
            // once — a vault of mounts must not emit a line per file per boot.
            if matches!(
                self.probe_share_file(&file, &disk_content).await?,
                ShareProbe::RegisteredMount(..)
            ) {
                mounts_skipped += 1;
                continue;
            }
            if self
                .heal_title_less_doc_root(&file, &disk_content)
                .await
                .with_context(|| {
                    format!(
                        "[FileSyncController] store-health sweep at {}",
                        file.display()
                    )
                })?
            {
                healed += 1;
            }
        }
        if healed > 0 {
            info!("[FileSyncController] store-health sweep healed {healed} title-less doc-root(s)");
        }
        if mounts_skipped > 0 {
            info!(
                "[FileSyncController] store-health sweep left {mounts_skipped} registered \
                 shared-subtree mount file(s) unhealed: their title is the shared document's, \
                 not their file name's"
            );
        }
        Ok(())
    }

    /// The SINGLE title-less doc-root heal (BugFunnel row 295). Resolve
    /// `path`'s `#+ID` doc-root; if it is an empty-content `Page` (the
    /// broken convert/delete product — an empty-content `Page` is never
    /// legal), re-derive its title from the filename and, when it is
    /// orphaned (parent lost to the root sentinel), reparent it under its
    /// folder chain — through the SAME `update_in_tree` seam a normal block
    /// update uses. Idempotent: a healthy / absent / non-`#+ID` doc-root is
    /// a no-op (returns `false`). Fail-loud WARN when the filename has no
    /// derivable stem (the disclosed render-side `(untitled)` placeholder
    /// from PR #59 covers that row).
    ///
    /// Invoked ONLY from the store-health seam — the boot sweep
    /// ([`heal_title_less_doc_roots`]) and the runtime file-watch reingest —
    /// never from the ingest fast-path, which certifies byte-identity only.
    /// Returns whether a heal was written.
    /// The format adapter for a vault file the scan or watcher already
    /// admitted. Loud when nothing claims the extension: that means the
    /// admission filter and this lookup disagree, which is a wiring bug and
    /// not a file to skip.
    fn adapter(&self, path: &Path) -> Result<Arc<dyn FileFormatAdapter>> {
        self.formats.require(path)
    }

    /// Whether `doc_id`'s file may be written back at all.
    ///
    /// A document homed in a read-only format (an authoritative `.cook`
    /// recipe) is excluded from BOTH write-back and page-file
    /// materialization. Materialization matters as much as write-back here:
    /// the page-file path is derived from the name chain and always carries
    /// the org extension, so materializing a `.cook`-homed page would mint a
    /// SECOND, org-format home for the same recipe rather than overwrite the
    /// original.
    fn home_is_writable(&self, doc_id: &EntityUri) -> bool {
        match self.doc_home.get(doc_id) {
            Some(home) => match self.formats.adapter_for(home.as_path_buf()) {
                Some(adapter) => adapter.write_tier() == WriteTier::ReadWrite,
                // Not a file of any registered format: nothing routed it in,
                // so nothing may route a write out to it.
                None => false,
            },
            // No recorded home yet — a page that has never been ingested from
            // disk. Its file is ours to mint, in a writable format.
            None => true,
        }
    }

    /// Note that a projection write stopped at a read-only-format file.
    ///
    /// Not an error and not a disclosure: an edit that would reach here is
    /// already refused at the operation dispatcher's write-tier gate and
    /// disclosed there, so what arrives is the store echoing back what this
    /// same file just told it.
    fn note_readonly_skip(&self, doc_id: &EntityUri, path: &Path, site: &str) {
        tracing::debug!(
            doc = %doc_id,
            path = %path.display(),
            site,
            "write-back skipped: {} is a read-only format (authoritative input only)",
            path.display(),
        );
    }

    async fn heal_title_less_doc_root(&mut self, path: &Path, disk_content: &str) -> Result<bool> {
        // A declared id the format refuses is not a heal candidate:
        // `ingest_file` reaches the same probe next and refuses the file by
        // name.
        let Ok(Some(id)) = self.adapter(path)?.doc_id_from_content(disk_content) else {
            return Ok(false);
        };
        let Some(mut doc) = self.doc_manager.get_by_id(&id).await? else {
            return Ok(false);
        };
        if !doc.content.trim().is_empty() {
            return Ok(false); // healthy doc-root — nothing to heal
        }
        // The heal re-derives the doc-root's title and parent from THIS file's
        // path, so a file that does not own the id would rewrite the claimant's
        // document to its own name chain — and a page's file follows its name
        // chain. Anything other than a free id is left alone; `ingest_file`
        // reaches the same question moments later and is what discloses it.
        if !matches!(
            self.live_claimant_of(&id, &CanonicalPath::new(path)).await,
            Ok(None)
        ) {
            return Ok(false);
        }
        let rel_path = path.strip_prefix(&self.root_dir).map_err(|e| {
            anyhow::anyhow!(
                "File {} not under root {}: {}",
                path.display(),
                self.root_dir.display(),
                e
            )
        })?;
        let segments = path_to_name_chain(rel_path);
        let segment_refs: Vec<&str> = segments.iter().map(|s| s.as_str()).collect();
        let filename_title = segments.last().cloned().unwrap_or_default();
        if filename_title.trim().is_empty() {
            // Residual case: an empty-content `Page` whose file name has NO
            // derivable stem (a pathological empty stem, e.g. a bare `.org`).
            // Re-deriving an empty title would silently re-leave the blank row,
            // so disclose loudly by doc id and leave content empty; the sidebar
            // row is covered by the disclosed render-side `(untitled)`
            // placeholder (`render_eval` `empty:` named-arg, PR #59).
            tracing::warn!(
                doc_id = %doc.id,
                path = %path.display(),
                "cannot heal title-less Page doc-root: the file name has no derivable stem, so no \
                 title can be re-derived — leaving content empty. The disclosed render-side \
                 '(untitled)' placeholder covers the sidebar row; fix the file name or re-title \
                 the page."
            );
            return Ok(false);
        }
        let derived_parent = if (doc.parent_id == EntityUri::no_parent()
            || doc.parent_id.is_sentinel())
            && segments.len() > 1
        {
            let parent_segments: Vec<&str> = segment_refs[..segments.len() - 1].to_vec();
            self.resolve_dir_page_chain(&parent_segments).await?.id
        } else {
            doc.parent_id.clone()
        };
        tracing::warn!(
            doc_id = %doc.id,
            filename_title = %filename_title,
            old_parent = %doc.parent_id,
            new_parent = %derived_parent,
            path = %path.display(),
            "healing title-less Page doc-root: empty content re-derived from filename (broken \
             convert/delete product); reparenting when orphaned"
        );
        doc.content = filename_title;
        doc.parent_id = derived_parent;
        // Converge through the single org→block write seam a normal block
        // update uses. A MINIMAL params map (no `tags`/`requires` keys) so
        // `update_in_tree` leaves the `Page` tag + junctions untouched and only
        // rewrites content + parent. `ROUTING_DOC_URI_KEY` is the doc-root's
        // own id (it IS the doc).
        let mut params = holon_api::StorageEntity::new();
        params.insert("id".into(), Value::String(doc.id.to_string()));
        params.insert("parent_id".into(), Value::String(doc.parent_id.to_string()));
        params.insert("content".into(), Value::String(doc.content.clone()));
        params.insert(
            "content_type".into(),
            Value::String(doc.content_type.to_string()),
        );
        params.insert(
            holon_api::ROUTING_DOC_URI_KEY.into(),
            Value::String(doc.id.to_string()),
        );
        self.ordering
            .apply_ingest_batch(vec![("update".to_string(), params)])
            .await
            .map_err(|e| anyhow::anyhow!("heal update for {}: {e:#}", path.display()))?;
        // Publish the healed row to the SQL sink (same single-sink-writer
        // contract as the ingest / delete paths' flush).
        self.flush_downstream("after title-less heal").await?;
        Ok(true)
    }

    /// Handle an EXTERNAL file deletion (the user removed the org file outside
    /// Holon — `rm` in the vault, a file manager, a git checkout). Reached from
    /// `on_file_changed` when the changed path no longer exists, and from
    /// `poll_tracked_files` when a tracked path stops stat-ing.
    ///
    /// Cascade-deletes the vanished document's blocks from the store: content
    /// blocks bottom-up (children before parents, so each delete targets a
    /// still-present node regardless of whether the tree backing cascades
    /// subtree deletes), then the page block itself. All deletes go through
    /// `BlockOrdering::delete_in_tree` — the same single org→block write seam
    /// the diff-ingestion delete pass uses.
    #[tracing::instrument(skip(self, canonical), name = "org.on_file_deleted", fields(path = %path.display()))]
    async fn on_file_deleted(&mut self, path: &Path, canonical: &CanonicalPath) -> Result<()> {
        let named = self.refused_pages.get(canonical).cloned();
        self.on_file_deleted_unsettled(path, canonical).await?;
        self.apply_standing_deletions().await?;
        // The user deleted the last file that waited to be the page's.
        if named.is_some_and(|page| {
            !self.doc_home.contains_key(&page) && !self.waits_for_its_file(&page)
        }) {
            self.materialize_missing_page_files().await?;
        }
        Ok(())
    }

    /// A deleted file drops the copies it held; an undone deletion that no
    /// copy file holds any more stands.
    async fn apply_standing_deletions(&mut self) -> Result<()> {
        let standing = self.take_standing_deletions().await?;
        if standing.is_empty() {
            return Ok(());
        }
        for id in standing {
            let Some(owner_doc) = self.resolve_authoritative_doc(&id).await? else {
                continue;
            };
            let mut params: holon_api::StorageEntity = HashMap::new();
            params.insert("id".into(), Value::String(id.to_string()));
            params.insert(
                ROUTING_DOC_URI_KEY.into(),
                Value::String(owner_doc.to_string()),
            );
            self.ordering.delete_in_tree(params).await.map_err(|e| {
                anyhow::anyhow!(
                    "delete_in_tree({id}) whose deletion from its own file stands: {e:#}"
                )
            })?;
        }
        self.flush_downstream("after standing deletions").await
    }

    async fn on_file_deleted_unsettled(
        &mut self,
        path: &Path,
        canonical: &CanonicalPath,
    ) -> Result<()> {
        // Resolve the vanished file's document. The disk bytes are gone, so
        // identity comes from the last projected content's `#+ID:` (survives
        // renames, same authority as the ingest path); when this session never
        // projected the file, fall back to name-chain lookup (get-only — a
        // deletion must never mint page blocks).
        let last = self.last_projection.get(canonical).cloned();
        let deleted_adapter = self.adapter(path)?;
        let rooted_here = last
            .as_deref()
            .map(|l| deleted_adapter.doc_id_from_content(l))
            .transpose()
            .with_context(|| format!("last projection of deleted {}", path.display()))?
            .flatten();
        let document = match &rooted_here {
            Some(id) => self.doc_manager.get_by_id(id).await?,
            None => self.page_held_by_name(path, canonical, None).await?,
        };
        let Some(document) = document else {
            // A file we never ingested vanished — nothing in the store to
            // delete. Disclosed, then drop any per-file tracking state.
            debug!(
                "[FileSyncController] Deleted file {} has no document entity — nothing to cascade",
                path.display()
            );
            self.forget_file_state(canonical).await?;
            return Ok(());
        };
        let document_uri = document.id.clone();

        // Refutation fix (2026-07-27) — id-based reunification safety net
        // (recognition principle). Before ANY cascade, check whether this doc's
        // identity (`#+ID`) already lives at ANOTHER tracked path that still
        // exists on disk. If so, the vanished file is the SOURCE side of a
        // rename whose destination we already track — the watcher's pairing
        // fell back to a bare `Remove` (a byte-syncer / lock file interposed,
        // or the pair timed out), and the title-based D3 guard below cannot
        // catch it because the title has not yet followed. Re-home instead of
        // cascade-deleting a LIVE doc. A TRUE move-out-of-vault (the id lives
        // nowhere else) falls through and still cascades below.
        //
        // Bounded: scans only the in-memory `last_projection` (the tracked
        // set), not the whole vault. The
        // Remove-arrives-before-the-destination-ingest ordering (which this
        // scan cannot see yet) is prevented at the source by the pairing's
        // relevance-gate + timeout-only flush, and any residual is repaired by
        // `poll_new_files` + re-ingest.
        let mut reunion: Option<PathBuf> = None;
        for (p, content) in &self.last_projection {
            if p == canonical {
                continue;
            }
            // Routed by `p`, not by the deleted file: a reunion destination
            // may be a different format from the departure.
            let Some(adapter) = self.formats.adapter_for(p.as_path_buf()) else {
                continue;
            };
            let declared = adapter
                .doc_id_from_content(content)
                .with_context(|| format!("last projection of {}", p.as_path_buf().display()))?;
            if declared.as_ref() == Some(&document_uri) {
                reunion = Some(p.as_path_buf().clone());
                break;
            }
        }
        let reunion = reunion.filter(|dest| self.fs.exists(dest));
        if let Some(dest) = reunion {
            info!(
                "[FileSyncController] Deleted file {} is the SOURCE side of a rename — document                  {} already lives at {}; re-homing (id-based reunification) instead of                  cascade-deleting",
                path.display(),
                document_uri,
                dest.display(),
            );
            // Box::pin breaks the async recursion cycle (on_file_deleted ->
            // on_file_renamed -> on_file_changed -> on_file_deleted).
            return Box::pin(self.on_file_renamed(path, &dest)).await;
        }

        // D3 / identity plan §5 guard (order matters: guard BEFORE any delete).
        // A page rename re-homes the doc to a NEW `<new-title>.org` and removes
        // the OLD file; that removal fires THIS handler for the old path, whose
        // `#+ID:` still resolves to the (renamed, re-homed) doc.
        // Cascade-deleting here would DELETE the very doc the rename just moved
        // — the double defect the RenameDocument SUT comments flag. So: never
        // cascade-delete a doc whose CURRENT authoritative file path is a
        // DIFFERENT file than the vanished one. The vanished file is stale
        // rename-cleanup — forget it and stop.
        if document.is_page() {
            let current_chain = self.authoritative_name_chain(&document_uri).await?;
            if !current_chain.is_empty() {
                // The name chain fixes the stem; the format of the vanished
                // file fixes the extension, so a `.cook` home is compared as a
                // `.cook` file and not as the `.org` it never was.
                let extension = path.extension().with_context(|| {
                    format!(
                        "on_file_deleted: {} has no extension, yet a format adapter read it",
                        path.display()
                    )
                })?;
                let current_path =
                    VaultPath::page_file_from_name_chain(&self.root_dir, &current_chain)
                        .with_context(|| {
                            format!("on_file_deleted: stale-rename guard for {document_uri}")
                        })?
                        .into_path_buf()
                        .with_extension(extension);
                if CanonicalPath::new(&current_path) != *canonical {
                    info!(
                        "[FileSyncController] Deleted file {} is stale — document {} now lives at \
                         {} (page-rename cleanup); NOT cascading the delete",
                        path.display(),
                        document_uri,
                        current_path.display(),
                    );
                    self.forget_file_state(canonical).await?;
                    return Ok(());
                }
            }
        }

        // Ownership proof before ANY cascade, the block-side twin of the
        // retire's `stale_home_ownership`. Identity taken from the vanished
        // file's own last projection is self-proving; identity taken from the
        // name chain is a GUESS and must be backed by a home record.
        let authority = if rooted_here.is_some() {
            CascadeAuthority::ItsOwnLastProjection
        } else {
            self.cascade_authority(&document_uri, canonical).await
        };
        if let CascadeAuthority::Refused(reason) = &authority {
            warn!(
                vanished_file = %path.display(),
                document = %document_uri,
                "[FileSyncController] REFUSED to cascade-delete the document a vanished file \
                 resolved to: {reason}. Its blocks STAY in the store — a name match is not \
                 evidence that this document ever lived at this path, and cascading on one \
                 deletes a live document's content. The vanished path is dropped from tracking.",
            );
            self.forget_file_state(canonical).await?;
            return Ok(());
        }

        // Deleting the file releases every block in it: the files holding
        // copies adopt theirs before the cascade, and the user's deletion is
        // their choice where a copy and the store were edited apart.
        let released: HashMap<EntityUri, Release> = self
            .copies
            .iter()
            .filter(|(_, copies)| copies.owner_doc == document_uri)
            .map(|(id, _)| {
                (
                    id.clone(),
                    Release {
                        by: document_uri.clone(),
                        on_conflict: OnConflict::TakeDisk,
                    },
                )
            })
            .collect();
        let adopters = self.adopters_of(&released, canonical);
        self.ingest_adopters(adopters, released, path).await?;

        let blocks = self.block_reader.get_blocks(&document_uri).await?;
        // Before the first delete: a failed end changes nothing in the store.
        self.end_base(canonical).await?;
        // A deletion that fails half-way leaves a part of the page: a file that
        // is back by then is compared with the store. The path stays tracked,
        // so a poll tries again.
        if !self.is_share_file(canonical).await? {
            self.last_projection
                .insert(canonical.clone(), String::new());
            self.last_projection_hash.remove(canonical);
            self.base_source.remove(canonical);
            self.disk_signatures.remove(canonical);
            self.base_is_empty(&document_uri);
        }
        info!(
            "[FileSyncController] File deleted externally: {} — cascade-deleting document {} ({} \
             blocks; authority: {authority})",
            path.display(),
            document_uri,
            blocks.len(),
        );

        // Order children before parents: depth (hops until the parent leaves
        // the doc's block set) descending.
        // Owned parent map (no borrows of `blocks` escape into the closure —
        // the `#[instrument]` async wrapper otherwise infers a 'static bound).
        let parent_of: HashMap<EntityUri, EntityUri> = blocks
            .iter()
            .map(|b| (b.id.clone(), b.parent_id.clone()))
            .collect();
        let depth_of = |id: &EntityUri| -> usize {
            let mut depth = 0;
            let mut cur = id;
            while let Some(parent) = parent_of.get(cur) {
                if parent == cur {
                    break; // self-parent guard
                }
                cur = parent;
                depth += 1;
                if depth > 100 {
                    break; // cycle guard, matches the parser's depth bound
                }
            }
            depth
        };
        let mut ordered: Vec<EntityUri> = blocks
            .iter()
            .map(|b| b.id.clone())
            .filter(|id| *id != document_uri)
            .collect();
        ordered.sort_by_key(|id| std::cmp::Reverse(depth_of(id)));

        for block_id in ordered {
            let mut params: holon_api::StorageEntity = HashMap::new();
            params.insert("id".into(), Value::String(block_id.to_string()));
            params.insert(
                ROUTING_DOC_URI_KEY.into(),
                Value::String(document_uri.to_string()),
            );
            self.ordering.delete_in_tree(params).await.map_err(|e| {
                anyhow::anyhow!(
                    "delete_in_tree({block_id}) for deleted file {}: {e:#}",
                    path.display()
                )
            })?;
        }

        // The page block last — its children are gone.
        let mut params: holon_api::StorageEntity = HashMap::new();
        params.insert("id".into(), Value::String(document_uri.to_string()));
        params.insert(
            ROUTING_DOC_URI_KEY.into(),
            Value::String(document_uri.to_string()),
        );
        self.ordering.delete_in_tree(params).await.map_err(|e| {
            anyhow::anyhow!(
                "delete_in_tree(page {}) for deleted file {}: {e:#}",
                document_uri,
                path.display()
            )
        })?;

        // Publish the consolidator's accumulated deletes to the SQL sink
        // (same single-sink-writer contract as the ingest path's flush).
        self.flush_downstream("after delete").await?;

        // The document is gone, so a write-back it still owed is moot.
        if let (Some(_), Some(disclosure)) = (
            self.stall_disclosed.remove(&document_uri),
            &self.writeback_disclosure,
        ) {
            disclosure.writeback_resumed(path);
        }
        self.forget_file_marks(canonical).await;
        self.vanished.insert(document_uri.clone());
        // Also clear the diff base so a later re-create of the same document
        // id starts from an empty base (all blocks are creates), not from the
        // deleted snapshot.
        self.base_store
            .put_base(&BaseKey::file("org", document_uri.as_str()), HashMap::new());
        Ok(())
    }

    /// The file that already claims `doc_id`, when it is a DIFFERENT file from
    /// `candidate` and is still on disk.
    ///
    /// A claim whose file has VANISHED is a move or a rename, not a collision —
    /// the id travels with the content — so only a claimant still on disk
    /// stands in the way.
    async fn live_claimant_of(
        &self,
        doc_id: &EntityUri,
        candidate: &CanonicalPath,
    ) -> Result<Option<PathBuf>> {
        let Some(home) = self.doc_home.get(doc_id) else {
            return Ok(None);
        };
        if home == candidate {
            return Ok(None);
        }
        let home_path = home.as_path_buf().clone();
        match self.fs.metadata(&home_path).await {
            Ok(_) => Ok(Some(home_path)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            // Anything else leaves us unable to say whether the claimant is
            // still there. Merging on a stat we could not read is the one
            // outcome that loses data, so the ingest fails instead.
            Err(e) => Err(e).with_context(|| {
                format!(
                    "stat the current claimant of {doc_id} at {} while ingesting another file \
                     naming the same document",
                    home_path.display()
                )
            }),
        }
    }

    /// What keeps `candidate`, a file without an id whose name names `page`,
    /// from that page. The page's file is the file this session recorded as its
    /// home, then a file that declares the page, then the one an earlier
    /// session recorded; of several recorded files the only one that still
    /// holds its recorded bytes. When none of these tells, no file that names
    /// the page gets it, unless `candidate` is the only one.
    async fn rival_for_named_page(
        &self,
        page: &EntityUri,
        candidate: &CanonicalPath,
    ) -> Result<Option<PageRival>> {
        if self.doc_home.get(page) == Some(candidate) {
            return Ok(None);
        }
        if let Some(home) = self.live_claimant_of(page, candidate).await? {
            return Ok(Some(PageRival::Home(home)));
        }
        let claiming = |claim: PageClaim| {
            self.page_claims
                .iter()
                .filter(move |(file, c)| *file != candidate && **c == claim)
                .map(|(file, _)| file)
        };
        let declaring = claiming(PageClaim::Declares(page.clone())).collect();
        if let Some(file) = self.on_disk(declaring).await?.first() {
            return Ok(Some(PageRival::Home(file.as_path_buf().clone())));
        }
        let recorded = self
            .last_projection_doc
            .iter()
            .filter(|(file, doc)| {
                *doc == page
                    && *file != candidate
                    && !matches!(self.page_claims.get(*file), Some(PageClaim::Declares(_)))
            })
            .map(|(file, _)| file)
            .collect();
        let others = self.on_disk(recorded).await?;
        let mut recorded = others.clone();
        if self.last_projection_doc.get(candidate) == Some(page) {
            recorded.push(candidate);
        }
        let home = recorded.iter().find(|file| {
            self.rival_rows.get(**file) == Some(&RivalRow::Unchanged)
                && recorded.iter().filter(|other| other != file).all(|other| {
                    self.rival_rows.get(*other) == Some(&RivalRow::Changed)
                        && self.page_claims.get(*other) != Some(&PageClaim::Unknown)
                })
        });
        match (home, recorded.as_slice()) {
            (Some(file), _) | (None, [file]) if *file == candidate => return Ok(None),
            (Some(file), _) | (None, [file]) => {
                return Ok(Some(PageRival::Home(file.as_path_buf().clone())));
            }
            (None, _) => {}
        }
        let mut undecided = others;
        for file in claiming(PageClaim::ByName) {
            let segments = path_to_name_chain(file.as_path_buf().strip_prefix(&self.root_dir)?);
            let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
            let named = self.doc_manager.find_by_name_chain(&segments).await?;
            if named.is_some_and(|doc| doc.id == *page) && !undecided.contains(&file) {
                undecided.push(file);
            }
        }
        let undecided = self.on_disk(undecided).await?;
        if !undecided.is_empty() {
            let files = undecided.into_iter().map(|file| file.as_path_buf().clone());
            return Ok(Some(PageRival::Undecided(files.collect())));
        }
        let unknown = claiming(PageClaim::Unknown).collect();
        if let Some(file) = self.on_disk(unknown).await?.first() {
            anyhow::bail!(
                "{} can be the file of {page}: Holon cannot read which page it declares",
                file.as_path_buf().display()
            );
        }
        Ok(None)
    }

    /// Whether files that name `page` wait for the user to say which of them is
    /// its file. Until then Holon writes the page to no file.
    fn waits_for_its_file(&self, page: &EntityUri) -> bool {
        !self.doc_home.contains_key(page) && self.refused_pages.values().any(|named| named == page)
    }

    /// Those of `files` that are on disk, by path.
    async fn on_disk<'a>(
        &self,
        mut files: Vec<&'a CanonicalPath>,
    ) -> Result<Vec<&'a CanonicalPath>> {
        files.sort_by(|a, b| a.as_path_buf().cmp(b.as_path_buf()));
        let mut found = Vec::new();
        for file in files {
            let path = file.as_path_buf();
            match self.fs.metadata(path).await {
                Ok(_) => found.push(file),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("stat the page claimant {}", path.display()));
                }
            }
        }
        Ok(found)
    }

    /// The page that the file which left `path` held, found by its name. None
    /// when another file than `moved_to` claims that page, or may claim it:
    /// then the vanished file was refused, and what happens to it does not
    /// concern the page.
    async fn page_held_by_name(
        &self,
        path: &Path,
        canonical: &CanonicalPath,
        moved_to: Option<&Path>,
    ) -> Result<Option<Block>> {
        let rel_path = path.strip_prefix(&self.root_dir).with_context(|| {
            format!(
                "{} is outside the vault {}",
                path.display(),
                self.root_dir.display()
            )
        })?;
        let segments = path_to_name_chain(rel_path);
        let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
        let Some(page) = self.doc_manager.find_by_name_chain(&segments).await? else {
            return Ok(None);
        };
        match self.rival_for_named_page(&page.id, canonical).await {
            Ok(Some(rival)) if rival.files().iter().any(|f| Some(f.as_path()) != moved_to) => {
                Ok(None)
            }
            Ok(_) => Ok(Some(page)),
            Err(e) => {
                warn!(
                    "[FileSyncController] {} is gone, and page {} has its name. The page stays as \
                     it is, because Holon cannot tell whose it is: {e:#}",
                    path.display(),
                    page.id
                );
                Ok(None)
            }
        }
    }

    /// Whether the refusal recorded against `candidate` still holds: is the
    /// file recorded as `doc_id`'s home still on disk? (It answers the claim
    /// question only as far as [`live_claimant_of`] does — a home that kept its
    /// path but released the id still reads as claiming it; see the bugfunnel
    /// entry on [`IngestOutcome::RefusedWhileClaimed`].) An unrecorded page
    /// home stands while it stays unrecorded and a same-stem file is on disk.
    ///
    /// Costs a map lookup and one stat of the claimant, never a read of
    /// `candidate` — which is the whole point of asking here instead of
    /// re-running the ingest. A stat we cannot read leaves the question open,
    /// so the refusal stands (adopting an id on an unreadable claim is the
    /// outcome that merges two documents); that is disclosed loudly once, and
    /// the next tick asks again.
    async fn claimant_still_holds(
        &mut self,
        claimed: &ClaimedId,
        path: &Path,
        candidate: &CanonicalPath,
    ) -> bool {
        let found = match claimed {
            ClaimedId::UnrecordedHome(doc_id) if self.page_home_unrecorded(doc_id) => self
                .same_stem_files(path)
                .await
                .map(|f| f.into_iter().next()),
            ClaimedId::Document(doc_id) | ClaimedId::UnrecordedHome(doc_id) => {
                self.live_claimant_of(doc_id, candidate).await
            }
            ClaimedId::BlockSlug(slug) => self.live_block_claimant_of(slug, candidate).await,
            ClaimedId::NamedPage(page) => self
                .rival_for_named_page(page, candidate)
                .await
                .map(|rival| rival.map(|rival| rival.files()[0].clone())),
        };
        match found {
            Ok(claimant) => claimant.is_some(),
            Err(e) => {
                self.disclose_unsettled_identity(claimed.id(), path, candidate, &e);
                true
            }
        }
    }

    /// The file that already declares block slug `slug`, when it is a DIFFERENT
    /// file from `candidate` and still declares it.
    ///
    /// Unlike a document id, a slug's claim is released without the claimant
    /// leaving disk — Holon's own write-back moves a headline from one file to
    /// another — so a stat is not enough: the recorded home is re-read and
    /// re-parsed. That costs one read, and only when a slug actually collides.
    async fn live_block_claimant_of(
        &self,
        slug: &EntityUri,
        candidate: &CanonicalPath,
    ) -> Result<Option<PathBuf>> {
        let Some(home) = self.block_home.get(slug) else {
            return Ok(None);
        };
        if home == candidate {
            return Ok(None);
        }
        let home_path = home.as_path_buf().clone();
        let content = match self.fs.read_to_string(&home_path).await {
            Ok(content) => content,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "read the current claimant of block slug {slug} at {} while ingesting \
                         another file declaring the same slug",
                        home_path.display()
                    )
                });
            }
        };
        let parse = self
            .adapter(&home_path)?
            .parse(
                &home_path,
                &content,
                &EntityUri::no_parent(),
                &self.root_dir,
            )
            .with_context(|| {
                format!(
                    "re-parse the current claimant of block slug {slug} at {} — until it can be \
                     read, the claim it holds cannot be released",
                    home_path.display()
                )
            })?;
        Ok(parse
            .blocks
            .iter()
            .any(|block| &block.id == slug)
            .then_some(home_path))
    }

    /// The file the write authority routes `slug` to: the home of the nearest
    /// `Page` the store holds it under. `None` when the authority names no
    /// document, or a document without a recorded home.
    async fn authority_file_of(&self, slug: &EntityUri) -> Result<Option<PathBuf>> {
        let Some(auth_doc) = self.resolve_authoritative_doc(slug).await? else {
            return Ok(None);
        };
        Ok(self
            .doc_home
            .get(&auth_doc)
            .map(|home| home.as_path_buf().clone()))
    }

    /// Whether `file` is on disk. A stat that fails for another reason than a
    /// missing file fails the ingest: admitting a slug on a guess can merge two
    /// files into one document.
    async fn is_on_disk(&self, file: &Path, slug: &EntityUri) -> Result<bool> {
        match self.fs.metadata(file).await {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e).with_context(|| {
                format!(
                    "stat {}, the file the store routes block slug {slug} to, while two other \
                     files declare the slug",
                    file.display()
                )
            }),
        }
    }

    /// Whether `candidate` already declared `slug` when Holon last wrote or
    /// ingested it: the copy is a leftover, not one the current edit added.
    fn last_projection_declares(
        &self,
        candidate: &CanonicalPath,
        slug: &EntityUri,
    ) -> Result<bool> {
        let Some(bytes) = self.last_projection.get(candidate) else {
            return Ok(false);
        };
        let path = candidate.as_path_buf();
        Ok(self
            .adapter(path)?
            .parse(path, bytes, &EntityUri::no_parent(), &self.root_dir)
            .with_context(|| {
                format!(
                    "parse Holon's last bytes of {} to tell whether its block slug {slug} is a \
                     leftover copy",
                    path.display()
                )
            })?
            .blocks
            .iter()
            .any(|block| &block.id == slug))
    }

    /// The first parsed block slug another file declares that is a contested
    /// identity.
    ///
    /// When the authority names the claimant's document the slug is a second
    /// copy or half of a move, and the cross-doc-membership guard decides
    /// which. When it names the candidate's own document the candidate IS the
    /// owner and the claimant holds the copy: a copy holder's ingest takes over
    /// `block_home` and the owner's claim comes back only at the end of that
    /// ingest, so refusing here would quarantine the owner's own file. When it
    /// names a third file on disk and the candidate already held the slug at
    /// its last projection, both files hold leftovers of a move, and refusing
    /// would leave the candidate's later edits unapplied for good. The
    /// document's own root is excluded: its identity is the `#+ID:`, which the
    /// duplicate-document refusal upstream already settled.
    async fn colliding_block_slug(
        &self,
        blocks: &[Block],
        doc_root: &EntityUri,
        candidate: &CanonicalPath,
    ) -> Result<Option<(EntityUri, PathBuf)>> {
        for block in blocks {
            if &block.id == doc_root {
                continue;
            }
            let Some(claimant) = self.live_block_claimant_of(&block.id, candidate).await? else {
                continue;
            };
            let contested = match self.authority_file_of(&block.id).await? {
                None => true,
                Some(file) if file == claimant || &file == candidate.as_path_buf() => false,
                Some(file) => {
                    !(self.is_on_disk(&file, &block.id).await?
                        && self.last_projection_declares(candidate, &block.id)?)
                }
            };
            if contested {
                return Ok(Some((block.id.clone(), claimant)));
            }
        }
        Ok(None)
    }

    /// Record which block slugs this file declares, dropping the ones it no
    /// longer does — a headline that moved to another file must stop being
    /// claimed by the file it left, or the file it moved to is refused.
    fn note_block_homes(&mut self, blocks: &[Block], canonical: &CanonicalPath) {
        self.block_home.retain(|_, home| home != canonical);
        for block in blocks {
            self.block_home.insert(block.id.clone(), canonical.clone());
        }
        self.slug_inputs_changed();
    }

    /// Disclose a file whose identity could not be SETTLED — we could not read
    /// whether another file still claims its document: ERROR + a sticky
    /// degraded banner the first time, DEBUG on every repeat.
    ///
    /// Deliberately not an `Err`: the ingest never began, so the caller's
    /// partial-ingest quarantine would report a truncated DB state that does
    /// not exist and would suppress write-back for an intact file. Skipping
    /// leaves the file re-checkable on the next tick.
    fn disclose_unsettled_identity(
        &mut self,
        doc_id: &EntityUri,
        path: &Path,
        canonical: &CanonicalPath,
        err: &anyhow::Error,
    ) {
        if self
            .duplicate_id_disclosed
            .insert((canonical.clone(), UNSETTLED_IDENTITY_SITE))
        {
            let detail = format!(
                "UNSETTLED DOCUMENT IDENTITY: could not determine whether another file still \
                 claims the document '{doc_id}' that {} names, so it is NOT ingested — merging on \
                 a claim we could not read is the outcome that loses data. Nothing of the file \
                 is in the store and its write-back is untouched; it is re-attempted on every \
                 tick. Cause: {err:#}",
                path.display(),
            );
            tracing::error!(
                doc_id = %doc_id,
                path = %path.display(),
                "[FileSyncController] {detail} Repeats for this path log at DEBUG.",
            );
            self.raise_ingest_refused_banner(path, &detail);
        } else {
            tracing::debug!(
                doc_id = %doc_id,
                path = %path.display(),
                "[FileSyncController] identity still unsettled (already disclosed once at \
                 ERROR)",
            );
        }
    }

    /// Disclose a refused duplicate-`#+ID:` file: ERROR + a sticky degraded
    /// banner the first time this path collides and each time `is_copy`
    /// changes, DEBUG on every repeat. Only a file with the bytes of
    /// `claimed_by` may be deleted without a look at its text.
    fn disclose_duplicate_doc_id(
        &mut self,
        doc_id: &EntityUri,
        claimed_by: &Path,
        refused: &Path,
        canonical: &CanonicalPath,
        is_copy: bool,
    ) {
        let (site, other_site, advice) = match is_copy {
            true => (
                DUPLICATE_ID_COPY_SITE,
                DUPLICATE_ID_SITE,
                "The two files had the same text when Holon read them, so you can delete this one",
            ),
            false => (
                DUPLICATE_ID_SITE,
                DUPLICATE_ID_COPY_SITE,
                "This file can have text that is not in Holon: compare the two files before you \
                 delete it",
            ),
        };
        self.duplicate_id_disclosed
            .remove(&(canonical.clone(), other_site));
        if !self
            .duplicate_id_disclosed
            .insert((canonical.clone(), site))
        {
            tracing::debug!(
                doc_id = %doc_id,
                claimed_by = %claimed_by.display(),
                refused = %refused.display(),
                "[FileSyncController] duplicate `#+ID:` still refused (already disclosed \
                 once at ERROR)",
            );
            return;
        }
        let detail = format!(
            "DUPLICATE DOCUMENT ID: '{doc_id}' is carried by BOTH {} and {}, so {} is NOT \
             ingested — its blocks would merge into that document and collapse two vault files \
             into one. {advice}. To keep both, give this file a fresh `#+ID:` and remove the `:ID:` \
             lines of its blocks. The claimant is whichever file this session ingested FIRST, \
             and the vault scan order is arbitrary, so which of the two wins can differ between runs.",
            claimed_by.display(),
            refused.display(),
            refused.display(),
        );
        tracing::error!(
            doc_id = %doc_id,
            claimed_by = %claimed_by.display(),
            refused = %refused.display(),
            "[FileSyncController] {detail} Repeats for this path log at DEBUG.",
        );
        self.raise_ingest_refused_banner(refused, &detail);
    }

    /// Disclose a refused file whose name chain names `page`, which `rival`
    /// keeps it from: ERROR + a sticky degraded banner the first time, DEBUG on
    /// every repeat.
    fn disclose_shared_name_chain(
        &mut self,
        page: &Block,
        rival: &PageRival,
        refused: &Path,
        canonical: &CanonicalPath,
    ) {
        if !self
            .duplicate_id_disclosed
            .insert((canonical.clone(), SHARED_NAME_CHAIN_SITE))
        {
            tracing::debug!(
                doc_id = %page.id,
                ?rival,
                refused = %refused.display(),
                "[FileSyncController] shared name chain still refused (already disclosed once \
                 at ERROR)",
            );
            return;
        }
        let detail = match rival {
            PageRival::Home(home) => format!(
                "SHARED PAGE NAME: {}. Both name the page {:?} ({}), and {} is NOT ingested — \
                 its blocks would merge into that page and the write-back of one file would \
                 carry the other's content. Rename the file that is not the page's. The page \
                 belongs to the file that holds it in this session, else to the file whose \
                 `#+ID:` names it, else to the file an earlier session recorded.",
                why_two_files_name_one_page(home, refused),
                page.title(),
                page.id,
                refused.display(),
            ),
            PageRival::Undecided(others) => {
                let mut files: Vec<String> = others
                    .iter()
                    .map(PathBuf::as_path)
                    .chain([refused])
                    .map(|file| file.display().to_string())
                    .collect();
                files.sort();
                format!(
                    "SHARED PAGE NAME: {} files have the name of the page {:?}, and Holon cannot \
                     tell which one is its file: {}. Holon reads none of them, writes the page \
                     to no file, and keeps the page as it is. Put the line `#+ID: {}` at the top \
                     of the page's file, or rename the others.",
                    files.len(),
                    page.title(),
                    files.join(", "),
                    page.id.id(),
                )
            }
        };
        tracing::error!(
            doc_id = %page.id,
            ?rival,
            refused = %refused.display(),
            "[FileSyncController] {detail} Repeats for this path log at DEBUG.",
        );
        self.raise_ingest_refused_banner(refused, &detail);
    }

    /// The blocks of `doc_id` in the store that `declared` does not hold.
    async fn undeclared_members_of(
        &self,
        doc_id: &EntityUri,
        declared: &[Block],
    ) -> Result<Vec<EntityUri>> {
        let declared: HashSet<&EntityUri> = declared.iter().map(|b| &b.id).collect();
        Ok(self
            .block_reader
            .doc_block_topology(doc_id)
            .await
            .with_context(|| format!("read the blocks page {doc_id} holds"))?
            .into_iter()
            .map(|(id, _)| id)
            .filter(|id| !declared.contains(id))
            .collect())
    }

    /// The recorded file state was not loaded and no file this session ingested
    /// recorded `doc_id`'s home.
    fn page_home_unrecorded(&self, doc_id: &EntityUri) -> bool {
        self.recorded_homes_unknown && !self.doc_home.contains_key(doc_id)
    }

    /// The files on disk beside `path` with its stem and another extension some
    /// format reads: the files whose name chain is `path`'s.
    async fn same_stem_files(&self, path: &Path) -> Result<Vec<PathBuf>> {
        let own = path.extension().and_then(|e| e.to_str());
        let mut found = Vec::new();
        for ext in self.formats.extensions() {
            if own.is_some_and(|own| own.eq_ignore_ascii_case(ext)) {
                continue;
            }
            let sibling = path.with_extension(ext);
            match self.fs.metadata(&sibling).await {
                Ok(_) => found.push(sibling),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!(
                            "stat {} to learn whether a file shares the name of {}",
                            sibling.display(),
                            path.display()
                        )
                    });
                }
            }
        }
        Ok(found)
    }

    /// Disclose a refused file whose name chain names a page that holds
    /// blocks the file does not declare, while no recorded home says which
    /// file holds them: ERROR + a sticky degraded banner the first time,
    /// DEBUG on every repeat.
    fn disclose_unrecorded_page_home(
        &mut self,
        doc_id: &EntityUri,
        undeclared: &[EntityUri],
        same_stem: &[PathBuf],
        refused: &Path,
        canonical: &CanonicalPath,
    ) {
        if !self
            .duplicate_id_disclosed
            .insert((canonical.clone(), UNRECORDED_HOME_SITE))
        {
            tracing::debug!(
                doc_id = %doc_id,
                refused = %refused.display(),
                "[FileSyncController] page with an unrecorded home still refused (already \
                 disclosed once at ERROR)",
            );
            return;
        }
        let detail = format!(
            "PAGE HOME UNKNOWN: {} names the page '{doc_id}' by its file name, and that page \
             holds {} block(s) this file does not declare (first: {}). The recorded state of \
             the vault's files could not be read at startup, so it is unknown whether {} or {} \
             holds them, and {} is NOT ingested — its write-back would write them into it. \
             Rename one of the two files.",
            refused.display(),
            undeclared.len(),
            undeclared[0],
            refused.display(),
            same_stem
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", "),
            refused.display(),
        );
        tracing::error!(
            doc_id = %doc_id,
            refused = %refused.display(),
            "[FileSyncController] {detail} Repeats for this path log at DEBUG.",
        );
        self.raise_ingest_refused_banner(refused, &detail);
    }

    /// Raise the sticky degraded banner behind a whole-file ingest refusal.
    ///
    /// Every whole-file refusal costs the user the same thing — one whole
    /// page — so each reaches the banner here, not only the log.
    fn raise_ingest_refused_banner(&self, refused: &Path, detail: &str) {
        let format = self
            .formats
            .require(refused)
            .expect("the ingest that reached the refusal resolved an adapter for this file")
            .format_name()
            .to_string();
        if let Some(disclosure) = &self.writeback_disclosure {
            disclosure.ingest_refused(refused, &format, detail);
        }
    }

    /// Disclose a refused duplicate block-`:ID:` file: ERROR + a sticky
    /// degraded banner the first time this path collides, DEBUG on every
    /// repeat. The banner names BOTH files and the slug, so the user can
    /// compare the two.
    fn disclose_duplicate_block_slug(
        &mut self,
        slug: &EntityUri,
        claimed_by: &Path,
        refused: &Path,
        canonical: &CanonicalPath,
    ) {
        if !self
            .duplicate_id_disclosed
            .insert((canonical.clone(), DUPLICATE_BLOCK_SLUG_SITE))
        {
            tracing::debug!(
                slug = %slug,
                claimed_by = %claimed_by.display(),
                refused = %refused.display(),
                "[FileSyncController] duplicate block `:ID:` still refused (already disclosed \
                 once at ERROR)",
            );
            return;
        }
        let detail = format!(
            "DUPLICATE BLOCK ID: '{slug}' is declared by BOTH {} and {}, so {} is NOT ingested — \
             QUARANTINING this file from write-back, because ingesting it would merge its \
             headlines into the other file's document and rewrite one file with the other's \
             content. Give the duplicated headline a fresh `:ID:` in one of the two files; \
             compare the two before you delete one. The claimant is whichever file was ingested \
             FIRST, and the vault walk order is arbitrary, so which of the two wins can differ \
             between runs.",
            claimed_by.display(),
            refused.display(),
            refused.display(),
        );
        tracing::error!(
            slug = %slug,
            claimed_by = %claimed_by.display(),
            refused = %refused.display(),
            "[FileSyncController] {detail} Repeats for this path log at DEBUG.",
        );
        self.raise_ingest_refused_banner(refused, &detail);
    }

    /// Record that `path` now holds `doc_id`'s file.
    ///
    /// Called from every site that establishes a document's home — our own
    /// write-back, an ingest, an atomic file rename — so a later page rename
    /// can always find the file to retire, with or without the Loro-backed
    /// alias registry.
    fn note_doc_home(
        &mut self,
        doc_id: &EntityUri,
        path: &Path,
        members: HomeMembership,
    ) -> Result<()> {
        let canonical = CanonicalPath::new(path);
        // The reverse index the cold-boot skip reads for an id-less format.
        // Kept here rather than only at boot so the FIRST ingest of a file
        // already makes the skip reachable for it.
        self.last_projection_doc
            .insert(canonical.clone(), doc_id.clone());
        self.vanished.remove(doc_id);
        let moved = self.doc_home.get(doc_id) != Some(&canonical);
        self.doc_home.insert(doc_id.clone(), canonical);
        if moved {
            self.slug_inputs_changed();
        }
        self.publish_write_tier(doc_id, path, members)
    }

    /// Record the home of every document a persisted read-only `file` row
    /// names, before any file of this boot ingests.
    ///
    /// A boot ingests every writable file before any read-only one, so without
    /// this a writable file whose name chain names a recipe's page would find
    /// no claimant and take the page. A row whose file is gone claims nothing:
    /// [`live_claimant_of`](Self::live_claimant_of) stats the home.
    fn claim_persisted_read_only_homes(&mut self) -> Result<()> {
        let mut homes: Vec<(CanonicalPath, EntityUri)> = self
            .last_projection_doc
            .iter()
            .filter(|(path, _)| self.is_read_only_path(path.as_path_buf()))
            .map(|(path, doc)| (path.clone(), doc.clone()))
            .collect();
        homes.sort_by(|a, b| a.0.as_path_buf().cmp(b.0.as_path_buf()));
        for (canonical, doc_id) in homes {
            if self.doc_home.contains_key(&doc_id) {
                continue;
            }
            let path = canonical.as_path_buf().clone();
            match self.persisted_read_only_blocks.get(&canonical).cloned() {
                Some(blocks) => {
                    let members = ReadOnlyMembers::from_persisted_row(&path, blocks)
                        .map_err(|e| anyhow::anyhow!("[FileSyncController] {e}"))?;
                    self.note_doc_home(&doc_id, &path, HomeMembership::Declared(members))?;
                }
                // A damaged row: the claim needs no membership, and the file's
                // own ingest records one from its parse.
                None => {
                    self.doc_home.insert(doc_id, canonical);
                }
            }
        }
        Ok(())
    }

    /// Cascade-delete, the way a live deletion does, every persisted
    /// read-only home that left its path while the app was off.
    ///
    /// Its blocks must leave the store before the writable files ingest: a
    /// writable file at the vacated name would otherwise adopt the page with
    /// the read-only content still in it, and write that content to disk.
    async fn retire_vanished_read_only_homes(&mut self) -> Result<()> {
        let mut homes: Vec<CanonicalPath> = self
            .doc_home
            .values()
            .filter(|home| self.is_read_only_path(home.as_path_buf()))
            .cloned()
            .collect();
        homes.sort_by(|a, b| a.as_path_buf().cmp(b.as_path_buf()));
        for canonical in homes {
            let path = canonical.as_path_buf().clone();
            match self.fs.metadata(&path).await {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    self.on_file_deleted(&path, &canonical).await?;
                }
                // A home we could not stat keeps its claim, and every claim
                // check stats it again and refuses on the same error.
                Ok(_) | Err(_) => {}
            }
        }
        Ok(())
    }

    /// Disclose each recorded refusal whose file still has the signature it
    /// was refused with. The backlog reads and judges every such file again,
    /// but until it does, the row is the only account of the file.
    async fn raise_recorded_refusals(&mut self) -> Result<()> {
        for (uri, refusal) in self.block_reader.load_ingest_refusals().await? {
            let Some(canonical) = self.file_uri_to_canonical_path(&uri)? else {
                continue;
            };
            let path = canonical.as_path_buf().clone();
            match self.fs.metadata(&path).await {
                Ok(meta) if (meta.modified, meta.len) == refusal.signature => {
                    if let Some(disclosure) = &self.writeback_disclosure {
                        disclosure.ingest_refused(&path, &refusal.format, &refusal.reason);
                    }
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("stat {} to check its recorded refusal", path.display())
                    });
                }
            }
            self.persisted_refusals.insert(canonical, refusal);
        }
        Ok(())
    }

    /// Keep `refusal` on the `file` row of `path`, unless the row holds it.
    async fn record_refusal(&mut self, path: &Path, format: &str, reason: String) -> Result<()> {
        let canonical = CanonicalPath::new(path);
        let meta = self
            .fs
            .metadata(path)
            .await
            .with_context(|| format!("stat the refused {}", path.display()))?;
        let refusal = crate::sync_ports::IngestRefusal {
            format: format.to_string(),
            reason,
            signature: (meta.modified, meta.len),
        };
        if self.persisted_refusals.get(&canonical) == Some(&refusal) {
            return Ok(());
        }
        let rel_path = path.strip_prefix(&self.root_dir).with_context(|| {
            format!(
                "{} is outside the vault {}",
                path.display(),
                self.root_dir.display()
            )
        })?;
        let (file_uri, name, parent_dir) = file_row_identity(rel_path);
        self.block_reader
            .record_ingest_refusal(&file_uri, &name, &parent_dir, &refusal)
            .await?;
        self.persisted_refusals.insert(canonical, refusal);
        Ok(())
    }

    /// Remove the refusal from the `file` row of `path`, if it holds one.
    async fn clear_recorded_refusal(&mut self, path: &Path) -> Result<()> {
        let canonical = CanonicalPath::new(path);
        if !self.persisted_refusals.contains_key(&canonical) {
            return Ok(());
        }
        let rel_path = path.strip_prefix(&self.root_dir).with_context(|| {
            format!(
                "{} is outside the vault {}",
                path.display(),
                self.root_dir.display()
            )
        })?;
        self.block_reader
            .clear_ingest_refusal(&file_row_identity(rel_path).0)
            .await?;
        self.persisted_refusals.remove(&canonical);
        Ok(())
    }

    /// Whether `path`'s format refuses write-back.
    fn is_read_only_path(&self, path: &Path) -> bool {
        self.formats
            .adapter_for(path)
            .is_some_and(|a| a.write_tier() == WriteTier::ReadOnly)
    }

    /// Mirror `doc_id`'s home tier — and, for a read-only home, the blocks the
    /// file declares — into the registry the dispatcher's write-tier gate
    /// reads.
    fn publish_write_tier(
        &self,
        doc_id: &EntityUri,
        path: &Path,
        members: HomeMembership,
    ) -> Result<()> {
        let Some(docs) = &self.read_only_docs else {
            return Ok(());
        };
        match self.formats.adapter_for(path) {
            Some(adapter) if adapter.write_tier() == WriteTier::ReadOnly => match members {
                HomeMembership::Declared(blocks) => {
                    docs.record(doc_id, adapter.format_name(), path, &blocks)
                }
                HomeMembership::Untouched => docs
                    .rehome(doc_id, adapter.format_name(), path)
                    .map_err(|e| anyhow::anyhow!("[FileSyncController] {e}"))?,
            },
            _ => docs.forget(doc_id),
        }
        Ok(())
    }

    /// End the open write and the recorded base of a path whose file goes, so
    /// that a later file there is a new one: with the old base, each of its
    /// lines reads as deleted in Holon. An open exchange keeps its base, as in
    /// `FileProjection::take_page_from`, and so does the file of a share, which
    /// is held without one.
    async fn end_base(&mut self, canonical: &CanonicalPath) -> Result<()> {
        self.drop_open_write(canonical).await?;
        if self.open_exchanges.contains_key(canonical) || self.is_share_file(canonical).await? {
            return Ok(());
        }
        let path = canonical.as_path_buf();
        let rel_path = path.strip_prefix(&self.root_dir).with_context(|| {
            format!(
                "{} is outside the vault {}",
                path.display(),
                self.root_dir.display()
            )
        })?;
        let (file_uri, name, parent_dir) = file_row_identity(rel_path);
        let ended = crate::sync_ports::FileProjection {
            content_hash: String::new(),
            base_hash: String::new(),
            document_id: None,
            read_only_blocks: Vec::new(),
            exchange_inode: None,
        };
        self.block_reader
            .persist_file_projection(&file_uri, &name, &parent_dir, &ended)
            .await
            .with_context(|| format!("end the recorded base of {}", path.display()))?;
        self.booted_base_hash.remove(canonical);
        self.empty_hash_rows.remove(canonical);
        self.persisted_read_only_blocks.remove(canonical);
        Ok(())
    }

    /// Whether the page homed at `canonical` is a registered shared-subtree
    /// mount.
    async fn is_share_file(&self, canonical: &CanonicalPath) -> Result<bool> {
        let (Some(registry), Some(page)) = (
            &self.mount_registry,
            self.last_projection_doc.get(canonical),
        ) else {
            return Ok(false);
        };
        Ok(registry.registered_mount(page).await?.is_some())
    }

    /// Drop every per-file tracking entry for a vanished path. The base ends
    /// first, so a failed end keeps the path tracked and the next poll repeats
    /// the whole deletion.
    async fn forget_file_state(&mut self, canonical: &CanonicalPath) -> Result<()> {
        self.end_base(canonical).await?;
        self.forget_file_marks(canonical).await;
        Ok(())
    }

    /// The part of [`forget_file_state`](Self::forget_file_state) that is only
    /// in memory, after [`end_base`](Self::end_base).
    async fn forget_file_marks(&mut self, canonical: &CanonicalPath) {
        if let Some(registrar) = &self.alias_registrar {
            registrar.forget_aliases_to(canonical.as_path_buf()).await;
        }
        self.last_projection_doc.remove(canonical);
        self.moved_homes_owed.remove(canonical);
        self.page_claims.remove(canonical);
        self.refused_pages.remove(canonical);
        self.rival_rows.remove(canonical);
        self.unstamped.remove(canonical);
        let gone = self.doc_home.remove_at(canonical);
        if !gone.is_empty() {
            self.slug_inputs_changed();
        }
        for doc in &gone {
            self.owed.remove(doc);
            let authority = self
                .net
                .read(|exec| {
                    exec.tokens()
                        .token(crate::writeback_net::AUTHORITY, doc.as_str())
                        .map(|t| crate::writeback_net::field(t.record(), "hash").to_string())
                })
                .unwrap_or_else(|| crate::writeback_net::SEED.to_string());
            self.net.write(
                crate::writeback_net::BASE,
                doc.as_str(),
                crate::writeback_net::content([
                    ("hash", crate::writeback_net::ABSENT),
                    ("authority", &authority),
                ]),
            );
            self.net.write(
                crate::writeback_net::ON_DISK,
                doc.as_str(),
                crate::writeback_net::content([("hash", crate::writeback_net::ABSENT)]),
            );
        }
        if let Some(docs) = &self.read_only_docs {
            for doc_id in &gone {
                docs.forget(doc_id);
            }
        }
        self.block_home.retain(|_, home| home != canonical);
        let gone: Vec<EntityUri> = self
            .copies
            .iter()
            .filter(|(_, copies)| copies.copy_files.contains(canonical))
            .map(|(id, _)| id.clone())
            .collect();
        for id in gone {
            self.drop_copy(&id, canonical);
        }
        // A copy file the boot could not read holds its undone deletions
        // outside `copies`.
        let undone: Vec<EntityUri> = self
            .undone_deletions
            .iter()
            .filter(|(_, undone)| undone.copy_files.contains(canonical))
            .map(|(id, _)| id.clone())
            .collect();
        for id in undone {
            self.undone_leaves_file(&id, canonical);
        }
        let kept: Vec<EntityUri> = self
            .kept_after_delete
            .iter()
            .filter(|(_, file)| *file == canonical)
            .map(|(id, _)| id.clone())
            .collect();
        for id in kept {
            self.forget_kept_after_delete(&id);
        }
        self.last_projection.remove(canonical);
        self.last_projection_hash.remove(canonical);
        self.empty_hash_rows.remove(canonical);
        self.persisted_read_only_blocks.remove(canonical);
        self.disk_signatures.remove(canonical);
        self.base_source.remove(canonical);
        // A deleted file must not leave a stale ingest-quarantine entry: if the
        // same path reappears it starts un-quarantined (fresh discovery).
        self.ingest_quarantine.remove(canonical);
        self.quarantined.remove(canonical);
        self.quarantine_skip_logged
            .lock()
            .expect("quarantine_skip_logged poisoned")
            .remove(canonical);
        self.duplicate_id_disclosed.retain(|(p, _)| p != canonical);
        // A file that is gone is neither refused, empty nor held any more.
        if let Some(disclosure) = &self.writeback_disclosure {
            disclosure.ingest_recovered(canonical);
            disclosure.file_condition_cleared(
                canonical,
                holon_conditions::ConditionKind::SHARE_FILE_HELD,
            );
        }
    }

    /// Move every per-file tracking entry from `from` to `to` — the rename
    /// analog of [`forget_file_state`](Self::forget_file_state). Echo
    /// suppression, the cold-boot hash, disk signatures, the diff base source,
    /// and any quarantine follow the file to its new home WITHOUT a
    /// forget/re-discover round-trip (which would re-ingest the file as new).
    /// The diff `base` itself is keyed by document id, not path, so it needs no
    /// migration.
    fn migrate_file_state(&mut self, from: &CanonicalPath, to: &CanonicalPath) -> Result<()> {
        let moved = self.doc_home.move_homes(from, to);
        if let Some(v) = self.persisted_read_only_blocks.remove(from) {
            self.persisted_read_only_blocks.insert(to.clone(), v);
        }
        for doc_id in &moved {
            self.publish_write_tier(doc_id, to.as_path_buf(), HomeMembership::Untouched)?;
        }
        for home in self.block_home.values_mut() {
            if home == from {
                *home = to.clone();
            }
        }
        for owed in self.owed.values_mut() {
            if &owed.home == from {
                owed.home = to.clone();
            }
        }
        if let Some(v) = self.last_projection.remove(from) {
            self.last_projection.insert(to.clone(), v);
        }
        if let Some(v) = self.last_projection_hash.remove(from) {
            self.last_projection_hash.insert(to.clone(), v);
        }
        // What the rows of the two paths hold is not of the moved file.
        self.empty_hash_rows.remove(from);
        for path in [from, to] {
            self.booted_base_hash.remove(path);
            self.rival_rows.remove(path);
            self.moved_homes_owed.remove(path);
        }
        self.last_projection_doc.remove(from);
        if let Some(v) = self.disk_signatures.remove(from) {
            self.disk_signatures.insert(to.clone(), v);
        }
        if let Some(v) = self.base_source.remove(from) {
            self.base_source.insert(to.clone(), v);
        }
        if let Some(v) = self.unstamped.remove(from) {
            self.unstamped.insert(to.clone(), v);
        }
        if let Some(v) = self.page_claims.remove(from) {
            self.page_claims.insert(to.clone(), v);
        }
        if let Some(v) = self.refused_pages.remove(from) {
            self.refused_pages.insert(to.clone(), v);
        }
        if let Some(v) = self.ingest_quarantine.remove(from) {
            self.ingest_quarantine.insert(to.clone(), v);
        }
        let moved: Vec<&'static str> = self
            .duplicate_id_disclosed
            .iter()
            .filter(|(p, _)| p == from)
            .map(|(_, site)| *site)
            .collect();
        self.duplicate_id_disclosed.retain(|(p, _)| p != from);
        for site in moved {
            self.duplicate_id_disclosed.insert((to.clone(), site));
        }
        if let Some(v) = self.seed_pristine.remove(from) {
            self.seed_pristine.insert(to.clone(), v);
        }
        if let Some(cause) = self.quarantined.remove(from) {
            self.quarantined.insert(to.clone(), cause);
        }
        if self.writeback_readonly.remove(from) {
            self.writeback_readonly.insert(to.clone());
        }
        // `from` is gone, so it is neither refused nor empty. What `to` is, the
        // ingest of `to` that follows every migration discloses: an echo is
        // bytes that once ingested, so it reads as recovered too.
        if let Some(disclosure) = &self.writeback_disclosure {
            disclosure.ingest_recovered(from);
        }
        Ok(())
    }

    /// Handle an ATOMIC on-disk rename (`mv A.org B.org` in the vault). Reached
    /// from the org sync loop when the change source delivers
    /// `FileChangeKind::Rename { from }` — the maximal-information path that
    /// carries BOTH the old and new paths in ONE event, so the owning document
    /// is re-homed WITHOUT the delete-then-create window that makes a rename
    /// indistinguishable from a delete. That window is the exact hazard
    /// `on_file_deleted`'s D3 guard cannot close for a file rename whose title
    /// has not yet followed: the vanished path's `#+ID:` still resolves to the
    /// (not-yet-retitled) doc, whose authoritative title-chain still points at
    /// the OLD file, so the guard reads "same file" and cascade-deletes the
    /// very document the move re-homed.
    ///
    /// Re-homes the doc: migrates the per-file tracking state from `from` to
    /// `to`, re-points the doc_id→path alias, retitles the doc-root page to the
    /// new file stem (the file-move spec: a page's title FOLLOWS its file
    /// name), then ingests `to` to reconcile its bytes. The doc KEEPS its
    /// id — a rename never re-mints (ruled D1). NEVER cascade-deletes.
    #[tracing::instrument(skip(self), name = "org.on_file_renamed", fields(from = %from.display(), to = %to.display()))]
    pub async fn on_file_renamed(&mut self, from: &Path, to: &Path) -> Result<()> {
        let from_canon = CanonicalPath::new(from);
        let to_canon = CanonicalPath::new(to);

        // Resolve the document that owned `from`. Identity comes from the last
        // projected content's `#+ID:` (same authority `on_file_deleted` uses);
        // the moved bytes now live at `to` carrying that same `#+ID:`. When we
        // never projected `from` this session, fall back to a get-only
        // name-chain lookup off `from`'s path (a rename must never MINT a doc).
        let last = self.last_projection.get(&from_canon).cloned();
        let from_adapter = self.adapter(from)?;
        let document = match last
            .as_deref()
            .map(|l| from_adapter.doc_id_from_content(l))
            .transpose()
            .with_context(|| format!("last projection of renamed {}", from.display()))?
            .flatten()
        {
            Some(id) => self.doc_manager.get_by_id(&id).await?,
            None if from.starts_with(&self.root_dir) => {
                self.page_held_by_name(from, &from_canon, Some(to)).await?
            }
            None => None,
        };

        let Some(document) = document else {
            // `from` was never tracked as a document (e.g. a brand-new file
            // moved in before its first ingest). Drop any stale from-state and
            // ingest `to` as a fresh file — the standard discovery path.
            self.forget_file_state(&from_canon).await?;
            info!(
                "[FileSyncController] Rename {} -> {}: source had no known document; ingesting                  the destination as a new file",
                from.display(),
                to.display()
            );
            let _ = self.on_file_changed(to).await?;
            return Ok(());
        };
        let document_uri = document.id.clone();

        info!(
            "[FileSyncController] Atomic rename {} -> {}: re-homing document {} (no delete window)",
            from.display(),
            to.display(),
            document_uri,
        );

        // The texts and hashes of the file this one replaced are no base of
        // the moved page.
        let replaces_other_page = self.last_projection_doc.get(&to_canon) != Some(&document_uri);
        if replaces_other_page {
            self.last_projection.remove(&to_canon);
            self.last_projection_hash.remove(&to_canon);
            self.base_source.remove(&to_canon);
            self.disk_signatures.remove(&to_canon);
        }
        // A file not read since the start has its base only under the hash of
        // its old row, which the migration drops.
        let base = match last {
            Some(last) if !last.is_empty() => last,
            _ => match from.strip_prefix(&self.root_dir) {
                Ok(from_rel) => self.booted_base_for(&from_canon, from_rel).await,
                Err(_) => String::new(),
            },
        };

        // Migrate per-file tracking state (merge base text, hashes, base
        // source, quarantine) from the old path to the new one.
        self.migrate_file_state(&from_canon, &to_canon)?;

        // Re-point the doc's home so `inv-every-page-has-its-own-file` and
        // every file-tracking consumer resolve the doc to its NEW home
        // immediately.
        self.note_doc_home(&document_uri, to, HomeMembership::Untouched)?;
        if let Some(ref registrar) = self.alias_registrar {
            registrar.register_alias(&document_uri, to).await;
        }
        let carried_from = self
            .carry_open_write(&from_canon, &to_canon, replaces_other_page)
            .await?;
        self.record_moved_home(&document_uri, &to_canon, &base)
            .await?;
        if let Some(from_row) = carried_from {
            self.drop_open_intent(&from_row).await?;
        }
        self.reread_if_refused(&document_uri, &to_canon);

        // Reconcile the destination bytes into the store (children edits,
        // header) and stamp `last_projection[to]`. The bytes are unchanged by a
        // pure move, so this ingest usually has no delta — the doc
        // stays alive throughout, never passing through a deleted state. Done
        // BEFORE the retitle so the retitle is the LAST write and always wins,
        // even when a rename coincides with a content edit that re-ingests.
        // A refusal of `to` is disclosed by that ingest and does not stop the
        // retitle: the file moved even though its bytes are refused.
        let refusal = match self.on_file_changed(to).await {
            Ok(_) => None,
            Err(e) if e.downcast_ref::<AdapterRefusal>().is_some() => Some(e),
            Err(e) => return Err(e),
        };

        // File-move spec (D2): a document page's title FOLLOWS its file name.
        // Retitle the doc-root page to the new file stem through the SAME
        // single org->block write seam a normal update uses (the heal path's
        // mechanism). A no-op when the stem is unchanged or the file is not a
        // page.
        if document.is_page() {
            if let Ok(rel) = to.strip_prefix(&self.root_dir) {
                let segments = path_to_name_chain(rel);
                if let Some(new_stem) = segments.last() {
                    if &document.content != new_stem {
                        let mut params = holon_api::StorageEntity::new();
                        params.insert("id".into(), Value::String(document_uri.to_string()));
                        params.insert(
                            "parent_id".into(),
                            Value::String(document.parent_id.to_string()),
                        );
                        params.insert("content".into(), Value::String(new_stem.clone()));
                        params.insert(
                            "content_type".into(),
                            Value::String(document.content_type.to_string()),
                        );
                        params.insert(
                            ROUTING_DOC_URI_KEY.into(),
                            Value::String(document_uri.to_string()),
                        );
                        self.ordering
                            .apply_ingest_batch(vec![("update".to_string(), params)])
                            .await
                            .map_err(|e| {
                                anyhow::anyhow!(
                                    "retitle-on-rename {} -> {} for {}: {e:#}",
                                    from.display(),
                                    to.display(),
                                    document_uri
                                )
                            })?;
                        self.flush_downstream("after rename retitle").await?;
                        info!(
                            "[FileSyncController] Rename retitled page {} to new file stem {:?}",
                            document_uri, new_stem
                        );
                    }
                }
            }
        }

        refusal.map_or(Ok(()), Err)
    }

    /// Handle a file change event from the FileWatcher.
    ///
    /// Thin write-back-quarantine wrapper around
    /// [`ingest_file`](Self::ingest_file): a partial ingest (an `Err`)
    /// records the file in `quarantined` so no write-back path re-renders
    /// its truncated DB state over disk (dogfood 2026-07-10 region
    /// data-loss guard). A successful ingest clears the quarantine. The
    /// `Err` is still propagated so the caller's degraded-mode
    /// banner / survival logic is unchanged.
    ///
    /// A failure to persist the undone deletions is the returned error, and
    /// names the ingest's own error when both fail.
    ///
    /// A file the write-back net owns is only marked changed: the net reads it
    /// and ingests it when its bytes left the base.
    pub async fn on_file_changed(&mut self, path: &Path) -> Result<IngestOutcome> {
        let canonical = CanonicalPath::new(path);
        self.end_exchange_at_a_read(path).await;
        // Stamped before the read, as the poll does, so the next poll skips
        // bytes this ingest already read. A waiting file was stamped before
        // the read it is ingested from.
        if !self.name_waits.contains_key(&canonical) {
            match self.fs.metadata(path).await {
                Ok(meta) => {
                    self.disk_signatures
                        .insert(canonical.clone(), (meta.modified, meta.len));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    self.page_claims.insert(canonical, PageClaim::Unknown);
                    return Err(e).with_context(|| {
                        format!("[on_file_changed] Cannot stat {}", path.display())
                    });
                }
            }
        }
        if let Some(doc) = self.net_owns(&canonical) {
            self.ingest_results.remove(&doc);
            let change = self.disk_generations.changed(doc.as_str());
            self.net
                .write(crate::writeback_net::DISK_CHANGED, doc.as_str(), change);
            self.drive_writeback_net().await?;
            return self
                .ingest_results
                .remove(&doc)
                .unwrap_or(Ok(IngestOutcome::Ingested));
        }
        let outcome = self.on_file_changed_unpersisted(path).await;
        let outcome = match (outcome, self.persist_undone_deletions().await) {
            (outcome, Ok(())) => outcome,
            (Ok(_), Err(persist)) => Err(persist),
            (Err(ingest), Err(persist)) => Err(persist.context(format!(
                "persist the undone deletions after {} was not ingested: {ingest:#}",
                path.display()
            ))),
        };
        self.sync_base_at(&canonical);
        self.drive_writeback_net().await?;
        outcome
    }

    /// The undone-deletions record could not be read: it is moved aside for
    /// recovery, never deleted, the user is told, and Holon starts without it.
    /// The put-back lines it tracked are still in their files, so nothing is
    /// lost; only the pending deletions are no longer tracked.
    async fn set_aside_unreadable_undone_deletions(&self, reason: &str) -> Result<()> {
        let path = crate::undone_deletions_file::path(&self.undone_deletions_dir);
        let kept_as = self.unreadable_undone_deletions_path();
        self.fs.rename(&path, &kept_as).await.with_context(|| {
            format!(
                "move the unreadable {} aside to {}",
                path.display(),
                kept_as.display()
            )
        })?;
        tracing::error!(
            file = %path.display(),
            kept_as = %kept_as.display(),
            reason,
            "[FileSyncController] the undone deletions could not be read; moved aside, starting \
             without them"
        );
        if let Some(disclosure) = &self.writeback_disclosure {
            disclosure.vault_state_unreadable(&path, &kept_as, reason);
        }
        Ok(())
    }

    /// Some records of the undone deletions could not be used (`reason`): the
    /// file is copied aside as it is, the user is told, and Holon keeps the
    /// rest.
    async fn keep_refused_undone_deletions(&self, reason: &str) -> Result<()> {
        let path = crate::undone_deletions_file::path(&self.undone_deletions_dir);
        let kept_as = self.unreadable_undone_deletions_path();
        let text = self
            .fs
            .read_to_string(&path)
            .await
            .with_context(|| format!("read {} to keep a copy of it", path.display()))?;
        self.fs
            .write(&kept_as, text.as_bytes())
            .await
            .with_context(|| {
                format!("keep a copy of {} at {}", path.display(), kept_as.display())
            })?;
        tracing::error!(
            file = %path.display(),
            kept_as = %kept_as.display(),
            reason,
            "[FileSyncController] undone deletions refused; the file is kept as it was, and \
             Holon starts with the rest"
        );
        if let Some(disclosure) = &self.writeback_disclosure {
            disclosure.vault_state_unreadable(&path, &kept_as, reason);
        }
        Ok(())
    }

    fn unreadable_undone_deletions_path(&self) -> PathBuf {
        crate::undone_deletions_file::path(&self.undone_deletions_dir).with_file_name(format!(
            "{}.unreadable-{}",
            crate::undone_deletions_file::FILE_NAME,
            self.clock.now_millis()
        ))
    }

    /// A record read from the vault, with its paths inside the vault.
    fn undone_from_record(
        &self,
        record: &crate::undone_deletions_file::UndoneDeletionRecord,
    ) -> Result<(EntityUri, UndoneDeletion)> {
        let in_vault = |path: &Path| -> Result<PathBuf> {
            anyhow::ensure!(
                path.components().next().is_some()
                    && path
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_))),
                "the undone deletion of {} names {}, which is not a path inside the vault",
                record.block,
                path.display()
            );
            Ok(self.root_dir.join(path))
        };
        let block = EntityUri::parse(&record.block)
            .with_context(|| format!("the undone deletion of {:?}", record.block))?;
        let undone = UndoneDeletion {
            root: EntityUri::parse(&record.root)
                .with_context(|| format!("the root of the undone deletion of {block}"))?,
            file: in_vault(&record.file)?,
            copy_files: record
                .copy_files
                .iter()
                .map(|f| in_vault(f).map(CanonicalPath::new))
                .collect::<Result<_>>()?,
            put_back: record.put_back.clone(),
        };
        Ok((block, undone))
    }

    /// Tells the user that `step` of the vault's start failed, after the sync
    /// itself started.
    pub fn disclose_start_incomplete(&self, step: &str, cause: &anyhow::Error) {
        if let Some(disclosure) = &self.writeback_disclosure {
            disclosure.vault_start_incomplete(&self.root_dir, step, &format!("{cause:#}"));
        }
    }

    /// Tells the user the vault is not synced, naming the cause: for a failure
    /// before the controller watches the vault, which its loop cannot report.
    pub fn sync_not_started_disclosure(&self) -> impl Fn(&str) + Send + 'static {
        let disclosure = self.writeback_disclosure.clone();
        let root = self.root_dir.clone();
        move |cause| {
            if let Some(disclosure) = &disclosure {
                disclosure.vault_sync_not_started(&root, cause);
            }
        }
    }

    /// Write the undone deletions beside the Loro snapshot when they changed.
    async fn persist_undone_deletions(&mut self) -> Result<()> {
        let mut reached = Vec::new();
        for (block, ending) in &self.ending_undone {
            if !self.any_last_bytes_hold(&ending.files, block)? {
                reached.push(block.clone());
            }
        }
        for block in reached {
            self.ending_undone.remove(&block);
        }
        let relative = |path: &Path| -> Result<PathBuf> {
            Ok(path
                .strip_prefix(&self.root_dir)
                .with_context(|| {
                    format!(
                        "{} is outside the vault {}",
                        path.display(),
                        self.root_dir.display()
                    )
                })?
                .to_path_buf())
        };
        let mut records = Vec::new();
        let ending = self
            .ending_undone
            .iter()
            .map(|(block, ending)| (block, &ending.undone));
        for (block, undone) in self.undone_deletions.iter().chain(ending) {
            let mut copy_files = undone
                .copy_files
                .iter()
                .map(|f| relative(f.as_path_buf()))
                .collect::<Result<Vec<_>>>()?;
            copy_files.sort();
            records.push(crate::undone_deletions_file::UndoneDeletionRecord {
                block: block.as_str().to_string(),
                root: undone.root.as_str().to_string(),
                file: relative(&undone.file)?,
                copy_files,
                put_back: undone.put_back.clone(),
            });
        }
        records.sort_by(|a, b| a.block.cmp(&b.block));
        if records == self.persisted_undone {
            return Ok(());
        }
        #[cfg(feature = "crash-injection")]
        crate::crash_injection::reached("before_undone_deletions_written");
        crate::undone_deletions_file::save(self.fs.as_ref(), &self.undone_deletions_dir, &records)
            .await?;
        self.persisted_undone = records;
        Ok(())
    }

    /// Whether one of `files`, as Holon last wrote or read it, holds `block`.
    fn any_last_bytes_hold(&self, files: &[CanonicalPath], block: &EntityUri) -> Result<bool> {
        for file in files {
            let Some(text) = self.last_projection.get(file) else {
                continue;
            };
            let path = file.as_path_buf();
            // Bytes the parser refuses may hold the block: the record stays.
            let Ok(parsed) =
                self.adapter(path)?
                    .parse(path, text, &EntityUri::no_parent(), &self.root_dir)
            else {
                return Ok(true);
            };
            if parsed.blocks.iter().any(|b| b.id == *block) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// After the initial scan: each undone deletion read at boot is checked
    /// against the vault as it is now. A block gone from the store is
    /// resolved, and its put-back leaves the files that still hold it; a block
    /// no copy file holds any more has its deletion stand. A copy file on disk
    /// that the scan did not read may still hold it.
    pub async fn settle_undone_deletions(&mut self) -> Result<()> {
        #[cfg(feature = "crash-injection")]
        if crate::crash_injection::fires("settle_undone_deletions") {
            anyhow::bail!("[crash-injection] settling the undone deletions fails");
        }
        self.end_edited_undone_deletions().await?;
        let ids: Vec<EntityUri> = self.undone_deletions.keys().cloned().collect();
        let mut gone_from_store: HashSet<String> = HashSet::new();
        for id in ids {
            if self.resolve_authoritative_doc(&id).await?.is_none() {
                gone_from_store.insert(id.as_str().to_string());
                self.end_undone_deletion(&id, None);
                continue;
            }
            let undone = &self.undone_deletions[&id];
            let before = undone.copy_files.clone();
            let mut holders: HashSet<CanonicalPath> = if self.copies.contains_key(&undone.root) {
                let root = undone.root.clone();
                self.copy_files_holding(&root, &id)?
                    .into_iter()
                    .filter(|f| before.contains(f))
                    .collect()
            } else {
                HashSet::new()
            };
            holders.extend(before.into_iter().filter(|f| self.unread_at_boot(f)));
            self.undone_deletions
                .get_mut(&id)
                .expect("present above")
                .copy_files = holders;
            if !self.undone_deletions[&id].copy_files.is_empty() {
                self.disclose_undone(&id);
            }
        }
        self.apply_standing_deletions().await?;
        // A crash after the store change and before its write-back leaves the
        // put-back on disk, and the scan skips a file whose bytes it wrote.
        if !gone_from_store.is_empty() {
            self.re_render_all_tracked(&gone_from_store).await?;
        }
        self.persist_undone_deletions().await
    }

    /// `file` is on disk, and the initial scan holds no successful read of it.
    fn unread_at_boot(&self, file: &CanonicalPath) -> bool {
        self.fs.exists(file.as_path_buf())
            && (!self.last_projection.contains_key(file)
                || matches!(
                    self.quarantined.get(file),
                    Some(QuarantineCause::Ingest | QuarantineCause::Refused)
                ))
    }

    async fn on_file_changed_unpersisted(&mut self, path: &Path) -> Result<IngestOutcome> {
        let canonical = CanonicalPath::new(path);
        // Post-boot pre-ingest steps, in INVARIANT ORDER. A vanished file reads
        // as `None` — that is an external deletion, which `ingest_file`
        // handles. During the initial scan neither step applies: the one-shot
        // `heal_title_less_doc_roots` sweep runs once after the scan instead.
        if !self.in_initial_scan() {
            if let Some(disk_content) = self.read_if_present(path).await? {
                // Store-health seam (BugFunnel row 295): a runtime file-watch
                // reingest of a title-less doc-root heals it through the SAME
                // single implementation the boot sweep uses. Never in the
                // ingest fast-path, which certifies byte-identity only. A
                // registered mount's doc-root title is the shared document's,
                // never one derived from the file NAME; its text is ingested
                // below.
                if !matches!(
                    self.probe_share_file(path, &disk_content).await?,
                    ShareProbe::RegisteredMount(..)
                ) {
                    self.heal_title_less_doc_root(path, &disk_content).await?;
                }
            }
        }
        match self.ingest_file(path).await {
            Ok(outcome) => {
                self.settle_quarantine(path, &outcome).await?;
                Ok(outcome)
            }
            Err(e) => {
                // Partial ingest: the DB now holds only a PREFIX of this file's
                // blocks. Refusal: the DB holds what the bytes before it gave.
                // Either way write-back must not render the DB over disk.
                let cause = if e.downcast_ref::<AdapterRefusal>().is_some() {
                    QuarantineCause::Refused
                } else {
                    QuarantineCause::Ingest
                };
                let already_ingest_caused =
                    self.quarantined.insert(canonical.clone(), cause) == Some(cause);
                let held = e
                    .downcast_ref::<AdapterRefusal>()
                    .and_then(|r| r.reason.downcast_ref::<ShareFileHeld>());
                let reads_the_page =
                    held.is_some_and(|held| !matches!(held.cause, HeldCause::ExchangeOpen { .. }));
                if reads_the_page && already_ingest_caused && !self.in_initial_scan() {
                    spec_step("Watcher", path);
                }
                // Raise the file's degraded condition, named by the format that
                // refused it. Every episode re-raises: `emit` replaces by key,
                // so the banner carries the current reason.
                let format = self
                    .formats
                    .require(path)
                    .expect("the ingest that just refused this file resolved an adapter for it")
                    .format_name();
                let reason = format!("{e:#}");
                let only_copy = match held {
                    Some(held) => self
                        .block_reader
                        .get_block_authoritative(&held.page_id)
                        .await
                        .with_context(|| format!("read the page of the held {}", path.display()))?
                        .is_none(),
                    None => false,
                };
                if let Some(disclosure) = &self.writeback_disclosure {
                    match held {
                        Some(held) => disclosure.share_file_held(
                            path,
                            &match only_copy {
                                true => format!(
                                    "{held}. The page is not in Holon, so this file has the \
                                     only copy of its text: \"Keep a copy of my file\" ends the \
                                     hold, a discard does not"
                                ),
                                false => format!(
                                    "{held}. \"Discard my file edit\" drops the text that is in \
                                     the file when you use it"
                                ),
                            },
                            match held.cause {
                                HeldCause::NoBase => holon_conditions::HeldFor::NoBase,
                                HeldCause::ExchangeOpen { .. }
                                | HeldCause::CrashWriteAmbiguous { .. } => {
                                    holon_conditions::HeldFor::OpenWrite
                                }
                                HeldCause::ForeignId { .. } => holon_conditions::HeldFor::ForeignId,
                            },
                        ),
                        None => disclosure.ingest_refused(path, format, &reason),
                    }
                }
                // Nothing is stored before the copy is written, so the next
                // start needs no account of the failure, and no rename waits
                // for the file.
                if !e.is::<CopyNotWritten>() {
                    if let Err(record) = self.record_refusal(path, format, reason).await {
                        return Err(record
                            .context(format!("record the refusal of {}: {e:#}", path.display())));
                    }
                }
                // The held page is homed at its file, so the write-back net
                // takes the file and holds it: every exit of the hold can fire.
                if let Some(page) = held.map(|h| h.page_id.clone()) {
                    self.note_doc_home(&page, path, HomeMembership::Untouched)?;
                }
                // A boot read no page id from the refused bytes, but the row
                // names the page: it is homed here, so it gets no second file.
                // A file that declares another page now is not the home of the
                // row's page, so a file without an id can get that page. A
                // shared page waits.
                if cause == QuarantineCause::Refused {
                    if let Some(page) = self.last_projection_doc.get(&canonical).cloned() {
                        let declared = self.declared_page(&canonical);
                        if declared.is_none_or(|declared| *declared == page)
                            || self.is_shared(&page).await
                        {
                            self.home_at_refused_file(&page, &canonical).await?;
                        }
                    }
                }
                if !already_ingest_caused {
                    // New quarantine episode: re-arm the once-per-episode
                    // skip-log so the first write-back skip is loud again.
                    self.quarantine_skip_logged
                        .lock()
                        .expect("quarantine_skip_logged poisoned")
                        .remove(&canonical);
                    match e.downcast_ref::<AdapterRefusal>() {
                        Some(refusal) => tracing::warn!(
                            path = %path.display(),
                            "[FileSyncController] refused by the {} adapter: {:#}; disclosed as a \
                             condition. Nothing of it is ingested, and it is QUARANTINED from \
                             write-back so no stored state is rendered over the refused bytes. \
                             Un-quarantines on the next fully-successful ingest.",
                            refusal.format,
                            refusal.reason,
                        ),
                        None => tracing::error!(
                            path = %path.display(),
                            error = %format!("{e:#}"),
                            "[FileSyncController] ingest FAILED partway — QUARANTINING this file \
                             from write-back so its truncated DB state is not rendered over disk. \
                             Un-quarantines on the next fully-successful ingest.",
                        ),
                    }
                }
                Err(e)
            }
        }
    }

    /// The page that the read text of `file` declares, by the id the format
    /// adapter reads first. `None` for a text without an id.
    fn declared_page(&self, file: &CanonicalPath) -> Option<&EntityUri> {
        match self.page_claims.get(file) {
            Some(PageClaim::Declares(page)) => Some(page),
            _ => None,
        }
    }

    /// Whether `page`, a page around it or a page below it is shared. A share
    /// state that cannot be read counts as shared.
    async fn is_shared(&self, page: &EntityUri) -> bool {
        let Some(registry) = &self.mount_registry else {
            return false;
        };
        match self.touches_a_share(registry.as_ref(), page).await {
            Ok(shared) => shared,
            Err(e) => {
                tracing::warn!(
                    %page,
                    "[FileSyncController] this page counts as shared, its share state cannot be read: {e:#}",
                );
                true
            }
        }
    }

    async fn touches_a_share(
        &self,
        registry: &dyn MountRegistry,
        page: &EntityUri,
    ) -> Result<bool> {
        for around in self.with_ancestors(page).await? {
            if registry.registered_mount(&around).await?.is_some() {
                return Ok(true);
            }
        }
        // A shared block has a page of its own, which `get_blocks(page)` leaves
        // out.
        for (other, _) in self.block_reader.iter_documents_with_blocks().await? {
            if registry.registered_mount(&other).await?.is_some()
                && self.with_ancestors(&other).await?.contains(page)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `id` and every block above it, up to the root.
    async fn with_ancestors(&self, id: &EntityUri) -> Result<Vec<EntityUri>> {
        let mut chain = Vec::new();
        let mut next = id.clone();
        while next != EntityUri::no_parent() && !next.is_sentinel() {
            anyhow::ensure!(
                !chain.contains(&next),
                "{id} is below itself, through {next}"
            );
            let block = self
                .block_reader
                .get_block_authoritative(&next)
                .await?
                .with_context(|| format!("{next}, above {id}, is not in the block store"))?;
            chain.push(next);
            next = block.parent_id;
        }
        Ok(chain)
    }

    /// Homes `page` at the refused `file`, unless the page has another file or
    /// does not exist.
    async fn home_at_refused_file(&mut self, page: &EntityUri, file: &CanonicalPath) -> Result<()> {
        let homed_elsewhere = self.doc_home.contains_key(page)
            || self.last_projection_doc.iter().any(|(other, doc)| {
                doc == page && other != file && self.fs.exists(other.as_path_buf())
            });
        let path = file.as_path_buf();
        if !homed_elsewhere
            && self
                .block_reader
                .get_block_authoritative(page)
                .await
                .with_context(|| format!("point-read {page}, the page of {}", path.display()))?
                .is_some()
        {
            self.note_doc_home(page, path, HomeMembership::Untouched)?;
        }
        Ok(())
    }

    /// Homes each page that no read file took at the one refused file that
    /// declares it, so it gets no second file. Only after the scan: a refused
    /// file never takes the page from a file that reads. Of several refused
    /// files none is the page's: only the user can tell.
    async fn home_pages_at_refused_files(&mut self) -> Result<()> {
        let mut declared: HashMap<EntityUri, Vec<CanonicalPath>> = HashMap::new();
        for (file, cause) in &self.quarantined {
            if let (QuarantineCause::Refused, Some(page)) = (cause, self.declared_page(file)) {
                declared.entry(page.clone()).or_default().push(file.clone());
            }
        }
        for (page, files) in declared {
            if let [file] = files.as_slice() {
                self.home_at_refused_file(&page, file).await?;
            }
        }
        Ok(())
    }

    /// Disclose one write-back skip of an already-quarantined file: loud the
    /// first time per episode (WARN for a refusal, which is already disclosed
    /// as a condition; ERROR otherwise), `debug` afterwards.
    fn note_quarantine_skip(&self, path: &Path) {
        let first_skip = self
            .quarantine_skip_logged
            .lock()
            .expect("quarantine_skip_logged poisoned")
            .insert(CanonicalPath::new(path));
        let cause = *self
            .quarantined
            .get(&CanonicalPath::new(path))
            .expect("a write-back skip is of a quarantined file");
        if first_skip && cause == QuarantineCause::Refused {
            tracing::warn!(
                path = %path.display(),
                "[FileSyncController] SKIPPING write-back for a refused file: \
                 rendering the stored content over it would overwrite the refused bytes on disk. \
                 Write-back resumes once the file reads again. (Further skips of this file log \
                 at debug.)",
            );
        } else if first_skip {
            tracing::error!(
                path = %path.display(),
                "[FileSyncController] SKIPPING write-back for quarantined file — rendering the \
                 DB's view over disk would DESTROY on-disk lines it cannot account for. The \
                 on-disk file is left intact until the quarantine's cause is disproven (a clean \
                 re-ingest, or a fully-grounded render for a veto-caused entry). (Further skips \
                 of this file log at debug.)",
            );
        } else {
            tracing::debug!(
                path = %path.display(),
                "[FileSyncController] write-back skipped again for quarantined file",
            );
        }
    }

    /// Brings the notice and the write-back net of `file` in step with an
    /// `ingest_file` that ran outside the net.
    async fn settle_ingest(&mut self, file: &CanonicalPath, outcome: &IngestOutcome) -> Result<()> {
        self.settle_quarantine(file.as_path_buf(), outcome).await?;
        self.sync_base_at(file);
        Ok(())
    }

    /// Brings the quarantine of `path` in step with an `ingest_file` that
    /// returned `outcome`.
    async fn settle_quarantine(&mut self, path: &Path, outcome: &IngestOutcome) -> Result<()> {
        match outcome {
            // Clears EITHER cause: an ingest that fully succeeded proves the DB
            // matches the file, which is strictly stronger evidence than the
            // grounded render that retires a veto entry.
            IngestOutcome::Ingested => {
                self.lift_quarantine(path, "ingest fully succeeded").await?;
            }
            // Another file has an id of this file, so a render here replaces
            // text that only this file holds.
            IngestOutcome::RefusedWhileClaimed(_) => {
                self.quarantined
                    .insert(CanonicalPath::new(path), QuarantineCause::Refused);
            }
            IngestOutcome::RefusedEmptyFile
            | IngestOutcome::UnsettledIdentity
            | IngestOutcome::WaitsForScan => {}
        }
        Ok(())
    }

    /// Lift a veto-caused quarantine after a render passed the removal guard
    /// fully grounded.
    /// All-clear for `path`: what is on disk is what the store holds, so a
    /// prior refusal or hold of it no longer stands.
    async fn lift_quarantine(&mut self, path: &Path, why: &str) -> Result<()> {
        // Unconditional: clearing a condition that was never raised
        // broadcasts nothing.
        if let Some(disclosure) = &self.writeback_disclosure {
            disclosure.ingest_recovered(path);
        }
        let canonical = CanonicalPath::new(path);
        if self.persisted_refusals.contains_key(&canonical) {
            self.readable_again
                .extend(self.last_projection_doc.get(&canonical).cloned());
        }
        // A hold of an earlier session is known by its row only.
        if self.is_held(path) || self.persisted_refusals.contains_key(&canonical) {
            self.holds_ended.push(canonical.clone());
        }
        self.clear_recorded_refusal(path).await?;
        if let Some(cause) = self.quarantined.remove(&canonical) {
            // The read that lifts a hold is the spec's watcher step on a held
            // file.
            if cause == QuarantineCause::Refused && !self.in_initial_scan() {
                self.trace_mount_step("Watcher", path).await?;
            }
            self.quarantine_skip_logged
                .lock()
                .expect("quarantine_skip_logged poisoned")
                .remove(&canonical);
            if let Some(disclosure) = &self.writeback_disclosure {
                disclosure
                    .file_condition_cleared(path, holon_conditions::ConditionKind::SHARE_FILE_HELD);
            }
            info!(
                "[FileSyncController] write-back quarantine CLEARED for {} ({why})",
                path.display()
            );
        }
        Ok(())
    }

    fn clear_writeback_quarantine(&mut self, canonical: &CanonicalPath, path: &Path) {
        self.quarantined.remove(canonical);
        self.quarantine_skip_logged
            .lock()
            .expect("quarantine_skip_logged poisoned")
            .remove(canonical);
        info!(
            "[FileSyncController] write-back quarantine CLEARED for {} (a later render passed the \
             removal guard with every absence grounded, so the veto that raised it no longer \
             holds)",
            path.display()
        );
    }

    /// Split-doc-root guard. A mint is only sound when the anchor the ID-less
    /// reconcile reads candidates from is the subtree the mint will land in.
    /// When a file's declared `#+ID:` anchor is DISJOINT from where its own
    /// authored `:ID:` blocks live in the store, that read is blind to the real
    /// siblings — `tiered_match` sees an empty candidate set, mints a fresh
    /// uuid, and the create lands under the authored parent in the OTHER
    /// subtree. Nothing prunes it, so every ingest adds another copy.
    ///
    /// So: refuse. The `Err` quarantines the file from write-back, disclosing
    /// the split root instead of compounding it. Scoped to the parent each
    /// ID-less headline would actually be created under, so an unrelated stale
    /// cross-doc copy elsewhere in the file (which the cross-doc-membership
    /// guard already handles) does not block ingest.
    async fn assert_mint_parents_inside_doc_anchor(
        &self,
        document_uri: &EntityUri,
        parsed_doc_id: &EntityUri,
        incoming: &[Block],
        minted: &HashSet<&str>,
    ) -> Result<()> {
        let parse_parent: HashMap<&EntityUri, &EntityUri> =
            incoming.iter().map(|b| (&b.id, &b.parent_id)).collect();

        for idless in incoming.iter().filter(|b| minted.contains(b.id.id())) {
            // Nearest authored ancestor: the block the mint is parented by.
            let mut mint_parent = &idless.parent_id;
            for _ in 0..100 {
                if !minted.contains(mint_parent.id()) {
                    break;
                }
                let Some(up) = parse_parent.get(mint_parent) else {
                    break;
                };
                mint_parent = up;
            }
            if mint_parent == document_uri || mint_parent == parsed_doc_id {
                continue;
            }
            let Some(stored) = self
                .block_reader
                .get_block_authoritative(mint_parent)
                .await
                .with_context(|| format!("point-read mint parent {mint_parent}"))?
            else {
                continue; // Not in the store yet — created by this same ingest.
            };
            let Some(owner) = self.resolve_authoritative_doc(&stored.parent_id).await? else {
                continue; // Unrooted chain — not evidence of a split anchor.
            };
            if owner == *document_uri || owner == *parsed_doc_id {
                continue;
            }
            // Disclosed on EVERY refused re-ingest, not once per file path:
            // each attempt re-parses the file against a possibly-moved split
            // root, and a reader who only ever sees the first diagnosis cannot
            // tell a still-refused file from one ingest quietly stopped
            // reading.
            let refuse = format!(
                "split doc root: this file declares anchor {document_uri}, but \
                 the block its ID-less headlines would be created under, {}, \
                 is owned by {owner} — outside that anchor's subtree. The \
                 candidate read is blind there, so each of the {} ID-less \
                 headline(s) would mint a fresh id on EVERY ingest. Refusing \
                 to mint; repair the split root.",
                mint_parent,
                minted.len(),
            );
            tracing::error!(
                document_uri = %document_uri,
                mint_parent = %mint_parent,
                owner = %owner,
                "[FileSyncController] {refuse}",
            );
            anyhow::bail!("{refuse}");
        }
        Ok(())
    }

    /// The bare `#+ID` (document identity) declared by the folder-companion
    /// file for a directory `rel_dir`, if one exists on disk. The companion for
    /// a directory `Areas/` is the sibling file `Areas.<ext>` next to it. Read
    /// through the format adapter so this is format-agnostic (org's `#+ID:`,
    /// etc.). Returns `Ok(None)` when there is no companion, or the companion
    /// carries no explicit id (a name-chain-only page).
    async fn companion_doc_id(&self, rel_dir: &str) -> Result<Option<EntityUri>> {
        for ext in self.formats.sorted_extensions() {
            // `rel_dir` is a join of page TITLES, so it carries author-supplied
            // text. An escaping chain must not reach outside the vault for a
            // file whose `#+ID` would then be ADOPTED as a page identity.
            let candidate = VaultPath::inside(
                &self.root_dir,
                self.root_dir.join(format!("{rel_dir}.{ext}")),
            )
            .with_context(|| {
                format!(
                    "folder-companion lookup for '{rel_dir}' left the vault root '{}'",
                    self.root_dir.display()
                )
            })?;
            let candidate = candidate.as_path();
            if self.fs.exists(candidate) {
                let content = self
                    .fs
                    .read_to_string(candidate)
                    .await
                    .with_context(|| format!("read companion {}", candidate.display()))?;
                // By the CANDIDATE's own extension: the union above may span
                // formats, and each answers document identity its own way.
                if let Some(adapter) = self.formats.adapter_for(candidate) {
                    let declared = adapter
                        .doc_id_from_content(&content)
                        .with_context(|| format!("folder companion {}", candidate.display()))?;
                    if declared.is_some() {
                        return Ok(declared);
                    }
                }
            }
        }
        Ok(None)
    }

    /// Resolve (creating as needed) the page for each segment of a name chain,
    /// returning the leaf page. Companion-aware replacement for the doc
    /// manager's `get_or_create_by_name_chain`: when a directory segment has no
    /// page yet, it ADOPTS the segment's folder-companion `#+ID` as the page
    /// identity instead of minting a path-derived placeholder.
    ///
    /// This makes folder-companion reconciliation ORDER-INDEPENDENT (F5,
    /// dogfood 2026-07-22). A child ingested before its folder companion used
    /// to mint a `PageId::for_path(segment)` phantom container; the companion
    /// then landed under its own authoritative `#+ID` via `create_forcing_id`,
    /// leaving TWO pages for the same folder — one owning the subtree, one
    /// childless. Adopting the companion's `#+ID` up front means whoever
    /// ingests first creates the page under the id the companion resolves to,
    /// so no phantom is ever produced. When the companion has no `#+ID` (or no
    /// companion file exists) the id from
    /// [`DocumentManager::page_slot`](crate::sync_ports::DocumentManager::page_slot)
    /// is used — an org page and a `[[link]]`-created page for the same path
    /// still converge on one merge key.
    async fn resolve_dir_page_chain(&self, chain: &[&str]) -> Result<Block> {
        assert!(!chain.is_empty(), "name chain must not be empty");

        let mut current_parent_id = EntityUri::no_parent();
        let mut current_doc: Option<Block> = None;
        let mut accumulated = String::new();

        for segment in chain {
            accumulated = if accumulated.is_empty() {
                segment.to_string()
            } else {
                format!("{accumulated}/{segment}")
            };

            // Adopt the companion `#+ID` when present; else the deterministic
            // path-derived id. Computed even when a page already exists so a
            // divergent claim can be disclosed loudly (never silently picked).
            let companion_id = self.companion_doc_id(&accumulated).await?;

            match self
                .doc_manager
                .find_by_parent_and_name(&current_parent_id, segment)
                .await?
            {
                Some(existing) => {
                    // A page already claims this (parent, title). If a
                    // companion file claims a DIFFERENT authoritative id, two
                    // roots genuinely contend for this folder — disclose both
                    // ids loudly (fail-loud philosophy) rather than silently
                    // adopt-by-guess. Keep the existing page so we don't mint a
                    // third; a one-time dedup migration reconciles legacy rows.
                    if let Some(comp) = &companion_id {
                        if comp != &existing.id {
                            if let Some(disclosure) = &self.writeback_disclosure {
                                disclosure.companion_page_id_overruled(
                                    &accumulated,
                                    &existing.id,
                                    comp,
                                );
                            }
                            tracing::warn!(
                                folder = %accumulated,
                                existing_page_id = %existing.id,
                                companion_id = %comp,
                                "two roots claim the same folder page: an existing page and the \
                                 folder-companion `#+ID` disagree. Keeping the existing page; the \
                                 companion's `#+ID` is NOT adopted here (would orphan the existing \
                                 subtree). Reconcile with a dedup migration."
                            );
                        }
                    }
                    current_parent_id = existing.id.clone();
                    current_doc = Some(existing);
                }
                None => {
                    // `create_forcing_id`: the adopted companion `#+ID` (or the
                    // page_slot id) IS this page's identity — never substitute
                    // a same-`(parent,title)` row minted elsewhere.
                    let create = |id: EntityUri| {
                        let mut new_doc =
                            Block::new_text(id, current_parent_id.clone(), segment.to_string());
                        new_doc.set_page(true);
                        self.doc_manager.create_forcing_id(new_doc)
                    };
                    let page = match companion_id {
                        Some(id) => create(id).await?,
                        None => match self
                            .doc_manager
                            .page_slot(&accumulated, &current_parent_id, segment)
                            .await?
                        {
                            holon_api::PageSlot::Create(id) => create(id.into_entity_uri()).await?,
                            holon_api::PageSlot::Existing(id) => {
                                self.doc_manager
                                    .existing_page(&id.into_entity_uri())
                                    .await?
                            }
                        },
                    };
                    current_parent_id = page.id.clone();
                    current_doc = Some(page);
                }
            }
        }

        Ok(current_doc.unwrap())
    }

    /// Resolve the AUTHORITATIVE owning document of a block by walking its
    /// `parent_id` chain in the write authority (`block_raw` / the Loro tree,
    /// via `get_block_authoritative`) up to the nearest `Page` — the bf071003
    /// pattern, never the lagging matview. `Ok(None)` when the id (or an
    /// ancestor) is absent from the authority: a brand-new / id-less / unknown
    /// block, which is normal ingest and must be left untouched. Depth-bounded.
    async fn resolve_authoritative_doc(&self, id: &EntityUri) -> Result<Option<EntityUri>> {
        self.resolve_authoritative_doc_in(id, &mut crate::sync_ports::BlockRowMemo::new())
            .await
    }

    /// As [`resolve_authoritative_doc`](Self::resolve_authoritative_doc),
    /// sharing `rows` with the rest of the read-only pass that owns it.
    async fn resolve_authoritative_doc_in(
        &self,
        id: &EntityUri,
        rows: &mut crate::sync_ports::BlockRowMemo,
    ) -> Result<Option<EntityUri>> {
        Ok(
            crate::sync_ports::nearest_page_ancestor(self.block_reader.as_ref(), id, rows, None)
                .await?
                .into_page()
                .map(|page| page.id),
        )
    }

    /// The file `owner_doc`'s page lives in, or `None` when it has none.
    async fn owner_file_of(&self, owner_doc: &EntityUri) -> Result<Option<PathBuf>> {
        Ok(self
            .doc_id_to_path(owner_doc, PathIntent::LookupResidence)
            .await?
            .map(|path| path.into_path_buf()))
    }

    fn holds_copy(&self, canonical: &CanonicalPath) -> bool {
        self.copies
            .values()
            .any(|copies| copies.copy_files.contains(canonical))
    }

    /// The blocks `canonical` holds as copies of blocks other files own.
    fn copies_held_by(&self, canonical: &CanonicalPath) -> Vec<EntityUri> {
        self.copies
            .iter()
            .filter(|(_, copies)| copies.copy_files.contains(canonical))
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn disclose_copies(&self, id: &EntityUri) {
        // Every caller has just recorded or looked up the entry.
        let copies = &self.copies[id];
        let mut files: Vec<&Path> = copies
            .copy_files
            .iter()
            .map(|file| file.as_path_buf().as_path())
            .collect();
        files.sort();
        if let Some(disclosure) = &self.writeback_disclosure {
            disclosure.block_in_two_files(
                id,
                &copies.owner_doc,
                copies.owner_file.as_deref(),
                &files,
                copies.conflict,
            );
        }
    }

    /// The subtree of `id` as `owner_file`'s last known bytes hold it, when
    /// the paste into `file` happened in this session: Holon knew `file`
    /// without the block, or `file` appeared after the initial scan. That is
    /// what was copied.
    fn copy_base(
        &self,
        id: &EntityUri,
        owner_file: Option<&Path>,
        file: &Path,
    ) -> Result<Option<Vec<Block>>> {
        let Some(owner_file) = owner_file else {
            return Ok(None);
        };
        let Some(owner_bytes) = self.last_projection.get(&CanonicalPath::new(owner_file)) else {
            return Ok(None);
        };
        let parse = |path: &Path, bytes: &str| -> Result<Vec<Block>> {
            Ok(self
                .adapter(path)?
                .parse(path, bytes, &EntityUri::no_parent(), &self.root_dir)
                .with_context(|| format!("parse Holon's last bytes of {}", path.display()))?
                .blocks)
        };
        let pasted_this_session = match self.last_projection.get(&CanonicalPath::new(file)) {
            Some(file_bytes) => !parse(file, file_bytes)?.iter().any(|b| b.id == *id),
            None => !self.in_initial_scan(),
        };
        if !pasted_this_session {
            return Ok(None);
        }
        let owner_blocks = parse(owner_file, owner_bytes)?;
        let mut members: HashSet<EntityUri> = HashSet::new();
        let mut subtree: Vec<Block> = Vec::new();
        for block in owner_blocks {
            if block.id == *id || members.contains(&block.parent_id) {
                members.insert(block.id.clone());
                subtree.push(block);
            }
        }
        Ok((!subtree.is_empty()).then_some(subtree))
    }

    /// `file` holds the copy `subtree` of `id`, whose owner is `owner_doc`. The
    /// block's first record takes `base`.
    fn record_copy(
        &mut self,
        id: &EntityUri,
        owner_doc: EntityUri,
        owner_file: Option<PathBuf>,
        file: &CanonicalPath,
        subtree: &[&Block],
        base: Option<Vec<Block>>,
    ) {
        let copies = self
            .copies
            .entry(id.clone())
            .or_insert_with(|| BlockCopies {
                owner_doc: owner_doc.clone(),
                owner_file: owner_file.clone(),
                copy_files: Vec::new(),
                ever_held: HashMap::new(),
                base,
                conflict: false,
                owner_deleted: false,
            });
        let changed = copies.owner_doc != owner_doc
            || copies.owner_file != owner_file
            || copies.owner_deleted
            || !copies.copy_files.contains(file);
        copies.owner_doc = owner_doc;
        copies.owner_file = owner_file;
        copies.owner_deleted = false;
        if !copies.copy_files.contains(file) {
            copies.copy_files.push(file.clone());
        }
        copies
            .ever_held
            .entry(file.clone())
            .or_default()
            .extend(subtree.iter().map(|block| block.id.clone()));
        if changed {
            self.disclose_copies(id);
        }
    }

    /// `file` adopted `id`: it is the owner now, and holds no copy of it.
    fn adopt_copy(&mut self, id: &EntityUri, owner_doc: &EntityUri, file: &CanonicalPath) {
        let copies = self
            .copies
            .get_mut(id)
            .unwrap_or_else(|| panic!("{id} was adopted but no file held a copy of it"));
        copies.owner_doc = owner_doc.clone();
        copies.owner_file = Some(file.as_path_buf().clone());
        copies.conflict = false;
        // The adoption plan deleted every undone member of the copy.
        let undone: Vec<EntityUri> = self
            .undone_deletions
            .iter()
            .filter(|(_, undone)| undone.root == *id)
            .map(|(block, _)| block.clone())
            .collect();
        for block in undone {
            self.end_undone_deletion(&block, Some(file));
        }
        self.drop_copy(id, file);
    }

    /// `file` no longer holds a copy of `id`.
    fn drop_copy(&mut self, id: &EntityUri, file: &CanonicalPath) {
        let Some(copies) = self.copies.get_mut(id) else {
            return;
        };
        copies.copy_files.retain(|f| f != file);
        copies.ever_held.remove(file);
        let members: Vec<EntityUri> = self
            .undone_deletions
            .iter()
            .filter(|(_, undone)| undone.root == *id)
            .map(|(block, _)| block.clone())
            .collect();
        for block in members {
            self.undone_leaves_file(&block, file);
        }
        // Found above, and `undone_leaves_file` removes no entry.
        if !self.copies[id].copy_files.is_empty() {
            self.disclose_copies(id);
            return;
        }
        self.copies.remove(id);
        info!("[FileSyncController] block {id} is in one file again");
        if let Some(disclosure) = &self.writeback_disclosure {
            disclosure.block_in_one_file_again(id);
        }
    }

    /// The files holding copies of the blocks in `released`, except `except`.
    fn adopters_of(
        &self,
        released: &HashMap<EntityUri, Release>,
        except: &CanonicalPath,
    ) -> Vec<CanonicalPath> {
        let mut adopters: Vec<CanonicalPath> = self
            .copies
            .iter()
            .filter(|(id, _)| released.contains_key(*id))
            .flat_map(|(_, copies)| copies.copy_files.iter().cloned())
            .filter(|file| file != except)
            .collect();
        adopters.sort_by(|a, b| a.as_path_buf().cmp(b.as_path_buf()));
        adopters.dedup();
        adopters
    }

    /// Ingest `adopters` so they adopt the blocks in `released`. An adopting
    /// ingest that releases blocks itself queues their adopters, and the
    /// outermost call runs them: no ingest nests more than one level deep.
    async fn ingest_adopters(
        &mut self,
        adopters: Vec<CanonicalPath>,
        released: HashMap<EntityUri, Release>,
        released_by: &Path,
    ) -> Result<()> {
        if adopters.is_empty() {
            return Ok(());
        }
        if self.adopting {
            self.adopt_queue.push((adopters, released));
            return Ok(());
        }
        self.adopting = true;
        let result = self.run_adoptions(adopters, released, released_by).await;
        self.adopting = false;
        self.released.clear();
        self.adopt_queue.clear();
        result
    }

    async fn run_adoptions(
        &mut self,
        adopters: Vec<CanonicalPath>,
        released: HashMap<EntityUri, Release>,
        released_by: &Path,
    ) -> Result<()> {
        // Every round adopts or refuses at least one copy, and a refused copy
        // is never released again without a new save.
        let bound = self.copies.len() + 1;
        let mut work = vec![(adopters, released)];
        let mut rounds = 0;
        while let Some((adopters, released)) = work.pop() {
            rounds += 1;
            anyhow::ensure!(
                rounds <= bound,
                "adopting the blocks {} released did not settle after {bound} rounds of \
                 adopting ingests",
                released_by.display(),
            );
            self.released = released;
            for adopter in adopters {
                let adopter_path = adopter.as_path_buf().clone();
                match self.ingest_file(&adopter_path).await {
                    Ok(IngestOutcome::Ingested) => {
                        self.settle_ingest(&adopter, &IngestOutcome::Ingested)
                            .await?
                    }
                    Ok(outcome) => tracing::warn!(
                        adopter = %adopter_path.display(),
                        released_by = %released_by.display(),
                        ?outcome,
                        "[FileSyncController] the file holding released blocks was not ingested; \
                         their owner keeps them until it is"
                    ),
                    Err(e) => {
                        return Err(e).with_context(|| {
                            format!(
                                "{} holds blocks {} released; ingesting it to adopt them",
                                adopter_path.display(),
                                released_by.display(),
                            )
                        });
                    }
                }
            }
            work.append(&mut self.adopt_queue);
        }
        Ok(())
    }

    /// Merge a released `subtree` this file holds with the store's version of
    /// it, owned by `owner_doc`, against the pasted ancestor: each member's
    /// fields, whether it exists, its parent, and its siblings' order. `Err`
    /// names what both sides changed apart, when `on_conflict` refuses.
    async fn plan_adoption(
        &self,
        subtree: &[&Block],
        owner_doc: &EntityUri,
        path: &Path,
        document_uri: &EntityUri,
        on_conflict: OnConflict,
    ) -> Result<std::result::Result<AdoptionPlan, Vec<String>>> {
        let root = subtree[0].id.clone();
        let base: Option<&Vec<Block>> = self
            .copies
            .get(&root)
            .and_then(|copies| copies.base.as_ref());
        let base_blocks: Option<HashMap<EntityUri, &Block>> =
            base.map(|base| base.iter().map(|b| (b.id.clone(), b)).collect());
        let disk: HashMap<EntityUri, &Block> = subtree.iter().map(|b| (b.id.clone(), *b)).collect();

        let mut stored: HashMap<EntityUri, Block> = HashMap::new();
        for block in self.block_reader.get_blocks(owner_doc).await? {
            stored.insert(block.id.clone(), block);
        }
        let root_stored = self
            .block_reader
            .get_block_authoritative(&root)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "block {root} was released by {owner_doc} but the store no longer holds it"
                )
            })?;
        stored.insert(root.clone(), root_stored);
        let mut in_store: HashSet<EntityUri> = HashSet::from([root.clone()]);
        let mut grew = true;
        while grew {
            grew = false;
            for block in stored.values() {
                if !in_store.contains(&block.id) && in_store.contains(&block.parent_id) {
                    in_store.insert(block.id.clone());
                    grew = true;
                }
            }
        }
        stored.retain(|id, _| in_store.contains(id));
        // A member whose deletion from the owner's file was undone is deleted
        // on the owner's side: the put-back is not an edit. Its put-back
        // version is what the copy held when the deletion was undone.
        let undone: Vec<EntityUri> = self
            .undone_deletions
            .iter()
            .filter(|(_, undone)| undone.root == root)
            .map(|(id, _)| id.clone())
            .collect();
        let mut undone_base: HashMap<EntityUri, Block> = HashMap::new();
        for id in &undone {
            if let Some(put_back) = stored.remove(id) {
                undone_base.insert(
                    id.clone(),
                    self.in_file_terms(path, document_uri, &put_back)?,
                );
            }
            in_store.remove(id);
        }

        let positional = self.adapter(path)?.positional_property_keys();
        let mut plan = Planner {
            on_conflict,
            conflicts: Vec::new(),
        };
        let mut kept: HashMap<EntityUri, Block> = HashMap::new();
        let mut adopted_stored: HashMap<EntityUri, Block> = HashMap::new();
        let mut dropped = Vec::new();
        let mut deleted_in_holon = Vec::new();
        let mut ids: Vec<EntityUri> = subtree.iter().map(|b| b.id.clone()).collect();
        let mut store_only: Vec<EntityUri> = in_store
            .iter()
            .filter(|id| !disk.contains_key(*id))
            .cloned()
            .collect();
        store_only.sort();
        ids.extend(store_only);
        for id in &ids {
            let known = base_blocks.is_some();
            let base_block = match &base_blocks {
                Some(base) => base.get(id).copied(),
                None => undone_base.get(id),
            };
            match (disk.get(id), stored.get(id)) {
                (Some(disk_block), Some(stored_block)) => {
                    let store_terms = self.in_file_terms(path, document_uri, stored_block)?;
                    let (mut merged, field_conflicts) = merge_adopted(
                        base_block,
                        disk_block,
                        &store_terms,
                        positional,
                        self.text_merge.as_deref(),
                        on_conflict,
                    )?;
                    merged.created_at = stored_block.created_at;
                    plan.conflicts.extend(
                        field_conflicts
                            .into_iter()
                            .map(|field| format!("{id}: {field}")),
                    );
                    adopted_stored.insert(id.clone(), stored_block.clone());
                    kept.insert(id.clone(), merged);
                }
                (Some(disk_block), None) => {
                    let keep = match base_block {
                        Some(base_block) if !fields_differ(base_block, disk_block, positional) => {
                            false
                        }
                        Some(_) => {
                            plan.decide(format!("{id}: edited in the copy, deleted in Holon"), true)
                        }
                        None if known => true,
                        None => plan.decide(format!("{id}: only in the copy"), true),
                    };
                    if keep {
                        kept.insert(id.clone(), (*disk_block).clone());
                    } else {
                        deleted_in_holon.push(id.clone());
                    }
                }
                (None, Some(stored_block)) => {
                    let store_terms = self.in_file_terms(path, document_uri, stored_block)?;
                    let keep = match base_block {
                        Some(base_block)
                            if !fields_differ(base_block, &store_terms, positional) =>
                        {
                            // The base can hold a line newer than the copy.
                            on_conflict == OnConflict::TakeStore
                        }
                        Some(_) => plan.decide(
                            format!("{id}: edited in Holon, deleted from the copy"),
                            false,
                        ),
                        None if known => true,
                        None => plan.decide(format!("{id}: only in Holon"), false),
                    };
                    if keep {
                        let mut block = store_terms;
                        block.created_at = stored_block.created_at;
                        adopted_stored.insert(id.clone(), stored_block.clone());
                        kept.insert(id.clone(), block);
                    } else {
                        dropped.push(id.clone());
                    }
                }
                (None, None) => unreachable!("{id} comes from the copy or the store"),
            }
        }

        // Parents: the root stays where the copy put it; a member's parent is
        // merged like a field.
        let root_parent = subtree[0].parent_id.clone();
        let parent_of = |blocks: &HashMap<EntityUri, &Block>, id: &EntityUri| {
            blocks.get(id).map(|b| b.parent_id.clone())
        };
        let stored_refs: HashMap<EntityUri, &Block> =
            stored.iter().map(|(id, b)| (id.clone(), b)).collect();
        let mut parents: HashMap<EntityUri, EntityUri> = HashMap::new();
        for id in kept.keys() {
            if *id == root {
                continue;
            }
            let base_parent = base_blocks.as_ref().and_then(|b| parent_of(b, id));
            let disk_parent = parent_of(&disk, id);
            let store_parent = parent_of(&stored_refs, id);
            let parent = match (disk_parent, store_parent) {
                (Some(d), Some(s)) => match &base_parent {
                    Some(b) if d == *b => s,
                    Some(b) if s == *b => d,
                    _ if d == s => d,
                    _ => {
                        if plan.decide(format!("{id}: moved apart"), true) {
                            d
                        } else {
                            s
                        }
                    }
                },
                (Some(d), None) => d,
                (None, Some(s)) => s,
                (None, None) => unreachable!("{id} is kept"),
            };
            parents.insert(id.clone(), parent);
        }
        for (id, parent) in &parents {
            if *parent != root && !kept.contains_key(parent) {
                plan.conflicts.push(format!(
                    "{id}: its parent {parent} is gone from the subtree"
                ));
            }
        }

        // Sibling order, per parent: the side that reordered wins.
        let children_in = |blocks: &[&Block], parent: &EntityUri| -> Vec<EntityUri> {
            blocks
                .iter()
                .filter(|b| b.parent_id == *parent && b.id != root)
                .map(|b| b.id.clone())
                .collect()
        };
        let base_list: Option<Vec<&Block>> = base.map(|b| b.iter().collect());
        let base_holds: HashSet<EntityUri> =
            base_list.iter().flatten().map(|b| b.id.clone()).collect();
        let mut tree: Vec<Block> = Vec::new();
        let mut stack: Vec<EntityUri> = vec![root.clone()];
        while let Some(id) = stack.pop() {
            let mut block = kept
                .get(&id)
                .unwrap_or_else(|| panic!("{id} is in the merged tree but was not kept"))
                .clone();
            block.parent_id = if id == root {
                root_parent.clone()
            } else {
                parents[&id].clone()
            };
            let mine: HashSet<EntityUri> = parents
                .iter()
                .filter(|(_, p)| **p == id)
                .map(|(c, _)| c.clone())
                .collect();
            let disk_order = children_in(subtree, &id);
            let store_order: Vec<EntityUri> = self
                .ordering
                .children(&id)
                .await
                .map_err(|e| anyhow::anyhow!("children of {id} in the store: {e}"))?
                .into_iter()
                .filter(|c| in_store.contains(c))
                .collect();
            let base_order = base_list.as_ref().map(|b| children_in(b, &id));
            // The Base of a copy holds only the copied subtree, so a block from
            // outside it cannot be told from a new one: none counts as new.
            let holds: HashSet<EntityUri> = base_holds
                .iter()
                .chain(&disk_order)
                .chain(&store_order)
                .cloned()
                .collect();
            let base_order = base_order.as_deref().map(|siblings| BaseOrder {
                siblings,
                holds: &holds,
            });
            let order = plan.merge_order(&id, base_order, &disk_order, &store_order, &mine);
            tree.push(block);
            for child in order.into_iter().rev() {
                stack.push(child);
            }
        }
        if !plan.conflicts.is_empty() && on_conflict == OnConflict::Refuse {
            return Ok(Err(plan.conflicts));
        }
        let merged = tree
            .iter()
            .filter_map(|b| {
                adopted_stored
                    .get(&b.id)
                    .map(|stored| (b.id.clone(), (stored.clone(), b.clone())))
            })
            .collect();
        // The store still holds the undone members the merge keeps deleted.
        dropped.extend(
            deleted_in_holon
                .iter()
                .filter(|id| undone.contains(*id))
                .cloned(),
        );
        let overruled = if plan.conflicts.is_empty() {
            None
        } else {
            let mut side: Vec<Block> = match on_conflict {
                OnConflict::TakeDisk => {
                    let mut side = Vec::new();
                    let mut stack = vec![root.clone()];
                    while let Some(id) = stack.pop() {
                        side.push(stored[&id].clone());
                        let children =
                            self.ordering.children(&id).await.map_err(|e| {
                                anyhow::anyhow!("children of {id} in the store: {e}")
                            })?;
                        stack.extend(
                            children
                                .into_iter()
                                .rev()
                                .filter(|child| stored.contains_key(child)),
                        );
                    }
                    side
                }
                OnConflict::TakeStore => subtree.iter().map(|b| (*b).clone()).collect(),
                OnConflict::Refuse => unreachable!("a refused adoption returns its conflicts"),
            };
            side[0].parent_id = document_uri.clone();
            let Rendered { text, losses } = self
                .adapter(path)?
                .render_blocks(&side, path, document_uri)
                .with_context(|| {
                    format!(
                        "render the version of {root} that {} overrules",
                        path.display()
                    )
                })?;
            let mut conflicts = plan.conflicts;
            conflicts.extend(
                losses
                    .iter()
                    .map(|loss| format!("the saved copy leaves out a stored value: {loss}")),
            );
            Some(Overruled { conflicts, text })
        };
        Ok(Ok(AdoptionPlan {
            tree,
            merged,
            dropped,
            deleted_in_holon,
            overruled,
        }))
    }

    /// `id` was deleted from `file`, its own file, and Holon wrote it back:
    /// the copy of `root` another file holds still has it.
    fn disclose_undone_deletion(
        &mut self,
        id: &EntityUri,
        root: &EntityUri,
        file: &Path,
        holders: HashSet<CanonicalPath>,
        put_back: String,
    ) {
        tracing::warn!(
            block_id = %id,
            file = %file.display(),
            ?holders,
            "[FileSyncController] a block deleted from its own file is written back: another \
             file holds a copy of it"
        );
        self.ending_undone.remove(id);
        self.undone_deletions.insert(
            id.clone(),
            UndoneDeletion {
                root: root.clone(),
                file: file.to_path_buf(),
                copy_files: holders,
                put_back,
            },
        );
        self.disclose_undone(id);
    }

    fn disclose_undone(&self, id: &EntityUri) {
        let undone = &self.undone_deletions[id];
        let mut copy_files: Vec<&Path> = undone
            .copy_files
            .iter()
            .map(|f| f.as_path_buf().as_path())
            .collect();
        copy_files.sort();
        if let Some(disclosure) = &self.writeback_disclosure {
            disclosure.deletion_undone(id, &undone.file, &copy_files);
        }
    }

    /// `file` no longer holds `id`, whose deletion from its own file was
    /// undone. The disclosure names the files that still do; with none left
    /// the deletion stands at the next [`take_standing_deletions`].
    fn undone_leaves_file(&mut self, id: &EntityUri, file: &CanonicalPath) {
        let Some(undone) = self.undone_deletions.get_mut(id) else {
            return;
        };
        if undone.copy_files.remove(file) && !self.undone_deletions[id].copy_files.is_empty() {
            self.disclose_undone(id);
        }
    }

    /// The undone deletions no copy file holds any more: they stand now, and
    /// their disclosure clears.
    async fn take_standing_deletions(&mut self) -> Result<Vec<EntityUri>> {
        // A record read at boot is settled after the scan, against every file.
        if self.in_initial_scan() {
            return Ok(Vec::new());
        }
        self.end_edited_undone_deletions().await?;
        let standing: Vec<EntityUri> = self
            .undone_deletions
            .iter()
            .filter(|(_, undone)| undone.copy_files.is_empty())
            .map(|(id, _)| id.clone())
            .collect();
        for id in &standing {
            info!(
                "[FileSyncController] {id} is in no copy file any more; its deletion from its \
                 own file stands"
            );
            self.end_undone_deletion(id, None);
        }
        Ok(standing)
    }

    /// The undone deletions whose block is no longer the version Holon put
    /// back: the user edited it since, so the deletion ends and the block
    /// stays.
    async fn end_edited_undone_deletions(&mut self) -> Result<()> {
        // An ended deletion uncovers its block in its ancestors' fingerprints.
        loop {
            let covered: HashSet<EntityUri> = self.undone_deletions.keys().cloned().collect();
            let mut ended = false;
            for id in covered.iter() {
                let Some(block) = self.block_reader.get_block_authoritative(id).await? else {
                    continue;
                };
                let undone = &self.undone_deletions[id];
                if self
                    .put_back_fingerprint(&undone.file, &undone.root, &block, &covered)
                    .await?
                    == undone.put_back
                {
                    continue;
                }
                let undone = self.undone_deletions.remove(id).expect("present above");
                info!(
                    "[FileSyncController] {id} was edited, moved or given new children since \
                     Holon put it back into {}; its deletion no longer stands",
                    undone.file.display()
                );
                if let Some(disclosure) = &self.writeback_disclosure {
                    disclosure.undone_deletion_resolved(id);
                    disclosure.deletion_ended_by_edit(id, &undone.file);
                }
                ended = true;
                break;
            }
            if !ended {
                return Ok(());
            }
        }
    }

    /// What a standing deletion of `block` removes, hashed: its parent, and
    /// the block with every descendant outside `covered` as `file`'s format
    /// writes them. Equal for two versions the file cannot tell apart.
    /// `covered` holds the blocks whose own undone deletion decides them.
    async fn put_back_fingerprint(
        &self,
        file: &Path,
        root: &EntityUri,
        block: &Block,
        covered: &HashSet<EntityUri>,
    ) -> Result<String> {
        use sha2::Digest;
        let owner = self
            .resolve_authoritative_doc(&block.id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("{} is under no page in the store", block.id))?;
        let mut children: HashMap<EntityUri, Vec<Block>> = HashMap::new();
        for b in self.block_reader.get_blocks(&owner).await? {
            children.entry(b.parent_id.clone()).or_default().push(b);
        }
        let mut terms = self.in_file_terms(file, root, block)?;
        terms.parent_id = root.clone();
        let mut subtree = vec![terms];
        let mut stack: Vec<&Block> = children
            .get(&block.id)
            .into_iter()
            .flatten()
            .rev()
            .collect();
        while let Some(member) = stack.pop() {
            if covered.contains(&member.id) {
                continue;
            }
            let mut terms = self.in_file_terms(file, root, member)?;
            terms.parent_id = member.parent_id.clone();
            subtree.push(terms);
            stack.extend(children.get(&member.id).into_iter().flatten().rev());
        }
        let text = self
            .adapter(file)?
            .render_blocks(&subtree, file, root)
            .with_context(|| format!("render the put-back version of {}", block.id))?
            .text;
        Ok(format!(
            "{:x}",
            sha2::Sha256::digest(format!("{}\n{text}", block.parent_id).as_bytes())
        ))
    }

    /// The copy files of `root` whose copy holds `id`, as they were last read.
    fn copy_files_holding(
        &self,
        root: &EntityUri,
        id: &EntityUri,
    ) -> Result<HashSet<CanonicalPath>> {
        let mut holders = HashSet::new();
        // Every caller takes `root` from the keys of `copies`.
        for file in &self.copies[root].copy_files {
            let path = file.as_path_buf();
            let text = self.last_projection.get(file).ok_or_else(|| {
                anyhow::anyhow!(
                    "{} holds a copy of {root} but was never read this session",
                    path.display()
                )
            })?;
            let parsed = self
                .adapter(path)?
                .parse(path, text, &EntityUri::no_parent(), &self.root_dir)
                .with_context(|| format!("re-read the copy of {root} in {}", path.display()))?;
            let parents: HashMap<&EntityUri, &EntityUri> = parsed
                .blocks
                .iter()
                .map(|b| (&b.id, &b.parent_id))
                .collect();
            let mut cursor = id;
            while let Some(parent) = parents.get(cursor) {
                if *parent == root {
                    holders.insert(file.clone());
                    break;
                }
                cursor = parent;
            }
        }
        Ok(holders)
    }

    /// The undone deletion of `id` ends: its disclosure clears. Its record
    /// stays in the vault while its own file, or `adopted_by`, still holds
    /// the block.
    fn end_undone_deletion(&mut self, id: &EntityUri, adopted_by: Option<&CanonicalPath>) {
        let undone = self
            .undone_deletions
            .remove(id)
            .unwrap_or_else(|| panic!("{id} has no undone deletion to end"));
        let files = std::iter::once(CanonicalPath::new(&undone.file))
            .chain(adopted_by.cloned())
            .collect();
        self.ending_undone
            .insert(id.clone(), EndingUndone { undone, files });
        if let Some(disclosure) = &self.writeback_disclosure {
            disclosure.undone_deletion_resolved(id);
        }
    }

    /// Holon deleted `id`, and `file`, which held a copy of it, brought it
    /// back as its own block.
    fn keep_after_delete(&mut self, id: &EntityUri, file: &CanonicalPath) {
        info!(
            "[FileSyncController] block {id} was deleted in Holon but {} still holds it; it is \
             that file's block now",
            file.as_path_buf().display(),
        );
        self.kept_after_delete.insert(id.clone(), file.clone());
        if let Some(disclosure) = &self.writeback_disclosure {
            disclosure.deleted_block_kept_in_file(id, file.as_path_buf());
        }
    }

    fn forget_kept_after_delete(&mut self, id: &EntityUri) {
        if self.kept_after_delete.remove(id).is_some() {
            if let Some(disclosure) = &self.writeback_disclosure {
                disclosure.deleted_block_gone_from_file(id);
            }
        }
    }

    /// `rendered` with every copy `canonical` holds kept where `disk` has it
    /// (D229.b): a render from the store would drop them.
    fn keep_copies(
        &self,
        path: &Path,
        canonical: &CanonicalPath,
        rendered: &str,
        disk: &str,
    ) -> Result<String, CopiesNotKept> {
        let held = self.copies_held_by(canonical);
        if held.is_empty() {
            return Ok(rendered.to_string());
        }
        let bare: Vec<String> = held.iter().map(|id| id.id().to_string()).collect();
        let keep = || {
            let adapter = self.adapter(path)?;
            let kept = adapter.keep_subtrees(disk, rendered, &bare)?;
            adapter
                .parse(path, &kept, &EntityUri::no_parent(), &self.root_dir)
                .context("Holon's text with the copies that the file holds cannot be read back")?;
            Ok(kept)
        };
        keep().map_err(|reason| CopiesNotKept {
            path: path.to_path_buf(),
            reason,
        })
    }

    /// Save `text`, which an overruling change replaces in `path`, as a
    /// conflict copy beside it, once per ingest: `saved` holds the copy this
    /// ingest made. A copy already holding `text` is reused. The overruling
    /// change may run only once this returns.
    async fn save_conflict_copy(
        &mut self,
        path: &Path,
        text: &str,
        saved: &mut Option<PathBuf>,
    ) -> Result<PathBuf> {
        if let Some(copy) = saved {
            return Ok(copy.clone());
        }
        let canonical = CanonicalPath::new(path);
        for copy in self.conflict_copies.get(&canonical).into_iter().flatten() {
            if self.fs.exists(copy)
                && self.fs.read(copy).await.with_context(|| {
                    format!(
                        "read the conflict copy {} of {}",
                        copy.display(),
                        path.display()
                    )
                })? == text.as_bytes()
            {
                return Ok(saved.insert(copy.clone()).clone());
            }
        }
        let millis = self.clock.now_millis();
        let copy = (0..holon_core::conflict_copy::SEQ_COUNT)
            .map(|seq| holon_core::conflict_copy::path_for(path, millis, seq))
            .find(|candidate| !self.fs.exists(candidate))
            .with_context(|| {
                format!(
                    "every conflict copy name of {} for this second is taken, so the text a \
                     change overrules is not saved and that change does not run",
                    path.display()
                )
            })?;
        self.fs
            .write(&copy, text.as_bytes())
            .await
            .with_context(|| {
                format!(
                    "save the text a change overrules in {} as the conflict copy {}; without it \
                     that change does not run",
                    path.display(),
                    copy.display()
                )
            })?;
        tracing::warn!(
            file = %path.display(),
            conflict_copy = %copy.display(),
            "[FileSyncController] saved the text a change overrules as a conflict copy"
        );
        self.conflict_copies
            .entry(canonical)
            .or_default()
            .push(copy.clone());
        Ok(saved.insert(copy).clone())
    }

    /// Save the side an adoption of `block_id` into `path` overrules as a
    /// conflict copy, and disclose it. `disk_content` is `path` as this
    /// ingest read it, and `saved` the copy of it this ingest made.
    async fn disclose_overruled_adoption(
        &mut self,
        block_id: &EntityUri,
        path: &Path,
        on_conflict: OnConflict,
        overruled: &Overruled,
        disk_content: &str,
        saved: &mut Option<PathBuf>,
    ) -> Result<()> {
        let conflicts = &overruled.conflicts;
        match on_conflict {
            OnConflict::TakeStore => {
                let copy = self.save_conflict_copy(path, disk_content, saved).await?;
                tracing::warn!(
                    %block_id,
                    file = %path.display(),
                    ?conflicts,
                    conflict_copy = %copy.display(),
                    "[FileSyncController] Holon moved a block into the page of a file that holds \
                     a copy edited apart from it; Holon's version stands"
                );
                if let Some(disclosure) = &self.writeback_disclosure {
                    disclosure.file_edit_overruled(
                        block_id,
                        path,
                        &overruled.text,
                        HolonChange::Moved,
                        &copy,
                    );
                }
            }
            OnConflict::TakeDisk => {
                let copy = self
                    .save_conflict_copy(path, &overruled.text, &mut None)
                    .await?;
                tracing::warn!(
                    %block_id,
                    file = %path.display(),
                    ?conflicts,
                    conflict_copy = %copy.display(),
                    "[FileSyncController] a file adopts its copy of a block edited apart from \
                     Holon's version, which the user deleted; the copy stands"
                );
                if let Some(disclosure) = &self.writeback_disclosure {
                    disclosure.holon_edit_overruled(
                        block_id,
                        path,
                        &overruled.text,
                        conflicts,
                        &copy,
                    );
                }
            }
            OnConflict::Refuse => unreachable!("a refused adoption overrules nothing"),
        }
        Ok(())
    }

    /// What the store and `path` hold: their blocks, and the page itself where
    /// the file has another one and the stored one is more than a name.
    fn texts_of_both(
        &self,
        path: &Path,
        page: &Block,
        page_of_file: Option<&Block>,
        stored: &[Block],
        parsed: &[Block],
    ) -> Result<(Vec<Block>, Vec<Block>)> {
        let mut in_store = stored.to_vec();
        in_store.retain(|block| block.id != page.id);
        let mut in_file = parsed.to_vec();
        if let Some(page_of_file) = page_of_file {
            let name_only = Block::new_text(page.id.clone(), page.parent_id.clone(), page.title());
            let text_of = |page: &Block| self.text_without_id(path, &page.id, page);
            if text_of(&self.in_file_terms(path, &page.id, page)?)? != text_of(&name_only)? {
                in_store.insert(0, page.clone());
                in_file.push(as_page(page_of_file.clone(), page));
            }
        }
        Ok((in_store, in_file))
    }

    /// Save the version of `page` in the store as a conflict copy, and
    /// disclose it, when `known`, the blocks that `path` holds or held, lack a
    /// text of `stored`.
    async fn keep_unheld_texts(
        &mut self,
        path: &Path,
        page: &Block,
        stored: &[Block],
        known: &[Block],
    ) -> Result<()> {
        let text_of = |block: &Block| self.text_without_id(path, &page.id, block);
        let held = known
            .iter()
            .map(text_of)
            .collect::<Result<HashSet<String>>>()?;
        let mut unheld: HashMap<EntityUri, (String, String)> = HashMap::new();
        for block in stored {
            let text = text_of(&self.in_file_terms(path, &page.id, block)?)?;
            if !held.contains(&text) {
                unheld.insert(block.id.clone(), (text, format!("{:?}", block.content)));
            }
        }
        // The text that Holon ships is not the user's.
        for (asset, text) in &self.seed_assets {
            let seed = self
                .adapter(asset)?
                .parse(
                    &self.root_dir.join(asset),
                    text,
                    &EntityUri::no_parent(),
                    &self.root_dir,
                )
                .with_context(|| format!("parse the bundled asset {}", asset.display()))?;
            if seed.document.id == page.id {
                let shipped_page = as_page(seed.document, page);
                for block in seed.blocks.iter().chain([&shipped_page]) {
                    let shipped = text_of(block)?;
                    unheld.retain(|_, (text, _)| *text != shipped);
                }
            }
        }
        if unheld.is_empty() {
            return Ok(());
        }
        let Rendered { text, losses } = self
            .renderer
            .render_document(&page.id, path)
            .await
            .with_context(|| {
                format!(
                    "render the version of page {} that {} overrules",
                    page.id,
                    path.display()
                )
            })?;
        let lines: Vec<String> = stored
            .iter()
            .filter_map(|block| unheld.get(&block.id).map(|(_, line)| line.clone()))
            .collect();
        let mut conflicts = vec![format!("page {:?}: {}", page.title(), lines.join(", "))];
        conflicts.extend(
            losses
                .iter()
                .map(|loss| format!("the saved copy leaves out a stored value: {loss}")),
        );
        let texts: Vec<&String> = unheld.values().map(|(text, _)| text).collect();
        let mut saved = self.conflict_copy_holding(path, page, &texts).await?;
        let copy = match self.save_conflict_copy(path, &text, &mut saved).await {
            Ok(copy) => copy,
            Err(e) => {
                let cause = if is_read_only_failure(&e) {
                    ", which is on a read-only file system,"
                } else {
                    ""
                };
                return Err(e.context(CopyNotWritten(format!(
                    "the change in {}{cause} is not read in yet; it is safe in the file. Save the \
                     file again or restart Holon to try again",
                    path.display()
                ))));
            }
        };
        tracing::warn!(
            page = %page.id,
            file = %path.display(),
            ?conflicts,
            conflict_copy = %copy.display(),
            "[FileSyncController] the file is read into the page without stored texts that it never \
             had; the copy holds them"
        );
        if let Some(disclosure) = &self.writeback_disclosure {
            disclosure.holon_edit_overruled(&page.id, path, &text, &conflicts, &copy);
        }
        Ok(())
    }

    /// A conflict copy beside `path` that holds each of `texts`. A start that
    /// stopped before the store changed has left one.
    async fn conflict_copy_holding(
        &self,
        path: &Path,
        page: &Block,
        texts: &[&String],
    ) -> Result<Option<PathBuf>> {
        let folder = path.parent().expect("a vault file has a folder");
        let scanned = self
            .fs
            .scan_directory(folder)
            .await
            .with_context(|| format!("list {}", folder.display()))?;
        for copy in scanned.files {
            if copy.parent() != Some(folder)
                || copy.extension() != path.extension()
                || !holon_core::conflict_copy::is_conflict_copy(&copy)
            {
                continue;
            }
            let text = self
                .fs
                .read_to_string(&copy)
                .await
                .with_context(|| format!("read the conflict copy {}", copy.display()))?;
            let parsed =
                self.adapter(path)?
                    .parse(path, &text, &EntityUri::no_parent(), &self.root_dir);
            let parsed = match parsed {
                Ok(parsed) => parsed,
                Err(e) => {
                    tracing::warn!(
                        conflict_copy = %copy.display(),
                        error = %format!("{e:#}"),
                        "[FileSyncController] a conflict copy cannot be read; a new one is made"
                    );
                    continue;
                }
            };
            let copied_page = as_page(parsed.document, page);
            let held = parsed
                .blocks
                .iter()
                .chain([&copied_page])
                .map(|block| self.text_without_id(path, &page.id, block))
                .collect::<Result<HashSet<String>>>()?;
            if texts.iter().all(|text| held.contains(*text)) {
                return Ok(Some(copy));
            }
        }
        Ok(None)
    }

    /// `block` alone as the format writes it, without its id: a headline that
    /// has none gets a new one at each parse. The page `doc` comes without its
    /// layout, which a page that no file was read into does not have.
    fn text_without_id(&self, path: &Path, doc: &EntityUri, block: &Block) -> Result<String> {
        let mut block = block.clone();
        let MarkedText { text, marks } = compared(&block);
        block.content = text;
        block.marks = (!marks.is_empty()).then_some(marks);
        if block.id == *doc {
            block.properties.retain(|key, _| !key.starts_with('_'));
        } else {
            block.id = EntityUri::block("any");
        }
        self.block_file_text(path, doc, &block)
    }

    /// `block` alone, as the format writes it into `path`; the page `doc`
    /// itself is the part of the file above the first headline.
    fn block_file_text(&self, path: &Path, doc: &EntityUri, block: &Block) -> Result<String> {
        if block.id == *doc {
            return Ok(self
                .adapter(path)?
                .render_document(block, &[], path, doc)
                .with_context(|| format!("render page {doc} as {} writes it", path.display()))?
                .text);
        }
        let mut alone = block.clone();
        alone.parent_id = doc.clone();
        Ok(self
            .adapter(path)?
            .render_blocks(&[alone], path, doc)
            .with_context(|| format!("render block {} as {} writes it", block.id, path.display()))?
            .text)
    }

    /// Whether the store's version of a block holds a change the file can carry
    /// and `base` does not. Its place is not compared.
    fn changed_in_holon(
        &self,
        path: &Path,
        doc: &EntityUri,
        base: &Block,
        store: &Block,
    ) -> Result<bool> {
        let positional = self.adapter(path)?.positional_property_keys();
        Ok(fields_differ(base, store, positional)
            && fields_differ(
                &self.in_file_terms(path, doc, base)?,
                &self.in_file_terms(path, doc, store)?,
                positional,
            ))
    }

    /// The text blocks of the base of `path` under each parent, in the order of
    /// its text. Empty when the base is the store itself, which no block can
    /// have moved against.
    async fn base_sibling_order(
        &self,
        path: &Path,
        rel_path: &Path,
        doc: &EntityUri,
        parsed_doc: &EntityUri,
        old: &HashMap<EntityUri, Block>,
    ) -> Result<HashMap<EntityUri, Vec<EntityUri>>> {
        let canonical = CanonicalPath::new(path);
        let base_text = self.base_text(&canonical, rel_path).await;
        let mut order: HashMap<EntityUri, Vec<EntityUri>> = HashMap::new();
        if base_text.is_empty() {
            return Ok(order);
        }
        for block in self
            .adapter(path)?
            .parse(path, &base_text, &EntityUri::no_parent(), &self.root_dir)
            .with_context(|| format!("parse the merge base of {}", path.display()))?
            .blocks
        {
            if matches!(block.content_type, holon_api::ContentType::Text) {
                order
                    .entry(base_parent(old, parsed_doc, doc, &block))
                    .or_default()
                    .push(block.id);
            }
        }
        Ok(order)
    }

    /// Which of the blocks `path` deleted stay. `old` is the base, `new` the
    /// parse, `store` the document's current blocks.
    #[allow(clippy::too_many_arguments)]
    async fn kept_from_outside_delete(
        &self,
        path: &Path,
        rel_path: &Path,
        doc: &EntityUri,
        parsed_doc: &EntityUri,
        old: &HashMap<EntityUri, Block>,
        new: &HashMap<EntityUri, Block>,
        store: &HashMap<EntityUri, Block>,
    ) -> Result<KeptFromDelete> {
        let mut kept = KeptFromDelete::default();
        let gone: HashSet<&EntityUri> = old
            .keys()
            .filter(|id| *id != doc && !new.contains_key(*id) && store.contains_key(*id))
            .collect();
        if gone.is_empty() {
            return Ok(kept);
        }
        let base_order = self
            .base_sibling_order(path, rel_path, doc, parsed_doc, old)
            .await?;
        let mut moved: HashSet<EntityUri> = HashSet::new();
        let parents: HashSet<&EntityUri> = gone.iter().map(|id| &store[*id].parent_id).collect();
        for parent in parents {
            if let Some(before) = base_order.get(parent) {
                let now = self
                    .ordering
                    .children(parent)
                    .await
                    .map_err(|e| anyhow::anyhow!("ordering.children failed: {e}"))?;
                moved.extend(moved_siblings(before, &now));
            }
        }
        for block in store.values().filter(|block| block.id != *doc) {
            let above: Vec<&EntityUri> =
                std::iter::successors(Some(block), |block| store.get(&block.parent_id))
                    .map(|block| &block.id)
                    .filter(|id| gone.contains(*id))
                    .collect();
            let Some(nearest) = above.first() else {
                continue;
            };
            let changed = match old.get(&block.id) {
                None => !new.contains_key(&block.id),
                Some(base) if base_parent(old, parsed_doc, doc, base) != block.parent_id => true,
                // A block the file still holds reaches the store as an update.
                Some(_) if new.contains_key(&block.id) => false,
                Some(base) => {
                    moved.contains(&block.id) || self.changed_in_holon(path, doc, base, block)?
                }
            };
            if changed {
                kept.changed.insert((*nearest).clone());
                kept.ids.extend(above.into_iter().cloned());
            }
        }
        Ok(kept)
    }

    /// Both the file and Holon changed `fields` of `block` apart: Holon's
    /// values stand, and the file goes to a conflict copy. `block` is as the
    /// file holds it.
    async fn disclose_fields_overruled(
        &mut self,
        path: &Path,
        doc: &EntityUri,
        block: &Block,
        fields: Vec<String>,
        disk_content: &str,
        conflict_copy: &mut Option<PathBuf>,
    ) -> Result<()> {
        let file_text = self.block_file_text(path, doc, block)?;
        let copy = self
            .save_conflict_copy(path, disk_content, conflict_copy)
            .await?;
        tracing::warn!(
            block_id = %block.id,
            file = %path.display(),
            ?fields,
            %file_text,
            conflict_copy = %copy.display(),
            "[FileSyncController] the file and Holon changed the same fields of a block in \
             different ways; Holon's values stand and the file's are not ingested"
        );
        if let Some(disclosure) = &self.writeback_disclosure {
            disclosure.file_edit_overruled(
                &block.id,
                path,
                &file_text,
                HolonChange::Edited { fields },
                &copy,
            );
        }
        Ok(())
    }

    /// The text of the merge base of `path`; empty when there is none.
    async fn base_text(&self, canonical: &CanonicalPath, rel_path: &Path) -> String {
        match self.last_projection.get(canonical) {
            Some(last) if !last.is_empty() => last.clone(),
            _ => self.booted_base_for(canonical, rel_path).await,
        }
    }

    /// The page row to store for a file whose own is `disk`: each side's change
    /// since the base, or `None` where Holon changed nothing or no base says
    /// so. `landed` is Holon's text that may be in the file beside the base.
    async fn merge_page(
        &self,
        path: &Path,
        rel_path: &Path,
        disk: &Block,
        store: &Block,
        landed: Option<&str>,
    ) -> Result<Option<MergedPage>> {
        let base_text = self.base_text(&CanonicalPath::new(path), rel_path).await;
        if base_text.is_empty() {
            return Ok(None);
        }
        let format = self.adapter(path)?;
        let page_of = |text: &str| -> Result<Block> {
            let parsed = format
                .parse(path, text, &EntityUri::no_parent(), &self.root_dir)
                .with_context(|| format!("parse the page of the base of {}", path.display()))?;
            Ok(as_page(parsed.document, store))
        };
        let doc = &store.id;
        let disk = as_page(disk.clone(), store);
        let mut base = page_of(&base_text)?;
        let mut text_merge = self.text_merge.as_deref();
        if let Some(landed) = landed.map(page_of).transpose()? {
            if block_differs(format.as_ref(), &disk, &base)
                && block_differs(format.as_ref(), &landed, &base)
            {
                let [of_base, of_landed, of_disk] =
                    [&base, &landed, &disk].map(|page| compared(page).text);
                let from_landed = made_from_landed(&of_base, &of_landed, &of_disk);
                if !block_differs(format.as_ref(), &disk, &landed) || from_landed == Some(true) {
                    base = landed;
                } else if from_landed.is_none() && of_landed != of_base {
                    // A text merge from the wrong one of the two applies
                    // Holon's change twice.
                    text_merge = None;
                }
            }
        }
        // A field that the store lacks is unknown there, not deleted.
        let mut known = store.clone();
        for (key, value) in &base.properties {
            if !key.starts_with('_') && !known.properties.contains_key(key) {
                known.properties.insert(key.clone(), value.clone());
            }
        }
        let before = self.in_file_terms(path, doc, &base)?;
        let held = self.in_file_terms(path, doc, &known)?;
        let positional = format.positional_property_keys();
        if !fields_differ(&before, &held, positional) {
            return Ok(None);
        }
        let (mut row, mut conflicts) = merge_adopted(
            Some(&before),
            &self.in_file_terms(path, doc, &disk)?,
            &held,
            positional,
            text_merge,
            OnConflict::TakeStore,
        )
        .with_context(|| format!("merge page {doc} of {} with the store", path.display()))?;
        // The layout of a page rendered alone is not that of its file.
        let changed = layout_updates(&disk, &base);
        row.properties.retain(|key, _| !key.starts_with('_'));
        for (side, from_file) in [(&disk, true), (store, false)] {
            for (key, value) in &side.properties {
                if key.starts_with('_') && (from_file || !changed.contains_key(key.as_str())) {
                    row.properties.insert(key.clone(), value.clone());
                }
            }
        }
        conflicts.extend(
            format
                .merge_page_carriers(&base, &disk, store, &mut row)
                .with_context(|| format!("merge the head of page {doc} of {}", path.display()))?,
        );
        Ok(Some(MergedPage {
            row,
            disk,
            conflicts,
        }))
    }

    /// `block` as the format writes and re-reads it, so a field the file
    /// cannot carry never reads as an edit.
    fn in_file_terms(&self, path: &Path, doc: &EntityUri, block: &Block) -> Result<Block> {
        let text = self.block_file_text(path, doc, block)?;
        let parsed = self
            .adapter(path)?
            .parse(path, &text, &EntityUri::no_parent(), &self.root_dir)
            .with_context(|| {
                format!("re-read block {} as {} writes it", block.id, path.display())
            })?;
        if block.id == *doc {
            return Ok(as_page(parsed.document, block));
        }
        parsed
            .blocks
            .into_iter()
            .find(|b| b.id == block.id)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "block {} is not in its own rendering for {}: {text:?}",
                    block.id,
                    path.display()
                )
            })
    }

    /// Whether Holon's own record says this path last held NON-EMPTY content —
    /// i.e. whether an empty parse of it would delete anything.
    ///
    /// `last_projection_hash` is loaded from `file.content_hash` at startup, so
    /// the answer survives a restart. The session map alone would call every
    /// file new at cold boot, which is exactly when a save in flight is most
    /// dangerous to get wrong.
    fn holds_content_for(&self, canonical: &CanonicalPath) -> bool {
        if let Some(projected) = self.last_projection.get(canonical) {
            return !projected.is_empty();
        }
        match self.last_projection_hash.get(canonical) {
            Some(recorded) => *recorded != self.projection_hash(""),
            None => false,
        }
    }

    /// Read `path`, or `Ok(None)` when it has vanished (an external deletion —
    /// the ingest path resolves that, not the pre-ingest steps).
    async fn read_if_present(&self, path: &Path) -> Result<Option<String>> {
        match self.fs.read_to_string(path).await {
            Ok(content) => Ok(Some(content)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e)
                .with_context(|| format!("[FileSyncController] Cannot read {}", path.display())),
        }
    }

    /// Whether `path` is the file of a registered shared-subtree mount.
    ///
    /// The decision keys on AUTHORITATIVE state (a real mount node in the
    /// global Loro tree, via `mount_registry`), NOT on parsed drawer content:
    /// `:share-role: mount:` / `:shared-tree-id:` round-trip verbatim from ANY
    /// user file. Content is only a cheap substring PRE-FILTER that keeps
    /// normal files off the parse path — it matches EITHER marker
    /// (`share-role` on the mount, `shared-tree-id` stamped on descendants),
    /// since a page share's mount drawer does not always round-trip while its
    /// descendants' `shared-tree-id` always does. A file with neither marker
    /// is still asked for by its document id. No registry (SqlOnly / tests)
    /// ⇒ `Ordinary`.
    async fn probe_share_file(&self, path: &Path, disk_content: &str) -> Result<ShareProbe> {
        // A shared-subtree projection file is one Holon RENDERED from a shared
        // Loro doc. A read-only-tier format is authoritative input Holon never
        // writes, so it can never be one — and asking costs a full parse,
        // which for a wasm plugin is the interpreter run the whole cold-boot
        // skip exists to avoid. Keyed on the TIER, not on an extension, so a
        // format added later inherits the answer.
        if self.adapter(path)?.write_tier() == WriteTier::ReadOnly {
            return Ok(ShareProbe::Ordinary);
        }
        let lc = disk_content.to_ascii_lowercase();
        if !lc.contains("share-role") && !lc.contains("shared-tree-id") {
            // A page share with no stamped headline left carries no marker, so
            // its document id decides. An id the format refuses never gets
            // here from the ingest, which refuses that file by name first.
            let (Some(reg), Ok(Some(id))) = (
                &self.mount_registry,
                self.adapter(path)?.doc_id_from_content(disk_content),
            ) else {
                return Ok(ShareProbe::Ordinary);
            };
            return Ok(match reg.registered_mount(&id).await? {
                Some(kind) => ShareProbe::RegisteredMount(id, kind),
                None => ShareProbe::Ordinary,
            });
        }
        let parsed = self.adapter(path)?.parse(
            path,
            disk_content,
            &EntityUri::no_parent(),
            &self.root_dir,
        )?;
        if !is_shared_subtree_projection(&parsed.document, &parsed.blocks) {
            return Ok(ShareProbe::Ordinary);
        }
        let kind = match &self.mount_registry {
            Some(reg) => reg.registered_mount(&parsed.document.id).await?,
            None => None,
        };
        Ok(match kind {
            Some(kind) => ShareProbe::RegisteredMount(parsed.document.id, kind),
            None => ShareProbe::UnregisteredDrawer(parsed.document.id),
        })
    }

    /// The Base rule of a registered mount file. Its
    /// text is ingested as the delta Base -> disk like any org file's, but
    /// never against a missing Base: a diff against the store would revert
    /// every peer operation the file does not hold. Without a Base this
    /// session, the one the previous run persisted is read. With none, a
    /// file that equals the render becomes the Base, and
    /// any other file is held: refused with a visible condition, its
    /// write-back stopped until the file changes.
    async fn mount_base_gate(
        &mut self,
        path: &Path,
        canonical: &CanonicalPath,
        disk_content: &str,
    ) -> Result<MountBase> {
        let (page_id, kind) = match self.probe_share_file(path, disk_content).await? {
            ShareProbe::Ordinary => return Ok(MountBase::Ordinary),
            ShareProbe::UnregisteredDrawer(page_id) => {
                tracing::warn!(
                    path = %path.display(),
                    page_id = %page_id,
                    "[FileSyncController] a `share-role` drawer property was found on a page that \
                     is NOT a registered shared-subtree mount — ingesting it as a normal file."
                );
                return Ok(MountBase::Ordinary);
            }
            ShareProbe::RegisteredMount(page_id, kind) => (page_id, kind),
        };
        let has_session_base = self
            .last_projection
            .get(canonical)
            .is_some_and(|base| !base.is_empty());
        if self.slot_in_use(canonical) && (self.is_held(path) || !has_session_base) {
            return Err(AdapterRefusal {
                path: path.to_path_buf(),
                format: self.adapter(path)?.format_name(),
                reason: anyhow::Error::new(ShareFileHeld {
                    page_id,
                    cause: HeldCause::ExchangeOpen {
                        slot: crate::fs_port::swap_temp_path(path)?,
                    },
                }),
            }
            .into());
        }
        if self.in_initial_scan() {
            spec_step("Boot", path);
        } else if !self.is_held(path)
            && self.last_projection.get(canonical).map(String::as_str) != Some(disk_content)
        {
            spec_step("Watcher", path);
        }
        if has_session_base {
            return self
                .foreign_id_gate(path, page_id, kind, disk_content)
                .await;
        }
        let rel_path = path.strip_prefix(&self.root_dir).with_context(|| {
            format!(
                "{} is not under the vault root {}",
                path.display(),
                self.root_dir.display()
            )
        })?;
        if let Some(expected) = self.booted_base_hash.get(canonical) {
            let row = EntityUri::file(&rel_path.to_string_lossy());
            let persisted = self
                .base_sidecars
                .get(&row, expected)
                .await
                .with_context(|| format!("read the persisted Base of {}", path.display()))?;
            // The ingest reads this Base again as an ordinary file's, so
            // both take the same merge rule.
            if let Some(base) = persisted.filter(|base| !base.is_empty()) {
                let ids = self.edited_by_both(path, canonical, &base, disk_content)?;
                if !ids.is_empty() {
                    return Err(AdapterRefusal {
                        path: path.to_path_buf(),
                        format: self.adapter(path)?.format_name(),
                        reason: anyhow::Error::new(ShareFileHeld {
                            page_id,
                            cause: HeldCause::CrashWriteAmbiguous { ids },
                        }),
                    }
                    .into());
                }
                return self
                    .foreign_id_gate(path, page_id, kind, disk_content)
                    .await;
            }
        }
        let rendered = self.render_file_by_doc_id(&page_id, path).await?;
        if rendered == disk_content {
            self.last_projection
                .insert(canonical.clone(), disk_content.to_string());
            return Ok(MountBase::Adopted);
        }
        Err(AdapterRefusal {
            path: path.to_path_buf(),
            format: self.adapter(path)?.format_name(),
            reason: anyhow::Error::new(ShareFileHeld {
                page_id,
                cause: HeldCause::NoBase,
            }),
        }
        .into())
    }

    /// The blocks that Holon's write of `path` in an earlier run changed and
    /// the user edited since, so it is not known which of the two versions the
    /// edit is based on.
    fn edited_by_both(
        &self,
        path: &Path,
        canonical: &CanonicalPath,
        base: &str,
        disk_content: &str,
    ) -> Result<Vec<EntityUri>> {
        let Some(intent) = self.undecided_intent(canonical) else {
            return Ok(Vec::new());
        };
        let adapter = self.adapter(path)?;
        let blocks = |what: &str, text: &str| -> Result<Vec<Block>> {
            Ok(adapter
                .parse(path, text, &EntityUri::no_parent(), &self.root_dir)
                .with_context(|| format!("parse the {what} of {}", path.display()))?
                .blocks)
        };
        let base = blocks("Base", base)?
            .into_iter()
            .map(|b| (b.id.clone(), b))
            .collect();
        let (_, edited) = base_per_block(
            base,
            blocks("open Intent", intent)?,
            &blocks("text", disk_content)?,
            adapter.as_ref(),
        );
        Ok(edited)
    }

    /// The foreign-id rule of a mount file with a Base: a block
    /// the file declares that the store holds in another document is a move
    /// into the shared document, which every peer would get. The file is
    /// held until the user publishes it here or takes another exit.
    async fn foreign_id_gate(
        &mut self,
        path: &Path,
        page_id: EntityUri,
        kind: crate::sync_ports::MountKind,
        disk_content: &str,
    ) -> Result<MountBase> {
        let ids = self.foreign_ids(path, &page_id, disk_content).await?;
        if ids.is_empty() {
            return Ok(MountBase::Ingest(kind));
        }
        let mut cut = Vec::new();
        for (block, source) in
            crate::sync_ports::find_foreign_blocks(self.block_reader.as_ref(), &ids, &page_id)
                .await
                .with_context(|| format!("the sources of the blocks {} declares", path.display()))?
        {
            if !self.source_declares(&source, &block.id).await? {
                cut.push(block.id);
            }
        }
        Err(AdapterRefusal {
            path: path.to_path_buf(),
            format: self.adapter(path)?.format_name(),
            reason: anyhow::Error::new(ShareFileHeld {
                page_id,
                cause: HeldCause::ForeignId { ids, cut },
            }),
        }
        .into())
    }

    /// The blocks `disk_content` declares that the store holds outside the
    /// document `page_id`.
    async fn foreign_ids(
        &self,
        path: &Path,
        page_id: &EntityUri,
        disk_content: &str,
    ) -> Result<Vec<EntityUri>> {
        let parsed = self.adapter(path)?.parse(
            path,
            disk_content,
            &EntityUri::no_parent(),
            &self.root_dir,
        )?;
        let own: HashSet<EntityUri> = self
            .block_reader
            .doc_block_topology(page_id)
            .await
            .with_context(|| format!("read the blocks of the shared page {page_id}"))?
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let unknown: Vec<EntityUri> = parsed
            .blocks
            .iter()
            .map(|b| b.id.clone())
            .filter(|id| id != page_id && !own.contains(id))
            .collect();
        Ok(self
            .block_reader
            .get_blocks_authoritative(&unknown)
            .await
            .with_context(|| format!("look up the blocks {} declares", path.display()))?
            .into_iter()
            .map(|b| b.id)
            .collect())
    }

    /// "Publish it here": every foreign block,
    /// copied or cut, is published as a new block under a fresh id, which
    /// replaces its id in the file; Loro moves no block across documents.
    /// The next read of the file is an ordinary edit. With no foreign block
    /// left (the source's cut was read in first) only that read is owed.
    pub(super) async fn publish_here(&mut self, path: &Path) -> Result<()> {
        let canonical = CanonicalPath::new(path);
        anyhow::ensure!(
            self.quarantined.get(&canonical) == Some(&QuarantineCause::Refused),
            "PublishHere: {} is not held",
            path.display()
        );
        self.free_the_slot(path).await?;
        let basis = read_basis(&self.fs, path).await?;
        let disk = basis
            .content
            .clone()
            .ok_or_else(|| anyhow::anyhow!("PublishHere: the held {} is gone", path.display()))?;
        let ShareProbe::RegisteredMount(page_id, _) = self.probe_share_file(path, &disk).await?
        else {
            anyhow::bail!("PublishHere: {} is no share mount file", path.display());
        };
        let foreign = self.foreign_ids(path, &page_id, &disk).await?;
        let parsed =
            self.adapter(path)?
                .parse(path, &disk, &EntityUri::no_parent(), &self.root_dir)?;
        let fresh: HashMap<EntityUri, EntityUri> = parsed
            .blocks
            .iter()
            .filter(|b| foreign.contains(&b.id))
            .map(|b| (b.id.clone(), EntityUri::block_random()))
            .collect();
        if fresh.is_empty() {
            spec_step("PublishHere", path);
            return Ok(());
        }
        let text = with_fresh_ids(&disk, &fresh);
        let declared: HashSet<EntityUri> = self
            .adapter(path)?
            .parse(path, &text, &EntityUri::no_parent(), &self.root_dir)?
            .blocks
            .into_iter()
            .map(|b| b.id)
            .collect();
        anyhow::ensure!(
            fresh
                .iter()
                .all(|(old, new)| !declared.contains(old) && declared.contains(new)),
            "PublishHere: the copy of {} does not declare the fresh ids {fresh:?}",
            path.display()
        );
        let rel_path = path.strip_prefix(&self.root_dir).with_context(|| {
            format!(
                "{} is not under the vault root {}",
                path.display(),
                self.root_dir.display()
            )
        })?;
        let exchange_inode = basis.stamp.inode();
        self.record_write(&canonical, rel_path, &page_id, exchange_inode)
            .await
            .with_context(|| format!("PublishHere: did not write {}", path.display()))?;
        let before = self.replaced_intent(&canonical);
        self.open_exchanges.insert(
            canonical.clone(),
            OpenExchange {
                write: OpenWrite::Publish,
                exchange_inode,
                page: PageNow::Unknown,
                before,
                staged_save: None,
            },
        );
        spec_step("PublishHere", path);
        let published = self.swap_mount_file(path, &basis, &text).await;
        self.note_exchanged(&canonical, &published);
        trace_exchange(path, &published);
        match &published {
            Ok(WriteBack::Written) => self
                .empty_the_slot(path)
                .await
                .with_context(|| format!("PublishHere: wrote {}", path.display()))?,
            Ok(WriteBack::Changed) => {}
            Err(e) if is_definite_refusal(e) => {}
            Err(_) => return published.map(drop),
        }
        self.finish_exchange(path).await?;
        match published? {
            WriteBack::Written => {
                spec_step("PublishDone", path);
                Ok(())
            }
            WriteBack::Changed => anyhow::bail!(
                "PublishHere: {} changed while Holon published it; nothing written",
                path.display()
            ),
        }
    }

    /// Whether the file of the document `source` still declares `block`. A
    /// document without a file is its store, which still holds the block.
    async fn source_declares(&self, source: &EntityUri, block: &EntityUri) -> Result<bool> {
        let Some(file) = self
            .doc_id_to_path(source, PathIntent::LookupResidence)
            .await?
        else {
            return Ok(true);
        };
        let file = file.as_path();
        if !self.fs.exists(file) {
            return Ok(true);
        }
        let text = self
            .fs
            .read_to_string(file)
            .await
            .with_context(|| format!("PublishHere: read the source file {}", file.display()))?;
        Ok(self
            .adapter(file)?
            .parse(file, &text, &EntityUri::no_parent(), &self.root_dir)?
            .blocks
            .iter()
            .any(|b| b.id == *block))
    }

    /// The user's exit from the hold of the share mount file `path`: Holon
    /// writes the render over the file and drops a temp file a crashed
    /// exchange left. Returns the hash written. `KeepCopy` first keeps the
    /// file's text outside the vault. Both exits keep the temp file's text,
    /// which the user never saw.
    ///
    /// One read of the held file gives the text kept, the page and the basis
    /// of the write, so a save after it stops the write and the page stays
    /// held. The write goes to the held path, whatever the page's title names.
    pub(super) async fn exit_hold(&mut self, path: &Path, exit: HoldExit) -> Result<String> {
        let canonical = CanonicalPath::new(path);
        anyhow::ensure!(
            self.quarantined.get(&canonical) == Some(&QuarantineCause::Refused),
            "{exit:?}: {} is not held",
            path.display()
        );
        let basis = read_basis(&self.fs, path).await?;
        let disk = basis
            .content
            .as_deref()
            .with_context(|| format!("{exit:?}: the held {} is gone", path.display()))?;
        let ShareProbe::RegisteredMount(page_id, _) = self.probe_share_file(path, disk).await?
        else {
            anyhow::bail!("{exit:?}: {} is no share mount file", path.display());
        };
        let recorded = self
            .open_exchanges
            .get(&canonical)
            .and_then(|open| open.exchange_inode);
        let tmp = crate::fs_port::swap_temp_path(path)?;
        let left = self
            .fs
            .read_exchange_slot(path, recorded)
            .await
            .with_context(|| format!("{exit:?}: read the exchange temp file {}", tmp.display()))?
            .map(|left| left.text);
        let (shown, action) = match exit {
            HoldExit::DiscardFileEdit => (None, "DiscardFileEdit"),
            HoldExit::KeepCopy => (Some(disk), "KeepCopy"),
            HoldExit::PublishHere => unreachable!("publish_here takes the PublishHere exit"),
        };
        let texts: Vec<&str> = shown
            .into_iter()
            .chain(left.as_deref().filter(|left| *left != disk))
            .collect();
        if !texts.is_empty() {
            let copies = self.copies_of(path, &texts).await?;
            if let Some(disclosure) = &self.writeback_disclosure {
                disclosure.file_copy_kept(path, &copies, holon_conditions::KeptCopy::HeldText);
            }
        }
        if left.is_some() {
            self.fs.remove(&tmp).await.with_context(|| {
                format!("{exit:?}: remove the exchange temp file {}", tmp.display())
            })?;
        }
        spec_step(action, path);
        let vault_path = VaultPath::inside(&self.root_dir, path.to_path_buf())?;
        let hash = self
            .write_render(&page_id, &vault_path, &basis)
            .await
            .with_context(|| format!("{exit:?}: write the render over {}", path.display()))?;
        self.quarantined.remove(&canonical);
        self.holds_ended.push(canonical.clone());
        self.quarantine_skip_logged
            .lock()
            .expect("quarantine_skip_logged poisoned")
            .remove(&canonical);
        self.clear_recorded_refusal(path).await?;
        if let Some(disclosure) = &self.writeback_disclosure {
            disclosure
                .file_condition_cleared(path, holon_conditions::ConditionKind::SHARE_FILE_HELD);
        }
        Ok(hash)
    }

    /// Keep each of `texts`, the text `of` of `path`, as a copy outside the
    /// vault (under `.holon/kept/`, which no scan reads), and disclose the
    /// copies.
    pub async fn keep_copy(
        &mut self,
        path: &Path,
        texts: &[&str],
        of: holon_conditions::KeptCopy,
    ) -> Result<Vec<PathBuf>> {
        let copies = self.copies_of(path, texts).await?;
        if let Some(disclosure) = &self.writeback_disclosure {
            disclosure.file_copy_kept(path, &copies, of);
        }
        Ok(copies)
    }

    /// The copies of `texts`, as [`keep_copy`](Self::keep_copy) makes them, not
    /// disclosed yet. A text that has a copy gets no second one: a step that
    /// was cut short runs again over the same texts.
    async fn copies_of(&self, path: &Path, texts: &[&str]) -> Result<Vec<PathBuf>> {
        let at = self.kept_copies_at(path)?;
        let dir = at.parent().expect("a kept copy has a folder");
        let there = self
            .fs
            .list_dir(dir)
            .with_context(|| format!("list the kept copies in {}", dir.display()))?;
        let mut kept: HashMap<String, PathBuf> = HashMap::new();
        for copy in there {
            if !holon_core::conflict_copy::is_copy_of(&copy, &at) {
                continue;
            }
            match self.fs.read_own_file(&copy).await {
                Ok(Some(text)) => {
                    kept.insert(text, copy);
                }
                Ok(None) => {}
                Err(e) => tracing::warn!(
                    copy = %copy.display(),
                    "[FileSyncController] a kept copy is not readable, so its text is kept again \
                     when the hold needs it: {e:#}"
                ),
            }
        }
        let mut copies: Vec<PathBuf> = Vec::new();
        for text in texts {
            if !kept.contains_key(*text) {
                let copy = self.write_kept_copy(path, &at, text).await?;
                kept.insert(text.to_string(), copy);
            }
            copies.push(kept[*text].clone());
        }
        Ok(copies)
    }

    /// The path in `.holon/kept/` that the names of the copies of `path` are
    /// made from; its folder exists.
    fn kept_copies_at(&self, path: &Path) -> Result<PathBuf> {
        let rel_path = path.strip_prefix(&self.root_dir).with_context(|| {
            format!(
                "{} is outside the vault {}",
                path.display(),
                self.root_dir.display()
            )
        })?;
        let below = Path::new("kept").join(rel_path);
        let dir = crate::state_dir::StateDir::ensure(
            self.fs.as_ref(),
            &self.root_dir,
            below.parent().expect("a vault file has a parent directory"),
        )
        .with_context(|| format!("make the folder of the kept copies of {}", path.display()))?;
        Ok(dir
            .path()
            .join(rel_path.file_name().expect("a vault file has a name")))
    }

    async fn write_kept_copy(&self, path: &Path, at: &Path, text: &str) -> Result<PathBuf> {
        let millis = self.clock.now_millis();
        let copy = (0..holon_core::conflict_copy::SEQ_COUNT)
            .map(|seq| holon_core::conflict_copy::path_for(at, millis, seq))
            .find(|c| !self.fs.exists(c))
            .with_context(|| {
                format!(
                    "every kept-copy name of {} for this second is taken, so Holon does not \
                     replace its text",
                    path.display()
                )
            })?;
        self.fs
            .write(&copy, text.as_bytes())
            .await
            .with_context(|| {
                format!(
                    "keep the text Holon replaces in {} at {}",
                    path.display(),
                    copy.display()
                )
            })?;
        Ok(copy)
    }

    /// Echo suppression: if disk content matches last_projection, skip.
    /// Otherwise, diff against last_projection to compute create/update/delete
    /// ops.
    #[tracing::instrument(skip(self), name = "org.ingest_file", fields(path = %path.display()))]
    async fn ingest_file(&mut self, path: &Path) -> Result<IngestOutcome> {
        // Boxed: inline, the state of the body overflows a 2 MiB test thread.
        Box::pin(self.ingest_file_body(path)).await
    }

    async fn ingest_file_body(&mut self, path: &Path) -> Result<IngestOutcome> {
        // Model.md invariant 11: skip (only) a byte-syncer conflict artifact
        // that appears at runtime — ingesting it would create a duplicate-ID
        // document. Disclosed, never silent; normal files are unaffected.
        if crate::sync_conflict::is_sync_conflict_artifact(path) {
            tracing::error!(
                path = %path.display(),
                "[FileSyncController] Model.md invariant 11: byte-syncer conflict artifact detected \
                 at runtime — SKIPPING ingestion of this file. A byte-level file syncer \
                 (Syncthing/iCloud/Dropbox) on the vault is out of contract; cross-device \
                 convergence must go through Loro/P2P."
            );
            return Ok(IngestOutcome::Ingested);
        }
        let canonical = CanonicalPath::new(path);
        let basis = match self.name_waits.remove(&canonical) {
            Some(basis) => basis,
            None => match self.fs.read_stamped(path).await {
                Ok(basis) => basis,
                Err(e) => {
                    self.page_claims.insert(canonical, PageClaim::Unknown);
                    return Err(e).with_context(|| {
                        format!("[FileSyncController] Cannot read {}", path.display())
                    });
                }
            },
        };
        let Some(disk_content) = basis.content.clone() else {
            // The file is gone. Usually the user removed it outside Holon and
            // its document's blocks cascade — but a page rename's retire also
            // removes a file, so `on_file_deleted` proves the vanished path
            // owned the document before deleting anything.
            self.on_file_deleted(path, &canonical).await?;
            return Ok(IngestOutcome::Ingested);
        };

        // A 0-byte file at a path Holon HOLDS CONTENT FOR is a save in flight:
        // every truncate-then-write save makes the target observable at zero
        // length first, and parsing it yields zero blocks, which the ingest
        // diff turns into a delete of every block the document had. Refuse it
        // and wait for the bytes.
        //
        // At a path Holon holds nothing for there is no such document, and a
        // 0-byte file is not an intermediate at all: it is what an empty
        // title-less page RENDERS to, so refusing it would make that page
        // uncreatable from disk and unrecoverable after a restart.
        //
        // An `AcceptRemoval` reads the emptiness: the user said the blocks go.
        if disk_content.trim().is_empty()
            && self.holds_content_for(&canonical)
            && self.accepting_removal.as_ref() != Some(&canonical)
        {
            info!(
                "[FileSyncController] {} is 0 bytes — skipping ingest until it has content (a \
                 save in flight, or an empty file); the document at this path is untouched",
                path.display()
            );
            return Ok(IngestOutcome::RefusedEmptyFile);
        }

        tracing::debug!(
            "[ORGSYNC_ENTER] {} disk_len={} last_len={} has_key={} equal={}",
            path.display(),
            disk_content.len(),
            self.last_projection.get(&canonical).map_or(0, String::len),
            self.last_projection.contains_key(&canonical),
            self.last_projection.get(&canonical) == Some(&disk_content),
        );

        // Phase 1 cold-boot fast-path: when `last_projection` has no entry
        // (first time we see this file this session) but `last_projection_hash`
        // — loaded from `file.content_hash` at startup — matches the disk
        // bytes hashed with the same renderer-version-prefixed sha256, the
        // ingest path is a guaranteed no-op (we wrote this content last time
        // and nothing changed on disk). Skip ingest entirely; stamp
        // `last_projection` as this file's merge base.
        //
        // Approach A (disk-bytes hash, not projection hash): the false-miss
        // case (user externally edited in a benign way — trailing newline,
        // property reorder — that re-renders to the same projection) costs
        // exactly one parse + diff + zero block ops (Phase 2 ensures the
        // edge sets don't churn either), then re-stamps the hash. Bounded
        // and only fires on actual edits. Approach B (projection hash) would
        // parse + render every file on every boot to confirm "skip" — a
        // guaranteed cost per boot we don't pay here.
        let disk_hash = self.projection_hash(&disk_content);
        if let Some(row) = self.rival_rows.get_mut(&canonical) {
            if let RivalRow::Unread(recorded) = row {
                *row = if *recorded == disk_hash {
                    RivalRow::Unchanged
                } else {
                    RivalRow::Changed
                };
            }
        }
        // Both of the fast path's obligations — proving the content is present
        // in every active store, and recording where the document lives — need
        // the document's identity, so it is resolved ONCE here and its absence
        // makes the skip unreachable.
        //
        // Two ways to get it, one per identity kind. An `Embedded` format was
        // rendered by Holon (its hash matched one we stamped) so it carries
        // `#+ID:`; one that somehow does not takes the full ingest, which
        // resolves identity properly. A `ByRecordedHome` format — every wasm
        // plugin, whose guest is a pure function over bytes — has no id in the
        // file at all, so its document is the one the last ingest recorded for
        // this path. Without that second door an authoritative `.cook` vault is
        // re-parsed through the interpreter on every boot.
        let adapter = self.adapter(path)?;
        let disk_root = match adapter.document_identity() {
            holon_core::DocumentIdentity::Embedded => {
                let declared = adapter.doc_id_from_content(&disk_content);
                let claim = match &declared {
                    Ok(id) => id.clone().map(PageClaim::Declares),
                    Err(_) => Some(PageClaim::Unknown),
                };
                match claim {
                    Some(claim) => self.page_claims.insert(canonical.clone(), claim),
                    None => self.page_claims.remove(&canonical),
                };
                declared.map_err(|reason| AdapterRefusal {
                    path: path.to_path_buf(),
                    format: adapter.format_name(),
                    reason,
                })?
            }
            holon_core::DocumentIdentity::ByRecordedHome => {
                self.last_projection_doc.get(&canonical).cloned()
            }
        };

        // The duplicate-`#+ID:` refusal sits AHEAD of both doors into a home
        // record: the byte-identity skip below records one without resolving
        // identity, and the full ingest records one after resolving it. A file
        // that gets past here on a claimed id would take the claimant's home,
        // and the claimant's own next edit would then be the one refused.
        if let Some(root) = &disk_root {
            match self.live_claimant_of(root, &canonical).await {
                Ok(Some(claimant)) => {
                    let is_copy = self.last_projection.get(&CanonicalPath::new(&claimant))
                        == Some(&disk_content);
                    self.disclose_duplicate_doc_id(root, &claimant, path, &canonical, is_copy);
                    return Ok(IngestOutcome::RefusedWhileClaimed(ClaimedId::Document(
                        root.clone(),
                    )));
                }
                Ok(None) => {}
                Err(e) => {
                    self.disclose_unsettled_identity(root, path, &canonical, &e);
                    return Ok(IngestOutcome::UnsettledIdentity);
                }
            }
        }

        debug!(
            path = %path.display(),
            stored = ?self.last_projection_hash.get(&canonical),
            disk = %disk_hash,
            root = ?disk_root,
            "[FileSyncController] cold-boot skip candidate"
        );
        // Only a file not yet read this session: after that, `last_projection`
        // is what Holon last wrote or read, and the check above decides.
        let first_sight = !self.last_projection.contains_key(&canonical);
        if let (true, Some(stored), Some(root)) = (
            first_sight,
            self.last_projection_hash.get(&canonical),
            &disk_root,
        ) {
            // Invariant: fast-path skip requires the content present in EVERY
            // active store, not just SQL. The matching hash proves the SQL
            // side; `content_present_in_all_stores` additionally proves the
            // Loro side when Loro is an active store. A SQL hash match with an
            // empty Loro tree (the 2026-07-06 reset hole: fresh `.loro` +
            // retained SQL row) must NOT skip — skipping leaves SQL and Loro
            // silently diverged and the next Loro create fails at
            // `resolve_parent_tree_id`.
            //
            // This predicate certifies ONLY byte-identity + store presence. It
            // deliberately does NOT reason about store HEALTH (e.g. a
            // title-less doc-root) — encoding a specific degradation here would
            // leak the next degradation class through the same skip.
            // Store-health repair is a separate, unconditional concern owned by
            // `heal_title_less_doc_roots` (boot sweep) + the file-watch heal
            // seam. A failed ingest bails before it stamps the hash, so a
            // recorded refusal means the store may hold what that ingest wrote.
            if stored == &disk_hash
                && !self.persisted_refusals.contains_key(&canonical)
                && self.content_present_in_all_stores(root).await?
            {
                debug!(
                    "[FileSyncController] Skipping {} — disk hash matches stored \
                     file.content_hash and content present in all active stores (cold-boot fast \
                     path)",
                    path.display()
                );
                // The skip bypasses the ingest that would normally record where
                // this document lives, so record it here — otherwise a page
                // renamed later in a session that booted an unchanged vault has
                // no previous home to retire and stays DOUBLE-HOMED, and a
                // deletion of this path has no ownership proof to cascade on.
                // BOTH records, as the full ingest writes both: a rename
                // retires the union of them (`prior_page_homes`), so one left
                // unwritten is one home the retire cannot reach.
                // The skip never parses the file, so a read-only home's block
                // membership can only come from the `file` row carrying the
                // hash this skip just matched — the two are written by one
                // UPDATE. A matched hash with no membership is therefore a
                // damaged row, and the skip is refused rather than taken: the
                // full ingest below re-derives the membership from the file
                // itself. Neither of the alternatives is admissible — a parent
                // walk would leave the walk alive on the boot every returning
                // user takes, and aborting this file would leave its blocks
                // registered nowhere, which is exactly the edits-accepted
                // state the refusal exists to prevent.
                // A writable file declares no read-only membership, so its home
                // record needs none; a read-only one may take the skip only
                // when the row it matched carries the blocks the skipped parse
                // would have declared.
                let membership = if self.read_only_docs.is_some() && self.is_read_only_path(path) {
                    self.persisted_read_only_blocks
                        .get(&canonical)
                        .cloned()
                        .map(|blocks| {
                            ReadOnlyMembers::from_persisted_row(path, blocks)
                                .map(HomeMembership::Declared)
                                .map_err(|e| anyhow::anyhow!("[FileSyncController] {e}"))
                        })
                        .transpose()?
                } else {
                    Some(HomeMembership::Untouched)
                };
                match membership {
                    // Falls through to the full ingest below, which re-derives
                    // the membership from the file and rewrites the row.
                    None => tracing::error!(
                        path = %path.display(),
                        "[FileSyncController] the file row's `content_hash` matched but it \
                         carries no `read_only_blocks`, so the cold-boot skip cannot know which \
                         blocks this authoritative file owns. Re-ingesting the file instead of \
                         skipping it; the ingest rewrites both.",
                    ),
                    Some(membership) => {
                        self.note_doc_home(root, path, membership)?;
                        if let Some(ref registrar) = self.alias_registrar {
                            registrar.register_alias(root, path).await;
                        }
                        self.trace_mount_step("Boot", path).await?;
                        // The store was at the bytes of this hash, so they are
                        // the base, also of an edit that no write began.
                        if !self.booted_base_hash.contains_key(&canonical)
                            && !self.is_read_only_path(path)
                        {
                            self.record_missing_base(&canonical, &disk_hash, &disk_content)
                                .await?;
                        }
                        self.last_projection.insert(canonical.clone(), disk_content);
                        return Ok(IngestOutcome::Ingested);
                    }
                }
            }
        }

        let mount = self
            .mount_base_gate(path, &canonical, &disk_content)
            .await?;
        if mount == MountBase::Adopted {
            return Ok(IngestOutcome::Ingested);
        }

        info!(
            "[FileSyncController] Processing external change: {}",
            path.display()
        );

        // Boot-ingest instrumentation (holon_latency target, Option 0). Marks
        // the start of the real ingest path (past the mount skip + the
        // cold-boot fast-path skip). `boot_parse` / `boot_write` /
        // `boot_place_wait` / `boot_feed_wait` split this file's cost;
        // `boot_file` (per-file total) is emitted by the scan driver in
        // `run_file_sync_controller`.
        let t_ingest = std::time::Instant::now();

        let rel_path = path.strip_prefix(&self.root_dir).map_err(|e| {
            anyhow::anyhow!(
                "File {} not under root {}: {}",
                path.display(),
                self.root_dir.display(),
                e
            )
        })?;

        // Resolve the document entity. `#+ID: <bare>` (when present) is the
        // authoritative identity — it survives renames. When absent we fall
        // back to name-chain resolution and emit `#+ID:` on the next render
        // so subsequent loads pick up the stable identity from the file.
        let ingest_adapter = self.adapter(path)?;
        // Ingest of one file is atomic on its parse: the parse runs before the
        // document entity is resolved or minted, so a refused file leaves no
        // block behind at all. It depends on nothing the resolution below
        // produces — the parse's parent is `no_parent()` and the controller
        // reparents afterwards.
        let embeds_id =
            ingest_adapter.document_identity() == holon_core::DocumentIdentity::Embedded;
        let new_parse = ingest_adapter
            .parse(path, &disk_content, &EntityUri::no_parent(), &self.root_dir)
            .map_err(|reason| {
                if embeds_id && disk_root.is_none() {
                    self.page_claims
                        .insert(canonical.clone(), PageClaim::ByName);
                }
                AdapterRefusal {
                    path: path.to_path_buf(),
                    format: ingest_adapter.format_name(),
                    reason,
                }
            })?;
        let id_in_file = ingest_adapter
            .doc_id_from_content(&disk_content)
            .map_err(|reason| AdapterRefusal {
                path: path.to_path_buf(),
                format: ingest_adapter.format_name(),
                reason,
            })?;

        // D102.a — the block-level twin of the duplicate-`#+ID:` refusal, and
        // it sits at the same place in the pipeline: after the parse (which
        // writes nothing) and before the document is resolved or minted, so a
        // refused file leaves not one block behind. Refusing the WHOLE file is
        // the only choice that keeps a document whole; dropping just the
        // colliding subtree would ingest a file the user never wrote.
        if let Some((slug, claimant)) = self
            .colliding_block_slug(&new_parse.blocks, &new_parse.document.id, &canonical)
            .await?
        {
            self.disclose_duplicate_block_slug(&slug, &claimant, path, &canonical);
            return Ok(IngestOutcome::RefusedWhileClaimed(ClaimedId::BlockSlug(
                slug,
            )));
        }

        let segments = path_to_name_chain(rel_path);
        let segment_refs: Vec<&str> = segments.iter().map(|s| s.as_str()).collect();
        // Filename-derived page title: the last path segment with the extension
        // stripped — the SAME default `parse_org_file` applies when a file has
        // no `#+TITLE:`. A `Page` must never carry empty content.
        let filename_title = segments
            .last()
            .cloned()
            .unwrap_or_else(|| "unknown".to_string());
        // A title-less (empty-content) `Page` doc-root left by a broken
        // convert/delete is NOT repaired here — the byte-identity fast-path
        // above skips an unchanged degraded file before this point, so healing
        // in ingest would be unreachable exactly for the case that needs it.
        // Repair is the store-health seam's job (`heal_title_less_doc_roots`
        // boot sweep + the file-watch heal in `on_file_changed`), which runs
        // before/around this ingest, so the doc resolved here is already healed
        // in the store. `doc_was_created` (R3b): whether THIS ingest minted the
        // doc-page (vs resolved an existing one). Computed from the resolution
        // itself — BEFORE `create_forcing_id`/`resolve_dir_page_chain`
        // materialise the row — so a re-ingest/edit of an existing doc never
        // counts as a create.
        let (document, doc_was_created) = match id_in_file.clone() {
            Some(id) => {
                match self.doc_manager.get_by_id(&id).await? {
                    // The duplicate-id refusal already ran ahead of the fast
                    // path, so reaching here means this file owns the id.
                    Some(doc) => (doc, false),
                    // Holon made the page a block (its old file not yet
                    // removed): Holon's change stands, the file is kept.
                    None if self
                        .block_reader
                        .get_block_authoritative(&id)
                        .await?
                        .is_some_and(|b| !b.is_page()) =>
                    {
                        // The file stays until Holon removes it, so each boot
                        // ingests it again: a copy an earlier run made is
                        // reused.
                        let dir = path.parent().expect("a vault file has a folder");
                        let earlier: Vec<PathBuf> = self
                            .fs
                            .list_dir(dir)
                            .with_context(|| {
                                format!("list the conflict copies in {}", dir.display())
                            })?
                            .into_iter()
                            .filter(|c| holon_core::conflict_copy::is_copy_of(c, path))
                            .collect();
                        let known = self
                            .conflict_copies
                            .entry(CanonicalPath::new(path))
                            .or_default();
                        for copy in earlier {
                            if !known.contains(&copy) {
                                known.push(copy);
                            }
                        }
                        let copy = self
                            .save_conflict_copy(path, &disk_content, &mut None)
                            .await?;
                        tracing::warn!(
                            block_id = %id,
                            file = %path.display(),
                            conflict_copy = %copy.display(),
                            "[FileSyncController] the file's #+ID names a block Holon holds as no \
                             page; Holon's change stands and the file is not ingested"
                        );
                        if let Some(disclosure) = &self.writeback_disclosure {
                            disclosure.file_edit_overruled(
                                &id,
                                path,
                                &disk_content,
                                HolonChange::Moved,
                                &copy,
                            );
                        }
                        return Ok(IngestOutcome::Ingested);
                    }
                    None => {
                        let parent_id = if segments.len() > 1 {
                            let parent_segments: Vec<&str> =
                                segment_refs[..segments.len() - 1].to_vec();
                            self.resolve_dir_page_chain(&parent_segments).await?.id
                        } else {
                            EntityUri::no_parent()
                        };
                        let mut new_doc = Block::new_text(id, parent_id, filename_title.clone());
                        new_doc.set_page(true);
                        // FORCE the `#+ID` as the page identity. A sibling file
                        // scanned earlier under a same-named subdirectory (e.g.
                        // `Frontends/GPUI.org` next to `Frontends.org`) mints a
                        // random-id name-chain placeholder page for the shared
                        // `Frontends` segment; a plain `create` would de-dup by
                        // `(parent, title)` and hand that placeholder's id
                        // back, so writeback would re-mint this file's `#+ID`
                        // (data loss). `create_forcing_id` keeps the
                        // authoritative id.
                        (self.doc_manager.create_forcing_id(new_doc).await?, true)
                    }
                }
            }
            // No `#+ID`: name-chain-derived identity. A genuine NEW doc-page
            // iff the store has no page for this name chain BEFORE
            // `resolve_dir_page_chain` create-if-absents it.
            None => {
                let existing = self.doc_manager.find_by_name_chain(&segment_refs).await?;
                // A name chain drops the extension, so `Pasta.org` and
                // `Pasta.cook` in one folder name the same document. The
                // second file would take the first one's home.
                if let Some(doc) = &existing {
                    if embeds_id && self.in_initial_scan() && !self.scan_read_out {
                        self.page_claims
                            .insert(canonical.clone(), PageClaim::ByName);
                        self.name_waits.insert(canonical, basis);
                        return Ok(IngestOutcome::WaitsForScan);
                    }
                    let (rival, claimed) = if embeds_id {
                        (
                            self.rival_for_named_page(&doc.id, &canonical).await,
                            ClaimedId::NamedPage(doc.id.clone()),
                        )
                    } else {
                        let home = self.live_claimant_of(&doc.id, &canonical).await;
                        (
                            home.map(|home| home.map(PageRival::Home)),
                            ClaimedId::Document(doc.id.clone()),
                        )
                    };
                    match rival {
                        Ok(Some(rival)) => {
                            self.disclose_shared_name_chain(doc, &rival, path, &canonical);
                            if embeds_id {
                                self.page_claims
                                    .insert(canonical.clone(), PageClaim::ByName);
                                self.refused_pages.insert(canonical, doc.id.clone());
                            }
                            return Ok(IngestOutcome::RefusedWhileClaimed(claimed));
                        }
                        // A page this session recorded a home for is judged
                        // by that home, gone or not.
                        // Undeclared blocks alone do not prove another home: a
                        // file whose headlines carry no `:ID:` re-parses to
                        // fresh ids. Only a same-stem file can be that home.
                        Ok(None) if self.page_home_unrecorded(&doc.id) => {
                            let same_stem = match self.same_stem_files(path).await {
                                Ok(same_stem) => same_stem,
                                Err(e) => {
                                    self.disclose_unsettled_identity(&doc.id, path, &canonical, &e);
                                    return Ok(IngestOutcome::UnsettledIdentity);
                                }
                            };
                            if !same_stem.is_empty() {
                                let undeclared = self
                                    .undeclared_members_of(&doc.id, &new_parse.blocks)
                                    .await?;
                                if !undeclared.is_empty() {
                                    self.disclose_unrecorded_page_home(
                                        &doc.id,
                                        &undeclared,
                                        &same_stem,
                                        path,
                                        &canonical,
                                    );
                                    return Ok(IngestOutcome::RefusedWhileClaimed(
                                        ClaimedId::UnrecordedHome(doc.id.clone()),
                                    ));
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            self.disclose_unsettled_identity(&doc.id, path, &canonical, &e);
                            return Ok(IngestOutcome::UnsettledIdentity);
                        }
                    }
                    let stem = segment_refs.last().expect("a file names a segment");
                    if doc.title() != *stem {
                        let differ =
                            match holon_api::SpellingDifference::between(&doc.title(), stem) {
                                Some(spelling) => format!("only in {spelling}"),
                                None => "in more than spelling".to_string(),
                            };
                        tracing::warn!(
                            page = %doc.id,
                            page_title = %doc.title(),
                            path = %path.display(),
                            "[FileSyncController] {} becomes the home of page {:?}, whose title \
                             differs from the file name {stem:?} {differ}. A file with another \
                             such spelling is refused as a second home of this page.",
                            path.display(),
                            doc.title()
                        );
                    }
                }
                (
                    self.resolve_dir_page_chain(&segment_refs).await?,
                    existing.is_none(),
                )
            }
        };
        let document_uri = document.id.clone();

        // R3b (doc-ingest history): record ONE `block_history` op_group for a
        // genuinely-new doc/day PAGE created by RUNTIME org-ingest (a user
        // CreateDocument / external new file), so the C2 provenance floor
        // (`inv-history-records-all-creates`) covers ingest creates, not only
        // engine-routed ones. The boot's scan and its backlog are excluded so a
        // vault load never floods history. Ingest-origin: recorded, never on
        // the undo stack (undo-reach of ingest ops is a separate item).
        let doc_page_is_new_runtime = doc_was_created
            && !self.in_initial_scan()
            && !self.in_backlog_ingest
            && self.history.is_some();

        // The document is a block too. Send it to the consolidator as a create
        // intent so it becomes a real node carrying its content + `Page` tag —
        // not a content-less placeholder auto-created when a child's
        // `create_in_tree` can't resolve its parent. Without this, the
        // downstream projection would write that empty placeholder over the
        // document's real row (orphaning every doc). Idempotent on re-scan
        // (the node already exists → position-only). No-op in degraded mode
        // (`create_in_tree` returns false; the doc manager owns the row).
        self.ordering
            .create_in_tree(
                &document.parent_id,
                None,
                &document_uri,
                holon_api::BlockContent::text(document.content.clone()),
                &document.properties,
                &holon_api::BlockEdges::of(&document),
            )
            .await
            .map_err(|e| anyhow::anyhow!("create_in_tree(document {document_uri}): {e:#}"))?;

        if doc_page_is_new_runtime {
            let history = self
                .history
                .as_ref()
                .expect("doc_page_is_new_runtime implies a wired history store");
            history
                .record(holon_api::HistoryEvent::create_event(
                    "block",
                    document_uri.as_str(),
                    &holon_api::OpOrigin::Ingest,
                    self.clock.now_millis(),
                ))
                .await
                .with_context(|| format!("record ingest doc-create history for {document_uri}"))?;
        }

        // Register UUID → file path (in the alias registry too, if Loro is
        // available) This file reached identity resolution without colliding,
        // so any earlier duplicate-id refusal for it is resolved — re-arm the
        // loud disclosure in case the same path collides again later.
        self.duplicate_id_disclosed.retain(|(p, _)| p != &canonical);
        // The blocks a read-only file declares, from the parse that just read
        // it — the file is their sole authority, so this is the one place the
        // set is known. Empty for a writable file, which records no membership
        // at all.
        let membership = if self.is_read_only_path(path) {
            // A read-only file cannot be written back, so a minted id would be
            // a fresh identity on every boot rather than something the file
            // could ever carry. Its adapter must derive every id from the file.
            anyhow::ensure!(
                new_parse.blocks_needing_ids.is_empty(),
                "[FileSyncController] the {} adapter parsed {} leaving {} block(s) without an id, \
                 but the file is read-only and can never be written back with the minted ones — \
                 they would churn on every boot. The adapter must derive ids from the file.",
                ingest_adapter.format_name(),
                path.display(),
                new_parse.blocks_needing_ids.len(),
            );
            HomeMembership::Declared(ReadOnlyMembers::from_parse(&document_uri, &new_parse))
        } else {
            HomeMembership::Untouched
        };
        // The same set the row is stamped with further down, so a boot that
        // skips this parse loads exactly what this parse declared.
        let read_only_members: Vec<EntityUri> = match &membership {
            HomeMembership::Declared(m) => m.as_slice().to_vec(),
            HomeMembership::Untouched => Vec::new(),
        };
        // The `file` row is of this path, and another page's file may have
        // taken the path since: then its base and hash say nothing here.
        let recorded = self.last_projection_doc.get(&canonical).cloned();
        let row_of_other_page = recorded.as_ref().is_some_and(|doc| *doc != document_uri);
        // Such a row says that the store was at the bytes of this file, so
        // Holon has no text that the file never had.
        let store_was_at_file = recorded.as_ref() == Some(&document_uri)
            && self.last_projection_hash.contains_key(&canonical);
        // A page that this read made has no text of Holon.
        let page_differs = !doc_was_created
            && ingest_adapter.write_tier() != WriteTier::ReadOnly
            && ingest_adapter.sync_document_metadata(&new_parse.document, &mut document.clone());
        self.note_doc_home(&document_uri, path, membership)?;
        // Until the stored texts are safe this is not the page's recorded
        // file: the next try would overrule them without a copy.
        match recorded {
            Some(doc) => self.last_projection_doc.insert(canonical.clone(), doc),
            None => self.last_projection_doc.remove(&canonical),
        };
        self.note_block_homes(&new_parse.blocks, &canonical);
        if let Some(ref registrar) = self.alias_registrar {
            registrar.register_alias(&document_uri, path).await;
        }
        // EROFS row 346: this is the SOLE resume trigger. A successful
        // `ingest_file` of this file (runtime re-ingest via `on_file_changed`,
        // or a boot re-scan) reaches HERE only after the doc's identity was
        // resolved and its alias re-registered — proof the path is
        // writable-backed again — so lift any prior read-only write-back skip
        // and edits resume. Pure relay/synthetic docs that are never ingested
        // never reach this point, and intentionally stay skipped (there is no
        // writable file to resume to).
        if self.writeback_readonly.remove(&CanonicalPath::new(path)) {
            tracing::info!(
                path = %path.display(),
                "[FileSyncController] read-only write-back skip CLEARED \
                 (file re-ingested with a writable backing path)",
            );
        }

        // Old state = this file's diff **base**, read through the `BaseStore`
        // seam (Phase 3). The base is the parsed snapshot of `last_projection`
        // (what we last projected for this file) or, on cold boot, the
        // consolidated store — so seed-default-layout blocks are treated as
        // updates, not re-creates. The base is reused across calls and only
        // re-seeded when stale, which folds the former first-run cache special
        // case into the one base mechanism.
        //
        // Freshness is keyed on the exact `last_projection` string the base was
        // parsed from (`base_source`), so the base can never desync from
        // `last_projection` regardless of which render path last wrote it.
        let base_key = BaseKey::file("org", document_uri.as_str());
        let last = self
            .last_projection
            .get(&canonical)
            .cloned()
            .unwrap_or_default();
        // A boot row with a real hash says the store was at these bytes, so a
        // block the store lacks was lost, not deleted.
        let store_may_be_ahead = !last.is_empty()
            || row_of_other_page
            || !self.last_projection_hash.contains_key(&canonical);
        // Holon's text that may be on the page beside the base: an open write
        // that did not say whether it landed, or that a save came over.
        let maybe_landed = self.undecided_intent(&canonical).map(str::to_string);
        let base_fresh = maybe_landed.is_none()
            && self.base_source.get(&canonical).map(String::as_str) == Some(last.as_str());
        let old_blocks: HashMap<EntityUri, Block> = if base_fresh
            && self.base_store.is_base_seeded(&base_key)
        {
            self.base_store
                .get_base(&base_key)
                .values()
                .map(|s| (s.block.id.clone(), s.block.clone()))
                .collect()
        } else {
            // (Re)seed the base. On first run (no `last_projection`) the
            // consolidated store may already hold blocks (e.g. from
            // seed_default_layout); querying it ensures they are treated as
            // updates. Otherwise parse the last projected content.
            let booted = if last.is_empty() && !row_of_other_page {
                self.booted_base_for(&canonical, rel_path).await
            } else {
                String::new()
            };
            let base_text = if last.is_empty() {
                booted.as_str()
            } else {
                last.as_str()
            };
            let seed: HashMap<EntityUri, Block> = if base_text.is_empty() {
                if last.is_empty() {
                    // ALLOW(fallback): disclosed. The store is the base only
                    // for a file Holon never wrote (a vault seeded by
                    // `seed_default_layout`, a file first met now). For a file
                    // Holon DID write, the store base reverts whatever that
                    // file is behind by.
                    tracing::info!(
                        path = %path.display(),
                        "[FileSyncController] no merge base for this file, so the cold-boot \
                         diff base comes from the store",
                    );
                }
                let stored = self
                    .block_reader
                    .get_blocks(&document_uri)
                    .await
                    .with_context(|| {
                        format!(
                            "seed the diff base from the store (doc {document_uri}, file {})",
                            path.display()
                        )
                    })?;
                // Else no one can tell whether the user wrote a text in Holon
                // or took it out of the file. A read-only file has no renderer
                // to keep it with.
                if !store_was_at_file && !self.is_read_only_path(path) {
                    let page_of_file = page_differs.then_some(&new_parse.document);
                    let (in_store, in_file) = self.texts_of_both(
                        path,
                        &document,
                        page_of_file,
                        &stored,
                        &new_parse.blocks,
                    )?;
                    Box::pin(self.keep_unheld_texts(path, &document, &in_store, &in_file)).await?;
                }
                stored.into_iter().map(|b| (b.id.clone(), b)).collect()
            } else {
                match ingest_adapter.parse(path, base_text, &EntityUri::no_parent(), &self.root_dir)
                {
                    Ok(result) => result
                        .blocks
                        .into_iter()
                        .map(|b| (b.id.clone(), b))
                        .collect(),
                    Err(_) => HashMap::new(),
                }
            };
            let seed = match &maybe_landed {
                Some(intent) => {
                    let intent = ingest_adapter
                        .parse(path, intent, &EntityUri::no_parent(), &self.root_dir)
                        .with_context(|| {
                            format!(
                                "parse Holon's text that may be on {} beside its base",
                                path.display()
                            )
                        })?
                        .blocks;
                    let (seed, edited) =
                        base_per_block(seed, intent, &new_parse.blocks, ingest_adapter.as_ref());
                    // In a running session a later conflict check discloses an
                    // edited block; only a crash leaves no one else to tell.
                    if !edited.is_empty() && !booted.is_empty() {
                        tracing::warn!(path = %path.display(), blocks = ?edited, "[FileSyncController] blocks Holon's open write changed were edited since");
                        if let Some(disclosure) = &self.writeback_disclosure {
                            disclosure.crash_write_ambiguous(path, &edited);
                        }
                    }
                    seed
                }
                None => seed,
            };
            // Org has no fractional index — order is document position — so
            // the base's `sort_key` slot is inert here (default key). The
            // org reconciler diffs Block content; ordering is applied
            // separately via `place_all` from document order (ADR 0005).
            let snapshot: HashMap<String, SnapshotBlock> = seed
                .iter()
                .map(|(k, v)| {
                    (
                        k.to_string(),
                        SnapshotBlock {
                            block: v.clone(),
                            sort_key: default_sort_key(),
                        },
                    )
                })
                .collect();
            self.base_store.put_base(&base_key, snapshot);
            self.base_source.insert(canonical.clone(), last);
            seed
        };
        self.last_projection_doc
            .insert(canonical.clone(), document_uri.clone());
        // A copy this file holds never became this document's block, so the
        // diff meets it as new once the copy resolves.
        let old_blocks = without_subtrees(old_blocks, &self.copies_held_by(&canonical));

        // The ingest contract for document metadata: the title and property
        // bag of the file's page, merged with what Holon changed since the
        // base, reach the persisted document block on every ingest.
        // `sync_document_metadata`'s default IS that contract
        // (`holon_core::apply_document_metadata`); org overrides it to route
        // the same two things through its header and file-level drawer.
        let mut doc = document;
        let stored_title = doc.properties.get(holon_core::DOCUMENT_TITLE_KEY).cloned();
        let mut title_refused = false;
        // Boxed: the stack frame of this function is at its limit.
        let merged_page = if page_differs && !row_of_other_page {
            Box::pin(self.merge_page(
                path,
                rel_path,
                &new_parse.document,
                &doc,
                maybe_landed.as_deref(),
            ))
            .await?
            .map(Box::new)
        } else {
            None
        };
        let page_to_store = merged_page
            .as_ref()
            .map_or(&new_parse.document, |page| &page.row);
        if ingest_adapter.sync_document_metadata(page_to_store, &mut doc) {
            // A block share's container title is this device's own: an
            // edit of it is refused, and the render writes it back below.
            if mount == MountBase::Ingest(crate::sync_ports::MountKind::BlockShare)
                && doc.properties.get(holon_core::DOCUMENT_TITLE_KEY) != stored_title.as_ref()
            {
                match stored_title {
                    Some(title) => doc
                        .properties
                        .insert(holon_core::DOCUMENT_TITLE_KEY.to_string(), title),
                    None => doc.properties.remove(holon_core::DOCUMENT_TITLE_KEY),
                };
                tracing::warn!(path = %path.display(), container = %document_uri, "[FileSyncController] the edit of a block share's container title is not read in");
                if let Some(disclosure) = &self.writeback_disclosure {
                    disclosure.container_title_refused(path, &document_uri);
                }
                title_refused = true;
            }
            self.doc_manager.update_metadata(&doc).await?;
        }

        // Declared-type rows this format derives from the file, beside its
        // blocks (a `.cook` recipe's `recipe` + `ingredient_use` rows). The
        // sink REPLACES each set, so a re-save lands the same rows and an
        // ingredient the cook deleted does not survive as an orphan.
        if !new_parse.typed_rows.is_empty() {
            let sink = self.typed_row_sink.as_ref().ok_or_else(|| {
                anyhow::anyhow!(
                    "{} parses to {} declared-type row set(s), but this wiring registered no \
                     TypedRowSink — the rows would vanish and every query over them would answer \
                     as if the file were empty",
                    path.display(),
                    new_parse.typed_rows.len(),
                )
            })?;
            sink.replace_typed_rows(&new_parse.typed_rows)
                .await
                .with_context(|| format!("write the declared-type rows of {}", path.display()))?;
        }

        // The blocks that left this file are released (D229.b): a file holding
        // a copy adopts its copy first, so the delete pass below finds it moved
        // away or kept there. A conflict the user already saw ends with this
        // deletion: the copy wins.
        let parsed_ids: HashSet<&EntityUri> = new_parse.blocks.iter().map(|b| &b.id).collect();
        let released: HashMap<EntityUri, Release> = old_blocks
            .keys()
            .filter(|id| **id != document_uri && !parsed_ids.contains(id))
            .map(|id| {
                let on_conflict = match self.copies.get(id) {
                    Some(copies) if copies.conflict => OnConflict::TakeDisk,
                    _ => OnConflict::Refuse,
                };
                (
                    id.clone(),
                    Release {
                        by: document_uri.clone(),
                        on_conflict,
                    },
                )
            })
            .collect();
        drop(parsed_ids);
        // At boot a file the scan has not read yet may hold a released block
        // (it moved while Holon was closed): it is read now, so it records
        // its copy and adopts the block below, whichever file the scan
        // happens to read first.
        if self.in_initial_scan() && !released.is_empty() {
            for holder in self.unread_files_holding(&released, &canonical).await? {
                info!(
                    "[FileSyncController] {} released blocks that {} holds: reading it before \
                     the rest of the initial scan",
                    path.display(),
                    holder.as_path_buf().display(),
                );
                let outcome = self
                    .ingest_file(holder.as_path_buf())
                    .await
                    .with_context(|| {
                        format!(
                            "read {} early: it holds blocks {} released",
                            holder.as_path_buf().display(),
                            path.display(),
                        )
                    })?;
                self.settle_ingest(&holder, &outcome).await?;
                if !matches!(outcome, IngestOutcome::Ingested) {
                    tracing::warn!(
                        holder = %holder.as_path_buf().display(),
                        released_by = %path.display(),
                        ?outcome,
                        "[FileSyncController] the file holding released blocks was not ingested; \
                         it does not adopt them"
                    );
                }
            }
        }
        let adopters = self.adopters_of(&released, &canonical);
        self.ingest_adopters(adopters, released, path).await?;

        let mut new_blocks_vec = new_parse.blocks;

        // ── ID-less headline reconciliation (external re-edit duplicate guard)
        // ── An org headline with no `:ID:` is minted a FRESH `Uuid::new_v4()`
        // on EVERY parse (`parser::extract_or_generate_id`). So the classic
        // external-editor workflow — write an ID-less headline, let the app
        // ingest + write it back (minting id A), then write a STALE pre-mint
        // copy of the same text — re-parses that headline to a DIFFERENT id B,
        // and the by-id diff below sees `B ∉ old_blocks` → CREATE. In the
        // steady state the delete pass then removes the orphaned twin A (a
        // churned identity, but no duplicate); under a CONCURRENT external
        // re-write the writeback of the minted `:ID:`s is skipped by the TOCTOU
        // guard, so `last_projection` (hence the diff base `old_blocks`)
        // desyncs from the store and the twin survives — the block DUPLICATES
        // under two ids (observed at ~60-block scale on the live vault; see
        // BugFunnel 2026-07-22 / PR #76).
        //
        // Remedy: before the id-keyed diff runs, remap an ID-less incoming
        // block (`blocks_needing_ids`) onto its already-minted twin when that
        // twin sits under the SAME parent at the SAME sibling position with
        // EXACTLY equal content, so the stale re-write reconciles as an
        // idempotent update instead of a re-mint (which churns identity or, on
        // base desync, duplicates). We match against the STORE's CURRENT
        // children (ground truth), NOT the diff base `old_blocks`: the base is
        // parsed from `last_projection` and desyncs precisely in the
        // duplicating case, holding throwaway ids that match neither the real
        // twin nor the new mint — so matching the base cannot find the twin and
        // the duplicate still lands. Deterministic + conservative: positional
        // 1:1, so two genuinely-distinct ID-less siblings with identical
        // content stay two blocks; a content match at a DIFFERENT position is
        // disclosed (WARN) and left to mint rather than guessed into a merge.
        // Inc 3: set when the id-less reconcile binds id-less blocks onto
        // EXISTING store ids (remaps). Such a bind is a pure UPDATE (no
        // create/delete), so `has_structural_changes` stays false and the
        // UPDATE-only fast path below would return WITHOUT re-rendering --
        // leaving the minted `:ID:` drawers off disk forever (the Inc 0
        // guard-(c) echo loop). Forcing the round-trip here stamps them,
        // mirroring `needs_id_writeback` for the doc `#+ID`.
        let mut needs_block_id_writeback = false;
        if !new_parse.blocks_needing_ids.is_empty() {
            let existing_children = self
                .block_reader
                .get_blocks(&document_uri)
                .await
                .with_context(|| {
                    format!("read store children for ID-less reconcile (doc {document_uri})")
                })?;

            let minted: HashSet<&str> = new_parse
                .blocks_needing_ids
                .iter()
                .map(String::as_str)
                .collect();

            // Before ANY mint decision below: the anchor these candidates were
            // read from must be the subtree the mints will land in.
            self.assert_mint_parents_inside_doc_anchor(
                &document_uri,
                &new_parse.document.id,
                &new_blocks_vec,
                &minted,
            )
            .await?;

            // `seq` is the block's DOCUMENT-ORDER position within its parent —
            // the tier tiered_match's T1 (content-at-same-position) keys on.
            // `get_blocks` already returns children in canonical document order
            // (`block_raw ORDER BY sort_key, id`), so the position is a
            // per-parent running index over that ordered list. It is NOT the
            // `"sequence"` PROPERTY: the org parser stamps that on every
            // parsed block from a DOCUMENT-GLOBAL DFS counter, while blocks
            // created in-app afterwards (splits, creates) carry none and
            // `OrgBlockExt::sequence()` collapses them to 0. Sorting by it
            // therefore interleaves minted blocks ahead of their parsed
            // siblings, making T1 match id-less incoming blocks against the
            // WRONG existing twin — churning a stale re-edit's identity
            // (MintAmbiguous) or remapping onto a mis-positioned sibling
            // (sibling-order swap in the org projection). Mirrors the oracle's
            // per-parent document-order
            // `seq` in `stale_external_rewrite::apply_to_ref`.
            let mut existing_seq_per_parent: HashMap<EntityUri, i64> = HashMap::new();
            let existing: Vec<ExistingChild> = existing_children
                .iter()
                .map(|b| {
                    let counter = existing_seq_per_parent
                        .entry(b.parent_id.clone())
                        .or_insert(0);
                    let seq = *counter;
                    *counter += 1;
                    ExistingChild {
                        id: b.id.clone(),
                        parent: b.parent_id.clone(),
                        seq,
                        content: compared(b).text,
                    }
                })
                .collect();

            // Top-level headlines parse with `parent_id ==
            // new_parse.document.id`; the store keys the same children under
            // `document_uri` — normalise so they group together for positional
            // matching.
            let incoming: Vec<IncomingIdentity> = new_blocks_vec
                .iter()
                .map(|b| IncomingIdentity {
                    id: b.id.clone(),
                    parent: if b.parent_id == new_parse.document.id {
                        document_uri.clone()
                    } else {
                        b.parent_id.clone()
                    },
                    content: compared(b).text,
                    minted: minted.contains(b.id.id()),
                })
                .collect();

            let situation = detect_match_situation(&existing, &incoming);
            let verdicts = self
                .block_matcher
                .match_blocks(MatchContext {
                    document_uri: &document_uri,
                    existing: &existing,
                    incoming: &incoming,
                    situation,
                })
                .await
                .with_context(|| {
                    format!("block-match strategy for ID-less reconcile (doc {document_uri})")
                })?;
            let remaps: HashMap<EntityUri, EntityUri> = verdicts
                .iter()
                .filter_map(|v| match v {
                    MatchVerdict::Remap { minted, onto, .. } => {
                        Some((minted.clone(), onto.clone()))
                    }
                    _ => None,
                })
                .collect();
            // Provenance: the basis each remap was decided on (WARN/debug
            // trail).
            let basis_by_minted: HashMap<EntityUri, MatchBasis> = verdicts
                .iter()
                .filter_map(|v| match v {
                    MatchVerdict::Remap { minted, basis, .. } => Some((minted.clone(), *basis)),
                    _ => None,
                })
                .collect();
            needs_block_id_writeback = !remaps.is_empty();

            if !remaps.is_empty() {
                // Apply id + parent remaps IN PLACE. A child of a remapped
                // ID-less headline has `parent_id == <old minted parent>` (a
                // remap key), so rewriting parent links here reparents it onto
                // the existing twin.
                for block in new_blocks_vec.iter_mut() {
                    if let Some(existing_id) = remaps.get(&block.parent_id) {
                        block.parent_id = existing_id.clone();
                    }
                    if let Some(existing_id) = remaps.get(&block.id) {
                        debug!(
                            "[FileSyncController] reconciled ID-less headline onto its \
                             already-minted store twin (basis {:?}) (file {}, headline {:?}): {} \
                             -> {}",
                            basis_by_minted.get(&block.id),
                            path.display(),
                            block.content,
                            block.id,
                            existing_id,
                        );
                        block.id = existing_id.clone();
                        // Keep the flat `ID` property consistent with the
                        // remapped id (build_block_params falls back to
                        // `block.id.id()`, but a future reader of the parse
                        // block must not see the stale mint).
                        block.set_property("ID", Value::String(existing_id.id().to_string()));
                    }
                }
            }
            for verdict in &verdicts {
                let MatchVerdict::MintAmbiguous {
                    minted: minted_id,
                    candidates,
                } = verdict
                else {
                    continue;
                };
                let headline = new_blocks_vec
                    .iter()
                    .find(|b| &b.id == minted_id)
                    .map(|b| b.content.as_str())
                    .unwrap_or("");
                // Content matched existing store blocks but not uniquely in the
                // document (multiple twins, or the incoming side is duplicated)
                // — not deterministically resolvable. Mint rather than guess a
                // merge, disclosed with the candidate ids for auditing.
                warn!(
                    "[FileSyncController] ID-less headline content matches existing store \
                     block(s) but not uniquely in the document — minting a fresh id rather than \
                     guessing a merge (external-edit dup guard). file={}, headline={:?}, \
                     minted_id={}, candidates={:?}",
                    path.display(),
                    headline,
                    minted_id,
                    candidates,
                );
            }
        }

        // Intra-file liveness. Everything below is per-block work on ONE file;
        // for a vault's dominant file that is tens of thousands of blocks, and
        // without this the whole span is silent and a wedge inside it is
        // indistinguishable from slowness (the scan-level watchdog in
        // `finish_initial_scan` only sees the per-FILE loop).
        let progress = ingest_progress::IngestProgress::start(
            path,
            new_blocks_vec.len(),
            ingest_progress::INTRA_FILE_STALL,
        );

        // Check for duplicate block IDs owned by other documents
        let new_block_ids: Vec<EntityUri> = new_blocks_vec
            .iter()
            .filter(|b| !old_blocks.contains_key(&b.id))
            .map(|b| b.id.clone())
            .collect();
        let conflicts = crate::sync_ports::find_foreign_blocks(
            self.block_reader.as_ref(),
            &new_block_ids,
            &document_uri,
        )
        .await?;
        let mut adopted_from_store: HashMap<EntityUri, Block> = conflicts
            .iter()
            .map(|(block, _)| (block.id.clone(), block.clone()))
            .collect();
        if !conflicts.is_empty() {
            info!(
                "[FileSyncController] Re-parenting {} blocks from other documents to {} (blocks \
                 exist under different doc URIs, e.g. from seed_default_layout). File: {}",
                conflicts.len(),
                document_uri,
                path.display(),
            );
        }

        // Foreign PAGE doc-root protection (dogfood 2026-07-12). A block that
        // is CURRENTLY a `Page` owned by a DIFFERENT page-file is
        // authoritatively that page. A folder-companion / aggregating file
        // (e.g. `Journals.org`) that inlines the page-file's doc-root as a
        // plain heading must NOT create, update, re-parent, or delete it —
        // above all it must not strip its `Page` tag. The page-file stays the
        // SOLE authority for the page's identity, content, tags, and placement;
        // letting the companion write would be a silent last-writer-wins
        // between two on-disk representations of the SAME logical page
        // (SqlOnly: the `Page` tag is stripped; Loro: the re-`create_in_tree`
        // of an already-rooted id never lands under the companion's parent and
        // the whole ingest times out + quarantines).
        //
        // Contract (externally visible): the `Page` tag stays truthful — a
        // foreign file inlining a doc-root as a heading cannot demote it. The
        // discriminator is `doc_manager.get_by_id`, which reads the Page
        // matview (`tag='Page'`) — the tag IS the page-authority signal, no
        // second ownership/path predicate leaks to any consumer.
        //
        // Why not `find_foreign_blocks`: its `blocks_by_document` attribution
        // CANNOT see a doc-root (page blocks are excluded from every document's
        // descendant list, and a page is never a member of its own document),
        // so the create-path conflict re-parent above never fires for exactly
        // this topology. The Page matview answers "is this id a page RIGHT NOW"
        // authoritatively regardless of that attribution gap.
        let mut foreign_page_ids: std::collections::HashSet<EntityUri> =
            std::collections::HashSet::new();
        let mut page_parents: HashMap<EntityUri, EntityUri> = HashMap::new();
        for block in &new_blocks_vec {
            if block.id == document_uri || block.id == new_parse.document.id {
                continue;
            }
            if let Some(page) = self.doc_manager.get_by_id(&block.id).await? {
                foreign_page_ids.insert(block.id.clone());
                page_parents.insert(block.id.clone(), page.parent_id);
            }
        }
        if !foreign_page_ids.is_empty() {
            info!(
                "[FileSyncController] Skipping {} foreign PAGE doc-root(s) inlined as headings in \
                 {} — the owning page-file stays authoritative for their Page identity (no demote \
                 / re-parent): {:?}",
                foreign_page_ids.len(),
                path.display(),
                foreign_page_ids,
            );
        }

        // File-authority extends to the WHOLE inlined subtree, not just the
        // page root (real-vault cold-boot escape, 2026-07-12: a
        // folder-companion `Journals.org` inlining 3 page-files' roots + their
        // 14 descendants re-parented those descendants into itself, and the
        // ingest gate then expected blocks that `get_blocks`'s Page-boundary
        // walk can NEVER return — permanent count-check failure, file
        // quarantined, retry flood). Every parsed block whose parsed parent
        // chain passes through a foreign page root belongs to that page's own
        // document: never create, update, re-parent, or place it from this
        // file. `new_blocks_vec` is DFS document order (parents before
        // children), so one forward pass reaches the transitive closure.
        let mut foreign_subtree_ids = foreign_page_ids.clone();
        for block in &new_blocks_vec {
            if foreign_subtree_ids.contains(&block.parent_id) {
                foreign_subtree_ids.insert(block.id.clone());
            }
        }
        if foreign_subtree_ids.len() > foreign_page_ids.len() {
            info!(
                "[FileSyncController] Skipping {} descendant block(s) of foreign page root(s) \
                 inlined in {} — the owning page-file(s) stay authoritative for their subtrees.",
                foreign_subtree_ids.len() - foreign_page_ids.len(),
                path.display(),
            );
        }

        // Cross-doc membership (D229.b). A parsed block whose AUTHORITATIVE
        // owner (`block_raw` routing, never a matview) is a different document
        // is either half of a move or a second copy. Only the owner's own
        // ingest can release it (`self.released`): then this file adopts it,
        // merged with the store. Otherwise the owner stays authoritative, both
        // copies stay on disk, and the pair is disclosed until an ingest of
        // this file resolves it. Foreign PAGE inlines (`foreign_subtree_ids`)
        // are excluded: their owning page-file is authoritative.
        let inlines_foreign_pages = !foreign_subtree_ids.is_empty();
        let mut conflict_copy: Option<PathBuf> = None;
        let mut copies_here: HashSet<EntityUri> = HashSet::new();
        let mut copy_subtrees: HashSet<EntityUri> = HashSet::new();
        let mut adopted_subtrees: HashSet<EntityUri> = HashSet::new();
        // Adopted blocks: the stored version, and the merged block to write.
        let mut moved_in: HashMap<EntityUri, (Block, Block)> = HashMap::new();
        let mut brought_back: HashSet<EntityUri> = HashSet::new();
        // Each adopted subtree's place in the parse, and the merged subtree the
        // ingest takes in its stead.
        let mut adopted_trees: Vec<(usize, usize, Vec<Block>)> = Vec::new();
        let mut dropped_by_copies: Vec<EntityUri> = Vec::new();
        let mut deleted_in_holon: HashSet<String> = HashSet::new();
        // The loop below writes nothing to the store, so one batch read of the
        // file's rows answers every owner walk in it; the document root ends
        // each walk.
        let mut owner_rows = crate::sync_ports::BlockRowMemo::new();
        let file_ids: Vec<EntityUri> = new_blocks_vec
            .iter()
            .map(|b| b.id.clone())
            .chain([document_uri.clone()])
            .collect();
        owner_rows
            .prefetch_batch(self.block_reader.as_ref(), &file_ids)
            .await?;
        for (index, block) in new_blocks_vec.iter().enumerate() {
            if block.id == document_uri
                || block.id == new_parse.document.id
                || foreign_subtree_ids.contains(&block.id)
            {
                continue;
            }
            // A heading's subtree goes with it, and is disclosed once, by the
            // heading.
            if copy_subtrees.contains(&block.parent_id) {
                copy_subtrees.insert(block.id.clone());
                continue;
            }
            if adopted_subtrees.contains(&block.parent_id) {
                adopted_subtrees.insert(block.id.clone());
                continue;
            }
            let held_here = self
                .copies
                .get(&block.id)
                .filter(|copies| copies.copy_files.contains(&canonical));
            let Some(owner_doc) = self
                .resolve_authoritative_doc_in(&block.id, &mut owner_rows)
                .await?
            else {
                if held_here.is_some_and(|copies| copies.owner_deleted) {
                    brought_back.insert(block.id.clone());
                }
                continue;
            };
            let release = if owner_doc == document_uri || owner_doc == new_parse.document.id {
                // Holon moved a block this file holds a copy of into this
                // file's own page: the copy is this file's to adopt.
                match held_here {
                    Some(_) => Some(OnConflict::TakeStore),
                    None => continue,
                }
            } else {
                self.released
                    .get(&block.id)
                    .filter(|release| release.by == owner_doc)
                    .map(|release| release.on_conflict)
            };
            let subtree = parsed_subtree(&new_blocks_vec, index);
            let mut refused = false;
            if let Some(on_conflict) = release {
                match self
                    .plan_adoption(&subtree, &owner_doc, path, &document_uri, on_conflict)
                    .await?
                {
                    Ok(plan) => {
                        info!(
                            "[FileSyncController] {} adopts block {} released by {owner_doc}",
                            path.display(),
                            block.id,
                        );
                        if let Some(overruled) = &plan.overruled {
                            self.disclose_overruled_adoption(
                                &block.id,
                                path,
                                on_conflict,
                                overruled,
                                &disk_content,
                                &mut conflict_copy,
                            )
                            .await?;
                        }
                        // No entry is a normal state here: a block that was cut
                        // before it was pasted never stood in two files.
                        let held = self
                            .copies
                            .get(&block.id)
                            .and_then(|copies| copies.ever_held.get(&canonical));
                        let in_file: HashSet<&EntityUri> = file_ids.iter().collect();
                        for back in plan.tree.iter().filter(|b| {
                            held.is_some_and(|held| held.contains(&b.id))
                                && !in_file.contains(&b.id)
                        }) {
                            tracing::warn!(
                                block_id = %back.id,
                                file = %path.display(),
                                "[FileSyncController] the user took a block out of a copy that \
                                 the file now adopts with it; it goes back into the file"
                            );
                            if let Some(disclosure) = &self.writeback_disclosure {
                                disclosure.deleted_block_changed_in_holon(&back.id, path);
                            }
                        }
                        moved_in.extend(plan.merged);
                        dropped_by_copies.extend(plan.dropped);
                        deleted_in_holon.extend(
                            plan.deleted_in_holon
                                .iter()
                                .map(|id| id.as_str().to_string()),
                        );
                        adopted_trees.push((index, subtree.len(), plan.tree));
                        adopted_subtrees.insert(block.id.clone());
                        continue;
                    }
                    Err(conflicts) => {
                        tracing::warn!(
                            block_id = %block.id,
                            owner_doc = %owner_doc,
                            copy_file = %path.display(),
                            ?conflicts,
                            "[FileSyncController] REFUSED to adopt a released block: the copy and \
                             Holon's version were both edited apart; both stay, and the user's \
                             next deletion of one decides"
                        );
                        if let Some(copies) = self.copies.get_mut(&block.id) {
                            copies.conflict = true;
                        }
                        refused = true;
                    }
                }
            } else {
                tracing::warn!(
                    block_id = %block.id,
                    owner_doc = %owner_doc,
                    other_file = %path.display(),
                    "[FileSyncController] block is in more than one file; its owner stays \
                     authoritative and no copy is removed"
                );
            }
            copies_here.insert(block.id.clone());
            copy_subtrees.insert(block.id.clone());
            let owner_file = self.owner_file_of(&owner_doc).await?;
            // The owner's file keeps its claim on the whole copied subtree, or
            // its next ingest is refused as declaring this file's ids.
            if let Some(owner_file) = &owner_file {
                for member in &subtree {
                    self.block_home
                        .insert(member.id.clone(), CanonicalPath::new(owner_file));
                }
            }
            let base = if self.copies.contains_key(&block.id) {
                None
            } else {
                self.copy_base(&block.id, owner_file.as_deref(), path)?
            };
            self.record_copy(&block.id, owner_doc, owner_file, &canonical, &subtree, base);
            if refused {
                self.disclose_copies(&block.id);
            }
        }
        let released_here: Vec<EntityUri> = self
            .copies_held_by(&canonical)
            .into_iter()
            .filter(|id| !copies_here.contains(id))
            .collect();
        for id in &released_here {
            if moved_in.contains_key(id) {
                self.adopt_copy(id, &document_uri, &canonical);
            } else {
                self.drop_copy(id, &canonical);
                if brought_back.contains(id) {
                    self.keep_after_delete(id, &canonical);
                }
            }
        }
        let parsed_here: HashSet<&EntityUri> = new_blocks_vec.iter().map(|b| &b.id).collect();
        let gone_from_here: Vec<EntityUri> = self
            .kept_after_delete
            .iter()
            .filter(|(id, file)| **file == canonical && !parsed_here.contains(id))
            .map(|(id, _)| id.clone())
            .collect();
        drop(parsed_here);
        for id in gone_from_here {
            self.forget_kept_after_delete(&id);
        }
        // The ingest takes each adopted subtree as merged, not as the copy
        // holds it: Holon's deletions, additions and moves inside it stand.
        for (index, len, tree) in adopted_trees.into_iter().rev() {
            new_blocks_vec.splice(index..index + len, tree);
        }
        let new_blocks: HashMap<EntityUri, Block> = new_blocks_vec
            .iter()
            .map(|b| (b.id.clone(), b.clone()))
            .collect();
        foreign_subtree_ids.extend(copy_subtrees);
        adopted_from_store.extend(
            moved_in
                .iter()
                .map(|(id, (stored, _))| (id.clone(), stored.clone())),
        );

        // Classify each block the last ingest saw against the tree. One the
        // tree never held is re-seeded. One Holon deleted or moved since is
        // overruled: Holon's change stands, this ingest skips the block, and
        // the write-back brings the file in line. A deleted block's file
        // subtree goes with it.
        let mut reseed: HashSet<EntityUri> = HashSet::new();
        let mut lost: HashSet<EntityUri> = HashSet::new();
        let mut overruled: HashMap<EntityUri, HolonChange> = HashMap::new();
        let upstream = matches!(self.ordering.consolidator(), Consolidator::Upstream);
        let store_blocks: Vec<Block> = if old_blocks.is_empty() {
            Vec::new()
        } else {
            // The reader serves the sink, which lags the upstream store.
            self.flush_downstream("before an outside edit is compared with the store")
                .await?;
            self.block_reader
                .get_blocks(&document_uri)
                .await
                .with_context(|| format!("read current store blocks (doc {document_uri})"))?
        };
        let store_by_id: HashMap<EntityUri, Block> = store_blocks
            .into_iter()
            .map(|b| (b.id.clone(), b))
            .collect();
        {
            let mut base_children: HashMap<EntityUri, Vec<EntityUri>> = HashMap::new();
            for block in &new_blocks_vec {
                if block.id == new_parse.document.id
                    || foreign_subtree_ids.contains(&block.id)
                    || moved_in.contains_key(&block.id)
                {
                    continue;
                }
                let old_block = old_blocks.get(&block.id);
                // A block that stayed in this document keeps its edits; the
                // merge of the places settles a move. Without upstream history,
                // one the store no longer holds here is one Holon deleted or
                // moved since the base.
                let stayed = old_block.is_some() && store_by_id.contains_key(&block.id);
                let change =
                    if !stayed && overruled.get(&block.parent_id) == Some(&HolonChange::Deleted) {
                        HolonChange::Deleted
                    } else if !upstream {
                        if old_block.is_none() || stayed {
                            continue;
                        }
                        let owner = self.resolve_authoritative_doc(&block.id).await?;
                        if !store_may_be_ahead {
                            if owner.is_none() {
                                tracing::warn!(
                                    block_id = %block.id,
                                    file = %path.display(),
                                    "[FileSyncController] the store lost a block the file still \
                                     holds; it is re-created from the file"
                                );
                                lost.insert(block.id.clone());
                            }
                            continue;
                        }
                        match owner {
                            None => HolonChange::Deleted,
                            Some(doc) if doc != document_uri => HolonChange::Moved,
                            Some(_) => continue,
                        }
                    } else if let Some(old_block) = old_block {
                        match self
                            .ordering
                            .ever_seen(&block.id)
                            .await
                            .map_err(|e| anyhow::anyhow!("ever_seen({}): {e:#}", block.id))?
                        {
                            Seen::Never => {
                                reseed.insert(block.id.clone());
                                continue;
                            }
                            Seen::Deleted(_) => HolonChange::Deleted,
                            Seen::Live if stayed => continue,
                            Seen::Live => {
                                let base_parent = if old_blocks.contains_key(&old_block.parent_id)
                                    && old_block.parent_id != new_parse.document.id
                                    && old_block.parent_id != document_uri
                                {
                                    old_block.parent_id.clone()
                                } else {
                                    document_uri.clone()
                                };
                                #[allow(clippy::map_entry)]
                                // async fetch between check + insert, entry API doesn't fit
                                if !base_children.contains_key(&base_parent) {
                                    ingest_progress::record_children_read();
                                    let kids = self.ordering.children(&base_parent).await.map_err(
                                        |e| anyhow::anyhow!("ordering.children failed: {e}"),
                                    )?;
                                    base_children.insert(base_parent.clone(), kids);
                                }
                                if base_children[&base_parent].contains(&block.id) {
                                    continue;
                                }
                                HolonChange::Moved
                            }
                            Seen::NoHistory => anyhow::bail!(
                                "[on_file_changed] {} of {}: the upstream consolidator keeps no \
                             history, so this ingest cannot tell a block Holon deleted from one \
                             it never held",
                                block.id,
                                path.display()
                            ),
                        }
                    } else {
                        continue;
                    };
                let positional = self.adapter(path)?.positional_property_keys();
                let edited = match old_block {
                    Some(old) => fields_differ(
                        &self.in_file_terms(path, &document_uri, old)?,
                        &self.in_file_terms(path, &document_uri, block)?,
                        positional,
                    ),
                    None => true,
                };
                if edited {
                    let file_text = self.block_file_text(path, &document_uri, block)?;
                    let copy = self
                        .save_conflict_copy(path, &disk_content, &mut conflict_copy)
                        .await?;
                    tracing::warn!(
                        block_id = %block.id,
                        file = %path.display(),
                        %change,
                        %file_text,
                        conflict_copy = %copy.display(),
                        "[FileSyncController] the file edited a block Holon {change} since the \
                         last sync; Holon's change stands and the file's text is not ingested"
                    );
                    if let Some(disclosure) = &self.writeback_disclosure {
                        disclosure.file_edit_overruled(
                            &block.id,
                            path,
                            &file_text,
                            change.clone(),
                            &copy,
                        );
                    }
                } else {
                    tracing::warn!(
                        block_id = %block.id,
                        file = %path.display(),
                        %change,
                        "[FileSyncController] the file still holds a block Holon {change} since \
                         the last sync; Holon's change stands"
                    );
                }
                if change == HolonChange::Deleted {
                    deleted_in_holon.insert(block.id.as_str().to_string());
                }
                overruled.insert(block.id.clone(), change);
            }
        }

        // Blocks the post-ingest gate must NOT expect from `get_blocks(doc)`:
        // its recursive walk stops at `Page`-tagged boundaries, so the skipped
        // foreign subtrees AND any parsed block that itself carries a `Page`
        // tag (plus its parsed descendants) are structurally invisible to the
        // doc walk even when their rows land. Counting them made the gate
        // unsatisfiable and quarantined the file forever.
        let mut gate_excluded_ids = foreign_subtree_ids.clone();
        for block in &new_blocks_vec {
            if block.id == document_uri || block.id == new_parse.document.id {
                continue;
            }
            if block.is_page()
                || gate_excluded_ids.contains(&block.parent_id)
                || overruled.contains_key(&block.id)
            {
                gate_excluded_ids.insert(block.id.clone());
            }
        }

        // Collect all block operations into a batch
        let mut operations: Vec<(String, holon_api::StorageEntity)> = Vec::new();
        let mut has_structural_changes = false;

        // Set when the store keeps a change made in Holon that this file does
        // not hold, so the file must be written even when nothing structural
        // changed.
        let mut keeps_holon_change = merged_page.is_some();
        let mut created_ids: Vec<String> = Vec::new();
        let mut updated_via_conflict_ids: Vec<String> = Vec::new();

        // A field the file did not change since the base keeps what the store
        // holds, and a field both changed is merged, in both modes: the CRDT
        // merges the writes of peers, not the edit of a file against its base.
        // The merge base is `old_blocks`, never this read of the store.
        let writes_back = ingest_adapter.write_tier() != WriteTier::ReadOnly;
        // The texts the file changed, for the merge into the live upstream
        // text.
        let mut text_merges: Vec<(&Block, MarkedText, MarkedText)> = Vec::new();
        // The fields both sides changed apart, per block of the file.
        let mut field_conflicts: HashMap<EntityUri, Vec<String>> = HashMap::new();
        let kept = if writes_back {
            self.kept_from_outside_delete(
                path,
                rel_path,
                &document_uri,
                &new_parse.document.id,
                &old_blocks,
                &new_blocks,
                &store_by_id,
            )
            .await?
        } else {
            KeptFromDelete::default()
        };

        // Creates (in document order so parents before children).
        // Blocks that already exist under a different document are re-parented
        // via "update" instead of "create" (INSERT OR IGNORE would silently
        // skip them).
        //
        // For each new block we attach the typed positional intent
        // `after_block_id = <previous sibling in file under same parent>`,
        // tracked in `last_block_per_parent` as we walk `new_blocks_vec`
        // (which is in DFS document order). The predecessor may be an
        // existing block (already in old_blocks, already in the
        // consolidator's tree) or a freshly-created block earlier in this
        // batch — both work, because the consolidator processes Created
        // events serially, so the
        // predecessor is in the tree by the time `apply_create` resolves
        // the position.
        //
        // Without this, the inbound CDC path fell back to a sort_key
        // sibling-scan that compared the org parser's `gen_n_keys` values
        // against the consolidator's auto-assigned order keys — two
        // generation strategies that don't share a value space, so the
        // scan picked the wrong predecessor (or none) and collapsed
        // children to the front of the list. See Phase 3.7 / the Stage 2
        // cleanup devlog for the empirical confirmation.
        // Walk in document order, tracking the predecessor under each parent
        // as we go. Existing blocks anchor the position of subsequent new
        // siblings, so the cursor advances for every block — not just the
        // new ones. Records each block's predecessor (or `None` for "first
        // child") in `predecessors`; both the creates pass below and the
        // updates pass further down look it up to attach the typed
        // `after_block_id` param.
        let file_parent = |block: &Block| -> EntityUri {
            if block.parent_id == new_parse.document.id {
                document_uri.clone()
            } else {
                block.parent_id.clone()
            }
        };
        // A foreign page subtree or an overruled block is not placed in THIS
        // file's tree, so it must not anchor a later sibling either.
        let placed_here: Vec<&Block> = new_blocks_vec
            .iter()
            .filter(|b| !foreign_subtree_ids.contains(&b.id) && !overruled.contains_key(&b.id))
            .collect();
        let is_text = |b: &Block| matches!(b.content_type, holon_api::ContentType::Text);
        // The heading of a page stands in the order of its parent, when that
        // is the parent the page has in Holon.
        let page_headings: HashSet<&EntityUri> = new_blocks_vec
            .iter()
            .filter(|b| page_parents.get(&b.id) == Some(&file_parent(b)))
            .filter(|b| !foreign_subtree_ids.contains(&b.parent_id))
            .map(|b| &b.id)
            .collect();
        let ordered_here: Vec<&Block> = new_blocks_vec
            .iter()
            .filter(|b| page_headings.contains(&b.id) || !foreign_subtree_ids.contains(&b.id))
            .filter(|b| is_text(b) && !overruled.contains_key(&b.id))
            .collect();
        let mut file_order: HashMap<EntityUri, Vec<EntityUri>> = HashMap::new();
        for block in &ordered_here {
            file_order
                .entry(file_parent(block))
                .or_default()
                .push(block.id.clone());
        }
        let mut base_order: Option<HashMap<EntityUri, Vec<EntityUri>>> = None;
        let (parents, moves_overruled, reorders_overruled) = {
            let in_file: Vec<(EntityUri, EntityUri)> = placed_here
                .iter()
                .map(|b| (b.id.clone(), file_parent(b)))
                .collect();
            let in_base: HashMap<EntityUri, EntityUri> = old_blocks
                .values()
                .map(|b| {
                    let parent = base_parent(&old_blocks, &new_parse.document.id, &document_uri, b);
                    (b.id.clone(), parent)
                })
                .collect();
            let in_store: HashMap<EntityUri, EntityUri> = store_by_id
                .values()
                .filter(|b| writes_back && b.id != document_uri && !reseed.contains(&b.id))
                .map(|b| (b.id.clone(), b.parent_id.clone()))
                .collect();
            // A block that one side gave another parent, and the other side
            // another place among its siblings, was moved by both.
            let mut reordered_in_holon: HashSet<EntityUri> = HashSet::new();
            let mut reorders_overruled: Vec<EntityUri> = Vec::new();
            for (id, parent) in &in_file {
                let (Some(before), Some(holon)) = (in_base.get(id), in_store.get(id)) else {
                    continue;
                };
                if (parent == before) == (holon == before) {
                    continue;
                }
                if base_order.is_none() {
                    base_order = Some(
                        self.base_sibling_order(
                            path,
                            rel_path,
                            &document_uri,
                            &new_parse.document.id,
                            &old_blocks,
                        )
                        .await?,
                    );
                }
                let siblings = base_order
                    .as_ref()
                    .and_then(|order| order.get(before))
                    .map_or(&[][..], Vec::as_slice);
                if parent == before {
                    let now = file_order.get(before).map_or(&[][..], Vec::as_slice);
                    if moved_siblings(siblings, now).contains(id) {
                        reorders_overruled.push(id.clone());
                    }
                } else {
                    ingest_progress::record_children_read();
                    let now = self
                        .ordering
                        .children(before)
                        .await
                        .map_err(|e| anyhow::anyhow!("ordering.children failed: {e}"))?;
                    if moved_siblings(siblings, &now).contains(id) {
                        reordered_in_holon.insert(id.clone());
                    }
                }
            }
            let (parents, overruled) = merge_parents(
                &in_file,
                &in_base,
                &in_store,
                &reordered_in_holon,
                |parent| overruled.get(parent) == Some(&HolonChange::Deleted),
            );
            (parents, overruled, reorders_overruled)
        };
        // How the condition names a block for the user.
        let title = |id: &EntityUri| {
            let content = new_blocks.get(id).map_or("", |b| b.content.as_str());
            format!("\"{}\"", content.lines().next().unwrap_or(""))
        };
        for id in moves_overruled {
            keeps_holon_change = true;
            let parent = file_parent(&new_blocks[&id]);
            let place = if parent == document_uri {
                "place (in the file: at the top level)".to_string()
            } else {
                format!("place (in the file: under {})", title(&parent))
            };
            field_conflicts.entry(id).or_default().push(place);
        }
        let place_among = |siblings: &[EntityUri], id: &EntityUri| match siblings
            .iter()
            .take_while(|other| *other != id)
            .last()
        {
            Some(prev) => format!("place (in the file: after {})", title(prev)),
            None => "place (in the file: first)".to_string(),
        };
        for id in reorders_overruled {
            keeps_holon_change = true;
            let place = place_among(&file_order[&file_parent(&new_blocks[&id])], &id);
            field_conflicts.entry(id).or_default().push(place);
        }

        // The renderer writes the source and image children ahead of the text.
        let mut last_ahead_of_text: HashMap<EntityUri, EntityUri> = HashMap::new();
        for block in placed_here.iter().filter(|b| !is_text(b)) {
            last_ahead_of_text.insert(parents[&block.id].clone(), block.id.clone());
        }
        let mut last_block_per_parent: HashMap<EntityUri, EntityUri> = HashMap::new();
        let mut predecessors: HashMap<EntityUri, Option<EntityUri>> = HashMap::new();
        for block in &placed_here {
            let parent = &parents[&block.id];
            let pred = last_block_per_parent.insert(parent.clone(), block.id.clone());
            predecessors.insert(block.id.clone(), pred);
        }

        let copy_roots: Vec<EntityUri> = self
            .copies
            .iter()
            .filter(|(_, copies)| !copies.copy_files.is_empty())
            .map(|(id, _)| id.clone())
            .collect();
        // Each block under a copied heading, and that heading.
        let held_elsewhere: HashMap<EntityUri, EntityUri> = old_blocks
            .keys()
            .filter_map(|id| {
                let mut cur = id;
                loop {
                    if copy_roots.contains(cur) {
                        return Some((id.clone(), cur.clone()));
                    }
                    match old_blocks.get(cur) {
                        Some(block) if block.parent_id != *cur => cur = &block.parent_id,
                        _ => return None,
                    }
                }
            })
            .collect();
        // The text children of each parent this file has some under, in merged
        // order. A block only the store has (created in Holon, changed there
        // after the base, or held by a copy, R1.5, R2.3) keeps its place, and
        // so does a page that the file does not name.
        let mut orders: Vec<(EntityUri, Vec<EntityUri>)> = Vec::new();
        let mut order_slot: HashMap<EntityUri, usize> = HashMap::new();
        for block in &ordered_here {
            let parent = parents
                .get(&block.id)
                .unwrap_or_else(|| &page_parents[&block.id]);
            let slot = *order_slot.entry(parent.clone()).or_insert_with(|| {
                orders.push((parent.clone(), Vec::new()));
                orders.len() - 1
            });
            orders[slot].1.push(block.id.clone());
        }
        // A first ingest has no order in the store to merge with.
        let mergeable = if old_blocks.is_empty() {
            &mut [][..]
        } else {
            &mut orders[..]
        };
        for (parent, order) in mergeable {
            ingest_progress::record_children_read();
            let in_store = self
                .ordering
                .children(parent)
                .await
                .map_err(|e| anyhow::anyhow!("ordering.children failed: {e}"))?;
            let in_file = file_order.remove(parent).unwrap_or_default();
            let store_only: Vec<&EntityUri> = in_store
                .iter()
                .filter(|id| !new_blocks.contains_key(*id))
                .filter(|id| match old_blocks.get(*id) {
                    Some(old) => {
                        is_text(old) && (held_elsewhere.contains_key(*id) || kept.ids.contains(*id))
                    }
                    None => store_by_id.get(*id).is_some_and(is_text),
                })
                .collect();
            let shared = |list: &[EntityUri], other: &[EntityUri]| -> Vec<EntityUri> {
                let other: HashSet<&EntityUri> = other.iter().collect();
                list.iter()
                    .filter(|id| other.contains(id))
                    .cloned()
                    .collect()
            };
            let mut other_pages: HashSet<&EntityUri> = HashSet::new();
            for id in &in_store {
                let is_page = if foreign_page_ids.contains(id) {
                    !page_headings.contains(id)
                } else if new_blocks.contains_key(id) {
                    false
                } else if old_blocks.contains_key(id) {
                    self.doc_manager.get_by_id(id).await?.is_some()
                } else {
                    !store_by_id.contains_key(id)
                };
                if is_page {
                    other_pages.insert(id);
                }
            }
            let same_order = shared(&in_file, &in_store) == shared(&in_store, &in_file);
            if store_only.is_empty() && *order == in_file && same_order {
                insert_in_place(order, &in_store, &other_pages);
                continue;
            }
            if base_order.is_none() && writes_back && !same_order {
                base_order = Some(
                    self.base_sibling_order(
                        path,
                        rel_path,
                        &document_uri,
                        &new_parse.document.id,
                        &old_blocks,
                    )
                    .await?,
                );
            }
            let (siblings, holds): (&[EntityUri], HashSet<EntityUri>) = match &base_order {
                Some(base) if !same_order && !base.is_empty() => (
                    base.get(parent).map_or(&[], Vec::as_slice),
                    base.values().flatten().cloned().collect(),
                ),
                _ => (&in_store, in_store.iter().cloned().collect()),
            };
            let before = BaseOrder {
                siblings,
                holds: &holds,
            };
            let members: HashSet<EntityUri> = order.iter().chain(store_only).cloned().collect();
            let mut planner = Planner {
                on_conflict: OnConflict::TakeStore,
                conflicts: Vec::new(),
            };
            *order = planner.merge_order(parent, Some(before), &in_file, &in_store, &members);
            if !planner.conflicts.is_empty() {
                let moved = before.moved_in_file(&in_file, &in_store);
                for id in in_file
                    .iter()
                    .filter(|id| moved.contains(id) && members.contains(id))
                {
                    let place = place_among(&in_file, id);
                    field_conflicts.entry(id.clone()).or_default().push(place);
                }
            }
            keeps_holon_change = keeps_holon_change
                || order
                    .iter()
                    .filter(|id| new_blocks.contains_key(*id))
                    .ne(&in_file);
            insert_in_place(order, &in_store, &other_pages);
        }
        for (parent, order) in &orders {
            let mut before = last_ahead_of_text.get(parent);
            for id in order {
                predecessors.insert(id.clone(), before.cloned());
                before = Some(id);
            }
        }

        // Creates pass. A block create is an INTENT to the consolidator: the
        // ordering authority's `create_in_tree` persists the block and the
        // downstream feed writes the SQL sink row — org never writes that sink
        // directly. The return value is a contract: `true` means the
        // consolidator persisted the create (the downstream flush will write
        // the sink), `false` means the SQL store is itself the consolidator
        // (degraded, no separate downstream) so org routes the create through
        // the command bus as it does updates/deletes. No storage-mode branch
        // here — only the contract. Exact positioning is the place loop's job,
        // so `after_id` is `None`.
        let mut consolidator_creates: usize = 0;
        // Ids of consolidator-persisted creates (Loro mode): their sink rows
        // are written by the downstream flush at site B, not by the
        // `operations` batch — so they are excluded from the site-A feed
        // catch-up set below.
        let mut consolidator_create_ids: Vec<String> = Vec::new();
        // Creates are buffered and handed to the authority a chunk at a time.
        // Per-block creates cost one existence walk + one commit EACH, which is
        // what made a 16k-block file's creates pass quadratic; one chunk is one
        // of each. Chunked (not whole-file) so the progress line and the
        // intra-file watchdog still tick, and peak buffer stays bounded.
        let mut pending_creates: Vec<PendingCreate> = Vec::new();
        progress.begin_phase();
        for block in &new_blocks_vec {
            progress.advance("creates");
            if pending_creates.len() >= CREATE_CHUNK_BLOCKS {
                flush_pending_creates(
                    self.ordering.as_ref(),
                    &mut pending_creates,
                    &mut operations,
                    &mut created_ids,
                    &mut consolidator_creates,
                    &mut consolidator_create_ids,
                    &mut has_structural_changes,
                )
                .await?;
            }
            // Foreign page subtree: owned by another page-file, inlined here as
            // headings. Never create/re-seed/re-parent it (root: that is the
            // demote; descendants: that is the steal).
            if foreign_subtree_ids.contains(&block.id) || overruled.contains_key(&block.id) {
                continue;
            }
            // Upgrade-path re-seed: a PRE-EXISTING row (SQL populated by a
            // pre-Loro session) whose block the authoritative tree never
            // adopted. `new_blocks_vec` is DFS document order, so parents
            // re-seed before their children — the same parent-first contract
            // `create_in_tree` requires of genuine creates.
            if reseed.contains(&block.id) {
                pending_creates.push(PendingCreate {
                    request: block_create_request(block, &parents[&block.id]),
                    kind: PendingCreateKind::Reseed,
                });
                continue;
            }
            if !old_blocks.contains_key(&block.id)
                || moved_in.contains_key(&block.id)
                || lost.contains(&block.id)
            {
                let parent_id = &parents[&block.id];
                // Absent from the diff base. A block another document holds is
                // adopted with its stored state as the baseline: a key a file
                // can carry but this one does not author is cleared, even one
                // the app set; a `_`-prefixed key no file can carry is kept.
                let adopted = adopted_from_store.get(&block.id);
                // A released copy is written as merged with the store.
                let written = moved_in.get(&block.id).map_or(block, |(_, merged)| merged);
                let mut params =
                    ingest_adapter.build_block_params(written, parent_id, &document_uri, adopted);
                if let Some(Some(prev)) = predecessors.get(&block.id) {
                    params.insert(
                        POSITION_AFTER_BLOCK_ID_PARAM.into(),
                        Value::String(prev.to_string()),
                    );
                }
                let op = if adopted.is_some() {
                    "update"
                } else {
                    "create"
                };
                if op == "create" {
                    has_structural_changes = true;
                    created_ids.push(block.id.to_string());
                    // Full typed content (`to_block_content` preserves source
                    // vs text + language) so a `#+BEGIN_SRC` block isn't
                    // degraded to text by the downstream projection.
                    pending_creates.push(PendingCreate {
                        request: block_create_request(block, parent_id),
                        kind: PendingCreateKind::Fresh(params),
                    });
                } else {
                    updated_via_conflict_ids.push(block.id.to_string());
                    operations.push((op.to_string(), params));
                }
            }
        }
        flush_pending_creates(
            self.ordering.as_ref(),
            &mut pending_creates,
            &mut operations,
            &mut created_ids,
            &mut consolidator_creates,
            &mut consolidator_create_ids,
            &mut has_structural_changes,
        )
        .await?;
        tracing::debug!(
            "[ORGSYNC_DIFF] {} old={} new={} creates={} conflict_updates={} creates_ids={:?}",
            path.display(),
            old_blocks.len(),
            new_blocks_vec.len(),
            created_ids.len(),
            updated_via_conflict_ids.len(),
            created_ids,
        );

        // Updates pass. Existing blocks may have moved within their parent's
        // children list (e.g. when a 2nd BulkExternalAdd grows the sibling
        // set, every sibling's `gen_n_keys`-assigned sort_key gets
        // re-canonicalised). Inject the typed `after_block_id` here too so
        // `apply_update_with_backend` can `tree.mov_after` against the
        // file's predecessor instead of relying on the sort_key sibling-scan
        // — same gen-strategy-mismatch concern as creates.
        //
        // Iterate `new_blocks_vec` (document order), NOT `new_blocks`
        // (HashMap, non-deterministic). Update events get applied
        // sequentially by the consolidator, and each tree move
        // depends on the *current* tree state at apply time. If updates
        // arrived in HashMap order, a later sibling could be moved after its
        // predecessor *before* the predecessor itself had been moved,
        // scrambling the children list.
        progress.begin_phase();
        for new_block in &new_blocks_vec {
            progress.advance("updates");
            let id = &new_block.id;
            // Foreign page subtree inlined as headings: the owning page-file is
            // authoritative — never emit an update that would strip the root's
            // `Page` tag, rewrite identities/parents, or clobber descendant
            // content.
            if foreign_subtree_ids.contains(id)
                || moved_in.contains_key(id)
                || overruled.contains_key(id)
                || lost.contains(id)
            {
                continue;
            }
            if let Some(old_block) = old_blocks.get(id) {
                let file_text = marked_text(new_block);
                let file_changed_text = !same_text(old_block, new_block);
                if !file_changed_text
                    && !block_differs(ingest_adapter.as_ref(), old_block, new_block)
                {
                    continue;
                }
                let parent_id = &parents[id];
                let mut params = ingest_adapter.build_block_params(
                    new_block,
                    parent_id,
                    &document_uri,
                    Some(old_block),
                );
                strip_unchanged_edge_fields(&mut params, old_block, new_block);
                let store_block = store_by_id.get(id);
                if upstream || store_block.is_some() {
                    let base_params = ingest_adapter.build_block_params(
                        old_block,
                        parent_id,
                        &document_uri,
                        None,
                    );
                    strip_unchanged_params(&mut params, &base_params);
                }
                // The text both sides last agreed on, as the store holds it
                // when Holon did not change it: a mark the file cannot carry is
                // no edit.
                let mut base_text = marked_text(store_block.unwrap_or(old_block));
                let mut text = if file_changed_text {
                    file_text.clone()
                } else {
                    base_text.clone()
                };
                let changed = match store_block.filter(|_| writes_back) {
                    Some(store_block)
                        if self.changed_in_holon(
                            path,
                            &document_uri,
                            old_block,
                            store_block,
                        )? =>
                    {
                        Some(store_block)
                    }
                    _ => None,
                };
                if let Some(store_block) = changed {
                    keeps_holon_change = true;
                    let before = self.in_file_terms(path, &document_uri, old_block)?;
                    let disk = self.in_file_terms(path, &document_uri, new_block)?;
                    let mut store = self.in_file_terms(path, &document_uri, store_block)?;
                    let holon_version = store.clone();
                    if !same_text(&before, &holon_version) {
                        base_text = marked_text(old_block);
                    }
                    if upstream {
                        // The text is merged where it is written, with the
                        // live text.
                        store.content = before.content.clone();
                        store.marks = before.marks.clone();
                    }
                    let positional = ingest_adapter.positional_property_keys();
                    let (mut merged, conflicts) = merge_adopted(
                        Some(&before),
                        &disk,
                        &store,
                        positional,
                        self.text_merge.as_deref(),
                        OnConflict::TakeStore,
                    )
                    .with_context(|| format!("merge {id} of {} with the store", path.display()))?;
                    if !conflicts.is_empty() {
                        field_conflicts
                            .entry(id.clone())
                            .or_default()
                            .extend(conflicts);
                    }
                    merged.created_at = store.created_at;
                    let mut merged_params = ingest_adapter.build_block_params(
                        &merged,
                        parent_id,
                        &document_uri,
                        Some(&store),
                    );
                    strip_unchanged_edge_fields(&mut merged_params, &store, &merged);
                    strip_unchanged_params(
                        &mut merged_params,
                        &ingest_adapter.build_block_params(&store, parent_id, &document_uri, None),
                    );
                    // The place and the layout are not merged by field.
                    let in_place = *parent_id == file_parent(new_block);
                    let layout = |key: &str| key.starts_with('_') && key != ROUTING_DOC_URI_KEY;
                    merged_params.retain(|key, _| {
                        !layout(key.as_ref()) && !positional.contains(&key.as_ref())
                    });
                    merged_params.extend(params.into_iter().filter(|(key, _)| {
                        layout(key.as_ref()) || (in_place && positional.contains(&key.as_ref()))
                    }));
                    params = merged_params;
                    text = if same_text(&merged, &holon_version) {
                        marked_text(store_block)
                    } else {
                        marked_text(&merged)
                    };
                }
                if upstream {
                    params.remove("content");
                    params.remove("marks");
                    if file_changed_text {
                        text_merges.push((new_block, base_text, file_text));
                    }
                } else if let Some(store_block) = store_block {
                    // The store writes the row whole, so the fields that make
                    // up its content are always in an update.
                    params.insert("content".into(), Value::String(text.text));
                    if !text.marks.is_empty() {
                        params.insert(
                            "marks".into(),
                            Value::String(holon_api::marks_to_json(&text.marks)),
                        );
                    } else if !marked_text(store_block).marks.is_empty() {
                        params.insert("marks".into(), Value::Null);
                    } else {
                        params.remove("marks");
                    }
                    params
                        .entry("content_type".into())
                        .or_insert_with(|| Value::String(store_block.content_type.to_string()));
                    if let Some(language) = &store_block.source_language {
                        params
                            .entry("source_language".into())
                            .or_insert_with(|| Value::String(language.to_string()));
                    }
                }
                if let Some(Some(prev)) = predecessors.get(id) {
                    params.insert(
                        POSITION_AFTER_BLOCK_ID_PARAM.into(),
                        Value::String(prev.to_string()),
                    );
                }
                operations.push(("update".to_string(), params));
            }
        }

        // Deletes. A block another file holds on disk is never deleted: its
        // owner keeps it until a copy is adopted, and this file's write-back
        // puts it back.
        let mut puts_back = false;
        let mut put_back: Vec<(EntityUri, EntityUri, HashSet<CanonicalPath>)> = Vec::new();
        let mut deleted_here: HashSet<EntityUri> = HashSet::new();
        let mut edited_in_holon: Vec<Block> = Vec::new();
        // Deepest first: the tree deletes a block with all that is below it,
        // and refuses the delete of a block it does not hold.
        let mut base_blocks: Vec<(&EntityUri, &Block)> = old_blocks.iter().collect();
        base_blocks.sort_by_key(|(id, _)| {
            let above =
                std::iter::successors(store_by_id.get(*id), |b| store_by_id.get(&b.parent_id));
            std::cmp::Reverse(above.count())
        });
        for (id, base) in base_blocks {
            if !new_blocks.contains_key(id) {
                // The file that adopted it already deleted it as its copy's
                // choice.
                let Some(stored) = self.block_reader.get_block_authoritative(id).await? else {
                    continue;
                };
                // Never delete a foreign page doc-root. If a companion file
                // stops inlining a page's heading, that page still lives in its
                // own page-file — its deletion is that file's concern, not
                // ours. (`foreign_page_ids` is built from the NEW parse, so an
                // id that vanished from this file isn't in it — re-check the
                // Page matview.)
                if *id != document_uri && self.doc_manager.get_by_id(id).await?.is_some() {
                    info!(
                        "[FileSyncController] NOT deleting {} on ingest of {} — it is a Page \
                         doc-root owned by its own page-file (was inlined here).",
                        id,
                        path.display(),
                    );
                    continue;
                }
                // Another file adopted it: gone from here is a move, not a
                // delete.
                if let Some(owner_doc) = self.resolve_authoritative_doc(id).await? {
                    if owner_doc != document_uri && owner_doc != new_parse.document.id {
                        info!(
                            "[FileSyncController] NOT deleting {id} on ingest of {} — it moved \
                             to {owner_doc}",
                            path.display(),
                        );
                        continue;
                    }
                }
                if let Some(root) = held_elsewhere.get(id) {
                    // A released heading that no copy adopted stays here whole.
                    let holders = if !new_blocks.contains_key(root) {
                        // `copy_roots` took `root` from the keys of `copies`,
                        // and no call since then changes them.
                        self.copies[root].copy_files.iter().cloned().collect()
                    } else {
                        // The last text of this file can hold a copy of `root`
                        // with `id` in it; the text that is read does not.
                        let mut holders = self.copy_files_holding(root, id)?;
                        holders.remove(&canonical);
                        holders
                    };
                    if !holders.is_empty() {
                        info!(
                            "[FileSyncController] NOT deleting {id} on ingest of {} — another \
                             file holds a copy of it and did not adopt it; it stays here",
                            path.display(),
                        );
                        puts_back = true;
                        put_back.push((id.clone(), root.clone(), holders));
                        continue;
                    }
                }
                if kept.ids.contains(id) {
                    tracing::warn!(
                        block_id = %id,
                        file = %path.display(),
                        "[FileSyncController] the file deleted a block whose change in Holon, or \
                         that of a block below it, was not in the file yet; it goes back into \
                         the file"
                    );
                    keeps_holon_change = true;
                    if kept.changed.contains(id) {
                        if let Some(disclosure) = &self.writeback_disclosure {
                            disclosure.deleted_block_changed_in_holon(id, path);
                        }
                    }
                    continue;
                }
                if !self.is_read_only_path(path)
                    && self.text_without_id(path, &document_uri, &stored)?
                        != self.text_without_id(path, &document_uri, base)?
                {
                    edited_in_holon.push(stored);
                }
                has_structural_changes = true;
                deleted_here.insert(id.clone());
                let mut params: holon_api::StorageEntity = HashMap::new();
                params.insert("id".into(), Value::String(id.to_string()));
                // Phase 3: pin the document URI so the provider's
                // prepare_delete skips the WITH RECURSIVE Page-walk
                // (find_document_uri).
                params.insert(
                    ROUTING_DOC_URI_KEY.into(),
                    Value::String(document_uri.to_string()),
                );
                operations.push(("delete".to_string(), params));
            }
        }
        // The user deleted the text that the file had, not a later one.
        if !edited_in_holon.is_empty() {
            let known: Vec<Block> = new_blocks_vec
                .iter()
                .chain(old_blocks.values())
                .cloned()
                .collect();
            self.keep_unheld_texts(path, &doc, &edited_in_holon, &known)
                .await?;
        }
        // A deletion from this file that another file's copy undid is said, not
        // silent. A refused adoption says so on its own heading.
        put_back.retain(|(id, root, _)| {
            id != root && !self.copies.get(root).is_some_and(|copies| copies.conflict)
        });
        // A block whose deletion Holon undid, gone now from every copy file
        // too: the user's deletion stands.
        let parsed_ids: HashSet<&EntityUri> = new_blocks_vec.iter().map(|b| &b.id).collect();
        let left: Vec<EntityUri> = self
            .undone_deletions
            .iter()
            .filter(|(id, undone)| {
                undone.copy_files.contains(&canonical) && !parsed_ids.contains(id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in &left {
            self.undone_leaves_file(id, &canonical);
        }
        for id in self.take_standing_deletions().await? {
            let Some(owner_doc) = self.resolve_authoritative_doc(&id).await? else {
                continue;
            };
            has_structural_changes = true;
            deleted_here.insert(id.clone());
            let mut params: holon_api::StorageEntity = HashMap::new();
            params.insert("id".into(), Value::String(id.to_string()));
            params.insert(
                ROUTING_DOC_URI_KEY.into(),
                Value::String(owner_doc.to_string()),
            );
            operations.push(("delete".to_string(), params));
        }
        // The members an adopted copy no longer holds.
        for id in &dropped_by_copies {
            has_structural_changes = true;
            deleted_here.insert(id.clone());
            let mut params: holon_api::StorageEntity = HashMap::new();
            params.insert("id".into(), Value::String(id.to_string()));
            params.insert(
                ROUTING_DOC_URI_KEY.into(),
                Value::String(document_uri.to_string()),
            );
            operations.push(("delete".to_string(), params));
        }
        // A store sibling this batch deletes leaves the order it was kept in.
        for (_, order) in &mut orders {
            order.retain(|id| !deleted_here.contains(id));
        }

        // Apply each operation through `BlockOrdering` — the single org→block
        // write seam. There is no command bus: `update_in_tree` routes
        // Loro-mode writes field-by-field into Loro (the outbound projector
        // emits the SQL row) and SqlOnly writes straight to SQL;
        // `delete_in_tree` deletes from Loro (projector emits the SQL DELETE)
        // or from SQL directly. `"create"` ops only occur in SqlOnly (Loro
        // creates persisted via `create_in_tree` returning true and were
        // counted in `consolidator_creates`); they share the `update_in_tree`
        // upsert path, which picks the right CDC op kind.
        //
        // `consolidator_creates` blocks were sent to the consolidator via
        // `create_in_tree` — their sink rows are written by the downstream
        // flush below, not here. Exclude them from the post-apply
        // cache-catch-up expectation; the full "every block present" check
        // happens after the flush. `gate_excluded_ids` (foreign page subtrees +
        // Page-tagged parse blocks) are structurally invisible to
        // `get_blocks`'s Page-boundary walk, so expecting them made the gate
        // unsatisfiable (2026-07-12 quarantined-vault escape).
        // The blocks expected present in `block_raw` (site-A cache) after this
        // apply: every parsed block that is NEITHER gate-excluded (foreign page
        // subtrees + Page-tagged parse blocks — structurally invisible to
        // `get_blocks`'s Page-boundary walk) NOR consolidator-persisted (their
        // sink rows flush downstream at site B). Computed with the SAME double
        // predicate as `expected_present_ids` below so the count and the id-set
        // never disagree. NB the two sets OVERLAP (a newly-ingested
        // `:Page:`-tagged child is BOTH gate-excluded AND a consolidator
        // create), so the former `count(non-gate-excluded) -
        // consolidator_creates` underflowed (subtracting a create that was
        // never in the count) — the row-137 subdir fileless journals topology
        // tripped exactly that. This double-filter cannot underflow and equals
        // `expected_present_ids.len()` by construction. An adopted block's new
        // parent reaches `block_raw` with the downstream flush when the
        // consolidator is upstream; it is checked after that flush instead.
        let moves_land_downstream: HashSet<EntityUri> =
            if matches!(self.ordering.consolidator(), Consolidator::Upstream) {
                moved_in.keys().cloned().collect()
            } else {
                HashSet::new()
            };
        let expected_block_count = new_blocks_vec
            .iter()
            .filter(|b| !gate_excluded_ids.contains(&b.id))
            .filter(|b| !consolidator_create_ids.contains(&b.id.to_string()))
            .filter(|b| !moves_land_downstream.contains(&b.id))
            .count();
        tracing::info!(
            target: "holon_latency",
            stage = "boot_parse",
            ms = t_ingest.elapsed().as_millis() as u64,
            blocks = new_blocks.len() as u64,
            path = %path.display(),
            "holon_latency",
        );
        tracing::debug!(
            "[ORGSYNC_OPS] {} ops={:?}",
            path.display(),
            operations
                .iter()
                .map(|(op, p)| format!(
                    "{op}:{}",
                    p.get("id").and_then(|v| v.as_string()).unwrap_or("?")
                ))
                .collect::<Vec<_>>(),
        );
        let t_write = std::time::Instant::now();
        if !operations.is_empty() {
            // One batched apply per file: in SqlOnly mode the whole op-vector
            // is one `db_handle.transaction()`, so the live-watch matview IVM
            // maintenance runs once per file instead of once per block (the
            // O(N²) cold-boot ingest, BugFunnel row 32). In Loro mode
            // `apply_ingest_batch` falls back to the per-op seam (Loro owns
            // order). Document order is preserved — the vector is already
            // creates→updates→deletes in parse order, and rows-then-edges +
            // deferred FK settle parents at COMMIT regardless of intra-batch
            // row order.
            self.ordering
                .apply_ingest_batch(operations)
                .await
                .map_err(|e| anyhow::anyhow!("apply_ingest_batch for {}: {e:#}", path.display()))?;
            tracing::info!(
                target: "holon_latency",
                stage = "boot_write",
                ms = t_write.elapsed().as_millis() as u64,
                blocks = expected_block_count as u64,
                path = %path.display(),
                "holon_latency",
            );

            // Phase 5 cutover (site A): wait on the positional
            // `LiveData<Block>` catch-up — every block this scan expects in the
            // cache is visible in the convergent feed — instead of the
            // `event_acks` watermark (`wait_for_cache_caught_up`), replacing
            // the original push-based-but- timestamp-proxy wait with a
            // push-based positional one. The expected set is every parsed block
            // EXCEPT the consolidator-persisted creates (their sink rows are
            // written by the downstream flush at site B). The `block` matview
            // feed is strictly downstream of `block_raw` (what `get_blocks`
            // reads), so feed-present ⟹ block_raw-present; the count
            // check below is then guaranteed and kept as the ground-truth gate.
            let expected_present_ids: Vec<String> = new_blocks_vec
                .iter()
                .filter(|b| !gate_excluded_ids.contains(&b.id))
                .filter(|b| !moves_land_downstream.contains(&b.id))
                .map(|b| b.id.to_string())
                .filter(|id| !consolidator_create_ids.contains(id))
                .collect();
            // Site A feed barrier. During the initial scan this buffers the ids
            // for the single end-of-scan convergence wait and returns at once;
            // in steady state it waits per file, unchanged. The `get_blocks`
            // count-check below stays UNCONDITIONAL — `block_raw` is written
            // synchronously by the ops above, so it is the real intra-file
            // write-success gate independent of the (async, sidebar-facing)
            // feed.
            let caught_up = self.feed_barrier(&expected_present_ids, "updates").await;
            ingest_progress::record_doc_walk();
            let cached_blocks = self.block_reader.get_blocks(&document_uri).await?;
            if cached_blocks.len() < expected_block_count {
                let present: HashSet<&str> = cached_blocks.iter().map(|b| b.id.as_str()).collect();
                let missing: Vec<&String> = expected_present_ids
                    .iter()
                    .filter(|id| !present.contains(id.as_str()))
                    .take(10)
                    .collect();
                anyhow::bail!(
                    "[on_file_changed] doc walk (`get_blocks`) returned {} of {} expected blocks \
                     after ingest of {} (doc {}, feed_caught_up={}) — blocks failed to land under \
                     this document; first missing: {missing:?}",
                    cached_blocks.len(),
                    expected_block_count,
                    path.display(),
                    document_uri,
                    caught_up
                );
            }
        }
        for (new_block, base, file) in text_merges {
            let id = &new_block.id;
            let is_source = is_source(new_block) || old_blocks.get(id).is_some_and(is_source);
            let merger = self.text_merge.clone();
            let mut outcome = None;
            self.ordering
                .merge_content(id, &mut |current| {
                    let text =
                        merge_text(Some(&base), &file, current, is_source, merger.as_deref())?;
                    let written = match &text {
                        MergedText::Disk => Some(file.clone()),
                        MergedText::Merged(merged) => Some(merged.clone()),
                        MergedText::Store | MergedText::Conflict(_) => None,
                    };
                    outcome = Some(text);
                    Ok(written)
                })
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "merge the text of {id} in {} into the store: {e:#}",
                        path.display()
                    )
                })?;
            match outcome.with_context(|| format!("the store did not read the text of {id}"))? {
                MergedText::Disk => {}
                MergedText::Store | MergedText::Merged(_) => keeps_holon_change = true,
                MergedText::Conflict(field) => {
                    keeps_holon_change = true;
                    field_conflicts
                        .entry(id.clone())
                        .or_default()
                        .push(field.to_string());
                }
            }
        }
        if let Some(page) = merged_page.filter(|page| !page.conflicts.is_empty()) {
            let MergedPage {
                disk, conflicts, ..
            } = *page;
            Box::pin(self.disclose_fields_overruled(
                path,
                &document_uri,
                &disk,
                conflicts,
                &disk_content,
                &mut conflict_copy,
            ))
            .await?;
        }
        for block in &new_blocks_vec {
            if let Some(fields) = field_conflicts.remove(&block.id) {
                self.disclose_fields_overruled(
                    path,
                    &document_uri,
                    block,
                    fields,
                    &disk_content,
                    &mut conflict_copy,
                )
                .await?;
            }
        }

        // (Block creates were already sent to the consolidator via
        // `create_in_tree` in the creates pass above, so they're visible to
        // `children()` before the place loop runs; the downstream flush below
        // writes their sink rows.)

        // Disk-order replay: move any block that is not already in the position
        // recorded in the parsed org file. One `children()` call per distinct
        // parent (cached in `live_children`), O(N) total reads.
        //
        // Before reading children we wait for every newly-created block to be
        // visible to the ordering layer. `execute_batch_with_origin` above
        // published `EventOrigin::Org` create events whose consolidator-side
        // application is asynchronous (the consolidator's inbound
        // consumer processes them off the EventBus). The CDC-cache wait at
        // ~line 528 only gates on the sink projection; if we proceed straight
        // to `ordering.place` we may reposition a block whose tree node
        // hasn't been created yet, surfacing as `Block not found: <id>` —
        // the block then lands at the consolidator's default position and
        // the renderer's children-of-doc query never finds it.
        // Polling `ordering.children(parent)` reads through the same path
        // `ordering.place` will use, so once a created id appears there the
        // subsequent `place` is guaranteed to find it.
        let t_place = std::time::Instant::now();
        // In its own future: the stack frame of this function is at its limit.
        Box::pin(async {
            let mut live_children: HashMap<EntityUri, Vec<EntityUri>> = HashMap::new();
            let mut expected_per_parent: HashMap<EntityUri, HashSet<String>> = HashMap::new();
            // `BlockOrdering::children` filters `b.parent_id.as_str() ==
            // parent_id`, and `EntityUri::as_str()` returns the FULL URI
            // (`"block:ref-doc-0"`). Keys here are full URIs so the compare
            // matches.
            for new_block in &new_blocks_vec {
                if !created_ids.contains(&new_block.id.to_string()) {
                    continue;
                }
                let parent_key = parents[&new_block.id].clone();
                // Compare against the full URI form returned by
                // `BlockOrdering::children` (kids are `b.id.as_str()`).
                expected_per_parent
                    .entry(parent_key)
                    .or_default()
                    .insert(new_block.id.as_str().to_string());
            }
            let propagate_deadline =
                tokio::time::Instant::now() + tokio::time::Duration::from_millis(2000);
            for (parent_key, expected_ids) in &expected_per_parent {
                loop {
                    ingest_progress::record_children_read();
                    let kids = self
                        .ordering
                        .children(parent_key)
                        .await
                        .map_err(|e| anyhow::anyhow!("ordering.children failed: {e}"))?;
                    let present: HashSet<&str> = kids.iter().map(EntityUri::as_str).collect();
                    if expected_ids.iter().all(|id| present.contains(id.as_str())) {
                        live_children.insert(parent_key.clone(), kids);
                        break;
                    }
                    if tokio::time::Instant::now() >= propagate_deadline {
                        let missing: Vec<&String> = expected_ids
                            .iter()
                            .filter(|id| !present.contains(id.as_str()))
                            .collect();
                        anyhow::bail!(
                            "[on_file_changed] new blocks did not appear in ordering for parent \
                             {parent_key} within 2s: missing {missing:?}; present children: \
                             {kids:?}"
                        );
                    }
                    tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
                }
            }
            // Source / image children are grouped ahead of text by
            // `OrgRenderer::render_entity_tree` regardless of sort_key, so
            // `orders` holds only text.
            progress.begin_phase();
            let created: HashSet<&str> = created_ids.iter().map(String::as_str).collect();
            for (parent, order) in &orders {
                let siblings = match live_children.remove(parent) {
                    Some(kids) => kids,
                    None => {
                        ingest_progress::record_children_read();
                        self.ordering
                            .children(parent)
                            .await
                            .map_err(|e| anyhow::anyhow!("ordering.children failed: {e}"))?
                    }
                };
                let live: HashSet<&EntityUri> = siblings.iter().collect();
                // A block only the store has, or a page, can leave this parent
                // while the ingest runs.
                let order: Vec<EntityUri> = order
                    .iter()
                    .filter(|id| parents.contains_key(*id) || live.contains(id))
                    .cloned()
                    .collect();
                let first_after = last_ahead_of_text.get(parent);
                let to_place = placements(&siblings, &order, &created, first_after);
                if to_place.is_empty() {
                    continue;
                }
                if !upstream {
                    // No Loro: the SQL store is the sole order owner.
                    // Incremental `place` can't converge a full reorder (it
                    // inserts one block at a time relative to a mutating
                    // store). `place_all` restates the whole order and writes
                    // only the keys that are out of it (Replication.md
                    // §5/§11: one owner, projected verbatim).
                    progress.advance("place_all (per parent)");
                    self.ordering
                        .place_all(parent, &order)
                        .await
                        .map_err(|e| anyhow::anyhow!("ordering.place_all failed: {e}"))?;
                    continue;
                }
                for (id, after) in to_place {
                    progress.advance("place");
                    // The wait loop guarantees newly-created blocks are among
                    // the live children.
                    if !live.contains(id) {
                        anyhow::bail!(
                            "[on_file_changed] {} of {} is not among the tree's children of its \
                             parent {} (created by this ingest: {}): {siblings:?}",
                            id.as_str(),
                            path.display(),
                            parent.as_str(),
                            created.contains(id.as_str()),
                        );
                    }
                    self.ordering
                        .place(id, parent, after)
                        .await
                        .map_err(|e| anyhow::anyhow!("ordering.place failed: {e}"))?;
                }
            }
            anyhow::Ok(())
        })
        .await?;
        tracing::info!(
            target: "holon_latency",
            stage = "boot_place_wait",
            ms = t_place.elapsed().as_millis() as u64,
            path = %path.display(),
            "holon_latency",
        );

        // Downstream convergent feed: publish the consolidator's accumulated
        // changes from this scan (creates + placements) to the SQL sink. This
        // is the single sink-writer for consolidator-persisted creates — it
        // writes their rows with the authoritative order key + properties,
        // closing the projection-totality gap (a created-but-unmoved block
        // still gets its real order key, not the struct default). Absent in
        // degraded mode, where the command-bus batch + `place` already wrote
        // the rows and their order keys directly.
        match &self.downstream {
            Some(_) => {
                self.flush_downstream("after scan creates + placements")
                    .await?;
            }
            None => {
                // Fail loud: a create the consolidator persisted
                // (create_in_tree returned true) has no command-bus row, so
                // without a downstream feed its sink row would never be
                // written. That's a wiring bug, not a degraded-but-fine state.
                if consolidator_creates > 0 {
                    anyhow::bail!(
                        "[on_file_changed] {consolidator_creates} block create(s) were persisted \
                         by a separate consolidator (create_in_tree returned true) but no \
                         downstream projection is wired — their sink rows would never be written. \
                         DI wiring bug."
                    );
                }
            }
        }
        if !moves_land_downstream.is_empty() {
            let landed: HashSet<EntityUri> = self
                .block_reader
                .get_blocks(&document_uri)
                .await?
                .into_iter()
                .map(|b| b.id)
                .collect();
            let missing: Vec<&EntityUri> = moves_land_downstream
                .iter()
                .filter(|id| !landed.contains(*id))
                .collect();
            if !missing.is_empty() {
                anyhow::bail!(
                    "[on_file_changed] {} adopted {} block(s) from other files, but after the \
                     downstream flush {missing:?} are still not under {document_uri}",
                    path.display(),
                    moves_land_downstream.len(),
                );
            }
        }
        if !created_ids.is_empty() {
            // Phase 5 cutover (site B): wait on the positional
            // `LiveData<Block>` catch-up — every just-created id visible in the
            // convergent feed — instead of the `event_acks` watermark
            // (`wait_for_cache_caught_up`). The feed (the `block` matview CDC
            // stream) is downstream of the same `block_raw` the renderer reads,
            // so its catch-up is a sound, push- based, positional proxy.
            // Validated by the Step-0 shadow: 33/33 PBT cases caught up at 0
            // ms, 0 misses. Fail loud on timeout — a stuck feed is a real bug,
            // not a state to silently continue past. During the initial scan
            // (site C) this buffers `created_ids` for the single end-of-scan
            // convergence wait instead of blocking per file; the fail-loud
            // check then fires once in `finish_initial_scan`.
            let feed_caught_up = self.feed_barrier(&created_ids, "creates").await;
            if !feed_caught_up {
                anyhow::bail!(
                    "[on_file_changed] LiveData<Block> feed went quiescent with created id(s) \
                     still missing ({} expected) for {} — projection/CDC stalled",
                    created_ids.len(),
                    path.display()
                );
            }
        }

        // Fingerprinted after this ingest's ops, so the put-back version holds
        // what the store keeps of the block, not the descendants it deleted.
        let covered: HashSet<EntityUri> = self
            .undone_deletions
            .keys()
            .chain(put_back.iter().map(|(id, _, _)| id))
            .cloned()
            .collect();
        for (id, root, holders) in put_back {
            let block = self
                .block_reader
                .get_block_authoritative(&id)
                .await?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "{id}, put back into {}, is not in the store",
                        path.display()
                    )
                })?;
            let put_back = self
                .put_back_fingerprint(path, &root, &block, &covered)
                .await?;
            self.disclose_undone_deletion(&id, &root, path, holders, put_back);
        }
        // Write-ahead: the record of an undone deletion reaches the vault
        // before the put-back line does, so a crash in between leaves a record
        // the boot settles, never a put-back nobody remembers.
        self.persist_undone_deletions().await?;
        #[cfg(feature = "crash-injection")]
        crate::crash_injection::reached("after_undone_deletions_persisted");
        // Ingest image files from disk into the image data provider (if any).
        // At this point blocks are in the store and image files are on disk.
        self.ingest_images(&document_uri).await?;
        #[cfg(feature = "crash-injection")]
        if crate::crash_injection::ingest_fails(path) {
            anyhow::bail!(
                "[crash-injection] the ingest of {} fails after its blocks are written",
                path.display()
            );
        }

        // For UPDATE-only ingestion (no creates/deletes), the disk content
        // already reflects the authoritative state — we just parsed it and
        // persisted the diff to SQL. Re-rendering from the CDC cache here would
        // be racy: count- based waiting can't detect property updates, so the
        // cache may still return the pre-update row and we'd overwrite the file
        // with stale data, losing the properties we just ingested. Skip the
        // round-trip entirely and record the disk content as the new
        // projection.
        //
        // EXCEPTION: when the file lacks a `#+ID:` directive, force the
        // round-trip so the renderer can persist `#+ID: <uuid>` to disk. This
        // makes the document's identity rename-safe and lets future loads
        // short-circuit the name-chain lookup.
        let needs_id_writeback = id_in_file.is_none();
        // `keeps_holon_change` forces the round-trip: recording disk as the
        // projection and returning would strand what only the store holds.
        // An adopted copy becomes this file's block, and a released block
        // that stayed with this file goes back into it: both re-render.
        if !has_structural_changes
            && !needs_id_writeback
            && !needs_block_id_writeback
            && !keeps_holon_change
            && released_here.is_empty()
            && !puts_back
            && overruled.is_empty()
            && !title_refused
        {
            self.last_projection
                .insert(canonical.clone(), disk_content.to_string());
            self.persist_disk_hash_for(
                &canonical,
                rel_path,
                &disk_hash,
                &disk_content,
                &document_uri,
                &read_only_members,
            )
            .await?;
            return Ok(IngestOutcome::Ingested);
        }

        // Foreign-page subtrees were skipped above, so a re-render from this
        // document's blocks would rewrite the file WITHOUT the inlined
        // page-owned headings — a silent de-inline of the user's file, which is
        // the writeback-side workstream's decision (de-inline +
        // materialization), not this ingest's. Defer the write-back: disk
        // already reflects every block this ingest processed (the ops came FROM
        // this parse), so recording it as the projection is sound.
        // ALLOW(fallback): disclosed.
        if inlines_foreign_pages && !keeps_holon_change {
            info!(
                "[FileSyncController] Deferring write-back of {} — it inlines {} block(s) owned \
                 by other page-files; rewriting now would de-inline them. Disk left as-is; DB \
                 state for this document is complete.",
                path.display(),
                foreign_subtree_ids.len(),
            );
            self.last_projection
                .insert(canonical.clone(), disk_content.to_string());
            self.persist_disk_hash_for(
                &canonical,
                rel_path,
                &disk_hash,
                &disk_content,
                &document_uri,
                &read_only_members,
            )
            .await?;
            return Ok(IngestOutcome::Ingested);
        }

        // A read-only format never re-projects: the file is authoritative, so
        // there is no merge for a write-back to carry and no renderer to carry
        // it. Disk already reflects every block this ingest processed — the ops
        // came FROM this parse — so recording the disk bytes as the projection
        // is exact. This return also DOMINATES the
        // ingest-normalization write below, which reaches `self.fs` without
        // passing the write-tier gate in `write_back_or_skip_readonly`.
        if ingest_adapter.write_tier() == WriteTier::ReadOnly {
            self.last_projection
                .insert(canonical.clone(), disk_content.to_string());
            self.persist_disk_hash_for(
                &canonical,
                rel_path,
                &disk_hash,
                &disk_content,
                &document_uri,
                &read_only_members,
            )
            .await?;
            return Ok(IngestOutcome::Ingested);
        }

        // Structural changes occurred — re-project from cache so the file
        // reflects any merges (e.g. conflict re-parenting, seed layout
        // integration).
        let rendered = self.render_file_by_doc_id(&document_uri, path).await?;
        let kept = self.keep_copies(path, &canonical, &rendered, &disk_content);
        // Without the copies the render still names each block of the store.
        let text = kept.as_ref().unwrap_or(&rendered).clone();
        assert!(
            new_blocks.is_empty() || !text.trim().is_empty(),
            "[FileSyncController] BUG: Just created/updated {} blocks for doc_id={} but \
             render_file_by_doc_id returned empty for {}. This would wipe the file!",
            new_blocks.len(),
            document_uri,
            path.display(),
        );

        // Ingest→write-back data-loss guard (BugFunnel row 28, P0). `rendered`
        // is the re-projection of the blocks that ACTUALLY landed. If ingest
        // silently dropped blocks (e.g. an FK rollback that aborted part of the
        // file without surfacing an error), `rendered` is a TRUNCATED prefix
        // and writing it below would delete those lines from the user's file.
        // Refuse loudly when the projection lost a block present on disk; the
        // `?` propagates to `on_file_changed`, whose Err arm QUARANTINES the
        // file so no write-back path renders the truncated state over disk. A
        // legal canonical reformat / 3-way merge preserves every block and
        // passes.
        //
        // Grounding is AUTHORITY-based, the same single verdict the
        // block-driven paths take (`writeback_drops`): the store that produced
        // `rendered` also says which file owns each block the render omitted.
        // That is what makes a first ingest of a hand-authored page inlining
        // `:Page:` children pass — those children became page doc-roots of
        // their OWN files during this very ingest, so the render legitimately
        // stops at them — while a block the authority no longer holds still
        // reads as loss.
        let (loss, unresolvable) = self
            .writeback_drops(path, &disk_content, &text, &deleted_in_holon)
            .await?;
        if !loss.dropped.is_empty() || !unresolvable.is_empty() {
            // Inc 3 carry-forward (risk-register #2). If the SOLE reason we
            // left the UPDATE-only fast path is `needs_block_id_writeback` (a
            // pure id-less reconcile that bound blocks onto existing store
            // ids), the re-render exists only to stamp `:ID:` drawers. For most
            // files it is lossless and converges inv-org-render-fixed-point.
            // But a companion / round-trip-lossy page (a heading the renderer
            // models elsewhere) DROPS a block on re-render -- the exact loss
            // the fast path was avoiding. Rather than quarantine,
            // carry the re-stamp obligation forward: preserve disk EXACTLY as
            // the pre-Inc-3 fast path did. The lossless guard stays fully fatal
            // for any ingest with real structural changes -- only this pure
            // re-stamp degrades.
            let restamp_only = needs_block_id_writeback
                && !has_structural_changes
                && !needs_id_writeback
                && !keeps_holon_change;
            if restamp_only {
                debug!(
                    "[FileSyncController] re-stamp round-trip for {} would drop a block on \
                     re-render (companion / round-trip-lossy page) — preserving disk and \
                     carrying the id re-stamp forward rather than quarantining.",
                    path.display(),
                );
                self.last_projection
                    .insert(canonical.clone(), disk_content.to_string());
                self.persist_disk_hash_for(
                    &canonical,
                    rel_path,
                    &disk_hash,
                    &disk_content,
                    &document_uri,
                    &read_only_members,
                )
                .await?;
                return Ok(IngestOutcome::Ingested);
            }
            // Checked BEFORE the drop verdict, mirroring the block-driven
            // boundary's `veto_ungrounded_removals`: an absent block whose
            // own-file path could not be derived is ALSO in `dropped`, so
            // leading with the loss headline would report one block twice and
            // send the reader hunting a truncated ingest instead of the
            // prohibited topology that actually refused the write.
            if !unresolvable.is_empty() {
                anyhow::bail!(
                    "[FileSyncController] REFUSING write-back of {} — UNRESOLVABLE INGEST DROP: \
                     {} of {} on-disk block(s) are absent from this ingest's projection AND their \
                     own-file path could not be derived (name_chain failed loud — a prohibited \
                     page-under-non-page topology). Nothing proves those blocks were preserved \
                     elsewhere, so the write is refused; the on-disk file is left intact and \
                     quarantined until a clean re-ingest. Unresolvable: {:?}",
                    path.display(),
                    unresolvable.len(),
                    loss.source_block_count,
                    unresolvable,
                );
            }
            anyhow::bail!(
                "[FileSyncController] REFUSING write-back of {} — ingest was lossy. The on-disk \
                 file is left intact; the file is quarantined until a clean re-ingest. INGEST \
                 DATA LOSS: write-back would DELETE {} of {} on-disk block(s) that did NOT \
                 survive ingest, and the authority names no other file that owns them. Dropped \
                 blocks:\n  {}",
                path.display(),
                loss.dropped.len(),
                loss.source_block_count,
                loss.dropped.join("\n  "),
            );
        }

        if kept.is_err() || text != disk_content {
            // The write-back net writes the normalized render. Until it lands
            // the store holds what was parsed, so the disk text is the base.
            self.unstamped.insert(
                canonical.clone(),
                UnstampedFile {
                    bytes: disk_content.clone(),
                    stamped: text,
                },
            );
            self.owed.insert(
                document_uri.clone(),
                writeback::Owed {
                    rendered,
                    images: false,
                    home: canonical.clone(),
                },
            );
            self.write_owed.insert(document_uri.clone());
            let disk_hash = self.projection_hash(&disk_content);
            self.persist_disk_hash_for(
                &canonical,
                rel_path,
                &disk_hash,
                &disk_content,
                &document_uri,
                &read_only_members,
            )
            .await?;
            self.last_projection.insert(canonical.clone(), disk_content);
            return Ok(IngestOutcome::Ingested);
        }

        // Phase 1: stamp file.content_hash for the bytes that are NOW on
        // disk: `text` equals them. Updates
        // in-memory map and persists to SQL so next boot's fast-path engages.
        let final_hash = self.projection_hash(&text);
        self.persist_disk_hash_for(
            &canonical,
            rel_path,
            &final_hash,
            &text,
            &document_uri,
            &read_only_members,
        )
        .await?;

        // Update last_projection
        self.last_projection.insert(canonical.clone(), text);

        Ok(IngestOutcome::Ingested)
    }

    /// Update `last_projection_hash` in memory and persist the whole row —
    /// hash, document and the read-only block membership the next boot's skip
    /// will need — to the `file` row via the BlockReader's raw-SQL write-back.
    /// The hash alone cannot arm the next boot's fast path: a `ByRecordedHome`
    /// format has no other way to name its document, and a read-only home has
    /// no other way to learn which blocks it owns. A failed write is an error:
    /// the stale row would let the next boot skip a restore of older bytes and
    /// render the store over it.
    ///
    /// `read_only_members` is empty for every writable file, and persisting it
    /// clears what the row held — a file whose format turned writable is no
    /// longer a read-only home.
    async fn persist_disk_hash_for(
        &mut self,
        canonical: &CanonicalPath,
        rel_path: &Path,
        hash: &str,
        projection: &str,
        document_id: &EntityUri,
        read_only_members: &[EntityUri],
    ) -> Result<()> {
        debug_assert_eq!(
            self.projection_hash(projection),
            hash,
            "the persisted projection of {} must be the bytes its hash names",
            canonical.as_path_buf().display()
        );
        // The next boot puts the save at the exchange temp path back, and needs
        // the base and the inode the row recorded for that exchange.
        if self.slot_in_use(canonical) {
            return Ok(());
        }
        // The row written here names the page the file holds now.
        self.moved_homes_owed.remove(canonical);
        let hash = self.note_projection_hash(canonical, hash);
        // The base goes to disk BEFORE the row that vouches for its hash.
        let base_hash = self.store_base_or_disclose(rel_path, projection).await;
        self.write_file_row(
            canonical,
            rel_path,
            &hash,
            &base_hash,
            document_id,
            read_only_members,
            None,
        )
        .await?;
        if base_hash.is_empty() {
            // The Intent stays for the next start, but this run took the page
            // in, so Holon's text is no ancestor of the next read.
            if let Some(open) = self
                .open_exchanges
                .get_mut(canonical)
                .filter(|open| open.page == PageNow::Unknown)
            {
                open.page = PageNow::Save;
                open.before = None;
            }
        } else if let Some(open) = self.open_exchanges.get(canonical) {
            if !matches!(
                open,
                OpenExchange {
                    write: OpenWrite::Publish,
                    before: None,
                    ..
                }
            ) {
                self.drop_open_intent(&EntityUri::file(&rel_path.to_string_lossy()))
                    .await?;
            }
            self.open_exchanges.remove(canonical);
        }
        Ok(())
    }

    /// Record in the `file` row of `canonical` that the file moved there with
    /// `doc_id` and `base`: the ingest of unchanged bytes writes no row. The
    /// hash is owed as after a write-back, except beside read-only members,
    /// whose row is damaged without one.
    async fn record_moved_home(
        &mut self,
        doc_id: &EntityUri,
        canonical: &CanonicalPath,
        base: &str,
    ) -> Result<()> {
        // As in `persist_disk_hash_for`: the row keeps the exchange, and
        // `finish_exchange` records the moved home.
        if self.slot_in_use(canonical) {
            self.moved_homes_owed
                .insert(canonical.clone(), (doc_id.clone(), base.to_string()));
            return Ok(());
        }
        let path = canonical.as_path_buf().clone();
        let rel_path = path.strip_prefix(&self.root_dir).with_context(|| {
            format!(
                "{} is outside the vault {}",
                path.display(),
                self.root_dir.display()
            )
        })?;
        let base_hash = if base.is_empty() {
            String::new()
        } else {
            self.store_base_or_disclose(rel_path, base).await
        };
        if !base_hash.is_empty() {
            self.booted_base_hash
                .insert(canonical.clone(), base_hash.clone());
        }
        let members = self
            .persisted_read_only_blocks
            .get(canonical)
            .cloned()
            .unwrap_or_default();
        let hash = match self.last_projection_hash.get(canonical) {
            Some(hash) if !members.is_empty() => hash.clone(),
            _ => String::new(),
        };
        self.write_file_row(
            canonical, rel_path, &hash, &base_hash, doc_id, &members, None,
        )
        .await
    }

    /// Record `bytes`, which hash to `hash`, as the base of a file whose row
    /// has the hash but no base.
    async fn record_missing_base(
        &mut self,
        canonical: &CanonicalPath,
        hash: &str,
        bytes: &str,
    ) -> Result<()> {
        let path = canonical.as_path_buf();
        let rel_path = path.strip_prefix(&self.root_dir).with_context(|| {
            format!(
                "{} is outside the vault {}",
                path.display(),
                self.root_dir.display()
            )
        })?;
        let base_hash = self.store_base_or_disclose(rel_path, bytes).await;
        if base_hash.is_empty() {
            return Ok(());
        }
        let row = EntityUri::file(&rel_path.to_string_lossy());
        self.block_reader
            .record_file_hash(&row, hash, &base_hash)
            .await
            .with_context(|| format!("record the merge base in the file row {row}"))?;
        self.booted_base_hash.insert(canonical.clone(), base_hash);
        Ok(())
    }

    /// Store `projection` as the merge base of `rel_path` and return the hash
    /// its row may record: the empty one when the store failed, which is
    /// disclosed.
    async fn store_base_or_disclose(&self, rel_path: &Path, projection: &str) -> String {
        let stored = self
            .base_sidecars
            .put(&EntityUri::file(&rel_path.to_string_lossy()), projection)
            .await;
        match stored {
            Ok(base_hash) => base_hash,
            // A vault Holon may read but not write still ingests (the
            // boot-always directive): the row records NO base, which the
            // ingest treats as missing, and the risk is disclosed.
            Err(e) => {
                if let Some(disclosure) = &self.writeback_disclosure {
                    disclosure.writeback_degraded(&format!(
                        "{}: the merge base could not be stored ({e}), so a restart while this \
                         file is behind may lose an edit",
                        rel_path.display()
                    ));
                }
                String::new()
            }
        }
    }

    /// Record `hash` in memory as the bytes of `canonical`, and return the
    /// hash its `file` row may hold. A file holding a copy keeps no hash (an
    /// empty one arms no skip), so the next boot re-reads it and records the
    /// copy again.
    fn note_projection_hash(&mut self, canonical: &CanonicalPath, hash: &str) -> String {
        if self.holds_copy(canonical) {
            self.last_projection_hash.remove(canonical);
            String::new()
        } else {
            self.last_projection_hash
                .insert(canonical.clone(), hash.to_string());
            hash.to_string()
        }
    }

    /// The base the previous run left for `canonical`, read from
    /// `.holon/bases/` only now, because this file's bytes no longer hash to
    /// what its row recorded. Without one to TRUST — no row hash, no sidecar,
    /// or a sidecar the row does not vouch for — a file that still has the
    /// recorded bytes is its own base. Else empty, and a base that is gone is
    /// disclosed, because the ingest then diffs against the store instead.
    async fn booted_base_for(&self, canonical: &CanonicalPath, rel_path: &Path) -> String {
        let why = match self.booted_base_hash.get(canonical) {
            Some(expected) => {
                let row = EntityUri::file(&rel_path.to_string_lossy());
                let mut base = self.base_sidecars.get(&row, expected).await;
                // A write that ended stores its text as the base before the row
                // records it, and a stop can come between.
                if let (Ok(None), Some(intent)) = (&base, self.undecided_intent(canonical)) {
                    let hash = crate::base_sidecar::BaseSidecars::hash(intent);
                    base = self.base_sidecars.get(&row, &hash).await;
                }
                match base {
                    Ok(Some(base)) => return base,
                    Ok(None) => Some(
                        "the merge base is missing or does not match the hash its row recorded"
                            .to_string(),
                    ),
                    Err(e) => Some(format!("the merge base could not be read: {e}")),
                }
            }
            None => None,
        };
        // A file that cannot be read here is no base; its ingest reports it.
        if let Ok(text) = self.fs.read_to_string(canonical.as_path_buf()).await {
            if self.is_recorded_text(canonical, &text) {
                return text;
            }
        }
        let Some(why) = why else {
            return String::new();
        };
        if let Some(disclosure) = &self.writeback_disclosure {
            disclosure.writeback_degraded(&format!(
                "{}: {why}, so this file is merged against the store instead of the bytes Holon \
                 wrote",
                rel_path.display()
            ));
        }
        String::new()
    }

    /// The hash of the base `canonical` currently has: the bytes this session
    /// wrote, else the ones the previous run recorded. Empty for a file Holon
    /// never wrote. The bytes this session wrote are stored as the base first,
    /// so the row that records the returned hash never vouches for a base
    /// that is not on disk.
    async fn store_base_for(&self, canonical: &CanonicalPath, rel_path: &Path) -> Result<String> {
        let Some(last) = self
            .last_projection
            .get(canonical)
            .filter(|last| !last.is_empty())
        else {
            return Ok(self
                .booted_base_hash
                .get(canonical)
                .cloned()
                .unwrap_or_default());
        };
        let hash = crate::base_sidecar::BaseSidecars::hash(last);
        if self
            .empty_hash_rows
            .get(canonical)
            .is_some_and(|row| row.base_hash == hash)
        {
            return Ok(hash);
        }
        self.base_sidecars
            .put(&EntityUri::file(&rel_path.to_string_lossy()), last)
            .await
            .with_context(|| {
                format!(
                    "store the merge base of {} in .holon/bases",
                    rel_path.display()
                )
            })
    }

    /// Remove the text an exchange swapped out of `path`, before its commit:
    /// beside the new base, the boot could not tell that text from a save.
    async fn remove_swap_temp(&self, path: &Path) -> Result<()> {
        let tmp = crate::fs_port::swap_temp_path(path)?;
        if self.fs.exists(&tmp) {
            self.fs
                .remove(&tmp)
                .await
                .with_context(|| format!("remove the exchange temp file {}", tmp.display()))?;
        }
        Ok(())
    }

    /// Whether a write of `canonical` is open and something is at its exchange
    /// temp path, also when Holon cannot look there.
    fn slot_in_use(&self, canonical: &CanonicalPath) -> bool {
        self.open_exchanges.contains_key(canonical)
            && !crate::fs_port::swap_temp_path(canonical.as_path_buf())
                .and_then(|slot| self.fs.entry_at(&slot))
                .is_ok_and(|found| found.is_none())
    }

    /// The Intent of an open write of `canonical` of which it is not known
    /// whether it landed.
    fn undecided_intent(&self, canonical: &CanonicalPath) -> Option<&str> {
        match self.open_exchanges.get(canonical)? {
            OpenExchange {
                write: OpenWrite::Write { intent },
                page: PageNow::Unknown,
                ..
            } => Some(intent),
            _ => None,
        }
    }

    /// The Intent a new write of `canonical` has to put back when it does not
    /// land: a page that Holon has no text of waits for it.
    fn replaced_intent(&self, canonical: &CanonicalPath) -> Option<String> {
        self.last_projection
            .get(canonical)
            .is_none_or(|known| known.is_empty())
            .then(|| self.undecided_intent(canonical))?
            .map(str::to_string)
    }

    /// The hash of the base that the `file` row of `canonical` records.
    fn recorded_base_hash(&self, canonical: &CanonicalPath) -> String {
        self.empty_hash_rows
            .get(canonical)
            .map(|row| &row.base_hash)
            .or_else(|| self.booted_base_hash.get(canonical))
            .cloned()
            .unwrap_or_default()
    }

    /// Bring each write that the last run left open to its end. A row that
    /// records an exchange and has no Intent is of "publish it here". The read
    /// of a page names a write that does not end; a page without a file is not
    /// read, so its write is named here.
    async fn end_exchanges_of_the_last_run(
        &mut self,
        intents: Vec<(EntityUri, String)>,
        mut exchange_inodes: HashMap<EntityUri, u64>,
        documents: &HashMap<EntityUri, EntityUri>,
    ) -> Result<()> {
        let mut open: Vec<(EntityUri, OpenWrite, Option<u64>)> = intents
            .into_iter()
            .map(|(row, intent)| {
                let inode = exchange_inodes.remove(&row);
                (row, OpenWrite::Write { intent }, inode)
            })
            .collect();
        open.extend(
            exchange_inodes
                .into_iter()
                .map(|(row, inode)| (row, OpenWrite::Publish, Some(inode))),
        );
        open.sort_by(|a, b| a.0.cmp(&b.0));
        for (row, write, exchange_inode) in open {
            let canonical = match self.file_uri_to_canonical_path(&row) {
                Ok(Some(canonical)) => canonical,
                Ok(None) => continue,
                Err(e) => {
                    tracing::error!(
                        file_uri = %row,
                        "[FileSyncController] skipping an open write whose path leaves the vault \
                         root: {e:#}"
                    );
                    continue;
                }
            };
            let path = canonical.as_path_buf().clone();
            // Each write empties the hash of its row first, so another text's
            // hash is of a page read in after it.
            let page = match (&write, self.last_projection_hash.get(&canonical)) {
                (OpenWrite::Write { intent }, Some(read_in))
                    if *read_in != self.projection_hash(intent) =>
                {
                    PageNow::Save
                }
                _ => PageNow::Unknown,
            };
            self.open_exchanges.insert(
                canonical,
                OpenExchange {
                    write,
                    exchange_inode,
                    page,
                    before: None,
                    staged_save: None,
                },
            );
            if let Err(e) = self.end_exchange(&path).await {
                tracing::error!(
                    path = %path.display(),
                    "[FileSyncController] the write that the last run left open does not end: {e:#}"
                );
                if !self.fs.exists(&path) {
                    let slot = crate::fs_port::swap_temp_path(&path)?;
                    self.disclose_stall(
                        documents.get(&row).unwrap_or(&row),
                        &path,
                        &format!(
                            "a write of the last run does not end, and {} may hold a text that \
                             is in no other place: {e:#}",
                            slot.display()
                        ),
                    );
                }
            }
        }
        Ok(())
    }

    async fn read_slot(
        &self,
        path: &Path,
        exchange_inode: Option<u64>,
    ) -> Result<Option<SlotText>> {
        let slot = crate::fs_port::swap_temp_path(path)?;
        self.fs
            .read_exchange_slot(path, exchange_inode)
            .await
            .with_context(|| format!("read the exchange temp file {}", slot.display()))
    }

    /// Empty the exchange temp path of the open write of `path`, then
    /// [finish](Self::finish_exchange) the write. Whether a save went back on
    /// the page.
    ///
    /// A text that Holon does not know goes back over Holon's own text when an
    /// exchange is recorded, else it was never on the page and goes to a kept
    /// copy, as it does beside any other page text, which is newer. A file that
    /// is not the recorded one may be a save by rename or a file of another
    /// program: before it goes back, Holon's text goes to a kept copy. Not for
    /// a save that a put back of this run staged there. A file that is not the
    /// recorded one and has a second name is an error and stays. Each error
    /// leaves the write open.
    async fn end_exchange(&mut self, path: &Path) -> Result<bool> {
        let canonical = CanonicalPath::new(path);
        let Some(open) = self.open_exchanges.get(&canonical).cloned() else {
            return Ok(false);
        };
        let mut put_back = false;
        if let Some(left) = self.read_slot(path, open.exchange_inode).await? {
            let page = self.read_if_present(path).await?;
            let base_hash = self.recorded_base_hash(&canonical);
            let known = self.last_projection.get(&canonical);
            let intent = match &open.write {
                OpenWrite::Write { intent } => Some(intent),
                OpenWrite::Publish => None,
            };
            let holons_text_on_page = page.as_ref().filter(|page| {
                open.exchange_inode.is_some()
                    && Some(*page) == intent
                    && match open.page {
                        PageNow::HolonsText => known == intent,
                        PageNow::Save => false,
                        PageNow::Unknown => true,
                    }
            });
            let is_known = Some(&left.text) == intent
                || Some(&left.text) == page.as_ref()
                || crate::base_sidecar::BaseSidecars::hash(&left.text) == base_hash;
            match holons_text_on_page {
                _ if is_known => self.remove_swap_temp(path).await?,
                Some(intent) => {
                    let is_own = open.staged_save.as_ref() == Some(&left.text);
                    if !left.is_recorded && !is_own {
                        self.keep_copy(path, &[intent], holon_conditions::KeptCopy::OfAnOpenWrite)
                            .await?;
                    }
                    self.put_save_back(path, &canonical, &left.text, intent, &base_hash)
                        .await?;
                    put_back = true;
                }
                None => {
                    let copies = self.copies_of(path, &[&left.text]).await?;
                    self.remove_swap_temp(path).await?;
                    self.disclose_kept_copies(path, &copies);
                }
            }
            self.trace_mount_step("EndExchange", path).await?;
        }
        self.finish_exchange(path).await?;
        if open.page != PageNow::Unknown || matches!(open.write, OpenWrite::Publish) {
            self.trace_mount_step("CloseExchange", path).await?;
        }
        Ok(put_back)
    }

    fn disclose_kept_copies(&self, path: &Path, copies: &[PathBuf]) {
        if let Some(disclosure) = &self.writeback_disclosure {
            disclosure.file_copy_kept(path, copies, holon_conditions::KeptCopy::OfAnOpenWrite);
        }
    }

    /// [`end_exchange`](Self::end_exchange) before a read of `path`, which goes
    /// on beside a write that does not end: the stall or the hold of the page
    /// names the cause.
    pub(super) async fn end_exchange_at_a_read(&mut self, path: &Path) {
        let canonical = CanonicalPath::new(path);
        if !self.open_exchanges.contains_key(&canonical) {
            return;
        }
        let slot_was_in_use = self.slot_in_use(&canonical);
        if let Err(e) = self.end_exchange(path).await {
            tracing::warn!(
                path = %path.display(),
                "[FileSyncController] the open write of this file does not end: {e:#}"
            );
            return;
        }
        let ended = !self.open_exchanges.contains_key(&canonical);
        if ended {
            self.lift_stall(path);
        }
        if ended || slot_was_in_use {
            self.reread_if_held(&canonical);
        }
    }

    /// [`swap_back`](Self::swap_back) of a write that stayed open. The text
    /// that this session knows of the page is its base again.
    async fn put_save_back(
        &mut self,
        path: &Path,
        canonical: &CanonicalPath,
        save: &str,
        intent: &str,
        base_hash: &str,
    ) -> Result<()> {
        let row = self.file_row_of(path)?;
        let base = self.base_sidecars.get(&row, base_hash).await?;
        let back = self.swap_back(path, save, intent).await;
        if exchange_open(&back).is_some_and(|open| open.page == PageNow::HolonsText) {
            return back;
        }
        if self.last_projection.remove(canonical).is_some() {
            if let Some(base) = base {
                self.last_projection.insert(canonical.clone(), base);
            }
        }
        let open = self
            .open_exchanges
            .get_mut(canonical)
            .expect("the open write is being ended");
        // The save may be based on the text of an earlier run's write.
        if open.page == PageNow::HolonsText {
            open.page = PageNow::Save;
        }
        back
    }

    /// The page of `canonical` left the store: Holon's text that may be on
    /// the file is no ancestor of any page that comes to this path. An open
    /// share-mount exchange ends through its slot.
    async fn drop_open_write(&mut self, canonical: &CanonicalPath) -> Result<()> {
        let Some(open) = self
            .open_exchanges
            .get(canonical)
            .filter(|open| open.exchange_inode.is_none())
        else {
            return Ok(());
        };
        if open.intent().is_some() {
            let row = self.file_row_of(canonical.as_path_buf())?;
            self.drop_open_intent(&row).await?;
        }
        self.open_exchanges.remove(canonical);
        Ok(())
    }

    /// Moves the open write of a renamed page to `to`, its Intent first. A
    /// write of the same page at `to` is the later one, and stays. Returns the
    /// row whose old Intent the caller drops after the row moved.
    async fn carry_open_write(
        &mut self,
        from: &CanonicalPath,
        to: &CanonicalPath,
        replaces_other_page: bool,
    ) -> Result<Option<EntityUri>> {
        if replaces_other_page {
            self.drop_open_write(to).await?;
        }
        let Some(open) = self
            .open_exchanges
            .get(from)
            .filter(|open| open.exchange_inode.is_none())
            .cloned()
        else {
            return Ok(None);
        };
        let from_row = self.file_row_of(from)?;
        let left_over = open.intent().map(|_| from_row.clone());
        if self.open_exchanges.contains_key(to) {
            anyhow::ensure!(
                !replaces_other_page,
                "rename {} -> {}: the destination holds a share-mount write of another page",
                from.as_path_buf().display(),
                to.as_path_buf().display()
            );
        } else {
            if let Some(intent) = open.intent() {
                let to_row = self.file_row_of(to)?;
                self.base_sidecars
                    .put_intent(&to_row, intent)
                    .await
                    .with_context(|| format!("carry the open Intent of {from_row} to {to_row}"))?;
            }
            self.open_exchanges.insert(to.clone(), open);
        }
        self.open_exchanges.remove(from);
        Ok(left_over)
    }

    fn file_row_of(&self, path: &Path) -> Result<EntityUri> {
        let rel_path = path.strip_prefix(&self.root_dir).with_context(|| {
            format!(
                "{} is not under the vault root {}",
                path.display(),
                self.root_dir.display()
            )
        })?;
        Ok(EntityUri::file(&rel_path.to_string_lossy()))
    }

    /// The end of the open write of `path`, whose exchange temp path is empty.
    /// The order is base, row, Intent, so a stop between two of them leaves a
    /// state that the boot reads as the same write.
    ///
    /// A write of an earlier run whose page holds neither its Intent nor the
    /// base stays open for the read of the page, which needs both texts
    /// ([`base_per_block`]).
    ///
    /// A file that moved onto the page during the write has its home recorded
    /// last.
    async fn finish_exchange(&mut self, path: &Path) -> Result<()> {
        self.end_open_write(path).await?;
        let canonical = CanonicalPath::new(path);
        match self.moved_homes_owed.remove(&canonical) {
            Some((doc_id, base)) => self.record_moved_home(&doc_id, &canonical, &base).await,
            None => Ok(()),
        }
    }

    async fn end_open_write(&mut self, path: &Path) -> Result<()> {
        use crate::base_sidecar::BaseSidecars;
        let canonical = CanonicalPath::new(path);
        let Some(open) = self.open_exchanges.get(&canonical).cloned() else {
            return Ok(());
        };
        let row = self.file_row_of(path)?;
        let recorded = self.recorded_base_hash(&canonical);
        let base = match (&open.write, open.page) {
            (OpenWrite::Write { intent }, PageNow::Unknown) => {
                let page = self.read_if_present(path).await?;
                if page.as_ref() == Some(intent) {
                    let base = self
                        .base_sidecars
                        .put(&row, intent)
                        .await
                        .context("store the written bytes as the merge base in .holon/bases")?;
                    self.booted_base_hash
                        .insert(canonical.clone(), base.clone());
                    if let Some(known) = self.last_projection.get_mut(&canonical) {
                        known.clone_from(intent);
                    }
                    base
                } else if BaseSidecars::hash(intent) == recorded
                    || page.is_some_and(|page| BaseSidecars::hash(&page) == recorded)
                {
                    recorded
                } else {
                    self.clear_exchange_record(&canonical, &row, &open, &recorded)
                        .await?;
                    return Ok(());
                }
            }
            (OpenWrite::Publish, _) | (_, PageNow::Save) if open.before.is_some() => {
                let before = open.before.clone().expect("the guard matched it");
                self.last_projection.remove(&canonical);
                self.clear_exchange_record(&canonical, &row, &open, &recorded)
                    .await?;
                self.base_sidecars
                    .put_intent(&row, &before)
                    .await
                    .with_context(|| format!("put back the open Intent of {}", path.display()))?;
                self.open_exchanges.insert(
                    canonical,
                    OpenExchange {
                        write: OpenWrite::Write { intent: before },
                        exchange_inode: None,
                        page: PageNow::Unknown,
                        before: None,
                        staged_save: None,
                    },
                );
                return Ok(());
            }
            (OpenWrite::Write { intent }, PageNow::HolonsText) if intent.is_empty() => self
                .base_sidecars
                .put(&row, intent)
                .await
                .context("store the written bytes as the merge base in .holon/bases")?,
            _ => {
                let rel_path = path
                    .strip_prefix(&self.root_dir)
                    .expect("file_row_of stripped it");
                self.store_base_for(&canonical, rel_path).await?
            }
        };
        self.clear_exchange_record(&canonical, &row, &open, &base)
            .await?;
        if let OpenWrite::Write { .. } = open.write {
            self.drop_open_intent(&row).await?;
        }
        self.open_exchanges.remove(&canonical);
        Ok(())
    }

    /// The `file` row of the write `open` records `base_hash` and no exchange.
    async fn clear_exchange_record(
        &mut self,
        canonical: &CanonicalPath,
        row: &EntityUri,
        open: &OpenExchange,
        base_hash: &str,
    ) -> Result<()> {
        if open.exchange_inode.is_none() && self.recorded_base_hash(canonical) == base_hash {
            return Ok(());
        }
        match self.empty_hash_rows.get(canonical).cloned() {
            None => self
                .block_reader
                .record_file_hash(row, "", base_hash)
                .await
                .with_context(|| format!("record the merge base in the file row {row}"))?,
            Some(recorded) => {
                let (rel_path, page_id) = (&recorded.rel_path, &recorded.document_id);
                let written = self
                    .write_file_row(canonical, rel_path, "", base_hash, page_id, &[], None)
                    .await;
                if written.is_err() {
                    self.empty_hash_rows.insert(canonical.clone(), recorded);
                }
                written?;
            }
        }
        self.open_exchanges
            .get_mut(canonical)
            .expect("the open write is being ended")
            .exchange_inode = None;
        Ok(())
    }

    async fn drop_open_intent(&self, row: &EntityUri) -> Result<()> {
        match self.base_sidecars.drop_intent(row).await {
            // Somebody emptied `.holon/bases`; the write has to end all the
            // same.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            dropped => dropped.with_context(|| format!("drop the Intent of {row}")),
        }
    }

    /// Record in the `file` row, before a write of `canonical`, the base it
    /// starts from and the page that its exchange takes off. The empty hash
    /// makes the next boot read the file.
    async fn record_write(
        &mut self,
        canonical: &CanonicalPath,
        rel_path: &Path,
        page_id: &EntityUri,
        exchange_inode: Option<u64>,
    ) -> Result<()> {
        let base = self.store_base_for(canonical, rel_path).await?;
        self.write_file_row(canonical, rel_path, "", &base, page_id, &[], exchange_inode)
            .await
    }

    /// Note in the open write of `canonical` what `outcome` left on the page.
    /// Holon's own text is known from now on, so the watcher does not read it
    /// in; a published text is not, because its fresh ids are new to the store.
    fn note_exchanged(&mut self, canonical: &CanonicalPath, outcome: &Result<WriteBack>) {
        let open = self
            .open_exchanges
            .get_mut(canonical)
            .expect("the write was noted as open before it ran");
        open.page = match (outcome, exchange_open(outcome)) {
            (Ok(WriteBack::Written), _) => PageNow::HolonsText,
            (Ok(WriteBack::Changed), _) => PageNow::Save,
            (Err(_), Some(exchange)) => exchange.page,
            (Err(e), None) if is_definite_refusal(e) => PageNow::Save,
            (Err(_), None) => PageNow::Unknown,
        };
        if let (PageNow::HolonsText, OpenWrite::Write { intent }) = (open.page, &open.write) {
            let written = intent.clone();
            self.note_uncommitted_write(canonical, &written);
        }
    }

    /// Write the `file` row of `canonical`, which takes the page away from each
    /// other row that recorded it. A row this session already wrote with the
    /// empty hash, the same document, base and `exchange_inode` and no members
    /// is not written again.
    #[allow(clippy::too_many_arguments)]
    async fn write_file_row(
        &mut self,
        canonical: &CanonicalPath,
        rel_path: &Path,
        hash: &str,
        base_hash: &str,
        document_id: &EntityUri,
        read_only_members: &[EntityUri],
        exchange_inode: Option<u64>,
    ) -> Result<()> {
        let empty_row = hash.is_empty() && read_only_members.is_empty();
        if empty_row
            && self.empty_hash_rows.get(canonical).is_some_and(|row| {
                row.document_id == *document_id
                    && row.base_hash == base_hash
                    && row.exchange_inode == exchange_inode
            })
        {
            return Ok(());
        }
        self.empty_hash_rows.remove(canonical);
        if read_only_members.is_empty() {
            self.persisted_read_only_blocks.remove(canonical);
        } else {
            self.persisted_read_only_blocks
                .insert(canonical.clone(), read_only_members.to_vec());
        }
        let (file_uri, name, parent_dir) = file_row_identity(rel_path);
        // Hash, document and membership in ONE row shape: the boot that arms
        // on the hash needs both of the others, and a write that carried only
        // some of them would leave the next boot re-ingesting forever (missing
        // document) or trusting an empty membership (missing blocks).
        let projection = crate::sync_ports::FileProjection {
            content_hash: hash.to_string(),
            base_hash: base_hash.to_string(),
            document_id: Some(document_id.clone()),
            read_only_blocks: read_only_members.to_vec(),
            exchange_inode,
        };
        self.block_reader
            .persist_file_projection(&file_uri, &name, &parent_dir, &projection)
            .await
            .with_context(|| {
                format!(
                    "store the content hash of {} in the file row {file_uri}",
                    canonical.as_path_buf().display()
                )
            })?;
        let emptied: Vec<CanonicalPath> = self
            .last_projection_doc
            .iter()
            .filter(|(file, page)| *page == document_id && *file != canonical)
            .map(|(file, _)| file.clone())
            .collect();
        for file in emptied {
            self.last_projection_doc.remove(&file);
            self.last_projection_hash.remove(&file);
            // As in `FileProjection::take_page_from`: the base of an open
            // exchange stays.
            let kept = self
                .open_exchanges
                .get(&file)
                .is_some_and(|open| open.exchange_inode.is_some())
                .then(|| self.recorded_base_hash(&file));
            self.booted_base_hash.remove(&file);
            self.empty_hash_rows.remove(&file);
            if let Some(base) = kept.filter(|base| !base.is_empty()) {
                self.booted_base_hash.insert(file, base);
            }
        }
        if empty_row {
            self.empty_hash_rows.insert(
                canonical.clone(),
                EmptyHashRow {
                    rel_path: rel_path.to_path_buf(),
                    document_id: document_id.clone(),
                    base_hash: base_hash.to_string(),
                    exchange_inode,
                },
            );
        }
        Ok(())
    }

    /// The files whose row holds the empty hash while Holon knows the hash of
    /// the bytes it wrote last, each with those bytes (the merge base the next
    /// boot needs), or with none when only the row knows the base. A file
    /// holding a copy keeps the empty hash and is owed only the base of bytes
    /// written after its row was.
    fn owed_hash_stamps(&self) -> Vec<(CanonicalPath, EmptyHashRow, String, Option<String>)> {
        self.empty_hash_rows
            .iter()
            .filter(|(canonical, _)| !self.open_exchanges.contains_key(canonical))
            .filter_map(|(canonical, row)| {
                let projection = self
                    .last_projection
                    .get(canonical)
                    .filter(|last| !last.is_empty())
                    .cloned();
                let hash = if self.holds_copy(canonical) {
                    if projection.as_deref().is_none_or(|last| {
                        crate::base_sidecar::BaseSidecars::hash(last) == row.base_hash
                    }) {
                        return None;
                    }
                    String::new()
                } else {
                    self.last_projection_hash.get(canonical)?.clone()
                };
                Some((canonical.clone(), row.clone(), hash, projection))
            })
            .collect()
    }

    /// Whether [`stamp_written_hashes`](Self::stamp_written_hashes) has a row
    /// to write.
    pub fn owes_hash_stamps(&self) -> bool {
        !self.owed_hash_stamps().is_empty()
    }

    /// Whether `path` is still a document's recorded home or holds a last
    /// projection.
    pub fn tracks_file(&self, path: &Path) -> bool {
        let canonical = CanonicalPath::new(path);
        self.last_projection.contains_key(&canonical)
            || self.doc_home.values().any(|home| *home == canonical)
    }

    /// Record in each `file` row the write-back left with the empty hash the
    /// hash of the bytes Holon wrote last, so the next boot skips the file
    /// while it holds them. A failure is disclosed on the vault, naming every
    /// file still unrecorded; those files are read again at the next boot.
    pub async fn stamp_written_hashes(&mut self) -> Result<()> {
        // A crash never reaches the stamp: the rows the write-back left with
        // the empty hash stay that way, and the next boot reads those files.
        #[cfg(feature = "crash-injection")]
        if crate::crash_injection::fires("skip_written_hash_stamp") {
            return Ok(());
        }
        let owed = self.owed_hash_stamps();
        for (i, (canonical, row, hash, projection)) in owed.iter().enumerate() {
            let file_uri = EntityUri::file(&row.rel_path.to_string_lossy());
            let stored = match projection {
                Some(projection) => self.base_sidecars.put(&file_uri, projection).await,
                None => Ok(row.base_hash.clone()),
            };
            let recorded = match stored {
                // The base goes to disk BEFORE the row that vouches for its
                // hash: a crash in between leaves a base the row refuses, not
                // one it wrongly accepts.
                Ok(base_hash) => {
                    self.block_reader
                        .record_file_hash(&file_uri, hash, &base_hash)
                        .await
                }
                Err(e) => Err(anyhow::Error::new(e)),
            }
            .with_context(|| {
                format!(
                    "record the hash of {} in the file row {file_uri}",
                    canonical.as_path_buf().display()
                )
            });
            if let Err(e) = recorded {
                let cause = format!("{e:#}");
                if let Some(disclosure) = &self.writeback_disclosure {
                    let files: Vec<&Path> = owed[i..]
                        .iter()
                        .map(|(canonical, ..)| canonical.as_path_buf().as_path())
                        .collect();
                    disclosure.written_files_unrecorded(&self.root_dir, &files, &cause);
                }
                return Err(e).context("record the hashes of the files Holon wrote");
            }
            self.empty_hash_rows.remove(canonical);
        }
        if let Some(disclosure) = &self.writeback_disclosure {
            disclosure.written_files_recorded(&self.root_dir);
        }
        Ok(())
    }

    /// A page starts its OWN document. When THIS delta upserts a block
    /// that is authoritatively a `Page`, ensure its identity file exists even
    /// if childless — INDEPENDENT of which document `resolve_doc_for_block`
    /// routed this delta to. That router reads the block-feed, whose
    /// `is_page` can lag the authoritative store (matview enrich), so a
    /// just-minted page can be routed to its PARENT document (de-inlined
    /// there) and its own file never written. The authoritative re-check +
    /// registry-free materialization below closes that gap generally
    /// (rule-minted journal dates, `convert_block_to_page` on a childless
    /// block). Idempotent (see the method). Failures here are the SAME R11
    /// class the doc-resolution guard below absorbs (a prohibited topology
    /// fails loud inside the name chain): log and fall through so this
    /// pre-flight cannot re-propagate what the guard exists to bound.
    ///
    /// Runs for EVERY delta, including the ones a coalesced batch folds without
    /// rendering: any of them can be the upsert that mints the page.
    /// `rows` memoizes the authoritative read below for the invocation that
    /// owns it: the pre-flight runs once per DELTA, so N deltas touching one
    /// block re-read that block N times. Its owner drops it whenever
    /// `on_file_changed` runs — the one write in this fold, and so its one
    /// invalidation edge.
    async fn page_identity_preflight(
        &mut self,
        doc_id: &EntityUri,
        delta: &BlockDelta,
        rows: &mut crate::sync_ports::BlockRowMemo,
    ) {
        if let BlockDelta::Upsert { block: b, .. } = delta {
            let reader = self.block_reader.clone();
            let read = rows.get(reader.as_ref(), &b.id, None).await;
            match read {
                Ok(Some(auth)) if auth.is_page() => {
                    self.give_page_its_file(doc_id, &auth.id).await;
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::error!(
                        doc_id = %doc_id,
                        block_id = %b.id,
                        error = %format!("{e:#}"),
                        "[FileSyncController] on_block_changed: authoritative read for the \
                         page identity-file pre-flight failed — continuing with this \
                         document's normal write-back path.",
                    );
                }
            }
        }
    }

    /// [`materialize_page_identity_file`](Self::materialize_page_identity_file)
    /// of `page`, for the work on `doc_id`, which goes on when it fails. False
    /// when it failed.
    ///
    /// The mark is keyed on `page`, not on `doc_id`: an untitled page is
    /// typically routed to its PARENT, so keying on the document would both
    /// collapse two failing pages into one disclosure and re-arm on the
    /// parent's unrelated success.
    async fn give_page_its_file(&mut self, doc_id: &EntityUri, page: &EntityUri) -> bool {
        let Err(e) = self.materialize_page_identity_file(page).await else {
            self.clear_failure(page, IDENTITY_PREFLIGHT_SITE);
            return true;
        };
        if self.first_failure_for_doc(page, IDENTITY_PREFLIGHT_SITE) {
            tracing::error!(
                doc_id = %doc_id,
                block_id = %page,
                error = %format!("{e:#}"),
                "[FileSyncController] page identity-file pre-flight failed — continuing with this \
                 document's normal write-back path. Repeats for this page log at DEBUG until it \
                 succeeds.",
            );
        } else {
            tracing::debug!(
                doc_id = %doc_id,
                block_id = %page,
                error = %format!("{e:#}"),
                "[FileSyncController] page identity-file pre-flight still failing (already \
                 disclosed once at ERROR)",
            );
        }
        false
    }

    /// The moves that held files did not make: each page whose hold ended gets
    /// the file its title names. A failed one is owed until it succeeds.
    async fn run_owed_moves(&mut self) {
        for home in std::mem::take(&mut self.holds_ended) {
            for page in self.doc_home.docs_at(&home) {
                if self.home_is_writable(&page) && !self.give_page_its_file(&page, &page).await {
                    self.holds_ended.push(home.clone());
                }
            }
        }
    }

    /// Fold a whole burst of block deltas and render each affected document
    /// EXACTLY ONCE, in first-seen document order.
    ///
    /// The feed fans one diff per member: a page toggle re-homes a subtree and
    /// emits a `Remove`@old + `Upsert`@new per descendant, so processing one
    /// message per render made a single interaction cost N renders — and, with
    /// the fold-completeness gate in front, N-1 of those renders were skips
    /// that still paid a topology read each. Coalescing collapses the burst to
    /// one read and one render per document.
    ///
    /// Every delta still gets its per-delta side effects (the holder fold and
    /// the page identity pre-flight); only the RENDER is coalesced, because
    /// only the render is idempotent over a fold.
    ///
    /// Returns one verdict per document, in the order the documents were first
    /// seen.
    pub async fn on_block_changed_coalesced(
        &mut self,
        batch: &[(EntityUri, BlockDelta)],
    ) -> Vec<(EntityUri, Result<BlockChangeVerdict>)> {
        let mut order: Vec<EntityUri> = Vec::new();
        let mut by_doc: HashMap<EntityUri, Vec<&BlockDelta>> = HashMap::new();
        for (doc, delta) in batch {
            if !by_doc.contains_key(doc) {
                order.push(doc.clone());
            }
            by_doc.entry(doc.clone()).or_default().push(delta);
        }

        // One memo for the whole invocation, so a block appearing in several
        // deltas — or in several documents' deltas — is read once.
        let mut rows = crate::sync_ports::BlockRowMemo::new();

        let mut out = Vec::with_capacity(order.len());
        for doc in order {
            let deltas = by_doc.remove(&doc).expect("doc came from this map");
            let (last, earlier) = deltas.split_last().expect("no doc is queued empty");

            // Fold the earlier deltas without rendering. `on_block_changed`
            // folds `last` itself, so it is deliberately not folded here.
            let mut earlier_image = false;
            for delta in earlier {
                self.page_identity_preflight(&doc, delta, &mut rows).await;
                self.apply_block_delta(&doc, delta);
                if let BlockDelta::Upsert { block, .. } = delta {
                    earlier_image |= block.is_image_block();
                }
            }

            let mut verdict = self.on_block_changed_memoized(&doc, last, &mut rows).await;
            if verdict.is_ok() {
                let ids: Vec<EntityUri> = deltas.iter().map(|d| d.block_id().clone()).collect();
                if let Err(e) = self.follow_copies(&ids).await {
                    verdict = Err(e);
                }
            }
            // `on_block_changed` only re-materializes images for the delta it
            // was handed; an image folded earlier in this burst would otherwise
            // never reach disk.
            if earlier_image && matches!(verdict, Ok(BlockChangeVerdict::Handled)) {
                if let Err(e) = self.materialize_images(&doc).await {
                    tracing::error!(
                        doc = %doc,
                        error = %format!("{e:#}"),
                        "[FileSyncController] materialize_images failed for an image folded \
                         earlier in a coalesced burst",
                    );
                }
            }
            let verdict = verdict.map_err(|e| self.disclose_writeback_failure(&doc, e));
            out.push((doc, verdict));
        }
        out
    }

    /// Discloses a write-back of `doc` that failed, unless something already
    /// did, and returns the error marked disclosed. A homed document raises
    /// its file's write-back condition, which the next faithful render lifts.
    fn disclose_writeback_failure(&self, doc: &EntityUri, e: anyhow::Error) -> anyhow::Error {
        if already_disclosed(&e) {
            return e;
        }
        tracing::error!(
            doc = %doc,
            error = %format!("{e:#}"),
            "[FileSyncController] write-back failed",
        );
        let home = self.doc_home.get(doc).map(|h| h.as_path_buf().clone());
        match (&self.writeback_disclosure, &home) {
            (Some(disclosure), Some(path)) => disclosure
                .writeback_lossy(path, &format!("{} is not written: {e:#}", path.display())),
            (Some(disclosure), None) => {
                disclosure.writeback_degraded(&format!("write-back of {doc} failed: {e:#}"))
            }
            (None, _) => {}
        }
        e.context(AlreadyDisclosed(format!("write-back of {doc} failed")))
    }

    /// Handle a block change notification (from EventBus or Loro).
    ///
    /// Re-renders the affected file and writes if content changed.
    /// Returns `true` if a matching document file was found and re-rendered,
    /// `false` if the doc_id didn't map to any known file.
    pub async fn on_block_changed(
        &mut self,
        doc_id: &EntityUri,
        delta: &BlockDelta,
    ) -> Result<bool> {
        let verdict = self
            .on_block_changed_memoized(doc_id, delta, &mut crate::sync_ports::BlockRowMemo::new())
            .await?;
        self.follow_copies(std::slice::from_ref(delta.block_id()))
            .await?;
        Ok(verdict != BlockChangeVerdict::NeedsBulkPass)
    }

    /// Holon deleted or moved blocks that other files hold copies of
    /// (D229.b). A deleted block ends its copies' relation: the files are
    /// ingested at once and the first brings it back as its own block. A moved
    /// block has a new owner, whose file its release now takes.
    async fn follow_copies(&mut self, ids: &[EntityUri]) -> Result<()> {
        self.end_edited_undone_deletions().await?;
        for id in ids {
            if self.undone_deletions.contains_key(id)
                && self
                    .block_reader
                    .get_block_authoritative(id)
                    .await?
                    .is_none()
            {
                self.end_undone_deletion(id, None);
            }
            if let Some(file) = self.kept_after_delete.get(id).cloned() {
                let still_there = match self.resolve_authoritative_doc(id).await? {
                    Some(doc) => self
                        .owner_file_of(&doc)
                        .await?
                        .is_some_and(|owner_file| CanonicalPath::new(&owner_file) == file),
                    None => false,
                };
                if !still_there {
                    self.forget_kept_after_delete(id);
                }
            }
            let Some(copies) = self.copies.get(id) else {
                continue;
            };
            let owner_doc = copies.owner_doc.clone();
            match self.resolve_authoritative_doc(id).await? {
                None if !copies.owner_deleted => {
                    let mut files = copies.copy_files.clone();
                    files.sort_by(|a, b| a.as_path_buf().cmp(b.as_path_buf()));
                    info!(
                        "[FileSyncController] block {id} was deleted in Holon; {} file(s) hold a \
                         copy of it, and the first brings it back",
                        files.len(),
                    );
                    self.copies
                        .get_mut(id)
                        .expect("present above")
                        .owner_deleted = true;
                    for file in files {
                        let path = file.as_path_buf().clone();
                        let outcome = self.ingest_file(&path).await.with_context(|| {
                            format!(
                                "ingest {} to bring back block {id}, deleted in Holon",
                                path.display()
                            )
                        })?;
                        self.settle_ingest(&file, &outcome).await?;
                        if !matches!(outcome, IngestOutcome::Ingested) {
                            tracing::warn!(
                                file = %path.display(),
                                block_id = %id,
                                ?outcome,
                                "[FileSyncController] the file holding a copy of a block deleted \
                                 in Holon was not ingested; it brings the block back when it is"
                            );
                        }
                    }
                }
                Some(doc) if doc != owner_doc => {
                    let owner_file = self.owner_file_of(&doc).await?;
                    let copies = self.copies.get_mut(id).expect("present above");
                    copies.owner_doc = doc;
                    copies.owner_file = owner_file;
                    self.disclose_copies(id);
                }
                _ => {}
            }
        }
        self.persist_undone_deletions().await
    }

    /// As [`on_block_changed`](Self::on_block_changed), sharing `rows` with the
    /// rest of the burst that owns it.
    #[tracing::instrument(skip(self, delta, rows), name = "org.on_block_changed", fields(doc_id = %doc_id))]
    async fn on_block_changed_memoized(
        &mut self,
        doc_id: &EntityUri,
        delta: &BlockDelta,
        rows: &mut crate::sync_ports::BlockRowMemo,
    ) -> Result<BlockChangeVerdict> {
        // Did this delta actually bring something new? Computed BEFORE the
        // fold, because afterwards the holder already agrees with it.
        //
        // Only the fold-completeness gate's escalation reads this, and only to
        // answer "is a write being BLOCKED, or is this a retry with nothing to
        // write?". A periodic tick that re-delivers a block the holder already
        // holds verbatim is the latter: whatever the gate then refuses to
        // render, no edit is failing to reach disk, so it must not count toward
        // a `WritebackDegraded` banner that says one is.
        let delta_brings_new_content = match delta {
            BlockDelta::Upsert { block, prev } => self
                .holder
                .get(doc_id)
                .and_then(|entry| entry.blocks.get(&block.id))
                .map(|held| held.block != *block || held.prev != *prev)
                .unwrap_or(true),
            BlockDelta::Remove(id) => self
                .holder
                .get(doc_id)
                .is_some_and(|entry| entry.blocks.contains_key(id)),
        };

        // Derived state first: the holder is what everything below renders
        // from, so it must reflect this delta before any path can read it.
        self.apply_block_delta(doc_id, delta);

        match delta {
            BlockDelta::Remove(_) if self.vanished.contains(doc_id) => {
                return Ok(BlockChangeVerdict::Handled);
            }
            BlockDelta::Remove(_) => {}
            BlockDelta::Upsert { .. } => {
                self.vanished.remove(doc_id);
            }
        }

        self.page_identity_preflight(doc_id, delta, rows).await;

        // Write-tier gate. A document ingested from a read-only format is
        // authoritative on disk: the store holds its blocks, but nothing may
        // render over it, and the name-chain path derived below would name a
        // DIFFERENT file (the org extension), so proceeding would mint a
        // second home rather than refuse.
        if !self.home_is_writable(doc_id) {
            if let Some(home) = self.doc_home.get(doc_id) {
                let home = home.as_path_buf().clone();
                self.note_readonly_skip(doc_id, &home, "on_block_changed");
            }
            return Ok(BlockChangeVerdict::NeedsBulkPass);
        }

        let vault_path = match self.doc_id_to_path(doc_id, PathIntent::WriteOwnFile).await {
            Ok(Some(p)) => p,
            Ok(None) => return Ok(BlockChangeVerdict::NeedsBulkPass),
            Err(e) => {
                // §3.1 Finding A / R11: name_chain failed loud (e.g. a
                // prohibited page-under-non-page topology, or an ancestor that
                // names no path segment). Do NOT swallow this into a silent
                // no-op — disclose it, then skip only THIS block's write so the
                // sync loop keeps serving every other document.
                self.disclose_derivation_failure(
                    doc_id,
                    &e,
                    "on_block_changed: this block's edit is NOT written to disk",
                );
                return Ok(BlockChangeVerdict::NeedsBulkPass);
            }
        };
        let path = vault_path.as_path().to_path_buf();
        let canonical = CanonicalPath::new(&path);
        if self.waits_for_its_file(doc_id) {
            info!("[FileSyncController] {doc_id} is written when the user said which file is its");
            return Ok(BlockChangeVerdict::Handled);
        }
        if self.backlog_holds_a_twin_of(doc_id, &path) {
            info!(
                "[FileSyncController] {} waits for the read-only backlog before {} is written: a \
                 pending file of that name may own it",
                doc_id,
                path.display()
            );
            return Ok(BlockChangeVerdict::Handled);
        }

        // Holon moved a block this file holds a copy of into this file's own
        // page: the ingest adopts the copy, merged, before any render.
        let adopts_own_copy = self.holder.get(doc_id).is_some_and(|held| {
            self.copies_held_by(&canonical)
                .iter()
                .any(|id| held.blocks.contains_key(id))
        });
        if adopts_own_copy && self.last_projection.contains_key(&canonical) {
            info!(
                "[FileSyncController] {} adopts its own copy before re-render",
                path.display()
            );
            let _ = self.on_file_changed_unpersisted(&path).await?;
            self.persist_undone_deletions().await?;
            self.sync_base_at(&canonical);
            // The one write inside this fold, and so the memo's one
            // invalidation edge: rows read before it may name a parentage the
            // ingest has just replaced.
            rows.clear();
        }

        // Fold-completeness gate. Deliberately AFTER the adopting ingest
        // above: that ingest writes blocks into the authority which the
        // CDC-fed holder cannot know yet, so a gate reading the authority
        // before it would compare the holder against a pre-ingest snapshot and
        // wave through exactly the render that drops the just-ingested blocks.
        match self
            .holder_fold_is_complete(doc_id, &path, delta_brings_new_content)
            .await?
        {
            FoldVerdict::Complete => {}
            FoldVerdict::Incomplete => return Ok(BlockChangeVerdict::Handled),
            // A stalled fold reuses the bulk pass rather than inventing a
            // second recovery route.
            FoldVerdict::Stalled => return Ok(BlockChangeVerdict::NeedsBulkPass),
        }

        #[cfg(feature = "crash-injection")]
        crate::crash_injection::render_reached(&path).await;
        let rendered = self.render_doc_from_holder(doc_id, &path).await?;
        // Only an image block's upsert pays for the second full read that
        // `materialize_images` makes.
        let images = matches!(delta, BlockDelta::Upsert { block, .. } if block.is_image_block());
        self.owe_render(doc_id, &canonical, rendered, images);
        self.drive_writeback_net().await?;
        self.catch_up_failure(doc_id, &path)?;
        if matches!(self.ingest_results.get(doc_id), Some(Err(e)) if is_read_only_failure(e)) {
            let failed = self.ingest_results.remove(doc_id).expect("matched above");
            let disclosed = AlreadyDisclosed(format!("write-back of {doc_id} not landed"));
            return Err(failed.expect_err("matched above").context(disclosed));
        }
        Ok(BlockChangeVerdict::Handled)
    }

    /// Fold one homed diff into `doc`'s holder entry.
    ///
    /// Pure derived-state maintenance — no I/O, and no decision about WHEN to
    /// re-read a document: the combinator already made that one. A `Remove` is
    /// remembered until this document's next successful write-back, which is
    /// what grounds it for the removal guard.
    pub fn apply_block_delta(&mut self, doc: &EntityUri, delta: &BlockDelta) {
        let entry = self.holder.entry(doc.clone()).or_default();
        match delta {
            BlockDelta::Upsert { block, prev } => {
                if block.id == *doc {
                    entry.root_removed = false;
                }
                entry.blocks.insert(
                    block.id.clone(),
                    HeldBlock {
                        block: block.clone(),
                        prev: prev.clone(),
                    },
                );
                // A block landing back in the document it was retracted from
                // was never lost, so it needs no sanction. Keeping the tightest
                // possible sanctioned set is what makes the guard strict.
                if let Some(pending) = self.pending_removals.get_mut(doc) {
                    pending.remove(block.id.as_str());
                }
            }
            BlockDelta::Remove(id) => {
                if id == doc {
                    entry.root_removed = true;
                }
                entry.blocks.remove(id);
                self.pending_removals
                    .entry(doc.clone())
                    .or_default()
                    .insert(id.as_str().to_string());
            }
        }
    }

    /// Drop every document's derived membership.
    ///
    /// The supervisor's `Reset`: the stream that produced this state is gone
    /// and a complete re-seed follows on the next incarnation. Boot and restart
    /// take the same path — there is no recovery-only branch. Un-written
    /// retractions are dropped with it: a sanction the new incarnation cannot
    /// re-derive must not survive to authorise a deletion it never saw.
    pub fn reset_holder(&mut self) {
        self.holder.clear();
        self.pending_removals.clear();
        // A skip run describes a holder that no longer exists. Carrying it
        // across the re-seed would escalate documents whose only crime is
        // being folded again from scratch.
        self.gate_skips.clear();
        // The read-only skip is disclosed once per file per incarnation. The
        // new incarnation re-derives its tracked set from scratch, so its
        // first skip of each file is loud again.
        self.readonly_rerender_skipped.clear();
    }

    /// Seed `doc`'s holder entry from the authoritative doc-scoped read.
    ///
    /// The feed-less cold start. **Production never calls this**: a fresh
    /// `home_by` subscription opens with `MapDiff::Replace` and fans out one
    /// `Upsert` per block, so the holder seeds itself at boot and at every
    /// supervisor restart. Drivers that own no block feed — the controller's
    /// own tests — need the same starting point, and `get_blocks` already
    /// supplies it: its `ORDER BY sort_key, id` is a global sort over
    /// per-sibling-group fractional indices, so the sequence WITHIN one parent
    /// is the authoritative sibling order and `prev` is simply each block's
    /// predecessor in its own parent group. One read, no extra round-trips.
    pub async fn seed_holder_from_authority(&mut self, doc: &EntityUri) -> Result<()> {
        let blocks = self.block_reader.get_blocks(doc).await?;
        let mut last_in_parent: HashMap<EntityUri, EntityUri> = HashMap::new();
        let mut entry = DocOrder::default();
        for block in blocks {
            let prev = last_in_parent.insert(block.parent_id.clone(), block.id.clone());
            entry
                .blocks
                .insert(block.id.clone(), HeldBlock { block, prev });
        }
        self.holder.insert(doc.clone(), entry);
        self.pending_removals.remove(doc);
        Ok(())
    }

    /// Fold-completeness gate: does `doc`'s holder have the same SHAPE — the
    /// same `(id, parent)` pairs — as the authority? Renders are allowed only
    /// when it does.
    ///
    /// The holder folds a feed that lags its authority one member at a time, so
    /// the render triggered by the first diff of a burst sees a partial
    /// document — in the measured case a root-only holder, which projects an
    /// EMPTY file over a populated one. Equality (not merely "nothing
    /// missing") is the condition because the other direction matters too: a
    /// holder still holding a block the authority has dropped would re-write
    /// that block to disk after the user deleted it.
    ///
    /// PAIRS, not ids: membership equality is not completeness. A holder can
    /// hold exactly the right ids while one member still carries its PRE-MOVE
    /// parent — that member is then unreachable from the document root,
    /// `document_order` excludes it, and the removal guard vetoes a block that
    /// genuinely belongs to the file. That was 55% of runs on one keystone
    /// case; the parent is what makes "the fold finished" checkable.
    ///
    /// Skipping cannot cost liveness. Whichever event resolves the difference —
    /// the missing member's `Upsert`, the extra member's `Remove` — is already
    /// in flight and is itself a render trigger, so the document renders once
    /// its fold settles instead of once per intermediate state.
    ///
    /// Children-only on both sides: `get_blocks` never returns the document
    /// root, while `home_by` homes a page to its own document, so the root is
    /// excluded from the holder side to compare like with like.
    ///
    /// `delta_brings_new_content` says whether the trigger carried something
    /// the holder did not already have. It gates ESCALATION only, never the
    /// skip: the banner this can raise says "edits are not reaching disk",
    /// and that sentence is only true when an edit actually arrived and was
    /// refused.
    async fn holder_fold_is_complete(
        &mut self,
        doc: &EntityUri,
        path: &Path,
        delta_brings_new_content: bool,
    ) -> Result<FoldVerdict> {
        let authority: HashSet<(String, String)> = self
            .block_reader
            .doc_block_topology(doc)
            .await?
            .into_iter()
            .map(|(id, parent)| (id.as_str().to_string(), parent.as_str().to_string()))
            .collect();
        let held: HashSet<(String, String)> = self
            .holder
            .get(doc)
            .map(|entry| {
                entry
                    .blocks
                    .iter()
                    .filter(|(id, _)| *id != doc)
                    .map(|(id, held)| {
                        (
                            id.as_str().to_string(),
                            held.block.parent_id.as_str().to_string(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();

        if held == authority {
            // A childless document is equal on both sides (∅ == ∅) and renders
            // its header-only file — the gate must not mistake "nothing to
            // render" for "not ready".
            self.gate_skips.remove(doc);
            return Ok(FoldVerdict::Complete);
        }

        // Reported as `id@parent` so the reader can tell the two shapes of
        // disagreement apart at a glance: an id appearing once is a membership
        // difference, an id appearing TWICE with different parents is the
        // stale-parent case that motivated comparing pairs at all.
        let mut differing: Vec<String> = held
            .symmetric_difference(&authority)
            .map(|(id, parent)| format!("{id}@{parent}"))
            .collect();
        differing.sort_unstable();
        let difference = differing.join(",");
        let differing_ids: HashSet<&str> = held
            .symmetric_difference(&authority)
            .map(|(id, _)| id.as_str())
            .collect();

        // Ids whose own path derivation already failed loud are NOT evidence of
        // a stalled fold: they are permanently unrenderable for a reason that
        // has its own single disclosure (an untitled page names no path
        // segment). No fold will ever resolve them, so counting them would turn
        // a correctly-disclosed benign condition into a degraded-write-back
        // banner that repeats every tick.
        let unexplained = {
            let disclosed = self
                .failure_disclosed
                .lock()
                .expect("failure_disclosed poisoned");
            differing_ids
                .iter()
                .filter(|id| !disclosed.iter().any(|(entity, _)| entity.as_str() == **id))
                .count()
        };

        let entry = self
            .gate_skips
            .entry(doc.clone())
            .or_insert_with(|| GateSkipState {
                difference: difference.clone(),
                consecutive: 0,
                consecutive_any: 0,
                warned: false,
                escalated: false,
                resync_requested: false,
            });
        // Counting is deliberately narrow — see the two guards' comments above
        // and on `delta_brings_new_content`. A run only accumulates while the
        // SAME unexplained difference keeps blocking genuinely new content.
        if entry.difference == difference {
            entry.consecutive_any += 1;
            if delta_brings_new_content && unexplained > 0 {
                entry.consecutive += 1;
            }
        } else {
            entry.difference = difference.clone();
            entry.consecutive_any = 1;
            entry.consecutive = u32::from(delta_brings_new_content && unexplained > 0);
            entry.resync_requested = false;
            // A difference that CHANGED never converged, so the previous
            // banner — which names its own difference — no longer describes
            // what is blocking disk. `warned` stays latched: it suppresses a
            // per-skip WARN storm and carries no such detail.
            entry.escalated = false;
        }

        if !entry.warned {
            entry.warned = true;
            tracing::warn!(
                doc = %doc,
                %difference,
                held = held.len(),
                authority = authority.len(),
                "[FileSyncController] write-back SKIPPED: the holder's membership does not match \
                 the authority's, so this render would project a partially-folded document over \
                 disk. The diff that resolves it is already in flight and will re-trigger the \
                 render. (Further skips of this document log at debug until it settles.)"
            );
        } else {
            tracing::debug!(doc = %doc, %difference, "[FileSyncController] write-back skipped again");
        }

        if entry.consecutive >= GATE_SKIPS_BEFORE_DEGRADED && !entry.escalated {
            entry.escalated = true;
            let detail = format!(
                "org write-back for {doc} is stalled: its holder has shown the SAME unresolved \
                 difference from the authority ({difference}) across \
                 {GATE_SKIPS_BEFORE_DEGRADED} consecutive edits it could not write, so the fold \
                 has stopped converging (a dropped CDC row is the known cause). Edits to this \
                 document reach Loro and SQL but STOP REACHING DISK."
            );
            tracing::error!(doc = %doc, %difference, "[FileSyncController] {detail}");
            if let Some(disclosure) = &self.writeback_disclosure {
                disclosure.writeback_stalled(path, &detail);
            }
            self.fold_stalls.insert(doc.clone());
        }

        // The fold has stopped moving. Every event since the difference last
        // changed found the holder in the identical shape, so no diff is in
        // flight to resolve it and waiting longer just keeps disk stale. Hand
        // the document to the recovery pass, which renders from the AUTHORITY
        // rather than the holder and therefore does not need the fold at all.
        if entry.consecutive_any >= GATE_SKIPS_BEFORE_AUTHORITY_RESYNC && !entry.resync_requested {
            entry.resync_requested = true;
            tracing::warn!(
                doc = %doc,
                %difference,
                "[FileSyncController] the holder for this document has stopped converging —                  re-syncing it from the authority instead of waiting for a fold that is no                  longer in flight."
            );
            return Ok(FoldVerdict::Stalled);
        }
        Ok(FoldVerdict::Incomplete)
    }

    /// Render `doc_id` from its holder entry, in document order. A held page
    /// root supplies the header: the page registry is fed apart from the
    /// holder and can lag it, and without the root the render drops `#+ID:`.
    async fn render_doc_from_holder(&self, doc_id: &EntityUri, path: &Path) -> Result<String> {
        let held = self.holder.get(doc_id).ok_or_else(|| {
            anyhow::anyhow!(
                "render_doc_from_holder: no holder entry for {doc_id}. The write-back holder is \
                 seeded by the block feed's initial snapshot, so an unseeded document here means \
                 either the feed never delivered it or a supervisor Reset was not followed by a \
                 re-seed — rendering it now would write a document with no blocks."
            )
        })?;
        let blocks = held.document_order(doc_id);
        if let Some(root) = held.blocks.get(doc_id).filter(|root| root.block.is_page()) {
            return self.disclose_render(
                path,
                self.renderer
                    .render_document_block(&root.block, &blocks, path)
                    .await,
            );
        }
        // A retracted root is still held by the authority; a deleted one is
        // not, and the registry can still list it.
        if held.root_removed
            && self
                .block_reader
                .get_block_authoritative(doc_id)
                .await?
                .is_none()
        {
            return self
                .disclose_render(path, self.renderer.render_body(doc_id, path, &blocks).await);
        }
        self.render_doc_blocks(doc_id, path, &blocks).await
    }

    /// Poll all tracked files for pending external changes that the file
    /// watcher may have missed (FSEvents on macOS can coalesce or drop
    /// events under load). For each file whose disk content differs from
    /// `last_projection`, call `on_file_changed` to ingest the edit.
    ///
    /// Called from a periodic timer in the DI sync loop as a backstop for
    /// notify-driven delivery. Returns the number of files that were
    /// ingested (0 if everything was already in sync).
    #[tracing::instrument(skip(self), name = "org.poll_external_changes")]
    pub async fn poll_external_changes(&mut self) -> Result<usize> {
        let mut ingested = self.poll_tracked_files().await?;
        ingested += self.poll_new_files().await?;
        Ok(ingested)
    }

    /// Phase A: re-check every path we already track for modifications or
    /// deletions. A `(mtime, size)` signature skips unchanged files without a
    /// read; the write-back net skips a changed stamp over unchanged bytes.
    #[tracing::instrument(skip(self), name = "org.poll_tracked_files")]
    pub async fn poll_tracked_files(&mut self) -> Result<usize> {
        let mut ingested = 0;
        let keys: Vec<(CanonicalPath, PathBuf)> = self
            .last_projection
            .keys()
            .map(|k| (k.clone(), (**k).to_path_buf()))
            .collect();

        for (canonical, path) in keys {
            // Cheap dirty check: stat() the file and compare (mtime, size)
            // against the cached signature. Avoids the per-tick full-file
            // read_to_string for every tracked org file (~38 files at 10Hz
            // dominated idle CPU before this).
            let meta = match self.fs.metadata(&path).await {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Backstop for a deletion the event watcher missed: a
                    // tracked file vanished — cascade-delete its document
                    // (also drops the path from `last_projection`, so the
                    // next poll no longer visits it).
                    self.on_file_deleted(&path, &canonical).await?;
                    ingested += 1;
                    continue;
                }
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("[poll_external_changes] Cannot stat {}", path.display())
                    });
                }
            };
            let sig = (meta.modified, meta.len);
            if self.disk_signatures.get(&canonical) == Some(&sig) {
                continue;
            }

            // Stamp signature *before* the read so the next poll skips this
            // path; the net reads it and ingests only bytes that left the base.
            self.disk_signatures.insert(canonical.clone(), sig);
            match self.on_file_changed(&path).await {
                Ok(_) => {}
                // Disclosed by the ingest; the rest of the pass still runs.
                Err(e) if e.downcast_ref::<AdapterRefusal>().is_some() => {}
                Err(e) => return Err(e),
            }
            ingested += 1;
        }
        // A catch-up waiting out its retry backoff runs on this tick.
        self.drive_writeback_net().await?;
        Ok(ingested)
    }

    /// Phase B: walk the tree and discover NEW files (paths not yet in
    /// `last_projection`). Backstops `notify`'s recursive watcher during its
    /// unarmed window on macOS (`notify::watch(dir, Recursive)` can take 9+s
    /// to register, leaving files created during that window invisible).
    ///
    /// Each call rebuilds `ignore::WalkBuilder` (gitignore regex DFAs), which
    /// is non-trivial — call sites should tick this much less often than the
    /// cheap `poll_tracked_files` path.
    #[tracing::instrument(skip(self), name = "org.poll_new_files")]
    pub async fn poll_new_files(&mut self) -> Result<usize> {
        let mut ingested = 0;
        let root_dir = self.root_dir.clone();
        let mut scanned =
            self.fs.scan_directory(&root_dir).await.with_context(|| {
                format!("[poll_new_files] scan of {} failed", root_dir.display())
            })?;
        // Keep only files this controller's format adapter handles, so a vault
        // hosting more than one format doesn't ingest foreign extensions.
        scanned.files.retain(|p| self.formats.handles(p));
        for path in scanned.files {
            let canonical = CanonicalPath::new(&path);
            // A backlog file is the watch loop's to ingest, one per pass.
            if self.last_projection.contains_key(&canonical)
                || self.backlog_pending.contains(&canonical)
            {
                continue;
            }

            // (mtime, size) signature — the ingest-quarantine key. A new file
            // whose ingest failed is quarantined AT this signature; it is
            // re-attempted only when the signature changes (the user editing
            // the file to fix it). Reused as the fault-containment key below.
            let sig = match self.fs.metadata(&path).await {
                Ok(m) => (m.modified, m.len),
                // Vanished between the scan and this stat (TOCTOU): nothing to
                // ingest. A later discovery tick re-observes it if it
                // reappears.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("[poll_new_files] Cannot stat {}", path.display())
                    });
                }
            };

            // A skip we already reported loudly once still stands: don't
            // re-attempt or re-log at ERROR, so one broken or refused file does
            // not storm the log every discovery tick (mirrors the write-back
            // quarantine's once-per-episode disclosure). Whether it still
            // stands takes the stat above plus, for a refusal, one stat of the
            // CLAIMANT — never a read of this file.
            let recorded = self.ingest_quarantine.get(&canonical).cloned();
            if let Some(skip) = recorded {
                let stands = skip.sig == sig
                    && match &skip.claimed_id {
                        Some(id) => self.claimant_still_holds(id, &path, &canonical).await,
                        None => true,
                    };
                if stands {
                    tracing::debug!(
                        path = %path.display(),
                        "[poll_new_files] skipping ingest-quarantined new file (nothing has \
                         changed since its failure was reported); re-attempted when its content \
                         changes, or when the file claiming its `#+ID:` leaves disk",
                    );
                    continue;
                }
                // The file was edited, or the claimant that beat it is gone.
                // Either way this is a fresh decision, and its faults are the
                // user's to see again — re-arm the once-per-file identity
                // disclosures so a still-broken file is reported loudly rather
                // than at DEBUG.
                self.duplicate_id_disclosed.retain(|(p, _)| p != &canonical);
            }

            info!(
                "[FileSyncController] poll_new_files: discovered new file {}",
                path.display()
            );

            // PER-FILE CONTAINMENT (Inc 3b). One poisoned org file must NOT
            // abort the whole discovery walk: propagating the `?` here left
            // every later healthy file un-ingested, and the next tick re-hit
            // the same poison first, so healthy files were NEVER ingested while
            // the poison persisted. Instead: on failure log ONE loud,
            // chain-rich error (Fail Loud, fall back VISIBLY), quarantine the
            // file at its current signature, and CONTINUE so healthy files
            // still ingest.
            match self.on_file_changed(&path).await {
                Ok(IngestOutcome::Ingested) => {
                    if self.ingest_quarantine.remove(&canonical).is_some() {
                        info!(
                            "[FileSyncController] poll_new_files: ingest quarantine CLEARED for {} \
                             (re-ingest succeeded)",
                            path.display()
                        );
                    }
                    ingested += 1;
                }
                // A refusal leaves the file untracked, so without an entry here
                // the walk would rediscover, re-read and re-parse it on every
                // tick forever. It was already disclosed at its refusal site;
                // record it with the id that beat it — the skip lifts when this
                // file changes OR when that claimant leaves disk.
                Ok(IngestOutcome::RefusedWhileClaimed(claimed_id)) => {
                    self.ingest_quarantine.insert(
                        canonical.clone(),
                        IngestSkip {
                            sig,
                            claimed_id: Some(claimed_id),
                        },
                    );
                }
                // Same reason as a refusal: the file stays untracked, so
                // without an entry the walk re-reads it every tick. The bytes
                // of the save in flight change the signature, which lifts it.
                Ok(IngestOutcome::RefusedEmptyFile) => {
                    self.ingest_quarantine.insert(
                        canonical.clone(),
                        IngestSkip {
                            sig,
                            claimed_id: None,
                        },
                    );
                }
                // No entry: the stat that failed is the next tick's question.
                Ok(IngestOutcome::UnsettledIdentity) => {}
                Ok(IngestOutcome::WaitsForScan) => {
                    unreachable!("a file waits only during the initial scan")
                }
                Err(e) => {
                    self.ingest_quarantine.insert(
                        canonical.clone(),
                        IngestSkip {
                            sig,
                            claimed_id: None,
                        },
                    );
                    match e.downcast_ref::<AdapterRefusal>() {
                        Some(refusal) => tracing::warn!(
                            path = %path.display(),
                            "[FileSyncController] poll_new_files: refused by the {} adapter: {:#}; \
                             disclosed as a condition. The discovery walk skips it until its \
                             content changes.",
                            refusal.format,
                            refusal.reason,
                        ),
                        None => tracing::error!(
                            path = %path.display(),
                            error = %format!("{e:#}"),
                            "[FileSyncController] poll_new_files: CONTAINED a failed ingest -- \
                             this file is QUARANTINED from re-ingest until its content changes; \
                             the discovery walk CONTINUES so healthy files still ingest. Fix the \
                             file to un-quarantine it. (on_file_changed also write-back-quarantined \
                             it.)",
                        ),
                    }
                }
            }
        }
        Ok(ingested)
    }

    /// Re-render all tracked files (used for events where the doc_id is
    /// unknown, e.g. block.deleted, block.fields_changed).
    ///
    /// ADR 0025: this is a RECOVERY path — state-driven by nature (like a
    /// reseed). The `sanctioned_removals` parameter exists so a caller CAN
    /// ground a deletion here, but the only production caller (`di.rs`'s
    /// debounced bulk re-render) passes an EMPTY set: every removal it could
    /// ground is already routed to the owning doc as an `on_block_changed`
    /// `Remove`. So in practice absences here are grounded only by the
    /// sibling-file union (a de-inlined child page), and anything else
    /// vetoes + quarantines that one file (see `veto_ungrounded_removals`).
    ///
    /// Known consequence, deliberate under the fail-loud ruling: a shrink this
    /// path cannot explain — a sanction spent by a render whose write was
    /// TOCTOU-skipped, or a matview-lag race — now yields a DISCLOSED
    /// quarantine instead of a silent pass. That quarantine is sticky: it
    /// clears only on a fully-successful ingest, i.e. a real disk change.
    pub async fn re_render_all_tracked(
        &mut self,
        sanctioned_removals: &HashSet<String>,
    ) -> Result<()> {
        let keys: Vec<CanonicalPath> = self.last_projection.keys().cloned().collect();

        for canonical in keys {
            let path: PathBuf = (*canonical).to_path_buf();
            // If disk content differs from last_projection, ingest the pending
            // external change first so the re-render includes both the block
            // event and external edit.
            let mut basis = self.fs.read_stamped(&path).await.with_context(|| {
                format!("[re_render_all_tracked] Cannot read {}", path.display())
            })?;
            let Some(mut disk_content) = basis.content.clone() else {
                debug!("[re_render_all_tracked] File deleted: {}", path.display(),);
                continue;
            };
            let last = self
                .last_projection
                .get(&canonical)
                .map(|s| s.as_str())
                .unwrap_or("");
            if disk_content != last {
                info!(
                    "[FileSyncController] Processing pending external change for {} before \
                     re-render",
                    path.display()
                );
                if let Err(e) = self.on_file_changed(&path).await {
                    // A refusal is disclosed by the ingest itself.
                    if e.downcast_ref::<AdapterRefusal>().is_none() {
                        self.disclose_batch_read_failure(&path, &e, "re_render_all_tracked");
                    }
                    continue;
                }
                // The ingest may have written the file, and the write-back and
                // its removal guard must compare against the bytes it would
                // replace.
                basis = read_basis(&self.fs, &path).await?;
                let Some(content) = basis.content.clone() else {
                    debug!("[re_render_all_tracked] File deleted: {}", path.display(),);
                    continue;
                };
                disk_content = content;
            }

            // A read-only-tier format is not a re-render candidate: its file is
            // authoritative input. The tier question belongs to the caller, so
            // the write-tier gate below is never asked about a healthy file.
            // The pending external change above still ingests — that leg reads
            // the file.
            if self.adapter(&path)?.write_tier() == WriteTier::ReadOnly {
                if self.readonly_rerender_skipped.insert(canonical.clone()) {
                    tracing::info!(
                        path = %path.display(),
                        format = self.adapter(&path)?.format_name(),
                        "[re_render_all_tracked] not a re-render candidate — its format is \
                         read-only (authoritative input only). Edits reach the store and the UI, \
                         never this file. (Logged once per file.)",
                    );
                }
                continue;
            }

            // Resolve path → doc_id
            let rel_path = path.strip_prefix(&self.root_dir).with_context(|| {
                format!(
                    "[re_render_all_tracked] {} not under root_dir {}",
                    path.display(),
                    self.root_dir.display(),
                )
            })?;
            // Resolve the document by its authoritative `#+ID` first.
            // Name-chain resolution (below) is ambiguous when a same-named
            // subdirectory has minted a placeholder page with the file's title,
            // so it can pick the wrong page and re-mint the file's `#+ID` on
            // write-back (data loss). The disk bytes carry the id, so prefer it
            // whenever present.
            let declared = match self.adapter(&path)?.doc_id_from_content(&disk_content) {
                Ok(declared) => {
                    self.clear_failure(&batch_file_key(&path), BATCH_READ_SITE);
                    declared
                }
                Err(e) => {
                    self.disclose_batch_read_failure(&path, &e, "re_render_all_tracked");
                    continue;
                }
            };
            let doc = match declared {
                Some(id) => match self.doc_manager.get_by_id(&id).await {
                    Ok(Some(doc)) => Some(doc.id),
                    // Without an alias, only the home record still names a
                    // deleted page's file; its empty render removes it.
                    Ok(None) if self.is_deleted_page_homed_at(&id, &canonical).await? => Some(id),
                    Ok(None) => None,
                    Err(e) => {
                        warn!(
                            "[re_render_all_tracked] get_by_id({id}) failed for {}: {} — skipping",
                            path.display(),
                            e
                        );
                        continue;
                    }
                },
                None => None,
            };
            let segments = path_to_name_chain(rel_path);
            let segment_refs: Vec<&str> = segments.iter().map(|s| s.as_str()).collect();
            let doc = match doc {
                Some(doc) => doc,
                None => match self.doc_manager.find_by_name_chain(&segment_refs).await {
                    Ok(Some(doc)) => doc.id,
                    Ok(None) => {
                        // Path was tracked but no document entity exists (e.g.
                        // empty file was registered before the skip-empty
                        // guard). Downgraded to debug: re_render_all_tracked is
                        // now debounced and runs on every burst, so warn-level
                        // would flood the log on every initial scan.
                        debug!(
                            "[re_render_all_tracked] No document found for path {} (segments: \
                             {:?}) — skipping",
                            path.display(),
                            segment_refs
                        );
                        continue;
                    }
                    Err(e) => {
                        warn!(
                            "[re_render_all_tracked] Doc lookup error for {}: {} — skipping",
                            path.display(),
                            e
                        );
                        continue;
                    }
                },
            };

            let rendered = match self.render_file_by_doc_id(&doc, &path).await {
                Ok(rendered) => {
                    self.clear_failure(&doc, BATCH_RENDER_SITE);
                    rendered
                }
                Err(e) => {
                    self.disclose_batch_render_failure(&doc, &path, &e, "re_render_all_tracked");
                    continue;
                }
            };

            self.pending_removals
                .entry(doc.clone())
                .or_default()
                .extend(sanctioned_removals.iter().cloned());
            self.owe_render(&doc, &canonical, rendered, true);
        }
        self.drive_writeback_net().await
    }

    /// Whether `doc` is gone from the store while `canonical` is still its
    /// recorded home.
    async fn is_deleted_page_homed_at(
        &self,
        doc: &EntityUri,
        canonical: &CanonicalPath,
    ) -> Result<bool> {
        if self.doc_home.get(doc) != Some(canonical) {
            return Ok(false);
        }
        let held = self
            .block_reader
            .get_block_authoritative(doc)
            .await
            .with_context(|| format!("[re_render_all_tracked] reading {doc}"))?;
        Ok(held.is_none())
    }

    /// Build a page's `/`-joined title chain reading ONLY the authoritative
    /// block store (`block_raw` + `block_tags`) via `block_reader`, so it works
    /// for a page the documents registry (the lagging `WHERE tag='Page'`
    /// matview behind `DocumentManager::name_chain`) has NOT caught up to
    /// yet — e.g. a page a rule or `convert_block_to_page` just minted.
    /// Mirrors `DocumentManager::name_chain`'s page-boundary + fail-loud
    /// rules: a non-page STARTING block owns no file (empty chain); a
    /// non-page ANCESTOR of a real page is prohibited (interim ruling
    /// 2026-07-13) and fails loud.
    async fn authoritative_name_chain(&self, page_id: &EntityUri) -> Result<Vec<String>> {
        let mut chain: Vec<String> = Vec::new();
        let mut current = page_id.clone();
        let mut is_self = true;
        let mut guard = 0usize;
        // The nearest page-ancestor already folded into `chain` (self
        // included): the top of the page-chain walked so far. Used to resolve a
        // file-owning subtree root when the walk reaches a non-page ancestor.
        let mut subtree_root_page: Option<EntityUri> = None;
        loop {
            if current == EntityUri::no_parent() || current.is_sentinel() {
                break;
            }
            guard += 1;
            if guard > 1024 {
                anyhow::bail!(
                    "authoritative_name_chain({page_id}): parent chain too deep (cycle?)"
                );
            }
            let block = match self.block_reader.get_block_authoritative(&current).await? {
                Some(b) => b,
                None if is_self => return Ok(Vec::new()),
                None => anyhow::bail!(
                    "authoritative_name_chain({page_id}): ancestor '{current}' of a page is absent \
                     from the block store — a page's structural ancestors must themselves all be \
                     pages (interim ruling 2026-07-13)"
                ),
            };
            if block.is_page() {
                let title = block.title();
                if title.is_empty() {
                    anyhow::bail!(
                        "authoritative_name_chain({page_id}): page '{current}' has an EMPTY title \
                         and so contributes no path segment — no page file can be named for it \
                         inside the vault root (an empty segment escapes it)"
                    );
                }
                chain.push(title);
                subtree_root_page = Some(current.clone());
            } else if !is_self {
                // Non-page ancestor. A page directly under a non-page is
                // normally prohibited (interim ruling 2026-07-13) — EXCEPT when
                // the page subtree already walked is rooted at a page that OWNS
                // its own on-disk file whose doc-root was ingested under a
                // synthetic (empty) document-root sentinel rather than a
                // page-chain (e.g. a subdir journal date file
                // `Journals/<date>.org`). That root page is file-resolvable via
                // the alias registry, so a runtime page minted beneath it —
                // e.g. `convert_block_to_page`'s new page — must nest under
                // that file, not error out and vanish from disk (job 72446a9c).
                // Resolve the subtree-root page's own path and prepend its
                // ancestor segments; only bail when the root page
                // owns no resolvable file either.
                let root_page = subtree_root_page
                    .as_ref()
                    .expect("a non-self walk has folded in >=1 page");
                match self
                    .doc_id_to_path(root_page, PathIntent::LookupResidence)
                    .await?
                {
                    Some(path) => {
                        let path = path.into_path_buf();
                        let rel = path.strip_prefix(&self.root_dir).unwrap_or(&path);
                        let mut segs = path_to_name_chain(rel);
                        // The root page's own title is already in `chain`; keep
                        // only its ancestor segments as the prefix.
                        segs.pop();
                        for seg in segs.into_iter().rev() {
                            chain.push(seg);
                        }
                        break;
                    }
                    None => anyhow::bail!(
                        "authoritative_name_chain({page_id}): non-page ancestor '{current}' while \
                         walking to root and subtree-root page '{root_page}' owns no resolvable \
                         file — a page's name-chain cannot be derived through a non-page ancestor, \
                         so pages may nest only under pages (deliberate contract, ruled 2026-08-09; \
                         see docs/Architecture/Model.md 'Page identity'). To fix: tag the ancestor \
                         heading '{current}' with `:Page:`, or unnest this page so it sits directly \
                         under a page (or the vault root)."
                    ),
                }
            } else {
                // Starting block is not a page — it owns no file.
                return Ok(Vec::new());
            }
            is_self = false;
            current = block.parent_id.clone();
        }
        chain.reverse();
        Ok(chain)
    }

    /// Fork B / LogSeq-parity daily-note ruling (2026-07-19): ensure a page
    /// owns its identity file on disk even when CHILDLESS.
    /// `inv-every-page-has-its-own- file` is UNCONDITIONAL — a page's file
    /// existence must never depend on it having children. A runtime-created
    /// page (a rule-minted journal date, or `convert_block_to_page` on a
    /// childless block) otherwise stays FILELESS: the reactive re-render
    /// resolves the page's path + doc-root header through the documents
    /// registry (a `WHERE tag='Page'` matview), which LAGS the
    /// authoritative `block_raw` write, so `doc_id_to_path`/`render_doc_blocks`
    /// see nothing and skip it — and no later CDC event re-fires the page. Here
    /// we resolve BOTH the path (`authoritative_name_chain`) and the
    /// `#+ID:` header (rendered from the page's authoritative doc-root
    /// block) from the block store, bypassing the registry lag entirely.
    /// Idempotent: a page that already owns a file (tracked in
    /// `last_projection` or present on disk) is skipped, so this is safe to
    /// fire on every page upsert.
    async fn materialize_page_identity_file(&mut self, page_id: &EntityUri) -> Result<()> {
        let Some(page_block) = self.block_reader.get_block_authoritative(page_id).await? else {
            return Ok(());
        };
        if !page_block.is_page() {
            return Ok(());
        }
        let chain = self.authoritative_name_chain(page_id).await?;
        if chain.is_empty() {
            return Ok(());
        }
        let vault_path = VaultPath::page_file_from_name_chain(&self.root_dir, &chain)
            .with_context(|| format!("materialize_page_identity_file({page_id})"))?;
        let path = vault_path.as_path().to_path_buf();
        if self.backlog_holds_a_twin_of(page_id, &path) {
            return Ok(());
        }
        let canonical = CanonicalPath::new(&path);
        let retitled = self
            .followed_chains
            .get(page_id)
            .is_some_and(|followed| *followed != chain);
        if !retitled {
            self.followed_chains.insert(page_id.clone(), chain.clone());
            if self.home_spells_title_differently(page_id, &chain, &canonical) {
                return Ok(());
            }
        }
        // D3 / identity plan §5: a page RENAME changes its authoritative title,
        // so its file moves from `<old-title>.org` to this `<new-title>.org`.
        // Capture the page's PREVIOUS on-disk home (the alias registry is
        // rewritten to the new path below) so the now-orphaned old file can be
        // removed after the new one is written — otherwise the page is
        // DOUBLE-HOMED across two files (inv-every-page-has-its-own-file).
        // The removal's own delete event lands in `on_file_deleted` AFTER the
        // `forget_file_state` below dropped this path's `last_projection`, so
        // identity there falls to `find_by_name_chain` on the now-vacated OLD
        // chain; the ordinary outcome is a miss and the "no document entity"
        // early return.
        // These paths feed an `fs.remove` below, so they are proven contained
        // on the way in — a rename cleanup that DELETES outside the vault is
        // the same escape class as a write that does, and neither source is any
        // more trusted than the one `doc_id_to_path` checks.
        let prior_paths = self.prior_page_homes(page_id).await?;
        // Already ours (we wrote it) — nothing to do.
        if self.last_projection.contains_key(&canonical) {
            return Ok(());
        }
        // Already on disk (ingested / materialized elsewhere) — do not clobber.
        let basis = read_basis(&self.fs, &path).await?;
        if basis.content.as_ref().is_some_and(|c| !c.is_empty()) {
            return Ok(());
        }
        // Render the page's own doc: the `#+ID:` header (from the authoritative
        // doc-root block) + any children the page already has.
        // `render_document` emits `#+ID: <id>` for a block-scheme doc-root, so
        // a childless page renders NON-empty — its identity file exists.
        let children = self.block_reader.get_blocks(page_id).await?;
        let rendered = self.disclose_render(
            &path,
            self.renderer
                .render_document_block(&page_block, &children, &path)
                .await,
        )?;
        if rendered.trim().is_empty() {
            return Ok(());
        }
        // Copy-on-write: keep a virtual seed layout doc off disk (disk is empty
        // here — checked above). During boot this records the pristine asset
        // render; a post-boot user edit (render diverges) falls through and
        // materializes the file.
        if self.gate_virtual_seed_write(page_id, &canonical, &rendered, false) {
            return Ok(());
        }
        if self
            .write_back_or_skip_readonly(page_id, &vault_path, &basis, &rendered, true)
            .await?
            != ProjectionWrite::Written
        {
            return Ok(());
        }
        self.run_post_write_hook(&path);
        // Remove the orphaned old files left by a page rename (see
        // `prior_paths`). Each removal is gated on a fresh OWNERSHIP proof: a
        // stale home record says where the page USED to live, never who owns
        // those bytes now.
        for prior_vault in prior_paths {
            let prior = prior_vault.as_path();
            let prior_canonical = CanonicalPath::new(prior);
            if prior_canonical == canonical || !self.fs.exists(prior) {
                continue;
            }
            match self
                .stale_home_ownership(page_id, prior, &prior_canonical)
                .await?
            {
                StaleHomeOwner::Refused(reason) => {
                    tracing::warn!(
                        page_id = %page_id,
                        stale_home = %prior.display(),
                        new_home = %path.display(),
                        "[FileSyncController] REFUSED to remove the page's stale home: {reason}. \
                         The page stays DOUBLE-HOMED (inv-every-page-has-its-own-file) until the \
                         watcher re-ingests that file — deleting bytes this page does not own \
                         would destroy someone else's document.",
                    );
                    continue;
                }
                proven => {
                    self.end_base(&prior_canonical).await?;
                    self.fs.remove(prior).await.map_err(|e| {
                        anyhow::anyhow!(
                            "materialize_page_identity_file({page_id}): removing orphaned old file \
                             {} after rename to {}: {e}",
                            prior.display(),
                            path.display()
                        )
                    })?;
                    self.forget_file_marks(&prior_canonical).await;
                    self.run_post_write_hook(prior);
                    tracing::info!(
                        "[FileSyncController] Removed orphaned old file {} after page {} renamed \
                         to {} (ownership: {proven})",
                        prior.display(),
                        page_id,
                        path.display(),
                    );
                }
            }
        }
        self.followed_chains.insert(page_id.clone(), chain);
        self.last_projection.insert(canonical.clone(), rendered);
        self.sync_base_at(&canonical);
        tracing::info!(
            "[FileSyncController] Materialized identity file for runtime-created page {} -> {}",
            page_id,
            path.display()
        );
        Ok(())
    }

    /// Move each page whose refused file reads again to the file of its
    /// present name.
    async fn apply_waiting_renames(&mut self) {
        for page in std::mem::take(&mut self.readable_again) {
            self.give_page_its_file(&page, &page).await;
        }
    }

    /// Whether the bytes currently at a page's stale home are the page's to
    /// delete.
    ///
    /// A home record (`doc_home` or the alias registry) says where the page
    /// USED to live; it says nothing about who owns that path NOW. Between our
    /// last write and this rename the file can have been replaced — by a user,
    /// by another tool, by a second page's write-back — and the watcher's
    /// re-ingest may not have landed yet, so the store cannot be asked either.
    /// Only the bytes on disk can answer, so they are re-read here rather than
    /// inferred from tracking state.
    async fn stale_home_ownership(
        &self,
        page_id: &EntityUri,
        prior: &Path,
        prior_canonical: &CanonicalPath,
    ) -> Result<StaleHomeOwner> {
        let disk = read_disk_or_empty(&self.fs, prior).await?;
        // Byte-identical to what we last projected there: nothing has touched
        // the file since, so it holds no content that is not already in the
        // store and safely re-rendered at the new home.
        if self.last_projection.get(prior_canonical) == Some(&disk) {
            return Ok(StaleHomeOwner::OurLastProjection);
        }
        // Otherwise the file must still declare THIS page as its root. This
        // DELIBERATELY accepts a same-page file whose body we did not write:
        // an unsynced edit made in the watcher window is lost to the store's
        // render at the new home — the invariant (one page, one file) wins
        // over that window, the same store-wins call reconciliation makes
        // elsewhere in this controller.
        match self
            .adapter(prior)?
            .doc_id_from_content(&disk)
            .with_context(|| format!("prior home {}", prior.display()))?
        {
            Some(id) if id == *page_id => Ok(StaleHomeOwner::StillRootsThisPage),
            Some(id) => Ok(StaleHomeOwner::Refused(format!(
                "its bytes differ from our last projection AND its header now roots {id} instead \
                 of this page"
            ))),
            None => Ok(StaleHomeOwner::Refused(
                "its bytes differ from our last projection and it declares no `#+ID:` root at all"
                    .to_string(),
            )),
        }
    }

    /// Whether the blocks of the document a VANISHED file resolved to are that
    /// file's to cascade-delete.
    ///
    /// Reached only when the vanished path had no last projection to read an
    /// `#+ID:` from, so the document was resolved by the path's NAME CHAIN —
    /// which finds whatever page answers to that name today, not the page whose
    /// bytes went away. A page rename that retires its old home produces
    /// exactly that shape: the vacated name is free, and a FILELESS page
    /// carrying it (rule-minted, freshly converted, or simply not
    /// materialized yet) answers the lookup while never having lived there.
    /// So the guess must be backed by a home record — `doc_home` in every
    /// mode, plus the Loro-only alias registry — that puts the document's
    /// file at exactly this path.
    async fn cascade_authority(
        &self,
        document_uri: &EntityUri,
        canonical: &CanonicalPath,
    ) -> CascadeAuthority {
        if self.doc_home.get(document_uri) == Some(canonical) {
            return CascadeAuthority::OurHomeRecord;
        }
        let alias = match &self.alias_registrar {
            Some(registrar) => registrar.resolve_alias_to_path(document_uri).await,
            None => None,
        };
        if alias.as_deref().map(CanonicalPath::new).as_ref() == Some(canonical) {
            return CascadeAuthority::OurHomeRecord;
        }
        let known_home = self
            .doc_home
            .get(document_uri)
            .map(|home| home.as_path_buf().display().to_string())
            .or_else(|| alias.map(|p| p.display().to_string()))
            .unwrap_or_else(|| "NO file at all — the document is fileless".to_string());
        CascadeAuthority::Refused(format!(
            "the vanished path resolved to it by NAME only, and our home record puts its file at \
             {known_home}"
        ))
    }

    /// Whether the recorded file of `page_id` is on disk and only spells the
    /// page's title in another way than `derived`. It keeps the user's
    /// spelling.
    fn home_spells_title_differently(
        &self,
        page_id: &EntityUri,
        chain: &[String],
        derived: &CanonicalPath,
    ) -> bool {
        let Some(home) = self.doc_home.get(page_id) else {
            return false;
        };
        let home = home.as_path_buf();
        let keys = |names: &[String]| -> Vec<holon_api::PageTitleKey> {
            names
                .iter()
                .map(|name| holon_api::PageTitleKey::of(name))
                .collect()
        };
        home != derived.as_path_buf()
            && home.extension() == derived.as_path_buf().extension()
            && self.fs.exists(home)
            && home
                .strip_prefix(&self.root_dir)
                .is_ok_and(|rel| keys(&path_to_name_chain(rel)) == keys(chain))
    }

    /// Every file that currently claims to home `page_id`, deduplicated and
    /// PROVEN inside the vault (each one may feed an `fs.remove`).
    ///
    /// Two independent records answer this. `alias_registrar` is the one
    /// `doc_id_to_path` consults, but it is Loro-backed and absent in SqlOnly;
    /// `doc_home` is this controller's own record and exists in every mode.
    /// Both are collected rather than one preferred: if they disagree the page
    /// is already double-homed, and retiring only one of them would leave the
    /// invariant broken.
    async fn prior_page_homes(&self, page_id: &EntityUri) -> Result<Vec<VaultPath>> {
        let mut raw: Vec<PathBuf> = Vec::new();
        if let Some(registrar) = &self.alias_registrar {
            if let Some(prior) = registrar.resolve_alias_to_path(page_id).await {
                raw.push(prior);
            }
        }
        if let Some(home) = self.doc_home.get(page_id) {
            raw.push(home.as_path_buf().clone());
        }
        let mut homes: Vec<VaultPath> = Vec::with_capacity(raw.len());
        for prior in raw {
            let proven = VaultPath::inside(&self.root_dir, prior).with_context(|| {
                format!("prior_page_homes({page_id}): prior home path (rename cleanup DELETE)")
            })?;
            if !homes.contains(&proven) {
                homes.push(proven);
            }
        }
        Ok(homes)
    }

    /// Fork B B2 — materialize every page (document root) that owns NO file on
    /// disk into its own `<name-chain>.org`. A FILELESS page (a `Page` block
    /// that exists in the store but backs no file — e.g. a rule-created
    /// journal date, or a companion-inlined page-heading the CTE
    /// de-inlines) otherwise vanishes on store-rebuild-from-disk and is
    /// invisible to file-based sync/backup.
    ///
    /// Runs after the initial scan so migration converges without waiting for a
    /// per-page CDC edit (OQ4 RULED: the boot sweep is the migration
    /// mechanism). Idempotent: a page already owning a file (tracked or
    /// present on disk) is skipped. New-file writes seed `last_projection`,
    /// the merge base the watcher event for our own write diffs against.
    pub async fn materialize_missing_page_files(&mut self) -> Result<()> {
        self.home_pages_at_refused_files().await?;
        self.run_owed_moves().await;
        self.apply_waiting_renames().await;
        let docs = self.block_reader.iter_documents_with_blocks().await?;
        for (doc_id, blocks) in docs {
            if self.doc_home.contains_key(&doc_id) && !self.followed_chains.contains_key(&doc_id) {
                match self.authoritative_name_chain(&doc_id).await {
                    Ok(chain) => {
                        self.followed_chains.insert(doc_id.clone(), chain);
                    }
                    Err(e) => {
                        self.disclose_derivation_failure(
                            &doc_id,
                            &e,
                            "materialize_missing_page_files: this page's file may not follow its \
                             next title; sweep continues",
                        );
                        continue;
                    }
                }
            }
            if blocks.is_empty() {
                continue;
            }
            // A document already homed in a read-only-format file is NOT
            // fileless — it owns an authoritative one. Its name-chain path
            // carries the org extension, so materializing here would give the
            // Skipping it refuses nothing — no store change is pending — so it
            // is not disclosed.
            if !self.home_is_writable(&doc_id) {
                continue;
            }
            let vault_path = match self.doc_id_to_path(&doc_id, PathIntent::WriteOwnFile).await {
                Ok(Some(p)) => p,
                Ok(None) => continue,
                Err(e) => {
                    // §3.1 Finding A / R11: name_chain failed loud for this
                    // document. Disclose it and skip only this one — the boot
                    // sweep continues materializing every other fileless page.
                    self.disclose_derivation_failure(
                        &doc_id,
                        &e,
                        "materialize_missing_page_files: this page gets NO file; sweep continues",
                    );
                    continue;
                }
            };
            let path = vault_path.as_path().to_path_buf();
            let canonical = CanonicalPath::new(&path);
            if self.last_projection.contains_key(&canonical) {
                continue;
            }
            if self.waits_for_its_file(&doc_id) {
                continue;
            }
            // Written by the sweep that runs when the backlog drains, unless
            // the pending file turns out to own the page.
            if self.backlog_holds_a_twin_of(&doc_id, &path) {
                continue;
            }
            let basis = read_basis(&self.fs, &path).await?;
            if basis.content.as_ref().is_some_and(|c| !c.is_empty()) {
                continue;
            }
            let rendered = match self.render_doc_blocks(&doc_id, &path, &blocks).await {
                Ok(rendered) => {
                    self.clear_failure(&doc_id, BATCH_RENDER_SITE);
                    rendered
                }
                Err(e) => {
                    self.disclose_batch_render_failure(
                        &doc_id,
                        &path,
                        &e,
                        "materialize_missing_page_files",
                    );
                    continue;
                }
            };
            if rendered.trim().is_empty() {
                continue;
            }
            // Copy-on-write: a virtual seed doc (`block:__default__`) is NEVER
            // materialized by the boot sweep (the F4 stale-seed pin). Record
            // its pristine asset render as the post-boot copy-on-write baseline
            // and skip the write. `disk` is empty here (checked above).
            if self.gate_virtual_seed_write(&doc_id, &canonical, &rendered, false) {
                continue;
            }
            if self
                .write_back_or_skip_readonly(&doc_id, &vault_path, &basis, &rendered, true)
                .await?
                != ProjectionWrite::Written
            {
                continue;
            }
            self.run_post_write_hook(&path);
            self.last_projection.insert(canonical.clone(), rendered);
            self.sync_base_at(&canonical);
            info!(
                "[FileSyncController] Materialized fileless page {} -> {}",
                doc_id,
                path.display()
            );
        }
        Ok(())
    }

    /// Render a document from the authoritative doc-scoped read.
    async fn render_file_by_doc_id(&self, doc_id: &EntityUri, path: &Path) -> Result<String> {
        self.disclose_render(path, self.renderer.render_document(doc_id, path).await)
    }

    /// Render an already-resolved, ordered block slice for `doc_id`. Shared by
    /// the full-read path (`render_file_by_doc_id`) and the incremental cache
    /// path (`render_cached_doc`) — the renderer is fed a full `&[Block]`
    /// either way, so output is byte-identical regardless of the block source.
    async fn render_doc_blocks(
        &self,
        doc_id: &EntityUri,
        path: &Path,
        blocks: &[Block],
    ) -> Result<String> {
        self.disclose_render(
            path,
            self.renderer.render_blocks(doc_id, path, blocks).await,
        )
    }

    /// The text of a write-back render of `path`. A render that leaves stored
    /// values out of the file, or refuses it, raises the file's write-back
    /// condition; a faithful one lifts it.
    fn disclose_render(&self, path: &Path, rendered: Result<Rendered>) -> Result<String> {
        let Some(disclosure) = &self.writeback_disclosure else {
            return rendered.map(|r| r.text);
        };
        match rendered {
            Ok(Rendered { text, losses }) if losses.is_empty() => {
                disclosure.writeback_faithful(path);
                Ok(text)
            }
            Ok(Rendered { text, losses }) => {
                let lost: Vec<String> = losses.iter().map(|l| l.to_string()).collect();
                disclosure.writeback_lossy(
                    path,
                    &format!(
                        "{} is written without {} stored value(s), which stay in Holon: {}",
                        path.display(),
                        losses.len(),
                        lost.join("; ")
                    ),
                );
                Ok(text)
            }
            Err(e) => {
                disclosure
                    .writeback_lossy(path, &format!("{} is not written: {e:#}", path.display()));
                Err(e)
            }
        }
    }

    /// Write image files to disk for all image blocks in this document.
    ///
    /// Called after rendering an org file — the `[[file:path]]` links exist in
    /// the org text, but the actual binary files may not yet be on disk.
    /// Reads bytes from the `ImageDataProvider` and writes to
    /// `{root_dir}/{block.content}`. Skips blocks whose files already
    /// exist.
    async fn materialize_images(&self, doc_id: &EntityUri) -> Result<()> {
        let Some(ref provider) = self.image_data else {
            return Ok(());
        };
        let blocks = self.block_reader.get_blocks(doc_id).await?;

        for block in blocks.iter().filter(|b| b.is_image_block()) {
            // A refused path is THIS image's problem: the block keeps its
            // content and the rest of the document still materializes. The
            // condition is permanent until the content changes and every
            // write-back retries it, so disclose once per block (the
            // `PATH_DERIVATION_SITE` precedent) instead of on every pass.
            let image_path = match self.resolve_image_path(&block.content) {
                Ok(p) => {
                    self.clear_failure(&block.id, IMAGE_PATH_SITE);
                    p
                }
                Err(e) => {
                    if self.first_failure_for_doc(&block.id, IMAGE_PATH_SITE) {
                        tracing::warn!(
                            doc_id = %doc_id,
                            block_id = %block.id,
                            error = %format!("{e:#}"),
                            "[FileSyncController] refusing to materialize an image OUTSIDE the \
                             vault root — the block keeps its content and no file is written. \
                             Repeats for this block log at DEBUG.",
                        );
                    } else {
                        debug!(
                            doc_id = %doc_id,
                            block_id = %block.id,
                            error = %format!("{e:#}"),
                            "[FileSyncController] image path still outside the vault root \
                             (already disclosed once at WARN)",
                        );
                    }
                    continue;
                }
            };
            if self.fs.exists(&image_path) {
                continue;
            }

            let data = provider.read_image_data(&block.id).await.with_context(|| {
                format!(
                    "Failed to read image data for block {} (path: {})",
                    block.id, block.content
                )
            })?;

            let Some(data) = data else {
                debug!(
                    "[FileSyncController] No image data stored for block {} — file {} will be \
                     missing on disk",
                    block.id, block.content
                );
                continue;
            };

            if let Some(parent) = image_path.parent() {
                self.fs.create_dir_all(parent).await?;
            }
            self.fs.write(&image_path, &data).await.with_context(|| {
                format!(
                    "Failed to write image file {} for block {}",
                    image_path.display(),
                    block.id
                )
            })?;
            info!(
                "[FileSyncController] Materialized image {} ({} bytes)",
                image_path.display(),
                data.len()
            );
        }
        Ok(())
    }

    /// Read image files from disk and store them via `ImageDataProvider`.
    ///
    /// Called after parsing an org file that contains `[[file:path]]` image
    /// links. The blocks have been created in the store, but the binary
    /// data needs to be ingested so it's available for cross-peer sync and
    /// Loro storage.
    async fn ingest_images(&self, doc_id: &EntityUri) -> Result<()> {
        let Some(ref provider) = self.image_data else {
            return Ok(());
        };
        let blocks = self.block_reader.get_blocks(doc_id).await?;

        for block in blocks.iter().filter(|b| b.is_image_block()) {
            let image_path = match self.resolve_image_path(&block.content) {
                Ok(p) => p,
                Err(e) => {
                    debug!(
                        "[FileSyncController] Skipping image ingestion for block {}: {}",
                        block.id, e
                    );
                    continue;
                }
            };
            if !self.fs.exists(&image_path) {
                continue;
            }

            let data = self.fs.read(&image_path).await.with_context(|| {
                format!(
                    "Failed to read image file {} for block {}",
                    image_path.display(),
                    block.id
                )
            })?;
            provider
                .write_image_data(&block.id, data)
                .await
                .with_context(|| {
                    format!(
                        "Failed to store image data for block {} (path: {})",
                        block.id, block.content
                    )
                })?;
            info!(
                "[FileSyncController] Ingested image {} for block {}",
                image_path.display(),
                block.id
            );
        }
        Ok(())
    }

    /// Resolve an image block's path to a write target PROVEN to be inside the
    /// vault.
    ///
    /// The input is `block.content` — authored in an org file or delivered by a
    /// synced peer — so a traversal segment is untrusted input, not a broken
    /// invariant: it earns an `Err`, never a panic. [`VaultPath`] normalizes
    /// before comparing components, so `<root>/a/../../x` cannot pass.
    fn resolve_image_path(&self, relative_path: &str) -> Result<PathBuf> {
        let target = VaultPath::inside(&self.root_dir, self.root_dir.join(relative_path))
            .with_context(|| {
                format!(
                    "image path '{relative_path}' does not name a file inside the vault root '{}'",
                    self.root_dir.display()
                )
            })?;
        Ok(target.into_path_buf())
    }

    /// Tell the user's command that Holon wrote or removed `path`.
    fn run_post_write_hook(&self, path: &Path) {
        if let Some(command) = &self.post_write_command {
            command.wanted(path);
        }
    }

    /// Fork B B1' / ADR 0025: compute the ungrounded drops a block-driven
    /// write-back of `rendered` over `source` would cause, as DATA.
    ///
    /// `source` is the on-disk content about to be overwritten; `rendered` is
    /// the projection about to be written. Grounds each absence via the
    /// sibling-file union (see
    /// [`writeback_sibling_grounding`](Self::writeback_sibling_grounding))
    /// plus `sanctioned_removals` (the triggering delta's `Remove` ids; empty
    /// on recovery/ingest paths). Returns `(verdict, unresolvable)`: the
    /// verdict (dropped `id: excerpt` list + source block count, the latter
    /// only to say how much of the file the drop covers) and the ids of absent
    /// blocks whose own-file path could not be resolved (name_chain failed
    /// loud, see [`SiblingGrounding`]). Real parse/IO defects propagate as
    /// `Err` (never swallowed).
    async fn writeback_drops(
        &self,
        path: &Path,
        source: &str,
        rendered: &str,
        sanctioned_removals: &HashSet<String>,
    ) -> Result<(WritebackDropVerdict, Vec<String>)> {
        let source = self.removal_guard_source(path, source);
        let grounding = self
            .writeback_sibling_grounding(path, source, rendered, sanctioned_removals)
            .await?;
        let sibling_refs: Vec<(&Path, &str)> = grounding
            .siblings
            .iter()
            .map(|(p, c)| (p.as_path(), c.as_str()))
            .collect();
        let sanctioned: HashSet<String> = sanctioned_removals
            .union(&grounding.moved)
            .cloned()
            .collect();
        let drops_adapter = self.adapter(path)?;
        let mut verdict = drops_adapter.writeback_drops(
            path,
            source,
            rendered,
            &sibling_refs,
            &sanctioned,
            &self.root_dir,
        )?;
        // The format grounds an absence against the sibling BYTE union, which
        // knows nothing about which blocks the authority still holds. A block
        // the authority has lost is unprovable from a SIBLING's bytes — that
        // file may have been written before the loss — so it re-enters the drop
        // set here. It is still provable from THIS file's own projection: those
        // are the bytes about to land on disk, so a block the render reproduces
        // under a new id (the id-rebind an ingest performs) survives whatever
        // the authority says about the old id.
        if !grounding.authority_lost.is_empty() {
            let own = drops_adapter.writeback_drops(
                path,
                source,
                rendered,
                &[],
                sanctioned_removals,
                &self.root_dir,
            )?;
            for id in &grounding.authority_lost {
                if own.dropped.iter().any(|d| d.starts_with(&format!("{id}:"))) {
                    verdict
                        .dropped
                        .push(format!("{id}: the authority no longer holds this block"));
                }
            }
        }
        Ok((verdict, grounding.unresolvable))
    }

    /// Which file owns an absent (drop-candidate) block now: its own page file
    /// if it IS a page, else the file of the page it hangs under.
    ///
    /// Resolution is attempted FIRST so a `name_chain` that fails loud still
    /// surfaces as UNRESOLVABLE (BugFunnel row 23/29) rather than being masked
    /// by the checks after it. A resolved path is then only believed while the
    /// authority still HOLDS the block: a document row (or alias) outlives the
    /// block it names, so a path alone would let a page LOST from the store
    /// (the row-28 truncation shape) pass as a move and be silently dropped
    /// from its parent file.
    async fn absent_block_owning_file(&self, id: &EntityUri) -> Result<AbsentOwner> {
        let own_file = self.doc_id_to_path(id, PathIntent::LookupResidence).await?;
        if self
            .block_reader
            .get_block_authoritative(id)
            .await?
            .is_none()
        {
            return Ok(AbsentOwner::AuthorityLost);
        }
        match own_file {
            Some(p) => Ok(AbsentOwner::File(p.into_path_buf())),
            None => match self.owning_file_of(id).await? {
                Some(p) => Ok(AbsentOwner::File(p)),
                None => Ok(AbsentOwner::OwnerHasNoFile),
            },
        }
    }

    /// The file of the nearest `Page` at or above `id`, or `None` when that
    /// chain names no page, or `id` is absent from the store — nothing is
    /// proven then, so the write-back guard keeps vetoing.
    ///
    /// This reads the SAME authority the projection was rendered from, which is
    /// what makes it a sound grounding witness: whenever that authority drops a
    /// block from this file's render, the very same authority says which file
    /// now owns it. Grounding against anything else (the delivered delta, the
    /// destination file's bytes) races the render — the delta can carry a
    /// pre-move parent, and the destination file may not be written yet.
    async fn owning_file_of(&self, id: &EntityUri) -> Result<Option<PathBuf>> {
        let Some(page) = crate::sync_ports::nearest_page_ancestor(
            self.block_reader.as_ref(),
            id,
            &mut crate::sync_ports::BlockRowMemo::new(),
            None,
        )
        .await?
        .into_page() else {
            return Ok(None);
        };
        Ok(self
            .doc_id_to_path(&page.id, PathIntent::LookupResidence)
            .await?
            .map(|p| p.into_path_buf()))
    }

    /// Collect the sibling-file grounding for the write-back guard: the on-disk
    /// content of the file that now owns each block present in `source` but
    /// absent from `rendered` (and not `sanctioned_removals`). Both legitimate
    /// departures resolve to a DISTINCT sibling file whose content grounds the
    /// absence — a child page that de-inlined into its own file, and a plain
    /// block re-parented into another page's file (`owning_file_of` walks to
    /// the owning page, so a NON-page block is resolvable too). A genuine drop
    /// resolves to no distinct sibling and stays ungrounded, so the guard
    /// vetoes. Only absent blocks pay a file read — the hot no-absence case
    /// (content edit, addition) does none.
    async fn writeback_sibling_grounding(
        &self,
        path: &Path,
        source: &str,
        rendered: &str,
        sanctioned_removals: &HashSet<String>,
    ) -> Result<SiblingGrounding> {
        let parent = EntityUri::no_parent();
        let grounding_adapter = self.adapter(path)?;
        let source_parsed = grounding_adapter.parse(path, source, &parent, &self.root_dir)?;
        let rendered_parsed = grounding_adapter.parse(path, rendered, &parent, &self.root_dir)?;
        let rendered_ids: HashSet<&str> = rendered_parsed
            .blocks
            .iter()
            .map(|b| b.id.as_str())
            .collect();

        let self_canonical = CanonicalPath::new(path);
        let mut grounding = SiblingGrounding::default();
        let mut seen: HashSet<CanonicalPath> = HashSet::new();
        for block in &source_parsed.blocks {
            let id = block.id.as_str();
            if rendered_ids.contains(id) || sanctioned_removals.contains(id) {
                continue;
            }
            let sibling = match self.absent_block_owning_file(&block.id).await {
                Ok(AbsentOwner::File(p)) => p,
                Ok(AbsentOwner::AuthorityLost) => {
                    grounding.authority_lost.push(block.id.as_str().to_string());
                    continue;
                }
                Ok(AbsentOwner::OwnerHasNoFile) => {
                    // Not a drop: the authority accounts for this block, its
                    // owner just has no file of its own. Vetoing here would
                    // refuse every write to a document whose disk content
                    // includes a block homed to a virtual doc.
                    tracing::warn!(
                        block_id = %block.id,
                        path = %path.display(),
                        "[FileSyncController] on-disk block is absent from this render and the \
                         authority homes it to a document that owns no file — not counted as a \
                         removal, because nothing was lost."
                    );
                    continue;
                }
                Err(e) => {
                    // §3.1 Finding A / R11 + BugFunnel row 23/29: this absent
                    // (drop-candidate) block's own-file path could NOT be
                    // resolved because `name_chain` failed loud (a prohibited
                    // page-under-non-page topology). We genuinely cannot prove
                    // where this block went, so it is UNRESOLVABLE — record it
                    // and surface it loudly, with the topology named. The write
                    // aborts either way (every ungrounded drop vetoes), but a
                    // grounding storm diagnosed as a plain removal sends the
                    // reader hunting the wrong bug.
                    self.disclose_derivation_failure(
                        &block.id,
                        &e,
                        &format!(
                            "writeback_sibling_grounding for {}: this absent block is \
                             UNRESOLVABLE, so the guard ABORTS + quarantines that write (the \
                             safe outcome)",
                            path.display()
                        ),
                    );
                    grounding.unresolvable.push(block.id.as_str().to_string());
                    continue;
                }
            };
            let sibling_canonical = CanonicalPath::new(&sibling);
            if sibling_canonical == self_canonical {
                continue;
            }
            // The authority says another file owns this block now, so its
            // absence HERE is a move. That verdict alone grounds it: requiring
            // the destination's bytes to already contain it would race the
            // order the two files' write-backs happen to run in.
            grounding.moved.insert(block.id.as_str().to_string());
            if !seen.insert(sibling_canonical) {
                continue;
            }
            let content = read_disk_or_empty(&self.fs, &sibling).await?;
            if !content.trim().is_empty() {
                grounding.siblings.push((sibling, content));
            }
        }
        Ok(grounding)
    }

    /// ADR 0025 write-back removal guard: a block on disk that the projection
    /// drops must be grounded, or the write is refused.
    ///
    /// Grounding is the union of the sibling files the same convergence pass
    /// materializes (a legitimately de-inlined child page) and
    /// `sanctioned_removals` — the `Remove` ids the triggering op delivered
    /// (`on_block_changed`'s own delta; the accumulated feed removals and
    /// `LiveData::group_by` cross-doc departures on the recovery path). An
    /// absence grounded by NEITHER is loss by definition (ADR 0025), so it
    /// vetoes + quarantines regardless of how few blocks it covers: a
    /// single destroyed block is still destroyed.
    ///
    /// Returns `Ok(())` to proceed with the write, `Err` (after quarantining)
    /// to refuse it. Real parse/IO defects propagate as `Err` WITHOUT
    /// quarantining (they are bugs to surface, not removals).
    /// Would this render pass the removal guard? Same computation as
    /// [`veto_ungrounded_removals`](Self::veto_ungrounded_removals) with no
    /// side effects — no quarantine, no ERROR, no `Err`.
    ///
    /// This is how a veto-caused quarantine gets disproven. The entry says "one
    /// render of this file was lossy"; only the guard can say that a later one
    /// is not, and it cannot say so from behind an early-return that skips it.
    async fn writeback_render_is_grounded(
        &self,
        path: &Path,
        source: &str,
        rendered: &str,
        sanctioned_removals: &HashSet<String>,
    ) -> Result<bool> {
        let (verdict, unresolvable) = self
            .writeback_drops(path, source, rendered, sanctioned_removals)
            .await?;
        Ok(verdict.dropped.is_empty() && unresolvable.is_empty())
    }

    async fn veto_ungrounded_removals(
        &mut self,
        path: &Path,
        source: &str,
        rendered: &str,
        sanctioned_removals: &HashSet<String>,
    ) -> Result<()> {
        let (verdict, unresolvable) = self
            .writeback_drops(path, source, rendered, sanctioned_removals)
            .await?;

        // Checked before the drop verdict (BugFunnel row 23/29): an absent
        // block whose own-file path could NOT be resolved (name_chain failed
        // loud — a prohibited topology) refuses the write under its OWN error,
        // so the message names the topology bug rather than a generic removal.
        if !unresolvable.is_empty() {
            let err = anyhow::anyhow!(
                "UNRESOLVABLE WRITE-BACK DROP: {} on-disk block(s) are absent from the projection \
                 AND their own-file path could not be resolved (name_chain failed loud — a \
                 prohibited page-under-non-page topology). Write-back cannot prove these blocks \
                 were preserved elsewhere, so the write is REFUSED to avoid silent data loss \
                 (BugFunnel row 23). Unresolvable: {:?}",
                unresolvable.len(),
                unresolvable,
            );
            self.quarantine_writeback(path, &err);
            return Err(err);
        }

        if !verdict.dropped.is_empty() {
            let err = anyhow::anyhow!(
                "UNGROUNDED WRITE-BACK REMOVAL: {} of {} on-disk block(s) would be DELETED, \
                 grounded by neither a sibling materialized file nor a sanctioned removal. An \
                 unsanctioned removal is data loss (ADR 0025), so the write is REFUSED. Dropped: \
                 {:?}",
                verdict.dropped.len(),
                verdict.source_block_count,
                verdict.dropped,
            );
            self.quarantine_writeback(path, &err);
            return Err(err);
        }
        Ok(())
    }

    /// Quarantine `path` from write-back after the removal guard vetoed: the
    /// store projection would DELETE block(s) present on disk that no op
    /// sanctioned and no sibling file carries — refuse the write and skip this
    /// file until a clean re-ingest clears the quarantine. Loud + disclosed,
    /// sharing the ingest quarantine's wording so one disclosure family covers
    /// both refusal paths.
    fn quarantine_writeback(&mut self, path: &Path, err: &anyhow::Error) {
        if self
            .quarantined
            .insert(CanonicalPath::new(path), QuarantineCause::WritebackVeto)
            .is_none()
        {
            self.quarantine_skip_logged
                .lock()
                .expect("quarantine_skip_logged poisoned")
                .remove(&CanonicalPath::new(path));
            tracing::error!(
                path = %path.display(),
                error = %format!("{err:#}"),
                "[FileSyncController] write-back would remove on-disk blocks that no op sanctioned \
                 — QUARANTINING this file from write-back so its lossy projection is not rendered \
                 over disk. Un-quarantines on the next fully-successful ingest.",
            );
        }
    }

    /// The file of a document: its recorded home, else the path of its name
    /// chain.
    ///
    /// Return-type contract (Fork B B1 / §3.1 Finding A — do NOT collapse the
    /// two `None`-like cases into one):
    /// - `Ok(Some(path))` — the doc resolved to a page-file path, PROVEN to be
    ///   inside the vault root ([`VaultPath`]).
    /// - `Ok(None)` — the doc is **legitimately not a page** (empty
    ///   name-chain). A silent skip is correct here (a non-page block owns no
    ///   file).
    /// - `Err(e)` — `name_chain` FAILED LOUD (the no-pages-under-non-pages
    ///   assertion tripped, an empty title named no path segment, the derived
    ///   path escaped the vault root, or a hierarchy read errored). This is a
    ///   real, previously-unseen condition and MUST NOT be swallowed into the
    ///   same bucket as "not a page". Every caller `tracing::error!`s it and
    ///   skips only THIS document (bounded blast radius — never crash the sync
    ///   loop).
    async fn doc_id_to_path(
        &self,
        doc_id: &EntityUri,
        intent: PathIntent,
    ) -> Result<Option<VaultPath>> {
        // A file that has become the file of another page is no home of this
        // page, whichever record still says so.
        let holds_other_page = |path: &CanonicalPath| {
            let held = self.last_projection_doc.get(path);
            held.is_some_and(|held| held != doc_id)
        };
        // Try alias registrar first (fastest path). An alias records where a
        // document's file actually is (ingested or written), where the name
        // chain below only says where a page of that title would go, so a doc
        // that has one is routed by it. An alias is only ever registered for a
        // vault file Holon ingested or wrote, so containment must already
        // hold — assert it here rather than trust it, so NO path this function
        // yields can name a file outside the vault.
        if let Some(ref registrar) = self.alias_registrar {
            let alias = registrar.resolve_alias_to_path(doc_id).await;
            if let Some(path) = alias.filter(|path| !holds_other_page(&CanonicalPath::new(path))) {
                let path = VaultPath::inside(&self.root_dir, path)
                    .with_context(|| format!("doc_id_to_path({doc_id}): alias-registrar path"))?;
                self.clear_failure(doc_id, PATH_DERIVATION_SITE);
                self.has_its_path(doc_id);
                return Ok(Some(path));
            }
        }

        // Walk the Document hierarchy to compute the path. An error here
        // (no-pages-under-non-pages assertion, missing ancestor) propagates
        // loudly — the callers decide the bounded blast radius.
        //
        // The empty chain is the document manager's verdict that this id names
        // no page file, which no home record can overrule: a page can hold an
        // identity file the hierarchy does not route to. So the gate runs
        // before the home record is consulted for a path.
        let chain = self.doc_manager.name_chain(doc_id).await?;
        if chain.is_empty() {
            self.has_its_path(doc_id);
            return Ok(None);
        }
        // A page's file need not carry the page's title, so the title decides
        // only for a page that has no file yet.
        let home = self.doc_home.get(doc_id);
        if let Some(home) = home.filter(|home| !holds_other_page(home)) {
            let path = VaultPath::inside(&self.root_dir, home.as_path_buf().clone())
                .with_context(|| format!("doc_id_to_path({doc_id}): recorded home"))?;
            self.clear_failure(doc_id, PATH_DERIVATION_SITE);
            self.has_its_path(doc_id);
            return Ok(Some(path));
        }
        let path = VaultPath::page_file_from_name_chain(&self.root_dir, &chain)
            .with_context(|| format!("doc_id_to_path({doc_id})"))?;
        if intent == PathIntent::WriteOwnFile {
            // A refused file of the page's name takes no write; the page's
            // edits go on to the file it is homed at.
            if self.is_held(path.as_path()) {
                if let Some(home) = self.doc_home.get(doc_id) {
                    let home = VaultPath::inside(&self.root_dir, home.as_path_buf().clone())
                        .with_context(|| format!("doc_id_to_path({doc_id}): recorded home"))?;
                    self.clear_failure(doc_id, PATH_DERIVATION_SITE);
                    return Ok(Some(home));
                }
            }
            self.refuse_contested_path(doc_id, &path)?;
            self.has_its_path(doc_id);
        }
        self.clear_failure(doc_id, PATH_DERIVATION_SITE);
        Ok(Some(path))
    }

    /// Refuse a name-chain-derived path a DIFFERENT document already homes.
    ///
    /// A name chain names a page, not a document: two docs under one
    /// parent carrying one title derive the same file. Rendering this
    /// document there writes it over a file it does not own, which the
    /// removal guard can only meet as data loss (ADR 0025) — after that
    /// file is already quarantined out of write-back.
    ///
    /// Only [`PathIntent::WriteOwnFile`] asks for this. A residence
    /// lookup passes a block id, whose chain resolves to its own
    /// document's file, and that document homing it is ownership, not a
    /// contest.
    ///
    /// The paths are compared by [`PathCollisionKey`], not as spelled: a
    /// spelling that differs only in case or Unicode normalization names the
    /// same file on a Mac even where this file system keeps two.
    fn refuse_contested_path(&self, doc_id: &EntityUri, path: &VaultPath) -> Result<()> {
        let key = PathCollisionKey::of(CanonicalPath::new(path.as_path()).as_path_buf());
        if let Some((owner, home)) = self.doc_home.other_at_key(doc_id, &key) {
            if let Some(disclosure) = &self.writeback_disclosure {
                let file = path.as_path();
                let title = file.file_stem().expect("a page file has a name");
                disclosure.writeback_stalled(
                    file,
                    &format!(
                        "the page {title:?} has no file, so its edits are only in Holon: {} is \
                         the file of another page. Give the page {title:?} another title in \
                         Holon, and it gets a file of its own.",
                        file.display()
                    ),
                );
                let mut pages = self.without_file.lock().expect("without_file poisoned");
                pages.insert(doc_id.clone(), file.to_path_buf());
            }
            anyhow::bail!(
                "AMBIGUOUS PAGE-FILE PATH: {doc_id} derives {} from its name chain, but \
                 {owner} already homes {}, the same file on a case- and \
                 normalization-insensitive file system. Two documents sharing one name chain \
                 both derive it, and only the one that owns the file may be written \
                 there, so this write is REFUSED. Give the two pages distinct titles, or \
                 distinct parents, to separate their files.",
                path.as_path().display(),
                home.as_path_buf().display()
            );
        }
        Ok(())
    }

    /// Lift the notice that `doc_id` has no file.
    fn has_its_path(&self, doc_id: &EntityUri) {
        let mut pages = self.without_file.lock().expect("without_file poisoned");
        if let (Some(path), Some(disclosure)) = (pages.remove(doc_id), &self.writeback_disclosure) {
            disclosure.writeback_resumed(&path);
        }
    }

    /// Re-arm the loud disclosure for ONE `(doc, site)` after that site's
    /// condition resolves. Scoped to the site on purpose: clearing a doc's
    /// other marks would let one site's success mute a different,
    /// still-failing diagnosis.
    fn clear_failure(&self, doc_id: &EntityUri, site: &'static str) {
        self.failure_disclosed
            .lock()
            .expect("failure_disclosed poisoned")
            .remove(&(doc_id.clone(), site));
    }

    /// A write-back found its file's bytes changed (or the file deleted) since
    /// the read it was based on, so its text is not on the page. The path stays
    /// (or becomes) tracked at what was read, absent reading as `""`, so the
    /// poll backstop and the next block-driven write-back see the change and
    /// re-ingest it, or cascade its deletion.
    fn schedule_reingest(&mut self, canonical: &CanonicalPath, path: &Path, basis: Option<&str>) {
        info!(
            "[FileSyncController] {} changed since it was read; write-back dropped. It is \
             re-ingested when its bytes differ from Holon's last projection of it",
            path.display()
        );
        self.disk_signatures.remove(canonical);
        // The text of a held file was never read in, so it is no base for the
        // next ingest.
        if !self.is_held(path) {
            self.last_projection
                .entry(canonical.clone())
                .or_insert_with(|| basis.unwrap_or_default().to_string());
        }
    }

    /// `canonical` holds `rendered`, Holon's own write, while its Intent is
    /// open: the watcher must not read it in, and the next write stores it as
    /// the base before it replaces that Intent. It keeps no hash, so no stamp
    /// vouches for it before the commit.
    fn note_uncommitted_write(&mut self, canonical: &CanonicalPath, rendered: &str) {
        self.last_projection
            .insert(canonical.clone(), rendered.to_string());
        self.last_projection_hash.remove(canonical);
    }

    /// The write of a share mount file: one atomic exchange, never a
    /// compare-then-rename, whose window
    /// loses a save (docs/Testing/ModelChecking/ShareFileBase.tla). A save that
    /// landed after `basis` was read comes back from the exchange and is
    /// [swapped back](Self::swap_back); the file is read in again (`Changed`).
    /// A file absent at `basis` is created by a step that
    /// never replaces one. `Written` leaves the swapped-out text at the
    /// exchange temp path for the caller's commit to remove. After any error
    /// but an [`ExchangeOpen`] the page holds what it held before.
    async fn swap_mount_file(
        &mut self,
        path: &Path,
        basis: &StampedRead,
        rendered: &str,
    ) -> Result<WriteBack> {
        if basis.content.is_none() {
            self.fs
                .write_new(path, rendered.as_bytes())
                .await
                .with_context(|| {
                    format!(
                        "Holon did not create the share mount file {}",
                        path.display()
                    )
                })?;
            return Ok(WriteBack::Written);
        }
        let swapped = self
            .fs
            .write_swapping(path, rendered.as_bytes(), SlotBefore::Empty)
            .await;
        let user = match swapped {
            Ok(Some(user)) => user,
            Ok(None) => return Ok(WriteBack::Changed),
            Err(e) if crate::fs_port::is_slot_refused(&e) => {
                return Err(ExchangeOpen {
                    slot: crate::fs_port::swap_temp_path(path)?,
                    page: PageNow::HolonsText,
                    why: e.into(),
                }
                .into());
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "Holon did not write the share mount file {}",
                        path.display()
                    )
                });
            }
        };
        if basis.content.as_deref() == Some(user.as_str()) {
            return Ok(WriteBack::Written);
        }
        self.swap_back(path, &user, rendered).await?;
        Ok(WriteBack::Changed)
    }

    /// Put `save`, which an exchange took off `path`, back over `rendered`,
    /// Holon's own text, and empty the exchange temp path. A newer save over
    /// Holon's text comes out of it and is kept in a copy. Each error is an
    /// [`ExchangeOpen`].
    async fn swap_back(&mut self, path: &Path, save: &str, rendered: &str) -> Result<()> {
        let slot = crate::fs_port::swap_temp_path(path)?;
        let open = |page: PageNow, why: anyhow::Error| ExchangeOpen {
            slot: slot.clone(),
            page,
            why,
        };
        self.open_exchanges
            .get_mut(&CanonicalPath::new(path))
            .expect("a put back ends an open write")
            .staged_save = Some(save.to_string());
        let back = self
            .fs
            .write_swapping(path, save.as_bytes(), SlotBefore::Save)
            .await;
        let newer = match back {
            Ok(newer) => newer,
            Err(e) if crate::fs_port::is_slot_refused(&e) => {
                return Err(open(PageNow::Save, e.into()).into());
            }
            Err(e) => return Err(open(PageNow::HolonsText, e.into()).into()),
        };
        // `None`: a delete after the save is the user's newer act.
        let newer = newer.filter(|newer| newer != rendered);
        let copies = match &newer {
            Some(newer) => self
                .copies_of(path, &[newer])
                .await
                .map_err(|e| open(PageNow::Save, e))?,
            None => Vec::new(),
        };
        self.remove_swap_temp(path)
            .await
            .map_err(|e| open(PageNow::Save, e))?;
        if let (Some(_), Some(disclosure)) = (&newer, &self.writeback_disclosure) {
            disclosure.file_copy_kept(path, &copies, holon_conditions::KeptCopy::LatestSave);
        }
        Ok(())
    }

    /// [`remove_swap_temp`](Self::remove_swap_temp) after a write of the share
    /// mount file `path` that landed.
    async fn empty_the_slot(&self, path: &Path) -> Result<()> {
        let emptied = self.remove_swap_temp(path).await;
        spec_step(
            match emptied {
                Ok(()) => "EmptySlot",
                Err(_) => "SwapBackFails",
            },
            path,
        );
        emptied
    }

    /// Bring the open write of `path`, if there is one, to its end, and look
    /// that nothing is at the exchange temp path of the share mount file: an
    /// exchange would replace it, and it may be a save that nobody has read.
    /// Whether a save went back on the page.
    async fn free_the_slot(&mut self, path: &Path) -> Result<bool> {
        let ended = self.end_exchange(path).await;
        let slot = crate::fs_port::swap_temp_path(path)?;
        let found = self
            .fs
            .entry_at(&slot)
            .with_context(|| format!("look at the exchange temp path {}", slot.display()))?;
        if found.is_some() {
            if let Err(e) = &ended {
                tracing::warn!(
                    path = %path.display(),
                    "[FileSyncController] the open write of this file does not end: {e:#}"
                );
            }
            anyhow::bail!(
                "Holon did not write {}: {} is in the way and may hold a save of this page; move \
                 it away",
                path.display(),
                slot.display()
            );
        }
        ended.with_context(|| {
            format!(
                "Holon did not write {}: its earlier write does not end",
                path.display()
            )
        })
    }

    /// Write `rendered` to `path` for `doc_id`, applying the read-only
    /// skip-with-one-loud-error posture (BugFunnel EROFS row 346).
    ///
    /// The write lands only while the file still matches `basis`, the read
    /// the render was based on ([`FileSystem::write_if_unchanged`]).
    ///
    /// - `Written` — the write succeeded (caller runs its post-write steps).
    /// - `Changed` — the file's stamp changed (or it was deleted) since `basis`
    ///   was read; nothing was written and the file is scheduled for re-ingest.
    /// - `SkippedReadOnly` — SKIPPED because this path is on a read-only
    ///   filesystem (EROFS). The FIRST such failure logs a loud ERROR and marks
    ///   the path; every later CDC event for it returns `Ok(false)` WITHOUT
    ///   touching the fs — no per-event retry storm. `last_projection` is
    ///   deliberately NOT updated by the caller on a skip, so if the path later
    ///   becomes writable (alias change / re-ingest clears the mark) the next
    ///   event re-attempts.
    /// - `Err(e)` — a non-EROFS IO error propagates LOUDLY, per-event: only the
    ///   persistent read-only condition is de-duplicated; a transient or
    ///   unexpected fault stays visible on every occurrence.
    ///
    /// Takes a [`VaultPath`], not a bare `&Path`: this is where every
    /// PROJECTION write-back reaches the filesystem, so requiring the
    /// containment proof HERE is what makes an out-of-vault projection write
    /// unrepresentable rather than merely unreached. A caller holding an
    /// unproven path must run it through a checked constructor first.
    ///
    /// `store_edit` is false for an ingest's normalization: it writes back what
    /// the file already held, so a share inlined there is not disclosed.
    ///
    /// A page whose file is held is written by the exit of the hold only
    /// ([`write_page_file`](Self::write_page_file)): not to that file, and not
    /// to another name, which would give the page a second file.
    async fn write_back_or_skip_readonly(
        &mut self,
        doc_id: &EntityUri,
        vault_path: &VaultPath,
        basis: &StampedRead,
        rendered: &str,
        store_edit: bool,
    ) -> Result<ProjectionWrite> {
        let homes = self.prior_page_homes(doc_id).await?;
        if homes.iter().any(|home| self.is_held(home.as_path())) {
            return Ok(ProjectionWrite::Held);
        }
        self.write_page_file(doc_id, vault_path, basis, rendered, store_edit)
            .await
    }

    /// Writes a file that is no share mount and notes the end in its open
    /// write. A save over Holon's text leaves the write open, because it may be
    /// an edit of that text. The cause of a failed read-back is text only,
    /// because [`is_definite_refusal`] takes an [`std::io::Error`] for a write
    /// that never reached the page.
    async fn write_and_read_back(
        &mut self,
        canonical: &CanonicalPath,
        path: &Path,
        basis: &StampedRead,
        rendered: &str,
    ) -> Result<WriteBack> {
        let written = self
            .fs
            .write_if_unchanged(path, &basis.stamp, rendered.as_bytes())
            .await;
        let (outcome, saved_over) = match written {
            Ok(WriteBack::Written) => match self.read_if_present(path).await {
                Ok(Some(now)) if now == rendered => (Ok(WriteBack::Written), false),
                Ok(_) => (Ok(WriteBack::Changed), true),
                Err(e) => (
                    Err(anyhow::anyhow!(
                        "Holon wrote {}, but cannot read it back: {e:#}",
                        path.display()
                    )),
                    false,
                ),
            },
            other => (other.map_err(anyhow::Error::from), false),
        };
        self.note_exchanged(canonical, &outcome);
        if saved_over {
            info!(
                "[FileSyncController] a save landed over Holon's write of {}",
                path.display()
            );
            self.open_exchanges
                .get_mut(canonical)
                .expect("the write was noted as open before it ran")
                .page = PageNow::Unknown;
        }
        outcome
    }

    async fn write_page_file(
        &mut self,
        doc_id: &EntityUri,
        vault_path: &VaultPath,
        basis: &StampedRead,
        rendered: &str,
        store_edit: bool,
    ) -> Result<ProjectionWrite> {
        let path = vault_path.as_path();
        let canonical = CanonicalPath::new(path);
        let rel_path = path.strip_prefix(&self.root_dir).with_context(|| {
            format!(
                "write-back target {} is not under the vault root {}",
                path.display(),
                self.root_dir.display()
            )
        })?;

        // Write-tier gate: every write of a rendered page goes through here.
        // Two ways a write is refused: the document is homed in a read-only
        // format (its file is authoritative input), or the TARGET is one. The
        // second is what stops an org twin: a `.cook`-homed page derives
        // `<title>.org` from its name chain, and that path is a writable
        // format, so only the home test catches it.
        if self.refuses_projection_change(doc_id, path, &canonical) {
            return Ok(ProjectionWrite::SkippedReadOnly);
        }
        if let Some(parent) = path.parent() {
            match self.fs.create_dir_all(parent).await {
                Ok(()) => {}
                Err(e) if is_read_only_fs(&e) => {
                    self.mark_readonly_writeback(doc_id, path, &e, canonical);
                    return Ok(ProjectionWrite::SkippedReadOnly);
                }
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("create parent dir for org write-back to {}", path.display())
                    });
                }
            }
        }
        let mount = matches!(
            self.probe_share_file(path, rendered).await?,
            ShareProbe::RegisteredMount(..)
        );
        let was_open = self.open_exchanges.contains_key(&canonical);
        let put_back = match mount {
            true => self.free_the_slot(path).await?,
            false => self.end_exchange(path).await?,
        };
        if was_open && !self.is_held(path) {
            let known = self.last_projection.get(&canonical);
            let unread = known.map_or("", String::as_str) != basis.content.as_deref().unwrap_or("");
            if put_back || unread {
                // `None`: nobody has read the page text in, so it is not noted
                // as known.
                self.schedule_reingest(&canonical, path, None);
                return Ok(ProjectionWrite::Changed);
            }
        }
        let row = EntityUri::file(&rel_path.to_string_lossy());
        match self.base_sidecars.put_intent(&row, rendered).await {
            Ok(()) => {}
            Err(e) if is_read_only_fs(&e) => {
                self.mark_readonly_writeback(doc_id, path, &e, canonical);
                return Ok(ProjectionWrite::SkippedReadOnly);
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "Holon did not write {}: it cannot store the Intent of the write in \
                         .holon/bases",
                        path.display()
                    )
                });
            }
        }
        let exchange_inode = mount.then(|| basis.stamp.inode()).flatten();
        // A `file` row holds one Intent, so no order of the steps keeps the one
        // a held page waits for: it is put back when this write does not land.
        let before = self.replaced_intent(&canonical);
        let recorded = self
            .record_write(&canonical, rel_path, doc_id, exchange_inode)
            .await;
        if let Err(e) = recorded {
            match &before {
                Some(before) => self.base_sidecars.put_intent(&row, before).await?,
                None => self.drop_open_intent(&row).await?,
            }
            return Err(e).with_context(|| {
                format!(
                    "Holon did not write {}: it cannot record in the file row which bytes it \
                     would write",
                    path.display()
                )
            });
        }
        self.open_exchanges.insert(
            canonical.clone(),
            OpenExchange {
                write: OpenWrite::Write {
                    intent: rendered.to_string(),
                },
                exchange_inode,
                page: PageNow::Unknown,
                before,
                staged_save: None,
            },
        );
        if mount {
            spec_step("StartRender", path);
        }
        let outcome = match mount {
            true => {
                let outcome = self.swap_mount_file(path, basis, rendered).await;
                self.note_exchanged(&canonical, &outcome);
                trace_exchange(path, &outcome);
                outcome
            }
            false => {
                self.write_and_read_back(&canonical, path, basis, rendered)
                    .await
            }
        };
        let ended = match &outcome {
            // The slot of a write that landed is emptied first.
            Ok(WriteBack::Written) => false,
            Ok(WriteBack::Changed) => true,
            Err(e) => is_definite_refusal(e),
        };
        if ended {
            self.finish_exchange(path).await.with_context(|| {
                format!("end the write of {} that did not land", path.display())
            })?;
        }
        match outcome {
            Ok(WriteBack::Changed) => {
                self.schedule_reingest(&canonical, path, basis.content.as_deref());
                Ok(ProjectionWrite::Changed)
            }
            Ok(WriteBack::Written) => {
                #[cfg(feature = "crash-injection")]
                crate::crash_injection::reached("after_write_back");
                // A write that exchanged nothing left nothing at the slot: a
                // file there is not Holon's.
                match mount && basis.content.is_some() {
                    true => self
                        .empty_the_slot(path)
                        .await
                        .with_context(|| format!("Holon wrote {}", path.display()))?,
                    false if mount => spec_step("EmptySlot", path),
                    false => {}
                }
                self.finish_exchange(path)
                    .await
                    .with_context(|| format!("Holon wrote {}", path.display()))?;
                if mount {
                    spec_step("Commit", path);
                }
                if let (true, Some(disclosure)) = (mount, &self.writeback_disclosure) {
                    disclosure.file_condition_cleared(
                        path,
                        holon_conditions::ConditionKind::MOUNT_SWAP_REFUSED,
                    );
                }
                self.unstamped.remove(&canonical);
                let hash = self.projection_hash(rendered);
                self.note_projection_hash(&canonical, &hash);
                // A stall after this write is a new one and is disclosed again.
                if let Some(skips) = self.gate_skips.get_mut(doc_id) {
                    skips.escalated = false;
                }
                if self.fold_stalls.remove(doc_id) {
                    if let Some(disclosure) = &self.writeback_disclosure {
                        disclosure.writeback_resumed(path);
                    }
                }
                // Unreachable for a read-only home: the tier gate above
                // returned before this write, so this only ever records a
                // writable home (which drops any membership).
                self.note_doc_home(doc_id, path, HomeMembership::Untouched)?;
                // A deleted page has no name chain, so this alias is the only
                // route its deletion has to the file written here.
                if let Some(ref registrar) = self.alias_registrar {
                    registrar.register_alias(doc_id, path).await;
                }
                if store_edit {
                    self.disclose_share_inlined_into(doc_id, path, rendered.as_bytes())
                        .await;
                }
                self.slug_inputs_changed();
                Ok(ProjectionWrite::Written)
            }
            Err(e)
                if mount
                    && e.downcast_ref::<std::io::Error>()
                        .is_some_and(refuses_the_exchange) =>
            {
                let cause = format!("{e:#}");
                tracing::error!(path = %path.display(), "[FileSyncController] {cause}");
                if let Some(disclosure) = &self.writeback_disclosure {
                    disclosure.mount_swap_refused(path, &cause);
                }
                Ok(ProjectionWrite::SwapRefused)
            }
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(is_read_only_fs) =>
            {
                let e = e
                    .downcast::<std::io::Error>()
                    .expect("the guard matched an io::Error");
                self.mark_readonly_writeback(doc_id, path, &e, canonical);
                Ok(ProjectionWrite::SkippedReadOnly)
            }
            Err(e) => {
                Err(e).with_context(|| format!("org write-back to {} failed", path.display()))
            }
        }
    }

    /// The file contents the removal guard reads `path`'s blocks from. An
    /// ingest-stalled file still holding its bytes reads as its stalled
    /// render, because only that names the blocks the ingest minted ids for.
    fn removal_guard_source<'a>(&'a self, path: &Path, disk: &'a str) -> &'a str {
        match self.unstamped.get(&CanonicalPath::new(path)) {
            Some(file) if file.bytes == disk => &file.stamped,
            _ => disk,
        }
    }

    /// Disclose a shared subtree whose content just reached disk inside
    /// SOMEONE ELSE'S file.
    ///
    /// A share is materialized when its mount owns a dedicated page-file. Until
    /// then its blocks project into whatever global document contains them, so
    /// the edit is safe in Loro + SQL and syncs to peers while the share's own
    /// on-disk file never appears. That is disclosed here, at the write that
    /// proves an edit needed disk — never inferred from feed traffic, which
    /// cannot tell an edit from a re-projection of freshly ingested content
    /// (BugFunnel 2026-08-18-cold-boot-discloses-shared-edit-for-every-share).
    ///
    /// Deduped per `shared_tree_id`: one wiring gap is one banner however often
    /// its file is written.
    async fn disclose_share_inlined_into(
        &mut self,
        doc_id: &EntityUri,
        path: &Path,
        rendered: &[u8],
    ) {
        let Some(disclosure) = self.share_disclosure.clone() else {
            return;
        };
        // Cheap substring pre-filter keeps ordinary files off the parse path,
        // mirroring `probe_share_file`. Descendants of a share always carry
        // `shared-tree-id`, so this never misses a materialization gap.
        let Ok(text) = std::str::from_utf8(rendered) else {
            return;
        };
        if !text.to_ascii_lowercase().contains("shared-tree-id") {
            return;
        }
        // A registered mount IS the share's own file — the gap does not exist.
        if let Some(reg) = &self.mount_registry {
            match reg.registered_mount(doc_id).await {
                Ok(Some(_)) => return,
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(
                        doc_id = %doc_id,
                        "[FileSyncController] mount registry lookup failed while checking a \
                         shared-subtree write-back: {e:#} — disclosing rather than assuming \
                         the share is materialized",
                    );
                }
            }
        }
        // This disclosure helper returns `()`, so an unroutable path is warned
        // about and dropped rather than propagated — the write it describes has
        // already happened.
        let adapter = match self.adapter(path) {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    "[FileSyncController] no format adapter for our own render while checking a \
                     shared-subtree write-back: {e:#}",
                );
                return;
            }
        };
        let parsed = match adapter.parse(path, text, &EntityUri::no_parent(), &self.root_dir) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    "[FileSyncController] could not re-parse our own render while checking a \
                     shared-subtree write-back: {e:#}",
                );
                return;
            }
        };
        let mut shares: Vec<String> = parsed
            .blocks
            .iter()
            .filter_map(|b| b.shared_tree_id())
            .collect();
        shares.sort();
        shares.dedup();
        for stid in shares {
            if self.share_disclosed.insert(stid.clone()) {
                disclosure.shared_subtree_not_materialized(&stid, path);
            }
        }
    }

    /// True the FIRST time `(doc_id, site)` fails; false for every repeat until
    /// [`clear_failure`](Self::clear_failure) re-arms the doc. The
    /// caller logs loudly on `true` and at DEBUG on `false` — one loud
    /// disclosure per distinct diagnosis, never a per-tick flood.
    fn first_failure_for_doc(&self, doc_id: &EntityUri, site: &'static str) -> bool {
        self.failure_disclosed
            .lock()
            .expect("failure_disclosed poisoned")
            .insert((doc_id.clone(), site))
    }

    /// Disclose that `doc_id`'s page-file path could not be derived inside the
    /// vault root, ONCE per doc (the EROFS `mark_readonly_writeback`
    /// precedent). `consequence` names what this particular call site is
    /// refusing to do.
    ///
    /// The first failure is a loud ERROR carrying the full anyhow chain; a
    /// repeat for the same doc drops to DEBUG, because the condition is
    /// typically permanent for the session and a per-sync-tick ERROR would
    /// bury every other error in the log. The mark clears the moment
    /// `doc_id_to_path` derives a path for that doc again, so a NEW occurrence
    /// is loud again.
    fn disclose_derivation_failure(
        &self,
        doc_id: &EntityUri,
        err: &anyhow::Error,
        consequence: &str,
    ) {
        if self.first_failure_for_doc(doc_id, PATH_DERIVATION_SITE) {
            tracing::error!(
                doc_id = %doc_id,
                error = %format!("{err:#}"),
                consequence,
                "[FileSyncController] could not resolve this doc to a page-file path it may write \
                 inside the vault root — REFUSING write-back for THIS document; every other \
                 document continues. The `error` field carries which resolution step objected. \
                 Repeats for this doc log at DEBUG until its path resolves again.",
            );
        } else {
            tracing::debug!(
                doc_id = %doc_id,
                error = %format!("{err:#}"),
                consequence,
                "[FileSyncController] page-file path still underivable for this doc (already \
                 disclosed once at ERROR)",
            );
        }
    }

    /// Disclose that a batch pass could not render `doc_id`'s file, ONCE per
    /// doc until it renders again (the `disclose_derivation_failure`
    /// precedent): the pass leaves that file untouched and goes on.
    fn disclose_batch_render_failure(
        &self,
        doc_id: &EntityUri,
        path: &Path,
        err: &anyhow::Error,
        pass: &str,
    ) {
        if self.first_failure_for_doc(doc_id, BATCH_RENDER_SITE) {
            tracing::error!(
                doc_id = %doc_id,
                path = %path.display(),
                error = %format!("{err:#}"),
                pass,
                "[FileSyncController] could not render this document's file — it is left \
                 untouched on disk; every other file of the pass is still written. Repeats \
                 for this doc log at DEBUG until it renders again.",
            );
        } else {
            tracing::debug!(
                doc_id = %doc_id,
                path = %path.display(),
                error = %format!("{err:#}"),
                pass,
                "[FileSyncController] document still does not render (already disclosed once \
                 at ERROR)",
            );
        }
    }

    /// Disclose that a batch pass could not read `path` as a document, ONCE per
    /// file until it reads again: the pass leaves that file untouched and goes
    /// on.
    fn disclose_batch_read_failure(&self, path: &Path, err: &anyhow::Error, pass: &str) {
        if self.first_failure_for_doc(&batch_file_key(path), BATCH_READ_SITE) {
            tracing::error!(
                path = %path.display(),
                error = %format!("{err:#}"),
                pass,
                "[FileSyncController] could not read this file as a document — it is left \
                 untouched on disk; every other file of the pass is still written. Repeats \
                 for this file log at DEBUG until it reads again.",
            );
        } else {
            tracing::debug!(
                path = %path.display(),
                error = %format!("{err:#}"),
                pass,
                "[FileSyncController] file still does not read as a document (already \
                 disclosed once at ERROR)",
            );
        }
    }

    /// Whether `path` is read-only for a projection of `doc_id`: its home is
    /// in a read-only format, the target is one, or the file system refused a
    /// write there before.
    fn refuses_projection_change(
        &self,
        doc_id: &EntityUri,
        path: &Path,
        canonical: &CanonicalPath,
    ) -> bool {
        if !self.home_is_writable(doc_id) {
            let home = self
                .doc_home
                .get(doc_id)
                .map(|h| h.as_path_buf().clone())
                .unwrap_or_else(|| path.to_path_buf());
            self.note_readonly_skip(doc_id, &home, "write_back");
            return true;
        }
        // A rename waits while the old file is refused: the store lacks text
        // that only that file holds, and the write here would retire it.
        if let Some(home) = self.doc_home.get(doc_id) {
            if home != canonical && self.is_held(home.as_path_buf()) {
                self.note_quarantine_skip(home.as_path_buf());
                return true;
            }
        }
        if self
            .formats
            .adapter_for(path)
            .is_some_and(|a| a.write_tier() == WriteTier::ReadOnly)
        {
            self.note_readonly_skip(doc_id, path, "write_back_target");
            return true;
        }
        if self.writeback_readonly.contains(canonical) {
            tracing::debug!(
                doc_id = %doc_id,
                path = %path.display(),
                "[FileSyncController] write-back skipped for read-only path                  (already disclosed once)",
            );
            return true;
        }
        false
    }

    /// Record `path` as read-only for write-back and emit the ONE loud ERROR
    /// (Fail Loud, Never Fake: disclose the degraded mode, then skip quietly).
    fn mark_readonly_writeback(
        &mut self,
        doc_id: &EntityUri,
        path: &Path,
        err: &std::io::Error,
        canonical: CanonicalPath,
    ) {
        if self.writeback_readonly.insert(canonical) {
            tracing::error!(
                doc_id = %doc_id,
                path = %path.display(),
                error = %err,
                "[FileSyncController] org write-back FAILED on a read-only                  filesystem (EROFS os error 30) — this doc has no writable                  backing file (relay/synthetic doc, or a read-only vault                  mount). DISABLING write-back for this path so subsequent CDC                  events do NOT retry the doomed write; re-enabled when the doc                  (re)gains a writable backing file or on a clean re-ingest.",
            );
        }
    }
}

/// A `file` row holding the empty hash, the document and base it names and no
/// members.
#[derive(Debug, Clone)]
struct EmptyHashRow {
    rel_path: PathBuf,
    document_id: EntityUri,
    base_hash: String,
    exchange_inode: Option<u64>,
}

/// A write of a file that did not end.
#[derive(Debug, Clone)]
struct OpenExchange {
    write: OpenWrite,
    /// The page Holon read before it, as the `file` row records it.
    exchange_inode: Option<u64>,
    page: PageNow,
    /// The Intent a held page waits for, which this write replaced: the end
    /// puts it back when the hold goes on.
    before: Option<String>,
    /// What the last put back of this run staged at the exchange temp path: it
    /// can stand there in a file of Holon.
    staged_save: Option<String>,
}

impl OpenExchange {
    /// What the Intent sidecar of the write's row holds.
    fn intent(&self) -> Option<&str> {
        match &self.write {
            OpenWrite::Write { intent } => Some(intent),
            OpenWrite::Publish => self.before.as_deref(),
        }
    }
}

/// What the `file` row and the Intent of an [`OpenExchange`] say of the write.
#[derive(Debug, Clone)]
enum OpenWrite {
    /// A render of the store.
    Write { intent: String },
    /// "Publish it here": the row records the exchange and there is no Intent
    /// of it, because the store does not know the text that it puts on the
    /// page.
    Publish,
}

/// What an [`OpenExchange`] left on the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageNow {
    HolonsText,
    /// What the page held before the write, or a save of the user after it.
    Save,
    /// The write is of an earlier run, or its error does not tell.
    Unknown,
}

/// An exchange that did not end: `slot` still holds a text that came off the
/// page.
#[derive(Debug)]
struct ExchangeOpen {
    slot: PathBuf,
    page: PageNow,
    why: anyhow::Error,
}

impl std::fmt::Display for ExchangeOpen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let page = match self.page {
            PageNow::Save => "the user's earlier save is back on the page, and a later text",
            PageNow::HolonsText | PageNow::Unknown => {
                "Holon's text is on the page, and the text that was there"
            }
        };
        write!(f, "{page} is at {}: {:#}", self.slot.display(), self.why)
    }
}

impl std::error::Error for ExchangeOpen {}

/// An error that comes before the exchange: the file system cannot exchange two
/// files, or a file is at the exchange temp path.
fn refuses_the_exchange(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::Unsupported | std::io::ErrorKind::AlreadyExists
    )
}

/// An error after which the file holds what it held before the write.
fn is_definite_refusal(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>()
        .is_some_and(|e| is_read_only_fs(e) || refuses_the_exchange(e))
}

fn exchange_open<T>(outcome: &Result<T>) -> Option<&ExchangeOpen> {
    outcome.as_ref().err()?.downcast_ref()
}

/// The `file` row of the vault file at `rel_path`: its id, and the path fields
/// a write that creates the row needs (a non-org format's row exists nowhere
/// else).
fn file_row_identity(rel_path: &Path) -> (EntityUri, String, String) {
    let rel = rel_path.to_string_lossy();
    let name = rel_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| rel.to_string());
    let parent_dir = match rel_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_string_lossy().to_string(),
        _ => ".".to_string(),
    };
    (EntityUri::file(&rel), name, parent_dir)
}

/// The key a per-file batch disclosure is recorded under.
fn batch_file_key(path: &Path) -> EntityUri {
    EntityUri::file(&path.to_string_lossy())
}

/// What a block-driven write-back did with one document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockChangeVerdict {
    /// Handed to the write-back net, or held back by a guard that disclosed it.
    Handled,
    /// The document needs the bulk re-render pass.
    NeedsBulkPass,
}

/// Outcome of `write_back_or_skip_readonly`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectionWrite {
    Written,
    /// The file's bytes changed since the read the render was based on.
    Changed,
    /// The path is read-only (a read-only format or filesystem).
    SkippedReadOnly,
    /// A share mount file was not written: no atomic exchange here.
    SwapRefused,
    /// The page's file is held.
    Held,
}

/// True when an IO error is a persistent read-only-filesystem condition
/// (EROFS, os error 30) — either the mapped `ErrorKind::ReadOnlyFilesystem`
/// or the raw errno directly (belt-and-suspenders for adapters that build the
/// error by kind without an errno, and for platforms whose mapping lags).
fn is_read_only_fs(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::ReadOnlyFilesystem || e.raw_os_error() == Some(30)
}

/// A read that a read-only file system stopped: no retry helps.
fn is_read_only_failure(e: &anyhow::Error) -> bool {
    e.root_cause()
        .downcast_ref::<std::io::Error>()
        .is_some_and(is_read_only_fs)
}

/// Read a file's content, treating a missing file as empty content (a
/// legitimate "no baseline yet" state for org sync) but propagating any other
/// IO error loudly. Distinguishing absence from a real read failure prevents a
/// transient IO error from masquerading as empty disk content and wiping the
/// user's data on write-back.
async fn read_disk_or_empty(fs: &Arc<dyn FileSystem>, path: &Path) -> Result<String> {
    match fs.read_to_string(path).await {
        Ok(s) => Ok(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).with_context(|| format!("reading {} for org sync", path.display())),
    }
}

/// The read a write-back over `path` is based on.
/// `text` with each id of `fresh` that stands as a whole word replaced by its
/// fresh id; an id inside a link stays.
fn with_fresh_ids(text: &str, fresh: &HashMap<EntityUri, EntityUri>) -> String {
    let bare: HashMap<&str, &str> = fresh
        .iter()
        .map(|(old, new)| (old.id(), new.id()))
        .collect();
    text.split_inclusive('\n')
        .map(|line| {
            let mut out = String::with_capacity(line.len());
            let mut rest = line;
            while !rest.is_empty() {
                let word_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                let (word, tail) = rest.split_at(word_end);
                out.push_str(bare.get(word).copied().unwrap_or(word));
                let space_end = tail
                    .find(|c: char| !c.is_whitespace())
                    .unwrap_or(tail.len());
                out.push_str(&tail[..space_end]);
                rest = &tail[space_end..];
            }
            out
        })
        .collect()
}

async fn read_basis(fs: &Arc<dyn FileSystem>, path: &Path) -> Result<StampedRead> {
    fs.read_stamped(path)
        .await
        .with_context(|| format!("reading {} for org sync", path.display()))
}

/// What an org file's content says it is under Model.md invariant 11 — the
/// answer every route that touches a file needs before it writes anything
/// derived from that file's PATH.
enum ShareProbe {
    /// Not a shared-subtree projection: the overwhelmingly common case, and the
    /// only one the ingest/heal routes may treat as ordinary vault content.
    Ordinary,
    /// Carries the share markers but its page id is NOT a registered mount — a
    /// hand-authored / imported / templated drawer. Ordinary content that
    /// deserves saying out loud, never a silent skip.
    UnregisteredDrawer(EntityUri),
    /// A real mount: the file of a shared page, whose blocks live in the
    /// shared document.
    RegisteredMount(EntityUri, crate::sync_ports::MountKind),
}

/// The tracing target of the ShareFileBase.tla actions a registered mount
/// file takes; the harness replays them against the spec.
pub const SHARE_FILE_BASE: &str = "holon::share_file_base";

fn spec_step(action: &'static str, path: &Path) {
    tracing::trace!(target: SHARE_FILE_BASE, action, path = %path.display());
}

/// The ShareFileBase.tla steps of the exchange of `path` that gave `outcome`.
fn trace_exchange(path: &Path, outcome: &Result<WriteBack>) {
    let refused = |open: &ExchangeOpen| {
        open.page == PageNow::HolonsText
            && open
                .why
                .downcast_ref::<std::io::Error>()
                .is_some_and(crate::fs_port::is_slot_refused)
    };
    let steps: &[&'static str] = match (outcome, exchange_open(outcome)) {
        (Ok(WriteBack::Written), _) => &["SwapWrite"],
        (Ok(WriteBack::Changed), _) => &["SwapWrite", "SwapBack"],
        (Err(_), Some(open)) if refused(open) => &["TakeRefused"],
        (Err(_), Some(open)) if open.page == PageNow::Save => &["SwapWrite", "SwapBackLeavesSlot"],
        (Err(_), Some(_)) => &["SwapWrite", "SwapBackFails"],
        (Err(e), None) if is_definite_refusal(e) => &["SwapRefused"],
        (Err(_), None) => &[],
    };
    for step in steps {
        spec_step(step, path);
    }
}

/// What [`FileSyncController::mount_base_gate`] lets the ingest do.
#[derive(Debug, PartialEq, Eq)]
enum MountBase {
    /// Not a registered mount: the ordinary ingest rules apply.
    Ordinary,
    /// A mount of this kind with a Base: the delta Base -> disk is ingested.
    Ingest(crate::sync_ports::MountKind),
    /// A mount without a Base whose file equals the render: the file became
    /// the Base, nothing is ingested.
    Adopted,
}

/// Why a shared page's file is held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldCause {
    /// Holon holds no Base for the file and the file differs from the render,
    /// so the user's edit cannot be told from the peers' operations.
    NoBase,
    /// The file declares blocks `ids` that the store holds in another
    /// document: reading them in moves them into the shared document. The
    /// source files of `cut` no longer declare them.
    ForeignId {
        ids: Vec<EntityUri>,
        cut: Vec<EntityUri>,
    },
    /// A write of Holon did not end, and `slot` holds a text that nobody has
    /// read yet.
    ExchangeOpen { slot: PathBuf },
    /// Holon stopped while it wrote the file, and the user edited the blocks
    /// `ids`, which that write changed.
    CrashWriteAmbiguous { ids: Vec<EntityUri> },
}

/// The user's exit from a [`ShareFileHeld`] hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldExit {
    /// Write the render over the file; its edits are gone.
    DiscardFileEdit,
    /// Keep the file's text outside the vault, then write the render over it.
    KeepCopy,
    /// Publish the foreign blocks as new blocks of the shared document
    /// ([`HeldCause::ForeignId`] only).
    PublishHere,
}

/// A shared page's file is held: nothing of it is ingested and
/// Holon does not write it until the file changes or the user takes a
/// [`HoldExit`]. Carried as the reason of an [`AdapterRefusal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareFileHeld {
    pub page_id: EntityUri,
    pub cause: HeldCause,
}

impl std::fmt::Display for ShareFileHeld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let list = |ids: &[EntityUri]| {
            ids.iter()
                .map(EntityUri::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        };
        match &self.cause {
            HeldCause::ForeignId { ids, cut } => {
                write!(
                    f,
                    "the file of the shared page {} declares blocks of another document ({}); \
                     reading it in moves them into the shared page, to every peer. Held: \
                     publish them here as new blocks, edit the file, or rewrite it from Holon to \
                     drop the file's edits",
                    self.page_id,
                    list(ids)
                )?;
                if !cut.is_empty() {
                    write!(
                        f,
                        ". Their source page no longer holds {}: if you publish them as new \
                         blocks, links to the old block break",
                        list(cut)
                    )?;
                }
                Ok(())
            }
            HeldCause::NoBase => write!(
                f,
                "the file of the shared page {} differs from the shared document and Holon \
                 holds no Base for it, so its edits cannot be told from the peers' operations. \
                 Held: edit the file, or rewrite it from Holon to drop the file's edits",
                self.page_id
            ),
            HeldCause::ExchangeOpen { slot } => write!(
                f,
                "a write of the file of the shared page {} by Holon did not end: a text that \
                 Holon could not keep or put back yet is at {}. Held: Holon tries again when the \
                 file changes and when Holon starts, or rewrite the page from Holon, which keeps \
                 that text in a copy",
                self.page_id,
                slot.display()
            ),
            HeldCause::CrashWriteAmbiguous { ids } => write!(
                f,
                "Holon stopped while it wrote the file of the shared page {}, and the file was \
                 edited since in blocks that Holon's write also changed ({}). An edit of a \
                 shared page goes to all peers, so Holon does not guess which version the edit \
                 is based on. Held: edit the file, or rewrite it from Holon to drop the file's \
                 edits",
                self.page_id,
                list(ids)
            ),
        }
    }
}

impl std::error::Error for ShareFileHeld {}

/// Inc 3: whether a parsed org file is a shared-subtree PROJECTION (a mount
/// page and its shared descendants), which is ingested only through its
/// mount's Base gate into the shared doc, never as fresh global intent.
/// True when the page block IS the mount, or any block carries the mount role
/// or a `shared-tree-id` stamp.
fn is_shared_subtree_projection(document: &Block, blocks: &[Block]) -> bool {
    document.is_share_mount()
        || blocks
            .iter()
            .any(|b| b.is_share_mount() || b.shared_tree_id().is_some())
}

/// Convert a relative path (e.g. "projects/todo.org") to a name chain
/// (["projects", "todo"]).
fn path_to_name_chain(rel_path: &Path) -> Vec<String> {
    let doc_path = rel_path.with_extension("");
    doc_path
        .components()
        .filter_map(|c| c.as_os_str().to_str().map(|s| s.to_string()))
        .collect()
}

/// Check if two blocks differ in ways that require an update.
/// Phase 2: when an UPDATE op's edge sets (`tags`, `requires`) match the
/// old block's, strip those keys from `params` so the provider doesn't
/// emit a wipe-and-rebuild on the `block_tags` / `block_requires` junction.
///
/// Compares as `HashSet<&str>` because junction reads have undefined row
/// order; vector compare would flag false diffs.
fn strip_unchanged_edge_fields(
    params: &mut holon_api::StorageEntity,
    old_block: &Block,
    new_block: &Block,
) {
    if old_block.tags == new_block.tags {
        params.remove("tags");
    }
    if set_eq(&old_block.requires, &new_block.requires) {
        params.remove("requires");
    }
}

fn set_eq<T: Eq + std::hash::Hash>(a: &[T], b: &[T]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let sa: HashSet<&T> = a.iter().collect();
    let sb: HashSet<&T> = b.iter().collect();
    sa == sb
}

/// The params of an update that do not carry a field of the file.
const ALWAYS: [&str; 5] = [
    "id",
    "parent_id",
    "created_at",
    "updated_at",
    ROUTING_DOC_URI_KEY,
];

const TASK_STATE: &str = "task_state";
const TASK_STATE_CATEGORY: &str = "task_state_category";

/// Drop from an update's `params` every field the file did not change since the
/// base, so the store keeps its own value. `base` holds the params of the base
/// version of the block. A task state and its category are one field.
fn strip_unchanged_params(params: &mut holon_api::StorageEntity, base: &holon_api::StorageEntity) {
    const TASK: [&str; 2] = [TASK_STATE, TASK_STATE_CATEGORY];
    let task_changed = TASK.iter().any(|key| params.get(*key) != base.get(*key));
    params.retain(|key, value| {
        let key: &str = key.as_ref();
        if TASK.contains(&key) {
            task_changed
        } else {
            ALWAYS.contains(&key) || base.get(key) != Some(value)
        }
    });
}

/// The ids whose place among their siblings is not the one they had: those that
/// not every longest common order of `base` and `now` holds. Of two blocks that
/// changed places with each other, both moved. Ids only one side has are left
/// out.
fn moved_siblings(base: &[EntityUri], now: &[EntityUri]) -> HashSet<EntityUri> {
    let slot: HashMap<&EntityUri, usize> = now.iter().enumerate().map(|(i, id)| (id, i)).collect();
    let common: Vec<(&EntityUri, usize)> = base
        .iter()
        .filter_map(|id| slot.get(id).map(|at| (id, *at)))
        .collect();
    // For each element, the length of the longest increasing run ending there.
    let runs = |keys: &mut dyn Iterator<Item = usize>| -> Vec<usize> {
        let mut tails: Vec<usize> = Vec::new();
        keys.map(|key| {
            let at = tails.partition_point(|tail| *tail < key);
            if at == tails.len() {
                tails.push(key);
            } else {
                tails[at] = key;
            }
            at + 1
        })
        .collect()
    };
    let ending = runs(&mut common.iter().map(|(_, at)| *at));
    let mut starting = runs(&mut common.iter().rev().map(|(_, at)| now.len() - at));
    starting.reverse();
    let longest = ending.iter().copied().max().unwrap_or(0);
    let on_longest = |i: usize| ending[i] + starting[i] == longest + 1;
    let mut at_rank = vec![0usize; longest + 1];
    for i in (0..common.len()).filter(|i| on_longest(*i)) {
        at_rank[ending[i]] += 1;
    }
    (0..common.len())
        .filter(|i| !on_longest(*i) || at_rank[ending[*i]] > 1)
        .map(|i| common[i].0.clone())
        .collect()
}

/// Put `others`, children in `live` that `order` lacks, into `order`: each
/// after the closest entry before it in `live` that `order` holds, else first.
/// One with only others behind it in `live` stays behind the entries that come
/// new to `live` there.
fn insert_in_place(order: &mut Vec<EntityUri>, live: &[EntityUri], others: &HashSet<&EntityUri>) {
    let held: HashSet<EntityUri> = order.iter().cloned().collect();
    let known: HashSet<&EntityUri> = live.iter().collect();
    let lines_end = live
        .iter()
        .rposition(|id| !others.contains(id))
        .map_or(0, |at| at + 1);
    let mut before: Option<&EntityUri> = None;
    for (at, id) in live.iter().enumerate() {
        if others.contains(id) && !held.contains(id) {
            let mut slot = before.map_or(0, |b| order.iter().position(|o| o == b).unwrap() + 1);
            if at >= lines_end {
                slot += order[slot..]
                    .iter()
                    .take_while(|o| !known.contains(o))
                    .count();
            }
            order.insert(slot, id.clone());
        } else if !held.contains(id) {
            continue;
        }
        before = Some(id);
    }
}

/// The entries of `wanted` to place, in this order, so that `live` takes the
/// order `wanted`: each with the entry before it, `first_after` for the first.
/// Those that did not move are not in it, so that Holon's next comparison of
/// two orders finds only moves of a user.
fn placements<'a>(
    live: &[EntityUri],
    wanted: &'a [EntityUri],
    created: &HashSet<&str>,
    first_after: Option<&'a EntityUri>,
) -> Vec<(&'a EntityUri, Option<&'a EntityUri>)> {
    let settled: Vec<EntityUri> = live
        .iter()
        .filter(|id| !created.contains(id.as_str()))
        .cloned()
        .collect();
    let moved = moved_siblings(&settled, wanted);
    let settled: HashSet<&EntityUri> = settled.iter().collect();
    let before = std::iter::once(first_after).chain(wanted.iter().map(Some));
    wanted
        .iter()
        .zip(before)
        .filter(|(id, _)| moved.contains(*id) || !settled.contains(id))
        .collect()
}

/// The blocks a file deleted that stay, because Holon holds a change of them or
/// of a block below them that was not in the file yet.
#[derive(Default)]
struct KeptFromDelete {
    /// Each block that stays, with the deleted blocks above it.
    ids: HashSet<EntityUri>,
    /// Those of `ids` that Holon changed, or the closest above such a block.
    changed: HashSet<EntityUri>,
}

/// The row of a page that its file and Holon changed since the base.
struct MergedPage {
    row: Block,
    /// The page as the file holds it.
    disk: Block,
    /// The fields both sides changed apart: Holon's value is in `row`.
    conflicts: Vec<String>,
}

/// `parsed`, the document of a file, as the stored `page`: the id and the
/// first line are the store's, because neither is text of the file's page.
fn as_page(mut parsed: Block, page: &Block) -> Block {
    let body = parsed.content.split_once('\n').map(|(_, body)| body);
    parsed.content = match body {
        Some(body) => format!("{}\n{body}", page.title()),
        None => page.title(),
    };
    parsed.id = page.id.clone();
    parsed
}

/// Whether an editor made `disk` from `landed` and not from `base`, by the
/// lines that only one of the two has; `None` where those lines do not agree.
fn made_from_landed(base: &str, landed: &str, disk: &str) -> Option<bool> {
    let [base, landed, disk] = [base, landed, disk].map(|t| t.lines().collect::<HashSet<_>>());
    let of_landed = landed.difference(&base).map(|line| disk.contains(line));
    let of_base = base.difference(&landed).map(|line| !disk.contains(line));
    let mut votes = of_landed.chain(of_base);
    let first = votes.next()?;
    votes.all(|vote| vote == first).then_some(first)
}

/// The `_`-prefixed layout of `file` that `store` does not hold as it stands
/// there, with the removal of what `file` does not have.
fn layout_updates(file: &Block, store: &Block) -> holon_api::StorageEntity {
    let layout = |block: &Block| -> std::collections::BTreeMap<String, Value> {
        block
            .properties
            .iter()
            .filter(|(key, _)| key.starts_with('_') && *key != ROUTING_DOC_URI_KEY)
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    };
    let (file, store) = (layout(file), layout(store));
    file.keys()
        .chain(store.keys())
        .filter(|key| file.get(*key) != store.get(*key))
        .map(|key| {
            let value = file.get(key).cloned().unwrap_or(Value::REMOVED);
            (key.as_str().into(), value)
        })
        .collect()
}

fn marked_text(block: &Block) -> MarkedText {
    let mut marks = block.marks.clone().unwrap_or_default();
    holon_api::canonicalize_marks(&mut marks);
    MarkedText {
        text: block.content.clone(),
        marks,
    }
}

fn is_source(block: &Block) -> bool {
    block.content_type == holon_api::ContentType::Source
}

/// The text of `block` in the one form in which base, file, row and live text
/// are compared.
fn compared(block: &Block) -> MarkedText {
    compared_text(&marked_text(block), is_source(block))
}

fn same_text(a: &Block, b: &Block) -> bool {
    let is_source = is_source(a) || is_source(b);
    compared_text(&marked_text(a), is_source) == compared_text(&marked_text(b), is_source)
}

/// Whether the format finds a change between two versions of a block that is
/// more than the blanks [`same_text`] passes over.
fn block_differs(format: &dyn FileFormatAdapter, a: &Block, b: &Block) -> bool {
    format.content_differs(a, b)
        && (!same_text(a, b) || {
            let mut b = b.clone();
            b.content = a.content.clone();
            b.marks = a.marks.clone();
            format.content_differs(a, &b)
        })
}

/// What a merge makes of one block's text with its marks.
#[derive(Debug, PartialEq)]
enum MergedText {
    Disk,
    Store,
    Merged(MarkedText),
    /// Both sides changed it apart. Names the field for the user.
    Conflict(&'static str),
}

/// The 3-way rule for a block's text. Its marks index into it, so the two are
/// one field, and only text without marks is merged: merged text matches
/// neither side's marks. `base` is the text both sides last agreed on, never
/// the store's current text; without it the two must agree. A side that differs
/// only in the blanks [`compared_text`] drops did not change; such a blank in
/// the store can be one that a person just typed, so it stays where the merger
/// can place it.
fn merge_text(
    base: Option<&MarkedText>,
    disk: &MarkedText,
    store: &MarkedText,
    is_source: bool,
    merger: Option<&dyn ThreeWayTextMerge>,
) -> Result<MergedText> {
    let [disk_form, store_form] = [disk, store].map(|text| compared_text(text, is_source));
    let base_form = base.map(|base| compared_text(base, is_source));
    if base_form.as_ref() == Some(&disk_form) {
        return Ok(MergedText::Store);
    }
    if disk == store {
        return Ok(MergedText::Disk);
    }
    let marked = [Some(disk), Some(store), base]
        .iter()
        .flatten()
        .any(|t| !t.marks.is_empty());
    if base_form.as_ref() == Some(&store_form) {
        let holds_blank = base != Some(store) && store.text != store_form.text;
        if holds_blank && marked {
            return Ok(with_typed_end(base, disk, store, &store_form));
        }
        return Ok(match merger.filter(|_| holds_blank) {
            // Over the form, so the merger only adds the blanks of the store.
            // The raw base can end with a blank that the store cut.
            Some(merger) => match merger
                .merge_text(&store_form.text, &disk.text, &store.text)
                .context("merge of the file's text with a blank in Holon's")?
            {
                TextMergeOutcome::Merged(text) => MergedText::Merged(text.as_str().into()),
                TextMergeOutcome::TooLarge | TextMergeOutcome::Conflict => MergedText::Disk,
            },
            None => MergedText::Disk,
        });
    }
    // The live text can hold a blank that a person just typed.
    if disk_form == store_form {
        return Ok(MergedText::Store);
    }
    let (Some(base), Some(merger)) = (base_form, merger) else {
        return Ok(MergedText::Conflict("text"));
    };
    if marked {
        return Ok(MergedText::Conflict("text with its formatting"));
    }
    Ok(
        match merger
            // A blank that only the store dropped would read as its deletion,
            // and join the word the file adds behind it.
            .merge_text(&base.text, &disk_form.text, &store.text)
            .context("3-way merge of the file's text with Holon's")?
        {
            TextMergeOutcome::Merged(text) => MergedText::Merged(text.as_str().into()),
            TextMergeOutcome::TooLarge => {
                MergedText::Conflict("text (the two edits are too large to merge)")
            }
            TextMergeOutcome::Conflict => {
                MergedText::Conflict("text (both edits changed one word)")
            }
        },
    )
}

/// The file's text for a store that differs from `base` only in blanks, where
/// a text has marks. Blanks typed at the end of the whole text go behind the
/// file's text, where they move no mark; the file's own stay if they are as
/// long. A blank typed at the end of the title has no such place.
fn with_typed_end(
    base: Option<&MarkedText>,
    disk: &MarkedText,
    store: &MarkedText,
    store_form: &MarkedText,
) -> MergedText {
    let typed_from = store.text.trim_end();
    let known = [Some(store_form), base];
    if !known
        .iter()
        .flatten()
        .any(|t| t.text.trim_end() == typed_from)
    {
        return MergedText::Conflict("text with its formatting");
    }
    let disk_from = disk.text.trim_end();
    let typed = &store.text[typed_from.len()..];
    if typed.chars().count() <= disk.text[disk_from.len()..].chars().count() {
        return MergedText::Disk;
    }
    MergedText::Merged(MarkedText {
        text: format!("{disk_from}{typed}"),
        marks: disk.marks.clone(),
    })
}

/// `store` with each element `disk` added to `base` or removed from it.
fn merge_set<T: PartialEq + Clone>(base: &[T], disk: &[T], store: &[T]) -> Vec<T> {
    let kept = store
        .iter()
        .filter(|item| disk.contains(item) || !base.contains(item));
    let added = disk
        .iter()
        .filter(|item| !base.contains(item) && !store.contains(item));
    kept.chain(added).cloned().collect()
}

/// The parent of each block of a file and of the store once both sides' moves
/// since `base` are merged, and the blocks whose move in the file is not taken:
/// Holon moved them too, if only among their siblings (`reordered`), or `gone`
/// holds their new parent, or they would be below themselves. `file` names each
/// block with its parent, in document order. A block only one side has keeps
/// its parent there.
fn merge_parents(
    file: &[(EntityUri, EntityUri)],
    base: &HashMap<EntityUri, EntityUri>,
    store: &HashMap<EntityUri, EntityUri>,
    reordered: &HashSet<EntityUri>,
    gone: impl Fn(&EntityUri) -> bool,
) -> (HashMap<EntityUri, EntityUri>, Vec<EntityUri>) {
    let mut tree = store.clone();
    let mut overruled = Vec::new();
    for (id, parent) in file {
        let before = base.get(id);
        if let Some(holon) = store.get(id) {
            if parent == holon || before == Some(parent) {
                continue;
            }
            let below_itself =
                std::iter::successors(Some(parent), |above| tree.get(*above)).any(|a| a == id);
            let holon_moved =
                before.is_some_and(|before| before != holon) || reordered.contains(id);
            if holon_moved || gone(parent) || below_itself {
                overruled.push(id.clone());
                continue;
            }
        }
        tree.insert(id.clone(), parent.clone());
    }
    (tree, overruled)
}

/// Each block's parent in the base of `doc`, whose root the parse names
/// `parsed_doc`.
fn base_parent(
    old: &HashMap<EntityUri, Block>,
    parsed_doc: &EntityUri,
    doc: &EntityUri,
    block: &Block,
) -> EntityUri {
    if block.parent_id == *parsed_doc || !old.contains_key(&block.parent_id) {
        doc.clone()
    } else {
        block.parent_id.clone()
    }
}

/// The block at `index` of a parse in document order, and its descendants.
fn parsed_subtree(blocks: &[Block], index: usize) -> Vec<&Block> {
    let mut ids: HashSet<&EntityUri> = HashSet::from([&blocks[index].id]);
    let mut out = vec![&blocks[index]];
    for block in &blocks[index + 1..] {
        if ids.contains(&block.parent_id) {
            ids.insert(&block.id);
            out.push(block);
        }
    }
    out
}

/// The diff base of an ordinary file whose write a crash left open
///. For each block the Intent changed against `base`: the disk
/// holds the Intent's block, so the write landed and that block is the base;
/// the disk holds the base's block, so it did not land. Any other block was
/// edited since: it keeps the old base, and its id is returned. Two blocks
/// are the same when the format's diff finds no change between them.
fn base_per_block(
    mut base: HashMap<EntityUri, Block>,
    intent: Vec<Block>,
    disk: &[Block],
    format: &dyn FileFormatAdapter,
) -> (HashMap<EntityUri, Block>, Vec<EntityUri>) {
    let same = |a: Option<&Block>, b: Option<&Block>| match (a, b) {
        (Some(a), Some(b)) => !block_differs(format, a, b),
        (a, b) => a.is_none() && b.is_none(),
    };
    let mut intent: HashMap<EntityUri, Block> =
        intent.into_iter().map(|b| (b.id.clone(), b)).collect();
    let disk: HashMap<&EntityUri, &Block> = disk.iter().map(|b| (&b.id, b)).collect();
    let mut ids: Vec<EntityUri> = base.keys().chain(intent.keys()).cloned().collect();
    ids.sort();
    ids.dedup();
    let mut edited = Vec::new();
    for id in ids {
        let written = intent.remove(&id);
        let (before, now) = (base.get(&id), disk.get(&id).copied());
        if same(written.as_ref(), before) || same(now, before) {
            continue;
        }
        match (same(now, written.as_ref()), written) {
            (true, Some(block)) => {
                base.insert(id, block);
            }
            (true, None) => {
                base.remove(&id);
            }
            (false, _) => edited.push(id),
        }
    }
    (base, edited)
}

/// `blocks` without the subtrees rooted at `roots`.
fn without_subtrees(
    blocks: HashMap<EntityUri, Block>,
    roots: &[EntityUri],
) -> HashMap<EntityUri, Block> {
    if roots.is_empty() {
        return blocks;
    }
    let under_root = |id: &EntityUri| {
        let mut cur = id;
        loop {
            if roots.contains(cur) {
                return true;
            }
            match blocks.get(cur) {
                Some(block) if block.parent_id != *cur => cur = &block.parent_id,
                _ => return false,
            }
        }
    };
    let dropped: HashSet<EntityUri> = blocks.keys().filter(|id| under_root(id)).cloned().collect();
    blocks
        .into_iter()
        .filter(|(id, _)| !dropped.contains(id))
        .collect()
}

/// A deletion from a block's own file that Holon undid.
struct UndoneDeletion {
    /// The copied heading the block is under.
    root: EntityUri,
    /// The block's own file, whose deletion of it was undone.
    file: PathBuf,
    /// The files whose copy still holds the block. Empty: the deletion stands.
    copy_files: HashSet<CanonicalPath>,
    /// [`FileSyncController::put_back_fingerprint`] of the block Holon put
    /// back. The deletion removes only that version.
    put_back: String,
}

struct EndingUndone {
    undone: UndoneDeletion,
    /// The files that lose the block when the change that ends it is done.
    files: Vec<CanonicalPath>,
}

struct AdoptionPlan {
    /// The adopted subtree in document order, as the ingest takes it in place
    /// of the copy as parsed: merged fields, parents and sibling order.
    tree: Vec<Block>,
    /// Each block of `tree` the store holds: its stored and its merged version.
    merged: HashMap<EntityUri, (Block, Block)>,
    /// Members the copy no longer holds and Holon did not change: deleted.
    dropped: Vec<EntityUri>,
    /// Members Holon deleted and the copy did not change: they stay deleted,
    /// and the copy's file loses them.
    deleted_in_holon: Vec<EntityUri>,
    /// What the adoption replaced where the copy and the store changed apart.
    overruled: Option<Overruled>,
}

/// The side an adoption overrules.
struct Overruled {
    /// What both sides changed apart.
    conflicts: Vec<String>,
    /// The overruled side's subtree as the file writes it.
    text: String,
}

/// The decisions of one adoption, and what both sides changed apart.
struct Planner {
    on_conflict: OnConflict,
    conflicts: Vec<String>,
}

/// The order of one parent's children in the Base. `holds` is each block that
/// is not new to this file: a block outside it did not move.
#[derive(Clone, Copy)]
struct BaseOrder<'a> {
    siblings: &'a [EntityUri],
    holds: &'a HashSet<EntityUri>,
}

impl BaseOrder<'_> {
    /// The blocks that a reported conflict of the two orders names.
    fn moved_in_file(&self, file: &[EntityUri], store: &[EntityUri]) -> HashSet<EntityUri> {
        let both = |list: &[EntityUri], other: &[EntityUri]| -> Vec<EntityUri> {
            list.iter()
                .filter(|id| other.contains(id) && self.holds.contains(*id))
                .cloned()
                .collect()
        };
        let in_file = both(file, store);
        let moved = moved_siblings(self.siblings, &in_file);
        if moved.is_empty() {
            return moved_siblings(&both(store, file), &in_file);
        }
        moved
    }
}

impl Planner {
    /// Both sides changed something apart: the copy's choice when the copy
    /// wins (or the caller discards the result), else the store's.
    fn decide(&mut self, conflict: String, copy_choice: bool) -> bool {
        self.conflicts.push(conflict);
        match self.on_conflict {
            OnConflict::Refuse | OnConflict::TakeDisk => copy_choice,
            OnConflict::TakeStore => !copy_choice,
        }
    }

    /// The children of `parent` in merged order. The side whose relative
    /// order of the shared children differs from the pasted one wins; each
    /// side's own additions keep their place after their predecessor there. A
    /// shared child that the Base does not hold takes its place from the file.
    fn merge_order(
        &mut self,
        parent: &EntityUri,
        base: Option<BaseOrder>,
        disk: &[EntityUri],
        store: &[EntityUri],
        kept: &HashSet<EntityUri>,
    ) -> Vec<EntityUri> {
        let (on_disk, in_store): (HashSet<&EntityUri>, HashSet<&EntityUri>) =
            (disk.iter().collect(), store.iter().collect());
        let is_new = |id: &EntityUri| base.is_some_and(|base| !base.holds.contains(id));
        let shared = |list: &[EntityUri]| -> Vec<EntityUri> {
            list.iter()
                .filter(|id| on_disk.contains(id) && in_store.contains(id) && !is_new(id))
                .cloned()
                .collect()
        };
        let (disk_seq, store_seq) = (shared(disk), shared(store));
        let disk_first = match base {
            Some(base) => {
                let base_seq = shared(base.siblings);
                let disk_moved = disk_seq != base_seq;
                if disk_moved && store_seq != base_seq && disk_seq != store_seq {
                    self.decide(format!("children of {parent}: reordered apart"), true)
                } else {
                    disk_moved
                }
            }
            None if disk_seq != store_seq => {
                self.decide(format!("children of {parent}: order differs"), true)
            }
            None => false,
        };
        let (primary, other) = if disk_first {
            (disk, store)
        } else {
            (store, disk)
        };
        let mut order: Vec<EntityUri> = primary
            .iter()
            .filter(|id| kept.contains(*id))
            .filter(|id| disk_first || !on_disk.contains(id) || !is_new(id))
            .cloned()
            .collect();
        let mut placed: HashSet<EntityUri> = order.iter().cloned().collect();
        for (at, id) in other.iter().enumerate() {
            if !kept.contains(id) || !placed.insert(id.clone()) {
                continue;
            }
            let after = other[..at].iter().rev().find(|p| placed.contains(*p));
            let slot = after.map_or(0, |p| order.iter().position(|o| o == p).unwrap() + 1);
            order.insert(slot, id.clone());
        }
        let mut rest: Vec<EntityUri> = kept
            .iter()
            .filter(|id| !placed.contains(*id))
            .cloned()
            .collect();
        rest.sort();
        order.extend(rest);
        order
    }
}

/// Whether two versions of a block, in file terms, differ in anything but
/// their position.
fn fields_differ(a: &Block, b: &Block, positional: &[&str]) -> bool {
    let props = |block: &Block| -> std::collections::BTreeMap<String, Value> {
        block
            .properties
            .iter()
            .filter(|(k, _)| !positional.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    };
    !same_text(a, b)
        || a.content_type != b.content_type
        || a.source_language != b.source_language
        || a.source_name != b.source_name
        || a.tags != b.tags
        || !set_eq(&a.requires, &b.requires)
        || !set_eq(&a.advice_suppressed, &b.advice_suppressed)
        || !set_eq(&a.contributes_to, &b.contributes_to)
        || a.collapsed != b.collapsed
        || a.widget_only != b.widget_only
        || props(a) != props(b)
}

/// Merge a file's version `disk` of a block with the store's version `store`,
/// both in file terms, against their common ancestor `base`. Per field (the
/// text with its marks, each property key, every other field whole), the side
/// that changed wins; unmarked text both sides changed is 3-way merged. A field
/// whose order has no meaning takes each element either side added or removed.
/// Without a known `base`, the two must agree. A field both sides changed apart
/// is a conflict, and takes the side `on_conflict` names (`Refuse` takes the
/// file's, for a result the caller discards). Position (the parent,
/// `positional` keys) is not merged here: [`merge_parents`] and
/// [`Planner::merge_order`] merge it.
fn merge_adopted(
    base: Option<&Block>,
    disk: &Block,
    store: &Block,
    positional: &[&str],
    merger: Option<&dyn ThreeWayTextMerge>,
    on_conflict: OnConflict,
) -> Result<(Block, Vec<String>)> {
    struct Picker {
        take_store: bool,
        conflicts: Vec<String>,
    }
    impl Picker {
        fn pick<T: PartialEq + Clone>(
            &mut self,
            field: &str,
            base: Option<&T>,
            disk: &T,
            store: &T,
        ) -> T {
            match base {
                Some(base) if disk == base => store.clone(),
                Some(base) if store == base => disk.clone(),
                _ if disk == store => disk.clone(),
                _ => {
                    self.conflicts.push(field.to_string());
                    if self.take_store {
                        store.clone()
                    } else {
                        disk.clone()
                    }
                }
            }
        }

        fn pick_set<T: Eq + std::hash::Hash + Clone>(
            &mut self,
            field: &str,
            base: Option<&[T]>,
            disk: &[T],
            store: &[T],
        ) -> Vec<T> {
            match base {
                Some(base) => merge_set(base, disk, store),
                None if set_eq(disk, store) => disk.to_vec(),
                None => self.pick(field, None, &disk.to_vec(), &store.to_vec()),
            }
        }
    }
    let mut picker = Picker {
        take_store: on_conflict == OnConflict::TakeStore,
        conflicts: Vec::new(),
    };
    let mut merged = disk.clone();

    let (disk_text, store_text) = (marked_text(disk), marked_text(store));
    let text = match merge_text(
        base.map(marked_text).as_ref(),
        &disk_text,
        &store_text,
        is_source(disk) || is_source(store),
        merger,
    )
    .with_context(|| format!("the text of block {}", disk.id))?
    {
        MergedText::Disk => disk_text,
        MergedText::Store => store_text,
        MergedText::Merged(text) => text,
        MergedText::Conflict(field) => {
            picker.conflicts.push(field.to_string());
            if picker.take_store {
                store_text
            } else {
                disk_text
            }
        }
    };
    merged.content = text.text;
    merged.marks = (!text.marks.is_empty()).then_some(text.marks);
    merged.content_type = picker.pick(
        "content_type",
        base.map(|b| &b.content_type),
        &disk.content_type,
        &store.content_type,
    );
    merged.source_language = picker.pick(
        "source_language",
        base.map(|b| &b.source_language),
        &disk.source_language,
        &store.source_language,
    );
    merged.source_name = picker.pick(
        "source_name",
        base.map(|b| &b.source_name),
        &disk.source_name,
        &store.source_name,
    );
    let tags = |b: &Block| b.tags.iter().cloned().collect::<Vec<String>>();
    merged.tags = holon_api::types::Tags::from_tag_iter(picker.pick_set(
        "tags",
        base.map(tags).as_deref(),
        &tags(disk),
        &tags(store),
    ));
    merged.requires = picker.pick_set(
        "requires",
        base.map(|b| b.requires.as_slice()),
        &disk.requires,
        &store.requires,
    );
    merged.advice_suppressed = picker.pick_set(
        "advice_suppressed",
        base.map(|b| b.advice_suppressed.as_slice()),
        &disk.advice_suppressed,
        &store.advice_suppressed,
    );
    merged.contributes_to = picker.pick_set(
        "contributes_to",
        base.map(|b| b.contributes_to.as_slice()),
        &disk.contributes_to,
        &store.contributes_to,
    );
    merged.collapsed = picker.pick(
        "collapsed",
        base.map(|b| &b.collapsed),
        &disk.collapsed,
        &store.collapsed,
    );
    merged.widget_only = picker.pick(
        "widget_only",
        base.map(|b| &b.widget_only),
        &disk.widget_only,
        &store.widget_only,
    );

    let keys: std::collections::BTreeSet<String> = disk
        .properties
        .keys()
        .chain(store.properties.keys())
        .chain(base.into_iter().flat_map(|b| b.properties.keys()))
        .filter(|k| !positional.contains(&k.as_str()))
        // A task state and its category are one field.
        .map(|k| {
            if k == TASK_STATE_CATEGORY {
                TASK_STATE
            } else {
                k
            }
        })
        .map(str::to_string)
        .collect();
    for key in keys {
        // How the file lays the block out is no content of it.
        let layout = key.starts_with('_')
            && base.is_some_and(|b| b.properties.get(&key) != disk.properties.get(&key));
        if layout {
            continue;
        }
        let values = |b: &Block| -> Vec<Option<Value>> {
            let mut values = vec![b.properties.get(&key).cloned()];
            if key == TASK_STATE {
                values.push(b.properties.get(TASK_STATE_CATEGORY).cloned());
            }
            values
        };
        let picked = picker.pick(
            &key,
            base.map(values).as_ref(),
            &values(disk),
            &values(store),
        );
        for (key, value) in [key.as_str(), TASK_STATE_CATEGORY].into_iter().zip(picked) {
            match value {
                Some(value) => {
                    merged.properties.insert(key.to_string(), value);
                }
                None => {
                    merged.properties.remove(key);
                }
            }
        }
    }
    Ok((merged, picker.conflicts))
}

/// Outcome of the ID-less content+position reconcile.
#[derive(Debug, Default)]
struct IdlessRemap {
    /// minted incoming id → existing store id it reconciles onto.
    remaps: HashMap<EntityUri, EntityUri>,
    /// minted incoming ids whose content matched an existing sibling only at a
    /// DIFFERENT position — left to mint, caller discloses via WARN.
    ambiguous: Vec<EntityUri>,
}

/// Classify the reconcile situation from data already in hand (store child
/// count, minted fraction). Informational: ships in `MatchContext` so a future
/// situational strategy can branch, but the v0 `PositionalExactMatcher` ignores
/// it -- so this is behavior-neutral.
fn detect_match_situation(
    existing: &[ExistingChild],
    incoming: &[IncomingIdentity],
) -> MatchSituation {
    if existing.is_empty() {
        return MatchSituation::PristineIngest;
    }
    let minted = incoming.iter().filter(|i| i.minted).count();
    if minted == 0 {
        return MatchSituation::SyncMerge;
    }
    let idless_fraction = minted as f64 / incoming.len() as f64;
    if idless_fraction >= 0.5 {
        MatchSituation::StaleRewrite { idless_fraction }
    } else {
        MatchSituation::SyncMerge
    }
}

/// Match ID-less (freshly-minted) incoming headlines onto their already-minted
/// twins among the store's CURRENT children, by exact content at the same
/// sibling position under the same parent.
///
/// Pure and deterministic. Positional 1:1: two genuinely-distinct ID-less
/// siblings with identical content match their two twins in order (never merged
/// to one), and true surplus mints. A content match at a DIFFERENT position is
/// reported `ambiguous` (caller keeps the mint) rather than guessed into a
/// merge. `incoming` MUST be in document order (parents before children) so a
/// remapped ID-less parent regroups its subtree before the children are
/// matched.
fn compute_idless_remaps(existing: &[ExistingChild], incoming: &[IncomingIdentity]) -> IdlessRemap {
    let mut by_parent: HashMap<EntityUri, Vec<&ExistingChild>> = HashMap::new();
    for e in existing {
        by_parent.entry(e.parent.clone()).or_default().push(e);
    }
    for sibs in by_parent.values_mut() {
        sibs.sort_by_key(|e| e.seq);
    }

    // Existing ids the incoming set already matches verbatim by id are claimed
    // — an ID-less block cannot also absorb one of those.
    let incoming_ids: HashSet<&EntityUri> = incoming.iter().map(|i| &i.id).collect();
    let mut claimed: HashSet<EntityUri> = existing
        .iter()
        .filter(|e| incoming_ids.contains(&e.id))
        .map(|e| e.id.clone())
        .collect();

    let mut out = IdlessRemap::default();
    let mut pos_in_parent: HashMap<EntityUri, usize> = HashMap::new();
    for inc in incoming {
        // A parent that is itself a remapped ID-less headline regroups onto its
        // existing twin before its children are positioned/matched.
        let parent = out
            .remaps
            .get(&inc.parent)
            .cloned()
            .unwrap_or_else(|| inc.parent.clone());
        let pos = {
            let counter = pos_in_parent.entry(parent.clone()).or_insert(0);
            let p = *counter;
            *counter += 1;
            p
        };
        if !inc.minted {
            continue; // authored `:ID:` — the by-id diff handles it
        }
        let sibs = by_parent.get(&parent);
        let twin = sibs
            .and_then(|s| s.get(pos))
            .filter(|e| e.content == inc.content && !claimed.contains(&e.id));
        if let Some(e) = twin {
            claimed.insert(e.id.clone());
            out.remaps.insert(inc.id.clone(), e.id.clone());
        } else if sibs
            .map(|s| {
                s.iter()
                    .any(|e| e.content == inc.content && !claimed.contains(&e.id))
            })
            .unwrap_or(false)
        {
            out.ambiguous.push(inc.id.clone());
        }
    }
    out
}

/// v0 strategy: exact content at the same sibling position (PR #81's rule),
/// wrapping the pure `compute_idless_remaps`. This is the DEFAULT injected
/// matcher and is behavior-frozen relative to the pre-seam controller: it
/// ignores `ctx.situation` and `ctx.document_uri`.
pub struct PositionalExactMatcher;

#[async_trait::async_trait]
impl BlockMatchStrategy for PositionalExactMatcher {
    fn id(&self) -> &'static str {
        "positional-exact"
    }

    async fn match_blocks(&self, ctx: MatchContext<'_>) -> Result<Vec<MatchVerdict>> {
        let IdlessRemap { remaps, ambiguous } = compute_idless_remaps(ctx.existing, ctx.incoming);
        let ambiguous: HashSet<EntityUri> = ambiguous.into_iter().collect();
        let mut verdicts = Vec::with_capacity(ctx.incoming.len());
        for inc in ctx.incoming {
            if !inc.minted {
                continue; // authored `:ID:` -- never minted; the by-id diff owns it
            }
            let verdict = if let Some(onto) = remaps.get(&inc.id) {
                MatchVerdict::Remap {
                    minted: inc.id.clone(),
                    onto: onto.clone(),
                    basis: MatchBasis::ContentAtPosition,
                }
            } else if ambiguous.contains(&inc.id) {
                // Candidates = existing children with equal content -- the ids
                // the caller's WARN discloses. Informational; does not gate
                // behavior.
                let candidates = ctx
                    .existing
                    .iter()
                    .filter(|e| e.content == inc.content)
                    .map(|e| e.id.clone())
                    .collect();
                MatchVerdict::MintAmbiguous {
                    minted: inc.id.clone(),
                    candidates,
                }
            } else {
                MatchVerdict::MintFresh {
                    minted: inc.id.clone(),
                }
            };
            verdicts.push(verdict);
        }
        Ok(verdicts)
    }
}

/// v1 strategy, RULING A2. Per minted (id-less) incoming headline, among the
/// unclaimed EXISTING store children with equal content:
/// - **empty** -> `MintFresh` (the ONLY fresh-mint path: genuinely new block).
/// - **T1 exact position** (PR #81), GUARDED: the twin at the same sibling
///   position under the resolved parent wins only if it is the SOLE candidate
///   OR its descendant subtree signature matches -- so a position tie between
///   several same-content twins with DIFFERENT subtrees defers to T2 rather
///   than silently re-homing children onto the wrong twin.
/// - **T3 content unique in the WHOLE DOCUMENT on BOTH sides** -> remap (basis
///   `ContentUniqueInDocument`; handles cross-parent moves).
/// - **T2 tie-break** (RULING A2, replaces the old MintAmbiguous branch):
///   multiple same-content twins and/or a duplicated incoming side. Pair
///   deterministically by DESCENDANT SUBTREE SIGNATURE first (a twin keeps its
///   own children), then by relative sibling position (identical-subtree twins
///   are interchangeable). This tier always claims a candidate.
///
/// Consequently `tiered_match` never emits `MintAmbiguous`: identical-content
/// siblings stop duplicating, and children are never re-homed onto the wrong
/// twin. (The `MintAmbiguous` variant survives for `PositionalExactMatcher`.)
pub struct TieredMatcher;

/// Structural fingerprint of a block's DESCENDANTS (ids irrelevant): the
/// ordered list of each child's `(content, child-subtree-signature)`,
/// recursively. Existing children are ordered by `seq`, incoming children by
/// document order. Two blocks share a signature iff their whole subtrees are
/// identical in content and order -- the RULING A2 discriminator that pairs a
/// same-content twin with the store twin that kept its exact children.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SubtreeSig(Vec<(String, SubtreeSig)>);

/// Post-order subtree signature of an existing store block, memoized by id.
fn existing_subtree_sig(
    id: &EntityUri,
    by_parent: &HashMap<EntityUri, Vec<&ExistingChild>>,
    cache: &mut HashMap<EntityUri, SubtreeSig>,
) -> SubtreeSig {
    if let Some(s) = cache.get(id) {
        return s.clone();
    }
    let sig = SubtreeSig(
        by_parent
            .get(id)
            .map(|kids| {
                kids.iter()
                    .map(|c| {
                        (
                            c.content.clone(),
                            existing_subtree_sig(&c.id, by_parent, cache),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default(),
    );
    cache.insert(id.clone(), sig.clone());
    sig
}

/// Post-order subtree signature of an incoming parsed block, memoized by id.
fn incoming_subtree_sig(
    id: &EntityUri,
    children_by_parent: &HashMap<EntityUri, Vec<&IncomingIdentity>>,
    cache: &mut HashMap<EntityUri, SubtreeSig>,
) -> SubtreeSig {
    if let Some(s) = cache.get(id) {
        return s.clone();
    }
    let sig = SubtreeSig(
        children_by_parent
            .get(id)
            .map(|kids| {
                kids.iter()
                    .map(|c| {
                        (
                            c.content.clone(),
                            incoming_subtree_sig(&c.id, children_by_parent, cache),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default(),
    );
    cache.insert(id.clone(), sig.clone());
    sig
}

#[async_trait::async_trait]
impl BlockMatchStrategy for TieredMatcher {
    fn id(&self) -> &'static str {
        "tiered-v1"
    }

    async fn match_blocks(&self, ctx: MatchContext<'_>) -> Result<Vec<MatchVerdict>> {
        Ok(tiered_match(ctx.existing, ctx.incoming))
    }
}

/// Pure v1 matcher. Processes `incoming` in document order (parents-first) so a
/// remapped parent regroups its subtree for the T1 positional tie-breaker and
/// so descendant subtree signatures are consistent across the pass. Greedy 1:1
/// claiming keeps each store id claimed at most once.
pub fn tiered_match(
    existing: &[ExistingChild],
    incoming: &[IncomingIdentity],
) -> Vec<MatchVerdict> {
    // Positional index by parent (T1), sorted by DFS sequence.
    let mut by_parent: HashMap<EntityUri, Vec<&ExistingChild>> = HashMap::new();
    for e in existing {
        by_parent.entry(e.parent.clone()).or_default().push(e);
    }
    for sibs in by_parent.values_mut() {
        sibs.sort_by_key(|e| e.seq);
    }

    // Incoming children, grouped by (raw) parent in document order -- the parse
    // tree used to compute descendant subtree signatures (RULING A2 T2).
    let mut incoming_children: HashMap<EntityUri, Vec<&IncomingIdentity>> = HashMap::new();
    for i in incoming {
        incoming_children
            .entry(i.parent.clone())
            .or_default()
            .push(i);
    }

    // Precompute both sides' descendant subtree signatures (memoized
    // post-order).
    let mut existing_sig_cache: HashMap<EntityUri, SubtreeSig> = HashMap::new();
    for e in existing {
        existing_subtree_sig(&e.id, &by_parent, &mut existing_sig_cache);
    }
    let mut incoming_sig_cache: HashMap<EntityUri, SubtreeSig> = HashMap::new();
    for i in incoming {
        incoming_subtree_sig(&i.id, &incoming_children, &mut incoming_sig_cache);
    }

    // Existing ids matched verbatim by an incoming id are claimed up front --
    // an id-less block can never absorb an authored twin.
    let incoming_ids: HashSet<&EntityUri> = incoming.iter().map(|i| &i.id).collect();
    let mut claimed: HashSet<EntityUri> = existing
        .iter()
        .filter(|e| incoming_ids.contains(&e.id))
        .map(|e| e.id.clone())
        .collect();

    // Incoming-side document-wide content multiplicity (minted only). The
    // both-sides-uniqueness gate needs the incoming count to be exactly 1.
    let mut incoming_dupes: HashMap<&str, usize> = HashMap::new();
    for inc in incoming.iter().filter(|i| i.minted) {
        *incoming_dupes.entry(inc.content.as_str()).or_insert(0) += 1;
    }

    let mut remaps: HashMap<EntityUri, EntityUri> = HashMap::new();
    let mut pos_in_parent: HashMap<EntityUri, usize> = HashMap::new();
    let mut verdicts = Vec::new();

    for inc in incoming {
        // A parent that is itself a remapped id-less headline regroups onto its
        // existing twin before its children are positioned/matched.
        let parent = remaps
            .get(&inc.parent)
            .cloned()
            .unwrap_or_else(|| inc.parent.clone());
        let pos = {
            let counter = pos_in_parent.entry(parent.clone()).or_insert(0);
            let p = *counter;
            *counter += 1;
            p
        };
        if !inc.minted {
            continue; // authored `:ID:` -- the by-id diff owns it
        }

        // Same-content, unclaimed existing candidates, ordered by sibling
        // position (seq) then id -- a deterministic relative-position order.
        let mut candidates: Vec<&ExistingChild> = existing
            .iter()
            .filter(|e| e.content == inc.content && !claimed.contains(&e.id))
            .collect();
        candidates.sort_by(|a, b| a.seq.cmp(&b.seq).then_with(|| a.id.id().cmp(b.id.id())));

        if candidates.is_empty() {
            // No candidate left -- genuinely new (RULING A2: the sole mint
            // path).
            verdicts.push(MatchVerdict::MintFresh {
                minted: inc.id.clone(),
            });
            continue;
        }

        let inc_sig = &incoming_sig_cache[&inc.id];

        // T1: exact content at the SAME sibling position under the (resolved)
        // parent (PR #81). GUARDED (RULING A2): the positional twin wins only
        // if it is the SOLE candidate or its subtree signature matches --
        // otherwise several same-content twins with different subtrees would
        // let position silently re-home children onto the wrong twin; defer to
        // T2.
        let positional = by_parent
            .get(&parent)
            .and_then(|s| s.get(pos))
            .filter(|e| e.content == inc.content && !claimed.contains(&e.id));
        if let Some(e) = positional {
            if candidates.len() == 1 || existing_sig_cache[&e.id] == *inc_sig {
                claimed.insert(e.id.clone());
                remaps.insert(inc.id.clone(), e.id.clone());
                verdicts.push(MatchVerdict::Remap {
                    minted: inc.id.clone(),
                    onto: e.id.clone(),
                    basis: MatchBasis::ContentAtPosition,
                });
                continue;
            }
        }

        // T3: exact content UNIQUE in the whole document on BOTH sides.
        let incoming_unique = incoming_dupes
            .get(inc.content.as_str())
            .copied()
            .unwrap_or(0)
            == 1;
        if candidates.len() == 1 && incoming_unique {
            let e = candidates[0];
            claimed.insert(e.id.clone());
            remaps.insert(inc.id.clone(), e.id.clone());
            verdicts.push(MatchVerdict::Remap {
                minted: inc.id.clone(),
                onto: e.id.clone(),
                basis: MatchBasis::ContentUniqueInDocument,
            });
            continue;
        }

        // T2 (RULING A2): multiple same-content twins and/or a duplicated
        // incoming side -- neither position-exact nor content-unique. Pair
        // deterministically: prefer the candidate whose DESCENDANT SUBTREE
        // SIGNATURE matches (that twin keeps its own children -- never re-homed
        // onto the wrong twin); among matches, and when none match, the lowest
        // (seq, id) candidate wins (relative position; identical-subtree twins
        // are interchangeable). Always claims a candidate -- never
        // MintAmbiguous.
        let (e, basis) = match candidates
            .iter()
            .copied()
            .find(|e| existing_sig_cache[&e.id] == *inc_sig)
        {
            Some(e) => (e, MatchBasis::SubtreeSignature),
            None => (candidates[0], MatchBasis::ContentAtRelativePosition),
        };
        claimed.insert(e.id.clone());
        remaps.insert(inc.id.clone(), e.id.clone());
        verdicts.push(MatchVerdict::Remap {
            minted: inc.id.clone(),
            onto: e.id.clone(),
            basis,
        });
    }
    verdicts
}

#[cfg(test)]
mod idless_reconcile_tests {
    use std::collections::HashSet;

    use holon_api::EntityUri;

    use super::BlockMatchStrategy;
    use super::ExistingChild;
    use super::IncomingIdentity;
    use super::MatchBasis;
    use super::MatchContext;
    use super::MatchSituation;
    use super::MatchVerdict;
    use super::PositionalExactMatcher;

    fn doc() -> EntityUri {
        EntityUri::block("doc")
    }

    fn existing(id: &str, parent: &EntityUri, seq: i64, content: &str) -> ExistingChild {
        ExistingChild {
            id: EntityUri::block(id),
            parent: parent.clone(),
            seq,
            content: content.to_string(),
        }
    }

    fn incoming(id: &str, parent: &EntityUri, content: &str, minted: bool) -> IncomingIdentity {
        IncomingIdentity {
            id: EntityUri::block(id),
            parent: parent.clone(),
            content: content.to_string(),
            minted,
        }
    }

    /// Drive the DEFAULT v0 strategy (`PositionalExactMatcher`) through the
    /// `BlockMatchStrategy` port -- the same path the controller uses.
    async fn verdicts(
        existing: &[ExistingChild],
        incoming: &[IncomingIdentity],
    ) -> Vec<MatchVerdict> {
        PositionalExactMatcher
            .match_blocks(MatchContext {
                document_uri: &doc(),
                existing,
                incoming,
                situation: MatchSituation::SyncMerge,
            })
            .await
            .expect("PositionalExactMatcher never errs")
    }

    fn remap(vs: &[MatchVerdict], minted: &str) -> Option<(EntityUri, MatchBasis)> {
        vs.iter().find_map(|v| match v {
            MatchVerdict::Remap {
                minted: m,
                onto,
                basis,
            } if m.id() == minted => Some((onto.clone(), *basis)),
            _ => None,
        })
    }

    fn remap_onto(vs: &[MatchVerdict], minted: &str) -> Option<EntityUri> {
        remap(vs, minted).map(|(onto, _)| onto)
    }

    fn is_ambiguous(vs: &[MatchVerdict], minted: &str) -> bool {
        vs.iter()
            .any(|v| matches!(v, MatchVerdict::MintAmbiguous { minted: m, .. } if m.id() == minted))
    }

    fn is_mint_fresh(vs: &[MatchVerdict], minted: &str) -> bool {
        vs.iter()
            .any(|v| matches!(v, MatchVerdict::MintFresh { minted: m } if m.id() == minted))
    }

    /// The core dup guard: a freshly-minted ID-less headline whose content +
    /// position matches an existing store twin remaps onto that twin (basis
    /// `ContentAtPosition`) -- so the stale re-write updates in place instead
    /// of re-minting (which churns identity or, on base desync,
    /// duplicates).
    #[tokio::test]
    async fn minted_headline_remaps_onto_positional_twin() {
        let d = doc();
        let existing = vec![existing("A", &d, 0, "Prepare personal usage")];
        let incoming = vec![incoming("B", &d, "Prepare personal usage", true)];
        let vs = verdicts(&existing, &incoming).await;
        assert_eq!(
            remap(&vs, "B"),
            Some((EntityUri::block("A"), MatchBasis::ContentAtPosition)),
            "minted headline must reconcile onto its store twin"
        );
        assert!(!is_ambiguous(&vs, "B"));
    }

    /// The flagged caveat: two genuinely-distinct ID-less siblings with
    /// IDENTICAL content match their two twins 1:1 IN ORDER -- never both onto
    /// the first twin (which would drop one) and never merged.
    #[tokio::test]
    async fn two_identical_idless_siblings_match_1to1() {
        let d = doc();
        let existing = vec![existing("A1", &d, 0, "Foo"), existing("A2", &d, 1, "Foo")];
        let incoming = vec![
            incoming("B1", &d, "Foo", true),
            incoming("B2", &d, "Foo", true),
        ];
        let vs = verdicts(&existing, &incoming).await;
        assert_eq!(remap_onto(&vs, "B1"), Some(EntityUri::block("A1")));
        assert_eq!(remap_onto(&vs, "B2"), Some(EntityUri::block("A2")));
    }

    /// Fresh ingest (no existing twins): two identical ID-less siblings both
    /// mint (no remap, no false merge) -- they stay two distinct blocks.
    #[tokio::test]
    async fn identical_siblings_without_twins_both_mint() {
        let d = doc();
        let existing: Vec<ExistingChild> = vec![];
        let incoming = vec![
            incoming("B1", &d, "Foo", true),
            incoming("B2", &d, "Foo", true),
        ];
        let vs = verdicts(&existing, &incoming).await;
        assert!(is_mint_fresh(&vs, "B1"), "no twins -> B1 mints");
        assert!(is_mint_fresh(&vs, "B2"), "no twins -> B2 mints");
        assert!(remap_onto(&vs, "B1").is_none());
        assert!(!is_ambiguous(&vs, "B1"));
    }

    /// Surplus: one existing twin, two incoming identical ID-less siblings --
    /// the first matches positionally, the second is genuine surplus and mints.
    #[tokio::test]
    async fn surplus_idless_sibling_mints() {
        let d = doc();
        let existing = vec![existing("A1", &d, 0, "Foo")];
        let incoming = vec![
            incoming("B1", &d, "Foo", true),
            incoming("B2", &d, "Foo", true),
        ];
        let vs = verdicts(&existing, &incoming).await;
        assert_eq!(remap_onto(&vs, "B1"), Some(EntityUri::block("A1")));
        // B2's content matches A1 but A1 is claimed -> not ambiguous, just
        // mints.
        assert!(is_mint_fresh(&vs, "B2"));
        assert!(!is_ambiguous(&vs, "B2"));
    }

    /// A content match at a DIFFERENT position is ambiguous: we do NOT guess a
    /// merge -- the id mints and is disclosed (MintAmbiguous).
    #[tokio::test]
    async fn content_match_at_other_position_is_ambiguous() {
        let d = doc();
        let existing = vec![existing("A", &d, 0, "Foo"), existing("X", &d, 1, "Bar")];
        // Incoming order swapped: Bar at pos0, Foo at pos1.
        let incoming = vec![
            incoming("Y", &d, "Bar", true),
            incoming("B", &d, "Foo", true),
        ];
        let vs = verdicts(&existing, &incoming).await;
        assert!(
            remap_onto(&vs, "Y").is_none(),
            "no positional twin -> no remap"
        );
        assert!(
            remap_onto(&vs, "B").is_none(),
            "no positional twin -> no remap"
        );
        assert!(is_ambiguous(&vs, "Y"));
        assert!(is_ambiguous(&vs, "B"));
    }

    /// Nested: a remapped ID-less parent regroups its subtree onto the existing
    /// parent, so an ID-less child then matches the existing child.
    #[tokio::test]
    async fn nested_child_regroups_after_parent_remap() {
        let d = doc();
        let p_old = EntityUri::block("Bp"); // minted parent id this parse
        let existing = vec![
            existing("P", &d, 0, "Parent"),
            existing("C", &EntityUri::block("P"), 0, "Child"),
        ];
        let incoming = vec![
            incoming("Bp", &d, "Parent", true),
            incoming("Bc", &p_old, "Child", true),
        ];
        let vs = verdicts(&existing, &incoming).await;
        assert_eq!(remap_onto(&vs, "Bp"), Some(EntityUri::block("P")));
        assert_eq!(
            remap_onto(&vs, "Bc"),
            Some(EntityUri::block("C")),
            "child must regroup under the remapped parent and match the store child"
        );
    }

    /// An authored (`:ID:`-carrying, non-minted) incoming headline is never
    /// remapped and never appears as a verdict, even if its content collides
    /// with a store sibling -- the by-id diff owns it.
    #[tokio::test]
    async fn authored_headline_is_never_remapped() {
        let d = doc();
        let existing = vec![existing("A", &d, 0, "Foo")];
        let incoming = vec![incoming("authored", &d, "Foo", false)];
        let vs = verdicts(&existing, &incoming).await;
        assert!(vs.is_empty(), "authored (non-minted) yields no verdict");
    }

    // ── Trait-contract tests (apply to every BlockMatchStrategy impl) ──

    /// 1:1 partial matching: no store id is claimed as `onto` by two verdicts.
    #[tokio::test]
    async fn contract_one_to_one_partial_matching() {
        let d = doc();
        let existing = vec![existing("A1", &d, 0, "Foo"), existing("A2", &d, 1, "Foo")];
        // Three identical incoming, only two twins -> at most two remaps, all
        // distinct.
        let incoming = vec![
            incoming("B1", &d, "Foo", true),
            incoming("B2", &d, "Foo", true),
            incoming("B3", &d, "Foo", true),
        ];
        let vs = verdicts(&existing, &incoming).await;
        let ontos: Vec<EntityUri> = vs
            .iter()
            .filter_map(|v| match v {
                MatchVerdict::Remap { onto, .. } => Some(onto.clone()),
                _ => None,
            })
            .collect();
        let uniq: HashSet<&EntityUri> = ontos.iter().collect();
        assert_eq!(ontos.len(), uniq.len(), "no store id claimed by two remaps");
        assert_eq!(ontos.len(), 2, "two twins -> exactly two distinct remaps");
    }

    /// Authored ids are never minted: only `minted == true` incoming blocks
    /// appear as a verdict's `minted` id.
    #[tokio::test]
    async fn contract_authored_ids_never_minted() {
        let d = doc();
        let existing = vec![existing("A", &d, 0, "Foo")];
        // B (minted) sits at pos 0 and matches A; the authored block follows at
        // pos 1 with distinct content so it never shifts B's position.
        let incoming = vec![
            incoming("B", &d, "Foo", true),
            incoming("authored", &d, "Bar", false),
        ];
        let vs = verdicts(&existing, &incoming).await;
        assert!(
            vs.iter().all(|v| v.minted().id() != "authored"),
            "authored id must never be a verdict's minted id"
        );
        assert_eq!(remap_onto(&vs, "B"), Some(EntityUri::block("A")));
    }

    /// Exhaustiveness: every minted incoming block receives EXACTLY one
    /// verdict; non-minted blocks receive none.
    #[tokio::test]
    async fn contract_exhaustiveness() {
        let d = doc();
        let existing = vec![existing("A", &d, 0, "Foo")];
        let incoming = vec![
            incoming("m1", &d, "Foo", true),
            incoming("auth", &d, "Foo", false),
            incoming("m2", &d, "Bar", true),
        ];
        let vs = verdicts(&existing, &incoming).await;
        let got: HashSet<String> = vs.iter().map(|v| v.minted().id().to_string()).collect();
        let want: HashSet<String> = ["m1", "m2"].iter().map(|s| (*s).to_string()).collect();
        assert_eq!(got, want, "exactly the minted incoming ids get verdicts");
        assert_eq!(vs.len(), 2, "exactly one verdict per minted incoming");
    }

    /// The strategy exposes its provenance tag.
    #[test]
    fn positional_matcher_has_provenance_id() {
        assert_eq!(PositionalExactMatcher.id(), "positional-exact");
    }
}

#[cfg(test)]
mod tiered_matcher_tests {
    use std::collections::HashSet;

    use holon_api::EntityUri;

    use super::BlockMatchStrategy;
    use super::ExistingChild;
    use super::IncomingIdentity;
    use super::MatchBasis;
    use super::MatchContext;
    use super::MatchSituation;
    use super::MatchVerdict;
    use super::TieredMatcher;

    fn doc() -> EntityUri {
        EntityUri::block("doc")
    }

    fn existing(id: &str, parent: &EntityUri, seq: i64, content: &str) -> ExistingChild {
        ExistingChild {
            id: EntityUri::block(id),
            parent: parent.clone(),
            seq,
            content: content.to_string(),
        }
    }

    fn incoming(id: &str, parent: &EntityUri, content: &str, minted: bool) -> IncomingIdentity {
        IncomingIdentity {
            id: EntityUri::block(id),
            parent: parent.clone(),
            content: content.to_string(),
            minted,
        }
    }

    async fn verdicts(
        existing: &[ExistingChild],
        incoming: &[IncomingIdentity],
    ) -> Vec<MatchVerdict> {
        TieredMatcher
            .match_blocks(MatchContext {
                document_uri: &doc(),
                existing,
                incoming,
                situation: MatchSituation::StaleRewrite {
                    idless_fraction: 1.0,
                },
            })
            .await
            .expect("TieredMatcher never errs")
    }

    fn remap(vs: &[MatchVerdict], minted: &str) -> Option<(EntityUri, MatchBasis)> {
        vs.iter().find_map(|v| match v {
            MatchVerdict::Remap {
                minted: m,
                onto,
                basis,
            } if m.id() == minted => Some((onto.clone(), *basis)),
            _ => None,
        })
    }

    fn remap_onto(vs: &[MatchVerdict], minted: &str) -> Option<EntityUri> {
        remap(vs, minted).map(|(onto, _)| onto)
    }

    fn is_mint_fresh(vs: &[MatchVerdict], minted: &str) -> bool {
        vs.iter()
            .any(|v| matches!(v, MatchVerdict::MintFresh { minted: m } if m.id() == minted))
    }

    /// The captured red class: a drawer/insert shifts sibling offsets so the
    /// id-less headline's content matches its store twin at a DIFFERENT
    /// position. Document-unique content -> remap (basis
    /// ContentUniqueInDocument) where v0 minted-ambiguous.
    #[tokio::test]
    async fn shifted_position_unique_content_remaps() {
        let d = doc();
        let existing = vec![existing("A", &d, 0, "Alpha")];
        // A new id-less note is inserted before the twin, pushing "Alpha" to
        // pos 1.
        let incoming = vec![
            incoming("note", &d, "Note", true),
            incoming("i", &d, "Alpha", true),
        ];
        let vs = verdicts(&existing, &incoming).await;
        assert_eq!(
            remap(&vs, "i"),
            Some((EntityUri::block("A"), MatchBasis::ContentUniqueInDocument)),
            "shifted unique content must remap onto its twin"
        );
        assert!(
            is_mint_fresh(&vs, "note"),
            "the genuinely-new note mints fresh"
        );
    }

    /// Cross-parent move (new, per the ruling): a block moves under a different
    /// parent, content unique in the document -> remap onto the moved twin.
    #[tokio::test]
    async fn cross_parent_move_remaps() {
        let existing = vec![existing("C", &EntityUri::block("P1"), 0, "Moved")];
        // Same content, now parented under P2 (an external restructure).
        let incoming = vec![incoming("c", &EntityUri::block("P2"), "Moved", true)];
        let vs = verdicts(&existing, &incoming).await;
        assert_eq!(
            remap(&vs, "c"),
            Some((EntityUri::block("C"), MatchBasis::ContentUniqueInDocument)),
            "document-unique content must remap across a parent change"
        );
    }

    /// RULING A2 (was `reordered_identical_twins_both_mint_ambiguous`,
    /// semantics FLIPPED): two identical LEAF twins whose positions all
    /// shifted no longer mint-ambiguous. Their subtrees are equal (empty),
    /// so they are interchangeable and pair by relative position -- both
    /// remap onto distinct store ids, neither mints.
    #[tokio::test]
    async fn reordered_identical_twins_pair_by_position() {
        let d = doc();
        let existing = vec![existing("A", &d, 0, "Dup"), existing("X", &d, 1, "Dup")];
        // Both incoming twins land under a different parent -> no positional
        // twin.
        let other = EntityUri::block("other");
        let incoming = vec![
            incoming("i1", &other, "Dup", true),
            incoming("i2", &other, "Dup", true),
        ];
        let vs = verdicts(&existing, &incoming).await;
        assert_eq!(
            remap_onto(&vs, "i1"),
            Some(EntityUri::block("A")),
            "first twin pairs onto the lowest-position store twin"
        );
        assert_eq!(
            remap_onto(&vs, "i2"),
            Some(EntityUri::block("X")),
            "second twin pairs onto the remaining store twin"
        );
        assert!(!is_mint_fresh(&vs, "i1") && !is_mint_fresh(&vs, "i2"));
    }

    /// RULING A2 signature discrimination: same-content twins with DIFFERENT
    /// subtrees pair by descendant signature, crossing positions -- the twin
    /// carrying `childB` reconciles onto the store twin that owns `childB`, not
    /// the positionally-first one. This is what stops children being re-homed
    /// onto the wrong same-content twin.
    #[tokio::test]
    async fn twins_with_distinct_subtrees_pair_by_signature() {
        let d = doc();
        let other = EntityUri::block("other");
        // Store: twin A owns childA (seq 0), twin X owns childB (seq 1).
        let existing = vec![
            existing("A", &d, 0, "Dup"),
            existing("ca", &EntityUri::block("A"), 0, "childA"),
            existing("X", &d, 1, "Dup"),
            existing("cb", &EntityUri::block("X"), 0, "childB"),
        ];
        // Incoming (reordered): i1 carries childB, i2 carries childA.
        let incoming = vec![
            incoming("i1", &other, "Dup", true),
            incoming("i1c", &EntityUri::block("i1"), "childB", true),
            incoming("i2", &other, "Dup", true),
            incoming("i2c", &EntityUri::block("i2"), "childA", true),
        ];
        let vs = verdicts(&existing, &incoming).await;
        assert_eq!(
            remap(&vs, "i1"),
            Some((EntityUri::block("X"), MatchBasis::SubtreeSignature)),
            "the childB-carrying twin must pair onto the store twin that owns childB"
        );
        assert_eq!(
            remap(&vs, "i2"),
            Some((EntityUri::block("A"), MatchBasis::SubtreeSignature)),
            "the childA-carrying twin must pair onto the store twin that owns childA"
        );
    }

    /// RULING A2 (was `incoming_side_duplicates_mint`, semantics FLIPPED): one
    /// store twin, two incoming id-less blocks with that content. The first
    /// pairs onto the store twin; the second has NO unclaimed candidate left
    /// and mints fresh (genuinely new).
    #[tokio::test]
    async fn incoming_side_duplicate_pairs_one_and_mints_the_rest() {
        let d = doc();
        let existing = vec![existing("A", &d, 0, "Solo")];
        let other = EntityUri::block("other");
        let incoming = vec![
            incoming("i1", &other, "Solo", true),
            incoming("i2", &other, "Solo", true),
        ];
        let vs = verdicts(&existing, &incoming).await;
        assert_eq!(
            remap_onto(&vs, "i1"),
            Some(EntityUri::block("A")),
            "the first incoming twin pairs onto the sole store twin"
        );
        assert!(
            is_mint_fresh(&vs, "i2"),
            "the surplus twin has no candidate left -> mints fresh"
        );
    }

    /// Claimed-id exclusion: an existing id matched verbatim by an authored
    /// (non-minted) incoming block is claimed; an id-less block with the same
    /// content cannot steal it -> mints fresh.
    #[tokio::test]
    async fn claimed_id_excluded_from_remap() {
        let d = doc();
        let existing = vec![existing("A", &d, 0, "Foo")];
        let incoming = vec![
            // Authored block carrying id A claims the twin.
            incoming("A", &d, "Foo", false),
            incoming("i", &d, "Foo", true),
        ];
        let vs = verdicts(&existing, &incoming).await;
        assert!(
            remap_onto(&vs, "i").is_none(),
            "claimed twin cannot be remapped onto"
        );
        assert!(is_mint_fresh(&vs, "i"), "no unclaimed twin -> mint fresh");
        assert!(
            vs.iter().all(|v| v.minted().id() != "A"),
            "authored id never a verdict's minted id"
        );
    }

    /// RULING A2 (was `document_wide_duplicate_content_is_ambiguous`, semantics
    /// FLIPPED): the same content appears under multiple store parents; a
    /// single id-less incoming with that content no longer mints-ambiguous.
    /// Both store twins are leaf/interchangeable, so it pairs onto the
    /// lowest-position one (A) -- the other is left for the whole-doc diff
    /// to converge/delete.
    #[tokio::test]
    async fn document_wide_duplicate_content_pairs_by_position() {
        let existing = vec![
            existing("A", &EntityUri::block("P1"), 0, "Foo"),
            existing("B", &EntityUri::block("P2"), 0, "Foo"),
        ];
        let incoming = vec![incoming("i", &doc(), "Foo", true)];
        let vs = verdicts(&existing, &incoming).await;
        assert_eq!(
            remap_onto(&vs, "i"),
            Some(EntityUri::block("A")),
            "single incoming twin pairs onto the lowest (seq, id) store twin"
        );
        assert!(
            !is_mint_fresh(&vs, "i"),
            "a candidate exists -> never mints"
        );
    }

    /// T1 positional guard: the node at the incoming position has DIFFERENT
    /// content, the same content sits elsewhere -> remap onto the same-content
    /// candidate, never onto the positional node.
    #[tokio::test]
    async fn positional_node_with_different_content_is_not_taken() {
        let d = doc();
        let existing = vec![existing("A", &d, 0, "Alpha"), existing("B", &d, 1, "Beta")];
        let incoming = vec![incoming("i", &d, "Beta", true)];
        let vs = verdicts(&existing, &incoming).await;
        assert_eq!(
            remap(&vs, "i"),
            Some((EntityUri::block("B"), MatchBasis::ContentUniqueInDocument)),
        );
    }

    /// T1 positional guard: the node at the incoming position is already
    /// claimed (by an earlier incoming block) -> the later block takes the
    /// other twin; the verdict ids are pairwise distinct.
    #[tokio::test]
    async fn claimed_positional_node_is_not_reused() {
        let d = doc();
        let other = EntityUri::block("other");
        let existing = vec![existing("A", &d, 0, "Dup"), existing("X", &d, 1, "Dup")];
        let incoming = vec![
            incoming("i1", &other, "Dup", true),
            incoming("i2", &d, "Dup", true),
        ];
        let vs = verdicts(&existing, &incoming).await;
        assert_eq!(remap_onto(&vs, "i1"), Some(EntityUri::block("A")));
        assert_eq!(remap_onto(&vs, "i2"), Some(EntityUri::block("X")));
    }

    /// T1 positional guard: the positional twin is the SOLE candidate, so it
    /// wins by position even though its subtree differs.
    #[tokio::test]
    async fn sole_positional_candidate_wins_despite_subtree_mismatch() {
        let d = doc();
        let other = EntityUri::block("other");
        let existing = vec![
            existing("A", &d, 0, "Foo"),
            existing("ca", &EntityUri::block("A"), 0, "kid"),
        ];
        // The second "Foo" makes the content non-unique on the incoming side,
        // so T3 cannot answer.
        let incoming = vec![
            incoming("j1", &d, "Foo", true),
            incoming("j2", &other, "Foo", true),
        ];
        let vs = verdicts(&existing, &incoming).await;
        assert_eq!(
            remap(&vs, "j1"),
            Some((EntityUri::block("A"), MatchBasis::ContentAtPosition)),
        );
        assert!(is_mint_fresh(&vs, "j2"));
    }

    /// T1 positional guard: several same-content twins and the positional one
    /// has a different subtree -> defer to T2, the signature match wins.
    #[tokio::test]
    async fn positional_twin_with_other_subtree_defers_to_signature() {
        let d = doc();
        let existing = vec![
            existing("A", &d, 0, "Dup"),
            existing("ca", &EntityUri::block("A"), 0, "childA"),
            existing("X", &d, 1, "Dup"),
            existing("cb", &EntityUri::block("X"), 0, "childB"),
        ];
        // Position 0 under doc is twin A, but this block carries childB.
        let incoming = vec![
            incoming("i1", &d, "Dup", true),
            incoming("i1c", &EntityUri::block("i1"), "childB", true),
        ];
        let vs = verdicts(&existing, &incoming).await;
        assert_eq!(
            remap(&vs, "i1"),
            Some((EntityUri::block("X"), MatchBasis::SubtreeSignature)),
        );
    }

    // ── Trait-contract tests (same contract as v0) ──

    #[tokio::test]
    async fn contract_one_to_one_partial_matching() {
        let d = doc();
        let existing = vec![existing("A1", &d, 0, "Foo"), existing("A2", &d, 1, "Foo")];
        let incoming = vec![
            incoming("B1", &d, "Foo", true),
            incoming("B2", &d, "Foo", true),
        ];
        let vs = verdicts(&existing, &incoming).await;
        let ontos: Vec<EntityUri> = vs
            .iter()
            .filter_map(|v| match v {
                MatchVerdict::Remap { onto, .. } => Some(onto.clone()),
                _ => None,
            })
            .collect();
        let uniq: HashSet<&EntityUri> = ontos.iter().collect();
        assert_eq!(ontos.len(), uniq.len(), "no store id claimed by two remaps");
    }

    #[tokio::test]
    async fn contract_authored_ids_never_minted() {
        let d = doc();
        let existing = vec![existing("A", &d, 0, "Foo")];
        let incoming = vec![
            incoming("B", &d, "Foo", true),
            incoming("authored", &d, "Bar", false),
        ];
        let vs = verdicts(&existing, &incoming).await;
        assert!(vs.iter().all(|v| v.minted().id() != "authored"));
    }

    #[tokio::test]
    async fn contract_exhaustiveness() {
        let d = doc();
        let existing = vec![existing("A", &d, 0, "Foo")];
        let incoming = vec![
            incoming("m1", &d, "Foo", true),
            incoming("auth", &d, "Foo", false),
            incoming("m2", &d, "Bar", true),
        ];
        let vs = verdicts(&existing, &incoming).await;
        let got: HashSet<String> = vs.iter().map(|v| v.minted().id().to_string()).collect();
        let want: HashSet<String> = ["m1", "m2"].iter().map(|s| (*s).to_string()).collect();
        assert_eq!(got, want, "exactly the minted incoming ids get verdicts");
        assert_eq!(vs.len(), 2);
    }

    #[test]
    fn tiered_matcher_has_provenance_id() {
        assert_eq!(TieredMatcher.id(), "tiered-v1");
    }
}

#[cfg(test)]
mod copies_not_kept_tests {
    /// The steps that help with two texts of one block help with nothing else,
    /// so a notice for another cause does not name them.
    #[test]
    fn another_cause_gives_no_advice_on_a_block() {
        let notice = super::CopiesNotKept {
            path: "Notes.org".into(),
            reason: anyhow::anyhow!("line 3: no such keyword"),
        }
        .to_string();
        assert_eq!(notice, "Notes.org is not written: line 3: no such keyword");
    }
}

#[cfg(test)]
mod shared_projection_guard_tests {
    use holon_api::EntityUri;
    use holon_api::block::Block;
    use holon_api::share_props::SHARE_ROLE_MOUNT;
    use holon_api::share_props::SHARE_ROLE_PROPERTY;
    use holon_api::share_props::SHARED_TREE_ID_PROPERTY;

    use super::is_shared_subtree_projection;

    fn page(id: &str) -> Block {
        let mut b = Block::new_text(EntityUri::block(id), EntityUri::no_parent(), "Page");
        b.set_page(true);
        b
    }

    // A normal page + normal blocks are NOT a shared projection — must ingest.
    #[test]
    fn normal_file_is_not_a_shared_projection() {
        let doc = page("doc");
        let blocks = vec![Block::new_text(
            EntityUri::block("b1"),
            EntityUri::block("doc"),
            "hi",
        )];
        assert!(!is_shared_subtree_projection(&doc, &blocks));
    }

    // The page block IS the mount (adopt-and-collapse page share) → skip
    // ingest.
    #[test]
    fn mount_page_is_a_shared_projection() {
        let mut doc = page("mount");
        doc.set_property(SHARE_ROLE_PROPERTY, SHARE_ROLE_MOUNT);
        doc.set_property(SHARED_TREE_ID_PROPERTY, "stid-1");
        assert!(is_shared_subtree_projection(&doc, &[]));
    }

    // Synthetic-container share: the page is a plain synthetic page, but a
    // child carries the mount role / shared-tree-id stamp → skip ingest.
    #[test]
    fn descendant_with_share_stamp_is_a_shared_projection() {
        let doc = page("synthetic");
        let mut child = Block::new_text(
            EntityUri::block("shared-root"),
            EntityUri::block("synthetic"),
            "shared",
        );
        child.set_property(SHARED_TREE_ID_PROPERTY, "stid-2");
        assert!(is_shared_subtree_projection(&doc, &[child]));
    }
}

#[cfg(test)]
mod three_way_merge_tests {
    use super::*;

    /// Stub merger: records that it was called and returns a sentinel so tests
    /// can assert whether the controller path chose to merge vs pass through.
    struct StubMerge;
    impl ThreeWayTextMerge for StubMerge {
        fn merge_text(&self, base: &str, theirs: &str, mine: &str) -> Result<TextMergeOutcome> {
            Ok(TextMergeOutcome::Merged(format!(
                "MERGED({base}|{theirs}|{mine})"
            )))
        }
    }

    struct TooLargeMerge;
    impl ThreeWayTextMerge for TooLargeMerge {
        fn merge_text(&self, _: &str, _: &str, _: &str) -> Result<TextMergeOutcome> {
            Ok(TextMergeOutcome::TooLarge)
        }
    }

    struct ConflictMerge;
    impl ThreeWayTextMerge for ConflictMerge {
        fn merge_text(&self, _: &str, _: &str, _: &str) -> Result<TextMergeOutcome> {
            Ok(TextMergeOutcome::Conflict)
        }
    }

    fn marked(text: &str, bold: bool) -> MarkedText {
        marked_text(&text_block(text, bold))
    }

    fn echo_never_conflicts(
        base: Option<&MarkedText>,
        echo: &MarkedText,
    ) -> std::result::Result<(), proptest::test_runner::TestCaseError> {
        let mergers: [Option<&dyn ThreeWayTextMerge>; 4] = [
            None,
            Some(&StubMerge),
            Some(&TooLargeMerge),
            Some(&ConflictMerge),
        ];
        for merger in mergers {
            let merged = merge_text(base, echo, echo, false, merger).unwrap();
            proptest::prop_assert!(
                matches!(merged, MergedText::Disk | MergedText::Store),
                "{:?} on both sides over base {:?} gave {:?}",
                echo,
                base,
                merged
            );
        }
        Ok(())
    }

    proptest::proptest! {
        /// Both sides with the same text, so a merge has nothing to keep.
        #[test]
        fn the_same_text_on_both_sides_is_never_a_conflict(
            base in proptest::option::of(("[ab ]{0,6}", proptest::bool::ANY)),
            echo in ("[ab ]{0,6}", proptest::bool::ANY),
        ) {
            let base = base.map(|(text, bold)| marked(&text, bold));
            echo_never_conflicts(base.as_ref(), &marked(&echo.0, echo.1))?;
        }
    }

    /// Both sides replace the same word the same way.
    #[test]
    fn the_same_replacement_on_both_sides_is_never_a_conflict() {
        echo_never_conflicts(
            Some(&marked("Headline 0", false)),
            &marked("Saved 0", false),
        )
        .unwrap();
    }

    fn text_block(content: &str, bold: bool) -> Block {
        let mut block = Block::new_text(EntityUri::block("x"), EntityUri::block("page"), content);
        if bold {
            block.marks = Some(vec![holon_api::MarkSpan::new(
                0,
                1,
                holon_api::InlineMark::Bold,
            )]);
        }
        block
    }

    /// Marks index into the text, so they travel with the side whose text
    /// wins.
    #[test]
    fn an_adopted_blocks_marks_follow_its_text() {
        let base = text_block("abc", false);
        let disk = text_block("abc", false);
        let store = text_block("abcd", true);
        let (merged, conflicts) = merge_adopted(
            Some(&base),
            &disk,
            &store,
            &[],
            Some(&StubMerge),
            OnConflict::Refuse,
        )
        .unwrap();
        assert!(conflicts.is_empty());
        assert_eq!(
            (merged.content.as_str(), merged.marks),
            ("abcd", store.marks)
        );
    }

    /// A 3-way text merge produces a text neither side's spans index, so
    /// marked text both sides changed is a conflict, not a merge.
    #[test]
    fn marked_text_both_sides_changed_is_a_conflict() {
        let base = text_block("abc", false);
        let disk = text_block("Xabc", false);
        let store = text_block("abcY", true);
        let (_, conflicts) = merge_adopted(
            Some(&base),
            &disk,
            &store,
            &[],
            Some(&StubMerge),
            OnConflict::Refuse,
        )
        .unwrap();
        assert_eq!(conflicts, vec!["text with its formatting".to_string()]);

        let (merged, conflicts) = merge_adopted(
            Some(&base),
            &disk,
            &text_block("abcY", false),
            &[],
            Some(&StubMerge),
            OnConflict::Refuse,
        )
        .unwrap();
        assert!(conflicts.is_empty());
        assert_eq!(
            (merged.content.as_str(), merged.marks),
            ("MERGED(abc|Xabc|abcY)", None)
        );
    }

    /// Unmarked text too large to merge is a conflict like any other field.
    #[test]
    fn adopted_text_too_large_to_merge_is_a_conflict() {
        let base = text_block("abc", false);
        let (merged, conflicts) = merge_adopted(
            Some(&base),
            &text_block("Xabc", false),
            &text_block("abcY", false),
            &[],
            Some(&TooLargeMerge),
            OnConflict::Refuse,
        )
        .unwrap();
        assert_eq!(
            conflicts,
            vec!["text (the two edits are too large to merge)".to_string()]
        );
        assert_eq!(merged.content, "Xabc");
    }

    /// A task state with its category, and each property key, is one field; a
    /// key one side removed is a change of it. Each version of each field that
    /// three versions can hold.
    #[test]
    fn a_field_both_sides_changed_apart_is_named_and_the_others_merge() {
        let task = |n: usize| {
            let mut block = text_block("abc", false);
            if n > 0 {
                let state = ["TODO", "DONE"][n - 1];
                let category = ["todo", "done"][n - 1];
                for (key, value) in [(TASK_STATE, state), (TASK_STATE_CATEGORY, category)] {
                    block
                        .properties
                        .insert(key.to_string(), Value::String(value.to_string()));
                }
            }
            block
        };
        let owner = |mut block: Block, n: usize| {
            if n > 0 {
                block
                    .properties
                    .insert("owner".to_string(), Value::String(n.to_string()));
            }
            block
        };
        for n in 0..729usize {
            let d: Vec<usize> = (0..6).map(|i| n / 3usize.pow(i) % 3).collect();
            let (base, disk, store) = (
                owner(task(d[0]), d[3]),
                owner(task(d[1]), d[4]),
                owner(task(d[2]), d[5]),
            );
            let (merged, conflicts) =
                merge_adopted(Some(&base), &disk, &store, &[], None, OnConflict::TakeStore)
                    .unwrap();
            let pick = |b: usize, f: usize, s: usize| if s == b { f } else { s };
            let expected = owner(task(pick(d[0], d[1], d[2])), pick(d[3], d[4], d[5]));
            assert_eq!(merged.properties, expected.properties);
            let apart = |b: usize, f: usize, s: usize| f != b && s != b && f != s;
            let mut named = Vec::new();
            if apart(d[3], d[4], d[5]) {
                named.push("owner".to_string());
            }
            if apart(d[0], d[1], d[2]) {
                named.push(TASK_STATE.to_string());
            }
            assert_eq!(conflicts, named);
        }
    }

    /// Every way three versions can agree or differ, text and marks: the side
    /// that changed wins, and only two different changes without marks reach
    /// the merger. A blank at the end is no change; the store's goes to the
    /// merger, or behind the file's text where one has marks, and is never a
    /// conflict.
    #[test]
    fn the_side_that_changed_wins_and_two_changes_merge() {
        let mut texts: Vec<(&str, MarkedText)> = Vec::new();
        for text in ["abc", "Xabc", "abcY"] {
            for end in ["", " ", "\t", "\n\n"] {
                for bold in [false, true] {
                    texts.push((text, marked(&format!("{text}{end}"), bold)));
                }
            }
        }
        let same =
            |a: &(&str, MarkedText), b: &(&str, MarkedText)| a.0 == b.0 && a.1.marks == b.1.marks;
        for base in &texts {
            for file in &texts {
                for current in &texts {
                    let merge = |merger| {
                        merge_text(Some(&base.1), &file.1, &current.1, false, merger).unwrap()
                    };
                    let got = merge(Some(&StubMerge as &dyn ThreeWayTextMerge));
                    let without_merger = merge(None);
                    let marked = [base, file, current].iter().any(|t| !t.1.marks.is_empty());
                    if same(file, base) {
                        assert_eq!(got, MergedText::Store);
                    } else if same(current, base) && current.1 != base.1 && !marked {
                        let (on_disk, live) = (&file.1.text, &current.1.text);
                        let expected = if live == current.0 || live == on_disk {
                            MergedText::Disk
                        } else {
                            let merged = format!("MERGED({}|{on_disk}|{live})", base.0);
                            MergedText::Merged(merged.as_str().into())
                        };
                        assert_eq!(got, expected);
                        for merger in [
                            None,
                            Some(&TooLargeMerge as &dyn ThreeWayTextMerge),
                            Some(&ConflictMerge),
                        ] {
                            assert_eq!(merge(merger), MergedText::Disk);
                        }
                        continue;
                    } else if same(current, base) && current.1 != base.1 && current.1 != file.1 {
                        let end = |t: &(&str, MarkedText)| t.1.text[t.0.len()..].to_string();
                        let expected = if end(current).len() > end(file).len() {
                            MergedText::Merged(MarkedText {
                                text: format!("{}{}", file.0, end(current)),
                                marks: file.1.marks.clone(),
                            })
                        } else {
                            MergedText::Disk
                        };
                        assert_eq!(got, expected);
                    } else if same(current, base) || current.1 == file.1 {
                        assert_eq!(got, MergedText::Disk);
                    } else if same(current, file) {
                        assert_eq!(got, MergedText::Store);
                    } else {
                        assert_eq!(matches!(got, MergedText::Conflict(_)), marked, "{got:?}");
                        if !marked {
                            let to_merge =
                                format!("MERGED({}|{}|{})", base.0, file.0, current.1.text);
                            assert_eq!(got, MergedText::Merged(to_merge.as_str().into()));
                        }
                        assert!(matches!(without_merger, MergedText::Conflict(_)));
                        continue;
                    }
                    assert_eq!(without_merger, got);
                }
            }
        }
    }

    /// Element by element, the side that changed it since the base decides.
    /// All sets over three elements.
    #[test]
    fn a_merged_set_takes_each_change_of_both_sides() {
        let set = |mask: u8| -> Vec<u8> { (0..3).filter(|i| mask >> i & 1 == 1).collect() };
        for (base, disk, store) in
            (0..8).flat_map(|b| (0..8).flat_map(move |d| (0..8).map(move |s| (b, d, s))))
        {
            let mut merged = merge_set(&set(base), &set(disk), &set(store));
            merged.sort();
            let expected = (disk ^ base) | (store ^ base);
            assert_eq!(merged, set(base ^ expected), "{base:b} {disk:b} {store:b}");
        }
    }

    /// Every way a file and Holon can arrange three blocks, from every base:
    /// the result is a tree, and each block is where the only side that moved
    /// it put it, or the file's move is named.
    #[test]
    fn merged_parents_are_a_tree_and_a_lost_move_is_named() {
        let root = EntityUri::block("page");
        let ids = ["a", "b", "c"].map(EntityUri::block);
        let is_tree = |tree: &HashMap<EntityUri, EntityUri>| {
            tree.keys().all(|id| {
                std::iter::successors(Some(id), |above| tree.get(*above))
                    .take(5)
                    .any(|above| *above == root)
            })
        };
        let places = [&root, &ids[0], &ids[1], &ids[2]];
        let trees: Vec<HashMap<EntityUri, EntityUri>> = (0..64)
            .map(|n| {
                let at = [n % 4, n / 4 % 4, n / 16];
                ids.iter()
                    .zip(at)
                    .map(|(id, at)| (id.clone(), places[at].clone()))
                    .collect()
            })
            .filter(is_tree)
            .collect();
        assert_eq!(trees.len(), 16);
        for (base, disk, store) in trees
            .iter()
            .flat_map(|b| trees.iter().map(move |d| (b, d)))
            .flat_map(|(b, d)| trees.iter().map(move |s| (b, d, s)))
        {
            // Document order: a parent before its children.
            let mut file: Vec<(EntityUri, EntityUri)> = disk.clone().into_iter().collect();
            file.sort_by_key(|(id, _)| {
                std::iter::successors(Some(id), |above| disk.get(*above)).count()
            });
            let (merged, overruled) = merge_parents(&file, base, store, &HashSet::new(), |_| false);
            assert!(is_tree(&merged), "{base:?} {disk:?} {store:?}: {merged:?}");
            for id in &ids {
                let (b, d, s, m) = (&base[id], &disk[id], &store[id], &merged[id]);
                if overruled.contains(id) {
                    assert!(m == s && d != b && d != s);
                    continue;
                }
                assert_eq!(m, if d == b { s } else { d });
                assert!(d == b || s == b || d == s);
            }
        }
    }

    /// Against the definition: a block moved when some longest common order of
    /// the two sibling lists leaves it out. All orders of up to six siblings.
    #[test]
    fn moved_siblings_are_those_a_longest_common_order_leaves_out() {
        fn orders(n: usize) -> Vec<Vec<usize>> {
            if n == 0 {
                return vec![Vec::new()];
            }
            orders(n - 1)
                .into_iter()
                .flat_map(|rest| {
                    (0..n).map(move |at| {
                        let mut order = rest.clone();
                        order.insert(at, n - 1);
                        order
                    })
                })
                .collect()
        }
        let uri = |i: &usize| EntityUri::block(&format!("s{i}"));
        for n in 0..=6 {
            let base: Vec<EntityUri> = (0..n).map(|i| uri(&i)).collect();
            for now in orders(n) {
                let in_order: Vec<Vec<usize>> = (0..1usize << n)
                    .map(|mask| now.iter().copied().filter(|i| mask >> i & 1 == 1).collect())
                    .filter(|run: &Vec<usize>| run.is_sorted())
                    .collect();
                let longest = in_order.iter().map(Vec::len).max().unwrap();
                let expected: HashSet<EntityUri> = (0..n)
                    .filter(|i| {
                        in_order
                            .iter()
                            .any(|run| run.len() == longest && !run.contains(i))
                    })
                    .map(|i| uri(&i))
                    .collect();
                let now: Vec<EntityUri> = now.iter().map(uri).collect();
                assert_eq!(moved_siblings(&base, &now), expected, "{now:?}");
            }
        }
    }

    /// The children of one parent before the place step. `live` is the store:
    /// `created` are new in it, `pages` are not named by the file, and an entry
    /// that is in no other list leaves the parent. `file` is the merged order
    /// of the lines.
    #[derive(Clone, Debug)]
    struct PlaceStep {
        live: Vec<EntityUri>,
        file: Vec<EntityUri>,
        pages: Vec<EntityUri>,
        created: Vec<EntityUri>,
    }

    /// The store after the place step. `wanted` is what the fixed cases state;
    /// the rest holds for every draw.
    fn check_place_step(case: &PlaceStep, wanted: Option<&[EntityUri]>) {
        let pages: HashSet<&EntityUri> = case.pages.iter().collect();
        let created: HashSet<&str> = case.created.iter().map(EntityUri::as_str).collect();
        let mut order = case.file.clone();
        insert_in_place(&mut order, &case.live, &pages);
        let entries = |list: &[EntityUri]| -> Vec<EntityUri> {
            list.iter()
                .filter(|id| order.contains(id))
                .cloned()
                .collect()
        };
        let before = entries(&case.live);

        let lines: Vec<&EntityUri> = order.iter().filter(|id| !pages.contains(id)).collect();
        assert_eq!(lines, case.file.iter().collect::<Vec<_>>(), "{case:?}");
        let above = |list: &[EntityUri], id: &EntityUri| -> Option<EntityUri> {
            list.iter().take_while(|other| *other != id).last().cloned()
        };
        for page in &case.pages {
            assert!(order.contains(page), "{case:?} loses {page}: {order:?}");
            assert_eq!(
                above(&order, page),
                above(&before, page),
                "{case:?}: {order:?}"
            );
        }

        for first_after in [None, Some(EntityUri::block("source"))] {
            let mut live: Vec<EntityUri> = first_after.iter().chain(&case.live).cloned().collect();
            let steps = placements(&live, &order, &created, first_after.as_ref());
            if before == order && created.is_empty() {
                assert!(steps.is_empty(), "{case:?} places {steps:?}");
            }
            for (id, after) in steps {
                live.retain(|other| other != id);
                let slot = after.map_or(0, |a| live.iter().position(|o| o == a).unwrap() + 1);
                live.insert(slot, id.clone());
            }
            assert_eq!(entries(&live), order, "{case:?}");
        }
        if let Some(wanted) = wanted {
            assert_eq!(order, wanted, "{case:?}");
        }
    }

    fn place_step_strategy() -> impl proptest::strategy::Strategy<Value = PlaceStep> {
        use proptest::prelude::*;
        let ids = |kind: &'static str, most: usize| {
            (0..=most).prop_map(move |n| -> Vec<EntityUri> {
                (0..n)
                    .map(|i| EntityUri::block(&format!("{kind}{i}")))
                    .collect()
            })
        };
        (
            ids("line", 4),
            ids("page", 3),
            ids("new", 2),
            ids("gone", 2),
        )
            .prop_flat_map(|(lines, pages, created, gone)| {
                let file = [lines.clone(), created.clone()].concat();
                let live = [lines, pages.clone(), created.clone(), gone].concat();
                let in_live_order = any::<bool>();
                (
                    Just(live).prop_shuffle(),
                    Just(file).prop_shuffle(),
                    in_live_order,
                )
                    .prop_map(move |(live, mut file, in_live_order)| {
                        if in_live_order {
                            file.sort_by_key(|id| live.iter().position(|l| l == id));
                        }
                        PlaceStep {
                            live,
                            file,
                            pages: pages.clone(),
                            created: created.clone(),
                        }
                    })
            })
    }

    /// The place step gives the store the lines in the merged order and each
    /// page after the entry that was before it; it does nothing when the store
    /// has that order. In the fixed cases a capital letter is a page.
    #[test]
    fn the_place_step_gives_the_store_the_wanted_order() {
        let list = |names: &str| -> Vec<EntityUri> {
            names.split_whitespace().map(EntityUri::block).collect()
        };
        for (live, file, created, wanted) in [
            // An unchanged file: a page first, last, and two one after the
            // other.
            ("P a b", "a b", "", "P a b"),
            ("a b P", "a b", "", "a b P"),
            ("a P Q b", "a b", "", "a P Q b"),
            // Two neighbours change places.
            ("P a b", "b a", "", "P b a"),
            ("a b P", "b a", "", "b P a"),
            ("a P Q b", "b a", "", "b a P Q"),
            ("a P b Q", "b a", "", "b Q a P"),
            // The line before the page leaves; a new line comes.
            ("a x P b", "a b", "", "a P b"),
            ("x P a", "a", "", "P a"),
            ("a P b n", "a n b", "n", "a P n b"),
        ] {
            let live = list(live);
            let is_page = |id: &&EntityUri| id.id().starts_with(char::is_uppercase);
            let case = PlaceStep {
                pages: live.iter().filter(is_page).cloned().collect(),
                live,
                file: list(file),
                created: list(created),
            };
            check_place_step(&case, Some(&list(wanted)));
        }
        proptest::test_runner::TestRunner::new(proptest::test_runner::Config::with_cases(4000))
            .run(&place_step_strategy(), |case| {
                check_place_step(&case, None);
                Ok(())
            })
            .unwrap();
    }

    /// One sibling list in three versions. `holds` is each block the Base has,
    /// `None` for no Base at all.
    #[derive(Clone, Debug)]
    struct Siblings {
        base: Option<(Vec<EntityUri>, HashSet<EntityUri>)>,
        file: Vec<EntityUri>,
        store: Vec<EntityUri>,
        on_conflict: OnConflict,
    }

    /// `order` is the result that the fixed cases state; the rest holds for
    /// every draw.
    fn check_merged_order(case: &Siblings, order: Option<&[EntityUri]>) {
        let Siblings { file, store, .. } = case;
        let kept: HashSet<EntityUri> = file.iter().chain(store).cloned().collect();
        let base = case
            .base
            .as_ref()
            .map(|(siblings, holds)| BaseOrder { siblings, holds });
        let mut planner = Planner {
            on_conflict: case.on_conflict,
            conflicts: Vec::new(),
        };
        let parent = EntityUri::block("parent");
        let merged = planner.merge_order(&parent, base, file, store, &kept);

        assert_eq!(merged.len(), kept.len(), "{case:?} gives {merged:?}");
        assert_eq!(
            merged.iter().cloned().collect::<HashSet<_>>(),
            kept,
            "{case:?} gives {merged:?}"
        );
        let held = |id: &EntityUri| base.is_none_or(|base| base.holds.contains(id));
        let shared = |list: &[EntityUri]| -> Vec<EntityUri> {
            list.iter()
                .filter(|id| file.contains(id) && store.contains(id) && held(id))
                .cloned()
                .collect()
        };
        let (in_file, in_store) = (shared(file), shared(store));
        let before = base.map_or_else(|| in_store.clone(), |base| shared(base.siblings));
        let apart = match base {
            Some(_) => in_file != before && in_store != before && in_file != in_store,
            None => in_file != in_store,
        };
        assert_eq!(planner.conflicts.len(), usize::from(apart), "{case:?}");
        let file_wins = if apart {
            case.on_conflict != OnConflict::TakeStore
        } else {
            in_file != before
        };
        let wins = if file_wins { &in_file } else { &in_store };
        assert_eq!(&shared(&merged), wins, "{case:?} gives {merged:?}");

        for (at, id) in file.iter().enumerate().filter(|(_, id)| !held(id)) {
            let place = merged.iter().position(|m| m == id).unwrap();
            let above = merged[..place].iter().rev().find(|m| file.contains(m));
            assert_eq!(
                above,
                at.checked_sub(1).map(|at| &file[at]),
                "{case:?} puts {id} at another place than the file: {merged:?}"
            );
        }
        if let Some(base) = base {
            let named = base.moved_in_file(file, store);
            assert!(named.iter().all(held), "{case:?} names {named:?}");
            assert!(
                !apart || named.iter().any(|id| file.contains(id)),
                "{case:?} names nothing"
            );
        }
        if let Some(order) = order {
            assert_eq!(merged, order, "{case:?}");
        }
    }

    fn siblings_strategy() -> impl proptest::strategy::Strategy<Value = Siblings> {
        use proptest::prelude::*;
        let ids = |kind: &'static str, most: usize| {
            (0..=most).prop_map(move |n| -> Vec<EntityUri> {
                (0..n)
                    .map(|i| EntityUri::block(&format!("{kind}{i}")))
                    .collect()
            })
        };
        // One side: the Base order or a shuffled one, then each other block at
        // a drawn place.
        let side = |base: Vec<EntityUri>, others: Vec<EntityUri>| {
            let shuffled = Just(base.clone()).prop_shuffle();
            let places = proptest::collection::vec(any::<prop::sample::Index>(), others.len());
            (any::<bool>(), shuffled, places).prop_map(move |(moved, shuffled, places)| {
                let mut side = if moved { shuffled } else { base.clone() };
                for (other, place) in others.iter().zip(places) {
                    side.insert(place.index(side.len() + 1), other.clone());
                }
                side
            })
        };
        (
            ids("base", 4),
            ids("from-another-parent", 2),
            ids("new", 2),
            ids("file-only", 2),
            ids("store-only", 2),
            0..4u8,
            prop::sample::select(vec![
                OnConflict::Refuse,
                OnConflict::TakeDisk,
                OnConflict::TakeStore,
            ]),
        )
            .prop_flat_map(
                move |(known, adopted, new, file_only, store_only, kind, on_conflict)| {
                    let holds: HashSet<EntityUri> = known.iter().chain(&adopted).cloned().collect();
                    let base = match kind {
                        0 => None,
                        1 => Some((Vec::new(), holds)),
                        _ => Some((known.clone(), holds)),
                    };
                    let both: Vec<EntityUri> = adopted.into_iter().chain(new).collect();
                    (
                        side(known.clone(), [both.clone(), file_only].concat()),
                        side(known, [both, store_only].concat()),
                    )
                        .prop_map(move |(file, store)| Siblings {
                            base: base.clone(),
                            file,
                            store,
                            on_conflict,
                        })
                },
            )
    }

    /// A block that the Base holds nowhere takes its place from the file and is
    /// never the reason of a conflict; the order of all others follows the side
    /// that changed it.
    #[test]
    fn a_new_block_takes_its_place_from_the_file() {
        let list = |names: &str| -> Vec<EntityUri> {
            names.split_whitespace().map(EntityUri::block).collect()
        };
        let held = |siblings: &str, elsewhere: &str| {
            let holds = list(siblings).into_iter().chain(list(elsewhere)).collect();
            Some((list(siblings), holds))
        };
        for (base, file, store, merged) in [
            // The tree appends a block that it creates.
            (
                held("b c y z", ""),
                "b c y new z",
                "b c y z new",
                "b c y new z",
            ),
            (
                held("b c y z", ""),
                "b c y new z",
                "c b y z new",
                "c b y new z",
            ),
            // Both sides moved `x` here from another parent, to two places.
            (held("b c", "x"), "x b new c", "b c x new", "b new c x"),
        ] {
            let case = Siblings {
                base,
                file: list(file),
                store: list(store),
                on_conflict: OnConflict::TakeStore,
            };
            check_merged_order(&case, Some(&list(merged)));
        }
        proptest::test_runner::TestRunner::new(proptest::test_runner::Config::with_cases(4000))
            .run(&siblings_strategy(), |case| {
                check_merged_order(&case, None);
                Ok(())
            })
            .unwrap();
    }
}
#[cfg(test)]
mod holder_order_tests {
    use holon_api::EntityUri;
    use holon_api::block::Block;

    use super::DocOrder;
    use super::HeldBlock;

    fn uri(id: &str) -> EntityUri {
        EntityUri::block(id)
    }

    /// Fold `(id, parent, prev)` triples into a holder entry, exactly as
    /// `apply_block_delta` would from a `home_by` `Upsert` stream.
    fn holder(members: &[(&str, &str, Option<&str>)]) -> DocOrder {
        let mut doc = DocOrder::default();
        for (id, parent, prev) in members {
            let block = Block::new_text(uri(id), uri(parent), *id);
            doc.blocks.insert(
                uri(id),
                HeldBlock {
                    block,
                    prev: prev.map(uri),
                },
            );
        }
        doc
    }

    /// Rendered ids with the `block:` scheme stripped, so an expectation reads
    /// as the fixture names the test wrote.
    fn ids(blocks: &[Block]) -> Vec<String> {
        blocks
            .iter()
            .map(|b| {
                b.id.as_str()
                    .strip_prefix("block:")
                    .expect("fixture ids are block uris")
                    .to_string()
            })
            .collect()
    }

    /// §10.2.4 root membership. `home_by` homes a page to its OWN document —
    /// that is what makes a page-ness toggle observable as a document change on
    /// the toggled block — so the document root IS a holder member. The render
    /// seam must drop it: a document's file renders only its children (the
    /// convention `get_blocks` already follows), and emitting the root would
    /// render the page as a child of itself.
    #[test]
    fn document_root_is_not_rendered_as_its_own_child() {
        let doc = holder(&[
            ("doc", "no_parent", None),
            ("a", "doc", None),
            ("b", "doc", Some("a")),
        ]);
        assert_eq!(ids(&doc.document_order(&uri("doc"))), vec!["a", "b"]);
    }

    /// Order comes from the `prev` chain, not from any storage order: the
    /// holder is a `HashMap`, so a render that trusted iteration order would
    /// be nondeterministic. Reversing the chain must reverse the render.
    #[test]
    fn sibling_order_follows_the_prev_chain() {
        let forward = holder(&[
            ("doc", "no_parent", None),
            ("a", "doc", None),
            ("b", "doc", Some("a")),
            ("c", "doc", Some("b")),
        ]);
        assert_eq!(
            ids(&forward.document_order(&uri("doc"))),
            vec!["a", "b", "c"]
        );

        let reversed = holder(&[
            ("doc", "no_parent", None),
            ("c", "doc", None),
            ("b", "doc", Some("c")),
            ("a", "doc", Some("b")),
        ]);
        assert_eq!(
            ids(&reversed.document_order(&uri("doc"))),
            vec!["c", "b", "a"]
        );
    }

    /// Nesting is depth-first: a child group renders immediately after its
    /// parent, so the flat slice handed to the renderer is a genuine document
    /// order rather than the global `sort_key, id` sort the deleted cache
    /// produced.
    #[test]
    fn children_render_depth_first_under_their_parent() {
        let doc = holder(&[
            ("doc", "no_parent", None),
            ("a", "doc", None),
            ("a1", "a", None),
            ("a2", "a", Some("a1")),
            ("b", "doc", Some("a")),
        ]);
        assert_eq!(
            ids(&doc.document_order(&uri("doc"))),
            vec!["a", "a1", "a2", "b"]
        );
    }

    /// A member the root cannot reach — its parent left this document, its own
    /// retraction has not arrived — is EXCLUDED. The renderer requires a
    /// connected slice and panics on a dangling parent, and the block is no
    /// longer part of this document's tree. Loss stays visible because the
    /// removal guard compares the render against DISK: an excluded block that
    /// is still on disk vetoes the write instead of being deleted by it.
    #[test]
    fn unreachable_members_are_excluded_from_the_render() {
        let doc = holder(&[
            ("doc", "no_parent", None),
            ("a", "doc", None),
            ("orphan", "departed-parent", None),
        ]);
        assert_eq!(
            ids(&doc.document_order(&uri("doc"))),
            vec!["a"],
            "an orphan must not be rendered into a tree it no longer belongs to"
        );
    }

    /// A `prev` cycle must terminate and surface as an order change, never as
    /// a hang or a vanished block.
    #[test]
    fn a_cyclic_prev_chain_terminates_and_keeps_every_block() {
        let doc = holder(&[
            ("doc", "no_parent", None),
            ("a", "doc", Some("b")),
            ("b", "doc", Some("a")),
        ]);
        let rendered = ids(&doc.document_order(&uri("doc")));
        assert_eq!(rendered.len(), 2, "no block may be lost to a cycle");
        assert!(rendered.iter().any(|i| i == "a") && rendered.iter().any(|i| i == "b"));
    }
}

/// The org path does not write block rows itself — it sends intents and then
/// flushes, and treats the flush returning `Ok` as "the rows are written". A
/// projection pass that WITHHELD FK-ungrounded ops has not written them, so
/// mapping that to `Ok(())` breaks the contract with nothing to show for it.
#[cfg(test)]
mod downstream_flush_tests {
    use std::sync::Mutex;

    use holon_core::ProjectionPass;

    use super::*;

    /// Returns each scripted outcome in turn, then `Converged` forever.
    struct ScriptedProjection {
        outcomes: Mutex<std::vec::IntoIter<ProjectionPass>>,
        calls: std::sync::atomic::AtomicUsize,
        disclosed: Mutex<Vec<String>>,
    }

    impl ScriptedProjection {
        fn new(outcomes: Vec<ProjectionPass>) -> Arc<Self> {
            Arc::new(Self {
                outcomes: Mutex::new(outcomes.into_iter()),
                calls: std::sync::atomic::AtomicUsize::new(0),
                disclosed: Mutex::new(Vec::new()),
            })
        }

        fn arc(outcomes: Vec<ProjectionPass>) -> Arc<dyn DownstreamProjection> {
            Self::new(outcomes)
        }
    }

    #[async_trait::async_trait]
    impl DownstreamProjection for ScriptedProjection {
        async fn flush(&self) -> holon_core::traits::Result<ProjectionPass> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self
                .outcomes
                .lock()
                .unwrap()
                .next()
                .unwrap_or(ProjectionPass::Converged))
        }

        async fn consolidator_behind_sink(&self) -> holon_core::traits::Result<bool> {
            Ok(false)
        }

        fn disclose_degraded(&self, why: String) {
            self.disclosed.lock().unwrap().push(why);
        }
    }

    #[tokio::test]
    async fn an_incomplete_flush_is_re_driven_until_it_converges() {
        let projection = ScriptedProjection::arc(vec![
            ProjectionPass::Incomplete { withheld: 2 },
            ProjectionPass::Converged,
        ]);
        flush_downstream_with_redrive(Some(&projection), "test")
            .await
            .expect("a pass that converges on the re-drive is a completed write");
    }

    #[tokio::test]
    async fn a_flush_that_never_converges_fails_loud_naming_the_owed_ops() {
        let projection = ScriptedProjection::arc(
            (0..DOWNSTREAM_FLUSH_ATTEMPTS)
                .map(|_| ProjectionPass::Incomplete { withheld: 7 })
                .collect(),
        );
        let err = flush_downstream_with_redrive(Some(&projection), "after scan")
            .await
            .expect_err("a still-incomplete projection must NOT read as a completed write");
        let msg = format!("{err:#}");
        assert!(msg.contains("withheld 7 op(s)"), "{msg}");
        assert!(msg.contains("after scan"), "{msg}");
    }

    #[tokio::test]
    async fn an_unsettled_flush_is_re_driven_until_it_converges() {
        let scripted =
            ScriptedProjection::new(vec![ProjectionPass::Unsettled, ProjectionPass::Converged]);
        let projection: Arc<dyn DownstreamProjection> = scripted.clone();
        flush_downstream_with_redrive(Some(&projection), "test")
            .await
            .expect("a pass that settles on the re-drive is a completed write");
        assert_eq!(scripted.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(scripted.disclosed.lock().unwrap().is_empty());
    }

    /// Every op of an unsettled pass reached the sink, so the caller may
    /// proceed — but the read model is stale, and that must be visible.
    #[tokio::test]
    async fn a_flush_that_never_settles_proceeds_and_raises_the_banner() {
        let scripted = ScriptedProjection::new(
            (0..DOWNSTREAM_FLUSH_ATTEMPTS)
                .map(|_| ProjectionPass::Unsettled)
                .collect(),
        );
        let projection: Arc<dyn DownstreamProjection> = scripted.clone();
        flush_downstream_with_redrive(Some(&projection), "after scan")
            .await
            .expect("an unsettled pass wrote its rows, so the scan goes on");
        assert_eq!(
            scripted.calls.load(std::sync::atomic::Ordering::SeqCst),
            DOWNSTREAM_FLUSH_ATTEMPTS
        );
        let disclosed = scripted.disclosed.lock().unwrap();
        assert_eq!(disclosed.len(), 1, "{disclosed:?}");
        assert!(
            disclosed[0].contains(ProjectionPass::UNSETTLED_REASON)
                && disclosed[0].contains("after scan"),
            "{disclosed:?}"
        );
    }

    #[tokio::test]
    async fn a_converged_flush_costs_one_call() {
        let projection = ScriptedProjection::arc(vec![ProjectionPass::Converged]);
        flush_downstream_with_redrive(Some(&projection), "test")
            .await
            .expect("converged");
    }

    /// No projection wired is degraded mode, where the command bus already
    /// wrote the rows — not a failure.
    #[tokio::test]
    async fn no_downstream_projection_is_not_a_failure() {
        flush_downstream_with_redrive(None, "test")
            .await
            .expect("degraded mode has no downstream feed to flush");
    }
}
